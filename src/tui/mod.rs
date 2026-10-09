//! Interactive roadmap tree for a herdr popup pane. Phase A: browse + set
//! marks. Phase B keys (Enter dispatch, c comments) are wired to the daemon.

use std::collections::HashSet;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Direction, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};

use crate::client::Client;
use crate::error::RoadResult;
use crate::model::{Mark, NodeKind, Tree};
use crate::paths::Paths;
use crate::protocol::{
    CommentReq, DispatchReq, NodeTarget, Outcome, Request, DoneReq, TreeSnapshot,
};

/// Flattened, selectable row.
#[derive(Clone)]
struct Row {
    chain: String,
    line: usize,
    depth: usize,
    id: Option<String>,
    kind: NodeKind,
    mark: Option<Mark>,
    text: String,
    is_chain: bool,
}

pub fn run(paths: &Paths) -> RoadResult<()> {
    let mut client = Client::connect(&paths.socket())?;
    let mut state = State {
        rows: Vec::new(),
        cursor: 0,
        collapsed: HashSet::new(),
        status: "roadboard — j/k move · Space/>/!/ ?/x/- set · e detail · Enter run · r refresh · q quit".to_string(),
        path: String::new(),
    };
    refresh(&mut client, &mut state)?;

    let mut terminal = ratatui::init();
    let result = loop_main(&mut terminal, &mut client, &mut state);
    ratatui::restore();
    result
}

struct State {
    rows: Vec<Row>,
    cursor: usize,
    /// Collapsed keys: "chain:line" of the collapsed node/chain.
    collapsed: HashSet<String>,
    status: String,
    path: String,
}

fn loop_main(terminal: &mut DefaultTerminal, client: &mut Client, st: &mut State) -> RoadResult<()> {
    loop {
        terminal.draw(|f| draw(f, st))?;
        if let Event::Key(key) = event::read()? {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('j') | KeyCode::Down => st.cursor = (st.cursor + 1).min(st.rows.len().saturating_sub(1)),
                KeyCode::Char('k') | KeyCode::Up => st.cursor = st.cursor.saturating_sub(1),
                KeyCode::Char('r') => {
                    refresh(client, st)?;
                    st.status = "refreshed".into();
                }
                KeyCode::Char('h') | KeyCode::Left => toggle(st, false),
                KeyCode::Char('l') | KeyCode::Right => toggle(st, true),
                KeyCode::Char('g') => st.cursor = 0,
                KeyCode::Char('G') => st.cursor = st.rows.len().saturating_sub(1),
                KeyCode::Char('e') => open_detail(client, st)?,
                KeyCode::Char('c') => show_comments(client, st)?,
                KeyCode::Enter => dispatch(client, st)?,
                KeyCode::Char(ch) => {
                    if let Some(mark) = Mark::from_key(ch) {
                        set_mark(client, st, mark)?;
                    }
                }
                _ => {}
            }
        }
    }
}

fn target_for(st: &State, row: &Row) -> NodeTarget {
    match &row.id {
        Some(id) => NodeTarget::Id(id.clone()),
        None => NodeTarget::Line { chain: row.chain.clone(), line: row.line },
    }
}

fn set_mark(client: &mut Client, st: &mut State, mark: Mark) -> RoadResult<()> {
    let Some(row) = st.rows.get(st.cursor).cloned() else { return Ok(()) };
    if !row.is_chain && row.kind == NodeKind::Task {
        let ch = mark.as_char().to_string();
        let resp = client.call(&Request::SetMark { target: target_for(st, &row), mark: ch, expected: None })?;
        st.status = format!("{} → {}", row.id.clone().unwrap_or_else(|| format!("{}:{}", row.chain, row.line)), resp);
        refresh(client, st)?;
    }
    Ok(())
}

fn open_detail(client: &mut Client, st: &mut State) -> RoadResult<()> {
    let Some(row) = st.rows.get(st.cursor).cloned() else { return Ok(()) };
    if row.is_chain {
        return Ok(());
    }
    let resp = client.call(&Request::OpenDetail { target: target_for(st, &row) })?;
    st.status = format!("detail: {resp}");
    refresh(client, st)?;
    Ok(())
}

fn dispatch(client: &mut Client, st: &mut State) -> RoadResult<()> {
    let Some(row) = st.rows.get(st.cursor).cloned() else { return Ok(()) };
    if row.is_chain || row.kind != NodeKind::Task {
        // Group/chain: toggle fold.
        toggle(st, !st.collapsed.contains(&key_of(&row)));
        return Ok(());
    }
    let id = row.id.clone().ok_or_else(|| crate::RoadError::Other("node has no id; set a mark first".into()))?;
    let resp = client.call(&Request::Dispatch(DispatchReq {
        id,
        stage: None,
        harness: None,
        cwd: None,
        resume: false,
    }))?;
    st.status = format!("dispatch: {resp}");
    Ok(())
}

fn show_comments(client: &mut Client, st: &mut State) -> RoadResult<()> {
    let Some(row) = st.rows.get(st.cursor).cloned() else { return Ok(()) };
    let Some(id) = row.id.clone() else {
        st.status = "no id yet".into();
        return Ok(());
    };
    let v = client.call(&Request::ListComments { id: id.clone() })?;
    let comments: Vec<crate::protocol::CommentDto> = serde_json::from_value(v).unwrap_or_default();
    st.status = if comments.is_empty() {
        format!("{id}: no comments")
    } else {
        format!("{id}: {} comment(s) — use `roadboard comments {id}`", comments.len())
    };
    Ok(())
}

