//! Ratatui rendering for the Ovis-inspired 3-pane Roadboard TUI.

use std::collections::HashSet;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::index::{
    ALL_MARKS, GroupMode, IndexedKind, IndexedNode, KnownMark, StatusFilter, TreeEntry,
    strip_desc_heading,
};
use super::state::{
    App, ClickAction, DispatchModal, FocusPane, HandoffModal, InlineBar, Overlay, PickerOption,
    PromptPreview, RailItem,
};

/// Truncate a string to at most `max_cols` display columns (CJK-aware), appending `…` if needed.
pub fn truncate_cols(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if s.width() <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut out = String::new();
    let mut col = 0usize;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + w > budget {
            break;
        }
        out.push(ch);
        col += w;
    }
    out.push('…');
    out
}

/// Word/column-aware line wrapper (CJK-aware).
pub fn wrap_visual(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in s.split('\n') {
        if raw.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut col = 0usize;
        for ch in raw.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if col + w > width && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                col = 0;
            }
            cur.push(ch);
            col += w;
        }
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Minimum scroll adjustment keeping row `cursor` visible inside viewport `height`.
pub fn follow_scroll_simple(cursor: usize, height: usize, total: usize, prev: usize) -> usize {
    if height == 0 || total == 0 {
        return 0;
    }
    let max_sc = total.saturating_sub(height);
    let mut sc = prev.min(max_sc);
    if cursor < sc {
        sc = cursor;
    } else if cursor >= sc + height {
        sc = cursor + 1 - height;
    }
    sc.min(max_sc)
}

pub fn draw(f: &mut Frame, app: &mut App) {
    app.hits.clear();
    let area = f.area();
    if area.width < 10 || area.height < 5 {
        return;
    }

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Top bar
            Constraint::Min(3),    // Workspace
            Constraint::Length(1), // Footer / status
        ])
        .split(area);

    draw_topbar(f, app, vertical[0]);
    draw_workspace(f, app, vertical[1]);
    draw_footer(f, app, vertical[2]);

    if let Some(overlay) = app.overlay.clone() {
        draw_overlay(f, app, area, &overlay);
    }
}

/* ---------- Top Bar ---------- */

fn draw_topbar(f: &mut Frame, app: &mut App, area: Rect) {
    let mut left_spans: Vec<Span<'static>> = Vec::new();
    left_spans.push(Span::styled(
        " ◆ Roadboard ",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));

    let title_budget = (area.width as usize).saturating_sub(54).clamp(8, 32);
    left_spans.push(Span::styled(
        truncate_cols(&app.tree.title, title_budget),
        Style::default().add_modifier(Modifier::BOLD),
    ));

    let stats = &app.tree.stats;
    let progress_color = if stats.non_cancelled > 0 && stats.done == stats.non_cancelled {
        Color::Green
    } else {
        Color::Cyan
    };
    left_spans.push(Span::raw("  "));
    left_spans.push(Span::styled(
        format!(" {}/{} ", stats.done, stats.non_cancelled),
        Style::default()
            .fg(progress_color)
            .add_modifier(Modifier::BOLD),
    ));

    // Active filter chips (clickable to clear).
    let mut cur_x = area.x + left_spans.iter().map(|s| s.content.width() as u16).sum::<u16>();
    let mut chips: Vec<(String, ClickAction)> = Vec::new();
    if app.filter.status != StatusFilter::All {
        chips.push((
            format!(" {} × ", app.filter.status.label()),
            ClickAction::ClearStatusFilter,
        ));
    }
    if let Some(ci) = app.filter.chain_index {
        let name = app
            .tree
            .chain_indices
            .get(ci)
            .map(|&ni| truncate_cols(&app.tree.nodes[ni].text, 14))
            .unwrap_or_else(|| format!("#{}", ci + 1));
        chips.push((format!(" {name} × "), ClickAction::ClearChainFilter));
    }
    if let Some(proj) = &app.filter.project {
        chips.push((
            format!(" {} × ", truncate_cols(proj, 14)),
            ClickAction::ClearProjectFilter,
        ));
    }

    // Right-aligned controls.
    let hier_active = app.group_mode == GroupMode::Hierarchy;
    let rail_on = app.rail_visible(area.width);
    let insp_on = app.inspector_visible(area.width);

    let buttons: Vec<(&str, Style, ClickAction)> = vec![
        (
            " Hierarchy ",
            if hier_active {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            },
            ClickAction::SetGroupMode(GroupMode::Hierarchy),
        ),
        (
            " Status ",
            if !hier_active {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            },
            ClickAction::SetGroupMode(GroupMode::Status),
        ),
        (
            if rail_on { " [Filter] " } else { " Filter " },
            if rail_on {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            },
            ClickAction::ToggleRail,
        ),
        (
            if insp_on { " [Insp] " } else { " Insp " },
            if insp_on {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            },
            ClickAction::ToggleInspector,
        ),
        (
            " / Search ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            ClickAction::OpenPalette,
        ),
        (
            " ? ",
            Style::default().add_modifier(Modifier::DIM),
            ClickAction::OpenHelp,
        ),
    ];

    let right_width: u16 = buttons.iter().map(|(l, _, _)| l.width() as u16).sum();
    let right_start = area.x + area.width.saturating_sub(right_width);

    // Emit chips that fit before the right-hand controls.
    for (label, action) in chips {
        let w = label.width() as u16;
        if cur_x + w + 2 < right_start {
            left_spans.push(Span::raw(" "));
            cur_x += 1;
            app.hits.push(
                Rect {
                    x: cur_x,
                    y: area.y,
                    width: w,
                    height: 1,
                },
                action,
            );
            left_spans.push(Span::styled(
                label,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::REVERSED),
            ));
            cur_x += w;
        }
    }

    let left_line = Line::from(left_spans);
    f.render_widget(Paragraph::new(left_line), area);

    // Render right controls over the right side of the topbar.
    if right_width <= area.width {
        let mut rx = right_start;
        let mut right_spans = Vec::new();
        for (label, style, action) in buttons {
            let w = label.width() as u16;
            app.hits.push(
                Rect {
                    x: rx,
                    y: area.y,
                    width: w,
                    height: 1,
                },
                action,
            );
            right_spans.push(Span::styled(label.to_string(), style));
            rx += w;
        }
        let right_rect = Rect {
            x: right_start,
            y: area.y,
            width: right_width,
            height: 1,
        };
        f.render_widget(Paragraph::new(Line::from(right_spans)), right_rect);
    }
}

/* ---------- 3-Pane Workspace ---------- */

fn draw_workspace(f: &mut Frame, app: &mut App, area: Rect) {
    let show_rail = app.rail_visible(area.width);
    let show_insp = app.inspector_visible(area.width);

    let mut constraints = Vec::new();
    if show_rail {
        let rail_w = if area.width >= 140 { 24 } else { 20 };
        constraints.push(Constraint::Length(rail_w));
    }
    constraints.push(Constraint::Min(28));
    if show_insp {
        let insp_w = ((area.width as usize * 38) / 100).clamp(32, 62) as u16;
        constraints.push(Constraint::Length(insp_w));
    }

    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);

    let mut idx = 0;
    if show_rail {
        app.hits.rail_rect = Some(panes[idx]);
        draw_rail(f, app, panes[idx]);
        idx += 1;
    }
    app.hits.tree_rect = Some(panes[idx]);
    draw_tree(f, app, panes[idx]);
    idx += 1;
    if show_insp {
        app.hits.inspector_rect = Some(panes[idx]);
        draw_inspector(f, app, panes[idx]);
    }
}

fn pane_block<'a>(title: impl Into<String>, focused: bool) -> Block<'a> {
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM)
    };
    let title_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    Block::default()
        .borders(Borders::ALL)
        .border_set(border::ROUNDED)
        .border_style(border_style)
        .title(Span::styled(format!(" {} ", title.into()), title_style))
}

/* ---------- Left Filter Rail ---------- */

