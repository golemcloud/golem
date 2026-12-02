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

//! Semantic rendering primitives for the accepted TUI design language.
//!
//! Preview stories supply content and application state. These components own
//! the corresponding glyphs, spacing, alignment, and visual treatment so a
//! locked decision has one executable representation.

use crate::tui::visual::TuiVisualStyle;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Widget, Wrap,
};
use serde_json::Value;
use std::collections::BTreeMap;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) fn fit(text: &str, width: usize) -> String {
    let display_width = UnicodeWidthStr::width(text);
    if display_width <= width {
        return format!("{text}{}", " ".repeat(width - display_width));
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".to_string();
    }
    let target_width = width - 1;
    let mut fitted = String::new();
    for character in text.chars() {
        let mut candidate = fitted.clone();
        candidate.push(character);
        if UnicodeWidthStr::width(candidate.as_str()) > target_width {
            break;
        }
        fitted = candidate;
    }
    let fitted_width = UnicodeWidthStr::width(fitted.as_str());
    format!("{fitted}…{}", " ".repeat(target_width - fitted_width))
}

pub(super) struct SectionHeading<'a> {
    pub title: &'a str,
    pub detail: Option<&'a str>,
}

impl SectionHeading<'_> {
    pub fn line(self, visual: &TuiVisualStyle) -> Line<'static> {
        let mut spans = vec![Span::styled(
            self.title.to_string(),
            Style::default()
                .fg(visual.text)
                .add_modifier(Modifier::BOLD),
        )];
        if let Some(detail) = self.detail {
            spans.push(Span::styled(
                format!("  {detail}"),
                Style::default().fg(visual.text_muted),
            ));
        }
        Line::from(spans)
    }
}

pub(super) struct FieldRow<'a> {
    pub label: &'a str,
    pub value: &'a str,
    pub label_width: usize,
}

pub(super) struct ActionButton<'a> {
    pub label: &'a str,
    pub selected: bool,
}

impl ActionButton<'_> {
    pub fn spans(self, visual: &TuiVisualStyle) -> Vec<Span<'static>> {
        let style = if self.selected {
            Style::default()
                .fg(visual.selection_text)
                .bg(visual.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(visual.accent_hover)
                .bg(visual.overlay_background)
                .add_modifier(Modifier::BOLD)
        };
        vec![
            Span::styled("[ ", style),
            Span::styled(self.label.to_string(), style),
            Span::styled(" ]", style),
        ]
    }

    pub fn line(self, visual: &TuiVisualStyle) -> Line<'static> {
        Line::from(self.spans(visual)).alignment(Alignment::Center)
    }
}

impl FieldRow<'_> {
    pub fn line(self, visual: &TuiVisualStyle) -> Line<'static> {
        Line::from(vec![
            Span::styled(
                fit(self.label, self.label_width),
                Style::default().fg(visual.text_muted),
            ),
            Span::raw("  "),
            Span::styled(self.value.to_string(), Style::default().fg(visual.text)),
        ])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StatusKind {
    Running,
    Idle,
    Failed,
}

impl StatusKind {
    fn glyph(self) -> &'static str {
        match self {
            Self::Running => "●",
            Self::Idle => "○",
            Self::Failed => "×",
        }
    }

    fn style(self, visual: &TuiVisualStyle) -> Style {
        Style::default().fg(match self {
            Self::Running => visual.success,
            Self::Idle => visual.text_muted,
            Self::Failed => visual.error,
        })
    }
}

pub(super) struct StatusMarker<'a> {
    pub kind: StatusKind,
    pub label: &'a str,
}

impl StatusMarker<'_> {
    pub fn spans(self, visual: &TuiVisualStyle) -> [Span<'static>; 2] {
        [
            Span::styled(self.kind.glyph(), self.kind.style(visual)),
            Span::styled(format!(" {}", self.label), Style::default().fg(visual.text)),
        ]
    }
}

#[derive(Clone, Copy)]
pub(super) struct FooterStatusItem<'a> {
    pub name: &'a str,
    pub state: Option<&'a str>,
    pub kind: StatusKind,
    pub area: Rect,
}

pub(super) struct FooterStatusCluster<'a> {
    pub items: &'a [FooterStatusItem<'a>],
}

impl FooterStatusCluster<'_> {
    pub fn render(self, frame: &mut Frame<'_>, visual: &TuiVisualStyle) {
        let surface = Style::default().bg(visual.footer_background);
        if let (Some(first), Some(last)) = (self.items.first(), self.items.last()) {
            let left = Rect::new(first.area.x.saturating_sub(2), first.area.y, 2, 1);
            let right = Rect::new(last.area.right(), last.area.y, 2, 1);
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("─", surface.fg(visual.footer_rule)),
                    Span::styled("(", surface.fg(visual.text_muted)),
                ])),
                left,
            );
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(")", surface.fg(visual.text_muted)),
                    Span::styled("─", surface.fg(visual.footer_rule)),
                ])),
                right,
            );
        }
        for (index, item) in self.items.iter().enumerate() {
            if item.area.width == 0 || item.area.height == 0 {
                continue;
            }
            let mut spans = vec![
                Span::styled(item.name.to_string(), surface.fg(visual.text_muted)),
                Span::styled(" ", surface),
                Span::styled(
                    item.kind.glyph(),
                    item.kind.style(visual).bg(visual.footer_background),
                ),
            ];
            if let Some(state) = item.state {
                spans.push(Span::styled(" ", surface));
                spans.push(Span::styled(
                    state.to_string(),
                    surface.fg(visual.text_secondary),
                ));
            }
            frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), item.area);

            if index > 0 {
                let previous = self.items[index - 1];
                let gap = Rect::new(
                    previous.area.right(),
                    item.area.y,
                    item.area.x.saturating_sub(previous.area.right()),
                    1,
                );
                if gap.width > 0 {
                    frame.render_widget(
                        Paragraph::new(" · ")
                            .style(surface.fg(visual.footer_rule))
                            .alignment(Alignment::Center),
                        gap,
                    );
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NoticeKind {
    Info,
    Loading,
    Warning,
    Error,
    Unavailable,
    Empty,
}

pub(super) struct Notice<'a> {
    pub kind: NoticeKind,
    pub message: &'a str,
}

impl Notice<'_> {
    pub fn line(self, visual: &TuiVisualStyle) -> Line<'static> {
        let (label, glyph, color) = match self.kind {
            NoticeKind::Info => ("Notice", "i", visual.text_secondary),
            NoticeKind::Loading => ("Loading", "…", visual.accent),
            NoticeKind::Warning => ("Warning", "!", visual.marker),
            NoticeKind::Error => ("Error", "×", visual.error),
            NoticeKind::Unavailable => ("Unavailable", "—", visual.text_muted),
            NoticeKind::Empty => ("Empty", "○", visual.text_muted),
        };
        notice_line(label, glyph, color, self.message, visual)
    }

    pub fn animated_loading(
        message: &str,
        glyph: &'static str,
        visual: &TuiVisualStyle,
    ) -> Line<'static> {
        notice_line("Loading", glyph, visual.accent, message, visual)
    }

    pub fn popup_line(self, visual: &TuiVisualStyle) -> Line<'static> {
        self.line(visual).alignment(Alignment::Center)
    }
}

pub(super) struct ReviewFieldRow<'a> {
    pub label: &'a str,
    pub value: &'a str,
    pub label_width: usize,
    pub selected: bool,
    pub editing: bool,
}

impl ReviewFieldRow<'_> {
    pub fn value_offset(&self, width: usize) -> usize {
        let marker_width = width.min(2);
        let label_width = self.label_width.min(width.saturating_sub(marker_width + 1));
        let gap_width = usize::from(width > marker_width + label_width);
        marker_width + label_width + gap_width
    }

    pub fn line(self, width: usize, visual: &TuiVisualStyle) -> Line<'static> {
        let marker_width = width.min(2);
        let label_width = self.label_width.min(width.saturating_sub(marker_width + 1));
        let gap_width = usize::from(width > marker_width + label_width);
        let value_width = width.saturating_sub(marker_width + label_width + gap_width);
        let row_style = if self.selected {
            Style::default()
                .fg(visual.selection_text)
                .bg(visual.selection_background)
        } else {
            Style::default()
                .fg(visual.text)
                .bg(visual.overlay_background)
        };
        let marker_style = if self.selected {
            selected_marker_style(visual)
        } else {
            row_style
        };
        let value_style = if self.editing {
            Style::default()
                .fg(visual.input_text)
                .bg(visual.input_background)
        } else {
            row_style
        };
        Line::from(vec![
            Span::styled(
                fit(if self.selected { "▌" } else { "" }, marker_width),
                marker_style,
            ),
            Span::styled(fit(self.label, label_width), row_style),
            Span::styled(" ".repeat(gap_width), row_style),
            Span::styled(fit(self.value, value_width), value_style),
        ])
        .alignment(Alignment::Left)
    }
}

