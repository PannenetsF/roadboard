//! Interactive roadmap tree for a herdr popup pane.
//!
//! All tree→view shaping lives in pure functions ([`flatten`],
//! [`clamp_cursor`]) so it is unit-testable without a terminal; only [`run`]
//! touches crossterm/ratatui.

use std::collections::HashSet;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Direction};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::client::Client;
use crate::error::RoadResult;
use crate::model::{Mark, Node, NodeKind, Tree};
use crate::paths::Paths;
use crate::protocol::{DispatchReq, NodeTarget, Request, TreeSnapshot};

/// A flat, selectable row: a chain header, a group, or a task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub chain: String,
    pub line: usize,
    pub depth: usize,
    pub id: Option<String>,
    pub kind: NodeKind,
    pub mark: Option<Mark>,
    pub text: String,
    pub is_chain: bool,
}

/// Collapse/identity key for a row.
fn key_of(chain: &str, line: usize) -> String {
    format!("{chain}:{line}")
}

/// Project the tree into visible rows honoring the collapsed-set. A collapsed
/// key hides that row's subtree (but the row/header itself stays visible).
pub fn flatten(tree: &Tree, collapsed: &HashSet<String>) -> Vec<Row> {
    let mut rows = Vec::new();
    for chain in &tree.chains {
        rows.push(Row {
            chain: chain.title.clone(),
            line: chain.line,
            depth: 0,
            id: None,
            kind: NodeKind::Group,
            mark: None,
            text: chain.title.clone(),
            is_chain: true,
        });
        if !collapsed.contains(&key_of(&chain.title, chain.line)) {
            push_nodes(&mut rows, &chain.title, &chain.children, 1, collapsed);
        }
    }
    rows
}

fn push_nodes(out: &mut Vec<Row>, chain: &str, nodes: &[Node], depth: usize, collapsed: &HashSet<String>) {
    for n in nodes {
        let row = Row {
            chain: chain.to_string(),
            line: n.line,
            depth,
            id: n.id.as_ref().map(|i| i.0.clone()),
            kind: n.kind,
            mark: n.mark.clone(),
            text: n.text.clone(),
            is_chain: false,
        };
        out.push(row.clone());
        if !collapsed.contains(&key_of(chain, n.line)) {
            push_nodes(out, chain, &n.children, depth + 1, collapsed);
        }
    }
}

/// Keep the cursor inside the row range.
pub fn clamp_cursor(len: usize, cursor: usize) -> usize {
    cursor.min(len.saturating_sub(1))
}

/// Whether the row immediately following `idx` is nested under it (used to draw
/// a fold affordance).
pub fn has_following_child(rows: &[Row], idx: usize) -> bool {
    idx + 1 < rows.len() && rows[idx + 1].depth > rows[idx].depth
}

struct Ui {
    rows: Vec<Row>,
    cursor: usize,
    collapsed: HashSet<String>,
    status: String,
    path: String,
}

pub fn run(paths: &Paths) -> RoadResult<()> {
    let mut client = Client::connect(&paths.socket())?;
    let mut ui = Ui {
        rows: Vec::new(),
        cursor: 0,
        collapsed: HashSet::new(),
        status: "j/k move · h/l fold · Space > / ! ? x - set state · e detail · Enter run · r refresh · q quit"
            .to_string(),
        path: String::new(),
    };
    refresh(&mut client, &mut ui)?;

    let mut terminal = ratatui::init();
    // Always restore the terminal, even on error.
    let result = loop_main(&mut terminal, &mut client, &mut ui);
    ratatui::restore();
    result
}

fn loop_main(terminal: &mut ratatui::DefaultTerminal, client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    loop {
        terminal.draw(|f| draw(f, ui))?;
        let Event::Key(key) = event::read()? else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('j') | KeyCode::Down => ui.cursor = clamp_cursor(ui.rows.len(), ui.cursor + 1),
            KeyCode::Char('k') | KeyCode::Up => ui.cursor = ui.cursor.saturating_sub(1),
            KeyCode::Char('g') => ui.cursor = 0,
            KeyCode::Char('G') => ui.cursor = clamp_cursor(ui.rows.len(), usize::MAX),
            KeyCode::Char('r') => {
                refresh(client, ui)?;
                ui.status = "refreshed".into();
            }
            KeyCode::Char('h') | KeyCode::Left => {
                set_fold(ui, true);
                refresh(client, ui)?;
            }
            KeyCode::Char('l') | KeyCode::Right => {
                set_fold(ui, false);
                refresh(client, ui)?;
            }
            KeyCode::Char('e') => open_detail(client, ui)?,
            KeyCode::Char('c') => show_comments(client, ui)?,
            KeyCode::Enter => activate(client, ui)?,
            KeyCode::Char(ch) => {
                if let Some(mark) = Mark::from_key(ch) {
                    set_mark(client, ui, mark)?;
                }
            }
            _ => {}
        }
    }
}