fn draw_rail(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Rail && app.overlay.is_none();
    let block = pane_block("Filters", focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let inner_h = inner.height as usize;
    let total = app.rail_items.len();
    if focused {
        app.rail_scroll =
            follow_scroll_simple(app.rail_cursor, inner_h, total, app.rail_scroll as usize) as u16;
    }
    let start = (app.rail_scroll as usize).min(total.saturating_sub(1));
    let end = (start + inner_h).min(total);
    let w = inner.width as usize;

    let mut lines = Vec::with_capacity(end.saturating_sub(start));
    for (vis_row, item_idx) in (start..end).enumerate() {
        let item = &app.rail_items[item_idx];
        let y = inner.y + vis_row as u16;
        let is_cursor = focused && item_idx == app.rail_cursor;

        match item {
            RailItem::Header(title) => {
                lines.push(Line::from(Span::styled(
                    format!(" {title}"),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            RailItem::Status(st) => {
                let active = app.filter.status == *st;
                let (glyph, g_style, label, count) = match st {
                    StatusFilter::All => (
                        "•",
                        Style::default().add_modifier(Modifier::DIM),
                        "All tasks",
                        app.tree.stats.total,
                    ),
                    StatusFilter::Active => (
                        "◎",
                        Style::default().fg(Color::Cyan),
                        "Active",
                        app.tree.stats.active,
                    ),
                    StatusFilter::Mark(m) => {
                        (m.glyph(), m.glyph_style(), m.label(), app.tree.stats.count(*m))
                    }
                };
                let count_s = count.to_string();
                let line = format_rail_row(w, active, is_cursor, Some((glyph, g_style)), label, &count_s);
                lines.push(line);
                app.hits.push(
                    Rect {
                        x: inner.x,
                        y,
                        width: inner.width,
                        height: 1,
                    },
                    ClickAction::SelectRailItem(item_idx),
                );
            }
            RailItem::AllChains => {
                let active = app.filter.chain_index.is_none();
                let count_s = app.tree.chain_indices.len().to_string();
                lines.push(format_rail_row(
                    w,
                    active,
                    is_cursor,
                    None,
                    "All chains",
                    &count_s,
                ));
                app.hits.push(
                    Rect {
                        x: inner.x,
                        y,
                        width: inner.width,
                        height: 1,
                    },
                    ClickAction::SelectRailItem(item_idx),
                );
            }
            RailItem::Chain(ci) => {
                let active = app.filter.chain_index == Some(*ci);
                let (label, count_s) = if let Some(&ni) = app.tree.chain_indices.get(*ci) {
                    let rollup = app.tree.rollup(ni);
                    (
                        app.tree.nodes[ni].text.clone(),
                        format!("{}/{}", rollup.done, rollup.non_cancelled),
                    )
                } else {
                    (format!("Chain {}", ci + 1), String::new())
                };
                lines.push(format_rail_row(w, active, is_cursor, None, &label, &count_s));
                app.hits.push(
                    Rect {
                        x: inner.x,
                        y,
                        width: inner.width,
                        height: 1,
                    },
                    ClickAction::SelectRailItem(item_idx),
                );
            }
            RailItem::Project(proj) => {
                let active = app.filter.project.as_deref() == Some(proj.as_str());
                let count_s = app
                    .tree
                    .project_counts
                    .get(proj)
                    .copied()
                    .unwrap_or(0)
                    .to_string();
                lines.push(format_rail_row(w, active, is_cursor, None, proj, &count_s));
                app.hits.push(
                    Rect {
                        x: inner.x,
                        y,
                        width: inner.width,
                        height: 1,
                    },
                    ClickAction::SelectRailItem(item_idx),
                );
            }
        }
    }

    f.render_widget(Paragraph::new(lines), inner);
}

fn format_rail_row(
    width: usize,
    active: bool,
    is_cursor: bool,
    icon: Option<(&str, Style)>,
    label: &str,
    right: &str,
) -> Line<'static> {
    let prefix = if active { "▎" } else { " " };
    let icon_w = if icon.is_some() { 2 } else { 0 };
    let right_w = right.width();
    let label_budget = width.saturating_sub(1 + icon_w + right_w + 2);
    let label_text = truncate_cols(label, label_budget);
    let pad = width
        .saturating_sub(1 + icon_w + label_text.width() + right_w + 1)
        .max(1);

    let mut spans = Vec::new();
    spans.push(Span::styled(
        prefix.to_string(),
        if active {
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        },
    ));
    if let Some((glyph, style)) = icon {
        spans.push(Span::styled(format!("{glyph} "), style));
    }
    let label_style = if active {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    spans.push(Span::styled(label_text, label_style));
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(
        format!("{right} "),
        Style::default().add_modifier(Modifier::DIM),
    ));

    let mut line = Line::from(spans);
    if is_cursor {
        line = line.style(Style::default().add_modifier(Modifier::REVERSED));
    }
    line
}

/* ---------- Center Tree Canvas ---------- */

fn draw_tree(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Tree && app.overlay.is_none();
    let title = if let Some(ci) = app.filter.chain_index {
        app.tree
            .chain_indices
            .get(ci)
            .map(|&ni| format!("Tree · {}", app.tree.nodes[ni].text))
            .unwrap_or_else(|| "Tree".to_string())
    } else {
        match app.group_mode {
            GroupMode::Hierarchy => "Tree".to_string(),
            GroupMode::Status => "Tree · By Status".to_string(),
        }
    };
    let block = pane_block(title, focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let has_inline = app.inline_bar.is_some();
    let mut constraints = vec![Constraint::Length(1)]; // Tree toolbar
    if has_inline {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Min(1)); // Tree rows

    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    draw_tree_toolbar(f, app, parts[0]);
    let list_area = if has_inline {
        draw_inline_bar(f, app, parts[1]);
        parts[2]
    } else {
        parts[1]
    };

    if app.entries.is_empty() {
        let msg = if app.filter.is_active() {
            "No tasks match the current filter. Press F or Esc to clear."
        } else {
            "No chains yet. Press T to add a chain."
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {msg}"),
                Style::default().add_modifier(Modifier::DIM),
            ))),
            list_area,
        );
        return;
    }

    let list_h = list_area.height as usize;
    let total = app.entries.len();
    if let Some(sel_idx) = app.selected_entry_index() {
        app.tree_scroll =
            follow_scroll_simple(sel_idx, list_h, total, app.tree_scroll as usize) as u16;
    }
    let start = (app.tree_scroll as usize).min(total.saturating_sub(1));
    let end = (start + list_h).min(total);

    // Ancestor lineage set for subtle vertical guide highlighting (like Ovis).
    let mut lineage: HashSet<usize> = HashSet::new();
    if let Some((sel_idx, _)) = app.selected_node() {
        lineage.insert(sel_idx);
        for a in app.tree.ancestors(sel_idx) {
            lineage.insert(a);
        }
    }

    let w = list_area.width as usize;
    let mut lines = Vec::with_capacity(end.saturating_sub(start));
    for (vis_row, entry_idx) in (start..end).enumerate() {
        let y = list_area.y + vis_row as u16;
        match &app.entries[entry_idx] {
            TreeEntry::StatusHeader { mark, count } => {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(mark.glyph().to_string(), mark.glyph_style()),
                    Span::raw(" "),
                    Span::styled(
                        mark.label().to_string(),
                        Style::default()
                            .fg(mark.color())
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  ({count})"),
                        Style::default().add_modifier(Modifier::DIM),
                    ),
                ]));
            }
            TreeEntry::Node(row) => {
                let node = &app.tree.nodes[row.node_idx];
                let is_selected = app.selected_key.as_deref() == Some(node.key.as_str());
                let row_rect = Rect {
                    x: list_area.x,
                    y,
                    width: list_area.width,
                    height: 1,
                };
                app.hits
                    .push(row_rect, ClickAction::SelectTreeNode(node.key.clone()));

                let (line, caret_col, mark_col) = render_tree_node_row(
                    app,
                    node,
                    row,
                    w,
                    is_selected,
                    focused,
                    lineage.contains(&row.node_idx),
                );
                lines.push(line);

                if let Some(cx) = caret_col {
                    if row.has_children {
                        app.hits.push(
                            Rect {
                                x: list_area.x + cx,
                                y,
                                width: 2,
                                height: 1,
                            },
                            ClickAction::ToggleFold(node.key.clone()),
                        );
                    }
                }
                if let Some(mx) = mark_col {
                    if node.kind == IndexedKind::Task {
                        app.hits.push(
                            Rect {
                                x: list_area.x + mx,
                                y,
                                width: 2,
                                height: 1,
                            },
                            ClickAction::OpenStatusPicker {
                                key: node.key.clone(),
                                shift_toggle: false,
                            },
                        );
                    }
                }
            }
        }
    }

    f.render_widget(Paragraph::new(lines), list_area);
}

fn draw_tree_toolbar(f: &mut Frame, app: &mut App, area: Rect) {
    let visible_tasks = app
        .entries
        .iter()
        .filter(|e| matches!(e, TreeEntry::Node(r) if app.tree.nodes[r.node_idx].kind == IndexedKind::Task))
        .count();
    let left_label = format!(" {visible_tasks} tasks");
    let mut actions: Vec<(&str, ClickAction)> = vec![
        (" +Task(a) ", ClickAction::QuickAddTask),
        (" +Chain(T) ", ClickAction::QuickAddChain),
    ];
    if app.group_mode == GroupMode::Hierarchy {
        actions.push((" Expand(Z) ", ClickAction::ExpandAll));
        actions.push((" Fold(z) ", ClickAction::CollapseAll));
    }
    if app.filter.is_active() {
        actions.push((" Clear(F) ", ClickAction::ClearAllFilters));
    }

    let right_w: u16 = actions.iter().map(|(l, _)| l.width() as u16).sum();
    let left_line = Line::from(Span::styled(
        left_label,
        Style::default().add_modifier(Modifier::DIM),
    ));
    f.render_widget(Paragraph::new(left_line), area);

    if right_w + 10 <= area.width {
        let start_x = area.x + area.width - right_w;
        let mut cx = start_x;
        let mut spans = Vec::new();
        for (label, act) in actions {
            let w = label.width() as u16;
            app.hits.push(
                Rect {
                    x: cx,
                    y: area.y,
                    width: w,
                    height: 1,
                },
                act,
            );
            spans.push(Span::styled(
                label.to_string(),
                Style::default().fg(Color::Cyan),
            ));
            cx += w;
        }
        f.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect {
                x: start_x,
                y: area.y,
                width: right_w,
                height: 1,
            },
        );
    }
}