fn notice_line(
    label: &str,
    glyph: &'static str,
    color: Color,
    message: &str,
    visual: &TuiVisualStyle,
) -> Line<'static> {
    Line::from(vec![
        Span::styled("[", Style::default().fg(visual.border_subtle)),
        Span::styled(
            glyph,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {label}"),
            Style::default()
                .fg(visual.text_muted)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("]", Style::default().fg(visual.border_subtle)),
        Span::styled(
            format!(" {message}"),
            Style::default().fg(visual.text_secondary),
        ),
    ])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CellPolicy {
    Ellipsis,
    WrapSelected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CellTone {
    Info,
    Success,
    Warning,
    Error,
    Muted,
}

impl CellTone {
    pub(super) fn color(self, visual: &TuiVisualStyle) -> Color {
        match self {
            Self::Info => visual.info,
            Self::Success => visual.success,
            Self::Warning => visual.marker,
            Self::Error => visual.error,
            Self::Muted => visual.text_muted,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PaneTableCellSpan {
    pub text: String,
    pub tone: Option<CellTone>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PaneTableCell {
    pub spans: Vec<PaneTableCellSpan>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PaneTableColumn<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub minimum_width: u16,
    pub width: u16,
    pub alignment: Alignment,
    pub required: bool,
    pub default_visible: bool,
    pub policy: CellPolicy,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PaneTableState {
    pub selected: usize,
    pub horizontal_offset: u16,
    visible_columns: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CursorCollectionState<C> {
    batch_size: u64,
    loaded_depth: u64,
    cursors: BTreeMap<String, C>,
}

impl<C> CursorCollectionState<C> {
    pub fn new(batch_size: u64) -> Self {
        Self {
            batch_size,
            loaded_depth: 1,
            cursors: BTreeMap::new(),
        }
    }

    pub fn reset(&mut self) {
        self.loaded_depth = 1;
        self.cursors.clear();
    }

    pub fn has_more(&self) -> bool {
        !self.cursors.is_empty()
    }

    pub fn request_limit(&self, append: bool) -> u64 {
        if append {
            self.batch_size
        } else {
            self.batch_size.saturating_mul(self.loaded_depth)
        }
    }

    pub fn cursors(&self) -> &BTreeMap<String, C> {
        &self.cursors
    }

    pub fn finish_request(&mut self, append: bool, cursors: BTreeMap<String, C>) {
        if append {
            self.loaded_depth = self.loaded_depth.saturating_add(1);
        }
        self.cursors = cursors;
    }

    #[cfg(test)]
    pub fn loaded_depth(&self) -> u64 {
        self.loaded_depth
    }
}

impl PaneTableState {
    pub fn new(columns: &[PaneTableColumn<'_>], selected: usize) -> Self {
        Self {
            selected,
            horizontal_offset: 0,
            visible_columns: columns
                .iter()
                .filter(|column| column.required || column.default_visible)
                .map(|column| column.id.to_string())
                .collect(),
        }
    }

    pub fn column_visible(&self, id: &str) -> bool {
        self.visible_columns.iter().any(|visible| visible == id)
    }

    pub fn visible_columns(&self) -> &[String] {
        &self.visible_columns
    }

    pub fn restore_visible_columns(
        &mut self,
        columns: &[PaneTableColumn<'_>],
        visible_columns: &[String],
    ) {
        self.visible_columns = columns
            .iter()
            .filter(|column| {
                column.required || visible_columns.iter().any(|visible| visible == column.id)
            })
            .map(|column| column.id.to_string())
            .collect();
    }

    pub fn set_column_visible(&mut self, columns: &[PaneTableColumn<'_>], id: &str, visible: bool) {
        let Some(column) = columns.iter().find(|column| column.id == id) else {
            return;
        };
        if column.required && !visible {
            return;
        }
        self.visible_columns.retain(|visible_id| visible_id != id);
        if visible {
            self.visible_columns.push(id.to_string());
        }
        self.horizontal_offset = 0;
    }

    #[allow(dead_code)]
    pub fn pan_left(&mut self) {
        self.horizontal_offset = self.horizontal_offset.saturating_sub(1);
    }

    #[allow(dead_code)]
    pub fn pan_right(&mut self, columns: &[PaneTableColumn<'_>], viewport_width: u16) {
        self.pan_right_to_width(table_virtual_width(columns, self), viewport_width);
    }

    pub fn pan_right_to_width(&mut self, virtual_width: u16, viewport_width: u16) {
        self.horizontal_offset = self
            .horizontal_offset
            .saturating_add(1)
            .min(virtual_width.saturating_sub(viewport_width));
    }

    #[allow(dead_code)]
    pub fn clamp_offset(&mut self, columns: &[PaneTableColumn<'_>], viewport_width: u16) {
        self.clamp_offset_to_width(table_virtual_width(columns, self), viewport_width);
    }

    pub fn clamp_offset_to_width(&mut self, virtual_width: u16, viewport_width: u16) {
        self.horizontal_offset = self
            .horizontal_offset
            .min(virtual_width.saturating_sub(viewport_width));
    }
}

pub(super) fn responsive_table_columns<'a>(
    columns: &[PaneTableColumn<'a>],
    rows: &[&[&str]],
    state: &PaneTableState,
    viewport_width: u16,
) -> Vec<PaneTableColumn<'a>> {
    let mut resolved = columns.to_vec();
    let visible = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| state.column_visible(column.id))
        .map(|(index, column)| {
            let title_width = UnicodeWidthStr::width(column.title) as u16;
            let minimum = title_width.max(column.minimum_width).min(column.width);
            let content_width = rows
                .iter()
                .map(|row| {
                    row.get(index)
                        .map(|value| UnicodeWidthStr::width(*value) as u16)
                        .unwrap_or_default()
                })
                .max()
                .unwrap_or_default();
            (index, minimum, minimum.max(content_width))
        })
        .collect::<Vec<_>>();
    if visible.is_empty() {
        return resolved;
    }

    for (index, minimum, _) in &visible {
        resolved[*index].width = *minimum;
    }
    let separator_width = visible.len().saturating_sub(1) as u16;
    let minimum_width = visible
        .iter()
        .fold(separator_width, |width, (_, minimum, _)| {
            width.saturating_add(*minimum)
        });
    let mut remaining = viewport_width.saturating_sub(minimum_width);
    while remaining > 0 {
        let mut grew = false;
        for (index, _, preferred) in &visible {
            if resolved[*index].width < *preferred {
                resolved[*index].width = resolved[*index].width.saturating_add(1);
                remaining -= 1;
                grew = true;
                if remaining == 0 {
                    break;
                }
            }
        }
        if !grew {
            break;
        }
    }
    resolved
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ColumnChooserState {
    draft: PaneTableState,
    pub selected: usize,
}

impl ColumnChooserState {
    pub fn new(table: &PaneTableState) -> Self {
        Self {
            draft: table.clone(),
            selected: 0,
        }
    }

    #[allow(dead_code)]
    pub fn toggle(&mut self, columns: &[PaneTableColumn<'_>], index: usize) {
        let Some(column) = columns.get(index) else {
            return;
        };
        let visible = !self.draft.column_visible(column.id);
        self.draft.set_column_visible(columns, column.id, visible);
    }

    #[allow(dead_code)]
    pub fn apply(self, table: &mut PaneTableState) {
        *table = self.draft;
    }

    pub fn lines(
        &self,
        columns: &[PaneTableColumn<'_>],
        widths: &[usize; 2],
        start: usize,
        count: usize,
        visual: &TuiVisualStyle,
    ) -> Vec<Line<'static>> {
        std::iter::once(
            DecisionTableRow {
                cells: &["Column", "Visibility"],
                widths,
                header: true,
                selectable: true,
                selected: false,
            }
            .line(visual),
        )
        .chain(
            columns
                .iter()
                .enumerate()
                .skip(start)
                .take(count)
                .map(|(index, column)| {
                    let visibility = if column.required {
                        "required"
                    } else if self.draft.column_visible(column.id) {
                        "☑ shown"
                    } else {
                        "☐ hidden"
                    };
                    DecisionTableRow {
                        cells: &[column.title, visibility],
                        widths,
                        header: false,
                        selectable: true,
                        selected: index == self.selected,
                    }
                    .line(visual)
                }),
        )
        .collect()
    }
}

pub(super) struct PaneTable<'a> {
    pub columns: &'a [PaneTableColumn<'a>],
    pub rows: &'a [&'a [&'a str]],
    pub state: &'a PaneTableState,
    pub cell_tones: Option<&'a [&'a [Option<CellTone>]]>,
    pub rich_cells: Option<&'a [&'a [Option<PaneTableCell>]]>,
    pub row_markers: Option<&'a [&'a str]>,
    pub first_row_index: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PaneTableWindow {
    pub start_row: usize,
    pub selected_row: usize,
    pub selected_line_offset: usize,
}

impl PaneTable<'_> {
    pub fn height(&self) -> usize {
        1 + self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| self.row_height(index, row))
            .sum::<usize>()
    }

    pub fn render(self, frame: &mut Frame<'_>, area: Rect, visual: &TuiVisualStyle) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let marker_width = area.width.min(2);
        let data_area = Rect {
            x: area.x.saturating_add(marker_width),
            width: area.width.saturating_sub(marker_width),
            ..area
        };
        let virtual_width = table_virtual_width(self.columns, self.state);
        let virtual_area = Rect::new(0, 0, virtual_width.max(1), area.height);
        let mut virtual_buffer = Buffer::empty(virtual_area);
        let mut lines = vec![
            self.data_line(
                &self
                    .columns
                    .iter()
                    .map(|column| column.title)
                    .collect::<Vec<_>>(),
                None,
                None,
                true,
                false,
                false,
                visual,
            ),
        ];
        let mut markers = vec![(false, false, "")];
        for (index, row) in self.rows.iter().enumerate() {
            let selected = index == self.state.selected;
            let wrapped = self.row_lines(index, row);
            let alternate = self.first_row_index.saturating_add(index) % 2 == 1;
            let row_marker = self
                .row_markers
                .and_then(|markers| markers.get(index))
                .copied()
                .unwrap_or("");
            for (line_index, values) in wrapped.into_iter().enumerate() {
                let rich_cells = (line_index == 0)
                    .then(|| self.rich_cells.and_then(|rows| rows.get(index).copied()))
                    .flatten();
                lines.push(self.data_line(
                    &values,
                    self.cell_tones.and_then(|tones| tones.get(index).copied()),
                    rich_cells,
                    false,
                    selected,
                    alternate,
                    visual,
                ));
                markers.push((
                    selected,
                    alternate,
                    if line_index == 0 { row_marker } else { "" },
                ));
            }
        }
        let line_count = lines.len();
        Paragraph::new(lines).render(virtual_area, &mut virtual_buffer);
        let offset = self
            .state
            .horizontal_offset
            .min(virtual_width.saturating_sub(data_area.width));
        for row in 0..area.height {
            let has_line = (row as usize) < line_count;
            let (selected, alternate, row_marker) =
                markers.get(row as usize).copied().unwrap_or_default();
            let background = if has_line {
                table_row_background(selected, alternate, visual)
            } else {
                visual.surface
            };
            for x in 0..marker_width {
                let cell = &mut frame.buffer_mut()[(area.x + x, area.y + row)];
                let symbol = if selected && x == 0 {
                    "▌"
                } else if x == 1 && !row_marker.is_empty() {
                    row_marker
                } else {
                    " "
                };
                let foreground = if (selected && x == 0) || (x == 1 && !row_marker.is_empty()) {
                    visual.accent
                } else {
                    visual.text_muted
                };
                cell.set_symbol(symbol)
                    .set_style(Style::default().fg(foreground).bg(background));
            }
            for x in 0..data_area.width {
                let source_x = offset.saturating_add(x);
                let target = &mut frame.buffer_mut()[(data_area.x + x, data_area.y + row)];
                if has_line && source_x < virtual_width {
                    *target = virtual_buffer[(source_x, row)].clone();
                } else {
                    target.set_symbol(" ").set_bg(background);
                }
            }
        }
    }

    pub fn window_from(&self, viewport_height: u16, first_visible_row: usize) -> PaneTableWindow {
        if self.rows.is_empty() {
            return PaneTableWindow {
                start_row: 0,
                selected_row: 0,
                selected_line_offset: 0,
            };
        }
        let selected = self.state.selected.min(self.rows.len().saturating_sub(1));
        let selected_line_offset = 1
            + (0..selected)
                .map(|index| self.row_height(index, self.rows[index]))
                .sum::<usize>();
        let available = viewport_height.saturating_sub(1).max(1) as usize;
        let mut start = first_visible_row
            .min(self.rows.len().saturating_sub(1))
            .min(selected);
        let mut used = (start..=selected)
            .map(|index| self.row_height(index, self.rows[index]))
            .sum::<usize>();
        while start < selected && used > available {
            used = used.saturating_sub(self.row_height(start, self.rows[start]));
            start += 1;
        }
        PaneTableWindow {
            start_row: start,
            selected_row: selected.saturating_sub(start),
            selected_line_offset,
        }
    }

    pub fn row_at_visual_line(&self, start_row: usize, visual_line: usize) -> Option<usize> {
        let mut line = 0usize;
        for index in start_row..self.rows.len() {
            let height = self.row_height(index, self.rows[index]);
            if visual_line < line.saturating_add(height) {
                return Some(index);
            }
            line = line.saturating_add(height);
        }
        None
    }

    fn visible_columns(&self) -> impl Iterator<Item = (usize, &PaneTableColumn<'_>)> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(_, column)| self.state.column_visible(column.id))
    }

    fn row_height(&self, index: usize, row: &[&str]) -> usize {
        if index != self.state.selected {
            return 1;
        }
        self.visible_columns()
            .filter(|(_, column)| column.policy == CellPolicy::WrapSelected)
            .map(|(index, column)| {
                wrap_cell(row.get(index).copied().unwrap_or(""), column.width).len()
            })
            .max()
            .unwrap_or(1)
    }

    fn row_lines(&self, index: usize, row: &[&str]) -> Vec<Vec<String>> {
        let height = self.row_height(index, row);
        (0..height)
            .map(|line_index| {
                self.columns
                    .iter()
                    .enumerate()
                    .map(|(column_index, column)| {
                        let value = row.get(column_index).copied().unwrap_or("");
                        if index == self.state.selected && column.policy == CellPolicy::WrapSelected
                        {
                            wrap_cell(value, column.width)
                                .get(line_index)
                                .cloned()
                                .unwrap_or_default()
                        } else if line_index == 0 {
                            fit(value, column.width as usize)
                        } else {
                            String::new()
                        }
                    })
                    .collect()
            })
            .collect()
    }

    fn data_line(
        &self,
        values: &[impl AsRef<str>],
        tones: Option<&[Option<CellTone>]>,
        rich_cells: Option<&[Option<PaneTableCell>]>,
        header: bool,
        selected: bool,
        alternate: bool,
        visual: &TuiVisualStyle,
    ) -> Line<'static> {
        let background = table_row_background(selected, alternate, visual);
        let mut spans = Vec::new();
        for (visible_index, (column_index, column)) in self.visible_columns().enumerate() {
            if visible_index > 0 {
                spans.push(Span::styled(
                    " ",
                    Style::default().fg(visual.border_subtle).bg(background),
                ));
            }
            let value = values.get(column_index).map(AsRef::as_ref).unwrap_or("");
            let color = if let Some(tone) = tones
                .and_then(|tones| tones.get(column_index))
                .copied()
                .flatten()
            {
                tone.color(visual)
            } else if selected {
                visual.table_selection_text
            } else if header {
                visual.text_muted
            } else if column_index == 0 {
                visual.text
            } else {
                visual.text_secondary
            };
            if let Some(cell) = rich_cells
                .and_then(|cells| cells.get(column_index))
                .and_then(Option::as_ref)
            {
                spans.extend(fit_rich_cell(
                    cell,
                    column.width as usize,
                    column.alignment,
                    color,
                    background,
                    visual,
                ));
            } else {
                spans.push(Span::styled(
                    fit_aligned(value, column.width as usize, column.alignment),
                    Style::default()
                        .fg(color)
                        .bg(background)
                        .add_modifier(if header {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ));
            }
        }
        Line::from(spans)
    }
}

fn fit_rich_cell(
    cell: &PaneTableCell,
    width: usize,
    alignment: Alignment,
    default_color: Color,
    background: Color,
    visual: &TuiVisualStyle,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let full_width = cell
        .spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.text.as_str()))
        .sum::<usize>();
    let truncated = full_width > width;
    let target_width = width.saturating_sub(usize::from(truncated));
    let mut result = Vec::new();
    let leading_padding = if alignment == Alignment::Right && !truncated {
        width.saturating_sub(full_width)
    } else {
        0
    };
    let mut used = leading_padding;
    if leading_padding > 0 {
        result.push(Span::styled(
            " ".repeat(leading_padding),
            Style::default().fg(default_color).bg(background),
        ));
    }
    for fragment in &cell.spans {
        let mut text = String::new();
        let mut fragment_truncated = false;
        for character in fragment.text.chars() {
            let character_width = UnicodeWidthStr::width(character.to_string().as_str());
            if used.saturating_add(character_width) > target_width {
                fragment_truncated = true;
                break;
            }
            text.push(character);
            used = used.saturating_add(character_width);
        }
        if !text.is_empty() {
            result.push(Span::styled(
                text,
                Style::default()
                    .fg(fragment
                        .tone
                        .map_or(default_color, |tone| tone.color(visual)))
                    .bg(background),
            ));
        }
        if fragment_truncated {
            break;
        }
    }
    if truncated {
        result.push(Span::styled(
            "…",
            Style::default().fg(visual.text_muted).bg(background),
        ));
        used = used.saturating_add(1);
    }
    if used < width {
        result.push(Span::styled(
            " ".repeat(width - used),
            Style::default().fg(default_color).bg(background),
        ));
    }
    result
}

fn fit_aligned(text: &str, width: usize, alignment: Alignment) -> String {
    let fitted = fit(text, width);
    if alignment != Alignment::Right {
        return fitted;
    }
    let content = fitted.trim_end_matches(' ');
    let content_width = UnicodeWidthStr::width(content);
    format!(
        "{}{}",
        " ".repeat(width.saturating_sub(content_width)),
        content
    )
}

fn table_virtual_width(columns: &[PaneTableColumn<'_>], state: &PaneTableState) -> u16 {
    let visible = columns
        .iter()
        .filter(|column| state.column_visible(column.id));
    let count = visible.clone().count() as u16;
    visible
        .map(|column| column.width)
        .fold(0_u16, u16::saturating_add)
        .saturating_add(count.saturating_sub(1))
}

pub(super) fn pane_table_virtual_width(
    columns: &[PaneTableColumn<'_>],
    state: &PaneTableState,
) -> u16 {
    table_virtual_width(columns, state)
}

fn table_row_background(
    selected: bool,
    alternate: bool,
    visual: &TuiVisualStyle,
) -> ratatui::style::Color {
    match (alternate, selected) {
        (false, false) => visual.table_odd_background,
        (true, false) => visual.table_even_background,
        (false, true) => visual.table_selected_odd_background,
        (true, true) => visual.table_selected_even_background,
    }
}

fn wrap_cell(text: &str, width: u16) -> Vec<String> {
    let width = width as usize;
    if width == 0 {
        return vec![String::new()];
    }
    if text.is_empty() {
        return vec![" ".repeat(width)];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        let mut candidate = current.clone();
        candidate.push(character);
        if !current.is_empty() && UnicodeWidthStr::width(candidate.as_str()) > width {
            lines.push(fit(&current, width));
            current.clear();
            current.push(character);
        } else {
            current = candidate;
        }
        if UnicodeWidthStr::width(current.as_str()) > width {
            lines.push(fit(&current, width));
            current.clear();
        }
    }
    if !current.is_empty() {
        lines.push(fit(&current, width));
    }
    if lines.is_empty() {
        lines.push(" ".repeat(width));
    }
    lines
}

#[derive(Clone, Copy)]
pub(super) struct ContextPair<'a> {
    pub value: &'a str,
}

pub(super) struct ContextHeader<'a> {
    pub pairs: &'a [ContextPair<'a>],
}

impl ContextHeader<'_> {
    pub fn render(self, frame: &mut Frame<'_>, area: Rect, visual: &TuiVisualStyle) {
        let surface = Style::default().fg(visual.text).bg(visual.surface);
        let context = self
            .pairs
            .iter()
            .map(|pair| pair.value)
            .collect::<Vec<_>>()
            .join("/");
        let mut spans = vec![
            Span::styled("┌", surface.fg(visual.border_subtle)),
            Span::styled(
                " GOLEM ",
                Style::default()
                    .fg(visual.accent)
                    .bg(visual.surface)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if !context.is_empty() {
            spans.push(Span::styled("· ", surface.fg(visual.border_subtle)));
            spans.push(Span::styled(
                fit(&context, area.width.saturating_sub(10) as usize),
                surface.fg(visual.text).add_modifier(Modifier::BOLD),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PaneFocus {
    Active,
    Idle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PaneChrome {
    pub area: Rect,
}

impl PaneChrome {
    pub fn body_area(self, pane: Rect) -> Rect {
        Rect {
            y: pane.y.saturating_add(1),
            height: pane.height.saturating_sub(1),
            ..pane
        }
    }

    pub fn content_area(self, body: Rect) -> Rect {
        let left_inset = u16::from(body.x == self.area.x && body.width > 0);
        Rect {
            x: body.x.saturating_add(left_inset),
            width: body.width.saturating_sub(left_inset),
            ..body
        }
    }

    pub fn region(self, body: Rect, content_height: usize) -> PaneRegion {
        PaneRegion::new(
            0,
            if body.x == self.area.x {
                PaneRole::Single
            } else {
                PaneRole::Right
            },
            body,
            content_height,
            PaneResizeDividers::default(),
        )
    }

    pub fn render_header(
        self,
        frame: &mut Frame<'_>,
        pane: Rect,
        title: &str,
        focus: PaneFocus,
        visual: &TuiVisualStyle,
    ) {
        if pane.width == 0 || pane.height == 0 {
            return;
        }
        let surface = Style::default().fg(visual.text).bg(visual.surface);
        let title_style = match focus {
            PaneFocus::Active => surface.fg(visual.accent_hover).add_modifier(Modifier::BOLD),
            PaneFocus::Idle => surface.fg(visual.text_muted),
        };
        let label = match focus {
            PaneFocus::Active => format!("[ {title} ]"),
            PaneFocus::Idle => format!("( {title} )"),
        };
        let stacked = pane.y > self.area.y;
        let prefix = if stacked {
            if pane.x == self.area.x {
                "├─"
            } else {
                "─"
            }
        } else if pane.x == self.area.x {
            "│ "
        } else {
            " "
        };
        let width = if stacked {
            (UnicodeWidthStr::width(prefix) + UnicodeWidthStr::width(label.as_str()))
                .min(pane.width as usize) as u16
        } else {
            pane.width
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prefix, surface.fg(visual.border_subtle)),
                Span::styled(label, title_style),
            ]))
            .style(surface),
            Rect {
                width,
                height: pane.height.min(1),
                ..pane
            },
        );
    }

    pub fn render_body_boundary(self, frame: &mut Frame<'_>, body: Rect, visual: &TuiVisualStyle) {
        if body.x != self.area.x || body.width == 0 {
            return;
        }
        let style = Style::default().fg(visual.border_subtle).bg(visual.surface);
        for y in body.y..body.bottom() {
            frame.buffer_mut()[(body.x, y)]
                .set_symbol("│")
                .set_style(style);
        }
    }

    pub fn render_dividers(
        self,
        frame: &mut Frame<'_>,
        dividers: &[Rect],
        visual: &TuiVisualStyle,
    ) {
        let style = Style::default().fg(visual.border_subtle).bg(visual.surface);
        let vertical = dividers
            .iter()
            .copied()
            .filter(|divider| divider.width == 1 && divider.height > 0)
            .collect::<Vec<_>>();
        let horizontal = dividers
            .iter()
            .copied()
            .filter(|divider| divider.height == 1 && divider.width > 1)
            .collect::<Vec<_>>();

        for divider in &vertical {
            for y in divider.y..divider.bottom() {
                frame.buffer_mut()[(divider.x, y)]
                    .set_symbol(if y == divider.y { "┬" } else { "│" })
                    .set_style(style);
            }
        }
        for divider in &horizontal {
            for x in divider.x..divider.right() {
                let symbol = if x == self.area.x {
                    "├"
                } else if x.saturating_add(1) == self.area.right() {
                    "┤"
                } else {
                    "─"
                };
                frame.buffer_mut()[(x, divider.y)]
                    .set_symbol(symbol)
                    .set_style(style);
            }
        }

        let grip_style = Style::default().fg(visual.accent).bg(visual.surface);
        for divider in &vertical {
            let center = divider.y.saturating_add(divider.height / 2);
            let start = center.saturating_sub(1).max(divider.y.saturating_add(1));
            for y in start..start.saturating_add(3).min(divider.bottom()) {
                let cell = &mut frame.buffer_mut()[(divider.x, y)];
                if cell.symbol() == "│" {
                    cell.set_symbol("┃").set_style(grip_style);
                }
            }
        }
        for vertical in vertical {
            for horizontal in &horizontal {
                if horizontal.y < vertical.y || horizontal.y >= vertical.bottom() {
                    continue;
                }
                let symbol = if horizontal.y == vertical.y {
                    "┬"
                } else if horizontal.x == vertical.right() {
                    "├"
                } else if horizontal.right() == vertical.x {
                    "┤"
                } else if horizontal.x <= vertical.x && vertical.x < horizontal.right() {
                    "┼"
                } else {
                    continue;
                };
                frame.buffer_mut()[(vertical.x, horizontal.y)]
                    .set_symbol(symbol)
                    .set_style(style);
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PaneLayout {
    pub panes: Vec<Rect>,
    pub dividers: Vec<Rect>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PaneRole {
    Single,
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PaneScrollbarSlot {
    pub area: Rect,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct PaneResizeDividers {
    pub before: Option<Rect>,
    pub after: Option<Rect>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PaneRegion {
    pub index: usize,
    pub role: PaneRole,
    pub pane_area: Rect,
    pub content_area: Rect,
    pub scrollbar: Option<PaneScrollbarSlot>,
    pub resize_dividers: PaneResizeDividers,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(super) enum PaneHitTarget {
    Body { pane: usize },
    Scrollbar { pane: usize },
    ResizeDivider { before: usize, after: usize },
}

impl PaneLayout {
    pub fn horizontal(area: Rect, weights: &[u32]) -> Self {
        if weights.is_empty() || area.width == 0 || area.height == 0 {
            return Self {
                panes: Vec::new(),
                dividers: Vec::new(),
            };
        }
        let total = weights.iter().copied().sum::<u32>().max(1);
        let mut constraints = Vec::with_capacity(weights.len() * 2 - 1);
        for (index, weight) in weights.iter().enumerate() {
            if index > 0 {
                constraints.push(Constraint::Length(1));
            }
            constraints.push(Constraint::Ratio(
                u32::from(*weight > 0).max(*weight),
                total,
            ));
        }
        let areas = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(constraints)
            .split(area);
        Self {
            panes: areas.iter().step_by(2).copied().collect(),
            dividers: areas.iter().skip(1).step_by(2).copied().collect(),
        }
    }

    pub fn regions(&self, content_heights: &[usize]) -> Vec<PaneRegion> {
        let pane_count = self.panes.len();
        self.panes
            .iter()
            .copied()
            .enumerate()
            .map(|(index, pane_area)| {
                let role = match (index, pane_count) {
                    (_, 1) => PaneRole::Single,
                    (0, _) => PaneRole::Left,
                    (index, count) if index + 1 == count => PaneRole::Right,
                    _ => PaneRole::Middle,
                };
                PaneRegion::new(
                    index,
                    role,
                    pane_area,
                    content_heights.get(index).copied().unwrap_or_default(),
                    PaneResizeDividers {
                        before: index
                            .checked_sub(1)
                            .and_then(|i| self.dividers.get(i).copied()),
                        after: self.dividers.get(index).copied(),
                    },
                )
            })
            .collect()
    }

    #[allow(dead_code)]
    pub fn hit_test(&self, regions: &[PaneRegion], x: u16, y: u16) -> Option<PaneHitTarget> {
        if let Some((index, _)) = self
            .dividers
            .iter()
            .enumerate()
            .find(|(_, area)| rect_contains(**area, x, y))
        {
            return Some(PaneHitTarget::ResizeDivider {
                before: index,
                after: index + 1,
            });
        }
        for region in regions {
            if region
                .resize_dividers
                .before
                .is_some_and(|area| rect_contains(area, x, y))
            {
                let before = region.index.checked_sub(1)?;
                return Some(PaneHitTarget::ResizeDivider {
                    before,
                    after: region.index,
                });
            }
            if region
                .resize_dividers
                .after
                .is_some_and(|area| rect_contains(area, x, y))
            {
                return Some(PaneHitTarget::ResizeDivider {
                    before: region.index,
                    after: region.index.saturating_add(1),
                });
            }
        }
        for region in regions {
            if region
                .scrollbar
                .is_some_and(|slot| rect_contains(slot.area, x, y))
            {
                return Some(PaneHitTarget::Scrollbar { pane: region.index });
            }
            if rect_contains(region.content_area, x, y) {
                return Some(PaneHitTarget::Body { pane: region.index });
            }
        }
        None
    }

    pub fn render_body_boundaries(
        &self,
        frame: &mut Frame<'_>,
        regions: &[PaneRegion],
        visual: &TuiVisualStyle,
    ) {
        let style = Style::default().fg(visual.border_subtle).bg(visual.surface);
        if let Some(primary) = regions.first() {
            for y in primary.pane_area.y..primary.pane_area.bottom() {
                frame.buffer_mut()[(primary.pane_area.x, y)]
                    .set_symbol("│")
                    .set_style(style);
            }
        }
        for divider in &self.dividers {
            for y in divider.y..divider.bottom() {
                frame.buffer_mut()[(divider.x, y)]
                    .set_symbol("│")
                    .set_style(style);
            }
        }
    }
}

impl PaneRegion {
    pub fn new(
        index: usize,
        role: PaneRole,
        pane_area: Rect,
        content_height: usize,
        resize_dividers: PaneResizeDividers,
    ) -> Self {
        let has_outer_spine = matches!(role, PaneRole::Single | PaneRole::Left);
        let left_inset = u16::from(has_outer_spine && pane_area.width > 0);
        let scrollbar = (content_height > pane_area.height as usize
            && pane_area.width > left_inset
            && pane_area.height > 0)
            .then(|| PaneScrollbarSlot {
                area: Rect::new(
                    pane_area.right().saturating_sub(1),
                    pane_area.y,
                    1,
                    pane_area.height,
                ),
            });
        let right_inset = u16::from(scrollbar.is_some());
        let content_area = Rect::new(
            pane_area.x.saturating_add(left_inset),
            pane_area.y,
            pane_area.width.saturating_sub(left_inset + right_inset),
            pane_area.height,
        );
        Self {
            index,
            role,
            pane_area,
            content_area,
            scrollbar,
            resize_dividers,
        }
    }
}

#[allow(dead_code)]
fn rect_contains(area: Rect, x: u16, y: u16) -> bool {
    x >= area.x && x < area.right() && y >= area.y && y < area.bottom()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct KeyHint<'a> {
    pub key: &'a str,
    pub label: &'a str,
}

#[derive(Clone, Copy)]
pub(super) struct WorkspaceItem<'a> {
    pub key: &'a str,
    pub label: &'a str,
    pub active: bool,
}

pub(super) struct WorkspaceSelector<'a> {
    pub items: &'a [WorkspaceItem<'a>],
    pub junctions: &'a [u16],
}

impl WorkspaceSelector<'_> {
    pub fn render(self, frame: &mut Frame<'_>, area: Rect, visual: &TuiVisualStyle) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let surface = Style::default()
            .fg(visual.text_muted)
            .bg(visual.footer_background);
        let rule = surface.fg(visual.footer_rule);
        let full_width = 2
            + self
                .items
                .iter()
                .map(|item| {
                    let content_width = if item.key.is_empty() {
                        item.label.chars().count()
                    } else {
                        item.key.chars().count() + 1 + item.label.chars().count()
                    };
                    4 + content_width
                })
                .sum::<usize>()
            + self.items.len().saturating_sub(1) * 2;
        let compact = full_width >= area.width as usize;
        let mut spans = vec![Span::styled("├─", rule)];
        let mut used = 2usize;
        for (index, item) in self.items.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled("──", rule));
                used += 2;
            }
            let (open, close, color, modifier) = if item.active {
                (
                    if compact { "[" } else { "[ " },
                    if compact { "]" } else { " ]" },
                    visual.text_secondary,
                    Modifier::BOLD,
                )
            } else {
                (
                    if compact { "(" } else { "( " },
                    if compact { ")" } else { " )" },
                    visual.text_muted,
                    Modifier::empty(),
                )
            };
            spans.push(Span::styled(open, surface.fg(color).add_modifier(modifier)));
            if item.key.is_empty() {
                spans.push(Span::styled(
                    item.label.to_string(),
                    surface.fg(color).add_modifier(modifier),
                ));
            } else {
                spans.push(key_span(item.key.to_string(), visual));
                if !compact {
                    spans.push(Span::styled(
                        format!(" {}", item.label),
                        surface.fg(color).add_modifier(modifier),
                    ));
                }
            }
            spans.push(Span::styled(
                close,
                surface.fg(color).add_modifier(modifier),
            ));
            let item_width = if item.key.is_empty() {
                item.label.chars().count()
            } else {
                item.key.chars().count() + usize::from(!compact) * (1 + item.label.chars().count())
            };
            used += open.chars().count() + item_width + close.chars().count();
        }
        spans.push(Span::styled(
            "─".repeat((area.width as usize).saturating_sub(used)),
            rule,
        ));
        frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);
        for junction_x in self.junctions {
            if *junction_x >= area.x.saturating_add(used as u16)
                && *junction_x < area.right().saturating_sub(1)
            {
                frame.buffer_mut()[(*junction_x, area.y)]
                    .set_symbol("┴")
                    .set_style(rule);
            }
        }
        frame.buffer_mut()[(area.right().saturating_sub(1), area.y)]
            .set_symbol("┘")
            .set_style(rule);
    }
}

pub(super) struct ShortcutRow<'a> {
    pub items: &'a [KeyHint<'a>],
    pub active: bool,
    pub left_glyph: &'a str,
    pub fallback: Option<KeyHint<'a>>,
}

impl ShortcutRow<'_> {
    pub fn render(self, frame: &mut Frame<'_>, area: Rect, visual: &TuiVisualStyle) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let background = if self.active {
            visual.panel_strong
        } else {
            visual.footer_background
        };
        let row_style = Style::default().fg(visual.text_muted).bg(background);
        frame.render_widget(Paragraph::new("").style(row_style), area);
        frame.render_widget(
            Paragraph::new(format!("{} ", self.left_glyph))
                .style(Style::default().fg(visual.footer_rule).bg(background)),
            Rect {
                width: area.width.min(2),
                ..area
            },
        );
        let mut spans = Vec::new();
        let available = area.width.saturating_sub(2) as usize;
        let item_width =
            |item: &KeyHint<'_>| item.key.chars().count() + item.label.chars().count() + 1;
        let full_width = self.items.iter().map(item_width).sum::<usize>()
            + self.items.len().saturating_sub(1) * 3;
        let fallback_width = self
            .fallback
            .map(|fallback| item_width(&fallback))
            .unwrap_or(1);
        let mut used = 0;
        let mut visible = Vec::new();
        for item in self.items {
            let separator = usize::from(!visible.is_empty()) * 3;
            let reserve = if full_width > available {
                separator + fallback_width
            } else {
                0
            };
            let width = item_width(item);
            if used + separator + width + reserve > available {
                break;
            }
            used += separator + width;
            visible.push(*item);
        }
        if let Some(fallback) = self.fallback
            && full_width > available
            && !visible.iter().any(|item| item.key == fallback.key)
        {
            visible.push(fallback);
        }
        for (index, item) in visible.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw("   "));
            }
            spans.push(key_span(item.key.to_string(), visual));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                item.label.to_string(),
                Style::default().fg(if self.active {
                    visual.text
                } else {
                    visual.text_muted
                }),
            ));
        }
        if full_width > available && self.fallback.is_none() {
            if !visible.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled("…", Style::default().fg(visual.text_muted)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans))
                .style(row_style)
                .alignment(Alignment::Right),
            Rect {
                x: area.x.saturating_add(2),
                width: area.width.saturating_sub(2),
                ..area
            },
        );
    }
}

