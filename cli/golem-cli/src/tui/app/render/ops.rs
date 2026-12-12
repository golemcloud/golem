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

pub(in crate::tui::app) fn render_ops_workspace(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    frame.render_widget(Paragraph::new("").style(surface_style()), area);
    let tabs = Rect {
        height: area.height.min(1),
        ..area
    };
    let content = layout::ops_content_area(area);
    render_ops_tabs(frame, tabs, app);
    match app.ops.active_destination() {
        OpsDestination::Overview => render_ops_overview(frame, content, app),
        OpsDestination::Agents => match app.ops.current_route() {
            OpsRoute::Agent(identity) => render_ops_agent_overview(frame, content, app, identity),
            OpsRoute::Ssh(identity) => render_ops_ssh(frame, content, app, identity),
            _ => render_ops_agents_overview(frame, content, app),
        },
        OpsDestination::Oplog => render_ops_oplog(frame, content, app),
        OpsDestination::Stream => render_ops_stream(frame, content, app),
        OpsDestination::Metrics => match app.ops.current_route() {
            OpsRoute::MetricsPanel(panel_id) => {
                render_ops_metric_panel_route(frame, content, app, panel_id)
            }
            _ => render_ops_metrics(frame, content, app),
        },
        OpsDestination::Deployments => render_ops_deployments(frame, content, app),
        OpsDestination::Configuration => render_ops_configuration(frame, content, app),
    }
}

fn render_ops_tabs(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let visual = theme();
    let surface = surface_style();
    frame.render_widget(Paragraph::new("").style(surface), area);
    frame.render_widget(
        Paragraph::new(Span::styled("│ ", surface.fg(visual.border_subtle))),
        Rect {
            width: area.width.min(2),
            ..area
        },
    );

    let available = area.width.saturating_sub(2) as usize;
    if available == 0 {
        return;
    }
    let active = app.ops.active_destination().index();
    let widths = OpsDestination::ALL
        .iter()
        .map(|destination| destination.label().chars().count() + 4)
        .collect::<Vec<_>>();
    let mut start = app.ops.tab_offset().min(active);
    while start < active {
        let left_marker = usize::from(start > 0) * 2;
        let through_active = widths[start..=active].iter().sum::<usize>()
            + active.saturating_sub(start)
            + left_marker;
        if through_active <= available {
            break;
        }
        start += 1;
    }

    let mut used = usize::from(start > 0) * 2;
    let mut end = start;
    while end < OpsDestination::ALL.len() {
        let separator = usize::from(end > start);
        let right_marker = usize::from(end + 1 < OpsDestination::ALL.len()) * 2;
        if used + separator + widths[end] + right_marker > available {
            break;
        }
        used += separator + widths[end];
        end += 1;
    }
    if end <= active {
        end = (active + 1).min(OpsDestination::ALL.len());
    }
    app.ops.set_tab_offset(start);

    let mut x = area.x.saturating_add(2);
    if start > 0 && x < area.right() {
        let marker = Rect::new(x, area.y, area.right().saturating_sub(x).min(2), 1);
        frame.render_widget(
            Paragraph::new(Span::styled("‹ ", surface.fg(visual.text_muted))),
            marker,
        );
        x = x.saturating_add(marker.width);
    }
    for (visible_index, destination) in OpsDestination::ALL[start..end].iter().enumerate() {
        if visible_index > 0 && x < area.right() {
            frame.render_widget(
                Paragraph::new(Span::styled(" ", surface.fg(visual.border_subtle))),
                Rect::new(x, area.y, 1, 1),
            );
            x = x.saturating_add(1);
        }
        let selected = *destination == app.ops.active_destination();
        let label = if selected {
            format!("[ {} ]", destination.label())
        } else {
            format!("( {} )", destination.label())
        };
        let width = (label.chars().count() as u16).min(area.right().saturating_sub(x));
        if width == 0 {
            break;
        }
        let style = if selected {
            surface.fg(visual.accent_hover).add_modifier(Modifier::BOLD)
        } else {
            surface.fg(visual.text_muted)
        };
        let tab_area = Rect::new(x, area.y, width, 1);
        frame.render_widget(Paragraph::new(Span::styled(label, style)), tab_area);
        app.geometry
            .add_region(RegionKind::OpsTab(*destination), tab_area);
        x = x.saturating_add(width);
    }
    if end < OpsDestination::ALL.len() && x < area.right() {
        frame.render_widget(
            Paragraph::new(Span::styled(" ›", surface.fg(visual.text_muted))),
            Rect::new(x, area.y, area.right().saturating_sub(x).min(2), 1),
        );
    }
}

fn render_ops_route_header(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let destination = app.ops.active_destination();
    let route = app.ops.route_stack(destination);
    let mut labels = Vec::with_capacity(route.len());
    for (depth, entry) in route.iter().enumerate() {
        let label = if depth == 0 {
            destination.label().to_string()
        } else {
            ops_route_breadcrumb_label(app, entry)
        };
        labels.push(label);
    }
    let items = labels
        .iter()
        .enumerate()
        .map(|(index, label)| BreadcrumbItem {
            label,
            current: index + 1 == labels.len(),
        })
        .collect::<Vec<_>>();
    let regions = BreadcrumbBar { items: &items }.render(frame, area, &theme());
    for (depth, region) in regions.into_iter().enumerate() {
        if let Some(region) = region {
            app.geometry
                .add_region(RegionKind::OpsBreadcrumb { destination, depth }, region);
        }
    }
}

fn ops_route_breadcrumb_label(app: &TuiApp, route: &OpsRoute) -> String {
    match route {
        OpsRoute::Root => app.ops.active_destination().label().to_string(),
        OpsRoute::OverviewIssues => "Issues".to_string(),
        OpsRoute::Agent(identity) => identity.agent_id.clone(),
        OpsRoute::Ssh(_) => "SSH".to_string(),
        OpsRoute::Oplog(route) => {
            let scope = match route.agents.as_slice() {
                [] => "Environment".to_string(),
                [agent] => agent.agent_id.clone(),
                agents => format!("{} Agents", agents.len()),
            };
            route
                .focus
                .as_ref()
                .map_or(scope.clone(), |entry| format!("{scope} · #{}", entry.index))
        }
        OpsRoute::Stream(identity) => identity.agent_id.clone(),
        OpsRoute::MetricsPanel(panel_id) => app
            .ops
            .metrics
            .dashboard
            .as_ref()
            .and_then(|dashboard| {
                dashboard
                    .panels
                    .iter()
                    .find(|panel| panel.id.as_str() == panel_id.as_str())
            })
            .map(|panel| panel.title.clone())
            .unwrap_or_else(|| panel_id.clone()),
        OpsRoute::DeploymentHistory => "History".to_string(),
        OpsRoute::DeploymentRevision(revision) => format!("Revision {revision}"),
        OpsRoute::DeploymentCompare(route) => {
            format!("r{} → r{}", route.base_revision, route.target_revision)
        }
    }
}

#[derive(Clone, Copy)]
enum RelatedTarget {
    Destination(OpsDestination),
    AgentSsh,
}

fn render_ops_related_links(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    links: &[(RelatedTarget, &str, bool)],
) {
    let actions = links
        .iter()
        .map(|(_, label, available)| RelatedAction {
            label,
            available: *available,
        })
        .collect::<Vec<_>>();
    let regions = RelatedActions { actions: &actions }.render(frame, area, &theme());
    for ((target, _, _), region) in links.iter().zip(regions) {
        if let Some(region) = region {
            let kind = match target {
                RelatedTarget::Destination(destination) => RegionKind::OpsLink(*destination),
                RelatedTarget::AgentSsh => RegionKind::AgentSsh,
            };
            app.geometry.add_region(kind, region);
        }
    }
}

fn render_ops_control_strip(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    groups: &[ControlGroup<'_>],
    status: Option<&str>,
) {
    for (group, choice, region) in (ControlStrip { groups, status }).render(frame, area, &theme()) {
        app.geometry
            .add_region(RegionKind::OpsControl { group, choice }, region);
    }
}

fn ops_main_subview_pane_layout(
    area: Rect,
    state: layout::OpsPaneLayoutState,
    focused: usize,
) -> PaneLayout {
    if area.width < layout::SHELL_COMPACT_WIDTH || area.height < layout::SHELL_COMPACT_HEIGHT {
        let mut panes = vec![Rect::default(); 3];
        panes[focused.min(2)] = area;
        return PaneLayout {
            panes,
            dividers: Vec::new(),
        };
    }
    let (physical, dividers) = layout::ops_main_subview_layout(area, 3, state);
    let primary = state.primary_index.min(2) as usize;
    let mut panes = vec![Rect::default(); 3];
    panes[primary] = physical[0];
    let mut subviews = (0..3).filter(|index| *index != primary);
    panes[subviews.next().expect("three panes have two subviews")] = physical[1];
    panes[subviews.next().expect("three panes have two subviews")] = physical[2];
    PaneLayout { panes, dividers }
}

#[allow(clippy::too_many_arguments)]
fn render_ops_selection_list(
    frame: &mut Frame<'_>,
    body: Rect,
    chrome: PaneChrome,
    app: &TuiApp,
    lines: &[Line<'static>],
    selected: usize,
    first_visible: &Cell<usize>,
    viewport_height: &Cell<u16>,
    region_kind: RegionKind,
    scrollbar_target: ScrollbarTarget,
) {
    let region = chrome.region(body, lines.len());
    viewport_height.set(region.content_area.height);
    let start = selection_window_start(
        selected,
        lines.len(),
        region.content_area.height,
        first_visible.get(),
    );
    first_visible.set(start);
    app.geometry.add_region(region_kind, region.content_area);
    ScrollableDocument {
        lines,
        offset: start,
    }
    .render(frame, region, &theme());
    if let Some(slot) = region.scrollbar {
        app.geometry
            .add_region(RegionKind::Scrollbar(scrollbar_target), slot.area);
    }
}

fn selection_window_start(
    selected: usize,
    count: usize,
    viewport_height: u16,
    current: usize,
) -> usize {
    if count == 0 {
        return 0;
    }
    let capacity = viewport_height.max(1) as usize;
    let mut first = current.min(count.saturating_sub(1));
    if selected < first {
        first = selected;
    } else if selected >= first.saturating_add(capacity) {
        first = selected.saturating_add(1).saturating_sub(capacity);
    }
    first.min(count.saturating_sub(capacity))
}

fn render_ops_overview(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    match app.ops.overview_page() {
        OverviewPage::Cockpit => render_overview_cockpit(frame, area, app),
        OverviewPage::Issues => render_overview_issues(frame, area, app),
    }
}

fn render_overview_cockpit(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let chrome = PaneChrome { area };
    chrome.render_header(frame, area, "Overview", PaneFocus::Active, &theme());
    let body = chrome.body_area(area);
    let content = chrome.content_area(body);
    if content.width == 0 || content.height == 0 {
        chrome.render_body_boundary(frame, body, &theme());
        return;
    }

    let show_status = content.height >= 9;
    let status_height = if show_status { 5 } else { 0 };
    let [status_area, links_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(status_height), Constraint::Min(1)])
        .areas(content);
    if show_status {
        let mut lines = vec![
            SectionHeading {
                title: "Environment",
                detail: Some("current state"),
            }
            .line(&theme()),
        ];
        lines.extend(overview_status_lines(app));
        frame.render_widget(Paragraph::new(lines).style(surface_style()), status_area);
    }

    if links_area.height > 0 {
        let title_height = 1;
        let list_area = Rect {
            y: links_area.y.saturating_add(title_height),
            height: links_area.height.saturating_sub(title_height),
            ..links_area
        };
        frame.render_widget(
            Paragraph::new(
                SectionHeading {
                    title: "Open",
                    detail: Some("enter or click"),
                }
                .line(&theme()),
            )
            .style(surface_style()),
            Rect {
                height: links_area.height.min(title_height),
                ..links_area
            },
        );
        let visible = list_area.height.max(1) as usize;
        let selected = app
            .ops
            .overview
            .selected_item
            .min(OverviewItem::ALL.len().saturating_sub(1));
        let start = selected
            .saturating_sub(visible.saturating_sub(1) / 2)
            .min(OverviewItem::ALL.len().saturating_sub(visible));
        let issues = app.overview_issues();
        let lines = OverviewItem::ALL
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
            .enumerate()
            .map(|(visible_index, (index, item))| {
                let row = Rect::new(
                    list_area.x,
                    list_area.y.saturating_add(visible_index as u16),
                    list_area.width,
                    1,
                );
                app.geometry
                    .add_region(RegionKind::OverviewItem(index), row);
                let description = if *item == OverviewItem::Issues {
                    if issues.is_empty() {
                        "No actionable diagnostics".to_string()
                    } else {
                        format!(
                            "{} actionable diagnostic{}",
                            issues.len(),
                            if issues.len() == 1 { "" } else { "s" }
                        )
                    }
                } else {
                    item.description().to_string()
                };
                NavigationRow {
                    label: item.label(),
                    description: &description,
                    selected: index == selected,
                }
                .line(list_area.width as usize, &theme())
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines).style(surface_style()), list_area);
    }
    chrome.render_body_boundary(frame, body, &theme());
}

fn overview_status_lines(app: &TuiApp) -> Vec<Line<'static>> {
    let deployment = if let Some(error) = &app.ops.environment.error {
        (
            StatusKind::Failed,
            format!("unavailable · {}", fit(error, 48)),
        )
    } else if let Some(deployment) = app
        .ops
        .environment
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.deployment.as_ref())
    {
        (
            StatusKind::Running,
            format!(
                "revision {} · {}",
                deployment.deployment_revision, deployment.version
            ),
        )
    } else if app.ops.environment.loading {
        (StatusKind::Idle, "loading…".to_string())
    } else {
        (StatusKind::Idle, "not deployed".to_string())
    };
    let collector = if let Some(error) = &app.ops.overview.observability.error {
        (
            StatusKind::Failed,
            format!("unavailable · {}", fit(error, 48)),
        )
    } else if let Some(capability) = app
        .ops
        .overview
        .observability
        .value
        .as_ref()
        .and_then(|snapshot| snapshot.capability.as_ref())
    {
        let kind = if capability.status
            == crate::model::local_observability::LocalObservabilityStatus::Ready
        {
            StatusKind::Running
        } else {
            StatusKind::Failed
        };
        (kind, format!("{:?}", capability.status).to_lowercase())
    } else if app.ops.overview.observability.loading {
        (StatusKind::Idle, "checking…".to_string())
    } else {
        (StatusKind::Idle, "unavailable".to_string())
    };
    let stream_kind = match app.ops.stream.status {
        StreamStatus::Connected | StreamStatus::Connecting | StreamStatus::Reconnecting { .. } => {
            StatusKind::Running
        }
        StreamStatus::Failed(_) => StatusKind::Failed,
        StreamStatus::Disconnected => StatusKind::Idle,
    };
    vec![
        overview_status_line("Deployment", deployment.0, deployment.1),
        overview_status_line(
            "Local server",
            server_status_kind(app.server.run.status),
            app.server.run.status.title(),
        ),
        overview_status_line("Collector", collector.0, collector.1),
        overview_status_line(
            "Stream",
            stream_kind,
            format!(
                "{} · {} unread",
                app.ops.stream.status.label(),
                app.ops.stream.unread
            ),
        ),
    ]
}

fn overview_status_line(
    label: impl Into<String>,
    kind: StatusKind,
    value: impl Into<String>,
) -> Line<'static> {
    let value = value.into();
    let mut spans = vec![Span::styled(
        fit(&label.into(), 14),
        Style::default().fg(theme().text_muted),
    )];
    spans.extend(
        StatusMarker {
            kind,
            label: &value,
        }
        .spans(&theme()),
    );
    Line::from(spans)
}

fn render_overview_issues(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let chrome = PaneChrome { area };
    render_ops_route_header(frame, area, app);
    let body = chrome.body_area(area);
    let content = chrome.content_area(body);
    let issues = app.overview_issues();
    if issues.is_empty() {
        render_metrics_notice(
            frame,
            content,
            NoticeKind::Empty,
            "No actionable issues detected",
        );
        chrome.render_body_boundary(frame, body, &theme());
        return;
    }
    let detail_height = if content.height >= 6 { 3 } else { 0 };
    let [list, detail] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(detail_height)])
        .areas(content);
    let visible = list.height.max(1) as usize;
    let start = app
        .ops
        .overview
        .selected_issue
        .saturating_sub(visible.saturating_sub(1) / 2)
        .min(issues.len().saturating_sub(visible));
    let lines = issues
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .enumerate()
        .map(|(visible_index, (index, issue))| {
            app.geometry.add_region(
                RegionKind::OverviewIssue(index),
                Rect::new(
                    list.x,
                    list.y.saturating_add(visible_index as u16),
                    list.width,
                    1,
                ),
            );
            metric_selection_line(
                issue.title.clone(),
                index == app.ops.overview.selected_issue,
                list.width,
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).style(surface_style()), list);
    if detail.height > 0
        && let Some(issue) = issues.get(app.ops.overview.selected_issue)
    {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    issue.detail.clone(),
                    Style::default().fg(theme().text_secondary),
                )),
                overview_muted_line("Enter opens the owning Ops destination"),
            ])
            .style(surface_style())
            .wrap(Wrap { trim: true }),
            detail,
        );
    }
    chrome.render_body_boundary(frame, body, &theme());
}