fn draw_inline_bar(f: &mut Frame, app: &App, area: Rect) {
    let Some(bar) = &app.inline_bar else {
        return;
    };
    let (prefix, input, placeholder) = match bar {
        InlineBar::AddTask {
            target_label,
            input,
            ..
        } => (format!(" + {target_label}: "), input, "New task title…"),
        InlineBar::AddChain { title, input } => match title {
            None => (" + Chain title: ".to_string(), input, "New chain title…"),
            Some(t) => (
                format!(" + [{t}] First task: "),
                input,
                "Optional first task…",
            ),
        },
        InlineBar::Rename { label, input, .. } => (format!(" ✎ {label}: "), input, ""),
        InlineBar::Comment { node_id, input } => {
            (format!(" 💬 Comment {node_id}: "), input, "Write comment…")
        }
        InlineBar::BindCwd { node_id, input, .. } => {
            (format!(" ⌘ Cwd {node_id}: "), input, "/path/to/repo (empty clears)")
        }
    };

    let prefix_w = prefix.width();
    let input_w = (area.width as usize).saturating_sub(prefix_w + 1).max(1);
    let (visible, cursor_col) = input.visible(input_w);
    let body_span = if input.text.is_empty() && !placeholder.is_empty() {
        Span::styled(
            truncate_cols(placeholder, input_w),
            Style::default().add_modifier(Modifier::DIM),
        )
    } else {
        Span::raw(visible)
    };

    let line = Line::from(vec![
        Span::styled(
            prefix,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        body_span,
    ]);
    f.render_widget(Paragraph::new(line), area);

    let cx = area.x + (prefix_w + cursor_col) as u16;
    if cx < area.x + area.width {
        f.set_cursor_position((cx, area.y));
    }
}

fn render_tree_node_row(
    app: &App,
    node: &IndexedNode,
    row: &super::index::VisibleNodeRow,
    width: usize,
    is_selected: bool,
    focused: bool,
    in_lineage: bool,
) -> (Line<'static>, Option<u16>, Option<u16>) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;

    // Selection accent gutter
    let gutter = if is_selected { "▌" } else { " " };
    spans.push(Span::styled(
        gutter.to_string(),
        if is_selected {
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        },
    ));
    used += 1;

    // Tree guide connectors (for depth >= 1 in hierarchy mode)
    if !row.show_crumb && row.depth >= 1 {
        let guide_style = if in_lineage {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM)
        };
        // Indent direct chain children by 2 spaces so hierarchy reads cleanly.
        spans.push(Span::raw("  "));
        used += 2;
        for &cont in &row.guides {
            spans.push(Span::styled(
                if cont { "│ " } else { "  " }.to_string(),
                guide_style,
            ));
            used += 2;
        }
        if row.depth >= 2 {
            spans.push(Span::styled(
                if row.is_last { "└─" } else { "├─" }.to_string(),
                guide_style,
            ));
            used += 2;
        }
    }

    // Caret
    let mut caret_col = None;
    if !row.show_crumb {
        if row.has_children {
            caret_col = Some(used as u16);
            let caret = if row.is_collapsed { "▸ " } else { "▾ " };
            spans.push(Span::styled(
                caret.to_string(),
                Style::default().add_modifier(Modifier::DIM),
            ));
            used += 2;
        } else if node.kind != IndexedKind::Chain {
            spans.push(Span::raw("  "));
            used += 2;
        }
    }

    // Build right-aligned metadata badges with a title-preserving budget so task
    // text stays readable even in narrow terminals.
    let mut meta_spans: Vec<Span<'static>> = Vec::new();
    let mut meta_w = 0usize;
    let avail_after_prefix = width.saturating_sub(used);
    let min_title_cols = (avail_after_prefix / 2).clamp(16, 28).min(avail_after_prefix);
    let max_meta_w = avail_after_prefix.saturating_sub(min_title_cols);

    match node.kind {
        IndexedKind::Chain | IndexedKind::Group => {
            let r = app.tree.rollup(row.node_idx);
            let s = format!(" {}/{}", r.done, r.non_cancelled);
            meta_w += s.width();
            meta_spans.push(Span::styled(
                s,
                Style::default().add_modifier(Modifier::DIM),
            ));
            if width >= 54 {
                let ln = format!(" L{}", node.line1);
                if meta_w + ln.width() <= max_meta_w {
                    meta_w += ln.width();
                    meta_spans.push(Span::styled(
                        ln,
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::DIM),
                    ));
                }
            }
        }
        IndexedKind::Task => {
            let mut candidates: Vec<(String, Style, bool)> = Vec::new();
            if let Some(h) = &node.latest_handoff {
                let same_proj = node.own_project.as_deref() == Some(h.project.as_str());
                let base = if h.pane_id.is_empty() {
                    h.project.clone()
                } else if same_proj {
                    h.pane_id.clone()
                } else {
                    format!("{}/{}", h.project, h.pane_id)
                };
                let coord = if node.handoff_count > 1 {
                    format!(" [coord: {base} ({} history)]", node.handoff_count)
                } else {
                    format!(" [coord: {base}]")
                };
                candidates.push((coord, Style::default().fg(Color::Blue), node.handoff_count > 1));
            }
            if let Some(proj) = &node.own_project {
                candidates.push((format!(" [{proj}]"), Style::default().fg(Color::Cyan), false));
            }
            if node.run_count > 0 {
                candidates.push((
                    format!(" ▶{}", node.run_count),
                    Style::default().add_modifier(Modifier::DIM),
                    false,
                ));
            }
            if node.comment_count > 0 {
                candidates.push((
                    format!(" c:{}", node.comment_count),
                    Style::default().add_modifier(Modifier::DIM),
                    false,
                ));
            }

            // Include badges that fit within the title-preserving budget.
            for (text, style, important) in candidates {
                let tw = text.width();
                let limit = if important {
                    avail_after_prefix.saturating_sub(18)
                } else {
                    max_meta_w
                };
                if meta_w + tw <= limit {
                    meta_w += tw;
                    meta_spans.push(Span::styled(text, style));
                }
            }
        }
    }

    let mut mark_col = None;
    match node.kind {
        IndexedKind::Chain => {
            let text_budget = width.saturating_sub(used + meta_w + 1);
            let txt = truncate_cols(&node.text, text_budget);
            used += txt.width();
            spans.push(Span::styled(
                txt,
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        IndexedKind::Group => {
            let text_budget = width.saturating_sub(used + meta_w + 1);
            let txt = truncate_cols(&node.text, text_budget);
            used += txt.width();
            spans.push(Span::styled(
                txt,
                Style::default().add_modifier(Modifier::BOLD),
            ));
        }
        IndexedKind::Task => {
            let mark = node.mark.unwrap_or(KnownMark::Open);
            mark_col = Some(used as u16);
            spans.push(Span::styled(format!("{} ", mark.glyph()), mark.glyph_style()));
            used += 2;

            if let Some(id) = &node.id {
                let id_s = format!("{id} ");
                used += id_s.width();
                spans.push(Span::styled(
                    id_s,
                    Style::default().add_modifier(Modifier::DIM),
                ));
            }
            if node.priority {
                spans.push(Span::styled(
                    "‼ ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
                used += 2;
            }

            let crumb = if row.show_crumb {
                let c = app.tree.breadcrumb_text(row.node_idx);
                if c.is_empty() {
                    String::new()
                } else {
                    format!("  {c}")
                }
            } else {
                String::new()
            };
            let crumb_w = crumb.width().min(20);
            let text_budget = width.saturating_sub(used + meta_w + crumb_w + 1);
            let txt = truncate_cols(&node.text, text_budget);
            used += txt.width();
            let mut t_style = mark.text_style();
            if row.is_ancestor_context {
                t_style = t_style.add_modifier(Modifier::DIM);
            }
            spans.push(Span::styled(txt, t_style));

            if !crumb.is_empty() && crumb_w > 3 {
                let c_trunc = truncate_cols(&crumb, crumb_w);
                used += c_trunc.width();
                spans.push(Span::styled(
                    c_trunc,
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::DIM),
                ));
            }
        }
    }

    // Pad between text and right-aligned metadata badges.
    if !meta_spans.is_empty() && used + meta_w < width {
        let pad = width - used - meta_w;
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.extend(meta_spans);

    let mut line = Line::from(spans);
    if is_selected {
        let row_style = if focused {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        };
        line = line.style(row_style);
    }
    (line, caret_col, mark_col)
}

/* ---------- Right Live Inspector ---------- */

struct InspLine {
    line: Line<'static>,
    hits: Vec<(u16, u16, ClickAction)>, // (x_offset_in_inner, width, action)
}

impl InspLine {
    fn plain(line: Line<'static>) -> Self {
        Self {
            line,
            hits: Vec::new(),
        }
    }
}

fn draw_inspector(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Inspector && app.overlay.is_none();
    let block = pane_block("Inspector", focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 8 || inner.height == 0 {
        return;
    }

    let Some((node_idx, node)) = app.selected_node() else {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Select a node to inspect.",
                Style::default().add_modifier(Modifier::DIM),
            ))),
            inner,
        );
        return;
    };

    let node = node.clone();
    let bundle = node.id.as_deref().and_then(|id| app.bundles.get(id)).cloned();
    let w = inner.width as usize;
    let mut rows: Vec<InspLine> = Vec::new();

    // 1. Breadcrumb + ID + Line
    {
        let ancs = app.tree.ancestors(node_idx);
        let mut spans = vec![Span::raw(" ")];
        let mut hits = Vec::new();
        let mut col = 1u16;
        if ancs.is_empty() {
            let label = match node.kind {
                IndexedKind::Chain => "Chain",
                IndexedKind::Group => "Group",
                IndexedKind::Task => "Task",
            };
            spans.push(Span::styled(
                label.to_string(),
                Style::default().add_modifier(Modifier::DIM),
            ));
            col += label.len() as u16;
        } else {
            for (i, a_idx) in ancs.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::styled(
                        " / ",
                        Style::default().add_modifier(Modifier::DIM),
                    ));
                    col += 3;
                }
                let a = &app.tree.nodes[*a_idx];
                let seg = truncate_cols(&a.text, 14);
                let sw = seg.width() as u16;
                hits.push((col, sw, ClickAction::JumpNode(a.key.clone())));
                spans.push(Span::styled(
                    seg,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::DIM),
                ));
                col += sw;
            }
        }
        let right = match &node.id {
            Some(id) => format!("{id} · L{}", node.line1),
            None => format!("L{}", node.line1),
        };
        let rw = right.width() as u16;
        if (col as usize) + (rw as usize) + 2 < w {
            let pad = w - (col as usize) - (rw as usize) - 1;
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(
                right,
                Style::default().add_modifier(Modifier::DIM),
            ));
        }
        rows.push(InspLine {
            line: Line::from(spans),
            hits,
        });
    }

    // 2. Title (wrapped) + inline rename hint
    rows.push(InspLine::plain(Line::from("")));
    for (ti, seg) in wrap_visual(&node.text, w.saturating_sub(2)).into_iter().enumerate() {
        let mut hits = Vec::new();
        if ti == 0 {
            hits.push((1, seg.width() as u16, ClickAction::StartRename));
        }
        rows.push(InspLine {
            line: Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    seg,
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]),
            hits,
        });
    }
    rows.push(InspLine::plain(Line::from("")));

    // 3. Task Status Pills OR Chain/Group Progress & Children
    if node.kind == IndexedKind::Task {
        let cur_mark = node.mark.unwrap_or(KnownMark::Open);
        rows.push(section_header("Status", "keys 0–6 · x done", w));

        // Render 7 pills across lines that fit within `w`.
        let mut cur_spans: Vec<Span<'static>> = vec![Span::raw(" ")];
        let mut cur_hits: Vec<(u16, u16, ClickAction)> = Vec::new();
        let mut col = 1usize;

        for m in ALL_MARKS {
            let pill = format!(" {} {} {} ", m.hotkey(), m.glyph(), m.label());
            let pw = pill.width();
            if col > 1 && col + pw + 1 > w {
                rows.push(InspLine {
                    line: Line::from(std::mem::take(&mut cur_spans)),
                    hits: std::mem::take(&mut cur_hits),
                });
                cur_spans.push(Span::raw(" "));
                col = 1;
            }
            let active = m == cur_mark;
            let style = if active {
                Style::default()
                    .fg(m.color())
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default().fg(m.color())
            };
            if let Some(id) = &node.id {
                cur_hits.push((
                    col as u16,
                    pw as u16,
                    ClickAction::SetMark {
                        node_id: id.clone(),
                        mark: m,
                    },
                ));
            }
            cur_spans.push(Span::styled(pill, style));
            cur_spans.push(Span::raw(" "));
            col += pw + 1;
        }
        if !cur_spans.is_empty() {
            rows.push(InspLine {
                line: Line::from(cur_spans),
                hits: cur_hits,
            });
        }

        // Quick task edit row: [e Rename] [A +Subtask] [D Delete]
        {
            let mut spans = vec![Span::raw(" ")];
            let mut hits = Vec::new();
            let mut col = 1u16;
            for (lbl, style, act) in [
                ("[e Rename]", Style::default().fg(Color::Cyan), ClickAction::StartRename),
                ("[A +Subtask]", Style::default().fg(Color::Cyan), ClickAction::StartAddSubtask),
                ("[D Delete]", Style::default().fg(Color::Red), ClickAction::StartHardDelete),
            ] {
                let lw = lbl.width() as u16;
                if (col + lw) as usize <= w {
                    hits.push((col, lw, act));
                    spans.push(Span::styled(lbl.to_string(), style));
                    spans.push(Span::raw(" "));
                    col += lw + 1;
                }
            }
            rows.push(InspLine::plain(Line::from("")));
            rows.push(InspLine {
                line: Line::from(spans),
                hits,
            });
        }
    } else {
        let rollup = app.tree.rollup(node_idx);
        let pct = if rollup.non_cancelled > 0 {
            (rollup.done * 100) / rollup.non_cancelled
        } else {
            0
        };
        rows.push(section_header(
            "Progress",
            &format!("{}/{} ({pct}%)", rollup.done, rollup.non_cancelled),
            w,
        ));
        let bar_w = w.saturating_sub(4).clamp(8, 28);
        let filled = if rollup.non_cancelled > 0 {
            (rollup.done * bar_w) / rollup.non_cancelled
        } else {
            0
        };
        let bar = format!(
            " {}{}",
            "█".repeat(filled),
            "░".repeat(bar_w.saturating_sub(filled))
        );
        rows.push(InspLine::plain(Line::from(Span::styled(
            bar,
            Style::default().fg(Color::Green),
        ))));
        let mut meta = vec![
            Span::raw(" "),
            Span::styled(
                format!("{} active · {} done", rollup.active, rollup.done),
                Style::default().add_modifier(Modifier::DIM),
            ),
        ];
        if rollup.blocked > 0 {
            meta.push(Span::styled(
                format!(" · {} blocked", rollup.blocked),
                Style::default().fg(Color::Red),
            ));
        }
        if rollup.cancelled > 0 {
            meta.push(Span::styled(
                format!(" · {} cancelled", rollup.cancelled),
                Style::default().add_modifier(Modifier::DIM),
            ));
        }
        rows.push(InspLine::plain(Line::from(meta)));

        if !node.children.is_empty() {
            rows.push(InspLine::plain(Line::from("")));
            rows.push(section_header("Children", &node.children.len().to_string(), w));
            for &cidx in node.children.iter().take(12) {
                let c = &app.tree.nodes[cidx];
                let glyph = c.mark.map(KnownMark::glyph).unwrap_or("•");
                let gstyle = c
                    .mark
                    .map(KnownMark::glyph_style)
                    .unwrap_or_else(|| Style::default().add_modifier(Modifier::DIM));
                let id_part = c.id.as_deref().map(|i| format!("{i} ")).unwrap_or_default();
                let budget = w.saturating_sub(4 + id_part.width());
                let label = truncate_cols(&c.text, budget);
                rows.push(InspLine {
                    line: Line::from(vec![
                        Span::raw(" "),
                        Span::styled(format!("{glyph} "), gstyle),
                        Span::styled(id_part, Style::default().add_modifier(Modifier::DIM)),
                        Span::raw(label),
                    ]),
                    hits: vec![(1, w.saturating_sub(2) as u16, ClickAction::JumpNode(c.key.clone()))],
                });
            }
            if node.children.len() > 12 {
                rows.push(InspLine::plain(Line::from(Span::styled(
                    format!(" … +{} more", node.children.len() - 12),
                    Style::default().add_modifier(Modifier::DIM),
                ))));
            }
        }
    }

    // Bundle error banner if any
    if let Some(err) = &app.bundle_error {
        rows.push(InspLine::plain(Line::from("")));
        rows.push(InspLine::plain(Line::from(Span::styled(
            format!(" ! {}", truncate_cols(err, w.saturating_sub(4))),
            Style::default().fg(Color::Red),
        ))));
    }

    // 4. Binding Section (for numbered or bindable nodes)
    if node.kind != IndexedKind::Chain {
        rows.push(InspLine::plain(Line::from("")));
        rows.push(section_header("Binding", "p proj · m mach · w cwd", w));

        let eff_proj = bundle
            .as_ref()
            .and_then(|b| b.binding.as_ref())
            .and_then(|b| b.project.clone())
            .or_else(|| node.effective_project.clone());
        let proj_display = match (&node.own_project, &eff_proj, &node.project_inherited_from) {
            (Some(own), _, _) => own.clone(),
            (None, Some(eff), Some(src)) => format!("{eff} (from {src})"),
            (None, Some(eff), None) => format!("{eff} (inherited)"),
            _ => "(none)".to_string(),
        };
        rows.push(binding_row(
            "Project",
            &proj_display,
            "[p]",
            w,
            ClickAction::OpenBindProject,
        ));

        let eff_mach = bundle
            .as_ref()
            .and_then(|b| b.binding.as_ref())
            .and_then(|b| b.machine.clone())
            .or_else(|| node.own_machine.clone())
            .unwrap_or_else(|| "local".to_string());
        rows.push(binding_row(
            "Machine",
            &eff_mach,
            "[m]",
            w,
            ClickAction::OpenBindMachine,
        ));

        let eff_cwd = bundle
            .as_ref()
            .and_then(|b| b.binding.as_ref())
            .map(|b| b.cwd.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| node.own_cwd.clone())
            .unwrap_or_else(|| "(default)".to_string());
        rows.push(binding_row(
            "Cwd",
            &eff_cwd,
            "[w]",
            w,
            ClickAction::StartBindCwd,
        ));
    }

    // 5. Notes / Description
    if node.kind != IndexedKind::Chain {
        rows.push(InspLine::plain(Line::from("")));
        rows.push(section_header_action(
            "Notes",
            "[n Edit]",
            w,
            ClickAction::EditNotes,
        ));
        let desc = bundle
            .as_ref()
            .and_then(|b| b.detail.as_ref())
            .and_then(|d| d.description.as_deref())
            .map(strip_desc_heading)
            .unwrap_or_default();
        if desc.is_empty() {
            rows.push(InspLine::plain(Line::from(Span::styled(
                " No description yet. Press n to write notes.",
                Style::default().add_modifier(Modifier::DIM),
            ))));
        } else {
            for md_line in render_markdown_lines(&desc, w.saturating_sub(2)) {
                rows.push(InspLine::plain(md_line));
            }
        }
    }

    // 6. Handoffs & Runs (for Tasks)
    if node.kind == IndexedKind::Task {
        rows.push(InspLine::plain(Line::from("")));
        rows.push(section_header("Handoffs & Runs", "", w));

        // Action buttons row
        {
            let mut spans = vec![Span::raw(" ")];
            let mut hits = Vec::new();
            let mut col = 1u16;
            let mut btns: Vec<(&str, Style, ClickAction)> = vec![
                (
                    "[C Hand off]",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                    ClickAction::OpenHandoff,
                ),
                (
                    "[R Dispatch]",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    ClickAction::OpenDispatch,
                ),
            ];
            if let Some(id) = &node.id {
                if node.latest_handoff.is_some()
                    || bundle.as_ref().is_some_and(|b| !b.handoffs.is_empty())
                {
                    btns.push((
                        "[J Focus]",
                        Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
                        ClickAction::FocusCoordinator {
                            node_id: id.clone(),
                            handoff_id: None,
                        },
                    ));
                }
            }
            for (lbl, st, act) in btns {
                let lw = lbl.width() as u16;
                if (col + lw) as usize <= w {
                    hits.push((col, lw, act));
                    spans.push(Span::styled(lbl.to_string(), st));
                    spans.push(Span::raw(" "));
                    col += lw + 1;
                }
            }
            rows.push(InspLine {
                line: Line::from(spans),
                hits,
            });
        }

        if let Some(b) = &bundle {
            for h in &b.handoffs {
                let mach = h
                    .machine
                    .as_deref()
                    .map(|m| format!("@{m}"))
                    .unwrap_or_default();
                let label = format!(" ▸ {}{} · {}", h.project, mach, h.pane_id);
                let ts = short_timestamp(&h.created_at);
                let budget = w.saturating_sub(ts.width() + 2);
                let mut hits = Vec::new();
                if let Some(id) = &node.id {
                    hits.push((
                        1,
                        w.saturating_sub(2) as u16,
                        ClickAction::FocusCoordinator {
                            node_id: id.clone(),
                            handoff_id: Some(h.id),
                        },
                    ));
                }
                rows.push(InspLine {
                    line: Line::from(vec![
                        Span::styled(truncate_cols(&label, budget), Style::default().fg(Color::Blue)),
                        Span::styled(
                            format!(" {ts}"),
                            Style::default().add_modifier(Modifier::DIM),
                        ),
                    ]),
                    hits,
                });
            }
            for run in &b.runs {
                let st_color = match run.status.to_lowercase().as_str() {
                    "running" | "started" => Color::Yellow,
                    "done" | "ok" | "completed" => Color::Green,
                    "failed" | "error" => Color::Red,
                    _ => Color::Reset,
                };
                rows.push(InspLine::plain(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(
                        format!("run #{} · {}", run.id, run.harness),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" "),
                    Span::styled(run.status.clone(), Style::default().fg(st_color)),
                ])));
                if let Some(sum) = &run.result_summary {
                    for seg in wrap_visual(sum, w.saturating_sub(4)) {
                        rows.push(InspLine::plain(Line::from(Span::styled(
                            format!("   {seg}"),
                            Style::default().add_modifier(Modifier::DIM),
                        ))));
                    }
                }
            }
            if b.handoffs.is_empty() && b.runs.is_empty() {
                rows.push(InspLine::plain(Line::from(Span::styled(
                    " No handoffs or runs yet.",
                    Style::default().add_modifier(Modifier::DIM),
                ))));
            }
        }
    }

    // 7. Comments
    if node.kind != IndexedKind::Chain {
        rows.push(InspLine::plain(Line::from("")));
        let count = bundle
            .as_ref()
            .map(|b| b.comments.len())
            .unwrap_or(node.comment_count);
        rows.push(section_header_action(
            &format!("Comments ({count})"),
            "[c +Add]",
            w,
            ClickAction::StartComment,
        ));
        if let Some(b) = &bundle {
            if b.comments.is_empty() {
                rows.push(InspLine::plain(Line::from(Span::styled(
                    " No comments yet.",
                    Style::default().add_modifier(Modifier::DIM),
                ))));
            } else {
                for c in &b.comments {
                    rows.push(InspLine::plain(Line::from(vec![
                        Span::raw(" "),
                        Span::styled(
                            c.author.clone(),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("  {}", short_timestamp(&c.created_at)),
                            Style::default().add_modifier(Modifier::DIM),
                        ),
                    ])));
                    for seg in wrap_visual(&c.body, w.saturating_sub(3)) {
                        rows.push(InspLine::plain(Line::from(format!("  {seg}"))));
                    }
                }
            }
        }
    }

    // Apply scroll & render visible rows with hit registration.
    let inner_h = inner.height as usize;
    let max_scroll = rows.len().saturating_sub(inner_h);
    if (app.inspector_scroll as usize) > max_scroll {
        app.inspector_scroll = max_scroll as u16;
    }
    let start = app.inspector_scroll as usize;
    let end = (start + inner_h).min(rows.len());

    let mut out_lines = Vec::with_capacity(end.saturating_sub(start));
    for (vis_i, row_i) in (start..end).enumerate() {
        let y = inner.y + vis_i as u16;
        let r = &rows[row_i];
        out_lines.push(r.line.clone());
        for (ox, hw, act) in &r.hits {
            app.hits.push(
                Rect {
                    x: inner.x + *ox,
                    y,
                    width: *hw,
                    height: 1,
                },
                act.clone(),
            );
        }
    }
    f.render_widget(Paragraph::new(out_lines), inner);
}