pub(super) fn key_span<'a>(key: impl Into<String>, visual: &TuiVisualStyle) -> Span<'a> {
    Span::styled(
        key.into(),
        Style::default()
            .fg(visual.shortcut_key)
            .add_modifier(Modifier::BOLD),
    )
}

pub(super) fn shortcut_line(
    items: &[KeyHint<'_>],
    visual: &TuiVisualStyle,
    alignment: Alignment,
) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(key_span(item.key.to_string(), visual));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            item.label.to_string(),
            Style::default().fg(visual.text_muted),
        ));
    }
    Line::from(spans).alignment(alignment)
}

pub(super) struct HelpRow<'a> {
    pub key: &'a str,
    pub label: &'a str,
}

impl HelpRow<'_> {
    pub fn line(self, width: usize, visual: &TuiVisualStyle) -> Line<'static> {
        if width < 8 {
            return Line::from(fit(self.label, width)).alignment(Alignment::Left);
        }
        let prefix_width = 2;
        let gap_width = 2;
        let key_width = 20.min(width.saturating_sub(prefix_width + gap_width) / 2);
        let label_width = width.saturating_sub(prefix_width + key_width + gap_width);
        Line::from(vec![
            Span::raw(" ".repeat(prefix_width)),
            Span::styled(
                fit(self.key, key_width),
                Style::default()
                    .fg(visual.shortcut_key)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(gap_width)),
            Span::styled(
                fit(self.label, label_width),
                Style::default().fg(visual.text_secondary),
            ),
        ])
        .alignment(Alignment::Left)
    }
}