fn key_of(r: &Row) -> String {
    format!("{}:{}", r.chain, r.line)
}

fn toggle(st: &mut State, expand: bool) {
    let Some(row) = st.rows.get(st.cursor).cloned() else { return };
    let k = key_of(&row);
    if expand {
        st.collapsed.remove(&k);
    } else {
        st.collapsed.insert(k);
    }
}

fn refresh(client: &mut Client, st: &mut State) -> RoadResult<()> {
    let v = client.call(&Request::GetTree)?;
    let snap: TreeSnapshot = serde_json::from_value(v)?;
    st.path = snap.path;
    let mut rows = Vec::new();
    for chain in &snap.tree.chains {
        let chain_row = Row {
            chain: chain.title.clone(),
            line: chain.line,
            depth: 0,
            id: None,
            kind: NodeKind::Group,
            mark: None,
            text: chain.title.clone(),
            is_chain: true,
        };
        let ckey = key_of(&chain_row);
        rows.push(chain_row);
        if !st.collapsed.contains(&ckey) {
            push_nodes(&mut rows, &chain.title, &chain.children, 1, &st.collapsed);
        }
    }
    st.rows = rows;
    if st.cursor >= st.rows.len() {
        st.cursor = st.rows.len().saturating_sub(1);
    }
    Ok(())
}

fn push_nodes(out: &mut Vec<Row>, chain: &str, nodes: &[crate::model::Node], depth: usize, collapsed: &HashSet<String>) {
    for n in nodes {
        let row = Row {
            chain: chain.into(),
            line: n.line,
            depth,
            id: n.id.as_ref().map(|i| i.0.clone()),
            kind: n.kind,
            mark: n.mark.clone(),
            text: n.text.clone(),
            is_chain: false,
        };
        let hidden = collapsed.contains(&key_of(&row));
        out.push(row);
        if !hidden {
            push_nodes(out, chain, &n.children, depth + 1, collapsed);
        }
    }
}

fn mark_style(m: &Mark) -> Style {
    match m {
        Mark::Open => Style::default().fg(Color::DarkGray),
        Mark::Ready => Style::default().fg(Color::Cyan),
        Mark::Started => Style::default().fg(Color::Yellow),
        Mark::Blocked => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        Mark::Review => Style::default().fg(Color::Magenta),
        Mark::Done => Style::default().fg(Color::Green).dim(),
        Mark::Cancelled => Style::default().fg(Color::DarkGray).dim(),
        Mark::Unknown(_) => Style::default().fg(Color::White),
    }
}

fn draw(f: &mut Frame, st: &State) {
    let area = f.area();
    let chunks = ratatui::layout::Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(area);

    let mut lines: Vec<Line> = Vec::new();
    for (i, r) in st.rows.iter().enumerate() {
        let indent = "  ".repeat(r.depth);
        let marker = if r.is_chain {
            Span::styled(format!("\u{25B8} {} ", r.text), Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD))
        } else if r.kind == NodeKind::Group {
            Span::styled(format!("{indent}\u{2022} {}", r.text), Style::default().fg(Color::White))
        } else {
            let m = r.mark.clone().unwrap_or(Mark::Open);
            let badge = if matches!(m, Mark::Unknown(_)) {
                format!("[{}]", m.as_char())
            } else {
                m.badge().to_string()
            };
            let id = r.id.as_deref().map(|i| format!(" {i} ")).unwrap_or_default();
            let fold = if !r.is_chain && has_children(st, r) { " \u{25BE}" } else { "" };
            Span::styled(format!("{indent}{badge}{id}{}{fold}", r.text), mark_style(&m))
        };
        let style = if i == st.cursor {
            Style::default().bg(Color::DarkGray).fg(Color::Black)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![marker]).style(style));
    }

    let body = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(format!(" roadboard — {} ", st.path)))
        .wrap(Wrap { trim: false })
        .scroll(((st.cursor as u16).saturating_sub(area.height.saturating_sub(4)), 0));
    f.render_widget(body, chunks[0]);

    let status = Paragraph::new(Line::from(Span::styled(&st.status, Style::default().fg(Color::Black).bg(Color::Cyan))));
    f.render_widget(status, chunks[1]);
}

fn has_children(_st: &State, r: &Row) -> bool {
    // Children visibility is reflected by following rows; a cheap depth check:
    // the next row (if any) with greater depth indicates children.
    let idx = _st.rows.iter().position(|x| x.chain == r.chain && x.line == r.line);
    match idx {
        Some(i) if i + 1 < _st.rows.len() => _st.rows[i + 1].depth > r.depth,
        _ => false,
    }
}

// Silence unused import in phase-A-only builds.
#[allow(unused_imports)]
use crossterm::event::KeyEventKind as _KeyEventKind;
#[allow(unused_imports)]
use crate::protocol::Outcome as _Outcome;
#[allow(unused_imports)]
use crate::protocol::DoneReq as _DoneReq;
#[allow(unused_imports)]
use crate::protocol::CommentReq as _CommentReq;