fn section_header(title: &str, right: &str, width: usize) -> InspLine {
    let left = format!(" {title} ");
    let rw = right.width();
    let rule_w = width.saturating_sub(left.width() + rw + 2);
    let mut spans = vec![
        Span::styled(
            left,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "─".repeat(rule_w),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM),
        ),
    ];
    if !right.is_empty() {
        spans.push(Span::styled(
            format!(" {right} "),
            Style::default().add_modifier(Modifier::DIM),
        ));
    }
    InspLine::plain(Line::from(spans))
}

fn section_header_action(title: &str, btn: &str, width: usize, action: ClickAction) -> InspLine {
    let left = format!(" {title} ");
    let bw = btn.width();
    let rule_w = width.saturating_sub(left.width() + bw + 2);
    let btn_x = (left.width() + rule_w + 1) as u16;
    InspLine {
        line: Line::from(vec![
            Span::styled(
                left,
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "─".repeat(rule_w),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::DIM),
            ),
            Span::raw(" "),
            Span::styled(btn.to_string(), Style::default().fg(Color::Cyan)),
        ]),
        hits: vec![(btn_x, bw as u16, action)],
    }
}

fn binding_row(
    label: &str,
    value: &str,
    key_hint: &str,
    width: usize,
    action: ClickAction,
) -> InspLine {
    let prefix = format!(" {label:<8}");
    let hw = key_hint.width();
    let val_budget = width.saturating_sub(prefix.width() + hw + 3);
    let val = truncate_cols(value, val_budget);
    let pad = width
        .saturating_sub(prefix.width() + val.width() + hw + 1)
        .max(1);
    InspLine {
        line: Line::from(vec![
            Span::styled(prefix, Style::default().add_modifier(Modifier::DIM)),
            Span::raw(val),
            Span::raw(" ".repeat(pad)),
            Span::styled(key_hint.to_string(), Style::default().fg(Color::Cyan)),
        ]),
        hits: vec![(1, width.saturating_sub(2) as u16, action)],
    }
}