pub(super) struct CommandMarker<'a> {
    pub glyph: &'a str,
    pub style: Style,
    pub matched: bool,
}

pub(super) struct CommandRow<'a> {
    pub category: CommandMarker<'a>,
    pub risk: Option<CommandMarker<'a>>,
    pub label: &'a str,
    pub shortcut: Option<&'a str>,
    pub description: &'a str,
    pub label_matches: &'a [usize],
    pub shortcut_matches: &'a [usize],
    pub description_matches: &'a [usize],
    pub selected: bool,
    pub unavailable: bool,
}

impl CommandRow<'_> {
    pub fn line(self, width: usize, visual: &TuiVisualStyle) -> Line<'static> {
        let marker_width = width.min(2);
        let semantic_width = width.saturating_sub(marker_width).min(4);
        let available = width.saturating_sub(marker_width + semantic_width);
        let selected_style = Style::default()
            .fg(visual.selection_text)
            .bg(visual.selection_background)
            .add_modifier(Modifier::BOLD);
        let muted_style = Style::default().fg(visual.text_muted);
        let label_style = if self.selected {
            selected_style
        } else if self.unavailable {
            muted_style
        } else {
            Style::default()
                .fg(visual.text)
                .add_modifier(Modifier::BOLD)
        };
        let shortcut_style = if self.selected {
            selected_style
        } else if self.unavailable {
            muted_style
        } else {
            Style::default()
                .fg(visual.shortcut_key)
                .add_modifier(Modifier::BOLD)
        };
        let description_style = if self.selected {
            selected_style
        } else {
            muted_style
        };
        let marker_style = if self.selected {
            selected_marker_style(visual)
        } else {
            Style::default()
        };
        let mut spans = vec![Span::styled(
            fit(if self.selected { "▌" } else { "" }, marker_width),
            marker_style,
        )];
        if semantic_width > 0 {
            let category_width = semantic_width.min(2);
            let category_style = command_marker_style(
                self.category.style,
                self.category.matched,
                self.selected,
                visual,
            );
            spans.push(Span::styled(
                fit(self.category.glyph, category_width),
                category_style,
            ));
            let risk_width = semantic_width.saturating_sub(category_width);
            if risk_width > 0 {
                let (glyph, style, matched) = self
                    .risk
                    .map(|marker| (marker.glyph, marker.style, marker.matched))
                    .unwrap_or(("", Style::default(), false));
                spans.push(Span::styled(
                    fit(glyph, risk_width),
                    command_marker_style(style, matched, self.selected, visual),
                ));
            }
        }
        if available < 34 {
            let compact = self
                .shortcut
                .map(|shortcut| format!("{}  {shortcut}", self.label))
                .unwrap_or_else(|| self.label.to_string());
            let mut matches = self.label_matches.to_vec();
            if let Some(shortcut) = self.shortcut {
                let shortcut_offset = self.label.chars().count() + 2;
                matches.extend(
                    self.shortcut_matches
                        .iter()
                        .map(|index| shortcut_offset + index),
                );
                debug_assert_eq!(
                    compact.chars().count(),
                    shortcut_offset + shortcut.chars().count()
                );
            }
            spans.extend(highlighted_fit(
                &compact,
                available,
                label_style,
                &matches,
                visual,
            ));
        } else {
            let separator_style = if self.selected {
                selected_style
            } else {
                Style::default()
            };
            let shortcut_width = usize::from(self.shortcut.is_some()) * 16;
            let separator_width = 1 + usize::from(self.shortcut.is_some());
            let column_width = available.saturating_sub(separator_width);
            let label_width = (column_width / 3)
                .clamp(16, 28)
                .min(column_width.saturating_sub(shortcut_width));
            let description_width = column_width.saturating_sub(label_width + shortcut_width);
            spans.extend(highlighted_fit(
                self.label,
                label_width,
                label_style,
                self.label_matches,
                visual,
            ));
            if shortcut_width > 0 {
                spans.push(Span::styled(" ", separator_style));
                spans.extend(highlighted_fit(
                    self.shortcut.unwrap_or_default(),
                    shortcut_width,
                    shortcut_style,
                    self.shortcut_matches,
                    visual,
                ));
            }
            spans.push(Span::styled(" ", separator_style));
            spans.extend(highlighted_fit(
                self.description,
                description_width,
                description_style,
                self.description_matches,
                visual,
            ));
        }
        Line::from(spans).alignment(Alignment::Left)
    }
}

fn command_marker_style(
    style: Style,
    matched: bool,
    selected: bool,
    visual: &TuiVisualStyle,
) -> Style {
    if matched {
        Style::default()
            .fg(visual.search_match_text)
            .bg(visual.search_match_background)
            .add_modifier(Modifier::BOLD)
    } else if selected {
        style
            .bg(visual.selection_background)
            .add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

fn highlighted_fit(
    text: &str,
    width: usize,
    base_style: Style,
    matches: &[usize],
    visual: &TuiVisualStyle,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let display_width = UnicodeWidthStr::width(text);
    let target_width = if display_width > width {
        width.saturating_sub(1)
    } else {
        width
    };
    let match_style = Style::default()
        .fg(visual.search_match_text)
        .bg(visual.search_match_background)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut used = 0_usize;
    for (index, character) in text.chars().enumerate() {
        let character_width = character.width().unwrap_or_default();
        if used.saturating_add(character_width) > target_width {
            break;
        }
        spans.push(Span::styled(
            character.to_string(),
            if matches.contains(&index) {
                match_style
            } else {
                base_style
            },
        ));
        used = used.saturating_add(character_width);
    }
    if display_width > width {
        spans.push(Span::styled("…", base_style));
        used = used.saturating_add(1);
    }
    if used < width {
        spans.push(Span::styled(" ".repeat(width - used), base_style));
    }
    spans
}

pub(super) struct SearchInput<'a> {
    pub query: &'a str,
    pub placeholder: &'a str,
}

impl SearchInput<'_> {
    pub fn line(&self, width: usize, visual: &TuiVisualStyle) -> Line<'static> {
        let value_width = width.saturating_sub(3);
        let value = trailing_fit(
            if self.query.is_empty() {
                self.placeholder
            } else {
                self.query
            },
            value_width,
        );
        let used = 2 + UnicodeWidthStr::width(value.as_str());
        Line::from(vec![
            Span::styled(
                "› ",
                Style::default()
                    .fg(visual.text_muted)
                    .bg(visual.input_background),
            ),
            Span::styled(
                value,
                Style::default()
                    .fg(if self.query.is_empty() {
                        visual.text_faint
                    } else {
                        visual.input_text
                    })
                    .bg(visual.input_background),
            ),
            Span::styled(
                " ".repeat(width.saturating_sub(used)),
                Style::default().bg(visual.input_background),
            ),
        ])
    }

    pub fn cursor_column(&self, width: usize) -> usize {
        if width == 0 {
            return 0;
        }
        let value_width = width.saturating_sub(3);
        let query = trailing_fit(self.query, value_width);
        (2 + UnicodeWidthStr::width(query.as_str())).min(width - 1)
    }
}

fn trailing_fit(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut characters = Vec::new();
    let mut used = 0_usize;
    for character in text.chars().rev() {
        let character_width = character.width().unwrap_or_default();
        if used.saturating_add(character_width) > width {
            break;
        }
        characters.push(character);
        used = used.saturating_add(character_width);
    }
    characters.into_iter().rev().collect()
}

pub(super) struct CollectionQueryBar<'a> {
    pub dataset: &'a str,
    pub mode: &'a str,
    pub scope: &'a str,
    pub query: &'a str,
    pub matched: usize,
    pub loaded: usize,
    pub more_available: bool,
    pub editing: bool,
}

impl CollectionQueryBar<'_> {
    pub fn height(&self) -> u16 {
        1 + u16::from(self.editing || !self.query.is_empty())
    }

    pub fn lines(self, visual: &TuiVisualStyle) -> Vec<Line<'static>> {
        let more = if self.more_available {
            " · more available"
        } else {
            ""
        };
        let mut lines = vec![Line::from(vec![
            Span::styled("Dataset  ", Style::default().fg(visual.text_muted)),
            Span::styled(self.dataset.to_string(), Style::default().fg(visual.text)),
            Span::styled("   Mode  ", Style::default().fg(visual.text_muted)),
            Span::styled(self.mode.to_string(), Style::default().fg(visual.text)),
            Span::styled(
                format!("   {} loaded{more}", self.loaded),
                Style::default().fg(visual.text_muted),
            ),
        ])];
        if self.editing || !self.query.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("Find     ", Style::default().fg(visual.text_muted)),
                Span::styled(
                    format!("{}: ", self.scope),
                    Style::default().fg(visual.accent),
                ),
                Span::styled(
                    format!(
                        "{} ",
                        if self.query.is_empty() {
                            "type to search"
                        } else {
                            self.query
                        }
                    ),
                    Style::default()
                        .fg(if self.query.is_empty() {
                            visual.text_faint
                        } else {
                            visual.input_text
                        })
                        .bg(if self.editing {
                            visual.input_background
                        } else {
                            visual.surface
                        }),
                ),
                Span::styled(
                    format!("   {}/{} loaded matches", self.matched, self.loaded),
                    Style::default().fg(visual.text_muted),
                ),
            ]));
        }
        lines
    }

    pub fn cursor_column(&self) -> Option<usize> {
        self.editing.then(|| {
            UnicodeWidthStr::width("Find     ")
                + UnicodeWidthStr::width(self.scope)
                + 2
                + UnicodeWidthStr::width(self.query)
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PaneStatusTone {
    Active,
    Loading,
    Idle,
    Error,
}

pub(super) struct PaneHeaderStatus<'a> {
    pub label: &'a str,
    pub tone: PaneStatusTone,
}

#[derive(Clone, Copy)]
pub(super) struct RelatedAction<'a> {
    pub label: &'a str,
    pub available: bool,
}

pub(super) struct RelatedActions<'a> {
    pub actions: &'a [RelatedAction<'a>],
}

#[derive(Clone, Copy)]
pub(super) struct BreadcrumbItem<'a> {
    pub label: &'a str,
    pub current: bool,
}

pub(super) struct BreadcrumbBar<'a> {
    pub items: &'a [BreadcrumbItem<'a>],
}

impl BreadcrumbBar<'_> {
    pub fn render(
        self,
        frame: &mut Frame<'_>,
        area: Rect,
        visual: &TuiVisualStyle,
    ) -> Vec<Option<Rect>> {
        let mut regions = vec![None; self.items.len()];
        if area.width == 0 || area.height == 0 || self.items.is_empty() {
            return regions;
        }
        let surface = Style::default().fg(visual.text).bg(visual.surface);
        let prefix = "│ ";
        let wrapper_width = 4usize;
        let separator_width = self.items.len().saturating_sub(1) * 3;
        let fixed_width = UnicodeWidthStr::width(prefix) + wrapper_width + separator_width;
        let available = area.width as usize;
        if available <= fixed_width || available.saturating_sub(fixed_width) < self.items.len() {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(prefix, surface.fg(visual.border_subtle)),
                    Span::styled(
                        fit(
                            "[ … ]",
                            available.saturating_sub(UnicodeWidthStr::width(prefix)),
                        ),
                        surface.fg(visual.text_muted),
                    ),
                ]))
                .style(surface),
                Rect {
                    height: area.height.min(1),
                    ..area
                },
            );
            return regions;
        }

        let label_budget = available - fixed_width;
        let full_widths = self
            .items
            .iter()
            .map(|item| UnicodeWidthStr::width(item.label))
            .collect::<Vec<_>>();
        let mut widths = full_widths.clone();
        while widths.iter().sum::<usize>() > label_budget {
            let Some(index) = (0..widths.len())
                .filter(|index| widths[*index] > 1)
                .max_by_key(|index| (usize::from(*index != 0), widths[*index]))
            else {
                break;
            };
            widths[index] -= 1;
        }

        let mut spans = vec![
            Span::styled(prefix, surface.fg(visual.border_subtle)),
            Span::styled("[ ", surface.fg(visual.border_subtle)),
        ];
        let mut column = (UnicodeWidthStr::width(prefix) + 2) as u16;
        for (index, item) in self.items.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" / ", surface.fg(visual.border_subtle)));
                column = column.saturating_add(3);
            }
            let label = middle_ellipsis(item.label, widths[index]);
            let label_width = UnicodeWidthStr::width(label.as_str()) as u16;
            let style = if item.current {
                surface.fg(visual.accent_hover).add_modifier(Modifier::BOLD)
            } else {
                surface.fg(visual.text_secondary)
            };
            spans.push(Span::styled(label, style));
            if label_width > 0 {
                regions[index] = Some(Rect::new(
                    area.x.saturating_add(column),
                    area.y,
                    label_width.min(area.width.saturating_sub(column)),
                    1,
                ));
            }
            column = column.saturating_add(label_width);
        }
        spans.push(Span::styled(" ]", surface.fg(visual.border_subtle)));
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(surface),
            Rect {
                height: area.height.min(1),
                ..area
            },
        );
        regions
    }
}