fn overview_muted_line(value: impl Into<String>) -> Line<'static> {
    Line::from(Span::styled(
        value.into(),
        Style::default().fg(theme().text_muted),
    ))
}

fn render_ops_stream(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let chrome = PaneChrome { area };
    let target = app.ops.current_stream().or(app.ops.stream.target.as_ref());
    let mut status_lines = vec![stream_status_line(app, target, area.width as usize)];
    if let StreamStatus::Reconnecting {
        attempt,
        delay,
        error,
    } = &app.ops.stream.status
    {
        let detail = match error {
            Some(error) => format!(
                "attempt {attempt} · retry in {:.2}s · {}",
                delay.as_secs_f64(),
                plain_tui_text(error)
            ),
            None => format!(
                "attempt {attempt} · retry in {:.2}s · connection closed",
                delay.as_secs_f64()
            ),
        };
        status_lines.push(Line::from(Span::styled(
            fit(&detail, area.width as usize),
            Style::default().fg(theme().text_muted),
        )));
    } else if let StreamStatus::Failed(error) = &app.ops.stream.status {
        status_lines.push(Line::from(Span::styled(
            fit(&plain_tui_text(error), area.width as usize),
            Style::default().fg(theme().error),
        )));
    }
    let status_height = status_lines
        .len()
        .min(area.height.saturating_sub(1) as usize) as u16;
    render_ops_route_header(frame, area, app);
    let target_available = target.is_some();
    let related_links = [
        (
            RelatedTarget::Destination(OpsDestination::Agents),
            "Agent",
            target_available,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Oplog),
            "Oplog",
            target_available,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Metrics),
            "Metrics",
            target_available,
        ),
    ];
    let outer_body = chrome.body_area(area);
    let [status_row, related_row, body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(status_height),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(outer_body);
    let status = chrome.content_area(status_row);
    frame.render_widget(Paragraph::new(status_lines).style(surface_style()), status);
    render_ops_related_links(frame, related_row, app, &related_links);

    let pane_layout = PaneLayout::horizontal(body, &[1]);
    let content_length = app.ops.stream.events.len().max(1);
    let Some(region) = pane_layout.regions(&[content_length]).into_iter().next() else {
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    };
    app.geometry.add_region(RegionKind::OpsStream, body);
    let viewport_height = region.content_area.height as usize;
    let range = app.ops.stream.visible_range(viewport_height);
    let lines = if app.ops.stream.events.is_empty() {
        let (kind, message) = if target.is_none() {
            (
                NoticeKind::Empty,
                "Select one exact Agent in Agents, then use ctrl+k to connect",
            )
        } else if matches!(app.ops.stream.status, StreamStatus::Connecting) {
            (NoticeKind::Info, "Connecting to the selected Agent")
        } else {
            (
                NoticeKind::Empty,
                "No buffered events · use ctrl+k to connect",
            )
        };
        vec![Notice { kind, message }.line(&theme())]
    } else {
        app.ops
            .stream
            .events
            .range(range.clone())
            .map(|item| stream_item_line(item, region.content_area.width as usize))
            .collect()
    };
    frame.render_widget(
        Paragraph::new(lines).style(surface_style()),
        region.content_area,
    );
    if let Some(slot) = region.scrollbar {
        let mut state = ScrollbarState::new(app.ops.stream.events.len())
            .position(range.start)
            .viewport_content_length(viewport_height);
        render_scrollbar(frame, slot, &mut state, &theme());
        app.geometry
            .add_region(RegionKind::Scrollbar(ScrollbarTarget::OpsStream), slot.area);
    }
    pane_layout.render_body_boundaries(frame, &[region], &theme());
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn stream_status_line(
    app: &TuiApp,
    route_target: Option<&AgentIdentity>,
    width: usize,
) -> Line<'static> {
    let visual = theme();
    let status_color = match app.ops.stream.status {
        StreamStatus::Connected => visual.success,
        StreamStatus::Connecting | StreamStatus::Reconnecting { .. } => visual.accent_hover,
        StreamStatus::Failed(_) => visual.error,
        StreamStatus::Disconnected => visual.text_muted,
    };
    let target = route_target
        .map(|target| format!("{}/{}", target.component, target.agent_id))
        .unwrap_or_else(|| "one exact Agent required".to_string());
    let summary = format!(
        "{} · {}/{} events · {} unread · {} server missed · {} local dropped · {} / {}",
        if app.ops.stream.follow {
            "Follow"
        } else {
            "Paused"
        },
        app.ops.stream.events.len(),
        stream::MAX_EVENTS,
        app.ops.stream.unread,
        app.ops.stream.server_missed,
        app.ops.stream.locally_dropped,
        format_bytes(app.ops.stream.buffered_bytes),
        format_bytes(stream::MAX_BYTES),
    );
    let prefix = format!("[{}] ", app.ops.stream.status.label());
    let suffix = format!("{target} · {summary}");
    Line::from(vec![
        Span::styled(prefix, Style::default().fg(status_color)),
        Span::styled(
            fit(
                &suffix,
                width.saturating_sub(app.ops.stream.status.label().len() + 3),
            ),
            Style::default().fg(visual.text_secondary),
        ),
    ])
}

fn stream_item_line(item: &AgentStreamItem, width: usize) -> Line<'static> {
    let visual = theme();
    let timestamp = item.timestamp().to_string();
    let timestamp = timestamp
        .split_once('T')
        .map(|(_, time)| time.trim_end_matches('Z'))
        .unwrap_or(timestamp.as_str());
    let (kind, message, color) = match item {
        AgentStreamItem::Stdout { message, .. } => ("OUT", message.clone(), visual.text),
        AgentStreamItem::Stderr { message, .. } => ("ERR", message.clone(), visual.error),
        AgentStreamItem::Log {
            level,
            context,
            message,
            ..
        } => {
            let color = match level {
                LogLevel::Trace | LogLevel::Debug => visual.text_muted,
                LogLevel::Info => visual.info,
                LogLevel::Warn => visual.accent_hover,
                LogLevel::Error | LogLevel::Critical => visual.error,
            };
            ("LOG", format!("{} [{}] {message}", level, context), color)
        }
        AgentStreamItem::InvocationStarted {
            function,
            invocation_id,
            ..
        } => (
            "CALL",
            format!("started {function} · {invocation_id}"),
            visual.accent_hover,
        ),
        AgentStreamItem::InvocationFinished {
            function,
            invocation_id,
            ..
        } => (
            "CALL",
            format!("finished {function} · {invocation_id}"),
            visual.success,
        ),
        AgentStreamItem::PluginError {
            plugin_name,
            message,
            ..
        } => ("PLUGIN", format!("{plugin_name} · {message}"), visual.error),
        AgentStreamItem::SnapshotRecoverySucceeded { snapshot_index, .. } => (
            "RECOVER",
            format!("loaded snapshot from oplog index {snapshot_index}"),
            visual.success,
        ),
        AgentStreamItem::SnapshotRecoveryFailed {
            snapshot_index,
            error,
            ..
        } => (
            "RECOVER",
            format!("snapshot {snapshot_index} failed · {error}"),
            visual.error,
        ),
        AgentStreamItem::ServerLagged { missed, .. } => (
            "LAG",
            format!("server reports {missed} missed events"),
            visual.accent_hover,
        ),
        AgentStreamItem::StreamClosed { .. } => {
            ("STREAM", "connection closed".to_string(), visual.text_muted)
        }
        AgentStreamItem::StreamError { error, .. } => (
            "STREAM",
            format!("connection error · {error}"),
            visual.error,
        ),
    };
    let message = message.replace(['\r', '\n'], " ↵ ");
    let prefix = format!("{timestamp:<12} {kind:<7} ");
    Line::from(vec![
        Span::styled(prefix.clone(), Style::default().fg(visual.text_muted)),
        Span::styled(
            fit(&message, width.saturating_sub(prefix.chars().count())),
            Style::default().fg(color),
        ),
    ])
}