fn short_timestamp(ts: &str) -> String {
    // Turn `2026-12-11T09:43:12Z` into `12-11 09:43` when possible.
    if ts.len() >= 16 && ts.as_bytes()[4] == b'-' {
        let date = &ts[5..10];
        let time = &ts[11..16];
        return format!("{date} {time}");
    }
    ts.to_string()
}

fn render_markdown_lines(source: &str, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code = false;
    for raw in source.replace("\r\n", "\n").lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            for seg in wrap_visual(raw, width.saturating_sub(2)) {
                out.push(Line::from(Span::styled(
                    format!("   {seg}"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::DIM),
                )));
            }
            continue;
        }
        if trimmed.is_empty() {
            out.push(Line::from(""));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            for seg in wrap_visual(rest, width) {
                out.push(Line::from(Span::styled(
                    format!(" {seg}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            for (i, seg) in wrap_visual(rest, width.saturating_sub(3)).into_iter().enumerate() {
                let lead = if i == 0 { "  • " } else { "    " };
                let mut spans = vec![Span::styled(
                    lead.to_string(),
                    Style::default().add_modifier(Modifier::DIM),
                )];
                spans.extend(render_inline_md(&seg));
                out.push(Line::from(spans));
            }
            continue;
        }
        for seg in wrap_visual(trimmed, width) {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(render_inline_md(&seg));
            out.push(Line::from(spans));
        }
    }
    out
}

fn render_inline_md(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            if !buf.is_empty() {
                spans.push(Span::raw(std::mem::take(&mut buf)));
            }
            let mut code = String::new();
            for nc in chars.by_ref() {
                if nc == '`' {
                    break;
                }
                code.push(nc);
            }
            spans.push(Span::styled(code, Style::default().fg(Color::Yellow)));
        } else {
            buf.push(c);
        }
    }
    if !buf.is_empty() {
        spans.push(Span::raw(buf));
    }
    spans
}