fn middle_ellipsis(value: &str, width: usize) -> String {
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

impl RelatedActions<'_> {
    pub fn render(
        self,
        frame: &mut Frame<'_>,
        area: Rect,
        visual: &TuiVisualStyle,
    ) -> Vec<Option<Rect>> {
        let mut regions = vec![None; self.actions.len()];
        if area.height == 0 || area.width < 10 {
            return regions;
        }
        let available_width = area.width.saturating_sub(2) as usize;
        let prefix = "Related  ";
        let mut used = UnicodeWidthStr::width(prefix);
        let mut visible = 0;
        for action in self.actions {
            let separator = usize::from(visible > 0) * 2;
            let width = UnicodeWidthStr::width(action.label).saturating_add(4);
            if used.saturating_add(separator).saturating_add(width) > available_width {
                break;
            }
            used = used.saturating_add(separator).saturating_add(width);
            visible += 1;
        }
        if visible == 0 {
            return regions;
        }
        let target = Rect {
            x: area.x.saturating_add(1),
            width: used as u16,
            height: 1,
            ..area
        };
        let mut spans = vec![Span::styled(
            prefix,
            Style::default().fg(visual.text_muted).bg(visual.surface),
        )];
        let mut column = UnicodeWidthStr::width(prefix) as u16;
        for (index, action) in self.actions.iter().take(visible).enumerate() {
            if index > 0 {
                spans.push(Span::styled(
                    "  ",
                    Style::default().fg(visual.border).bg(visual.surface),
                ));
                column = column.saturating_add(2);
            }
            let label = format!("( {} )", action.label);
            let width = UnicodeWidthStr::width(label.as_str()) as u16;
            let action_area = Rect::new(target.x.saturating_add(column), target.y, width, 1);
            if action.available {
                regions[index] = Some(action_area);
            }
            spans.push(Span::styled(
                label,
                Style::default()
                    .fg(if action.available {
                        visual.accent_hover
                    } else {
                        visual.text_faint
                    })
                    .bg(visual.surface)
                    .add_modifier(if action.available {
                        Modifier::BOLD | Modifier::UNDERLINED
                    } else {
                        Modifier::empty()
                    }),
            ));
            column = column.saturating_add(width);
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), target);
        regions
    }
}

impl PaneHeaderStatus<'_> {
    pub fn render(self, frame: &mut Frame<'_>, area: Rect, visual: &TuiVisualStyle) {
        if area.width < 8 || area.height == 0 {
            return;
        }
        let (opening, closing, color) = match self.tone {
            PaneStatusTone::Active => ("[", "]", visual.success),
            PaneStatusTone::Loading => ("[", "]", visual.info),
            PaneStatusTone::Idle => ("(", ")", visual.text_muted),
            PaneStatusTone::Error => ("[", "]", visual.error),
        };
        let text = format!("{opening}{}{closing}", self.label);
        let width =
            (UnicodeWidthStr::width(text.as_str()) as u16).min(area.width.saturating_sub(2));
        let target = Rect {
            x: area.right().saturating_sub(width).saturating_sub(1),
            width,
            height: 1,
            ..area
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::default().fg(color).bg(visual.surface)),
            target,
        );
    }
}

pub(super) struct JsonDocument<'a> {
    pub value: &'a Value,
}

impl JsonDocument<'_> {
    pub fn lines(self, width: u16, visual: &TuiVisualStyle) -> Vec<Line<'static>> {
        let source =
            serde_json::to_string_pretty(self.value).unwrap_or_else(|_| self.value.to_string());
        source
            .lines()
            .flat_map(|line| wrap_styled_spans(json_spans(line, visual), width as usize))
            .collect()
    }
}

pub(super) struct ScrollableDocument<'a> {
    pub lines: &'a [Line<'static>],
    pub offset: usize,
}

impl ScrollableDocument<'_> {
    pub fn max_offset(&self, viewport_height: u16) -> usize {
        self.lines.len().saturating_sub(viewport_height as usize)
    }

    pub fn render(self, frame: &mut Frame<'_>, region: PaneRegion, visual: &TuiVisualStyle) {
        let offset = self.offset.min(self.max_offset(region.content_area.height));
        frame.render_widget(
            Paragraph::new(self.lines.to_vec())
                .style(Style::default().fg(visual.text).bg(visual.surface))
                .scroll((offset.min(u16::MAX as usize) as u16, 0)),
            region.content_area,
        );
        if let Some(slot) = region.scrollbar {
            let mut state = ScrollbarState::new(self.lines.len())
                .position(offset)
                .viewport_content_length(region.content_area.height as usize);
            render_scrollbar(frame, slot, &mut state, visual);
        }
    }
}

fn json_spans(line: &str, visual: &TuiVisualStyle) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut index = 0;
    while index < line.len() {
        let rest = &line[index..];
        let character = rest.chars().next().expect("non-empty json suffix");
        if character == '"' {
            let mut escaped = false;
            let mut end = index + character.len_utf8();
            for next in line[end..].chars() {
                end += next.len_utf8();
                if next == '"' && !escaped {
                    break;
                }
                escaped = next == '\\' && !escaped;
                if next != '\\' {
                    escaped = false;
                }
            }
            let is_key = line[end..].trim_start().starts_with(':');
            spans.push(Span::styled(
                line[index..end].to_string(),
                Style::default().fg(if is_key { visual.info } else { visual.success }),
            ));
            index = end;
        } else if character.is_ascii_digit() || character == '-' {
            let end = index
                + rest
                    .find(|next: char| {
                        !(next.is_ascii_digit() || matches!(next, '-' | '+' | '.' | 'e' | 'E'))
                    })
                    .unwrap_or(rest.len());
            spans.push(Span::styled(
                line[index..end].to_string(),
                Style::default().fg(visual.accent_hover),
            ));
            index = end;
        } else if character.is_ascii_alphabetic() {
            let end = index
                + rest
                    .find(|next: char| !next.is_ascii_alphabetic())
                    .unwrap_or(rest.len());
            let word = &line[index..end];
            spans.push(Span::styled(
                word.to_string(),
                Style::default().fg(if word == "null" {
                    visual.text_muted
                } else {
                    visual.marker
                }),
            ));
            index = end;
        } else {
            let color = if matches!(character, '{' | '}' | '[' | ']' | ':' | ',') {
                visual.border
            } else {
                visual.text
            };
            spans.push(Span::styled(
                character.to_string(),
                Style::default().fg(color),
            ));
            index += character.len_utf8();
        }
    }
    spans
}

fn wrap_styled_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::default()];
    }
    let mut lines = Vec::new();
    let mut current = Vec::new();
    let mut used = 0_usize;
    for span in spans {
        for character in span.content.chars() {
            let text = character.to_string();
            let character_width = UnicodeWidthStr::width(text.as_str());
            if used > 0 && used.saturating_add(character_width) > width {
                lines.push(Line::from(std::mem::take(&mut current)));
                used = 0;
            }
            current.push(Span::styled(text, span.style));
            used = used.saturating_add(character_width);
        }
    }
    lines.push(Line::from(current));
    lines
}

pub(super) fn wrap_styled_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::default()];
    }
    let alignment = line.alignment;
    let mut tokens: Vec<(bool, Vec<Span<'static>>, usize)> = Vec::new();
    for span in line.spans {
        for character in span.content.chars() {
            let whitespace = character.is_whitespace();
            let character = character.to_string();
            let character_width = UnicodeWidthStr::width(character.as_str());
            if tokens.last().is_none_or(|(kind, _, _)| *kind != whitespace) {
                tokens.push((whitespace, Vec::new(), 0));
            }
            let (_, characters, token_width) = tokens.last_mut().expect("new styled token");
            characters.push(Span::styled(character, span.style));
            *token_width = token_width.saturating_add(character_width);
        }
    }

    let mut result = Vec::new();
    let mut current = Vec::new();
    let mut used = 0_usize;
    let mut pending_space: Option<(Vec<Span<'static>>, usize)> = None;
    let push_line = |result: &mut Vec<Line<'static>>, spans: &mut Vec<Span<'static>>| {
        let mut line = Line::from(std::mem::take(spans));
        line.alignment = alignment;
        result.push(line);
    };

    for (whitespace, mut characters, token_width) in tokens {
        if whitespace {
            if used > 0 {
                pending_space = Some((characters, token_width));
            }
            continue;
        }

        let space_width = pending_space
            .as_ref()
            .map(|(_, token_width)| *token_width)
            .unwrap_or_default();
        if token_width <= width {
            if used > 0 && used.saturating_add(space_width).saturating_add(token_width) > width {
                push_line(&mut result, &mut current);
                used = 0;
            } else if used > 0
                && let Some((mut space, space_width)) = pending_space.take()
            {
                current.append(&mut space);
                used = used.saturating_add(space_width);
            }
            pending_space = None;
            current.append(&mut characters);
            used = used.saturating_add(token_width);
            continue;
        }

        if used > 0 {
            push_line(&mut result, &mut current);
            used = 0;
        }
        pending_space = None;
        for character in characters {
            let character_width = UnicodeWidthStr::width(character.content.as_ref() as &str);
            if used > 0 && used.saturating_add(character_width) > width {
                push_line(&mut result, &mut current);
                used = 0;
            }
            current.push(character);
            used = used.saturating_add(character_width);
        }
    }
    if !current.is_empty() || result.is_empty() {
        push_line(&mut result, &mut current);
    }
    result
}

pub(super) struct SelectableRow<'a> {
    pub label: &'a str,
    pub selected: bool,
    pub unavailable: bool,
}

pub(super) struct NavigationRow<'a> {
    pub label: &'a str,
    pub description: &'a str,
    pub selected: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ControlChoice<'a> {
    pub label: &'a str,
    pub selected: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ControlGroup<'a> {
    pub label: &'a str,
    pub choices: &'a [ControlChoice<'a>],
}

pub(super) struct ControlStrip<'a> {
    pub groups: &'a [ControlGroup<'a>],
    pub status: Option<&'a str>,
}

impl ControlStrip<'_> {
    pub fn line(&self, visual: &TuiVisualStyle) -> Line<'static> {
        let mut spans = Vec::new();
        for (group_index, group) in self.groups.iter().enumerate() {
            if group_index > 0 {
                spans.push(Span::raw("   "));
            }
            spans.push(Span::styled(
                format!("{}  ", group.label),
                Style::default().fg(visual.text_muted),
            ));
            for (choice_index, choice) in group.choices.iter().enumerate() {
                if choice_index > 0 {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(
                    if choice.selected {
                        format!("[{}]", choice.label)
                    } else {
                        choice.label.to_string()
                    },
                    Style::default()
                        .fg(if choice.selected {
                            visual.accent_hover
                        } else {
                            visual.text_secondary
                        })
                        .add_modifier(if choice.selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ));
            }
        }
        if let Some(status) = self.status {
            spans.push(Span::styled(
                format!("   {status}"),
                Style::default().fg(visual.text_muted),
            ));
        }
        Line::from(spans)
    }

    pub fn render(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        visual: &TuiVisualStyle,
    ) -> Vec<(usize, usize, Rect)> {
        frame.render_widget(
            Paragraph::new(self.line(visual)).style(Style::default().bg(visual.surface)),
            area,
        );
        if area.width == 0 || area.height == 0 {
            return Vec::new();
        }
        let mut x = area.x;
        let mut regions = Vec::new();
        for (group_index, group) in self.groups.iter().enumerate() {
            if group_index > 0 {
                x = x.saturating_add(3);
            }
            x = x.saturating_add(UnicodeWidthStr::width(group.label) as u16 + 2);
            for (choice_index, choice) in group.choices.iter().enumerate() {
                if choice_index > 0 {
                    x = x.saturating_add(1);
                }
                let width = UnicodeWidthStr::width(choice.label) as u16
                    + if choice.selected { 2 } else { 0 };
                if x < area.right() {
                    let visible_width = width.min(area.right().saturating_sub(x));
                    if visible_width == width {
                        regions.push((group_index, choice_index, Rect::new(x, area.y, width, 1)));
                    }
                }
                x = x.saturating_add(width);
            }
        }
        regions
    }
}

impl NavigationRow<'_> {
    pub fn line(self, width: usize, visual: &TuiVisualStyle) -> Line<'static> {
        let marker_width = width.min(2);
        let available = width.saturating_sub(marker_width);
        let selected_style = Style::default()
            .fg(visual.selection_text)
            .bg(visual.selection_background);
        let base_style = if self.selected {
            selected_style
        } else {
            Style::default().fg(visual.text)
        };
        let mut spans = vec![Span::styled(
            fit(if self.selected { "▌" } else { "" }, marker_width),
            if self.selected {
                selected_marker_style(visual)
            } else {
                base_style
            },
        )];
        if available < 30 {
            spans.push(Span::styled(
                fit(self.label, available),
                base_style.add_modifier(Modifier::BOLD),
            ));
        } else {
            let label_width = (available / 3).clamp(14, 24);
            let description_width = available.saturating_sub(label_width + 1);
            spans.push(Span::styled(
                fit(self.label, label_width),
                base_style.add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(" ", base_style));
            spans.push(Span::styled(
                fit(self.description, description_width),
                if self.selected {
                    selected_style
                } else {
                    Style::default().fg(visual.text_muted)
                },
            ));
        }
        Line::from(spans).alignment(Alignment::Left)
    }
}

impl SelectableRow<'_> {
    pub fn line(self, width: usize, visual: &TuiVisualStyle) -> Line<'static> {
        let marker = if self.selected { "▌ " } else { "  " };
        let marker_width = UnicodeWidthStr::width(marker);
        let label = fit(self.label, width.saturating_sub(marker_width));
        let style = if self.selected {
            Style::default()
                .fg(visual.selection_text)
                .bg(visual.selection_background)
                .add_modifier(Modifier::BOLD)
        } else if self.unavailable {
            Style::default().fg(visual.text_muted)
        } else {
            Style::default().fg(visual.text)
        };
        Line::from(vec![
            Span::styled(
                marker,
                if self.selected {
                    selected_marker_style(visual)
                } else {
                    style
                },
            ),
            Span::styled(label, style),
        ])
        .alignment(Alignment::Center)
    }
}

pub(super) struct DecisionTableRow<'a> {
    pub cells: &'a [&'a str],
    pub widths: &'a [usize],
    pub header: bool,
    pub selectable: bool,
    pub selected: bool,
}

impl DecisionTableRow<'_> {
    pub fn line(self, visual: &TuiVisualStyle) -> Line<'static> {
        let selected_style = Style::default()
            .fg(visual.selection_text)
            .bg(visual.selection_background);
        let mut spans = Vec::new();
        if self.selectable {
            spans.push(Span::styled(
                if self.selected { "▌ " } else { "  " },
                if self.selected {
                    selected_marker_style(visual)
                } else {
                    Style::default()
                },
            ));
        }
        for (index, (cell, width)) in self.cells.iter().zip(self.widths).enumerate() {
            if index > 0 {
                spans.push(Span::styled(
                    "│",
                    if self.selected {
                        selected_style.fg(visual.border)
                    } else {
                        Style::default().fg(visual.border_subtle)
                    },
                ));
            }
            let text = fit(cell, *width);
            let color = if self.header {
                visual.text_muted
            } else if index == 0 {
                visual.text
            } else {
                visual.text_secondary
            };
            spans.push(Span::styled(
                text,
                if self.selected {
                    selected_style
                } else {
                    Style::default().fg(color)
                },
            ));
        }
        Line::from(spans).alignment(Alignment::Center)
    }
}

fn selected_marker_style(visual: &TuiVisualStyle) -> Style {
    Style::default()
        .fg(visual.accent)
        .bg(visual.selection_background)
        .add_modifier(Modifier::BOLD)
}

pub(super) struct OverlayFrame<'a> {
    pub title: Option<&'a str>,
}