fn set_fold(ui: &mut Ui, fold: bool) {
    let Some(row) = ui.rows.get(ui.cursor).cloned() else { return };
    let k = key_of(&row.chain, row.line);
    if fold {
        ui.collapsed.insert(k);
    } else {
        ui.collapsed.remove(&k);
    }
    // Rebuild visible rows for the same tree snapshot is not possible without
    // the tree; refresh pulls it and rebuilds consistently.
}

fn target_for(row: &Row) -> NodeTarget {
    match &row.id {
        Some(id) => NodeTarget::Id(id.clone()),
        None => NodeTarget::Line { chain: row.chain.clone(), line: row.line },
    }
}

fn refresh(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let snap: TreeSnapshot = serde_json::from_value(client.call(&Request::GetTree)?)?;
    ui.path = snap.path;
    ui.rows = flatten(&snap.tree, &ui.collapsed);
    ui.cursor = clamp_cursor(ui.rows.len(), ui.cursor);
    Ok(())
}

fn set_mark(client: &mut Client, ui: &mut Ui, mark: Mark) -> RoadResult<()> {
    let Some(row) = ui.rows.get(ui.cursor).cloned() else { return Ok(()) };
    if row.is_chain || row.kind != NodeKind::Task {
        return Ok(());
    }
    match client.call(&Request::SetMark { target: target_for(&row), mark: mark.as_char().to_string(), expected: None, run_id: None }) {
        Ok(v) => {
            let label = row.id.clone().unwrap_or_else(|| key_of(&row.chain, row.line));
            ui.status = format!("{label} → {v}");
            refresh(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn open_detail(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(row) = ui.rows.get(ui.cursor).cloned() else { return Ok(()) };
    if row.is_chain {
        return Ok(());
    }
    match client.call(&Request::OpenDetail { target: target_for(&row) }) {
        Ok(v) => {
            ui.status = format!("detail: {v}");
            refresh(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn show_comments(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(row) = ui.rows.get(ui.cursor).cloned() else { return Ok(()) };
    let Some(id) = row.id.clone() else {
        ui.status = "no id yet — set a state first".into();
        return Ok(());
    };
    match client.call(&Request::ListComments { id: id.clone() }) {
        Ok(v) => {
            let n = v.as_array().map(|a| a.len()).unwrap_or(0);
            ui.status = if n == 0 {
                format!("{id}: no comments")
            } else {
                format!("{id}: {n} comment(s) — `roadboard comments {id}`")
            };
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn activate(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(row) = ui.rows.get(ui.cursor).cloned() else { return Ok(()) };
    // Chain/group rows fold/unfold on Enter.
    if row.is_chain || row.kind == NodeKind::Group {
        let k = key_of(&row.chain, row.line);
        if ui.collapsed.remove(&k) {
            // was collapsed → now expanded
        } else {
            ui.collapsed.insert(k);
        }
        refresh(client, ui)?;
        return Ok(());
    }
    let Some(id) = row.id.clone() else {
        ui.status = "no id yet — set a state first to mint one".into();
        return Ok(());
    };
    match client.call(&Request::Dispatch(DispatchReq {
        id: id.clone(),
        stage: None,
        harness: None,
        cwd: None,
        resume: false,
        workspace: std::env::var("HERDR_WORKSPACE_ID").ok(),
    })) {
        Ok(v) => ui.status = format!("dispatch {id}: {v}"),
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn mark_style(m: &Mark) -> Style {
    match m {
        Mark::Open => Style::default().fg(Color::DarkGray),
        Mark::Ready => Style::default().fg(Color::Cyan),
        Mark::Started => Style::default().fg(Color::Yellow),
        Mark::Blocked => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        Mark::Review => Style::default().fg(Color::Magenta),
        Mark::Done => Style::default().fg(Color::Green).add_modifier(Modifier::DIM),
        Mark::Cancelled => Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
        Mark::Unknown(_) => Style::default().fg(Color::White),
    }
}

fn draw(f: &mut ratatui::Frame, ui: &Ui) {
    let area = f.area();
    let chunks = ratatui::layout::Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(area);

    let mut lines: Vec<Line> = Vec::new();
    for (i, r) in ui.rows.iter().enumerate() {
        let indent = "  ".repeat(r.depth);
        let span = if r.is_chain {
            Span::styled(format!("▸ {}", r.text), Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD))
        } else if r.kind == NodeKind::Group {
            let fold = if has_following_child(&ui.rows, i) { " ▾" } else { "" };
            Span::styled(format!("{indent}• {}{fold}", r.text), Style::default().fg(Color::White))
        } else {
            let m = r.mark.clone().unwrap_or(Mark::Open);
            let badge = if matches!(m, Mark::Unknown(_)) { format!("[{}]", m.as_char()) } else { m.badge().to_string() };
            let id = r.id.as_deref().map(|v| format!(" {v} ")).unwrap_or_default();
            let fold = if has_following_child(&ui.rows, i) { " ▾" } else { "" };
            Span::styled(format!("{indent}{badge}{id}{}{fold}", r.text), mark_style(&m))
        };
        let style = if i == ui.cursor {
            Style::default().bg(Color::DarkGray).fg(Color::Black)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![span]).style(style));
    }

    let body = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(format!(" roadboard — {} ", ui.path)))
        .wrap(Wrap { trim: false })
        .scroll(((ui.cursor as u16).saturating_sub(area.height.saturating_sub(4)), 0));
    f.render_widget(body, chunks[0]);

    let status = Paragraph::new(Line::from(Span::styled(
        &ui.status,
        Style::default().fg(Color::Black).bg(Color::Cyan),
    )));
    f.render_widget(status, chunks[1]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Chain, Node, NodeId};

    fn task(id: Option<&str>, line: usize, text: &str, mark: Mark, children: Vec<Node>) -> Node {
        Node {
            id: id.map(|s| NodeId(s.to_string())),
            kind: NodeKind::Task,
            line,
            indent: "\t".to_string(),
            text: text.to_string(),
            mark: Some(mark),
            children,
        }
    }

    fn group(line: usize, text: &str, children: Vec<Node>) -> Node {
        Node {
            id: None,
            kind: NodeKind::Group,
            line,
            indent: String::new(),
            text: text.to_string(),
            mark: None,
            children,
        }
    }

    fn sample() -> Tree {
        Tree {
            title: Some("T".into()),
            line_count: 6,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![
                    group(1, "grp", vec![task(Some("r1"), 2, "child", Mark::Started, vec![])]),
                    task(Some("r2"), 3, "solo", Mark::Open, vec![]),
                ],
            }],
        }
    }

    #[test]
    fn flatten_includes_header_and_all_nodes() {
        let rows = flatten(&sample(), &HashSet::new());
        let texts: Vec<_> = rows.iter().map(|r| (&r.text[..], r.depth, r.is_chain)).collect();
        assert!(rows[0].is_chain);
        assert!(texts.contains(&("grp", 1, false)));
        assert!(texts.contains(&("child", 2, false)));
        assert!(texts.contains(&("solo", 1, false)));
    }

    #[test]
    fn collapsing_group_hides_its_subtree() {
        let mut collapsed = HashSet::new();
        collapsed.insert("C:1".to_string()); // the group
        let rows = flatten(&sample(), &collapsed);
        assert!(rows.iter().any(|r| r.text == "grp")); // header stays
        assert!(!rows.iter().any(|r| r.text == "child")); // child hidden
        assert!(rows.iter().any(|r| r.text == "solo"));
    }

    #[test]
    fn collapsing_chain_hides_everything_under_it() {
        let mut collapsed = HashSet::new();
        collapsed.insert("C:0".to_string());
        let rows = flatten(&sample(), &collapsed);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_chain);
    }

    #[test]
    fn cursor_is_clamped_after_refresh() {
        assert_eq!(clamp_cursor(0, 5), 0);
        assert_eq!(clamp_cursor(3, 10), 2);
        assert_eq!(clamp_cursor(3, usize::MAX), 2);
    }

    #[test]
    fn empty_tree_renders_zero_rows_and_cursor_zero() {
        let rows = flatten(&Tree::default(), &HashSet::new());
        assert!(rows.is_empty());
        assert_eq!(clamp_cursor(rows.len(), 0), 0);
    }

    #[test]
    fn following_child_detected_by_depth() {
        let rows = flatten(&sample(), &HashSet::new());
        let grp = rows.iter().position(|r| r.text == "grp").unwrap();
        assert!(has_following_child(&rows, grp));
        let child = rows.iter().position(|r| r.text == "child").unwrap();
        assert!(!has_following_child(&rows, child));
    }
}