/* ---------- Footer ---------- */

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let hints = match app.focus {
        FocusPane::Rail => "j/k move · Enter filter · l/Esc tree · F clear · / search · ? help · q quit",
        FocusPane::Tree => {
            "j/k nav · h/l fold · 0-6/x mark · a/A/T add · e rename · n notes · C handoff · R run · / search · ? help"
        }
        FocusPane::Inspector => {
            "j/k scroll · h/Esc tree · 0-6/x mark · e rename · n notes · p/m/w bind · c comment · C handoff · R run"
        }
    };

    let line = if !app.status.is_empty() {
        let st_style = if app.status_is_error {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Green)
        };
        let status_budget = (area.width as usize).saturating_sub(24).max(16);
        Line::from(vec![
            Span::raw(" "),
            Span::styled(truncate_cols(&app.status, status_budget), st_style),
            Span::styled(
                "   ·  / search  ? help  q quit",
                Style::default().add_modifier(Modifier::DIM),
            ),
        ])
    } else {
        Line::from(Span::styled(
            format!(" {}", truncate_cols(hints, area.width.saturating_sub(2) as usize)),
            Style::default().add_modifier(Modifier::DIM),
        ))
    };
    f.render_widget(Paragraph::new(line), area);
}

/* ---------- Centered Modal Overlays ---------- */

fn centered_rect(area: Rect, pct_w: u16, max_w: u16, min_w: u16, height: u16) -> Rect {
    let w = ((area.width as u32 * pct_w as u32) / 100) as u16;
    let w = w.clamp(min_w.min(area.width), max_w.min(area.width));
    let h = height.min(area.height.saturating_sub(2)).max(5);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 3;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

fn draw_overlay(f: &mut Frame, app: &mut App, area: Rect, overlay: &Overlay) {
    match overlay {
        Overlay::IdPrompt { unnumbered } => {
            let rect = centered_rect(area, 70, 80, 48, 9);
            app.hits.overlay_rect = Some(rect);
            f.render_widget(Clear, rect);
            let para = Paragraph::new(vec![
                Line::from(Span::styled(
                    "Unnumbered tasks detected",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(format!(
                    "{unnumbered} task(s) on this roadmap have no ID yet."
                )),
                Line::from("Assign inline [[rN]] IDs + detail notes now?"),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        " y ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
                    ),
                    Span::raw(" assign all   "),
                    Span::styled(
                        " n ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
                    ),
                    Span::raw(" skip   "),
                    Span::styled(" q ", Style::default().add_modifier(Modifier::DIM)),
                    Span::raw(" quit"),
                ]),
            ])
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_set(border::ROUNDED)
                    .border_style(Style::default().fg(Color::Yellow))
                    .padding(Padding::horizontal(1)),
            );
            f.render_widget(para, rect);
        }

        Overlay::Palette {
            input,
            cursor,
            scroll: _,
        } => {
            let rect = centered_rect(area, 72, 86, 46, 20);
            app.hits.overlay_rect = Some(rect);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_set(border::ROUNDED)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " Search Roadboard  (↑/↓ move · Enter jump · Esc close) ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            if inner.height < 3 {
                return;
            }

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Min(1),
                ])
                .split(inner);

            // Search input line
            let prompt = " / ";
            let input_w = (chunks[0].width as usize).saturating_sub(prompt.len() + 1).max(1);
            let (vis_text, ccol) = input.visible(input_w);
            let span_body = if input.text.is_empty() {
                Span::styled(
                    "Jump to task, group, chain, ID, or project…",
                    Style::default().add_modifier(Modifier::DIM),
                )
            } else {
                Span::raw(vis_text)
            };
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        prompt,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    span_body,
                ])),
                chunks[0],
            );
            let cx = chunks[0].x + prompt.len() as u16 + ccol as u16;
            if cx < chunks[0].x + chunks[0].width {
                f.set_cursor_position((cx, chunks[0].y));
            }

            // Divider
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "─".repeat(chunks[1].width as usize),
                    Style::default().fg(Color::DarkGray),
                ))),
                chunks[1],
            );

            // Results
            let hits = app.tree.search(&input.text, 60);
            let list_h = chunks[2].height as usize;
            if hits.is_empty() {
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        " No matching nodes.",
                        Style::default().add_modifier(Modifier::DIM),
                    ))),
                    chunks[2],
                );
                return;
            }
            let sel = (*cursor).min(hits.len() - 1);
            let start = follow_scroll_simple(sel, list_h, hits.len(), 0);
            let end = (start + list_h).min(hits.len());
            let w = chunks[2].width as usize;

            let mut lines = Vec::new();
            for (vi, hi) in (start..end).enumerate() {
                let hit = &hits[hi];
                let node = &app.tree.nodes[hit.node_idx];
                let mut spans = vec![Span::raw(" ")];
                let mut used = 1usize;

                match node.kind {
                    IndexedKind::Task => {
                        let m = node.mark.unwrap_or(KnownMark::Open);
                        spans.push(Span::styled(format!("{} ", m.glyph()), m.glyph_style()));
                        used += 2;
                    }
                    IndexedKind::Chain => {
                        spans.push(Span::styled(
                            "CHAIN ",
                            Style::default()
                                .fg(Color::Blue)
                                .add_modifier(Modifier::BOLD),
                        ));
                        used += 6;
                    }
                    IndexedKind::Group => {
                        spans.push(Span::styled(
                            "GROUP ",
                            Style::default().add_modifier(Modifier::DIM),
                        ));
                        used += 6;
                    }
                }
                if let Some(id) = &node.id {
                    let s = format!("{id} ");
                    used += s.width();
                    spans.push(Span::styled(s, Style::default().add_modifier(Modifier::DIM)));
                }
                let crumb = if hit.crumb.is_empty() {
                    String::new()
                } else {
                    format!("  {}", truncate_cols(&hit.crumb, 22))
                };
                let budget = w.saturating_sub(used + crumb.width() + 1);
                spans.push(Span::raw(truncate_cols(&node.text, budget)));
                if !crumb.is_empty() {
                    spans.push(Span::styled(
                        crumb,
                        Style::default().add_modifier(Modifier::DIM),
                    ));
                }

                let mut line = Line::from(spans);
                if hi == sel {
                    line = line.style(Style::default().add_modifier(Modifier::REVERSED));
                }
                lines.push(line);
                app.hits.push(
                    Rect {
                        x: chunks[2].x,
                        y: chunks[2].y + vi as u16,
                        width: chunks[2].width,
                        height: 1,
                    },
                    ClickAction::OverlaySelectRow(hi),
                );
            }
            f.render_widget(Paragraph::new(lines), chunks[2]);
        }

        Overlay::StatusPicker {
            task_id,
            current,
            cursor,
        } => {
            let rect = centered_rect(area, 36, 36, 28, 10);
            app.hits.overlay_rect = Some(rect);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_set(border::ROUNDED)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    format!(" Status: {task_id} "),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let w = inner.width as usize;

            let mut lines = Vec::new();
            for (i, m) in ALL_MARKS.iter().enumerate() {
                let check = if *m == *current { "✓" } else { " " };
                let left = format!(" {check} {} {}", m.glyph(), m.label());
                let right = format!("{} ", m.hotkey());
                let pad = w.saturating_sub(left.width() + right.width()).max(1);
                let mut line = Line::from(vec![
                    Span::raw(format!(" {check} ")),
                    Span::styled(format!("{} ", m.glyph()), m.glyph_style()),
                    Span::styled(
                        m.label().to_string(),
                        Style::default().fg(m.color()),
                    ),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(right, Style::default().add_modifier(Modifier::DIM)),
                ]);
                if i == *cursor {
                    line = line.style(Style::default().add_modifier(Modifier::REVERSED));
                }
                lines.push(line);
                app.hits.push(
                    Rect {
                        x: inner.x,
                        y: inner.y + i as u16,
                        width: inner.width,
                        height: 1,
                    },
                    ClickAction::OverlaySelectRow(i),
                );
            }
            f.render_widget(Paragraph::new(lines), inner);
        }

        Overlay::BindProject {
            node_id,
            items,
            cursor,
            scroll: _,
        } => {
            draw_picker_overlay(
                f,
                app,
                area,
                &format!("Bind Project — {node_id}"),
                items,
                *cursor,
            );
        }

        Overlay::BindMachine {
            node_id,
            items,
            cursor,
            scroll: _,
        } => {
            draw_picker_overlay(
                f,
                app,
                area,
                &format!("Bind Machine — {node_id}"),
                items,
                *cursor,
            );
        }

        Overlay::Handoff(modal) => {
            draw_handoff_modal(f, app, area, modal);
        }

        Overlay::Dispatch(modal) => {
            draw_dispatch_modal(f, app, area, modal);
        }

        Overlay::CoordinatorHistory {
            node_id,
            items,
            cursor,
            scroll: _,
        } => {
            let h = (items.len() as u16 + 5).clamp(8, 18);
            let rect = centered_rect(area, 72, 86, 52, h);
            app.hits.overlay_rect = Some(rect);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_set(border::ROUNDED)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    format!(" {node_id} — choose a delivery to focus "),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let list_h = inner.height.saturating_sub(2) as usize;
            let start = follow_scroll_simple(*cursor, list_h, items.len(), 0);
            let end = (start + list_h).min(items.len());
            let w = inner.width as usize;

            let mut lines = Vec::new();
            for (vi, idx) in (start..end).enumerate() {
                let item = &items[idx];
                let tag = if idx == 0 { "latest" } else { "older " };
                let mach = item
                    .machine
                    .as_deref()
                    .map(|m| format!("@{m}"))
                    .unwrap_or_default();
                let text = format!(
                    " [{tag}] {}{}  ·  {}  ·  {}",
                    item.project, mach, item.pane_id, item.created_at
                );
                let mut line = Line::from(truncate_cols(&text, w));
                if idx == *cursor {
                    line = line.style(Style::default().add_modifier(Modifier::REVERSED));
                }
                lines.push(line);
                app.hits.push(
                    Rect {
                        x: inner.x,
                        y: inner.y + vi as u16,
                        width: inner.width,
                        height: 1,
                    },
                    ClickAction::OverlaySelectRow(idx),
                );
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " j/k choose · Enter focus exact pane · Esc cancel (never resends)",
                Style::default().add_modifier(Modifier::DIM),
            )));
            f.render_widget(Paragraph::new(lines), inner);
        }

        Overlay::DeleteConfirm { node_id, title } => {
            let rect = centered_rect(area, 56, 68, 40, 8);
            app.hits.overlay_rect = Some(rect);
            f.render_widget(Clear, rect);
            let para = Paragraph::new(vec![
                Line::from(Span::styled(
                    format!("Hard-delete {node_id}?"),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(truncate_cols(title, rect.width.saturating_sub(4) as usize)),
                Line::from(Span::styled(
                    "Removes this task and its subtasks from roadmap.md.",
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        " y ",
                        Style::default()
                            .fg(Color::Red)
                            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
                    ),
                    Span::raw(" confirm delete   "),
                    Span::styled(" Esc ", Style::default().add_modifier(Modifier::DIM)),
                    Span::raw(" cancel"),
                ]),
            ])
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_set(border::ROUNDED)
                    .border_style(Style::default().fg(Color::Red))
                    .padding(Padding::horizontal(1)),
            );
            f.render_widget(para, rect);
        }

        Overlay::Help { scroll } => {
            draw_help_overlay(f, app, area, *scroll);
        }
    }
}