impl OverlayFrame<'_> {
    pub fn content_area(area: Rect) -> Rect {
        Rect {
            x: area.x.saturating_add(2),
            y: area.y.saturating_add(2),
            width: area.width.saturating_sub(4),
            height: area.height.saturating_sub(4),
        }
    }

    pub fn render_shell(self, frame: &mut Frame<'_>, area: Rect, visual: &TuiVisualStyle) -> Rect {
        frame.render_widget(Clear, area);
        let surface = Style::default()
            .fg(visual.text)
            .bg(visual.overlay_background);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(
                Style::default()
                    .fg(visual.border)
                    .bg(visual.overlay_background),
            )
            .style(surface);
        if let Some(title) = self.title {
            block = block.title(overlay_title(title, visual));
        }
        frame.render_widget(block, area);
        Self::content_area(area)
    }

    pub fn render(
        self,
        frame: &mut Frame<'_>,
        area: Rect,
        lines: Vec<Line<'static>>,
        visual: &TuiVisualStyle,
    ) {
        self.render_aligned(frame, area, lines, Alignment::Center, visual);
    }

    pub fn render_aligned(
        self,
        frame: &mut Frame<'_>,
        area: Rect,
        lines: Vec<Line<'static>>,
        alignment: Alignment,
        visual: &TuiVisualStyle,
    ) {
        let surface = Style::default()
            .fg(visual.text)
            .bg(visual.overlay_background);
        let content_area = self.render_shell(frame, area, visual);
        frame.render_widget(
            Paragraph::new(lines)
                .style(surface)
                .alignment(alignment)
                .wrap(Wrap { trim: false }),
            content_area,
        );
    }
}

fn overlay_title(title: &str, visual: &TuiVisualStyle) -> Line<'static> {
    let background = visual.overlay_background;
    Line::from(vec![
        Span::styled("─", Style::default().fg(visual.border).bg(background)),
        Span::styled("[ ", Style::default().fg(visual.text_muted).bg(background)),
        Span::styled(
            title.to_string(),
            Style::default()
                .fg(visual.accent)
                .bg(background)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ]", Style::default().fg(visual.text_muted).bg(background)),
    ])
}