fn format_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024 * 1024) as f64)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn render_ops_oplog(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let chrome = PaneChrome { area };
    render_ops_route_header(frame, area, app);
    let outer_body = chrome.body_area(area);
    let [related_row, controls_row, query_row, map_row, body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(outer_body);
    let controls = chrome.content_area(controls_row);
    let query_bar = chrome.content_area(query_row);
    let representation = app.ops.oplog.representation;
    let representation_choices = [
        ControlChoice {
            label: "Grouped",
            selected: representation == OplogRepresentation::Grouped,
        },
        ControlChoice {
            label: "Entries",
            selected: representation == OplogRepresentation::Entries,
        },
    ];
    let order_choices = [
        ControlChoice {
            label: "Newest",
            selected: app.ops.oplog.order == OplogOrder::Newest,
        },
        ControlChoice {
            label: "Oldest",
            selected: app.ops.oplog.order == OplogOrder::Oldest,
        },
    ];
    let input_choices = [
        ControlChoice {
            label: "Loaded",
            selected: app.ops.oplog.input_kind == OplogInputKind::Loaded,
        },
        ControlChoice {
            label: "Server",
            selected: app.ops.oplog.input_kind == OplogInputKind::Server,
        },
    ];
    let groups = [
        ControlGroup {
            label: "View",
            choices: &representation_choices,
        },
        ControlGroup {
            label: "Order",
            choices: &order_choices,
        },
        ControlGroup {
            label: "Find",
            choices: &input_choices,
        },
    ];
    let (load_label, load_tone) = if app.ops.oplog.loading {
        (Some("loading"), PaneStatusTone::Loading)
    } else if app.ops.oplog.stopped {
        (Some("stopped"), PaneStatusTone::Idle)
    } else if app.ops.oplog.paused {
        (Some("more available"), PaneStatusTone::Active)
    } else {
        (None, PaneStatusTone::Idle)
    };
    if let Some(label) = load_label {
        PaneHeaderStatus {
            label,
            tone: load_tone,
        }
        .render(frame, area, &theme());
    }
    let oplog_scope = app.ops_handoff_scope();
    let selected_agent = app.related_exact_agent().is_some();
    let related_links = [
        (
            RelatedTarget::Destination(OpsDestination::Agents),
            "Agent",
            selected_agent,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Metrics),
            "Metrics",
            !oplog_scope.is_empty() && oplog_scope.len() <= oplog::HARD_AGENT_LIMIT,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Stream),
            "Stream",
            app.related_stream_available(),
        ),
    ];
    render_ops_related_links(frame, related_row, app, &related_links);
    let scan_progress = app
        .ops
        .oplog
        .progress
        .iter()
        .filter_map(|progress| {
            progress
                .scanned_through_index
                .map(|scanned| (scanned, progress.last_index))
        })
        .max_by_key(|(scanned, _)| *scanned)
        .map(|(scanned, last)| format!("Scan #{scanned}/#{last}"))
        .unwrap_or_default();
    let scan_bound = if app
        .ops
        .oplog
        .progress
        .iter()
        .any(|progress| progress.scan_limit_reached && progress.has_more)
    {
        "bounded"
    } else {
        ""
    };
    let time_filter = match (
        app.ops.oplog.applied_query.from,
        app.ops.oplog.applied_query.to,
    ) {
        (Some(from), Some(to)) => format!(
            "Time {}→{}",
            from.strftime("%H:%M:%S%.3fZ"),
            to.strftime("%H:%M:%S%.3fZ")
        ),
        (Some(from), None) => format!("From {}", from.strftime("%H:%M:%S%.3fZ")),
        (None, Some(to)) => format!("To {}", to.strftime("%H:%M:%S%.3fZ")),
        (None, None) => String::new(),
    };
    let scope_status = match app.ops.oplog.agents.as_slice() {
        [agent] => format!(
            "Agent {}",
            fit_middle(&format!("{}/{}", agent.component, agent.agent_id), 42)
        ),
        agents => format!("Scope {} Agents", agents.len()),
    };
    let control_status = [
        Some(scope_status),
        (!app.ops.oplog.loaded_filter.is_empty()).then(|| {
            format!(
                "Matches {}/{} loaded",
                oplog::filtered_entries(&app.ops.oplog.entries, &app.ops.oplog.loaded_filter).len(),
                app.ops.oplog.entries.len()
            )
        }),
        app.ops
            .oplog
            .applied_query
            .active()
            .then_some("Sparse server hits".to_string()),
        (!time_filter.is_empty()).then_some(time_filter),
        (!scan_progress.is_empty()).then_some(scan_progress),
        (!scan_bound.is_empty()).then_some(scan_bound.to_string()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("   ");
    render_ops_control_strip(frame, controls, app, &groups, Some(&control_status));
    let query_state = match app.ops.oplog.input_kind {
        OplogInputKind::Loaded => "(loaded only)",
        OplogInputKind::Server if app.ops.oplog.query == app.ops.oplog.applied_query.text => {
            "(applied)"
        }
        OplogInputKind::Server => "[enter to run]",
    };
    let status_width = (UnicodeWidthStr::width(query_state) + 3)
        .min(query_bar.width.saturating_sub(1) as usize) as u16;
    let [query_input, query_status] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(1), Constraint::Length(status_width)])
        .areas(query_bar);
    let (input, placeholder) = match app.ops.oplog.input_kind {
        OplogInputKind::Loaded => (
            app.ops.oplog.loaded_filter.as_str(),
            "filter loaded entries (ctrl+s for server search)",
        ),
        OplogInputKind::Server => (
            app.ops.oplog.query.as_str(),
            "search the server (ctrl+f for loaded filter)",
        ),
    };
    let search = SearchInput {
        query: input,
        placeholder,
    };
    frame.render_widget(
        Paragraph::new(search.line(query_input.width as usize, &theme())).style(surface_style()),
        query_input,
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            query_state.to_string(),
            Style::default().fg(theme().text_muted),
        ))
        .style(surface_style()),
        query_status,
    );
    if app.mode == InteractionMode::OplogFilter && query_input.width > 0 {
        frame.set_cursor_position(Position::new(
            query_input
                .x
                .saturating_add(search.cursor_column(query_input.width as usize) as u16),
            query_input.y,
        ));
    }
    render_oplog_map(frame, chrome.content_area(map_row), app);

    if let Some(error) = &app.ops.oplog.error {
        render_metrics_notice(frame, chrome.content_area(body), NoticeKind::Warning, error);
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    if app.ops.oplog.loading && app.ops.oplog.entries.is_empty() {
        render_metrics_notice(
            frame,
            chrome.content_area(body),
            NoticeKind::Info,
            "Loading durable Agent oplog…",
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    if app.ops.oplog.entries.is_empty() {
        render_metrics_notice(
            frame,
            chrome.content_area(body),
            NoticeKind::Empty,
            "No oplog entries in this scope",
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }

    let warning_rows = usize::from(app.ops.oplog.agents.len() > oplog::SOFT_AGENT_LIMIT)
        + usize::from(!app.ops.oplog.failures.is_empty());
    let [notices, content] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(warning_rows.min(u16::MAX as usize) as u16),
            Constraint::Min(1),
        ])
        .areas(body);
    let mut notice_lines = Vec::new();
    if app.ops.oplog.agents.len() > oplog::SOFT_AGENT_LIMIT {
        notice_lines.push(
            Notice {
                kind: NoticeKind::Warning,
                message: "Large Oplog scope: 100 entries are read per Agent and batch",
            }
            .line(&theme()),
        );
    }
    if !app.ops.oplog.failures.is_empty() {
        let first = &app.ops.oplog.failures[0];
        let message = format!(
            "Partial result: {} Agent(s) failed; first {}: {}",
            app.ops.oplog.failures.len(),
            first.agent_id,
            plain_tui_text(&first.message)
        );
        notice_lines.push(
            Notice {
                kind: NoticeKind::Warning,
                message: &message,
            }
            .line(&theme()),
        );
    }
    frame.render_widget(
        Paragraph::new(notice_lines).style(surface_style()),
        chrome.content_area(notices),
    );

    render_oplog_explorer(frame, content, app, chrome);
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_oplog_map(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    app.geometry.remove_region(RegionKind::OplogMap);
    app.geometry.add_region(RegionKind::OplogMap, area);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let labels = oplog_list_labels(app);
    let prefix = "loaded map ";
    let prefix_width = UnicodeWidthStr::width(prefix).min(area.width as usize);
    let available = area.width as usize - prefix_width;
    let visual = theme();
    let mut spans = vec![Span::styled(
        fit(prefix, prefix_width),
        Style::default().fg(visual.text_muted),
    )];
    let selected_cell = app
        .ops
        .oplog
        .selected
        .saturating_mul(available.saturating_sub(1))
        .checked_div(labels.len().saturating_sub(1).max(1))
        .unwrap_or(0)
        .min(available.saturating_sub(1));
    for cell in 0..available {
        let index = cell
            .saturating_mul(labels.len().saturating_sub(1))
            .checked_div(available.saturating_sub(1).max(1))
            .unwrap_or(0)
            .min(labels.len().saturating_sub(1));
        let label = labels.get(index);
        let selected = !labels.is_empty() && cell == selected_cell;
        let color = label
            .map(|label| match label.category {
                crate::model::agent::oplog::OplogEntryCategory::Invocation => visual.accent,
                crate::model::agent::oplog::OplogEntryCategory::HostCall => visual.info,
                crate::model::agent::oplog::OplogEntryCategory::Log => visual.success,
                crate::model::agent::oplog::OplogEntryCategory::Failure => visual.error,
                crate::model::agent::oplog::OplogEntryCategory::Trace => visual.marker,
                crate::model::agent::oplog::OplogEntryCategory::State => visual.text_secondary,
                crate::model::agent::oplog::OplogEntryCategory::Lifecycle => visual.accent_hover,
                crate::model::agent::oplog::OplogEntryCategory::Other => visual.text_muted,
            })
            .unwrap_or(visual.text_faint);
        spans.push(Span::styled(
            if selected { "┃" } else { "━" },
            Style::default().fg(color),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(surface_style()),
        area,
    );
}

fn render_oplog_explorer(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, chrome: PaneChrome) {
    let pane_state = app.ops_pane_layout();
    let (list_pane, divider, details_pane) = layout::ops_pane_regions(
        area,
        app.ops.oplog.details_visible,
        pane_state.placement,
        pane_state.primary_ratio,
    );
    app.geometry.remove_region(RegionKind::OpsDetails);
    app.geometry.remove_region(RegionKind::OpsDetailsSplit);
    app.geometry.add_region(RegionKind::OpsList, list_pane);
    if let Some(details_pane) = details_pane {
        app.geometry
            .add_region(RegionKind::OpsDetails, details_pane);
    }
    if let Some(divider) = divider {
        app.geometry
            .add_region(RegionKind::OpsDetailsSplit, divider);
        chrome.render_dividers(frame, &[divider], &theme());
    }

    let [list_header, list_body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(list_pane);
    let list_title = match app.ops.oplog.representation {
        OplogRepresentation::Grouped if app.ops.oplog.applied_query.active() => {
            "Search hits · explicit links only"
        }
        OplogRepresentation::Grouped => "Journal",
        OplogRepresentation::Entries => "Entries",
    };
    chrome.render_header(
        frame,
        list_pane,
        list_title,
        if details_pane.is_none() || app.ops.oplog.focus == OplogFocus::List {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let labels = oplog_list_labels(app);
    PaneHeaderStatus {
        label: &format!("{} visible", labels.len()),
        tone: PaneStatusTone::Idle,
    }
    .render(frame, list_header, &theme());
    let list_region = chrome.region(list_body, labels.len());
    app.ops
        .oplog
        .list_viewport_height
        .set(list_region.content_area.height);
    app.ops.oplog.reveal_selection(labels.len());
    let start = app.ops.oplog.list_first_visible.get();
    let lines = labels
        .iter()
        .enumerate()
        .skip(start)
        .take(list_region.content_area.height as usize)
        .map(|(index, label)| {
            oplog_selection_line(
                label,
                index,
                index == app.ops.oplog.selected,
                list_region.content_area.width,
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines).style(surface_style()),
        list_region.content_area,
    );
    if let Some(slot) = list_region.scrollbar {
        let mut state = ScrollbarState::new(labels.len())
            .position(app.ops.oplog.selected.min(labels.len().saturating_sub(1)))
            .viewport_content_length(list_region.content_area.height as usize);
        render_scrollbar(frame, slot, &mut state, &theme());
        app.geometry
            .add_region(RegionKind::Scrollbar(ScrollbarTarget::OpsList), slot.area);
    }
    chrome.render_body_boundary(frame, list_body, &theme());

    if let Some(details_pane) = details_pane {
        let [details_header, details_body] = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .areas(details_pane);
        let details_title = match app.ops.oplog.representation {
            OplogRepresentation::Grouped => "Group details",
            OplogRepresentation::Entries => "Entry details",
        };
        chrome.render_header(
            frame,
            details_pane,
            details_title,
            if app.ops.oplog.focus == OplogFocus::Details {
                PaneFocus::Active
            } else {
                PaneFocus::Idle
            },
            &theme(),
        );
        let mut detail_lines =
            build_oplog_detail_lines(app, chrome.content_area(details_body).width);
        let mut detail_region = chrome.region(details_body, detail_lines.len());
        if detail_region.scrollbar.is_some() {
            detail_lines = build_oplog_detail_lines(app, detail_region.content_area.width);
            detail_region = chrome.region(details_body, detail_lines.len());
        }
        app.ops.oplog.details_content_height.set(detail_lines.len());
        app.ops
            .oplog
            .details_viewport_height
            .set(detail_region.content_area.height as usize);
        ScrollableDocument {
            lines: &detail_lines,
            offset: app.ops.oplog.details_scroll,
        }
        .render(frame, detail_region, &theme());
        if let Some(slot) = detail_region.scrollbar {
            app.geometry.add_region(
                RegionKind::Scrollbar(ScrollbarTarget::OpsDetails),
                slot.area,
            );
        }
        chrome.render_body_boundary(frame, details_body, &theme());
        debug_assert_eq!(
            details_header,
            Rect {
                height: details_pane.height.min(1),
                ..details_pane
            }
        );
    }
}

struct OplogListLabel {
    text: String,
    category: crate::model::agent::oplog::OplogEntryCategory,
    context_only: bool,
}

fn oplog_list_labels(app: &TuiApp) -> Vec<OplogListLabel> {
    match app.ops.oplog.representation {
        OplogRepresentation::Grouped => app
            .oplog_groups()
            .into_iter()
            .map(|group| {
                let identity = if app.ops.oplog.agents.len() > 1 {
                    fit_middle(&format!("{}/{}", group.component, group.agent_id), 32)
                } else {
                    String::new()
                };
                let anchor = format!("#{:05}", group.first_index);
                let count = if group.entry_count > 1 {
                    format!(" · {}×", group.entry_count)
                } else {
                    String::new()
                };
                let status = group
                    .status
                    .label()
                    .map(|label| format!(" · {label}"))
                    .unwrap_or_default();
                let summary = if group.summary.is_empty() {
                    group.kinds.join(" → ")
                } else {
                    group.summary
                };
                let branch = match group.depth {
                    0 => "",
                    1 => "└─ ",
                    _ => "  └─ ",
                };
                let identity = if !identity.is_empty() {
                    format!("{identity} · ")
                } else {
                    Default::default()
                };
                OplogListLabel {
                    text: format!(
                        "{branch}{anchor}  {}  [{:<9}] {identity}{}{}{status}",
                        group.timestamp,
                        group.category.label(),
                        summary,
                        count,
                    ),
                    category: group.category,
                    context_only: group.context_only,
                }
            })
            .collect(),
        OplogRepresentation::Entries => app
            .oplog_filtered_entries()
            .into_iter()
            .map(|entry| {
                let identity = if app.ops.oplog.agents.len() > 1 {
                    fit_middle(&format!("{}/{}", entry.component, entry.agent_id), 32)
                } else {
                    String::new()
                };
                let summary = entry.presentation.summary();
                let tags = entry.presentation.tags();
                let suffix = [
                    (!summary.is_empty()).then_some(summary),
                    (!tags.is_empty()).then_some(tags.join(" · ")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                let identity = if !identity.is_empty() {
                    format!("{identity} · ")
                } else {
                    Default::default()
                };
                OplogListLabel {
                    text: format!(
                        "#{:05}  {}  [{:<9}] {identity}{}{}",
                        entry.presentation.index,
                        entry.presentation.timestamp,
                        entry.presentation.category().label(),
                        entry.presentation.kind,
                        if !suffix.is_empty() {
                            format!(" · {suffix}")
                        } else {
                            Default::default()
                        },
                    ),
                    category: entry.presentation.category(),
                    context_only: false,
                }
            })
            .collect(),
    }
}

pub(super) fn fit_middle(value: &str, width: usize) -> String {
    if UnicodeWidthStr::width(value) <= width {
        return value.to_string();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".to_string();
    }
    let left_width = (width - 1) / 2;
    let right_width = width - 1 - left_width;
    let mut left = String::new();
    let mut used = 0usize;
    for character in value.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used.saturating_add(character_width) > left_width {
            break;
        }
        left.push(character);
        used = used.saturating_add(character_width);
    }
    let mut right = Vec::new();
    used = 0;
    for character in value.chars().rev() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used.saturating_add(character_width) > right_width {
            break;
        }
        right.push(character);
        used = used.saturating_add(character_width);
    }
    right.reverse();
    format!("{left}…{}", right.into_iter().collect::<String>())
}

fn oplog_selection_line(
    label: &OplogListLabel,
    index: usize,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let visual = theme();
    let background = match (selected, index % 2) {
        (true, 0) => visual.table_selected_even_background,
        (true, _) => visual.table_selected_odd_background,
        (false, 0) => visual.table_even_background,
        (false, _) => visual.table_odd_background,
    };
    let marker_width = width.min(2) as usize;
    let label_width = width as usize - marker_width;
    Line::from(vec![
        Span::styled(
            fit(if selected { "▌" } else { "" }, marker_width),
            Style::default()
                .fg(if selected {
                    visual.accent
                } else {
                    visual.text_muted
                })
                .bg(background),
        ),
        Span::styled(
            fit(&label.text, label_width),
            Style::default()
                .fg(if selected {
                    visual.table_selection_text
                } else if label.context_only {
                    visual.text_muted
                } else {
                    match label.category {
                        crate::model::agent::oplog::OplogEntryCategory::Invocation => visual.accent,
                        crate::model::agent::oplog::OplogEntryCategory::HostCall => visual.info,
                        crate::model::agent::oplog::OplogEntryCategory::Log => visual.success,
                        crate::model::agent::oplog::OplogEntryCategory::Failure => visual.error,
                        crate::model::agent::oplog::OplogEntryCategory::Trace => visual.marker,
                        crate::model::agent::oplog::OplogEntryCategory::State => visual.text,
                        crate::model::agent::oplog::OplogEntryCategory::Lifecycle => {
                            visual.accent_hover
                        }
                        crate::model::agent::oplog::OplogEntryCategory::Other => {
                            visual.text_secondary
                        }
                    }
                })
                .bg(background),
        ),
    ])
}

fn build_oplog_detail_lines(app: &TuiApp, width: u16) -> Vec<Line<'static>> {
    match app.ops.oplog.representation {
        OplogRepresentation::Grouped => {
            let groups = app.oplog_groups();
            let Some(group) = groups.get(app.ops.oplog.selected) else {
                return oplog_empty_detail_lines();
            };
            let entries = app
                .ops
                .oplog
                .entries
                .iter()
                .filter(|entry| {
                    entry.component == group.component
                        && entry.agent_id == group.agent_id
                        && group.entry_indices.contains(&entry.presentation.index)
                })
                .collect::<Vec<_>>();
            let mut lines = vec![
                SectionHeading {
                    title: "Journal group",
                    detail: Some(&format!("{} exact entries", entries.len())),
                }
                .line(&theme()),
                Line::default(),
            ];
            push_oplog_identity_lines(&mut lines, &group.component, &group.agent_id, width);
            let anchor = match &group.group {
                Some(OplogEntryGroupKey::OplogIndex(index)) => format!("oplog #{index}"),
                Some(OplogEntryGroupKey::Span(span)) => format!("span {span}"),
                None => format!("entry #{}", group.first_index),
            };
            for (label, value) in [
                ("Anchor", anchor),
                ("Timestamp", group.timestamp.clone()),
                ("Category", group.category.label().to_string()),
                ("Kinds", group.kinds.join(" → ")),
                ("Summary", group.summary.clone()),
            ] {
                lines.push(
                    FieldRow {
                        label,
                        value: &value,
                        label_width: 10,
                    }
                    .line(&theme()),
                );
            }
            for entry in entries {
                push_oplog_entry_lines(&mut lines, entry, width);
            }
            lines
        }
        OplogRepresentation::Entries => {
            let visible = app.oplog_filtered_entries();
            let Some(entry) = visible.get(app.ops.oplog.selected) else {
                return oplog_empty_detail_lines();
            };
            let mut lines = vec![
                SectionHeading {
                    title: "Exact oplog entry",
                    detail: Some(&format!("#{}", entry.presentation.index)),
                }
                .line(&theme()),
                Line::default(),
            ];
            push_oplog_identity_lines(&mut lines, &entry.component, &entry.agent_id, width);
            lines.push(
                FieldRow {
                    label: "Category",
                    value: entry.presentation.category().label(),
                    label_width: 10,
                }
                .line(&theme()),
            );
            let summary = entry.presentation.summary();
            if !summary.is_empty() {
                lines.push(
                    FieldRow {
                        label: "Summary",
                        value: &summary,
                        label_width: 10,
                    }
                    .line(&theme()),
                );
            }
            let tags = entry.presentation.tags().join(" · ");
            if !tags.is_empty() {
                lines.push(
                    FieldRow {
                        label: "Tags",
                        value: &tags,
                        label_width: 10,
                    }
                    .line(&theme()),
                );
            }
            lines.push(
                FieldRow {
                    label: "Kind",
                    value: &entry.presentation.kind,
                    label_width: 10,
                }
                .line(&theme()),
            );
            lines.push(
                FieldRow {
                    label: "Timestamp",
                    value: &entry.presentation.timestamp.to_string(),
                    label_width: 10,
                }
                .line(&theme()),
            );
            if let Some(attribution) = &entry.presentation.attribution {
                lines.push(Line::default());
                lines.push(
                    SectionHeading {
                        title: "Attribution",
                        detail: None,
                    }
                    .line(&theme()),
                );
                let attribution = serde_json::to_value(attribution).unwrap_or(Value::Null);
                lines.extend(
                    JsonDocument {
                        value: &attribution,
                    }
                    .lines(width, &theme()),
                );
            }
            lines.push(Line::default());
            lines.push(
                SectionHeading {
                    title: "Payload",
                    detail: None,
                }
                .line(&theme()),
            );
            lines.extend(
                JsonDocument {
                    value: &entry.presentation.detail,
                }
                .lines(width, &theme()),
            );
            lines
        }
    }
}

fn oplog_empty_detail_lines() -> Vec<Line<'static>> {
    vec![
        Notice {
            kind: NoticeKind::Empty,
            message: "Select an oplog row to inspect it",
        }
        .line(&theme()),
    ]
}

fn push_oplog_identity_lines(
    lines: &mut Vec<Line<'static>>,
    component: &str,
    agent_id: &str,
    width: u16,
) {
    lines.push(
        FieldRow {
            label: "Component",
            value: component,
            label_width: 10,
        }
        .line(&theme()),
    );
    let value_width = width.saturating_sub(12) as usize;
    let formatted = format_agent_id_for_terminal(agent_id, false, Some(value_width.max(1)));
    for (index, line) in formatted.lines().enumerate() {
        let mut spans = vec![
            Span::styled(
                if index == 0 {
                    fit("AgentID", 10)
                } else {
                    " ".repeat(10)
                },
                Style::default().fg(theme().text_muted),
            ),
            Span::raw("  "),
        ];
        spans.extend(agent_id_line_spans(line));
        lines.push(Line::from(spans));
    }
}

fn push_oplog_entry_lines(lines: &mut Vec<Line<'static>>, entry: &oplog::OplogEntry, width: u16) {
    lines.push(Line::default());
    lines.push(
        SectionHeading {
            title: &format!("#{} {}", entry.presentation.index, entry.presentation.kind),
            detail: Some(&entry.presentation.timestamp.to_string()),
        }
        .line(&theme()),
    );
    let summary = entry.presentation.summary();
    if !summary.is_empty() {
        lines.push(
            FieldRow {
                label: "Summary",
                value: &summary,
                label_width: 10,
            }
            .line(&theme()),
        );
    }
    let tags = entry.presentation.tags().join(" · ");
    if !tags.is_empty() {
        lines.push(
            FieldRow {
                label: "Tags",
                value: &tags,
                label_width: 10,
            }
            .line(&theme()),
        );
    }
    if let Some(attribution) = &entry.presentation.attribution {
        lines.push(
            FieldRow {
                label: "Owner",
                value: match attribution {
                    golem_common::model::oplog::PublicOplogEntryAttribution::Agent(_) => "agent",
                    golem_common::model::oplog::PublicOplogEntryAttribution::Entity(_) => "entity",
                },
                label_width: 10,
            }
            .line(&theme()),
        );
    }
    lines.extend(
        JsonDocument {
            value: &entry.presentation.detail,
        }
        .lines(width, &theme()),
    );
}

fn render_ops_metrics(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let chrome = PaneChrome { area };
    chrome.render_header(frame, area, "Metrics", PaneFocus::Active, &theme());
    if app.ops.metrics.loading {
        PaneHeaderStatus {
            label: "refreshing",
            tone: PaneStatusTone::Loading,
        }
        .render(frame, area, &theme());
    }
    let exact_agent = app.related_exact_agent().is_some();
    let related_links = [
        (
            RelatedTarget::Destination(OpsDestination::Agents),
            "Agent",
            exact_agent,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Oplog),
            "Oplog",
            app.metric_sample_oplog_target().is_ok(),
        ),
        (
            RelatedTarget::Destination(OpsDestination::Stream),
            "Stream",
            app.related_stream_available(),
        ),
    ];
    let outer_body = chrome.body_area(area);
    let [related_row, controls_row, body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(outer_body);
    render_ops_related_links(frame, related_row, app, &related_links);
    let controls = chrome.content_area(controls_row);
    let mode_choices = [
        ControlChoice {
            label: "Dashboard",
            selected: app.ops.metrics.mode == MetricsMode::Dashboard,
        },
        ControlChoice {
            label: "Explore",
            selected: app.ops.metrics.mode == MetricsMode::Explore,
        },
    ];
    let source_choices = [
        ControlChoice {
            label: "Agents",
            selected: app.ops.metrics.source
                == crate::model::local_observability::LocalMetricSource::Agents,
        },
        ControlChoice {
            label: "Server",
            selected: app.ops.metrics.source
                == crate::model::local_observability::LocalMetricSource::Services,
        },
    ];
    let state_choices = [
        ControlChoice {
            label: "Live",
            selected: app.ops.metrics.live,
        },
        ControlChoice {
            label: "Paused",
            selected: !app.ops.metrics.live,
        },
    ];
    let groups = [
        ControlGroup {
            label: "View",
            choices: &mode_choices,
        },
        ControlGroup {
            label: "Source",
            choices: &source_choices,
        },
        ControlGroup {
            label: "State",
            choices: &state_choices,
        },
    ];
    let freshness = app
        .ops
        .metrics
        .dashboard
        .as_ref()
        .and_then(|dashboard| dashboard.freshest_sample_unix_nanos)
        .map(metric_freshness_label)
        .map(|freshness| format!("Freshness {freshness}"))
        .unwrap_or_default();
    let mut status = format!(
        "Scope {}   Time {}",
        app.ops.metrics.scope_label(),
        app.ops.metrics.range.label()
    );
    if !freshness.is_empty() {
        status.push_str("   ");
        status.push_str(&freshness);
    }
    render_ops_control_strip(frame, controls, app, &groups, Some(&status));

    if let Some(error) = &app.ops.metrics.error {
        render_metrics_notice(frame, body, NoticeKind::Warning, error);
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    if let Some(capability) = &app.ops.metrics.capability
        && capability.status != crate::model::local_observability::LocalObservabilityStatus::Ready
    {
        render_metrics_notice(
            frame,
            body,
            NoticeKind::Info,
            capability
                .message
                .as_deref()
                .unwrap_or("Local metrics collection is unavailable"),
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    if app.ops.metrics.families.is_empty() && app.ops.metrics.mode == MetricsMode::Explore {
        let message = if app.ops.metrics.loading {
            "Loading metric families…"
        } else {
            "No samples in the last 15 minutes. New local deployments are attached automatically; existing deployments begin exporting after their next deploy."
        };
        render_metrics_notice(frame, body, NoticeKind::Info, message);
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }

    if app.ops.metrics.mode == MetricsMode::Dashboard {
        if app.ops.metrics.dashboard.is_none() {
            render_metrics_notice(
                frame,
                body,
                NoticeKind::Info,
                if app.ops.metrics.loading {
                    "Loading dashboard snapshot…"
                } else {
                    "No dashboard snapshot is available"
                },
            );
        } else {
            render_metrics_dashboard(frame, body, app);
        }
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }

    let focus = match app.ops.metrics.focus {
        MetricsFocus::Chart => 0,
        MetricsFocus::Families => 1,
        MetricsFocus::Series => 2,
    };
    let pane_layout = ops_main_subview_pane_layout(body, app.ops_pane_layout(), focus);
    chrome.render_dividers(frame, &pane_layout.dividers, &theme());
    render_metrics_chart(frame, pane_layout.panes[0], chrome, app);
    render_metrics_families(frame, pane_layout.panes[1], chrome, app);
    render_metrics_series(frame, pane_layout.panes[2], chrome, app);
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_ops_metric_panel_route(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, panel_id: &str) {
    let chrome = PaneChrome { area };
    let panel = app
        .ops
        .metrics
        .dashboard
        .as_ref()
        .and_then(|dashboard| dashboard.panels.iter().find(|panel| panel.id == panel_id));
    render_ops_route_header(frame, area, app);
    let outer_body = chrome.body_area(area);
    let body = chrome.content_area(outer_body);
    let Some(panel) = panel else {
        render_metrics_notice(
            frame,
            body,
            NoticeKind::Warning,
            "This dashboard snapshot no longer contains the opened panel",
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    };
    if panel.series.is_empty() {
        render_metrics_notice(
            frame,
            body,
            NoticeKind::Empty,
            panel
                .empty_reason
                .as_deref()
                .unwrap_or("No samples in this range"),
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }

    let mut timestamps = panel
        .series
        .iter()
        .flat_map(|series| series.samples.iter())
        .map(|sample| sample.timestamp_unix_nanos)
        .collect::<Vec<_>>();
    timestamps.sort_unstable();
    timestamps.dedup();
    let cursor_timestamp = metrics_cursor_timestamp(app, &timestamps);
    let value_min = panel
        .series
        .iter()
        .flat_map(|series| series.samples.iter())
        .map(|sample| sample.value)
        .fold(f64::INFINITY, f64::min);
    let value_max = panel
        .series
        .iter()
        .flat_map(|series| series.samples.iter())
        .map(|sample| sample.value)
        .fold(f64::NEG_INFINITY, f64::max);
    let (value_min, value_max) = if value_min.is_finite() && value_max.is_finite() {
        (value_min, value_max)
    } else {
        (0.0, 0.0)
    };
    let dashboard_range = app
        .ops
        .metrics
        .dashboard
        .as_ref()
        .map(|dashboard| dashboard.range);
    let time_from = dashboard_range
        .map(|range| range.from_unix_nanos)
        .or(panel.observed_from_unix_nanos)
        .or_else(|| timestamps.first().copied())
        .unwrap_or(0);
    let time_to = dashboard_range
        .map(|range| range.to_unix_nanos)
        .or(panel.observed_to_unix_nanos)
        .or_else(|| timestamps.last().copied())
        .unwrap_or(time_from);
    let chart_region = metric_chart_region(body, 22, 1);
    app.geometry
        .add_region(RegionKind::MetricsChart, chart_region);
    let unit = panel
        .series
        .first()
        .map(|series| series.unit.as_str())
        .filter(|unit| *unit != "1")
        .unwrap_or("");
    let mut lines = vec![
        Line::from(Span::styled(
            format!(
                "y {}{unit} … {}{unit} · x {} → {} · gaps · shared scale{}",
                format_metric_value(value_min),
                format_metric_value(value_max),
                metric_timestamp_label(time_from),
                metric_timestamp_label(time_to),
                if panel.approximate {
                    " · ≈ bounded"
                } else {
                    " · exact"
                },
            ),
            Style::default().fg(theme().text_muted),
        )),
        Line::default(),
    ];
    let colors = [
        theme().accent,
        theme().info,
        theme().success,
        theme().marker,
        theme().accent_hover,
        theme().text_secondary,
    ];
    for (index, series) in panel.series.iter().enumerate() {
        let chart = metric_sparkline_with_bounds(
            &series.samples,
            chart_region.width.max(1) as usize,
            time_from,
            time_to,
            value_min,
            value_max,
            cursor_timestamp,
        );
        let latest = series
            .latest_value
            .map(format_metric_value)
            .unwrap_or_else(|| "—".to_string());
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", fit(&series.label, 20)),
                Style::default().fg(colors[index % colors.len()]),
            ),
            Span::styled(chart, Style::default().fg(colors[index % colors.len()])),
            Span::styled(
                format!("  {latest}{unit}"),
                Style::default().fg(theme().text_secondary),
            ),
        ]));
    }
    if let Some(timestamp) = cursor_timestamp {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("cursor {}", metric_timestamp_label(timestamp)),
            Style::default()
                .fg(theme().accent_hover)
                .add_modifier(Modifier::BOLD),
        )));
        for series in &panel.series {
            let sample = series
                .samples
                .iter()
                .find(|sample| sample.timestamp_unix_nanos == timestamp);
            let series_unit = if series.unit == "1" {
                ""
            } else {
                series.unit.as_str()
            };
            lines.push(metric_cursor_value_line(&series.label, series_unit, sample));
        }
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "Shift+←/→ or click chart to inspect · Esc back",
        Style::default().fg(theme().text_muted),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface_style())
            .wrap(Wrap { trim: false }),
        body,
    );
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_metrics_dashboard(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let Some(dashboard) = &app.ops.metrics.dashboard else {
        return;
    };
    let stat_height = if area.height >= 8 { 3 } else { 1 };
    let [stats_area, panels_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(stat_height), Constraint::Min(1)])
        .areas(area);
    render_metric_stats(frame, stats_area, &dashboard.stats);

    if panels_area.height == 0 || dashboard.panels.is_empty() {
        return;
    }
    let columns = if panels_area.width >= 96 { 2 } else { 1 };
    const MIN_PANEL_HEIGHT: usize = 6;
    let panel_count = dashboard.panels.len();
    let total_rows = panel_count.div_ceil(columns);
    let visible_rows = ((panels_area.height as usize) / MIN_PANEL_HEIGHT)
        .max(1)
        .min(total_rows);
    let selected = app.ops.metrics.selected_panel.min(panel_count - 1);
    let start_row = selection_window_start(
        selected / columns,
        total_rows,
        visible_rows as u16,
        app.ops.metrics.dashboard_first_visible.get() / columns,
    );
    let start = start_row.saturating_mul(columns);
    let end = start
        .saturating_add(visible_rows.saturating_mul(columns))
        .min(panel_count);
    app.ops.metrics.dashboard_first_visible.set(start);
    app.ops.metrics.dashboard_visible_count.set(end - start);
    app.ops.metrics.dashboard_columns.set(columns);
    let overflowing = visible_rows < total_rows;
    let grid_area = if overflowing {
        Rect {
            width: panels_area.width.saturating_sub(1),
            ..panels_area
        }
    } else {
        panels_area
    };
    app.geometry
        .add_region(RegionKind::MetricsDashboard, grid_area);
    let row_constraints = (0..visible_rows)
        .map(|_| Constraint::Ratio(1, visible_rows as u32))
        .collect::<Vec<_>>();
    let row_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(row_constraints)
        .split(grid_area);
    for (visible, panel_index) in (start..end).enumerate() {
        let row = visible / columns;
        let column = visible % columns;
        let column_areas = Layout::default()
            .direction(Direction::Horizontal)
            .constraints((0..columns).map(|_| Constraint::Ratio(1, columns as u32)))
            .split(row_areas[row]);
        app.geometry
            .add_region(RegionKind::MetricsPanel(panel_index), column_areas[column]);
        render_metric_dashboard_panel(
            frame,
            column_areas[column],
            app,
            panel_index,
            &dashboard.panels[panel_index],
        );
    }
    if overflowing {
        let slot = PaneScrollbarSlot {
            area: Rect::new(
                panels_area.right().saturating_sub(1),
                panels_area.y,
                1,
                panels_area.height,
            ),
        };
        let mut scrollbar = ScrollbarState::new(total_rows)
            .position(start_row)
            .viewport_content_length(visible_rows);
        render_scrollbar(frame, slot, &mut scrollbar, &theme());
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::MetricsDashboard),
            slot.area,
        );
    }
}

fn render_metric_stats(
    frame: &mut Frame<'_>,
    area: Rect,
    stats: &[crate::model::local_observability::LocalMetricDashboardStat],
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if stats.is_empty() {
        return;
    }
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints((0..stats.len()).map(|_| Constraint::Ratio(1, stats.len() as u32)))
        .split(area);
    for (index, stat) in stats.iter().enumerate() {
        let value = stat
            .value
            .map(|value| {
                let prefix = if stat.approximate { "≈" } else { "" };
                let suffix = if stat.unit == "1" {
                    String::new()
                } else {
                    format!(" {}", stat.unit)
                };
                format!("{prefix}{}{suffix}", format_metric_value(value))
            })
            .unwrap_or_else(|| "—".to_string());
        let text = if area.height >= 3 {
            format!("{}\n{value}", stat.label)
        } else {
            format!("{}: {value}", stat.label)
        };
        frame.render_widget(
            Paragraph::new(text)
                .style(Style::default().fg(theme().text).bg(theme().panel_strong))
                .alignment(Alignment::Center),
            columns[index],
        );
    }
}

fn render_metric_dashboard_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    panel_index: usize,
    panel: &crate::model::local_observability::LocalMetricDashboardPanel,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let selected = panel_index == app.ops.metrics.selected_panel;
    let border = if selected {
        theme().accent
    } else {
        theme().border_subtle
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border).bg(theme().surface))
        .title(Span::styled(
            format!(" {} ", panel.title),
            Style::default()
                .fg(if selected {
                    theme().accent_hover
                } else {
                    theme().text_secondary
                })
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = Vec::new();
    if panel.series.is_empty() {
        lines.push(Line::from(Span::styled(
            panel
                .empty_reason
                .as_deref()
                .unwrap_or("No samples in this range"),
            Style::default().fg(theme().text_muted),
        )));
    } else {
        for series in panel.series.iter().take(inner.height.max(1) as usize) {
            if !series.samples.is_empty() && inner.width >= 24 {
                let sparkline_width = (inner.width as usize / 3).clamp(8, 20);
                let value_min = series
                    .samples
                    .iter()
                    .map(|sample| sample.value)
                    .fold(f64::INFINITY, f64::min);
                let value_max = series
                    .samples
                    .iter()
                    .map(|sample| sample.value)
                    .fold(f64::NEG_INFINITY, f64::max);
                let time_range = app
                    .ops
                    .metrics
                    .dashboard
                    .as_ref()
                    .map(|dashboard| dashboard.range);
                let time_from = time_range
                    .map(|range| range.from_unix_nanos)
                    .unwrap_or(series.samples[0].timestamp_unix_nanos);
                let time_to = time_range
                    .map(|range| range.to_unix_nanos)
                    .unwrap_or_else(|| {
                        series
                            .samples
                            .last()
                            .map(|sample| sample.timestamp_unix_nanos)
                            .unwrap_or(time_from)
                    });
                let chart = metric_sparkline_with_bounds(
                    &series.samples,
                    sparkline_width,
                    time_from,
                    time_to,
                    value_min,
                    value_max,
                    None,
                );
                let value = series
                    .latest_value
                    .map(format_metric_value)
                    .unwrap_or_else(|| "—".to_string());
                let approximation = if series.approximate { "≈" } else { "" };
                let unit = if series.unit == "1" {
                    String::new()
                } else {
                    format!(" {}", series.unit)
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{chart} "), Style::default().fg(theme().accent)),
                    Span::styled(
                        fit(
                            &format!("{} {approximation}{value}{unit}", series.label),
                            inner.width.saturating_sub(sparkline_width as u16 + 1) as usize,
                        ),
                        Style::default().fg(theme().text_secondary),
                    ),
                ]));
            } else {
                let value = series
                    .latest_value
                    .map(format_metric_value)
                    .unwrap_or_else(|| "—".to_string());
                lines.push(Line::from(fit(
                    &format!("{}  {value} {}", series.label, series.unit),
                    inner.width as usize,
                )));
            }
        }
        if panel.approximate {
            lines.push(Line::from(Span::styled(
                "≈ bounded/downsampled",
                Style::default().fg(theme().text_muted),
            )));
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface_style())
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn metric_freshness_label(timestamp_unix_nanos: i64) -> String {
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64;
    let age_seconds = now.saturating_sub(timestamp_unix_nanos) / 1_000_000_000;
    format!("fresh {age_seconds}s")
}

fn render_metrics_notice(frame: &mut Frame<'_>, area: Rect, kind: NoticeKind, message: &str) {
    frame.render_widget(
        Paragraph::new(Notice { kind, message }.line(&theme()))
            .style(surface_style())
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn render_metrics_families(frame: &mut Frame<'_>, area: Rect, chrome: PaneChrome, app: &TuiApp) {
    chrome.render_header(
        frame,
        area,
        "Families",
        if app.ops.metrics.focus == MetricsFocus::Families {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let status = format!(
        "{} loaded{}",
        app.ops.metrics.families.len(),
        if app.ops.metrics.families_next_cursor.is_some() {
            " / more"
        } else {
            ""
        }
    );
    PaneHeaderStatus {
        label: &status,
        tone: if app.ops.metrics.families_next_cursor.is_some() {
            PaneStatusTone::Active
        } else {
            PaneStatusTone::Idle
        },
    }
    .render(frame, area, &theme());
    let outer_body = chrome.body_area(area);
    let body = chrome
        .region(outer_body, app.ops.metrics.families.len())
        .content_area;
    let lines = app
        .ops
        .metrics
        .families
        .iter()
        .enumerate()
        .map(|(index, family)| {
            metric_selection_line(
                format!(
                    "{}  {} · {} series",
                    family.name, family.category, family.series_count
                ),
                index == app.ops.metrics.selected_family,
                body.width,
            )
        })
        .collect::<Vec<_>>();
    render_ops_selection_list(
        frame,
        outer_body,
        chrome,
        app,
        &lines,
        app.ops.metrics.selected_family,
        &app.ops.metrics.families_first_visible,
        &app.ops.metrics.families_viewport_height,
        RegionKind::MetricsFamilies,
        ScrollbarTarget::MetricsFamilies,
    );
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_metrics_series(frame: &mut Frame<'_>, area: Rect, chrome: PaneChrome, app: &TuiApp) {
    chrome.render_header(
        frame,
        area,
        "Series",
        if app.ops.metrics.focus == MetricsFocus::Series {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let status = format!(
        "{} loaded / {}/{} shown{}",
        app.ops.metrics.series.len(),
        app.ops.metrics.selected_series_keys.len(),
        MAX_EXPLORE_SERIES,
        if app.ops.metrics.series_next_cursor.is_some() {
            " / more"
        } else {
            ""
        }
    );
    PaneHeaderStatus {
        label: &status,
        tone: if app.ops.metrics.series_next_cursor.is_some() {
            PaneStatusTone::Active
        } else {
            PaneStatusTone::Idle
        },
    }
    .render(frame, area, &theme());
    let outer_body = chrome.body_area(area);
    let body = chrome
        .region(outer_body, app.ops.metrics.series.len())
        .content_area;
    let lines = app
        .ops
        .metrics
        .series
        .iter()
        .enumerate()
        .map(|(index, series)| {
            let identity = series
                .agent_id
                .as_deref()
                .or(series.agent_type.as_deref())
                .unwrap_or("service");
            let identity = if series.statistic == "value" {
                identity.to_string()
            } else {
                format!("{identity}/{}", series.statistic)
            };
            let value = series
                .latest_value
                .map(format_metric_value)
                .unwrap_or_else(|| "—".to_string());
            let shown = if app
                .ops
                .metrics
                .selected_series_keys
                .iter()
                .any(|selected| selected == &series.series_key)
            {
                "[x]"
            } else {
                "[ ]"
            };
            metric_selection_line(
                format!("{shown} {identity}  {value}"),
                index == app.ops.metrics.selected_series,
                body.width,
            )
        })
        .collect::<Vec<_>>();
    render_ops_selection_list(
        frame,
        outer_body,
        chrome,
        app,
        &lines,
        app.ops.metrics.selected_series,
        &app.ops.metrics.series_first_visible,
        &app.ops.metrics.series_viewport_height,
        RegionKind::MetricsSeries,
        ScrollbarTarget::MetricsSeries,
    );
    if let Some(region) = app.geometry.region(RegionKind::MetricsSeries) {
        let start = app.ops.metrics.series_first_visible.get();
        for (line, index) in (start..app.ops.metrics.series.len())
            .take(region.height as usize)
            .enumerate()
        {
            if region.width >= 4 {
                app.geometry.add_region(
                    RegionKind::MetricsSeriesToggle(index),
                    Rect::new(
                        region.x.saturating_add(1),
                        region.y.saturating_add(line as u16),
                        3,
                        1,
                    ),
                );
            }
        }
    }
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_metrics_chart(frame: &mut Frame<'_>, area: Rect, chrome: PaneChrome, app: &TuiApp) {
    chrome.render_header(
        frame,
        area,
        "Chart / Details",
        if app.ops.metrics.focus == MetricsFocus::Chart {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let outer_body = chrome.body_area(area);
    let body = chrome.content_area(outer_body);
    let mut lines = Vec::new();
    if let Some(notice) = &app.ops.metrics.notice {
        lines.push(
            Notice {
                kind: NoticeKind::Info,
                message: notice,
            }
            .line(&theme()),
        );
    }
    if let Some(family) = app
        .ops
        .metrics
        .families
        .get(app.ops.metrics.selected_family)
    {
        lines.push(Line::from(Span::styled(
            fit(&family.name, body.width as usize),
            Style::default()
                .fg(theme().text)
                .add_modifier(Modifier::BOLD),
        )));
        if !family.description.is_empty() {
            lines.extend(wrap_styled_line(
                Line::from(Span::styled(
                    family.description.clone(),
                    Style::default().fg(theme().text_secondary),
                )),
                body.width as usize,
            ));
        }
    }
    if !app.ops.metrics.series_samples.is_empty() {
        let chart_region = metric_chart_region(body, 19, 3);
        app.geometry
            .add_region(RegionKind::MetricsChart, chart_region);
        lines.push(Line::default());
        let value_min = app
            .ops
            .metrics
            .series_samples
            .iter()
            .flat_map(|samples| samples.response.samples.iter())
            .map(|sample| sample.value)
            .fold(f64::INFINITY, f64::min);
        let value_max = app
            .ops
            .metrics
            .series_samples
            .iter()
            .flat_map(|samples| samples.response.samples.iter())
            .map(|sample| sample.value)
            .fold(f64::NEG_INFINITY, f64::max);
        let (value_min, value_max) = if value_min.is_finite() && value_max.is_finite() {
            (value_min, value_max)
        } else {
            (0.0, 0.0)
        };
        let time_from = app
            .ops
            .metrics
            .time_range
            .map(|range| range.from_unix_nanos)
            .or_else(|| {
                app.ops
                    .metrics
                    .series_samples
                    .iter()
                    .filter_map(|samples| samples.response.observed_from_unix_nanos)
                    .min()
            })
            .unwrap_or(0);
        let time_to = app
            .ops
            .metrics
            .time_range
            .map(|range| range.to_unix_nanos)
            .or_else(|| {
                app.ops
                    .metrics
                    .series_samples
                    .iter()
                    .filter_map(|samples| samples.response.observed_to_unix_nanos)
                    .max()
            })
            .unwrap_or(time_from);
        let unit = app
            .ops
            .metrics
            .families
            .get(app.ops.metrics.selected_family)
            .map(|family| family.unit.as_str())
            .unwrap_or("1");
        let unit = if unit == "1" { "" } else { unit };
        let timestamps = app.metrics_chart_timestamps();
        let cursor_timestamp = metrics_cursor_timestamp(app, &timestamps);
        let x_axis = if app.ops.metrics.range.is_custom() {
            app.ops.metrics.range.label()
        } else {
            format!("-{} → now", app.ops.metrics.range.label())
        };
        lines.push(Line::from(Span::styled(
            format!(
                "y {}{unit} … {}{unit} · x {x_axis} · gaps · shared scale",
                format_metric_value(value_min),
                format_metric_value(value_max),
            ),
            Style::default().fg(theme().text_muted),
        )));
        let colors = [
            theme().accent,
            theme().info,
            theme().success,
            theme().marker,
            theme().accent_hover,
            theme().text_secondary,
        ];
        for (index, samples) in app.ops.metrics.series_samples.iter().enumerate() {
            let label = app
                .ops
                .metrics
                .series
                .iter()
                .find(|series| series.series_key == samples.series_key)
                .map(metric_series_short_label)
                .unwrap_or_else(|| samples.series_key.clone());
            let chart_width = chart_region.width.max(1) as usize;
            let chart = metric_sparkline_with_bounds(
                &samples.response.samples,
                chart_width,
                time_from,
                time_to,
                value_min,
                value_max,
                cursor_timestamp,
            );
            let approximation = if samples.response.approximate {
                "≈"
            } else {
                ""
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{} ", fit(&label, 18)),
                    Style::default().fg(colors[index % colors.len()]),
                ),
                Span::styled(chart, Style::default().fg(colors[index % colors.len()])),
                Span::styled(
                    format!(" {approximation}"),
                    Style::default().fg(theme().text_muted),
                ),
            ]));
        }
        let total_points = app
            .ops
            .metrics
            .series_samples
            .iter()
            .map(|samples| samples.response.samples.len())
            .sum::<usize>();
        lines.push(Line::from(format!(
            "{} series · {total_points} visible points · refresh 5s",
            app.ops.metrics.series_samples.len()
        )));
        if let Some(timestamp) = cursor_timestamp {
            lines.push(Line::from(Span::styled(
                format!("cursor {}", metric_timestamp_label(timestamp)),
                Style::default()
                    .fg(theme().accent_hover)
                    .add_modifier(Modifier::BOLD),
            )));
            for samples in &app.ops.metrics.series_samples {
                let label = app
                    .ops
                    .metrics
                    .series
                    .iter()
                    .find(|series| series.series_key == samples.series_key)
                    .map(metric_series_short_label)
                    .unwrap_or_else(|| samples.series_key.clone());
                let sample = samples
                    .response
                    .samples
                    .iter()
                    .find(|sample| sample.timestamp_unix_nanos == timestamp);
                lines.push(metric_cursor_value_line(&label, unit, sample));
            }
        }
    }
    if let Some(series) = app.ops.metrics.series.get(app.ops.metrics.selected_series) {
        lines.push(Line::default());
        for (key, value) in &series.attributes {
            lines.push(Line::from(format!("{key}: {value}")));
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface_style())
            .wrap(Wrap { trim: false }),
        body,
    );
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn metric_chart_region(area: Rect, leading: u16, trailing: u16) -> Rect {
    if area.width <= leading.saturating_add(trailing) {
        return area;
    }
    Rect {
        x: area.x.saturating_add(leading),
        width: area.width.saturating_sub(leading).saturating_sub(trailing),
        ..area
    }
}

pub(in crate::tui::app) fn metrics_cursor_timestamp(
    app: &TuiApp,
    timestamps: &[i64],
) -> Option<i64> {
    if timestamps.is_empty() {
        return None;
    }
    Some(
        timestamps[app
            .ops
            .metrics
            .chart_cursor
            .unwrap_or(timestamps.len() - 1)
            .min(timestamps.len() - 1)],
    )
}

pub(in crate::tui::app) fn metric_bucket_range(
    query_range: crate::model::local_observability::LocalMetricTimeRange,
    bucket_width_unix_nanos: i64,
    sample_timestamp_unix_nanos: i64,
) -> Option<crate::model::local_observability::LocalMetricTimeRange> {
    if bucket_width_unix_nanos <= 0
        || sample_timestamp_unix_nanos < query_range.from_unix_nanos
        || sample_timestamp_unix_nanos >= query_range.to_unix_nanos
    {
        return None;
    }
    let offset = sample_timestamp_unix_nanos.saturating_sub(query_range.from_unix_nanos);
    let bucket_offset = offset
        .div_euclid(bucket_width_unix_nanos)
        .saturating_mul(bucket_width_unix_nanos);
    let from_unix_nanos = query_range.from_unix_nanos.saturating_add(bucket_offset);
    let to_unix_nanos = from_unix_nanos
        .saturating_add(bucket_width_unix_nanos)
        .min(query_range.to_unix_nanos);
    (from_unix_nanos < to_unix_nanos).then_some(
        crate::model::local_observability::LocalMetricTimeRange {
            from_unix_nanos,
            to_unix_nanos,
        },
    )
}

fn metric_timestamp_label(timestamp_unix_nanos: i64) -> String {
    datetime_from_unix_nanos(timestamp_unix_nanos)
        .map(|timestamp| timestamp.strftime("%Y-%m-%d %H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| format!("{timestamp_unix_nanos} ns"))
}

pub(in crate::tui::app) fn format_metrics_range_input(timestamp_unix_nanos: i64) -> String {
    datetime_from_unix_nanos(timestamp_unix_nanos)
        .map(|timestamp| format!("{timestamp:.3}"))
        .unwrap_or_else(|| timestamp_unix_nanos.to_string())
}

pub(in crate::tui::app) fn parse_metrics_range(
    from: &str,
    to: &str,
) -> Result<crate::model::local_observability::LocalMetricTimeRange, String> {
    let parse = |label: &str, value: &str| {
        value
            .trim()
            .parse::<jiff::Timestamp>()
            .map_err(|_| format!("{label} must be an RFC3339 timestamp with a timezone"))?
            .as_nanosecond()
            .try_into()
            .map_err(|_| format!("{label} is outside the supported timestamp range"))
    };
    let from_unix_nanos = parse("From", from)?;
    let to_unix_nanos = parse("To", to)?;
    if from_unix_nanos >= to_unix_nanos {
        return Err("From must be earlier than To".to_string());
    }
    Ok(crate::model::local_observability::LocalMetricTimeRange {
        from_unix_nanos,
        to_unix_nanos,
    })
}

pub(in crate::tui::app) fn datetime_from_unix_nanos(
    timestamp_unix_nanos: i64,
) -> Option<jiff::Timestamp> {
    jiff::Timestamp::from_nanosecond(timestamp_unix_nanos.into()).ok()
}

fn metric_cursor_value_line(
    label: &str,
    unit: &str,
    sample: Option<&crate::model::local_observability::LocalMetricSample>,
) -> Line<'static> {
    let value = sample
        .map(|sample| format_metric_value(sample.value))
        .unwrap_or_else(|| "—".to_string());
    let anchor = sample
        .and_then(|sample| sample.source_oplog_index)
        .map(|index| format!(" · oplog #{index}"))
        .unwrap_or_default();
    Line::from(vec![
        Span::styled(
            format!("{}  ", fit(label, 18)),
            Style::default().fg(theme().text_secondary),
        ),
        Span::styled(
            format!("{value}{unit}{anchor}"),
            Style::default().fg(theme().text),
        ),
    ])
}

fn metric_series_short_label(
    series: &crate::model::local_observability::LocalMetricSeries,
) -> String {
    let identity = series
        .agent_id
        .as_deref()
        .or(series.agent_type.as_deref())
        .or_else(|| series.attributes.values().next().map(String::as_str))
        .unwrap_or("service");
    if series.statistic == "value" {
        identity.to_string()
    } else {
        format!("{identity}/{}", series.statistic)
    }
}

fn render_ops_configuration(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let chrome = PaneChrome { area };
    chrome.render_header(frame, area, "Configuration", PaneFocus::Active, &theme());
    if app.ops.configuration.loading.is_some() {
        PaneHeaderStatus {
            label: "refreshing",
            tone: PaneStatusTone::Loading,
        }
        .render(frame, area, &theme());
    }
    let outer_body = chrome.body_area(area);
    let [controls_row, body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(outer_body);
    let controls = chrome.content_area(controls_row);
    let scope_choices = ConfigurationScope::ALL.map(|scope| ControlChoice {
        label: scope.label(),
        selected: scope == app.ops.configuration.scope,
    });
    let groups = [ControlGroup {
        label: "Scope",
        choices: &scope_choices,
    }];
    render_ops_control_strip(frame, controls, app, &groups, None);

    let focus = match app.ops.configuration.focus() {
        configuration::ConfigurationFocus::Items => 0,
        configuration::ConfigurationFocus::Kinds => 1,
        configuration::ConfigurationFocus::Details => 2,
    };
    let pane_layout = ops_main_subview_pane_layout(body, app.ops_pane_layout(), focus);
    chrome.render_dividers(frame, &pane_layout.dividers, &theme());
    render_configuration_rows(frame, pane_layout.panes[0], chrome, app);
    render_configuration_kinds(frame, pane_layout.panes[1], chrome, app);
    render_configuration_detail(frame, pane_layout.panes[2], chrome, app);
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_configuration_kinds(frame: &mut Frame<'_>, area: Rect, chrome: PaneChrome, app: &TuiApp) {
    chrome.render_header(
        frame,
        area,
        "Kinds",
        if app.ops.configuration.focus() == configuration::ConfigurationFocus::Kinds {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let outer_body = chrome.body_area(area);
    let body = chrome
        .region(
            outer_body,
            configuration::ConfigurationKind::for_scope(app.ops.configuration.scope).len(),
        )
        .content_area;
    let lines = configuration::ConfigurationKind::for_scope(app.ops.configuration.scope)
        .iter()
        .enumerate()
        .map(|(index, kind)| {
            let status = if app.ops.configuration.loading == Some(*kind) {
                "…".to_string()
            } else if app.ops.configuration.kind_error(*kind).is_some() {
                "!".to_string()
            } else {
                app.ops
                    .configuration
                    .kind_count(*kind)
                    .map(|count| count.to_string())
                    .unwrap_or_else(|| "—".to_string())
            };
            metric_selection_line(
                format!("{}  {status}", kind.label()),
                index == app.ops.configuration.selected_kind_index(),
                body.width,
            )
        })
        .collect::<Vec<_>>();
    let (first_visible, viewport_height) = app.ops.configuration.kind_viewport();
    render_ops_selection_list(
        frame,
        outer_body,
        chrome,
        app,
        &lines,
        app.ops.configuration.selected_kind_index(),
        first_visible,
        viewport_height,
        RegionKind::ResourceKinds,
        ScrollbarTarget::ResourceKinds,
    );
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_configuration_rows(frame: &mut Frame<'_>, area: Rect, chrome: PaneChrome, app: &TuiApp) {
    chrome.render_header(
        frame,
        area,
        app.ops.configuration.selected_kind().label(),
        if app.ops.configuration.focus() == configuration::ConfigurationFocus::Items {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let outer_body = chrome.body_area(area);
    let body = chrome
        .region(outer_body, app.ops.configuration.visible_rows().len())
        .content_area;
    app.geometry.add_region(RegionKind::ResourceItems, body);
    if app.ops.configuration.loading == Some(app.ops.configuration.selected_kind())
        && !app
            .ops
            .configuration
            .is_loaded(app.ops.configuration.selected_kind())
    {
        render_metrics_notice(
            frame,
            body,
            NoticeKind::Info,
            "Loading this configuration kind…",
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    if let Some(error) = app.ops.configuration.current_error() {
        render_metrics_notice(frame, body, NoticeKind::Warning, error);
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    if app.ops.configuration.visible_rows().is_empty() {
        render_metrics_notice(
            frame,
            body,
            NoticeKind::Empty,
            "No items in this configuration kind",
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    let lines = app
        .ops
        .configuration
        .visible_rows()
        .iter()
        .enumerate()
        .map(|(index, row)| {
            metric_selection_line(
                if row.summary.is_empty() {
                    row.name.clone()
                } else {
                    format!("{}  {}", row.name, row.summary)
                },
                index == app.ops.configuration.selected_row_index(),
                body.width,
            )
        })
        .collect::<Vec<_>>();
    let (first_visible, viewport_height) = app.ops.configuration.row_viewport();
    render_ops_selection_list(
        frame,
        outer_body,
        chrome,
        app,
        &lines,
        app.ops.configuration.selected_row_index(),
        first_visible,
        viewport_height,
        RegionKind::ResourceItems,
        ScrollbarTarget::ResourceItems,
    );
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_configuration_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    chrome: PaneChrome,
    app: &TuiApp,
) {
    let selected = app
        .ops
        .configuration
        .visible_rows()
        .get(app.ops.configuration.selected_row_index());
    chrome.render_header(
        frame,
        area,
        "Details",
        if app.ops.configuration.focus() == configuration::ConfigurationFocus::Details {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let outer_body = chrome.body_area(area);
    let body = chrome.content_area(outer_body);
    let build_lines = |width: u16| {
        selected.map_or_else(Vec::new, |row| {
            let mut lines = wrap_styled_line(
                Line::from(Span::styled(
                    row.name.clone(),
                    Style::default()
                        .fg(theme().text)
                        .add_modifier(Modifier::BOLD),
                )),
                width as usize,
            );
            lines.push(Line::default());
            for field in &row.fields {
                lines.extend(wrap_styled_line(
                    Line::from(vec![
                        Span::styled(
                            format!("{}  ", field.label),
                            Style::default().fg(theme().text_secondary),
                        ),
                        Span::styled(field.value.clone(), Style::default().fg(theme().text)),
                    ]),
                    width as usize,
                ));
            }
            lines
        })
    };
    let mut lines = build_lines(body.width);
    let mut region = chrome.region(outer_body, lines.len());
    if region.content_area.width != body.width {
        lines = build_lines(region.content_area.width);
        region = chrome.region(outer_body, lines.len());
    }
    app.ops
        .configuration
        .set_details_dimensions(lines.len(), region.content_area.height);
    app.geometry
        .add_region(RegionKind::ResourceDetails, region.content_area);
    ScrollableDocument {
        lines: &lines,
        offset: app.ops.configuration.details_scroll() as usize,
    }
    .render(frame, region, &theme());
    if let Some(slot) = region.scrollbar {
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::ResourceDetails),
            slot.area,
        );
    }
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn metric_selection_line(text: String, selected: bool, width: u16) -> Line<'static> {
    let marker = if selected { "│" } else { " " };
    let style = if selected {
        Style::default()
            .fg(theme().table_selection_text)
            .bg(theme().table_selected_even_background)
    } else {
        Style::default().fg(theme().text)
    };
    Line::from(Span::styled(
        fit(&format!("{marker} {text}"), width as usize),
        style,
    ))
}

fn metric_sparkline_with_bounds(
    samples: &[crate::model::local_observability::LocalMetricSample],
    width: usize,
    time_from: i64,
    time_to: i64,
    min: f64,
    max: f64,
    cursor_timestamp: Option<i64>,
) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let width = width.max(1);
    if samples.is_empty() || !min.is_finite() || !max.is_finite() {
        return "·".repeat(width);
    }
    let span = time_to.saturating_sub(time_from).max(1);
    let mut values = vec![None; width];
    for sample in samples {
        let offset = sample.timestamp_unix_nanos.saturating_sub(time_from);
        let column = ((offset as i128 * width.saturating_sub(1) as i128) / span as i128)
            .clamp(0, width.saturating_sub(1) as i128) as usize;
        values[column] = Some(sample.value);
    }
    let mut rendered = values
        .into_iter()
        .map(|value| {
            let Some(value) = value else {
                return '·';
            };
            let index = if (max - min).abs() < f64::EPSILON {
                3
            } else {
                (((value - min) / (max - min)) * 7.0).round() as usize
            };
            BARS[index.min(7)]
        })
        .collect::<Vec<_>>();
    if let Some(timestamp) = cursor_timestamp
        && timestamp >= time_from
        && timestamp <= time_to
    {
        let offset = timestamp.saturating_sub(time_from);
        let column = ((offset as i128 * width.saturating_sub(1) as i128) / span as i128)
            .clamp(0, width.saturating_sub(1) as i128) as usize;
        rendered[column] = '│';
    }
    rendered.into_iter().collect()
}

fn format_metric_value(value: f64) -> String {
    if value.abs() >= 1_000_000.0 {
        format!("{:.2}M", value / 1_000_000.0)
    } else if value.abs() >= 1_000.0 {
        format!("{:.2}k", value / 1_000.0)
    } else if value.fract().abs() < f64::EPSILON {
        format!("{value:.0}")
    } else {
        format!("{value:.3}")
    }
}

fn render_ops_agent_overview(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    identity: &AgentIdentity,
) {
    let agent = app
        .ops
        .agents
        .agents
        .iter()
        .find(|agent| agent.identity() == *identity);
    let lines = build_ops_agent_details_lines(
        agent,
        app.ops.agents.included.len(),
        &app.ops.agents.agent_types,
        app.ops.agents.metadata_error.as_deref(),
        area.width,
    );
    let links = [
        (
            RelatedTarget::Destination(OpsDestination::Oplog),
            "Oplog",
            true,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Metrics),
            "Metrics",
            true,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Stream),
            "Stream",
            app.related_stream_available(),
        ),
        (RelatedTarget::AgentSsh, "SSH", true),
    ];
    render_ops_document(frame, area, app, lines, &links);
}

fn render_ops_ssh(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, identity: &AgentIdentity) {
    let chrome = PaneChrome { area };
    render_ops_route_header(frame, area, app);
    PaneHeaderStatus {
        label: app.ops.ssh.status.label(),
        tone: match app.ops.ssh.status {
            SshStatus::Ready => PaneStatusTone::Active,
            SshStatus::Connecting | SshStatus::Running => PaneStatusTone::Loading,
            SshStatus::Failed => PaneStatusTone::Error,
            SshStatus::Disconnected => PaneStatusTone::Idle,
        },
    }
    .render(frame, area, &theme());

    let outer_body = chrome.body_area(area);
    let input_height = app.ops.ssh.input.split('\n').count().clamp(1, 4) as u16;
    let [context_row, output_body, input_row] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(input_height),
        ])
        .areas(outer_body);
    let context = chrome.content_area(context_row);
    let place = if app.ops.ssh.cwd().is_empty() {
        "agent start"
    } else {
        app.ops.ssh.cwd()
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Agent  ", Style::default().fg(theme().text_muted)),
            Span::styled(
                fit(
                    &identity.agent_id,
                    context.width.saturating_sub(16) as usize,
                ),
                Style::default().fg(theme().info),
            ),
            Span::styled("  cwd  ", Style::default().fg(theme().text_muted)),
            Span::styled(
                place.to_string(),
                Style::default().fg(theme().text_secondary),
            ),
        ]))
        .style(surface_style()),
        context,
    );

    let output = chrome.content_area(output_body);
    app.geometry.add_region(RegionKind::OpsList, output_body);
    let output_width = output.width.saturating_sub(1) as usize;
    let mut lines = Vec::new();
    for line in &app.ops.ssh.lines {
        let (prefix, color) = match line.kind {
            SshLineKind::Command => ("❯ ", theme().accent_hover),
            SshLineKind::Stdout => ("  ", theme().text),
            SshLineKind::Stderr => ("! ", theme().marker),
            SshLineKind::Status => ("· ", theme().text_muted),
            SshLineKind::Error => ("! ", theme().error),
        };
        lines.extend(wrap_styled_line(
            Line::from(vec![
                Span::styled(prefix, Style::default().fg(color)),
                Span::styled(line.text.clone(), Style::default().fg(color)),
            ]),
            output_width.max(1),
        ));
    }
    if lines.is_empty() {
        let message = match app.ops.ssh.status {
            SshStatus::Connecting => "Connecting to the Agent's bound `bash` tool",
            SshStatus::Failed => "SSH could not connect; use the command palette to retry",
            _ => "Type a command below; each submission is one durable `bash run` call",
        };
        lines.push(
            Notice {
                kind: if app.ops.ssh.status == SshStatus::Failed {
                    NoticeKind::Error
                } else {
                    NoticeKind::Info
                },
                message,
            }
            .line(&theme()),
        );
    }
    let line_count = lines.len();
    app.ops.ssh.content_height.set(line_count);
    app.ops.ssh.viewport_height.set(output.height as usize);
    let maximum = line_count.saturating_sub(output.height as usize);
    let scroll = app.ops.ssh.scroll.min(maximum);
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface_style())
            .scroll((scroll as u16, 0)),
        output,
    );
    if line_count > output.height as usize && output.width > 0 {
        let slot = PaneScrollbarSlot {
            area: Rect::new(output.right().saturating_sub(1), output.y, 1, output.height),
        };
        let mut state = ScrollbarState::new(line_count)
            .position(scroll)
            .viewport_content_length(output.height as usize);
        render_scrollbar(frame, slot, &mut state, &theme());
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::OpsDocument),
            slot.area,
        );
    }

    let input = chrome.content_area(input_row);
    app.geometry
        .add_region(RegionKind::AgentSshInput, input_row);
    let active = app.mode == InteractionMode::SshInput && app.ops.ssh.status == SshStatus::Ready;
    render_ssh_editor(frame, input, app, active);
    render_ssh_completions(frame, output, app);
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_ssh_editor(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, active: bool) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    frame.render_widget(Clear, area);
    frame.render_widget(
        Block::default().style(surface_style().bg(theme().input_background)),
        area,
    );
    let [markers, text] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(2), Constraint::Min(0)])
        .areas(area);
    let input = if app.ops.ssh.input.is_empty() && !active {
        "enter to type"
    } else {
        app.ops.ssh.input.as_str()
    };
    let cursor = app.ops.ssh.cursor.min(app.ops.ssh.input.len());
    let cursor_line = app.ops.ssh.input[..cursor]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let visible_start = cursor_line.saturating_sub(area.height.saturating_sub(1) as usize);
    let line_start = current_line_start(&app.ops.ssh.input, cursor);
    let cursor_column = UnicodeWidthStr::width(&app.ops.ssh.input[line_start..cursor]);
    let horizontal = cursor_column.saturating_sub(text.width.saturating_sub(1) as usize);
    let marker_lines = input
        .split('\n')
        .enumerate()
        .map(|(index, _)| {
            let marker = if index == 0 {
                if app.ops.ssh.status == SshStatus::Running {
                    "◌ "
                } else {
                    "❯ "
                }
            } else {
                "· "
            };
            Line::from(Span::styled(
                marker,
                Style::default()
                    .fg(if active {
                        theme().accent_hover
                    } else {
                        theme().text_muted
                    })
                    .bg(theme().input_background),
            ))
        })
        .collect::<Vec<_>>();
    let input_lines = input
        .split('\n')
        .map(|line| ssh_input_line(line, app.ops.ssh.editor.as_ref(), active))
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(marker_lines)
            .style(surface_style().bg(theme().input_background))
            .scroll((visible_start as u16, 0)),
        markers,
    );
    frame.render_widget(
        Paragraph::new(input_lines)
            .style(surface_style().bg(theme().input_background))
            .scroll((visible_start as u16, horizontal as u16)),
        text,
    );
    if active && text.width > 0 {
        frame.set_cursor_position(Position::new(
            text.x
                .saturating_add(cursor_column.saturating_sub(horizontal) as u16)
                .min(text.right().saturating_sub(1)),
            text.y
                .saturating_add(cursor_line.saturating_sub(visible_start) as u16)
                .min(text.bottom().saturating_sub(1)),
        ));
    }
}

fn ssh_input_line(line: &str, editor: Option<&SshEditorServices>, active: bool) -> Line<'static> {
    let base_color = if active {
        theme().input_text
    } else {
        theme().text_faint
    };
    let base = Style::default().fg(base_color).bg(theme().input_background);
    let Some(editor) = editor else {
        return Line::from(Span::styled(line.to_string(), base));
    };
    Line::from(
        editor
            .paints(line)
            .into_iter()
            .map(|(paint, range)| {
                let color = match paint {
                    SshPaint::Plain => base_color,
                    SshPaint::Command => theme().success,
                    SshPaint::UnknownCommand => theme().error,
                    SshPaint::Reserved => theme().accent_hover,
                    SshPaint::Quoted => theme().info,
                    SshPaint::Expansion => theme().accent,
                    SshPaint::Operator | SshPaint::Redirect => theme().marker,
                    SshPaint::Comment => theme().text_muted,
                    SshPaint::Heredoc => theme().text_secondary,
                };
                Span::styled(line[range].to_string(), base.fg(color))
            })
            .collect::<Vec<_>>(),
    )
}

fn render_ssh_completions(frame: &mut Frame<'_>, output: Rect, app: &TuiApp) {
    let completion = &app.ops.ssh.completion;
    if !completion.pending && completion.candidates.is_empty()
        || output.width < 12
        || output.height < 3
    {
        return;
    }
    let visible = completion.candidates.len().clamp(1, 5);
    let height = (visible as u16 + 2).min(output.height);
    let width = output.width.min(64);
    let area = Rect::new(
        output.x,
        output.bottom().saturating_sub(height),
        width,
        height,
    );
    frame.render_widget(Clear, area);
    let lines = if completion.pending {
        vec![Notice::animated_loading(
            "Fetching Agent completions",
            spinner_symbol(0),
            &theme(),
        )]
    } else {
        let start = completion
            .selected
            .saturating_sub(visible.saturating_sub(1));
        completion
            .candidates
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
            .map(|(index, candidate)| {
                let selected = index == completion.selected;
                Line::from(vec![
                    Span::styled(
                        if selected { "▌ " } else { "  " },
                        Style::default().fg(if selected {
                            theme().accent_hover
                        } else {
                            theme().text_faint
                        }),
                    ),
                    Span::styled(
                        fit(&candidate.value, width.saturating_sub(16) as usize),
                        Style::default().fg(theme().text),
                    ),
                    Span::styled(
                        format!("  {}", completion_kind_label(candidate.kind)),
                        Style::default().fg(theme().text_muted),
                    ),
                ])
            })
            .collect()
    };
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Completions ")
                    .style(Style::default().bg(theme().overlay_background)),
            )
            .style(Style::default().bg(theme().overlay_background)),
        area,
    );
}

fn completion_kind_label(kind: SshCompletionKind) -> &'static str {
    kind.label()
}

fn render_ops_deployments(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    match app.ops.current_route() {
        OpsRoute::DeploymentHistory => render_ops_deployment_history(frame, area, app, false),
        OpsRoute::DeploymentRevision(revision) => {
            render_ops_deployment_revision(frame, area, app, *revision)
        }
        OpsRoute::DeploymentCompare(route) => render_ops_deployment_compare(
            frame,
            area,
            app,
            route.base_revision,
            route.target_revision,
            route.focus,
        ),
        _ => render_ops_deployment_history(frame, area, app, true),
    }
}

fn render_ops_deployment_history(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    recent_only: bool,
) {
    let chrome = PaneChrome { area };
    let mut lines = ops_environment_status_lines(app);
    if recent_only && let Some(snapshot) = &app.ops.environment.snapshot {
        match &snapshot.deployment {
            Some(deployment) => lines.push(Line::from(vec![
                Span::styled("Current  ", Style::default().fg(theme().text_muted)),
                Span::styled(
                    format!("revision {}", deployment.deployment_revision),
                    Style::default()
                        .fg(theme().text)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  ·  {}  ·  {}", deployment.version, deployment.hash),
                    Style::default().fg(theme().text_secondary),
                ),
            ])),
            None => lines.push(
                Notice {
                    kind: NoticeKind::Empty,
                    message: "The selected environment has no current deployment",
                }
                .line(&theme()),
            ),
        }
    }
    if let Some(error) = &app.ops.deployments.error {
        lines.push(
            Notice {
                kind: NoticeKind::Error,
                message: error,
            }
            .line(&theme()),
        );
    } else if app.ops.deployments.loading && app.ops.deployments.history.is_empty() {
        lines.push(Notice::animated_loading(
            "Loading deployment history",
            spinner_symbol(0),
            &theme(),
        ));
    }

    render_ops_route_header(frame, area, app);
    let outer_body = chrome.body_area(area);
    let status_height = lines.len().min(outer_body.height as usize) as u16;
    let [status_row, table_body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(status_height), Constraint::Min(1)])
        .areas(outer_body);
    let status_area = chrome.content_area(status_row);
    if status_height > 0 {
        frame.render_widget(Paragraph::new(lines).style(surface_style()), status_area);
    }

    let count = if recent_only {
        app.ops.deployments.history.len().min(RECENT_LIMIT)
    } else {
        app.ops.deployments.history.len()
    };
    let history = &app.ops.deployments.history[..count];
    if history.is_empty() {
        if !app.ops.deployments.loading && app.ops.deployments.error.is_none() {
            frame.render_widget(
                Paragraph::new(
                    Notice {
                        kind: NoticeKind::Empty,
                        message: "No deployments are available for this environment",
                    }
                    .line(&theme()),
                )
                .style(surface_style()),
                table_body,
            );
        }
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    let owned_rows = history
        .iter()
        .map(|record| {
            vec![
                record.revision.to_string(),
                record.version.clone(),
                record.hash.clone(),
            ]
        })
        .collect::<Vec<_>>();
    let row_cells = owned_rows
        .iter()
        .map(|row| row.iter().map(String::as_str).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let rows = row_cells.iter().map(Vec::as_slice).collect::<Vec<_>>();
    render_deployment_table(
        frame,
        table_body,
        app,
        &DEPLOYMENT_COLUMNS,
        &rows,
        None,
        app.ops.deployments.selected.min(count.saturating_sub(1)),
    );
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_ops_deployment_revision(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, revision: u64) {
    let chrome = PaneChrome { area };
    render_ops_route_header(frame, area, app);
    let outer_body = chrome.body_area(area);
    let Some(details) = app.ops.deployments.details.get(&revision) else {
        let mut lines = Vec::new();
        if let Some(error) = &app.ops.deployments.error {
            lines.push(
                Notice {
                    kind: NoticeKind::Error,
                    message: error,
                }
                .line(&theme()),
            );
        }
        if app.ops.deployments.loading {
            lines.push(Notice::animated_loading(
                "Loading revision details",
                spinner_symbol(0),
                &theme(),
            ));
        } else if lines.is_empty() {
            lines.push(
                Notice {
                    kind: NoticeKind::Empty,
                    message: "Revision details are not loaded",
                }
                .line(&theme()),
            );
        }
        frame.render_widget(
            Paragraph::new(lines).style(surface_style()),
            chrome.content_area(outer_body),
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    };
    let [summary_row, body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(outer_body);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Hash  ", Style::default().fg(theme().text_muted)),
            Span::styled(
                details.hash.clone(),
                Style::default().fg(theme().text_secondary),
            ),
            Span::styled(
                "  ·  enter compare with predecessor",
                Style::default().fg(theme().text_muted),
            ),
        ]))
        .style(surface_style()),
        chrome.content_area(summary_row),
    );

    let focus = match app.ops.deployments.explorer_focus {
        DeploymentExplorerFocus::Entries => 0,
        DeploymentExplorerFocus::Kinds => 1,
        DeploymentExplorerFocus::Details => 2,
    };
    let pane_layout = ops_main_subview_pane_layout(body, app.ops_pane_layout(), focus);
    chrome.render_dividers(frame, &pane_layout.dividers, &theme());
    render_deployment_revision_entries(frame, pane_layout.panes[0], chrome, app, details);
    render_deployment_revision_kinds(frame, pane_layout.panes[1], chrome, app, details);
    render_deployment_revision_details(frame, pane_layout.panes[2], chrome, app, details);
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_deployment_revision_kinds(
    frame: &mut Frame<'_>,
    area: Rect,
    chrome: PaneChrome,
    app: &TuiApp,
    details: &deployments::DeploymentRevisionDetails,
) {
    chrome.render_header(
        frame,
        area,
        "Categories",
        if app.ops.deployments.explorer_focus == DeploymentExplorerFocus::Kinds {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let body = chrome.body_area(area);
    let lines = deployments::DeploymentEntityKind::ALL
        .iter()
        .enumerate()
        .map(|(index, kind)| {
            let count = details
                .entities
                .iter()
                .filter(|entity| entity.kind == *kind)
                .count();
            metric_selection_line(
                format!("{}  {count}", kind.label()),
                index == app.ops.deployments.selected_kind,
                body.width.saturating_sub(2),
            )
        })
        .collect::<Vec<_>>();
    render_ops_selection_list(
        frame,
        body,
        chrome,
        app,
        &lines,
        app.ops.deployments.selected_kind,
        &app.ops.deployments.kind_first_visible,
        &app.ops.deployments.kind_viewport_height,
        RegionKind::DeploymentKinds,
        ScrollbarTarget::DeploymentKinds,
    );
    chrome.render_body_boundary(frame, body, &theme());
}

fn render_deployment_revision_entries(
    frame: &mut Frame<'_>,
    area: Rect,
    chrome: PaneChrome,
    app: &TuiApp,
    details: &deployments::DeploymentRevisionDetails,
) {
    let kind = app.ops.deployments.selected_kind();
    chrome.render_header(
        frame,
        area,
        kind.label(),
        if app.ops.deployments.explorer_focus == DeploymentExplorerFocus::Entries {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let body = chrome.body_area(area);
    let entities = details
        .entities
        .iter()
        .filter(|entity| entity.kind == kind)
        .collect::<Vec<_>>();
    let lines = if entities.is_empty() {
        vec![
            Notice {
                kind: NoticeKind::Empty,
                message: "No entries in this category for this revision",
            }
            .line(&theme()),
        ]
    } else {
        entities
            .iter()
            .enumerate()
            .map(|(index, entity)| {
                metric_selection_line(
                    entity.name.clone(),
                    index == app.ops.deployments.selected_entity,
                    body.width.saturating_sub(2),
                )
            })
            .collect()
    };
    render_ops_selection_list(
        frame,
        body,
        chrome,
        app,
        &lines,
        app.ops.deployments.selected_entity,
        &app.ops.deployments.entity_first_visible,
        &app.ops.deployments.entity_viewport_height,
        RegionKind::DeploymentEntries,
        ScrollbarTarget::DeploymentEntries,
    );
    chrome.render_body_boundary(frame, body, &theme());
}

fn render_deployment_revision_details(
    frame: &mut Frame<'_>,
    area: Rect,
    chrome: PaneChrome,
    app: &TuiApp,
    details: &deployments::DeploymentRevisionDetails,
) {
    chrome.render_header(
        frame,
        area,
        "Details",
        if app.ops.deployments.explorer_focus == DeploymentExplorerFocus::Details {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let body = chrome.body_area(area);
    let kind = app.ops.deployments.selected_kind();
    let entity = details
        .entities
        .iter()
        .filter(|entity| entity.kind == kind)
        .nth(app.ops.deployments.selected_entity);
    let lines = entity.map_or_else(
        || {
            vec![
                Notice {
                    kind: NoticeKind::Empty,
                    message: "Select an entry to inspect its stored revision data",
                }
                .line(&theme()),
            ]
        },
        |entity| {
            vec![
                FieldRow {
                    label: "Type",
                    value: entity.kind.item_label(),
                    label_width: 12,
                }
                .line(&theme()),
                FieldRow {
                    label: "Name",
                    value: &entity.name,
                    label_width: 12,
                }
                .line(&theme()),
                FieldRow {
                    label: "Summary",
                    value: &entity.detail,
                    label_width: 12,
                }
                .line(&theme()),
                Line::default(),
                Line::from(Span::styled(
                    entity.fingerprint.clone(),
                    Style::default().fg(theme().text_secondary),
                )),
            ]
        },
    );
    let region = chrome.region(body, lines.len());
    app.geometry
        .add_region(RegionKind::DeploymentDetails, region.content_area);
    app.ops.deployments.content_height.set(lines.len());
    app.ops
        .deployments
        .viewport_height
        .set(region.content_area.height as usize);
    ScrollableDocument {
        lines: &lines,
        offset: app.ops.deployments.scroll,
    }
    .render(frame, region, &theme());
    if let Some(slot) = region.scrollbar {
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::DeploymentDetails),
            slot.area,
        );
    }
    chrome.render_body_boundary(frame, body, &theme());
}

fn render_ops_deployment_compare(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    base: u64,
    target: u64,
    focus: DeploymentCompareFocus,
) {
    let chrome = PaneChrome { area };
    render_ops_route_header(frame, area, app);
    let outer_body = chrome.body_area(area);
    let [selector_row, table_body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(outer_body);
    let selectors = chrome.content_area(selector_row);
    let selector = |label: &'static str, revision: u64, active: bool| {
        Span::styled(
            format!(" {label} {revision} "),
            if active {
                Style::default()
                    .fg(theme().selection_text)
                    .bg(theme().selection_background)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme().text_secondary)
            },
        )
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            selector("Base", base, focus == DeploymentCompareFocus::Base),
            Span::styled("  →  ", Style::default().fg(theme().border_subtle)),
            selector("Target", target, focus == DeploymentCompareFocus::Target),
            Span::styled(
                "  tab field · ←/→ revision",
                Style::default().fg(theme().text_muted),
            ),
        ]))
        .style(surface_style()),
        selectors,
    );
    let base_width = UnicodeWidthStr::width(format!(" Base {base} ").as_str()) as u16;
    if base_width <= selectors.width {
        app.geometry.add_region(
            RegionKind::OpsControl {
                group: 0,
                choice: 0,
            },
            Rect::new(selectors.x, selectors.y, base_width, 1),
        );
    }
    let target_x = selectors.x.saturating_add(base_width).saturating_add(5);
    let target_width = UnicodeWidthStr::width(format!(" Target {target} ").as_str()) as u16;
    if target_x.saturating_add(target_width) <= selectors.right() {
        app.geometry.add_region(
            RegionKind::OpsControl {
                group: 0,
                choice: 1,
            },
            Rect::new(target_x, selectors.y, target_width, 1),
        );
    }
    if let Some(error) = &app.ops.deployments.error {
        frame.render_widget(
            Paragraph::new(
                Notice {
                    kind: NoticeKind::Error,
                    message: error,
                }
                .line(&theme()),
            )
            .style(surface_style()),
            table_body,
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    let Some(changes) = app.ops.deployments.changes(base, target) else {
        frame.render_widget(
            Paragraph::new(Notice::animated_loading(
                "Loading both revisions",
                spinner_symbol(0),
                &theme(),
            ))
            .style(surface_style()),
            table_body,
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    };
    if changes.is_empty() {
        frame.render_widget(
            Paragraph::new(
                Notice {
                    kind: NoticeKind::Empty,
                    message: "No deployable entities changed between these revisions",
                }
                .line(&theme()),
            )
            .style(surface_style()),
            table_body,
        );
        chrome.render_body_boundary(frame, outer_body, &theme());
        return;
    }
    let owned_rows = changes
        .iter()
        .map(|change| {
            vec![
                change.change.label().to_string(),
                change.kind.item_label().to_string(),
                change.name.clone(),
                change.before.clone().unwrap_or_else(|| "—".to_string()),
                change.after.clone().unwrap_or_else(|| "—".to_string()),
            ]
        })
        .collect::<Vec<_>>();
    let row_cells = owned_rows
        .iter()
        .map(|row| row.iter().map(String::as_str).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let rows = row_cells.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let owned_tones = changes
        .iter()
        .map(|change| {
            vec![
                Some(match change.change {
                    DeploymentChangeKind::Added => CellTone::Success,
                    DeploymentChangeKind::Changed => CellTone::Warning,
                    DeploymentChangeKind::Removed => CellTone::Error,
                }),
                None,
                None,
                None,
                None,
            ]
        })
        .collect::<Vec<_>>();
    let tones = owned_tones.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let detail_height = if table_body.height >= 8 { 5 } else { 0 };
    let [changes_body, detail_body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(detail_height)])
        .areas(table_body);
    render_deployment_table(
        frame,
        changes_body,
        app,
        &DEPLOYMENT_CHANGE_COLUMNS,
        &rows,
        Some(&tones),
        app.ops
            .deployments
            .selected_change
            .min(changes.len().saturating_sub(1)),
    );
    if detail_body.height > 0
        && let Some(change) = changes.get(
            app.ops
                .deployments
                .selected_change
                .min(changes.len().saturating_sub(1)),
        )
    {
        let before = change
            .before
            .as_deref()
            .unwrap_or("unavailable in base revision");
        let after = change
            .after
            .as_deref()
            .unwrap_or("unavailable in target revision");
        frame.render_widget(
            Paragraph::new(vec![
                SectionHeading {
                    title: "Selected change",
                    detail: Some(change.name.as_str()),
                }
                .line(&theme()),
                FieldRow {
                    label: "Before",
                    value: before,
                    label_width: 10,
                }
                .line(&theme()),
                FieldRow {
                    label: "After",
                    value: after,
                    label_width: 10,
                }
                .line(&theme()),
            ])
            .style(surface_style())
            .wrap(Wrap { trim: false }),
            chrome.content_area(detail_body),
        );
        app.geometry
            .add_region(RegionKind::DeploymentDetails, detail_body);
    }
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_deployment_table(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    columns: &[PaneTableColumn<'_>],
    rows: &[&[&str]],
    tones: Option<&[&[Option<CellTone>]]>,
    selected: usize,
) {
    app.geometry.add_region(RegionKind::OpsList, area);
    let mut state = PaneTableState::new(columns, selected);
    let resolved = responsive_table_columns(columns, rows, &state, area.width.saturating_sub(2));
    state = PaneTableState::new(&resolved, selected);
    let table = PaneTable {
        columns: &resolved,
        rows,
        state: &state,
        cell_tones: tones,
        rich_cells: None,
        row_markers: None,
        first_row_index: 0,
    };
    let table_height = table.height();
    let chrome = PaneChrome { area };
    let region = chrome.region(area, table_height);
    let window = table.window_from(
        region.content_area.height,
        app.ops.deployments.table_first_visible.get(),
    );
    app.ops
        .deployments
        .table_first_visible
        .set(window.start_row);
    state.selected = window.selected_row;
    PaneTable {
        columns: &resolved,
        rows: &rows[window.start_row..],
        state: &state,
        cell_tones: tones.map(|tones| &tones[window.start_row..]),
        rich_cells: None,
        row_markers: None,
        first_row_index: window.start_row,
    }
    .render(frame, region.content_area, &theme());
    if let Some(slot) = region.scrollbar {
        let mut scrollbar = ScrollbarState::new(table_height)
            .position(window.selected_line_offset)
            .viewport_content_length(region.content_area.height as usize);
        render_scrollbar(frame, slot, &mut scrollbar, &theme());
        app.geometry
            .add_region(RegionKind::Scrollbar(ScrollbarTarget::OpsList), slot.area);
    }
    chrome.render_body_boundary(frame, area, &theme());
}

fn ops_environment_status_lines(app: &TuiApp) -> Vec<Line<'static>> {
    if app.ops.environment.loading && app.ops.environment.snapshot.is_none() {
        return vec![
            Notice {
                kind: NoticeKind::Info,
                message: "Loading selected environment through the typed read-only provider",
            }
            .line(&theme()),
        ];
    }
    if let Some(error) = &app.ops.environment.error {
        let message = if app.ops.environment.snapshot.is_some() {
            format!("Refresh failed; showing the last successful result: {error}")
        } else {
            format!("Environment lookup failed: {error}")
        };
        return vec![
            Notice {
                kind: NoticeKind::Error,
                message: &message,
            }
            .line(&theme()),
        ];
    }
    Vec::new()
}

fn render_ops_document(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    lines: Vec<Line<'static>>,
    links: &[(RelatedTarget, &str, bool)],
) {
    let chrome = PaneChrome { area };
    render_ops_route_header(frame, area, app);
    let outer_body = chrome.body_area(area);
    let [related, body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .areas(outer_body);
    render_ops_related_links(frame, related, app, links);
    let pane_layout = PaneLayout::horizontal(body, &[1]);
    let Some(region) = pane_layout.regions(&[lines.len()]).into_iter().next() else {
        return;
    };
    app.ops.agents.details_content_height.set(lines.len());
    app.ops
        .agents
        .details_viewport_height
        .set(region.content_area.height as usize);
    ScrollableDocument {
        lines: &lines,
        offset: app.ops.agents.details_scroll,
    }
    .render(frame, region, &theme());
    if let Some(slot) = region.scrollbar {
        app.geometry.add_region(
            RegionKind::Scrollbar(ScrollbarTarget::OpsDocument),
            slot.area,
        );
    }
    chrome.render_body_boundary(frame, outer_body, &theme());
}

fn render_ops_agents_overview(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let chrome = PaneChrome { area };
    let list_pane = app.geometry.region(RegionKind::OpsList).unwrap_or(area);
    let details_pane = app.geometry.region(RegionKind::OpsDetails);
    let divider = app.geometry.region(RegionKind::OpsDetailsSplit);
    if let Some(divider) = divider {
        chrome.render_dividers(frame, &[divider], &theme());
    }
    let [list_header, list_related, list_body] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(list_pane);
    chrome.render_header(
        frame,
        list_pane,
        "Agents / Overview",
        if app.ops.agents.focus == AgentOverviewFocus::List || details_pane.is_none() {
            PaneFocus::Active
        } else {
            PaneFocus::Idle
        },
        &theme(),
    );
    let details_parts = details_pane.map(|pane| {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .areas::<3>(pane)
    });
    if let Some([details_header, _, _]) = details_parts {
        let details_pane = details_pane.expect("details parts require a details pane");
        chrome.render_header(
            frame,
            details_pane,
            "Details",
            if app.ops.agents.focus == AgentOverviewFocus::Details {
                PaneFocus::Active
            } else {
                PaneFocus::Idle
            },
            &theme(),
        );
        debug_assert_eq!(
            details_header,
            Rect {
                height: details_pane.height.min(1),
                ..details_pane
            }
        );
    }
    let (refresh_label, refresh_tone) = if app.ops.agents.refresh_running {
        (
            if app.ops.agents.refresh_append {
                format!(
                    "{} loading next {AGENT_PAGE_SIZE}",
                    spinner_symbol(app.ops.agents.refresh_spinner_frame)
                )
            } else {
                format!(
                    "{} refreshing",
                    spinner_symbol(app.ops.agents.refresh_spinner_frame)
                )
            },
            PaneStatusTone::Loading,
        )
    } else if app.ops.agents.auto_refresh {
        ("auto 5s".to_string(), PaneStatusTone::Active)
    } else {
        ("auto off".to_string(), PaneStatusTone::Idle)
    };
    PaneHeaderStatus {
        label: &refresh_label,
        tone: refresh_tone,
    }
    .render(frame, list_header, &theme());
    let scope = app.agent_handoff_scope();
    let scope_available = !scope.is_empty() && scope.len() <= oplog::HARD_AGENT_LIMIT;
    let links = [
        (
            RelatedTarget::Destination(OpsDestination::Oplog),
            "Oplog",
            scope_available,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Metrics),
            "Metrics",
            scope_available,
        ),
        (
            RelatedTarget::Destination(OpsDestination::Stream),
            "Stream",
            app.related_stream_available(),
        ),
    ];
    if let Some([_, details_related, _]) = details_parts {
        render_ops_related_links(frame, details_related, app, &links);
    } else {
        render_ops_related_links(frame, list_related, app, &links);
    }

    let filtered = app.filtered_agents();
    let owned_rows = filtered
        .iter()
        .map(|agent| agents::table_row(agent))
        .collect::<Vec<_>>();
    let row_cells = owned_rows
        .iter()
        .map(|row| row.iter().map(String::as_str).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let rows = row_cells.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let owned_tones = filtered
        .iter()
        .map(|agent| {
            vec![
                None,
                None,
                Some(agent.status_tone()),
                None,
                None,
                None,
                None,
                None,
            ]
        })
        .collect::<Vec<_>>();
    let tones = owned_tones.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let owned_rich_cells = filtered
        .iter()
        .map(|agent| {
            vec![
                Some(agent_id_table_cell(&agent.agent_id)),
                agent.agent_key.as_deref().map(agent_id_table_cell),
                None,
                None,
                None,
                None,
                None,
                None,
            ]
        })
        .collect::<Vec<_>>();
    let rich_cells = owned_rich_cells
        .iter()
        .map(Vec::as_slice)
        .collect::<Vec<_>>();
    let row_markers = filtered
        .iter()
        .map(|agent| {
            if app.ops.agents.included.contains(&agent.identity()) {
                "✓"
            } else {
                ""
            }
        })
        .collect::<Vec<_>>();
    let mut table_state = app.ops.agents.table.clone();
    table_state.selected = app
        .ops
        .agents
        .selected
        .min(filtered.len().saturating_sub(1));
    let table_content_height = PaneTable {
        columns: &AGENT_COLUMNS,
        rows: &rows,
        state: &table_state,
        cell_tones: Some(&tones),
        rich_cells: Some(&rich_cells),
        row_markers: Some(&row_markers),
        first_row_index: 0,
    }
    .height();
    let query_bar = CollectionQueryBar {
        dataset: &app.ops.agents.dataset_label(),
        mode: app.ops.agents.mode.label(),
        scope: app.ops.agents.query_scope.label(),
        query: &app.ops.agents.query,
        matched: filtered.len(),
        loaded: app.ops.agents.agents.len(),
        more_available: app.ops.agents.has_more(),
        editing: app.mode == InteractionMode::AgentFilter,
    };
    let query_height = query_bar.height() as usize;
    let stale_result_notice =
        usize::from(app.ops.agents.last_error.is_some() && !filtered.is_empty());
    let table_height = table_content_height
        .saturating_add(stale_result_notice)
        .saturating_add(query_height);
    let details_body = details_parts.map(|[_, _, body]| body);
    let details_width = details_body.map_or(0, |body| chrome.content_area(body).width);
    let selected_agent = app.ops.agents.selected_agent(&filtered);
    let mut details_lines = build_ops_agent_details_lines(
        selected_agent,
        app.ops.agents.included.len(),
        &app.ops.agents.agent_types,
        app.ops.agents.metadata_error.as_deref(),
        details_width,
    );
    let table_region = chrome.region(list_body, table_height);
    let mut details_region = details_body.map(|body| chrome.region(body, details_lines.len()));
    if let Some(region) = details_region
        && region.scrollbar.is_some()
    {
        details_lines = build_ops_agent_details_lines(
            selected_agent,
            app.ops.agents.included.len(),
            &app.ops.agents.agent_types,
            app.ops.agents.metadata_error.as_deref(),
            region.content_area.width,
        );
        details_region = details_body.map(|body| chrome.region(body, details_lines.len()));
    }

    let mut table_area = table_region.content_area;
    let query_area = Rect {
        height: table_area.height.min(query_height as u16),
        ..table_area
    };
    let query_cursor_column = query_bar.cursor_column();
    frame.render_widget(
        Paragraph::new(query_bar.lines(&theme())).style(surface_style()),
        query_area,
    );
    if let Some(cursor_column) = query_cursor_column
        && query_area.width > 0
        && query_area.height > 1
    {
        frame.set_cursor_position(Position::new(
            query_area
                .x
                .saturating_add((cursor_column as u16).min(query_area.width - 1)),
            query_area.y.saturating_add(1),
        ));
    }
    table_area.y = table_area.y.saturating_add(query_area.height);
    table_area.height = table_area.height.saturating_sub(query_area.height);
    if let Some(error) = &app.ops.agents.last_error {
        let message = if filtered.is_empty() {
            format!("Agent refresh failed: {error}")
        } else {
            format!("Refresh failed; showing the last successful result: {error}")
        };
        let notice_area = Rect {
            height: table_area.height.min(1),
            ..table_area
        };
        frame.render_widget(
            Paragraph::new(
                Notice {
                    kind: NoticeKind::Error,
                    message: &message,
                }
                .line(&theme()),
            )
            .style(surface_style()),
            notice_area,
        );
        if !filtered.is_empty() {
            table_area.y = table_area.y.saturating_add(notice_area.height);
            table_area.height = table_area.height.saturating_sub(notice_area.height);
        }
    }

    let data_viewport_width = table_area.width.saturating_sub(2);
    app.ops.agents.table_viewport_width.set(data_viewport_width);
    app.ops.agents.table_viewport_height.set(table_area.height);
    let resolved_columns =
        responsive_table_columns(&AGENT_COLUMNS, &rows, &table_state, data_viewport_width);
    let virtual_width = pane_table_virtual_width(&resolved_columns, &table_state);
    app.ops.agents.table_virtual_width.set(virtual_width);
    table_state.clamp_offset_to_width(virtual_width, data_viewport_width);
    let table_window = PaneTable {
        columns: &resolved_columns,
        rows: &rows,
        state: &table_state,
        cell_tones: Some(&tones),
        rich_cells: Some(&rich_cells),
        row_markers: Some(&row_markers),
        first_row_index: 0,
    }
    .window_from(
        table_area.height,
        app.ops.agents.table_first_visible_row.get(),
    );
    app.ops
        .agents
        .table_first_visible_row
        .set(table_window.start_row);

    if app.ops.agents.last_error.is_some() && filtered.is_empty() {
    } else if app.ops.agents.refresh_running && filtered.is_empty() {
        frame.render_widget(
            Paragraph::new(Notice::animated_loading(
                "Refreshing agents",
                spinner_symbol(app.ops.agents.refresh_spinner_frame),
                &theme(),
            ))
            .style(surface_style()),
            table_area,
        );
    } else if filtered.is_empty() {
        frame.render_widget(
            Paragraph::new(
                Notice {
                    kind: NoticeKind::Empty,
                    message: "No agents match the current filter",
                }
                .line(&theme()),
            )
            .style(surface_style()),
            table_area,
        );
    } else {
        let start = table_window.start_row;
        let visible_rows = &rows[start..];
        let visible_tones = &tones[start..];
        let visible_rich_cells = &rich_cells[start..];
        let visible_markers = &row_markers[start..];
        table_state.selected = table_window.selected_row;
        PaneTable {
            columns: &resolved_columns,
            rows: visible_rows,
            state: &table_state,
            cell_tones: Some(visible_tones),
            rich_cells: Some(visible_rich_cells),
            row_markers: Some(visible_markers),
            first_row_index: start,
        }
        .render(frame, table_area, &theme());
    }

    chrome.render_body_boundary(frame, chrome.body_area(list_pane), &theme());
    if let Some(slot) = table_region.scrollbar {
        let mut state = ScrollbarState::new(table_height)
            .position(
                query_height
                    .saturating_add(stale_result_notice)
                    .saturating_add(table_window.selected_line_offset),
            )
            .viewport_content_length(table_region.content_area.height as usize);
        render_scrollbar(frame, slot, &mut state, &theme());
        app.geometry
            .add_region(RegionKind::Scrollbar(ScrollbarTarget::OpsList), slot.area);
    }
    if let (Some(details_body), Some(details_region)) = (details_body, details_region) {
        app.ops
            .agents
            .details_content_height
            .set(details_lines.len());
        app.ops
            .agents
            .details_viewport_height
            .set(details_region.content_area.height as usize);
        ScrollableDocument {
            lines: &details_lines,
            offset: app.ops.agents.details_scroll,
        }
        .render(frame, details_region, &theme());
        if let Some(slot) = details_region.scrollbar {
            app.geometry.add_region(
                RegionKind::Scrollbar(ScrollbarTarget::OpsDetails),
                slot.area,
            );
        }
        chrome.render_body_boundary(frame, details_body, &theme());
    }
}

pub(in crate::tui::app) fn build_ops_agent_details_lines(
    agent: Option<&AgentListItem>,
    included_count: usize,
    agent_types: &BTreeMap<(String, String), Value>,
    metadata_error: Option<&str>,
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        SectionHeading {
            title: "Selected agent",
            detail: None,
        }
        .line(&theme()),
        Line::default(),
    ];
    if let Some(agent) = agent {
        let value_width = usize::from(width.saturating_sub(12)).max(1);
        for (label, value) in [
            ("AgentID", agent.agent_id.as_str()),
            ("Key", agent.agent_key.as_deref().unwrap_or("-")),
        ] {
            let formatted = format_agent_id_for_terminal(value, false, Some(value_width.max(20)));
            for (index, line) in formatted
                .lines()
                .flat_map(|line| {
                    let content = line.trim_start();
                    let indent = (line.len() - content.len()).min(value_width - 1);
                    wrap_styled_line(
                        Line::from(agent_id_line_spans(content)),
                        value_width - indent,
                    )
                    .into_iter()
                    .map(move |mut line| {
                        line.spans.insert(0, Span::raw(" ".repeat(indent)));
                        line
                    })
                })
                .enumerate()
            {
                let mut spans = vec![
                    Span::styled(
                        fit(if index == 0 { label } else { "" }, 10),
                        Style::default().fg(theme().text_muted),
                    ),
                    Span::raw("  "),
                ];
                spans.extend(line.spans);
                lines.push(Line::from(spans));
            }
        }
        let status = agent.status_label();
        lines.push(Line::from(vec![
            Span::styled(fit("Status", 10), Style::default().fg(theme().text_muted)),
            Span::raw("  "),
            Span::styled(
                status,
                Style::default().fg(agent.status_tone().color(&theme())),
            ),
        ]));
        for (label, value) in [
            ("Type", agent.agent_type.as_deref().unwrap_or("-")),
            ("Component", agent.component.as_deref().unwrap_or("-")),
        ] {
            lines.push(
                FieldRow {
                    label,
                    value,
                    label_width: 10,
                }
                .line(&theme()),
            );
        }
        lines.push(Line::default());
        lines.push(
            Notice {
                kind: NoticeKind::Info,
                message: &format!("{included_count} agents included for cross-agent views"),
            }
            .line(&theme()),
        );
        lines.push(Line::default());
        lines.push(
            SectionHeading {
                title: "Agent metadata",
                detail: None,
            }
            .line(&theme()),
        );
        lines.extend(JsonDocument { value: &agent.raw }.lines(width, &theme()));
        lines.push(Line::default());
        lines.push(
            SectionHeading {
                title: "Agent type metadata",
                detail: None,
            }
            .line(&theme()),
        );
        match agent
            .component
            .as_ref()
            .zip(agent.agent_type.as_ref())
            .and_then(|(component, agent_type)| {
                agent_types.get(&(component.clone(), agent_type.clone()))
            }) {
            Some(metadata) => lines.extend(JsonDocument { value: metadata }.lines(width, &theme())),
            None if metadata_error.is_some() => lines.push(
                Notice {
                    kind: NoticeKind::Warning,
                    message: metadata_error.unwrap_or("Agent type metadata is unavailable"),
                }
                .line(&theme()),
            ),
            None => lines.push(
                Notice {
                    kind: NoticeKind::Unavailable,
                    message: "No deployed metadata found for this agent type",
                }
                .line(&theme()),
            ),
        }
    } else {
        lines.push(
            Notice {
                kind: NoticeKind::Empty,
                message: "Select an agent to inspect it",
            }
            .line(&theme()),
        );
    }
    lines
}