fn draw_picker_overlay(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    title: &str,
    items: &[PickerOption],
    cursor: usize,
) {
    let h = (items.len() as u16 + 4).clamp(7, 18);
    let rect = centered_rect(area, 60, 74, 42, h);
    app.hits.overlay_rect = Some(rect);
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border::ROUNDED)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            format!(" {title}  (Enter select · Esc cancel) "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let list_h = inner.height as usize;
    let sel = cursor.min(items.len().saturating_sub(1));
    let start = follow_scroll_simple(sel, list_h, items.len(), 0);
    let end = (start + list_h).min(items.len());
    let w = inner.width as usize;

    let mut lines = Vec::new();
    for (vi, idx) in (start..end).enumerate() {
        let opt = &items[idx];
        let mark = if opt.active { "✓" } else { " " };
        let hint = if opt.hint.is_empty() {
            String::new()
        } else {
            format!("  {}", truncate_cols(&opt.hint, w / 2))
        };
        let label_budget = w.saturating_sub(4 + hint.width());
        let mut line = Line::from(vec![
            Span::raw(format!(" {mark} ")),
            Span::styled(
                truncate_cols(&opt.label, label_budget),
                if opt.active {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ),
            Span::styled(hint, Style::default().add_modifier(Modifier::DIM)),
        ]);
        if idx == sel {
            line = line.style(Style::default().add_modifier(Modifier::REVERSED));
        }
        lines.push(line);
        app.hits.push(
            Rect {
                x: inner.x,
                y: inner.y + vi as u16,
                width: inner.width,
                height: 1,
            },
            ClickAction::OverlaySelectRow(idx),
        );
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_prompt_preview_modal(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    title: &str,
    preview: &PromptPreview,
) {
    let rect = centered_rect(area, 82, 108, 56, 26);
    app.hits.overlay_rect = Some(rect);
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border::ROUNDED)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            format!(" {title} — j/k scroll · Enter/y send · p/Esc back "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if !preview.system.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            "── SYSTEM PROMPT ──",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        )));
        for l in preview.system.lines() {
            lines.push(Line::from(l.to_string()));
        }
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "── MESSAGE ──",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    for l in preview.prompt.lines() {
        lines.push(Line::from(l.to_string()));
    }
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((preview.scroll, 0)),
        inner,
    );
}

fn draw_handoff_modal(f: &mut Frame, app: &mut App, area: Rect, modal: &HandoffModal) {
    if let Some(preview) = &modal.preview {
        draw_prompt_preview_modal(
            f,
            app,
            area,
            &format!("Prompt Preview — Handoff {}", modal.node_id),
            preview,
        );
        return;
    }

    let rect = centered_rect(area, 74, 92, 54, 22);
    app.hits.overlay_rect = Some(rect);
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border::ROUNDED)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            format!(" Hand off {} to Coordinator ", modal.node_id),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let w = inner.width as usize;
    let mach_label = modal.machine.as_deref().unwrap_or("local");
    let desc_preview = if modal.description.is_empty() {
        "(none — press n to edit in $EDITOR)".to_string()
    } else {
        truncate_cols(
            modal.description.lines().next().unwrap_or(""),
            w.saturating_sub(14),
        )
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4), // Summary
            Constraint::Min(4),    // Project list
            Constraint::Length(2), // Note input
            Constraint::Length(2), // Error + Actions
        ])
        .split(inner);

    // Summary
    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    truncate_cols(&modal.node_title, w.saturating_sub(2)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Machine: ", Style::default().add_modifier(Modifier::DIM)),
                Span::styled(mach_label.to_string(), Style::default().fg(Color::Cyan)),
                Span::styled(
                    if modal.machines.len() > 1 {
                        "  (m cycle)"
                    } else {
                        ""
                    },
                    Style::default().add_modifier(Modifier::DIM),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Notes:   ", Style::default().add_modifier(Modifier::DIM)),
                Span::raw(desc_preview),
            ]),
            Line::from(Span::styled(
                format!(" Projects ({})", modal.projects.len()),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )),
        ]),
        chunks[0],
    );

    // Project list
    let list_h = chunks[1].height as usize;
    if modal.projects.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " No herdr-projects found on this machine.",
                Style::default().add_modifier(Modifier::DIM),
            ))),
            chunks[1],
        );
    } else {
        let sel = modal.cursor.min(modal.projects.len() - 1);
        let start = follow_scroll_simple(sel, list_h, modal.projects.len(), 0);
        let end = (start + list_h).min(modal.projects.len());
        let mut lines = Vec::new();
        for (vi, idx) in (start..end).enumerate() {
            let p = &modal.projects[idx];
            let mark = if p.active { "★" } else { " " };
            let hint = if p.hint.is_empty() {
                String::new()
            } else {
                format!("  {}", truncate_cols(&p.hint, w / 2))
            };
            let budget = w.saturating_sub(4 + hint.width());
            let mut line = Line::from(vec![
                Span::raw(format!(" {mark} ")),
                Span::raw(truncate_cols(&p.label, budget)),
                Span::styled(hint, Style::default().add_modifier(Modifier::DIM)),
            ]);
            if idx == sel && !modal.editing_note {
                line = line.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            lines.push(line);
            app.hits.push(
                Rect {
                    x: chunks[1].x,
                    y: chunks[1].y + vi as u16,
                    width: chunks[1].width,
                    height: 1,
                },
                ClickAction::OverlaySelectRow(idx),
            );
        }
        f.render_widget(Paragraph::new(lines), chunks[1]);
    }

    // One-shot note input
    let note_prefix = if modal.editing_note {
        " ✎ Note: "
    } else {
        " Note (i): "
    };
    let note_w = w.saturating_sub(note_prefix.width() + 1).max(1);
    let (vis_note, ccol) = modal.note.visible(note_w);
    let note_span = if modal.note.text.is_empty() {
        Span::styled(
            "Optional one-shot operator note…",
            Style::default().add_modifier(Modifier::DIM),
        )
    } else {
        Span::raw(vis_note)
    };
    f.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                "─".repeat(w),
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(vec![
                Span::styled(
                    note_prefix,
                    if modal.editing_note {
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().add_modifier(Modifier::DIM)
                    },
                ),
                note_span,
            ]),
        ]),
        chunks[2],
    );
    if modal.editing_note {
        let cx = chunks[2].x + note_prefix.width() as u16 + ccol as u16;
        if cx < chunks[2].x + chunks[2].width {
            f.set_cursor_position((cx, chunks[2].y + 1));
        }
    }

    // Error + actions
    let err_line = modal
        .error
        .as_deref()
        .map(|e| {
            Line::from(Span::styled(
                format!(" ! {}", truncate_cols(e, w.saturating_sub(3))),
                Style::default().fg(Color::Red),
            ))
        })
        .unwrap_or_else(|| Line::from(""));
    let footer = if modal.editing_note {
        Line::from(Span::styled(
            " Enter/Esc finish note · ^E open $EDITOR",
            Style::default().add_modifier(Modifier::DIM),
        ))
    } else {
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                "[Enter Send]",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled("[p Preview]", Style::default().fg(Color::Cyan)),
            Span::styled(
                "  j/k pick · i note · n desc · m machine · Esc cancel",
                Style::default().add_modifier(Modifier::DIM),
            ),
        ])
    };
    f.render_widget(Paragraph::new(vec![err_line, footer]), chunks[3]);
    app.hits.push(
        Rect {
            x: chunks[3].x + 1,
            y: chunks[3].y + 1,
            width: 12,
            height: 1,
        },
        ClickAction::OverlayConfirm,
    );
    app.hits.push(
        Rect {
            x: chunks[3].x + 15,
            y: chunks[3].y + 1,
            width: 11,
            height: 1,
        },
        ClickAction::OverlayTogglePreview,
    );
}