pub(super) fn render_scrollbar(
    frame: &mut Frame<'_>,
    slot: PaneScrollbarSlot,
    state: &mut ScrollbarState,
    visual: &TuiVisualStyle,
) {
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_style(Style::default().fg(visual.text_muted))
            .track_style(Style::default().fg(visual.text_faint))
            .begin_style(Style::default().fg(visual.text_muted))
            .end_style(Style::default().fg(visual.text_muted)),
        slot.area,
        state,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;
    use test_r::test;

    fn render(width: u16, height: u16, draw: impl FnOnce(&mut Frame<'_>)) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        terminal.backend().buffer().clone()
    }

    fn text(buffer: &Buffer) -> String {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn pane_layout_owns_one_or_more_pane_geometry_and_body_boundaries() {
        let visual = TuiVisualStyle::production();
        let single = PaneLayout::horizontal(Rect::new(0, 0, 80, 1), &[1]);
        assert_eq!(single.panes, vec![Rect::new(0, 0, 80, 1)]);
        assert!(single.dividers.is_empty());

        let layout = PaneLayout::horizontal(Rect::new(0, 0, 80, 5), &[3, 2, 1]);
        let regions = layout.regions(&[0, 0, 0]);
        assert_eq!(layout.panes.len(), 3);
        assert_eq!(layout.dividers.len(), 2);
        assert!(
            layout
                .panes
                .windows(2)
                .zip(&layout.dividers)
                .all(|(panes, divider)| panes[0].right() == divider.x
                    && divider.right() == panes[1].x)
        );
        let buffer = render(80, 5, |frame| {
            layout.render_body_boundaries(frame, &regions, &visual);
        });
        assert!((0..5).all(|y| buffer[(0, y)].symbol() == "│"));
        for divider in &layout.dividers {
            assert!((0..5).all(|y| buffer[(divider.x, y)].symbol() == "│"));
            assert!((0..5).all(|y| buffer[(divider.x + 1, y)].symbol() != "│"));
        }
        assert!((0..5).all(|y| buffer[(79, y)].symbol() == " "));
    }

    #[test]
    fn pane_chrome_owns_recursive_headers_spines_and_dividers() {
        let visual = TuiVisualStyle::production();
        let chrome = PaneChrome {
            area: Rect::new(0, 0, 40, 8),
        };
        let primary = Rect::new(0, 0, 23, 8);
        let divider = Rect::new(23, 0, 1, 8);
        let secondary = Rect::new(24, 0, 16, 8);
        let primary_body = chrome.body_area(primary);
        let secondary_body = chrome.body_area(secondary);

        assert_eq!(chrome.content_area(primary_body).x, 1);
        assert_eq!(chrome.content_area(secondary_body).x, secondary.x);
        assert_eq!(
            chrome.region(primary_body, 99).scrollbar.unwrap().area.x,
            22
        );
        assert_eq!(
            chrome.region(secondary_body, 99).scrollbar.unwrap().area.x,
            39
        );

        let buffer = render(40, 8, |frame| {
            frame.render_widget(
                Paragraph::new("").style(Style::default().bg(visual.surface)),
                frame.area(),
            );
            chrome.render_header(frame, primary, "Primary", PaneFocus::Active, &visual);
            chrome.render_header(frame, secondary, "Secondary", PaneFocus::Idle, &visual);
            chrome.render_body_boundary(frame, primary_body, &visual);
            chrome.render_body_boundary(frame, secondary_body, &visual);
            chrome.render_dividers(frame, &[divider], &visual);
        });

        assert_eq!(buffer[(0, 0)].symbol(), "│");
        assert_eq!(buffer[(23, 0)].symbol(), "┬");
        assert!((1..8).all(|y| buffer[(0, y)].symbol() == "│"));
        assert!((1..8).all(|y| matches!(buffer[(23, y)].symbol(), "│" | "┃")));
        assert!((1..8).any(|y| buffer[(23, y)].symbol() == "┃"));
        assert!((1..8).all(|y| buffer[(23, y)].bg == visual.surface));
        assert!((1..8).all(|y| {
            buffer[(23, y)].fg == visual.border_subtle || buffer[(23, y)].fg == visual.accent
        }));
        assert!((1..8).all(|y| buffer[(24, y)].symbol() != "│"));
    }

    #[test]
    fn pane_chrome_integrates_stacked_headers_into_horizontal_dividers() {
        let visual = TuiVisualStyle::production();
        let chrome = PaneChrome {
            area: Rect::new(0, 0, 40, 8),
        };
        let divider = Rect::new(0, 4, 40, 1);
        let secondary = Rect::new(0, 4, 40, 4);

        let buffer = render(40, 8, |frame| {
            frame.render_widget(
                Paragraph::new("").style(Style::default().bg(visual.surface)),
                frame.area(),
            );
            chrome.render_dividers(frame, &[divider], &visual);
            chrome.render_header(frame, secondary, "Server", PaneFocus::Active, &visual);
        });
        let row = (0..40).map(|x| buffer[(x, 4)].symbol()).collect::<String>();

        assert!(row.starts_with("├─[ Server ]"), "{row}");
        assert!(!row.contains('━'), "{row}");
        let tail = row.strip_prefix("├─[ Server ]").expect("stacked title");
        assert!(tail.ends_with('┤'), "{row}");
        assert!(
            tail.trim_end_matches('┤')
                .chars()
                .all(|symbol| symbol == '─'),
            "{row}"
        );
    }

    #[test]
    fn pane_regions_assign_roles_scrollbars_and_exact_content_widths() {
        for area in [
            Rect::new(4, 2, 80, 10),
            Rect::new(0, 0, 7, 2),
            Rect::new(0, 0, 1, 1),
        ] {
            let single = PaneLayout::horizontal(area, &[1]);
            let plain = single.regions(&[area.height as usize]);
            let scrolling = single.regions(&[area.height as usize + 1]);
            assert_eq!(plain[0].role, PaneRole::Single);
            assert!(plain[0].scrollbar.is_none());
            assert_eq!(
                scrolling[0].scrollbar.is_some(),
                plain[0].content_area.width > 0
            );
            assert_eq!(
                plain[0]
                    .content_area
                    .width
                    .saturating_sub(scrolling[0].content_area.width),
                u16::from(plain[0].content_area.width > 0)
            );

            let layout = PaneLayout::horizontal(area, &[1, 1, 1]);
            let plain = layout.regions(&[0, 0, 0]);
            let scrolling = layout.regions(&[usize::MAX; 3]);
            assert_eq!(
                scrolling
                    .iter()
                    .map(|region| region.role)
                    .collect::<Vec<_>>(),
                vec![PaneRole::Left, PaneRole::Middle, PaneRole::Right]
            );
            for (index, region) in scrolling.iter().enumerate() {
                let expected = plain[index].content_area.width > 0 && region.pane_area.height > 0;
                assert_eq!(region.scrollbar.is_some(), expected);
                if let Some(slot) = region.scrollbar {
                    assert_eq!(slot.area.x, region.pane_area.right() - 1);
                    assert_eq!(region.content_area.right(), slot.area.x);
                    assert!(
                        !region
                            .resize_dividers
                            .before
                            .into_iter()
                            .chain(region.resize_dividers.after)
                            .any(|divider| divider == slot.area)
                    );
                }
            }
            for index in 0..3 {
                assert_eq!(
                    plain[index]
                        .content_area
                        .width
                        .saturating_sub(scrolling[index].content_area.width),
                    u16::from(plain[index].content_area.width > 0)
                );
            }
        }
    }

    #[test]
    fn pane_hit_testing_keeps_scrollbars_and_resize_dividers_distinct() {
        let layout = PaneLayout::horizontal(Rect::new(0, 0, 30, 6), &[1, 1, 1]);
        let regions = layout.regions(&[20, 20, 20]);
        for region in &regions {
            let slot = region.scrollbar.unwrap();
            assert!(!layout.dividers.iter().any(|divider| *divider == slot.area));
            assert_eq!(
                layout.hit_test(&regions, slot.area.x, slot.area.y),
                Some(PaneHitTarget::Scrollbar { pane: region.index })
            );
        }
        for (index, divider) in layout.dividers.iter().enumerate() {
            assert_eq!(
                layout.hit_test(&regions, divider.x, divider.y),
                Some(PaneHitTarget::ResizeDivider {
                    before: index,
                    after: index + 1,
                })
            );
        }
        let body = regions[1].content_area;
        if body.width > 0 {
            assert_eq!(
                layout.hit_test(&regions, body.x, body.y),
                Some(PaneHitTarget::Body { pane: 1 })
            );
        }
    }

    #[test]
    fn pane_hit_testing_finds_nested_horizontal_resize_dividers() {
        let layout = PaneLayout::horizontal(Rect::new(0, 0, 30, 10), &[1, 1]);
        let primary = layout.regions(&[0, 0])[0];
        let handle = Rect::new(16, 4, 14, 1);
        let upper = PaneRegion::new(
            1,
            PaneRole::Right,
            Rect::new(16, 0, 14, 4),
            0,
            PaneResizeDividers {
                before: layout.dividers.first().copied(),
                after: Some(handle),
            },
        );
        let lower = PaneRegion::new(
            2,
            PaneRole::Right,
            Rect::new(16, 5, 14, 5),
            0,
            PaneResizeDividers {
                before: Some(handle),
                after: None,
            },
        );
        assert_eq!(
            layout.hit_test(&[primary, upper, lower], handle.x, handle.y),
            Some(PaneHitTarget::ResizeDivider {
                before: 1,
                after: 2,
            })
        );
    }

    #[test]
    fn left_pane_scrollbar_uses_the_trailing_edge_and_preserves_the_body_spine() {
        let visual = TuiVisualStyle::production();
        let body = PaneLayout::horizontal(Rect::new(0, 0, 20, 4), &[1, 1]);
        let regions = body.regions(&[10, 0]);
        let buffer = render(20, 4, |frame| {
            body.render_body_boundaries(frame, &regions, &visual);
            let mut state = ScrollbarState::new(10).viewport_content_length(4);
            render_scrollbar(frame, regions[0].scrollbar.unwrap(), &mut state, &visual);
        });
        assert!((0..4).all(|y| buffer[(0, y)].symbol() == "│"));
        let slot = regions[0].scrollbar.unwrap();
        assert_eq!(slot.area.x, regions[0].pane_area.right() - 1);
        assert_ne!(buffer[(slot.area.x, slot.area.y)].symbol(), " ");
        assert!((0..4).all(|y| buffer[(body.dividers[0].x, y)].symbol() == "│"));
    }

    #[test]
    fn header_and_workspace_selector_own_connected_shell_grammar() {
        let visual = TuiVisualStyle::production();
        let buffer = render(72, 2, |frame| {
            ContextHeader {
                pairs: &[
                    ContextPair { value: "example" },
                    ContextPair { value: "local" },
                ],
            }
            .render(frame, Rect::new(0, 0, 72, 1), &visual);
            WorkspaceSelector {
                items: &[
                    WorkspaceItem {
                        key: "1",
                        label: "Home",
                        active: true,
                    },
                    WorkspaceItem {
                        key: "2",
                        label: "Dev",
                        active: false,
                    },
                ],
                junctions: &[50],
            }
            .render(frame, Rect::new(0, 1, 72, 1), &visual);
        });
        let text = text(&buffer);
        assert!(text.contains("┌ GOLEM · example/local"));
        assert!(text.contains("├─[ 1 Home ]──( 2 Dev )"));
        assert_eq!(buffer[(50, 1)].symbol(), "┴");
        assert_eq!(buffer[(71, 1)].symbol(), "┘");
    }

    #[test]
    fn header_and_workspace_selector_reduce_before_clipping() {
        let visual = TuiVisualStyle::production();
        let buffer = render(50, 2, |frame| {
            ContextHeader {
                pairs: &[
                    ContextPair {
                        value: "preview-app",
                    },
                    ContextPair { value: "local" },
                    ContextPair { value: "local" },
                ],
            }
            .render(frame, Rect::new(0, 0, 50, 1), &visual);
            WorkspaceSelector {
                items: &[
                    WorkspaceItem {
                        key: "1",
                        label: "Overview",
                        active: true,
                    },
                    WorkspaceItem {
                        key: "2",
                        label: "Workbench",
                        active: false,
                    },
                    WorkspaceItem {
                        key: "3",
                        label: "Resources",
                        active: false,
                    },
                ],
                junctions: &[],
            }
            .render(frame, Rect::new(0, 1, 50, 1), &visual);
        });
        let text = text(&buffer);
        assert!(text.contains("┌ GOLEM · preview-app/local/local"));
        assert!(!text.contains("app preview-app"));
        assert!(text.contains("├─[1]──(2)──(3)"));
        assert!(!text.contains("Overview"));
        assert_eq!(buffer[(49, 1)].symbol(), "┘");
    }

    #[test]
    fn workspace_selector_never_overwrites_a_label_with_a_junction() {
        let visual = TuiVisualStyle::production();
        let buffer = render(32, 1, |frame| {
            WorkspaceSelector {
                items: &[WorkspaceItem {
                    key: "1",
                    label: "Overview",
                    active: true,
                }],
                junctions: &[4],
            }
            .render(frame, frame.area(), &visual);
        });
        assert_eq!(buffer[(4, 0)].symbol(), "1");
        assert!(!text(&buffer).contains('┴'));
    }

    #[test]
    fn search_rows_share_alignment_and_selection_width() {
        let visual = TuiVisualStyle::production();
        let input = SearchInput {
            query: "dep",
            placeholder: "search",
        }
        .line(20, &visual);
        let selected = SelectableRow {
            label: "Deploy",
            selected: true,
            unavailable: false,
        }
        .line(20, &visual);
        let buffer = render(20, 2, |frame| {
            frame.render_widget(Paragraph::new(input), Rect::new(0, 0, 20, 1));
            frame.render_widget(Paragraph::new(selected), Rect::new(0, 1, 20, 1));
        });
        assert_eq!(buffer[(0, 0)].symbol(), "›");
        assert_eq!(buffer[(0, 0)].bg, visual.input_background);
        assert_eq!(buffer[(0, 1)].symbol(), "▌");
        assert_eq!(buffer[(0, 1)].fg, visual.accent);
        assert!((0..20).all(|x| buffer[(x, 1)].bg == visual.selection_background));
    }

    #[test]
    fn navigation_rows_keep_label_and_description_columns_stable() {
        let visual = TuiVisualStyle::production();
        let selected = NavigationRow {
            label: "Metrics",
            description: "Open curated dashboards",
            selected: true,
        }
        .line(52, &visual);
        let idle = NavigationRow {
            label: "Configuration",
            description: "Browse environment and server data",
            selected: false,
        }
        .line(52, &visual);
        let buffer = render(52, 2, |frame| {
            frame.render_widget(Paragraph::new(selected), Rect::new(0, 0, 52, 1));
            frame.render_widget(Paragraph::new(idle), Rect::new(0, 1, 52, 1));
        });
        let rendered = text(&buffer);

        assert!(rendered.contains("Metrics"), "{rendered}");
        assert!(rendered.contains("Open curated dashboards"), "{rendered}");
        assert!(rendered.contains("Configuration"), "{rendered}");
        assert!((0..52).all(|x| buffer[(x, 0)].bg == visual.selection_background));
    }

    #[test]
    fn control_strip_uses_one_selection_grammar_for_multiple_groups() {
        let visual = TuiVisualStyle::production();
        let view = [
            ControlChoice {
                label: "Dashboard",
                selected: true,
            },
            ControlChoice {
                label: "Explore",
                selected: false,
            },
        ];
        let source = [
            ControlChoice {
                label: "Agents",
                selected: false,
            },
            ControlChoice {
                label: "Server",
                selected: true,
            },
        ];
        let groups = [
            ControlGroup {
                label: "View",
                choices: &view,
            },
            ControlGroup {
                label: "Source",
                choices: &source,
            },
        ];
        let line = ControlStrip {
            groups: &groups,
            status: Some("Scope environment"),
        }
        .line(&visual);
        let rendered = line
            .spans
            .iter()
            .map(|span| span.content.to_string())
            .collect::<String>();

        assert_eq!(
            rendered,
            "View  [Dashboard] Explore   Source  Agents [Server]   Scope environment"
        );
    }

    #[test]
    fn control_strip_exposes_only_fully_visible_choice_regions() {
        let visual = TuiVisualStyle::production();
        let choices = [
            ControlChoice {
                label: "Dashboard",
                selected: true,
            },
            ControlChoice {
                label: "Explore",
                selected: false,
            },
        ];
        let groups = [ControlGroup {
            label: "View",
            choices: &choices,
        }];
        let mut regions = Vec::new();
        let buffer = render(20, 1, |frame| {
            regions = (ControlStrip {
                groups: &groups,
                status: None,
            })
            .render(frame, frame.area(), &visual);
        });

        assert!(text(&buffer).contains("View  [Dashboard] Ex"));
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0], (0, 0, Rect::new(6, 0, 11, 1)));
    }

    #[test]
    fn related_actions_expose_only_visible_available_hit_regions() {
        let visual = TuiVisualStyle::production();
        let actions = [
            RelatedAction {
                label: "Agent",
                available: true,
            },
            RelatedAction {
                label: "Oplog",
                available: false,
            },
            RelatedAction {
                label: "Metrics",
                available: true,
            },
        ];
        let mut regions = Vec::new();
        let buffer = render(48, 1, |frame| {
            regions = RelatedActions { actions: &actions }.render(frame, frame.area(), &visual);
        });
        let rendered = text(&buffer);

        assert!(
            rendered.contains("Related  ( Agent )  ( Oplog )  ( Metrics )"),
            "{rendered}"
        );
        assert!(regions[0].is_some());
        assert!(regions[1].is_none());
        assert!(regions[2].is_some());
    }

    #[test]
    fn breadcrumbs_keep_root_and_current_while_middle_eliding_long_subjects() {
        let visual = TuiVisualStyle::production();
        let items = [
            BreadcrumbItem {
                label: "Agents",
                current: false,
            },
            BreadcrumbItem {
                label: "Agent(\"a-very-long-identifier\")",
                current: false,
            },
            BreadcrumbItem {
                label: "SSH",
                current: true,
            },
        ];
        let mut regions = Vec::new();
        let buffer = render(38, 1, |frame| {
            regions = BreadcrumbBar { items: &items }.render(frame, frame.area(), &visual);
        });
        let rendered = text(&buffer);

        assert!(rendered.contains("Agents"), "{rendered}");
        assert!(rendered.contains('…'), "{rendered}");
        assert!(rendered.contains("SSH"), "{rendered}");
        assert!(regions.iter().all(Option::is_some));

        let tiny = render(1, 1, |frame| {
            let regions = BreadcrumbBar { items: &items }.render(frame, frame.area(), &visual);
            assert!(regions.iter().all(Option::is_none));
        });
        assert_eq!(tiny.area.width, 1);
    }

    #[test]
    fn search_input_keeps_an_end_cursor_visible_for_long_unicode_queries() {
        let visual = TuiVisualStyle::production();
        let input = SearchInput {
            query: "prefix-ávíztűrő",
            placeholder: "search",
        };
        let line = input.line(10, &visual);
        let rendered = line
            .spans
            .iter()
            .map(|span| span.content.to_string())
            .collect::<String>();

        assert_eq!(UnicodeWidthStr::width(rendered.as_str()), 10);
        assert!(input.cursor_column(10) < 10);
        assert!(rendered.contains("víztűrő"), "{rendered}");
    }

    #[test]
    fn popup_notices_are_centered_without_changing_inline_notices() {
        let visual = TuiVisualStyle::production();
        let inline = Notice {
            kind: NoticeKind::Info,
            message: "message",
        }
        .line(&visual);
        let popup = Notice {
            kind: NoticeKind::Info,
            message: "message",
        }
        .popup_line(&visual);

        assert_eq!(inline.alignment, None);
        assert_eq!(popup.alignment, Some(Alignment::Center));
    }

    #[test]
    fn wrapped_popup_notices_keep_centering_and_styled_words() {
        let visual = TuiVisualStyle::production();
        let lines = wrap_styled_line(
            Notice {
                kind: NoticeKind::Warning,
                message: "A longer popup message wraps without losing its label",
            }
            .popup_line(&visual),
            24,
        );

        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.width() <= 24));
        assert!(
            lines
                .iter()
                .all(|line| line.alignment == Some(Alignment::Center))
        );
        assert!(
            lines
                .first()
                .expect("first wrapped notice line")
                .spans
                .iter()
                .map(|span| span.content.as_ref() as &str)
                .collect::<String>()
                .contains("Warning")
        );
    }

    #[test]
    fn selected_action_and_editing_field_have_distinct_active_styles() {
        let visual = TuiVisualStyle::production();
        let buffer = render(40, 2, |frame| {
            frame.render_widget(
                Paragraph::new(
                    ActionButton {
                        label: "Run",
                        selected: true,
                    }
                    .line(&visual),
                ),
                Rect::new(0, 0, 40, 1),
            );
            frame.render_widget(
                Paragraph::new(
                    ReviewFieldRow {
                        label: "language",
                        value: "typescript",
                        label_width: 12,
                        selected: true,
                        editing: true,
                    }
                    .line(40, &visual),
                ),
                Rect::new(0, 1, 40, 1),
            );
        });

        assert_eq!(buffer[(18, 0)].bg, visual.accent);
        assert_eq!(buffer[(0, 1)].symbol(), "▌");
        assert_eq!(buffer[(15, 1)].bg, visual.input_background);
    }

    #[test]
    fn command_rows_highlight_matched_characters_in_visible_fields() {
        let visual = TuiVisualStyle::production();
        let command = CommandRow {
            category: CommandMarker {
                glyph: "⌕",
                style: Style::default().fg(visual.success),
                matched: true,
            },
            risk: None,
            label: "Ops",
            shortcut: Some("ctrl+x o"),
            description: "Navigate to Ops",
            label_matches: &[0, 1, 2],
            shortcut_matches: &[],
            description_matches: &[12, 13, 14],
            selected: false,
            unavailable: false,
        }
        .line(60, &visual);
        let buffer = render(60, 1, |frame| {
            frame.render_widget(Paragraph::new(command), frame.area());
        });

        assert!(
            (0..60).any(|x| buffer[(x, 0)].bg == visual.search_match_background),
            "expected a visible match highlight"
        );
        assert_eq!(buffer[(2, 0)].symbol(), "⌕");
        assert_eq!(buffer[(2, 0)].bg, visual.search_match_background);
        assert_eq!(buffer[(4, 0)].symbol(), " ");
        assert_eq!(buffer[(6, 0)].symbol(), "O");
    }

    #[test]
    fn command_rows_keep_a_separator_between_label_and_description() {
        let visual = TuiVisualStyle::production();
        let command = CommandRow {
            category: CommandMarker {
                glyph: "→",
                style: Style::default().fg(visual.info),
                matched: false,
            },
            risk: None,
            label: "1234567890123456",
            shortcut: None,
            description: "Description",
            label_matches: &[],
            shortcut_matches: &[],
            description_matches: &[],
            selected: false,
            unavailable: false,
        }
        .line(40, &visual);
        let buffer = render(40, 1, |frame| {
            frame.render_widget(Paragraph::new(command), frame.area());
        });

        assert_eq!(buffer[(21, 0)].symbol(), "6");
        assert_eq!(buffer[(22, 0)].symbol(), " ");
        assert_eq!(buffer[(23, 0)].symbol(), "D");
    }

    #[test]
    fn fit_and_wrap_respect_wide_and_combining_terminal_widths() {
        assert_eq!(UnicodeWidthStr::width(fit("abcd界x", 6).as_str()), 6);
        assert_eq!(fit("abcd界x", 6), "abcd… ");
        assert_eq!(fit("ab🙂cd", 5), "ab🙂…");
        assert_eq!(fit("e\u{301}cho", 5), "e\u{301}cho ");

        let wrapped = wrap_cell("界面e\u{301}cho", 4);
        assert_eq!(wrapped, vec!["界面", "e\u{301}cho"]);
        assert!(
            wrapped
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) == 4)
        );
    }

    fn pane_table_columns() -> [PaneTableColumn<'static>; 3] {
        [
            PaneTableColumn {
                id: "name",
                title: "Name",
                minimum_width: 6,
                width: 6,
                alignment: Alignment::Left,
                required: true,
                default_visible: true,
                policy: CellPolicy::Ellipsis,
            },
            PaneTableColumn {
                id: "owner",
                title: "Owner",
                minimum_width: 5,
                width: 5,
                alignment: Alignment::Left,
                required: false,
                default_visible: false,
                policy: CellPolicy::Ellipsis,
            },
            PaneTableColumn {
                id: "description",
                title: "Description",
                minimum_width: 8,
                width: 8,
                alignment: Alignment::Left,
                required: false,
                default_visible: true,
                policy: CellPolicy::WrapSelected,
            },
        ]
    }

    #[test]
    fn pane_table_columns_toggle_transactionally_and_required_columns_stay_visible() {
        let columns = pane_table_columns();
        let mut table = PaneTableState::new(&columns, 0);
        let original = table.clone();
        let mut cancelled = ColumnChooserState::new(&table);
        cancelled.toggle(&columns, 1);
        assert_eq!(table, original);

        let mut applied = ColumnChooserState::new(&table);
        applied.toggle(&columns, 1);
        applied.apply(&mut table);
        assert!(table.column_visible("owner"));
        table.set_column_visible(&columns, "name", false);
        assert!(table.column_visible("name"));
    }

    #[test]
    fn cursor_collection_state_tracks_continuations_and_loaded_depth() {
        let mut state = CursorCollectionState::<Option<u64>>::new(200);
        assert_eq!(state.request_limit(false), 200);
        assert!(!state.has_more());

        state.finish_request(
            false,
            BTreeMap::from([("cart".to_string(), Some(17)), ("orders".to_string(), None)]),
        );
        assert!(state.has_more());
        assert_eq!(state.request_limit(true), 200);
        assert_eq!(state.cursors().get("cart"), Some(&Some(17)));
        assert_eq!(state.cursors().get("orders"), Some(&None));

        state.finish_request(true, BTreeMap::from([("cart".to_string(), Some(42))]));
        assert_eq!(state.loaded_depth(), 2);
        assert_eq!(state.request_limit(false), 400);

        state.reset();
        assert_eq!(state.loaded_depth(), 1);
        assert!(!state.has_more());
    }

    #[test]
    fn pane_table_horizontal_offset_clamps_and_keeps_marker_frozen() {
        let visual = TuiVisualStyle::production();
        let columns = pane_table_columns();
        let mut state = PaneTableState::new(&columns, 0);
        state.horizontal_offset = u16::MAX;
        state.clamp_offset(&columns, 8);
        assert_eq!(state.horizontal_offset, 7);
        state.pan_right(&columns, 8);
        assert_eq!(state.horizontal_offset, 7);
        let rows: &[&[&str]] = &[&["checkout", "team", "a long selected description"]];
        let buffer = render(10, 5, |frame| {
            PaneTable {
                columns: &columns,
                rows,
                state: &state,
                cell_tones: None,
                rich_cells: None,
                row_markers: None,
                first_row_index: 0,
            }
            .render(frame, frame.area(), &visual);
        });
        assert_eq!(buffer[(0, 1)].symbol(), "▌");
        state.pan_left();
        assert_eq!(state.horizontal_offset, 6);
    }

    #[test]
    fn pane_table_wraps_only_selected_rows_and_fills_their_full_height() {
        let visual = TuiVisualStyle::production();
        let columns = pane_table_columns();
        let state = PaneTableState::new(&columns, 0);
        let rows: &[&[&str]] = &[
            &["first", "one", "abcdefghijklmnop"],
            &["second", "two", "qrstuvwxyzabcdef"],
        ];
        let row_markers = ["✓", "✓"];
        let table = PaneTable {
            columns: &columns,
            rows,
            state: &state,
            cell_tones: None,
            rich_cells: None,
            row_markers: Some(&row_markers),
            first_row_index: 0,
        };
        assert_eq!(table.height(), 4);
        let buffer = render(24, 4, |frame| table.render(frame, frame.area(), &visual));
        assert_eq!(buffer[(0, 1)].symbol(), "▌");
        assert_eq!(buffer[(0, 2)].symbol(), "▌");
        assert_eq!(buffer[(1, 1)].symbol(), "✓");
        assert_eq!(buffer[(1, 2)].symbol(), " ");
        assert_eq!(buffer[(1, 3)].symbol(), "✓");
        assert_eq!(buffer[(0, 1)].fg, visual.accent);
        assert_eq!(buffer[(0, 2)].fg, visual.accent);
        assert_eq!(buffer[(1, 3)].fg, visual.accent);
        assert!((0..24).all(|x| buffer[(x, 1)].bg == visual.table_selected_odd_background));
        assert!((0..24).all(|x| buffer[(x, 2)].bg == visual.table_selected_odd_background));
        assert!(text(&buffer).contains("qrstuvw…"));
    }

    #[test]
    fn pane_table_window_and_hit_testing_follow_wrapped_visual_rows() {
        let columns = pane_table_columns();
        let state = PaneTableState::new(&columns, 1);
        let rows: &[&[&str]] = &[
            &["first", "one", "short"],
            &["second", "two", "abcdefghijklmnop"],
            &["third", "three", "short"],
        ];
        let table = PaneTable {
            columns: &columns,
            rows,
            state: &state,
            cell_tones: None,
            rich_cells: None,
            row_markers: None,
            first_row_index: 0,
        };

        let window = table.window_from(3, 0);
        assert_eq!(window.start_row, 1);
        assert_eq!(window.selected_row, 0);
        assert_eq!(table.row_at_visual_line(window.start_row, 0), Some(1));
        assert_eq!(table.row_at_visual_line(window.start_row, 1), Some(1));
        assert_eq!(table.row_at_visual_line(window.start_row, 2), Some(2));
    }

    #[test]
    fn pane_table_window_preserves_a_visible_viewport_anchor() {
        let columns = pane_table_columns();
        let rows: &[&[&str]] = &[
            &["zero", "", ""],
            &["one", "", ""],
            &["two", "", ""],
            &["three", "", ""],
            &["four", "", ""],
            &["five", "", ""],
            &["six", "", ""],
        ];
        let state = PaneTableState::new(&columns, 4);
        let table = PaneTable {
            columns: &columns,
            rows,
            state: &state,
            cell_tones: None,
            rich_cells: None,
            row_markers: None,
            first_row_index: 0,
        };

        let window = table.window_from(5, 3);
        assert_eq!(window.start_row, 3);
        assert_eq!(window.selected_row, 1);
    }

    #[test]
    fn responsive_table_columns_use_available_width_for_long_content() {
        let columns = pane_table_columns();
        let mut state = PaneTableState::new(&columns, 0);
        state.set_column_visible(&columns, "owner", true);
        let rows: &[&[&str]] = &[&[
            "checkout-agent-identifier",
            "platform-observability",
            "long details remain visible when the pane has room",
        ]];

        let narrow = responsive_table_columns(&columns, rows, &state, 24);
        let wide = responsive_table_columns(&columns, rows, &state, 48);

        assert_eq!(pane_table_virtual_width(&narrow, &state), 24);
        assert_eq!(pane_table_virtual_width(&wide, &state), 48);
        assert!(wide[0].width > narrow[0].width);
        assert!(wide[1].width > narrow[1].width);
        assert!(wide[2].width > narrow[2].width);
    }

    #[test]
    fn pane_table_right_aligns_numeric_headers_and_cells() {
        let visual = TuiVisualStyle::production();
        let columns = [PaneTableColumn {
            id: "count",
            title: "Count",
            minimum_width: 8,
            width: 8,
            alignment: Alignment::Right,
            required: true,
            default_visible: true,
            policy: CellPolicy::Ellipsis,
        }];
        let state = PaneTableState::new(&columns, 0);
        let rows: &[&[&str]] = &[&["42"]];
        let buffer = render(10, 2, |frame| {
            PaneTable {
                columns: &columns,
                rows,
                state: &state,
                cell_tones: None,
                rich_cells: None,
                row_markers: None,
                first_row_index: 0,
            }
            .render(frame, frame.area(), &visual);
        });

        assert_eq!(buffer[(5, 0)].symbol(), "C");
        assert_eq!(buffer[(8, 1)].symbol(), "4");
        assert_eq!(buffer[(9, 1)].symbol(), "2");
    }

    #[test]
    fn help_and_command_rows_are_left_aligned_single_line_tables() {
        let visual = TuiVisualStyle::production();
        let help = HelpRow {
            key: "ctrl+x v",
            label: "Switch Overview / Metrics",
        }
        .line(48, &visual);
        let command = CommandRow {
            category: CommandMarker {
                glyph: "▶",
                style: Style::default().fg(visual.accent),
                matched: false,
            },
            risk: Some(CommandMarker {
                glyph: "!",
                style: Style::default().fg(visual.marker),
                matched: false,
            }),
            label: "A command with a long name",
            shortcut: Some("ctrl+x v"),
            description: "A description that must never wrap into another row",
            label_matches: &[],
            shortcut_matches: &[],
            description_matches: &[],
            selected: true,
            unavailable: false,
        }
        .line(48, &visual);
        let buffer = render(48, 2, |frame| {
            frame.render_widget(Paragraph::new(help), Rect::new(0, 0, 48, 1));
            frame.render_widget(Paragraph::new(command), Rect::new(0, 1, 48, 1));
        });

        assert_eq!(buffer[(2, 0)].symbol(), "c");
        assert_eq!(buffer[(0, 1)].symbol(), "▌");
        assert_eq!(buffer[(0, 1)].fg, visual.accent);
        assert_eq!(buffer[(2, 1)].symbol(), "▶");
        assert_eq!(buffer[(2, 1)].fg, visual.accent);
        assert_eq!(buffer[(4, 1)].symbol(), "!");
        assert_eq!(buffer[(4, 1)].fg, visual.marker);
        assert_eq!(buffer[(6, 1)].symbol(), "A");
        assert!((0..48).all(|x| buffer[(x, 1)].bg == visual.selection_background));
    }

    #[test]
    fn pane_table_uses_distinct_zebra_and_selected_backgrounds() {
        let visual = TuiVisualStyle::production();
        let columns = pane_table_columns();
        let rows: &[&[&str]] = &[&["first", "one", "short"], &["second", "two", "short"]];
        let render_table = |selected| {
            let state = PaneTableState::new(&columns, selected);
            render(24, 3, |frame| {
                PaneTable {
                    columns: &columns,
                    rows,
                    state: &state,
                    cell_tones: None,
                    rich_cells: None,
                    row_markers: None,
                    first_row_index: 0,
                }
                .render(frame, frame.area(), &visual);
            })
        };
        let zebra = render_table(usize::MAX);
        let selected_odd = render_table(0);
        let selected_even = render_table(1);
        assert_eq!(zebra[(2, 1)].bg, visual.table_odd_background);
        assert_eq!(zebra[(2, 2)].bg, visual.table_even_background);
        assert_eq!(
            selected_odd[(2, 1)].bg,
            visual.table_selected_odd_background
        );
        assert_eq!(
            selected_even[(2, 2)].bg,
            visual.table_selected_even_background
        );
    }

    #[test]
    fn pane_table_rich_cells_keep_semantic_colors_selection_and_width() {
        let visual = TuiVisualStyle::production();
        let columns = [PaneTableColumn {
            id: "agent-id",
            title: "AgentID",
            minimum_width: 10,
            width: 10,
            alignment: Alignment::Left,
            required: true,
            default_visible: true,
            policy: CellPolicy::Ellipsis,
        }];
        let rows: &[&[&str]] = &[&[r#"Cart("ann", 42)"#]];
        let rich_row = [Some(PaneTableCell {
            spans: vec![
                PaneTableCellSpan {
                    text: "Cart(".to_string(),
                    tone: None,
                },
                PaneTableCellSpan {
                    text: r#""ann""#.to_string(),
                    tone: Some(CellTone::Success),
                },
                PaneTableCellSpan {
                    text: ", 42)".to_string(),
                    tone: Some(CellTone::Info),
                },
            ],
        })];
        let rich_rows: &[&[Option<PaneTableCell>]] = &[&rich_row];
        let state = PaneTableState::new(&columns, 0);
        let buffer = render(12, 2, |frame| {
            PaneTable {
                columns: &columns,
                rows,
                state: &state,
                cell_tones: None,
                rich_cells: Some(rich_rows),
                row_markers: None,
                first_row_index: 0,
            }
            .render(frame, frame.area(), &visual);
        });

        assert!(text(&buffer).lines().nth(1).unwrap().contains('…'));
        assert!((2..12).any(|x| buffer[(x, 1)].fg == visual.success));
        assert_eq!(buffer[(0, 1)].bg, visual.table_selected_odd_background);
        assert!((0..12).all(|x| buffer[(x, 1)].bg == visual.table_selected_odd_background));
    }

    #[test]
    fn pane_table_uses_surface_below_short_content_across_the_full_width() {
        let visual = TuiVisualStyle::production();
        let columns = pane_table_columns();
        let rows: &[&[&str]] = &[&["one", "", "short"]];
        let state = PaneTableState::new(&columns, usize::MAX);
        let buffer = render(40, 6, |frame| {
            PaneTable {
                columns: &columns,
                rows,
                state: &state,
                cell_tones: None,
                rich_cells: None,
                row_markers: None,
                first_row_index: 0,
            }
            .render(frame, frame.area(), &visual);
        });

        for y in 2..6 {
            assert!((0..40).all(|x| buffer[(x, y)].bg == visual.surface));
        }
    }

    #[test]
    fn decision_table_cells_have_an_explicit_width_safe_separator() {
        let visual = TuiVisualStyle::production();
        let line = DecisionTableRow {
            cells: &["tui-observability-demo:agent", "Any"],
            widths: &[12, 3],
            header: false,
            selectable: true,
            selected: true,
        }
        .line(&visual);
        let buffer = render(18, 1, |frame| {
            frame.render_widget(Paragraph::new(line), frame.area());
        });
        let rendered = text(&buffer);

        assert!(rendered.contains('│'), "{rendered}");
        assert!(!rendered.contains("agentAny"), "{rendered}");
        assert_eq!(UnicodeWidthStr::width(rendered.as_str()), 18);
        assert_eq!(buffer[(0, 0)].fg, visual.accent);
        assert!((0..18).all(|x| buffer[(x, 0)].bg == visual.selection_background));
    }

    #[test]
    fn pane_header_status_uses_active_and_idle_delimiter_shapes() {
        let visual = TuiVisualStyle::production();
        let buffer = render(48, 3, |frame| {
            PaneHeaderStatus {
                label: "auto 5s",
                tone: PaneStatusTone::Active,
            }
            .render(frame, Rect::new(0, 0, 48, 1), &visual);
            PaneHeaderStatus {
                label: "auto off",
                tone: PaneStatusTone::Idle,
            }
            .render(frame, Rect::new(0, 1, 48, 1), &visual);
            PaneHeaderStatus {
                label: "- refreshing",
                tone: PaneStatusTone::Loading,
            }
            .render(frame, Rect::new(0, 2, 48, 1), &visual);
        });
        let rendered = text(&buffer);

        assert!(rendered.contains("[auto 5s]"), "{rendered}");
        assert!(rendered.contains("(auto off)"), "{rendered}");
        assert!(rendered.contains("[- refreshing]"), "{rendered}");
        assert!((0..48).any(|x| buffer[(x, 0)].fg == visual.success));
        assert!((0..48).any(|x| buffer[(x, 2)].fg == visual.info));
        assert!((0..48).all(|x| buffer[(x, 2)].fg != visual.accent));
    }

    #[test]
    fn content_states_have_stable_non_color_identity() {
        let visual = TuiVisualStyle::production();
        let mut spans = Vec::new();
        for marker in [
            StatusMarker {
                kind: StatusKind::Running,
                label: "running",
            },
            StatusMarker {
                kind: StatusKind::Idle,
                label: "idle",
            },
            StatusMarker {
                kind: StatusKind::Failed,
                label: "failed",
            },
        ] {
            spans.extend(marker.spans(&visual));
        }
        let notices = [
            NoticeKind::Loading,
            NoticeKind::Warning,
            NoticeKind::Unavailable,
            NoticeKind::Error,
            NoticeKind::Empty,
            NoticeKind::Info,
        ]
        .map(|kind| {
            Notice {
                kind,
                message: "message",
            }
            .line(&visual)
        });
        let buffer = render(80, 7, |frame| {
            frame.render_widget(
                Paragraph::new(
                    std::iter::once(Line::from(spans))
                        .chain(notices)
                        .collect::<Vec<_>>(),
                ),
                frame.area(),
            );
        });
        let text = text(&buffer);
        for expected in [
            "● running",
            "○ idle",
            "× failed",
            "[… Loading] message",
            "[! Warning] message",
            "[— Unavailable] message",
            "[× Error] message",
            "[○ Empty] message",
            "[i Notice] message",
        ] {
            assert!(text.contains(expected), "missing {expected:?}");
        }
        let warning_row = text
            .lines()
            .position(|line| line.contains("[! Warning]"))
            .expect("warning notice row") as u16;
        assert_eq!(buffer[(0, warning_row)].fg, visual.border_subtle);
        assert_eq!(buffer[(1, warning_row)].fg, visual.marker);
        assert_eq!(buffer[(2, warning_row)].fg, visual.text_muted);
    }

    #[test]
    fn fields_share_stable_label_alignment() {
        let visual = TuiVisualStyle::production();
        let buffer = render(20, 1, |frame| {
            frame.render_widget(
                Paragraph::new(
                    FieldRow {
                        label: "Context",
                        value: "local",
                        label_width: 10,
                    }
                    .line(&visual),
                ),
                frame.area(),
            );
        });
        let text = text(&buffer);
        assert!(text.contains("Context     local"));
    }

    #[test]
    fn shortcuts_share_lowercase_muted_amber_grammar() {
        let visual = TuiVisualStyle::production();
        let line = shortcut_line(
            &[KeyHint {
                key: "enter",
                label: "Select",
            }],
            &visual,
            Alignment::Center,
        );
        let buffer = render(20, 1, |frame| {
            frame.render_widget(Paragraph::new(line), frame.area());
        });
        let key_x = (0..20).find(|x| buffer[(*x, 0)].symbol() == "e").unwrap();
        assert_eq!(buffer[(key_x, 0)].fg, visual.shortcut_key);
        assert_ne!(buffer[(key_x, 0)].fg, Color::Reset);
        assert!(text(&buffer).contains("enter Select"));
    }

    #[test]
    fn contextual_shortcut_rows_keep_the_spine_left_and_align_hints_right() {
        let visual = TuiVisualStyle::production();
        let buffer = render(40, 1, |frame| {
            ShortcutRow {
                items: &[
                    KeyHint {
                        key: "enter",
                        label: "Open",
                    },
                    KeyHint {
                        key: "u",
                        label: "Refresh",
                    },
                ],
                active: false,
                left_glyph: "│",
                fallback: Some(KeyHint {
                    key: "ctrl+p",
                    label: "Commands",
                }),
            }
            .render(frame, frame.area(), &visual);
        });
        let row = text(&buffer);
        assert!(row.starts_with("│ "));
        assert!(row.ends_with("enter Open   u Refresh"));
    }

    #[test]
    fn shortcut_row_without_a_fallback_never_invents_a_key() {
        let visual = TuiVisualStyle::production();
        let items = [
            KeyHint {
                key: "ctrl+x r",
                label: "Long action",
            },
            KeyHint {
                key: "ctrl+x shift+r",
                label: "Another long action",
            },
        ];
        let buffer = render(20, 1, |frame| {
            ShortcutRow {
                items: &items,
                active: false,
                left_glyph: "└",
                fallback: None,
            }
            .render(frame, frame.area(), &visual);
        });
        let rendered = text(&buffer);

        assert!(rendered.contains('…'), "{rendered}");
        assert!(!rendered.contains("ctrl+p"), "{rendered}");
    }
}