fn draw_dispatch_modal(f: &mut Frame, app: &mut App, area: Rect, modal: &DispatchModal) {
    if let Some(preview) = &modal.preview {
        draw_prompt_preview_modal(
            f,
            app,
            area,
            &format!("Prompt Preview — Dispatch {}", modal.node_id),
            preview,
        );
        return;
    }

    let rect = centered_rect(area, 76, 94, 56, 23);
    app.hits.overlay_rect = Some(rect);
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border::ROUNDED)
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            format!(" Direct Dispatch {} ", modal.node_id),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let w = inner.width as usize;
    let mach_label = modal.machine.as_deref().unwrap_or("local");
    let cwd_badge = match modal.cwd_exists {
        Some(true) => (" ✓", Color::Green),
        Some(false) => (" ✗ missing", Color::Red),
        None => ("", Color::Reset),
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5), // Target details
            Constraint::Min(4),    // Open workspaces
            Constraint::Length(2), // Note input
            Constraint::Length(2), // Error + Actions
        ])
        .split(inner);

    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    truncate_cols(&modal.node_title, w.saturating_sub(2)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Cwd:     ", Style::default().add_modifier(Modifier::DIM)),
                Span::raw(truncate_cols(&modal.cwd, w.saturating_sub(24))),
                Span::styled(cwd_badge.0, Style::default().fg(cwd_badge.1)),
            ]),
            Line::from(vec![
                Span::styled(" Machine: ", Style::default().add_modifier(Modifier::DIM)),
                Span::styled(mach_label.to_string(), Style::default().fg(Color::Cyan)),
                Span::styled("   Harness: ", Style::default().add_modifier(Modifier::DIM)),
                Span::raw(format!("{} ({}m)", modal.harness, modal.timeout_minutes)),
            ]),
            Line::from(vec![
                Span::styled(" Space:   ", Style::default().add_modifier(Modifier::DIM)),
                Span::raw(
                    modal
                        .bound_workspace
                        .as_deref()
                        .unwrap_or("(current workspace)"),
                ),
            ]),
            Line::from(Span::styled(
                format!(
                    " Open workspaces ({}) — b bind cwd · w pin space",
                    modal.workspaces.len()
                ),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )),
        ]),
        chunks[0],
    );

    let list_h = chunks[1].height as usize;
    if modal.workspaces.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " No open workspaces reported.",
                Style::default().add_modifier(Modifier::DIM),
            ))),
            chunks[1],
        );
    } else {
        let sel = modal.ws_cursor.min(modal.workspaces.len() - 1);
        let start = follow_scroll_simple(sel, list_h, modal.workspaces.len(), 0);
        let end = (start + list_h).min(modal.workspaces.len());
        let mut lines = Vec::new();
        for (vi, idx) in (start..end).enumerate() {
            let ws = &modal.workspaces[idx];
            let dot = if ws.focused { "●" } else { " " };
            let txt = format!(" {dot} {} ({})  {}", ws.name, ws.workspace_id, ws.cwd);
            let mut line = Line::from(truncate_cols(&txt, w));
            if idx == sel && !modal.editing_note {
                line = line.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            lines.push(line);
            app.hits.push(
                Rect {
                    x: chunks[1].x,
                    y: chunks[1].y + vi as u16,
                    width: chunks[1].width,
                    height: 1,
                },
                ClickAction::OverlaySelectRow(idx),
            );
        }
        f.render_widget(Paragraph::new(lines), chunks[1]);
    }

    // One-shot note
    let note_prefix = if modal.editing_note {
        " ✎ Note: "
    } else {
        " Note (i): "
    };
    let note_w = w.saturating_sub(note_prefix.width() + 1).max(1);
    let (vis_note, ccol) = modal.note.visible(note_w);
    let note_span = if modal.note.text.is_empty() {
        Span::styled(
            "Optional one-shot operator note…",
            Style::default().add_modifier(Modifier::DIM),
        )
    } else {
        Span::raw(vis_note)
    };
    f.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                "─".repeat(w),
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(vec![
                Span::styled(
                    note_prefix,
                    if modal.editing_note {
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().add_modifier(Modifier::DIM)
                    },
                ),
                note_span,
            ]),
        ]),
        chunks[2],
    );
    if modal.editing_note {
        let cx = chunks[2].x + note_prefix.width() as u16 + ccol as u16;
        if cx < chunks[2].x + chunks[2].width {
            f.set_cursor_position((cx, chunks[2].y + 1));
        }
    }

    let err_line = modal
        .error
        .as_deref()
        .map(|e| {
            Line::from(Span::styled(
                format!(" ! {}", truncate_cols(e, w.saturating_sub(3))),
                Style::default().fg(Color::Red),
            ))
        })
        .unwrap_or_else(|| Line::from(""));
    let footer = if modal.editing_note {
        Line::from(Span::styled(
            " Enter/Esc finish note · ^E open $EDITOR",
            Style::default().add_modifier(Modifier::DIM),
        ))
    } else {
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                "[Enter Dispatch]",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled("[p Preview]", Style::default().fg(Color::Cyan)),
            Span::styled(
                "  i note · n desc · b/w/m bind · Esc cancel",
                Style::default().add_modifier(Modifier::DIM),
            ),
        ])
    };
    f.render_widget(Paragraph::new(vec![err_line, footer]), chunks[3]);
    app.hits.push(
        Rect {
            x: chunks[3].x + 1,
            y: chunks[3].y + 1,
            width: 16,
            height: 1,
        },
        ClickAction::OverlayConfirm,
    );
    app.hits.push(
        Rect {
            x: chunks[3].x + 19,
            y: chunks[3].y + 1,
            width: 11,
            height: 1,
        },
        ClickAction::OverlayTogglePreview,
    );
}

fn draw_help_overlay(f: &mut Frame, app: &mut App, area: Rect, scroll: u16) {
    let rect = centered_rect(area, 76, 88, 52, 24);
    app.hits.overlay_rect = Some(rect);
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border::ROUNDED)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            " Roadboard Shortcuts  (j/k scroll · any other key closes) ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .padding(Padding::horizontal(1));

    let rows: Vec<(&str, &str)> = vec![
        ("WORKSPACE", ""),
        ("/  or  Ctrl+K", "Fuzzy Command Palette (jump to any task, group, chain, ID, project)"),
        ("Tab / Shift+Tab", "Cycle focus: Filter Rail → Tree → Inspector"),
        ("[  /  ]", "Toggle Left Filter Rail / Right Live Inspector"),
        ("v", "Toggle Tree grouping: Hierarchy ↔ Status"),
        ("f  /  F", "Focus Filter Rail / Clear all active filters"),
        ("r", "Refresh snapshot & active node details"),
        ("q  /  Ctrl+C", "Quit Roadboard"),
        ("", ""),
        ("NAVIGATION", ""),
        ("j / k  (↑ / ↓)", "Move selection (or scroll Inspector / Rail)"),
        ("g / G", "Jump to top / bottom"),
        ("h / l  (← / →)", "Fold or jump to parent / Expand or focus Inspector"),
        ("Space / Enter", "Toggle fold on groups & chains · Enter focuses Inspector on tasks"),
        ("z / Z", "Collapse all / Expand all"),
        ("", ""),
        ("STATUS (7 STATES)", ""),
        ("0..6", "0 ○ Open · 1 ▸ Ready · 2 ◐ Started · 3 ? Review · 4 ! Blocked · 5 ● Done · 6 ⊘ Cancelled"),
        ("x", "Quick toggle Done ↔ Open"),
        ("s", "Open Status Picker menu (or click status icon)"),
        ("", ""),
        ("EDIT & BIND", ""),
        ("a / A / T", "Add sibling task / Add subtask / Add new chain"),
        ("e / E", "Rename inline / Edit title in $EDITOR"),
        ("n  /  o", "Edit Notes (Description) in $EDITOR / Ensure detail in Obsidian"),
        ("c", "Post comment inline"),
        ("p / m / w", "Bind Project / Bind Machine / Bind Working Directory"),
        ("d / D", "Soft-delete (mark Cancelled) / Hard-delete (with confirmation)"),
        ("", ""),
        ("AGENTS & COORDINATORS", ""),
        ("C", "Hand off task to a herdr-projects Coordinator (with note & preview)"),
        ("R", "Direct Dispatch into a herdr agent pane (with workspace & preview)"),
        ("J", "Jump / Focus linked Coordinator pane (or pick from delivery history)"),
    ];

    let lines: Vec<Line<'static>> = rows
        .into_iter()
        .map(|(k, desc)| {
            if desc.is_empty() && !k.is_empty() {
                Line::from(Span::styled(
                    k.to_string(),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if k.is_empty() {
                Line::from("")
            } else {
                Line::from(vec![
                    Span::styled(
                        format!("{k:<18}"),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(desc.to_string(), Style::default().add_modifier(Modifier::DIM)),
                ])
            }
        })
        .collect();

    f.render_widget(Paragraph::new(lines).block(block).scroll((scroll, 0)), rect);
}
