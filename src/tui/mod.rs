//! Interactive roadmap tree for a herdr popup pane.
//!
//! All tree→view shaping lives in pure functions ([`flatten`],
//! [`clamp_cursor`]) so it is unit-testable without a terminal; only [`run`]
//! touches crossterm/ratatui.

use std::collections::{HashMap, HashSet};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::{Constraint, Direction};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use unicode_width::UnicodeWidthChar;

use crate::client::Client;
use crate::error::RoadResult;
use crate::model::{Mark, Node, NodeKind, Tree};
use crate::paths::Paths;
use crate::protocol::{CoordinatorHandoffDto, DispatchReq, NodeTarget, Request, TreeSnapshot};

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

/// Completion filter applied while projecting the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Filter {
    /// Every node.
    #[default]
    All,
    /// Hide finished work (done/cancelled tasks, and groups that contain none
    /// else).
    Active,
    /// Only finished work (done/cancelled), kept for review/cleanup.
    Done,
}

impl Filter {
    /// Cycle All → Active → Done → All.
    fn next(self) -> Filter {
        match self {
            Filter::All => Filter::Active,
            Filter::Active => Filter::Done,
            Filter::Done => Filter::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Filter::All => "all",
            Filter::Active => "active (hide done/cancelled)",
            Filter::Done => "done/cancelled only",
        }
    }

    /// Whether a task with this mark passes the filter.
    fn accepts(self, mark: Option<&Mark>) -> bool {
        let done = matches!(mark, Some(Mark::Done | Mark::Cancelled));
        match self {
            Filter::All => true,
            Filter::Active => !done,
            Filter::Done => done,
        }
    }
}

/// Whether a node subtree contains any task accepted by the filter. A group is
/// shown iff it frames at least one visible task; a task is visible iff it
/// itself matches (its children are re-evaluated on recursion).
fn subtree_has_visible(n: &Node, filter: Filter) -> bool {
    match n.kind {
        NodeKind::Task => filter.accepts(n.mark.as_ref()),
        NodeKind::Group => n.children.iter().any(|c| subtree_has_visible(c, filter)),
    }
}

/// Project the tree into visible rows honoring the collapsed-set and the
/// completion filter. A collapsed key hides that row's subtree (the row/header
/// itself stays); the filter drops non-matching tasks and any group/chain that
/// contains no matching task.
pub fn flatten(tree: &Tree, collapsed: &HashSet<String>, filter: Filter) -> Vec<Row> {
    let mut rows = Vec::new();
    for chain in &tree.chains {
        // A chain header survives only to frame a visible descendant.
        let any_visible = chain
            .children
            .iter()
            .any(|n| subtree_has_visible(n, filter));
        if !any_visible {
            continue;
        }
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
            push_nodes(
                &mut rows,
                &chain.title,
                &chain.children,
                1,
                collapsed,
                filter,
            );
        }
    }
    rows
}

fn push_nodes(
    out: &mut Vec<Row>,
    chain: &str,
    nodes: &[Node],
    depth: usize,
    collapsed: &HashSet<String>,
    filter: Filter,
) {
    for n in nodes {
        // Groups survive only to frame a visible descendant; tasks must match.
        let keep = match n.kind {
            NodeKind::Group => subtree_has_visible(n, filter),
            NodeKind::Task => filter.accepts(n.mark.as_ref()),
        };
        if !keep {
            continue;
        }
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
        out.push(row);
        if !collapsed.contains(&key_of(chain, n.line)) {
            push_nodes(out, chain, &n.children, depth + 1, collapsed, filter);
        }
    }
}

/// Keep the cursor inside the row range.
pub fn clamp_cursor(len: usize, cursor: usize) -> usize {
    cursor.min(len.saturating_sub(1))
}

/// Greedily wrap one already-formatted row into visual terminal lines of at
/// most `width` columns, honoring double-width CJK characters. The tree renders
/// these segments with Paragraph wrapping disabled, so the returned segment
/// count is exactly the number of visual lines Paragraph will show — which is
/// what its scroll offset counts.
pub fn wrap_visual(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut col = 0usize;
    for ch in s.chars() {
        if ch == '\n' {
            out.push(std::mem::take(&mut cur));
            col = 0;
            continue;
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + w > width {
            out.push(std::mem::take(&mut cur));
            col = 0;
        }
        cur.push(ch);
        col += w;
    }
    out.push(cur);
    out
}

/// Follow-cursor scroll (in visual lines). Returns the new top offset so that
/// the cursor row (whose first visual line is `tops[cursor]` and which occupies
/// `heights[cursor]` lines inside a viewport of `h`) stays visible, moving by
/// the minimum amount from `prev`.
pub fn follow_scroll(
    tops: &[usize],
    heights: &[usize],
    total: usize,
    cursor: usize,
    h: usize,
    prev: usize,
) -> usize {
    if tops.is_empty() || h == 0 {
        return 0;
    }
    let cursor = cursor.min(tops.len() - 1);
    let max_sc = total.saturating_sub(h);
    let mut sc = prev.min(max_sc);
    let top = tops[cursor];
    let bottom = top + heights[cursor].saturating_sub(1);
    if top < sc {
        sc = top;
    } else if bottom > sc + h - 1 {
        sc = bottom + 1 - h;
    }
    sc.min(max_sc)
}

/// Whether the row immediately following `idx` is nested under it (used to draw
/// a fold affordance).
pub fn has_following_child(rows: &[Row], idx: usize) -> bool {
    idx + 1 < rows.len() && rows[idx + 1].depth > rows[idx].depth
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum View {
    #[default]
    Tree,
    Detail,
    Comments,
    /// Pre-dispatch confirmation / binding gate.
    Confirm,
    /// Coordinator-handoff gate: pick a herdr-projects project, then send.
    Handoff,
    /// Picker for every coordinator that received one task.
    Coordinators,
    /// Read-only preview of the exact prompt about to be sent.
    Prompt,
    /// Key/concept help.
    Help,
}

/// Which action the Prompt view confirms: a road-rN agent dispatch, or a
/// handoff to a herdr-projects coordinator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Dispatch,
    Handoff,
}

#[derive(Clone, Debug, Default)]
struct CoordinatorJumpView {
    id: String,
    handoffs: Vec<CoordinatorHandoffDto>,
    cursor: usize,
    previous: View,
}

struct Ui {
    rows: Vec<Row>,
    cursor: usize,
    collapsed: HashSet<String>,
    /// Completion filter cycled with `f`.
    filter: Filter,
    status: String,
    path: String,
    view: View,
    /// Vertical scroll within Detail/Comments views.
    scroll: u16,
    /// Vertical scroll (in wrapped visual lines) within the Tree view;
    /// follow-cursor adjusted in [`draw_tree`].
    tree_scroll: u16,
    detail: DetailView,
    comments: Vec<CommentView>,
    /// All successful coordinator handoffs per node, newest first.
    coordinator_handoffs: HashMap<String, Vec<CoordinatorHandoffDto>>,
    /// Open historical-coordinator picker for one task.
    coordinator_jump: CoordinatorJumpView,
    /// When Some, the user is typing a comment; keystrokes append here.
    composing: Option<String>,
    /// When Some, the user is typing a new task title; the bool = as_child.
    adding: Option<(String, bool)>,
    /// When Some, the user is creating a new `## topic` chain.
    adding_chain: Option<ChainDraft>,
    renaming: Option<RenameDraft>,
    /// When Some, hard-delete confirmation pending for this node id.
    delete_confirm: Option<String>,
    /// Cold-start prompt: when Some(n), offer to assign ids to n id-less tasks.
    id_prompt: Option<usize>,
    /// Pre-dispatch confirmation state.
    confirm: ConfirmView,
    /// Coordinator-handoff gate state.
    handoff: HandoffView,
    /// What the Prompt view is currently confirming.
    preview_mode: PreviewMode,
    /// Exact-prompt preview reached from the gate.
    preview: PreviewView,
}

/// Two-phase input for creating a new `## topic` chain: title first, then the
/// chain's first task (a task-less chain stays hidden in the flattened tree).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ChainDraft {
    phase: ChainPhase,
    /// Confirmed topic title (set when leaving [`ChainPhase::Title`]).
    title: String,
    /// Current input-line buffer.
    buf: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChainPhase {
    Title,
    FirstTask,
}

#[derive(Clone, Debug)]
struct RenameDraft {
    request: Request,
    input: TitleInput,
}

/// Byte cursor always sits on a character boundary; terminal columns are
/// computed separately so moving through CJK text never corrupts UTF-8.
#[derive(Clone, Debug)]
struct TitleInput {
    text: String,
    cursor: usize,
}

impl TitleInput {
    fn new(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
        }
    }

    fn key(&mut self, key: KeyEvent) {
        let prev = |s: &str, at: usize| s[..at].char_indices().next_back().map_or(0, |(i, _)| i);
        let next = |s: &str, at: usize| s[at..].chars().next().map_or(at, |c| at + c.len_utf8());
        match key.code {
            KeyCode::Left => self.cursor = prev(&self.text, self.cursor),
            KeyCode::Right => self.cursor = next(&self.text, self.cursor),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace if self.cursor > 0 => {
                let start = prev(&self.text, self.cursor);
                self.text.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            KeyCode::Delete => {
                let end = next(&self.text, self.cursor);
                self.text.replace_range(self.cursor..end, "");
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(event::KeyModifiers::CONTROL | event::KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            _ => {}
        }
    }

    fn visible(&self, width: usize) -> (String, usize) {
        let width = width.max(1);
        let mut start = self.cursor;
        let mut column = 0;
        for (i, c) in self.text[..self.cursor].char_indices().rev() {
            let w = UnicodeWidthChar::width(c).unwrap_or(0);
            if column + w >= width {
                break;
            }
            start = i;
            column += w;
        }
        (wrap_visual(&self.text[start..], width)[0].clone(), column)
    }
}

#[derive(Default, Clone)]
struct ConfirmView {
    id: String,
    cwd: String,
    cwd_exists: bool,
    /// Whether cwd_exists was actually probed (false for an unreachable
    /// remote machine — rendered dim, not red).
    cwd_probed: bool,
    harness: String,
    timeout: u64,
    needs_binding: bool,
    /// Workspace pinned by the node/ancestor/chain binding (beats current).
    bound_workspace: String,
    /// The detail note currently has a non-empty `## Description` section.
    has_description: bool,
    /// The extracted description body, shown in the gate.
    description: String,
    /// One-shot operator note staged for the upcoming run.
    note: String,
    workspaces: Vec<WsItem>,
    /// Selected row in the open-workspaces list (for `b`/Enter bind).
    ws_cursor: usize,
    /// Effective machine selected in THIS gate (`m` cycles); None = local Mac.
    machine: Option<String>,
    /// Whether `machine` has been initialized from the bound node or an `m`
    /// press (so cycling back to Local is not re-adopted from the binding).
    machine_set: bool,
    /// Saved enabled remote machines the gate can cycle through.
    machines: Vec<MachineItem>,
    /// Reachability of the effective machine (local always true).
    machine_reachable: bool,
}

#[derive(Default, Clone, serde::Deserialize)]
struct WsItem {
    workspace_id: String,
    cwd: String,
    focused: bool,
    label: String,
    /// "" for local workspaces, machine label for remote ones.
    #[serde(default)]
    machine: String,
}

#[derive(Default, Clone, serde::Deserialize)]
struct MachineItem {
    label: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    enabled: bool,
}

/// Coordinator-handoff gate: pick a herdr-projects project, optionally add a
/// one-shot note, review the prompt, start a fresh coordinator in a new tab.
#[derive(Default, Clone)]
struct HandoffView {
    id: String,
    /// Active projects (from `herdr-projects list`).
    projects: Vec<ProjectItem>,
    /// Selected row in `projects`.
    cursor: usize,
    /// Slug preselected from the node's resolved `project:` binding.
    bound_project: String,
    machine: Option<String>,
    /// Saved enabled machines available for coordinator handoff. `None`
    /// represents the local Herdr instance.
    machines: Vec<MachineItem>,
    /// Persisted description, kept current after editing in either gate view.
    description: String,
    /// One-shot operator note for this handoff only.
    note: String,
    /// Non-empty when the plugin binary/list call failed (gate still opens so
    /// the error is visible; sending is then blocked).
    load_error: String,
}

#[derive(Default, Clone, serde::Deserialize)]
struct ProjectItem {
    slug: String,
    #[serde(default)]
    summary: String,
}

#[derive(Default, Clone)]
struct DetailView {
    id: String,
    path: String,
    exists: bool,
    content: String,
}

/// Read-only rendering of the exact prompt a dispatch would send.
#[derive(Default, Clone)]
struct PreviewView {
    id: String,
    prompt: String,
    system: String,
}

#[derive(Default, Clone, serde::Deserialize)]
struct CommentView {
    author: String,
    body: String,
    created_at: String,
}

pub fn run(paths: &Paths) -> RoadResult<()> {
    let mut client = Client::connect(&paths.socket())?;
    let mut ui = Ui {
        rows: Vec::new(),
        cursor: 0,
        collapsed: HashSet::new(),
        filter: Filter::All,
        // The static keymap lives in the persistent legend row; this status row
        // is ONLY for one-shot feedback and is empty when idle.
        status: String::new(),
        path: String::new(),
        view: View::Tree,
        scroll: 0,
        tree_scroll: 0,
        detail: DetailView::default(),
        comments: Vec::new(),
        coordinator_handoffs: HashMap::new(),
        coordinator_jump: CoordinatorJumpView::default(),
        composing: None,
        adding: None,
        adding_chain: None,
        renaming: None,
        delete_confirm: None,
        id_prompt: None,
        confirm: ConfirmView::default(),
        handoff: HandoffView::default(),
        preview_mode: PreviewMode::Dispatch,
        preview: PreviewView::default(),
    };
    refresh(&mut client, &mut ui)?;

    // Cold-start: if tasks lack ids, offer to assign them all now.
    let unid = ui
        .rows
        .iter()
        .filter(|r| r.kind == NodeKind::Task && r.id.is_none())
        .count();
    if unid > 0 {
        ui.id_prompt = Some(unid);
    }

    // Background event reader: a second socket connection receives broadcast
    // frames. Run updates also refresh handoffs saved independently of file edits.
    let (event_tx, event_rx) = std::sync::mpsc::channel::<String>();
    let sock = paths.socket();
    let _event_thread = std::thread::spawn(move || {
        if let Ok(mut ev_client) = Client::connect(&sock) {
            while let Ok(Some(line)) = ev_client.read_event() {
                if let Some(name) = refresh_event(&line)
                    && event_tx.send(name).is_err()
                {
                    break;
                }
            }
        }
    });

    let mut terminal = ratatui::init();

    // IMPORTANT: read crossterm on the MAIN thread. On macOS the tty input
    // source is tied to the thread that entered raw mode; reading from a worker
    // thread silently drops keys in real terminals (works in pty emulators).
    // The socket event thread above never touches the tty.
    let result = loop_main(&mut terminal, &mut client, &mut ui, &event_rx);
    ratatui::restore();
    result
}

/// Only actual broadcast event names trigger a snapshot refresh.
fn refresh_event(line: &str) -> Option<String> {
    let frame: crate::protocol::Frame = serde_json::from_str(line).ok()?;
    frame
        .event
        .filter(|name| matches!(name.as_str(), "tree_changed" | "run_update"))
}

fn refresh_pending(client: &mut Client, ui: &mut Ui, pending: &mut bool) {
    if *pending
        && ui.composing.is_none()
        && ui.adding.is_none()
        && ui.adding_chain.is_none()
        && ui.renaming.is_none()
        && ui.delete_confirm.is_none()
        && ui.id_prompt.is_none()
        && matches!(ui.view, View::Tree | View::Detail | View::Comments)
    {
        *pending = false;
        if refresh(client, ui).is_ok() && ui.status.is_empty() {
            // Keep explicit action feedback, especially partial handoff errors.
            ui.status = "updated from daemon".into();
        }
    }
}

fn loop_main(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    ui: &mut Ui,
    file_events: &std::sync::mpsc::Receiver<String>,
) -> RoadResult<()> {
    let debug_keys = std::env::var("ROADBOARD_DEBUG_KEYS").is_ok();
    let dlog = |msg: String| {
        if debug_keys {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/roadboard-keys.log")
            {
                let _ = writeln!(
                    f,
                    "{} {msg}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0)
                );
            }
        }
    };
    if debug_keys {
        dlog("loop start".into());
    }
    let mut pending_refresh = false;
    loop {
        terminal.draw(|f| draw(f, ui))?; // Block briefly for a key on the main thread; broadcast file events are
        // folded in between polls.
        if event::poll(std::time::Duration::from_millis(200))? {
            let mut should_quit = false;
            match event::read() {
                Ok(Event::Key(k)) => {
                    if debug_keys {
                        dlog(format!(
                            "KEY code={:?} kind={:?} mods={:?}",
                            k.code, k.kind, k.modifiers
                        ));
                    }
                    if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat {
                        should_quit = handle_key(terminal, client, ui, file_events, k)?;
                    }
                }
                Ok(other) => {
                    if debug_keys {
                        dlog(format!("OTHER EVENT {other:?}"));
                    }
                }
                Err(e) => {
                    if debug_keys {
                        dlog(format!("READ ERR {e}"));
                    }
                }
            }
            if should_quit {
                return Ok(());
            }
        }
        while let Ok(fe) = file_events.try_recv() {
            if matches!(fe.as_str(), "tree_changed" | "run_update") {
                pending_refresh = true;
            }
        }
        // Retain events while editing/in a gate; refresh when it is safe.
        refresh_pending(client, ui, &mut pending_refresh);
    }
}

/// Handle one key. Returns Ok(true) when the TUI should quit.
fn handle_key(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    ui: &mut Ui,
    _events: &std::sync::mpsc::Receiver<String>,
    key: crossterm::event::KeyEvent,
) -> RoadResult<bool> {
    if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
        return Ok(false);
    }

    // Cold-start id-assignment prompt (modal): strict y/n, anything else ignored.
    if let Some(n) = ui.id_prompt {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                ui.id_prompt = None;
                match client.call(&Request::EnsureAllIds) {
                    Ok(v) => {
                        let cnt = v["count"].as_u64().unwrap_or(0);
                        refresh(client, ui)?;
                        ui.status = format!("assigned ids to {cnt} tasks");
                    }
                    Err(e) => ui.status = format!("error: {e}"),
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                ui.id_prompt = None;
                ui.status = format!(
                    "skipped id assignment ({n} tasks unnumbered); use state keys or add to mint per task"
                );
            }
            // q/Esc quits the whole TUI (always-available escape); other keys
            // are ignored so a stray keypress can't accidentally skip.
            KeyCode::Char('q') | KeyCode::Esc => {
                return Ok(true);
            }
            _ => {}
        }
        return Ok(false);
    }

    // New-task title composition: Enter creates, Esc cancels.
    if let Some((buf, as_child)) = ui.adding.clone() {
        let mut buf = buf;
        match key.code {
            KeyCode::Esc => {
                ui.adding = None;
                ui.status = "add task cancelled".into();
            }
            KeyCode::Enter => {
                let title = buf.trim().to_string();
                ui.adding = None;
                if !title.is_empty() {
                    submit_add_task(client, ui, title, as_child)?;
                }
            }
            KeyCode::Backspace => {
                buf.pop();
                ui.adding = Some((buf, as_child));
            }
            KeyCode::Char(c) => {
                buf.push(c);
                ui.adding = Some((buf, as_child));
            }
            _ => {}
        }
        return Ok(false);
    }

    // New-topic composition: title -> first task; the request is sent only on
    // the final Enter, so Esc at either phase leaves the roadmap untouched.
    if let Some(draft) = ui.adding_chain.clone() {
        let mut draft = draft;
        match key.code {
            KeyCode::Esc => {
                ui.adding_chain = None;
                ui.status = "new topic cancelled".into();
            }
            KeyCode::Enter => match draft.phase {
                ChainPhase::Title => {
                    let title = draft.buf.trim().to_string();
                    if title.is_empty() {
                        ui.status = "topic title is empty — type a title, Esc cancels".into();
                    } else {
                        draft.title = title;
                        draft.buf.clear();
                        draft.phase = ChainPhase::FirstTask;
                        ui.adding_chain = Some(draft);
                        ui.status =
                            "first task under the topic — type it, Enter creates, Esc cancels"
                                .into();
                    }
                }
                ChainPhase::FirstTask => {
                    let task = draft.buf.trim().to_string();
                    if task.is_empty() {
                        ui.status =
                            "first task is required (empty topics stay hidden) — Esc cancels"
                                .into();
                    } else {
                        let title = draft.title.clone();
                        ui.adding_chain = None;
                        submit_add_chain(client, ui, title, task)?;
                    }
                }
            },
            KeyCode::Backspace => {
                draft.buf.pop();
                ui.adding_chain = Some(draft);
            }
            KeyCode::Char(c) => {
                draft.buf.push(c);
                ui.adding_chain = Some(draft);
            }
            _ => {}
        }
        return Ok(false);
    }

    // Rename captures navigation keys instead of moving the selected tree row.
    if let Some(mut draft) = ui.renaming.take() {
        match key.code {
            KeyCode::Esc => {
                ui.status = "rename cancelled".into();
            }
            KeyCode::Enter => {
                let text = draft.input.text.clone();
                if !save_title(client, ui, &mut draft, &text)? {
                    ui.renaming = Some(draft);
                }
            }
            _ => {
                draft.input.key(key);
                ui.renaming = Some(draft);
            }
        }
        return Ok(false);
    }

    // Hard-delete confirmation: y/Y confirms, anything else cancels.
    if let Some(did) = ui.delete_confirm.clone() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                ui.delete_confirm = None;
                match client.call(&Request::DeleteTask {
                    id: did.clone(),
                    hard: true,
                }) {
                    Ok(v) => {
                        ui.status = format!(
                            "hard-deleted {} ({} lines)",
                            did,
                            v["removed_lines"].as_u64().unwrap_or(0)
                        );
                        // Fold keys are chain:line and shift after a removal;
                        // reset them to avoid stale folds pointing at rows.
                        ui.collapsed.clear();
                        refresh(client, ui)?;
                    }
                    Err(e) => ui.status = format!("error: {e}"),
                }
            }
            _ => {
                ui.delete_confirm = None;
                ui.status = "hard delete cancelled".into();
            }
        }
        return Ok(false);
    }

    // Comment composition captures text keys; Enter/Esc close it.
    if let Some(buf) = ui.composing.as_mut() {
        match key.code {
            KeyCode::Esc => {
                ui.composing = None;
                ui.status = "comment cancelled".into();
            }
            KeyCode::Enter => {
                let body = buf.trim().to_string();
                let id = ui.detail.id.clone();
                ui.composing = None;
                if !body.is_empty() {
                    submit_comment(client, ui, &id, body)?;
                }
            }
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c) => buf.push(c),
            _ => {}
        }
        return Ok(false);
    }

    // Historical coordinator picker has its own keys.
    if ui.view == View::Coordinators {
        return handle_coordinator_jump_key(client, ui, key);
    }

    // Coordinator-handoff gate has its own keys.
    if ui.view == View::Handoff {
        return handle_handoff_key(terminal, client, ui, key);
    }

    // Confirm gate has its own keys.
    if ui.view == View::Confirm {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
                ui.view = View::Tree;
                ui.status.clear();
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !ui.confirm.workspaces.is_empty() {
                    ui.confirm.ws_cursor =
                        clamp_cursor(ui.confirm.workspaces.len(), ui.confirm.ws_cursor + 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                ui.confirm.ws_cursor = ui.confirm.ws_cursor.saturating_sub(1);
            }
            KeyCode::Char('r') => load_confirm(client, ui)?,
            KeyCode::Char('e') => {
                // Open the detail note to hand-write a binding, then refresh.
                let id = ui.confirm.id.clone();
                let _ = client.call(&Request::OpenDetail {
                    target: NodeTarget::Id(id),
                });
                ui.status =
                    "detail note ensured in Obsidian; add a cwd: line, then r to reload".into();
            }
            KeyCode::Char('b') => bind_selected_workspace(client, ui)?,
            KeyCode::Char('m') => cycle_gate_machine(client, ui)?,
            KeyCode::Char('w') if ui.confirm.machine.is_some() => {
                ui.status =
                    "workspace pins are local-only; remote dispatch matches by remote cwd".into();
            }
            KeyCode::Char('w') => {
                // Pin the selected open workspace (beats the current space).
                if let Some(w) = ui.confirm.workspaces.get(ui.confirm.ws_cursor).cloned() {
                    let id = ui.confirm.id.clone();
                    match client.call(&Request::BindWorkspace {
                        id,
                        workspace: w.workspace_id.clone(),
                    }) {
                        Ok(_) => {
                            ui.status =
                                format!("pinned workspace {} for this node", w.workspace_id);
                            load_confirm(client, ui)?;
                        }
                        Err(e) => ui.status = format!("error: {e}"),
                    }
                }
            }
            KeyCode::Char('a') => edit_gate_text(terminal, client, ui, false)?,
            KeyCode::Char('i') => edit_gate_text(terminal, client, ui, true)?,
            KeyCode::Enter if ui.confirm.needs_binding => {
                bind_selected_workspace(client, ui)?;
            }
            KeyCode::Char('p') => load_preview(client, ui)?,
            KeyCode::Enter | KeyCode::Char('y') => {
                // Default final step: show the exact prompt; dispatch is a
                // deliberate second confirmation ON the preview.
                load_preview(client, ui)?;
            }
            _ => {}
        }
        return Ok(false);
    }

    // Help: any key returns to the tree.
    if ui.view == View::Help {
        ui.view = View::Tree;
        return Ok(false);
    }
    // Prompt preview is the final confirmation: review the exact prompt here,
    // then y/Enter actually dispatches (or hands off to a coordinator).
    // q/Esc/h returns to the originating gate; i edits the one-shot note in
    // place; a edits the description.
    if ui.view == View::Prompt {
        let mode = ui.preview_mode;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
                ui.view = match mode {
                    PreviewMode::Dispatch => View::Confirm,
                    PreviewMode::Handoff => View::Handoff,
                };
                ui.status.clear();
            }
            KeyCode::Char('j') | KeyCode::Down => ui.scroll = ui.scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => ui.scroll = ui.scroll.saturating_sub(1),
            KeyCode::Char('r') | KeyCode::Char('l') | KeyCode::Right => match mode {
                PreviewMode::Dispatch => load_preview(client, ui)?,
                PreviewMode::Handoff => {
                    load_handoff_preview(client, ui, Some(&ui.handoff.bound_project.clone()))?
                }
            },
            KeyCode::Char('i') => edit_gate_text(terminal, client, ui, true)?,
            KeyCode::Char('a') => edit_gate_text(terminal, client, ui, false)?,
            KeyCode::Enter | KeyCode::Char('y') => match mode {
                PreviewMode::Dispatch => do_dispatch(client, ui)?,
                PreviewMode::Handoff => do_handoff(client, ui)?,
            },
            _ => {}
        }
        return Ok(false);
    }

    // Sub-view keymap: q/Esc/h returns to tree; j/k scroll; r reloads.
    if ui.view != View::Tree {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
                ui.view = View::Tree;
                ui.status.clear();
            }
            KeyCode::Char('j') | KeyCode::Down => ui.scroll = ui.scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => ui.scroll = ui.scroll.saturating_sub(1),
            KeyCode::Char('r') | KeyCode::Char('l') | KeyCode::Right => {
                refresh(client, ui)?;
                match ui.view {
                    View::Detail => load_detail(client, ui)?,
                    View::Comments => load_comments(client, ui)?,
                    // Handoff has its own key handler earlier; reaching here is impossible.
                    View::Confirm
                    | View::Coordinators
                    | View::Handoff
                    | View::Help
                    | View::Tree
                    | View::Prompt => {}
                }
            }
            KeyCode::Char('J') => focus_coordinator(client, ui)?,
            KeyCode::Char('c') if ui.view == View::Comments => begin_compose(ui),
            _ => {}
        }
        return Ok(false);
    }

    match key.code {
        KeyCode::Char('q') => return Ok(true),
        KeyCode::Char('j') | KeyCode::Down => {
            ui.cursor = clamp_cursor(ui.rows.len(), ui.cursor + 1)
        }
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
        KeyCode::Char('o') => open_detail(client, ui)?,
        KeyCode::Char('e') => start_rename(ui),
        KeyCode::Char('E') => edit_title(terminal, client, ui)?,
        KeyCode::Char('d') => soft_delete_selected(client, ui)?,
        KeyCode::Char('D') => start_hard_delete(ui),
        KeyCode::Char('c') => show_comments(client, ui)?,
        KeyCode::Char('a') => start_add(ui, false),
        KeyCode::Char('A') => start_add(ui, true),
        KeyCode::Char('T') => start_add_chain(ui),
        KeyCode::Char('f') => {
            ui.filter = ui.filter.next();
            ui.collapsed.clear();
            refresh(client, ui)?;
            ui.status = format!("filter (f): {}", ui.filter.label());
        }
        KeyCode::Char('?') => {
            ui.view = View::Help;
            ui.scroll = 0;
        }
        KeyCode::Enter => activate(client, ui, false)?,
        KeyCode::Char('R') => activate(client, ui, true)?,
        KeyCode::Char('C') => open_handoff(client, ui)?,
        KeyCode::Char('J') => focus_coordinator(client, ui)?,
        KeyCode::Char(ch) => {
            if let Some(mark) = Mark::from_key(ch) {
                set_mark(client, ui, mark)?;
            }
        }
        _ => {}
    }

    Ok(false)
}

fn begin_compose(ui: &mut Ui) {
    ui.composing = Some(String::new());
    ui.status.clear();
}

/// Begin adding a task relative to the selected row. Sibling tasks can be added
/// under a chain/group too; a child requires a node with an id (any node — ids
/// are minted on first state action, so prompt to mark first when missing).
fn start_add(ui: &mut Ui, as_child: bool) {
    let Some(row) = selected_row(ui).cloned() else {
        return;
    };
    if as_child && row.id.is_none() {
        ui.status = "select a node with an id (or press a state key first) to add a child".into();
        return;
    }
    ui.adding = Some((String::new(), as_child));
    ui.status = if as_child {
        "new child task — type title, Enter to add, Esc cancel".into()
    } else {
        "new task — type title, Enter to add, Esc cancel".into()
    };
}

/// Begin renaming the selected node: input pre-filled with its current text.
fn start_rename(ui: &mut Ui) {
    let Some(row) = selected_row(ui).cloned() else {
        return;
    };
    let request = if row.is_chain || row.kind == NodeKind::Group {
        Request::RenameTitle {
            chain: row.chain,
            line: row.line,
            expected: row.text.clone(),
            text: String::new(),
        }
    } else if let Some(id) = row.id {
        Request::RenameTask {
            id,
            text: String::new(),
        }
    } else {
        ui.status = "no id; press a state key first, then edit".into();
        return;
    };
    ui.renaming = Some(RenameDraft {
        request,
        input: TitleInput::new(row.text),
    });
    ui.status = "edit title — Left/Right move, Home/End, Delete, Enter save, Esc cancel".into();
}

fn save_title(
    client: &mut Client,
    ui: &mut Ui,
    draft: &mut RenameDraft,
    text: &str,
) -> RoadResult<bool> {
    let text = text.trim();
    if text.is_empty() || text.contains(['\n', '\r']) {
        ui.status = "title must be one non-empty line; edit not saved".into();
        return Ok(false);
    }
    match &mut draft.request {
        Request::RenameTask { text: value, .. } | Request::RenameTitle { text: value, .. } => {
            *value = text.into()
        }
        _ => unreachable!(),
    }
    match client.call(&draft.request) {
        Ok(_) => {
            ui.collapsed.clear();
            refresh(client, ui)?;
            ui.status = "title saved".into();
            Ok(true)
        }
        Err(e) => {
            ui.status = format!("error: {e}");
            Ok(false)
        }
    }
}

fn edit_title(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    ui: &mut Ui,
) -> RoadResult<()> {
    start_rename(ui);
    let Some(mut rename) = ui.renaming.take() else {
        return Ok(());
    };
    let draft = match crate::editor::Draft::new(&rename.input.text) {
        Ok(draft) => draft,
        Err(e) => {
            ui.status = format!("editor: {e}");
            return Ok(());
        }
    };
    ratatui::restore();
    let edited = draft.edit();
    *terminal = ratatui::init();
    match edited {
        Ok(Some(text)) => {
            if !save_title(client, ui, &mut rename, &text)? {
                rename.input = TitleInput::new(text.trim().replace(['\n', '\r'], " "));
                ui.renaming = Some(rename);
            }
        }
        Ok(None) => ui.status = "edit cancelled or unchanged".into(),
        Err(e) => ui.status = format!("editor: {e}"),
    }
    Ok(())
}

/// Soft delete: mark the node [-] cancelled (recoverable).
fn soft_delete_selected(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(row) = selected_row(ui).cloned() else {
        return Ok(());
    };
    let Some(id) = row.id.clone() else {
        ui.status = "no id; press a state key first, then delete".into();
        return Ok(());
    };
    match client.call(&Request::DeleteTask {
        id: id.clone(),
        hard: false,
    }) {
        Ok(_) => {
            ui.status = format!("cancelled {id} (press x/- again or edit to restore)");
            refresh(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

/// Ask for y confirmation before a hard (subtree-removing) delete.
fn start_hard_delete(ui: &mut Ui) {
    let Some(row) = selected_row(ui).cloned() else {
        return;
    };
    let Some(id) = row.id.clone() else {
        ui.status = "no id; press a state key first, then delete".into();
        return;
    };
    ui.delete_confirm = Some(id.clone());
    ui.status =
        format!("HARD delete {id} and its children? press y to confirm, any other key cancels");
}

fn submit_add_task(
    client: &mut Client,
    ui: &mut Ui,
    title: String,
    as_child: bool,
) -> RoadResult<()> {
    // Sibling under a chain/group with no id: not supported yet (groups are
    // usually id-less); require an id-bearing target for both forms.
    let Some(row) = selected_row(ui).cloned() else {
        return Ok(());
    };
    let Some(target_id) = row.id.clone() else {
        ui.status = "target has no id; press a state key first, then add".into();
        return Ok(());
    };
    match client.call(&Request::AddTask {
        target_id,
        text: title.clone(),
        as_child,
    }) {
        Ok(v) => {
            ui.status = format!(
                "added {} ({} child)",
                v["id"].as_str().unwrap_or("?"),
                if as_child { "as" } else { "sibling, not" }
            );
            refresh(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

/// Begin creating a new `## topic` chain (appended at the end of the roadmap).
/// Works from any row; the new topic always lands last.
fn start_add_chain(ui: &mut Ui) {
    ui.adding_chain = Some(ChainDraft {
        phase: ChainPhase::Title,
        title: String::new(),
        buf: String::new(),
    });
    ui.status = "new topic — type the ## heading title, Enter continues, Esc cancels".into();
}

/// Send the AddChain request, then move the cursor onto the new first task.
fn submit_add_chain(
    client: &mut Client,
    ui: &mut Ui,
    title: String,
    first_task: String,
) -> RoadResult<()> {
    match client.call(&Request::AddChain {
        title: title.clone(),
        first_task: Some(first_task.clone()),
    }) {
        Ok(v) => {
            let new_id = v["id"].as_str().map(str::to_string);
            refresh(client, ui)?;
            if let Some(id) = &new_id {
                if let Some(idx) = ui
                    .rows
                    .iter()
                    .position(|r| r.id.as_deref() == Some(id.as_str()))
                {
                    ui.cursor = idx;
                }
            } else if let Some(idx) = ui.rows.iter().rposition(|r| r.is_chain && r.text == title) {
                ui.cursor = idx;
            }
            match new_id {
                Some(id) => ui.status = format!("added topic {title:?} with first task {id}"),
                None => ui.status = format!("added topic {title:?} (no tasks; hidden in tree)"),
            }
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn selected_row(ui: &Ui) -> Option<&Row> {
    ui.rows.get(ui.cursor)
}

fn set_fold(ui: &mut Ui, fold: bool) {
    let Some(row) = ui.rows.get(ui.cursor).cloned() else {
        return;
    };
    let k = key_of(&row.chain, row.line);
    if fold {
        ui.collapsed.insert(k);
    } else {
        ui.collapsed.remove(&k);
    }
}

fn target_for(row: &Row) -> NodeTarget {
    match &row.id {
        Some(id) => NodeTarget::Id(id.clone()),
        None => NodeTarget::Line {
            chain: row.chain.clone(),
            line: row.line,
        },
    }
}

fn refresh(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let value = client.call(&Request::GetTree)?;
    // This additive metadata is separate from the frozen TreeSnapshot shape.
    // An older daemon omitting it simply has no saved jump affordances.
    let handoffs: Vec<CoordinatorHandoffDto> = match value.get("coordinator_handoffs") {
        Some(v) => serde_json::from_value(v.clone())?,
        None => Vec::new(),
    };
    let snap: TreeSnapshot = serde_json::from_value(value)?;
    ui.path = snap.path;
    ui.rows = flatten(&snap.tree, &ui.collapsed, ui.filter);
    ui.cursor = clamp_cursor(ui.rows.len(), ui.cursor);
    let mut groups: HashMap<String, Vec<CoordinatorHandoffDto>> = HashMap::new();
    for handoff in handoffs {
        groups
            .entry(handoff.node_id.clone())
            .or_default()
            .push(handoff);
    }
    ui.coordinator_handoffs = groups;
    Ok(())
}

fn coordinator_label(h: &CoordinatorHandoffDto) -> String {
    format!(
        "{} {} @{}",
        h.project,
        h.pane_id,
        h.machine.as_deref().unwrap_or("local")
    )
}

fn latest_coordinator<'a>(
    handoffs: &'a HashMap<String, Vec<CoordinatorHandoffDto>>,
    id: &str,
) -> Option<&'a CoordinatorHandoffDto> {
    handoffs.get(id).and_then(|items| items.first())
}

fn coordinator_count_label(handoffs: &[CoordinatorHandoffDto], label: String) -> String {
    if handoffs.len() > 1 {
        format!("{label} · {} history", handoffs.len())
    } else {
        label
    }
}

/// Jump only on an explicit keypress. The daemon resolves the stored handoff,
/// not today's project/machine binding, and verifies that exact pane/session.
fn focus_coordinator(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let id = match ui.view {
        View::Tree => selected_row(ui)
            .filter(|r| !r.is_chain && r.kind == NodeKind::Task)
            .and_then(|r| r.id.clone()),
        View::Detail | View::Comments => (!ui.detail.id.is_empty()).then(|| ui.detail.id.clone()),
        _ => return Ok(()),
    };
    let Some(id) = id else {
        ui.status = "select a handed-off task to jump to its coordinator".into();
        return Ok(());
    };
    let handoffs = client
        .call(&Request::ListCoordinatorHandoffs { id: id.clone() })
        .and_then(|v| serde_json::from_value::<Vec<CoordinatorHandoffDto>>(v).map_err(Into::into));
    let handoffs = match handoffs {
        Ok(handoffs) => handoffs,
        Err(e) => {
            ui.status = format!("error: {e}");
            return Ok(());
        }
    };
    ui.coordinator_handoffs.insert(id.clone(), handoffs.clone());
    match handoffs.len() {
        0 => ui.status = format!("no saved coordinator handoff for {id}"),
        1 => focus_specific_coordinator(client, ui, &id, &handoffs[0])?,
        _ => {
            ui.coordinator_jump = CoordinatorJumpView {
                id,
                handoffs,
                cursor: 0,
                previous: ui.view,
            };
            ui.view = View::Coordinators;
            ui.status.clear();
        }
    }
    Ok(())
}

fn focus_specific_coordinator(
    client: &mut Client,
    ui: &mut Ui,
    id: &str,
    handoff: &CoordinatorHandoffDto,
) -> RoadResult<()> {
    let result = client
        .call(&Request::FocusCoordinator {
            id: id.to_string(),
            handoff_id: Some(handoff.id),
        })
        .and_then(|v| serde_json::from_value::<CoordinatorHandoffDto>(v).map_err(Into::into));
    match result {
        Ok(h) => {
            ui.status = format!("focused coordinator for {id}: {}", coordinator_label(&h));
            if let Some(items) = ui.coordinator_handoffs.get_mut(id)
                && let Some(slot) = items.iter_mut().find(|item| item.id == h.id)
            {
                *slot = h;
            }
        }
        // Missing/stale/offline is feedback, never permission to create/resend.
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn handle_coordinator_jump_key(
    client: &mut Client,
    ui: &mut Ui,
    key: KeyEvent,
) -> RoadResult<bool> {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
            ui.view = ui.coordinator_jump.previous;
            ui.coordinator_jump = CoordinatorJumpView::default();
        }
        KeyCode::Char('j') | KeyCode::Down => {
            ui.coordinator_jump.cursor = clamp_cursor(
                ui.coordinator_jump.handoffs.len(),
                ui.coordinator_jump.cursor + 1,
            );
        }
        KeyCode::Char('k') | KeyCode::Up => {
            ui.coordinator_jump.cursor = ui.coordinator_jump.cursor.saturating_sub(1);
        }
        KeyCode::Enter | KeyCode::Char('y') => {
            let Some(handoff) = ui
                .coordinator_jump
                .handoffs
                .get(ui.coordinator_jump.cursor)
                .cloned()
            else {
                return Ok(false);
            };
            let id = ui.coordinator_jump.id.clone();
            let previous = ui.coordinator_jump.previous;
            focus_specific_coordinator(client, ui, &id, &handoff)?;
            ui.view = previous;
            ui.coordinator_jump = CoordinatorJumpView::default();
        }
        _ => {}
    }
    Ok(false)
}

fn state_name(m: &Mark) -> &'static str {
    match m {
        Mark::Open => "open [ ]",
        Mark::Ready => "ready [>]",
        Mark::Started => "started [/]",
        Mark::Blocked => "blocked [!]",
        Mark::Review => "review [?]",
        Mark::Done => "done [x]",
        Mark::Cancelled => "cancelled [-]",
        Mark::Unknown(_) => "unknown",
    }
}

fn set_mark(client: &mut Client, ui: &mut Ui, mark: Mark) -> RoadResult<()> {
    let Some(row) = ui.rows.get(ui.cursor).cloned() else {
        return Ok(());
    };
    if row.is_chain || row.kind != NodeKind::Task {
        return Ok(());
    }
    let label = state_name(&mark);
    match client.call(&Request::SetMark {
        target: target_for(&row),
        mark: mark.as_char().to_string(),
        expected: None,
        run_id: None,
    }) {
        Ok(_) => {
            let id = row
                .id
                .clone()
                .unwrap_or_else(|| key_of(&row.chain, row.line));
            ui.status = format!("{id} → {label}");
            refresh(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn open_detail(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(row) = selected_row(ui).cloned() else {
        return Ok(());
    };
    if row.is_chain {
        return Ok(());
    }
    match client.call(&Request::OpenDetail {
        target: target_for(&row),
    }) {
        Ok(v) => {
            let path = v["path"].as_str().unwrap_or("").to_string();
            // A lazy id may have just been minted; refresh then find it.
            refresh(client, ui)?;
            let id = ui
                .rows
                .iter()
                .find(|r| r.chain == row.chain && r.line == row.line)
                .and_then(|r| r.id.clone())
                .or(row.id)
                .unwrap_or_default();
            ui.detail = DetailView {
                id: id.clone(),
                path,
                exists: true,
                content: String::new(),
            };
            ui.view = View::Detail;
            ui.scroll = 0;
            load_detail(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn load_detail(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    if ui.detail.id.is_empty() {
        return Ok(());
    }
    match client.call(&Request::GetDetail {
        id: ui.detail.id.clone(),
    }) {
        Ok(v) => {
            ui.detail.exists = v["exists"].as_bool().unwrap_or(false);
            ui.detail.content = v["content"].as_str().unwrap_or("").to_string();
            // Prefer the absolute path so the view shows the real on-disk
            // location; fall back to the vault-relative one.
            if let Some(p) = v["abs_path"].as_str() {
                ui.detail.path = p.to_string();
            } else if let Some(p) = v["path"].as_str() {
                ui.detail.path = p.to_string();
            }
            ui.status = format!("detail {}", ui.detail.id);
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn show_comments(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(row) = selected_row(ui).cloned() else {
        return Ok(());
    };
    let Some(id) = row.id.clone() else {
        ui.status = "no id yet — press a state key (Space > / ! ? x -) to mint one".into();
        return Ok(());
    };
    ui.detail.id = id.clone();
    ui.view = View::Comments;
    ui.scroll = 0;
    load_comments(client, ui)?;
    Ok(())
}

fn load_comments(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let id = ui.detail.id.clone();
    match client.call(&Request::ListComments { id: id.clone() }) {
        Ok(v) => {
            ui.comments = serde_json::from_value(v).unwrap_or_default();
            let n = ui.comments.len();
            ui.status = format!("{id}: {n} comment(s)");
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn submit_comment(client: &mut Client, ui: &mut Ui, id: &str, body: String) -> RoadResult<()> {
    let req = crate::protocol::CommentReq {
        run_id: None,
        node_id: Some(id.to_string()),
        body,
    };
    match client.call(&Request::Comment(req)) {
        Ok(_) => {
            ui.status = format!("comment added to {id}");
            load_comments(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

fn activate(client: &mut Client, ui: &mut Ui, direct: bool) -> RoadResult<()> {
    let Some(row) = selected_row(ui).cloned() else {
        return Ok(());
    };
    if row.is_chain || row.kind == NodeKind::Group {
        let k = key_of(&row.chain, row.line);
        if ui.collapsed.remove(&k) {
            // expanded
        } else {
            ui.collapsed.insert(k);
        }
        refresh(client, ui)?;
        return Ok(());
    }
    if !direct {
        return open_handoff(client, ui);
    }
    let Some(id) = row.id.clone() else {
        ui.status = "no id yet — set a state first to mint one".into();
        return Ok(());
    };
    // R opens the explicit workspace confirmation/binding gate.
    ui.confirm = ConfirmView {
        id,
        ..Default::default()
    };
    ui.view = View::Confirm;
    ui.scroll = 0;
    load_confirm(client, ui)
}

/// Populate the pre-dispatch gate from ResolveBinding. The gate's selected
/// `machine` (cycled with `m`) is sent as an AS-IF preview override.
fn load_confirm(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let id = ui.confirm.id.clone();
    // Explicit-Local preview is sent as the empty-string sentinel once the
    // operator has cycled machines at least once (machine_set).
    let machine_override = if ui.confirm.machine_set {
        Some(ui.confirm.machine.clone().unwrap_or_default())
    } else {
        None
    };
    // Fetch the catalog once per gate session so `m` can cycle it.
    if ui.confirm.machines.is_empty()
        && let Ok(s) = client.call(&Request::RemoteStatus)
    {
        ui.confirm.machines = serde_json::from_value(s["machines"].clone()).unwrap_or_default();
    }
    match client.call(&Request::ResolveBinding {
        id: id.clone(),
        machine: machine_override,
    }) {
        Ok(v) => {
            // First load adopts the node's actually-bound machine; later
            // reloads keep whatever the operator cycled to (Local included).
            if !ui.confirm.machine_set {
                ui.confirm.machine = v["machine"].as_str().map(str::to_string);
                ui.confirm.machine_set = true;
            }
            ui.confirm.cwd = v["cwd"].as_str().unwrap_or("").to_string();
            ui.confirm.cwd_exists = v["cwd_exists"].as_bool().unwrap_or(false);
            ui.confirm.cwd_probed = !v["cwd_exists"].is_null();
            ui.confirm.machine_reachable = v["machine_reachable"].as_bool().unwrap_or(true);
            ui.confirm.harness = v["harness"].as_str().unwrap_or("-").to_string();
            ui.confirm.timeout = v["timeout_minutes"].as_u64().unwrap_or(0);
            ui.confirm.needs_binding = v["needs_binding"].as_bool().unwrap_or(false);
            ui.confirm.bound_workspace = v["bound_workspace"].as_str().unwrap_or("").to_string();
            ui.confirm.has_description = v["has_description"].as_bool().unwrap_or(false);
            ui.confirm.description = v["description"].as_str().unwrap_or("").to_string();
            ui.confirm.workspaces =
                serde_json::from_value(v["open_workspaces"].clone()).unwrap_or_default();
            if ui.confirm.ws_cursor >= ui.confirm.workspaces.len() {
                ui.confirm.ws_cursor = 0;
            }
            let where_ = ui
                .confirm
                .machine
                .as_deref()
                .map(|m| format!(" on @{m}"))
                .unwrap_or_default();
            ui.status = if ui.confirm.needs_binding {
                format!(
                    "no valid cwd{where_} — pick a workspace (j/k, Enter) to bind, or e to edit note"
                )
            } else {
                format!(
                    "y/Enter dispatch{where_} · m switch machine · q cancel · b bind another workspace"
                )
            };
        }
        Err(e) => {
            ui.view = View::Tree;
            ui.status = format!("error: {e}");
        }
    }
    Ok(())
}

/// `m`: cycle effective machine Local → each saved machine → Local.
fn cycle_gate_machine(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let enabled: Vec<&MachineItem> = ui.confirm.machines.iter().filter(|m| m.enabled).collect();
    let next = match ui.confirm.machine.as_deref() {
        None => enabled.first().map(|m| m.label.clone()),
        Some(cur) => {
            let pos = enabled.iter().position(|m| m.label == cur);
            match pos {
                Some(i) if i + 1 < enabled.len() => Some(enabled[i + 1].label.clone()),
                _ => None,
            }
        }
    };
    ui.confirm.machine = next;
    ui.confirm.machine_set = true;
    ui.confirm.ws_cursor = 0;
    load_confirm(client, ui)?;
    if let Some(m) = &ui.confirm.machine {
        let state = if ui.confirm.machine_reachable {
            "reachable"
        } else {
            "OFFLINE"
        };
        ui.status = format!("machine @{m}: {state} · y/Enter dispatch, m again to cycle");
    }
    Ok(())
}

/// Bind the highlighted open workspace's cwd into the node's detail note.
fn bind_selected_workspace(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(ws) = ui.confirm.workspaces.get(ui.confirm.ws_cursor).cloned() else {
        ui.status = "no open workspaces to bind; open the target herdr workspace first".into();
        return Ok(());
    };
    let id = ui.confirm.id.clone();
    let machine = (!ws.machine.is_empty()).then(|| ws.machine.clone());
    match client.call(&Request::BindCwd {
        id: id.clone(),
        cwd: ws.cwd.clone(),
        machine,
    }) {
        Ok(v) => {
            let warn = v["warning"]
                .as_str()
                .map(|w| format!(" — {w}"))
                .unwrap_or_default();
            ui.status = format!("bound {id} -> {} ({}){warn}", ws.workspace_id, ws.cwd);
            load_confirm(client, ui)?;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

/// Open the coordinator-handoff gate for the selected tree node (`C`).
fn open_handoff(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let Some(row) = selected_row(ui).cloned() else {
        return Ok(());
    };
    if row.is_chain || row.kind == NodeKind::Group {
        ui.status = "only checkbox tasks can be handed off".into();
        return Ok(());
    }
    let Some(id) = row.id.clone() else {
        ui.status = "no id yet — set a state first to mint one".into();
        return Ok(());
    };
    ui.handoff = HandoffView {
        id: id.clone(),
        ..Default::default()
    };
    // Resolve the node's bound project (own note → ancestor → chain).
    match client.call(&Request::ResolveBinding {
        id: id.clone(),
        machine: None,
    }) {
        Ok(v) => {
            ui.handoff.bound_project = v["project"].as_str().unwrap_or("").to_string();
            ui.handoff.description = v["description"].as_str().unwrap_or("").to_string();
            ui.handoff.machine = v["machine"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from);
        }
        Err(e) => {
            ui.view = View::Tree;
            ui.status = format!("error: {e}");
            return Ok(());
        }
    }
    // Load active projects.
    match client.call(&Request::ListProjects {
        machine: ui.handoff.machine.clone(),
    }) {
        Ok(v) => {
            ui.handoff.projects = serde_json::from_value(v["projects"].clone()).unwrap_or_default();
            if let Some(pos) = ui
                .handoff
                .projects
                .iter()
                .position(|p| p.slug == ui.handoff.bound_project)
            {
                ui.handoff.cursor = pos;
            }
        }
        Err(e) => ui.handoff.load_error = e.to_string(),
    }
    // Load the machine catalog so an unbound task can explicitly target a
    // remote Herdr machine instead of implicitly pretending every project is
    // local.  Keep this after the project request for compatibility with
    // older clients/tests that only provide a local project listing.
    if let Ok(v) = client.call(&Request::RemoteStatus) {
        ui.handoff.machines = serde_json::from_value(v["machines"].clone()).unwrap_or_default();
    }
    ui.view = View::Handoff;
    ui.status = if ui.handoff.bound_project.is_empty() {
        format!(
            "machine @{} · m switch machine · pick a project (j/k), Enter/y review · a description · i note · q cancel",
            ui.handoff.machine.as_deref().unwrap_or("local")
        )
    } else {
        format!(
            "machine @{} · bound project: {} · m switch machine · y/Enter review · a description · j/k pick another · i note · q cancel",
            ui.handoff.machine.as_deref().unwrap_or("local"),
            ui.handoff.bound_project
        )
    };
    Ok(())
}

/// Cycle the handoff target through local and enabled remote Herdr machines,
/// then reload the project list from that machine.
fn cycle_handoff_machine(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let enabled: Vec<String> = ui
        .handoff
        .machines
        .iter()
        .filter(|m| m.enabled)
        .map(|m| m.label.clone())
        .collect();
    let next = match ui.handoff.machine.as_deref() {
        None => enabled.first().cloned(),
        Some(cur) => {
            let pos = enabled.iter().position(|m| m == cur);
            match pos {
                Some(i) if i + 1 < enabled.len() => Some(enabled[i + 1].clone()),
                _ => None,
            }
        }
    };
    ui.handoff.machine = next;
    ui.handoff.cursor = 0;
    ui.handoff.bound_project.clear();
    ui.handoff.load_error.clear();
    match client.call(&Request::ListProjects {
        machine: ui.handoff.machine.clone(),
    }) {
        Ok(v) => {
            ui.handoff.projects = serde_json::from_value(v["projects"].clone()).unwrap_or_default();
            ui.status = format!(
                "machine @{} · loaded {} projects · m switch machine · Enter/y review",
                ui.handoff.machine.as_deref().unwrap_or("local"),
                ui.handoff.projects.len()
            );
        }
        Err(e) => {
            ui.handoff.projects.clear();
            ui.handoff.load_error = e.to_string();
            ui.status = format!(
                "machine @{} · project list failed: {e}",
                ui.handoff.machine.as_deref().unwrap_or("local")
            );
        }
    }
    Ok(())
}

/// Keys inside the handoff gate.
fn handle_handoff_key(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    ui: &mut Ui,
    key: KeyEvent,
) -> RoadResult<bool> {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
            ui.view = View::Tree;
            ui.status.clear();
        }
        KeyCode::Char('j') | KeyCode::Down => {
            if !ui.handoff.projects.is_empty() {
                ui.handoff.cursor = clamp_cursor(ui.handoff.projects.len(), ui.handoff.cursor + 1);
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            ui.handoff.cursor = ui.handoff.cursor.saturating_sub(1);
        }
        KeyCode::Char('r') => {
            let id = ui.handoff.id.clone();
            open_handoff_by_id(client, ui, &id)?;
        }
        KeyCode::Char('m') => cycle_handoff_machine(client, ui)?,
        KeyCode::Char('a') => edit_gate_text(terminal, client, ui, false)?,
        KeyCode::Char('i') => edit_gate_text(terminal, client, ui, true)?,
        KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
            // Pick the highlighted project (binding it into the note when it
            // differs from the current binding), then review the exact prompt.
            let Some(p) = ui.handoff.projects.get(ui.handoff.cursor).cloned() else {
                if ui.handoff.bound_project.is_empty() {
                    ui.status = "no projects available (create one with herdr-new-project)".into();
                } else {
                    // List failed to load but a binding exists; still preview.
                    load_handoff_preview(client, ui, None)?;
                }
                return Ok(false);
            };
            let id = ui.handoff.id.clone();
            if p.slug != ui.handoff.bound_project {
                if let Err(e) = client.call(&Request::BindProject {
                    id: id.clone(),
                    project: p.slug.clone(),
                }) {
                    ui.status = format!("error: {e}");
                    return Ok(false);
                }
                ui.handoff.bound_project = p.slug.clone();
            }
            load_handoff_preview(client, ui, Some(&p.slug))?;
        }
        _ => {}
    }
    Ok(false)
}

/// Re-open the gate by node id after `r` (list may have changed).
fn open_handoff_by_id(client: &mut Client, ui: &mut Ui, id: &str) -> RoadResult<()> {
    // Drive open_handoff from the matching tree row.
    if let Some(idx) = ui.rows.iter().position(|r| r.id.as_deref() == Some(id)) {
        let note = ui.handoff.note.clone();
        let selected = ui
            .handoff
            .projects
            .get(ui.handoff.cursor)
            .map(|p| p.slug.clone());
        ui.cursor = idx;
        open_handoff(client, ui)?;
        // Reload persisted data without discarding this send's draft/selection.
        ui.handoff.note = note;
        if let Some(pos) = ui
            .handoff
            .projects
            .iter()
            .position(|p| Some(&p.slug) == selected.as_ref())
        {
            ui.handoff.cursor = pos;
        }
    }
    Ok(())
}

/// Build the coordinator-handoff prompt preview for the selected project
/// (None = use the resolved binding) and enter the Prompt view.
fn load_handoff_preview(client: &mut Client, ui: &mut Ui, project: Option<&str>) -> RoadResult<()> {
    let id = ui.handoff.id.clone();
    let note = ui.handoff.note.trim();
    match client.call(&Request::PreviewPrompt {
        id: id.clone(),
        note: (!note.is_empty()).then(|| note.to_string()),
        coordinator: true,
    }) {
        Ok(v) => {
            ui.preview = PreviewView {
                id,
                prompt: v["prompt"].as_str().unwrap_or("").to_string(),
                // Coordinator prompt has no system section.
                system: String::new(),
            };
            // The selected project becomes the send target; persist it on the
            // node when it differs from the binding.
            ui.handoff.bound_project = project.unwrap_or(&ui.handoff.bound_project).to_string();
            ui.preview_mode = PreviewMode::Handoff;
            ui.scroll = 0;
            ui.view = View::Prompt;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

/// Send the reviewed handoff prompt to the bound project's coordinator.
fn do_handoff(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let id = ui.handoff.id.clone();
    let project = ui.handoff.bound_project.clone();
    let note = ui.handoff.note.trim();
    if project.is_empty() {
        ui.status = "no project selected; q back to pick one".into();
        return Ok(());
    }
    let res = client.call(&Request::HandoffToCoordinator {
        id: id.clone(),
        project: Some(project.clone()),
        note: (!note.is_empty()).then(|| note.to_string()),
        machine: ui.handoff.machine.clone(),
    });
    ui.view = View::Tree;
    ui.handoff.note.clear();
    match res {
        Ok(v) => {
            let pane = v["pane_id"].as_str().unwrap_or("?");
            ui.status = format!(
                "handoff {id} → NEW coordinator `{project}` ({pane}); node marked [/] · J jump"
            );
            refresh(client, ui)?;
        }
        Err(e) => {
            ui.status = format!("error: {e}");
            // Delivery can have succeeded even if the subsequent mark CAS
            // failed. Re-read the ledger without retrying the handoff/focus.
            let _ = refresh(client, ui);
        }
    }
    Ok(())
}

/// Actually dispatch after the user confirms a valid binding.
fn do_dispatch(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let id = ui.confirm.id.clone();
    let note = ui.confirm.note.trim();
    let machine = ui.confirm.machine.clone();
    // A LOCAL HERDR_WORKSPACE_ID can never name a remote pane.
    let workspace = if machine.is_some() {
        None
    } else {
        std::env::var("HERDR_WORKSPACE_ID").ok()
    };
    let res = client.call(&Request::Dispatch(DispatchReq {
        id: id.clone(),
        stage: None,
        harness: None,
        cwd: None,
        resume: false,
        workspace,
        note: (!note.is_empty()).then(|| note.to_string()),
        machine,
    }));
    ui.view = View::Tree;
    ui.confirm.note.clear();
    match res {
        Ok(v) => ui.status = format!("dispatch {id}: {v}"),
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

/// Fetch and show the exact prompt a dispatch would send (with the gate's
/// staged note), without launching anything.
fn load_preview(client: &mut Client, ui: &mut Ui) -> RoadResult<()> {
    let id = ui.confirm.id.clone();
    let note = ui.confirm.note.trim();
    match client.call(&Request::PreviewPrompt {
        id: id.clone(),
        note: (!note.is_empty()).then(|| note.to_string()),
        coordinator: false,
    }) {
        Ok(v) => {
            ui.preview = PreviewView {
                id,
                prompt: v["prompt"].as_str().unwrap_or("").to_string(),
                system: v["system"].as_str().unwrap_or("").to_string(),
            };
            ui.preview_mode = PreviewMode::Dispatch;
            ui.scroll = 0;
            ui.view = View::Prompt;
        }
        Err(e) => ui.status = format!("error: {e}"),
    }
    Ok(())
}

/// Description is persisted through the daemon/gateway; notes stay in this
/// gate until sending. The editor itself only ever touches a private draft.
fn edit_gate_text(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    ui: &mut Ui,
    is_note: bool,
) -> RoadResult<()> {
    let handoff = ui.view == View::Handoff
        || (ui.view == View::Prompt && ui.preview_mode == PreviewMode::Handoff);
    let id = if handoff {
        &ui.handoff.id
    } else {
        &ui.confirm.id
    }
    .clone();
    let initial = if is_note {
        if handoff {
            ui.handoff.note.clone()
        } else {
            ui.confirm.note.clone()
        }
    } else {
        match client.call(&Request::GetDetail { id: id.clone() }) {
            Ok(v) => crate::details::extract_description(v["content"].as_str().unwrap_or(""))
                .unwrap_or_default(),
            Err(e) => {
                ui.status = format!("error: {e}");
                return Ok(());
            }
        }
    };
    let draft = match crate::editor::Draft::new(&initial) {
        Ok(draft) => draft,
        Err(e) => {
            ui.status = format!("editor: {e}");
            return Ok(());
        }
    };
    ratatui::restore();
    let edited = draft.edit();
    *terminal = ratatui::init();
    let text = match edited {
        Ok(Some(text)) => text,
        Ok(None) => {
            ui.status = "edit cancelled or unchanged".into();
            return Ok(());
        }
        Err(e) => {
            ui.status = format!("editor: {e}");
            return Ok(());
        }
    };
    apply_gate_text(client, ui, handoff, is_note, &id, text)
}

fn apply_gate_text(
    client: &mut Client,
    ui: &mut Ui,
    handoff: bool,
    is_note: bool,
    id: &str,
    text: String,
) -> RoadResult<()> {
    if is_note {
        if handoff {
            ui.handoff.note = text.trim().to_string();
        } else {
            ui.confirm.note = text.trim().to_string();
        }
    } else {
        if text.trim().is_empty() {
            ui.status = "description empty — left unchanged".into();
            return Ok(());
        }
        if let Err(e) = client.call(&Request::SetDescription {
            id: id.into(),
            text: text.clone(),
        }) {
            ui.status = format!("error: {e}");
            return Ok(());
        }
        if handoff {
            ui.handoff.description = text.trim().to_string();
        }
    }
    if ui.view == View::Prompt {
        if handoff {
            load_handoff_preview(client, ui, Some(&ui.handoff.bound_project.clone()))?;
        } else {
            load_confirm(client, ui)?;
            load_preview(client, ui)?;
        }
    } else if !handoff {
        load_confirm(client, ui)?;
    }
    ui.status = if is_note {
        "operator note saved for this send"
    } else {
        "Description saved"
    }
    .into();
    Ok(())
}

fn mark_style(m: &Mark) -> Style {
    match m {
        Mark::Open => Style::default().fg(Color::DarkGray),
        Mark::Ready => Style::default().fg(Color::Cyan),
        Mark::Started => Style::default().fg(Color::Yellow),
        Mark::Blocked => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        Mark::Review => Style::default().fg(Color::Magenta),
        Mark::Done => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::DIM),
        Mark::Cancelled => Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM),
        Mark::Unknown(_) => Style::default().fg(Color::White),
    }
}

/// Bound summaries by visual rows, not Markdown lines, to leave room for picking
/// a project even when an editor saved a long paragraph or multiline note.
fn handoff_excerpt(
    label: &str,
    text: &str,
    empty: &str,
    width: usize,
    limit: usize,
) -> Vec<Line<'static>> {
    let value = if text.trim().is_empty() {
        empty
    } else {
        text.trim()
    };
    let wrapped = wrap_visual(&format!("{label}: {value}"), width);
    let truncated = wrapped.len() > limit;
    wrapped
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(i, mut line)| {
            if truncated && i + 1 == limit {
                line = format!(
                    "{}...",
                    wrap_visual(&line, width.saturating_sub(3).max(1))[0]
                );
            }
            Line::from(line)
        })
        .collect()
}

fn handoff_lines(h: &HandoffView, width: usize, height: usize) -> Vec<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut body = vec![Line::from(vec![
        Span::styled("Project: ", bold),
        Span::raw(if h.bound_project.is_empty() {
            "(not bound; Enter selects below)".into()
        } else {
            h.bound_project.clone()
        }),
    ])];
    let machine = h.machine.as_deref().unwrap_or("local");
    body.push(Line::from(vec![
        Span::styled("Machine: ", bold),
        Span::raw(machine.to_string()),
        Span::styled(
            if h.machine.is_some() {
                "  (remote Herdr machine; projects below are from that machine)"
            } else {
                "  (local Herdr machine)"
            },
            dim,
        ),
    ]));
    let description_limit = (height.saturating_sub(7) / 2).clamp(1, 6);
    body.extend(handoff_excerpt(
        "Description [a]",
        &h.description,
        "(empty; press a to edit)",
        width,
        description_limit,
    ));
    let note_limit = height.saturating_sub(body.len() + 5).clamp(1, 3);
    body.extend(handoff_excerpt(
        "Note [i]",
        &h.note,
        "(none; one-shot instructions)",
        width,
        note_limit,
    ));
    body.push(Line::from(Span::styled(
        "Enter/y: review, then NEW coordinator pane/session.",
        dim,
    )));
    body.push(Line::from(""));
    body.push(Line::from(vec![
        Span::styled("Coordinator Project", bold),
        Span::styled(format!(" @{}", machine), dim),
    ]));
    body.push(Line::from(Span::styled(
        "m: switch target machine (local and enabled remotes)",
        dim,
    )));
    if !h.load_error.is_empty() {
        body.extend(handoff_excerpt("List failed", &h.load_error, "", width, 1));
        body.push(Line::from(
            "Press r to retry; a bound project can still be previewed.",
        ));
    }
    if h.projects.is_empty() {
        if h.load_error.is_empty() {
            body.push(Line::from(
                "(no active projects; create one with P S-c, then r)",
            ));
        }
    } else {
        let count = height.saturating_sub(body.len()).max(1);
        let start = h.cursor.saturating_sub(count.saturating_sub(1));
        for (i, p) in h.projects.iter().enumerate().skip(start).take(count) {
            let marker = if i == h.cursor {
                ">"
            } else if p.slug == h.bound_project {
                "*"
            } else {
                " "
            };
            let row = format!(" {marker} {:<22}  {}", p.slug, p.summary);
            let style = if i == h.cursor {
                bold.add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            body.push(Line::from(Span::styled(
                wrap_visual(&row, width)[0].clone(),
                style,
            )));
        }
    }
    body
}

fn draw(f: &mut ratatui::Frame, ui: &mut Ui) {
    let area = f.area();
    let legend_lines = legend_lines(ui);
    // Body + persistent key legend + one-line status (+ composition line).
    let mut constraints = vec![
        Constraint::Min(1),
        Constraint::Length(legend_lines.len() as u16),
        Constraint::Length(1),
    ];
    if ui.composing.is_some()
        || ui.adding.is_some()
        || ui.adding_chain.is_some()
        || ui.renaming.is_some()
    {
        constraints.insert(2, Constraint::Length(1));
    }
    let chunks = ratatui::layout::Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let (title, body_lines, scroll): (String, Vec<Line>, (u16, u16)) = match ui.view {
        View::Tree => {
            // Rows are pre-wrapped to the body's inner width (double-width
            // aware) instead of letting Paragraph wrap them: Paragraph scroll
            // offsets count WRAPPED visual lines, so a logical-row cursor
            // offset would lag behind every long line and the selection could
            // disappear below the popup border.
            let inner_w = chunks[0].width.saturating_sub(2) as usize;
            let inner_h = chunks[0].height.saturating_sub(2) as usize;
            let mut out: Vec<Line> = Vec::new();
            let mut tops = Vec::with_capacity(ui.rows.len());
            let mut heights = Vec::with_capacity(ui.rows.len());
            for (i, r) in ui.rows.iter().enumerate() {
                let indent = "  ".repeat(r.depth);
                let span_style = if r.is_chain {
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD)
                } else if r.kind == NodeKind::Group {
                    Style::default().fg(Color::White)
                } else {
                    mark_style(&r.mark.clone().unwrap_or(Mark::Open))
                };
                let formatted = if r.is_chain {
                    format!("▸ {}", r.text)
                } else if r.kind == NodeKind::Group {
                    let fold = if has_following_child(&ui.rows, i) {
                        " ▾"
                    } else {
                        ""
                    };
                    format!("{indent}• {}{fold}", r.text)
                } else {
                    let m = r.mark.clone().unwrap_or(Mark::Open);
                    let badge = if matches!(m, Mark::Unknown(_)) {
                        format!("[{}] ", m.as_char())
                    } else {
                        format!("{} ", m.badge())
                    };
                    let id = r.id.as_deref().map(|v| format!("{v} ")).unwrap_or_default();
                    let fold = if has_following_child(&ui.rows, i) {
                        " ▾"
                    } else {
                        ""
                    };
                    let coordinator =
                        r.id.as_ref()
                            .and_then(|id| latest_coordinator(&ui.coordinator_handoffs, id))
                            .map(|h| {
                                let items = ui
                                    .coordinator_handoffs
                                    .get(&h.node_id)
                                    .map(Vec::as_slice)
                                    .unwrap_or_default();
                                format!(
                                    "  [coord: {}]",
                                    coordinator_count_label(items, coordinator_label(h))
                                )
                            })
                            .unwrap_or_default();
                    format!("{indent}{badge}{id}{}{fold}{coordinator}", r.text)
                };
                let row_style = if i == ui.cursor {
                    Style::default().bg(Color::DarkGray).fg(Color::Black)
                } else {
                    Style::default()
                };
                let segments = wrap_visual(&formatted, inner_w);
                tops.push(out.len());
                for seg in &segments {
                    out.push(
                        Line::from(vec![Span::styled(seg.clone(), span_style)]).style(row_style),
                    );
                }
                heights.push(segments.len().max(1));
            }
            let total = out.len();
            ui.tree_scroll = follow_scroll(
                &tops,
                &heights,
                total,
                ui.cursor,
                inner_h,
                ui.tree_scroll as usize,
            ) as u16;
            let filter_tag = match ui.filter {
                Filter::All => String::new(),
                other => format!("  [filter: f → {}]", other.label()),
            };
            (
                format!(" roadboard — {}{filter_tag} ", ui.path),
                out,
                (ui.tree_scroll, 0),
            )
        }
        View::Prompt => {
            let (mode_label, action_label) = match ui.preview_mode {
                PreviewMode::Dispatch => ("dispatch", "y/Enter dispatches"),
                PreviewMode::Handoff => (
                    "new coordinator session",
                    "y/Enter creates a new pane + sends",
                ),
            };
            let title = format!(
                " review prompt {} ({}) — {} · q back ",
                ui.preview.id, mode_label, action_label
            );
            let mut body: Vec<Line> = Vec::new();
            // System first: it is the fixed framework the harness applies to
            // every message; the user turn below is this specific task. A
            // coordinator handoff has no system section.
            if ui.preview.system.trim().is_empty() {
                body.push(Line::from(Span::styled(
                    "===== MESSAGE TO COORDINATOR (plain chat, no agent protocol) =====",
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                )));
            } else {
                body.push(Line::from(Span::styled(
                    "===== SYSTEM (--append-system-prompt-file) =====",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                )));
                body.extend(ui.preview.system.lines().map(Line::from));
                body.push(Line::from(""));
                body.push(Line::from(Span::styled(
                    "===== USER (positional to `herdr agent prompt`) =====",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            body.extend(ui.preview.prompt.lines().map(Line::from));
            (title, body, (ui.scroll, 0))
        }
        View::Detail => {
            let title = format!(" detail {} — {} ", ui.detail.id, ui.detail.path);
            let mut body: Vec<Line> = if ui.detail.content.trim().is_empty() {
                vec![Line::from(Span::styled(
                    "(empty — write notes in an external editor or Obsidian; roadboard never auto-writes this)",
                    Style::default().fg(Color::DarkGray),
                ))]
            } else {
                ui.detail
                    .content
                    .lines()
                    .map(|l| Line::from(l.to_string()))
                    .collect()
            };
            if let Some(h) = latest_coordinator(&ui.coordinator_handoffs, &ui.detail.id) {
                let items = ui
                    .coordinator_handoffs
                    .get(&ui.detail.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                body.insert(0, Line::from(""));
                body.insert(
                    0,
                    Line::from(Span::styled(
                        format!(
                            "Coordinator [J jump{}]: {}",
                            if items.len() > 1 {
                                "; choose history"
                            } else {
                                ""
                            },
                            coordinator_count_label(items, coordinator_label(h))
                        ),
                        Style::default().add_modifier(Modifier::DIM),
                    )),
                );
            }
            (title, body, (ui.scroll, 0))
        }
        View::Comments => {
            let title = format!(" comments {} ", ui.detail.id);
            if ui.comments.is_empty() {
                (
                    title,
                    vec![Line::from(Span::styled(
                        "(no comments yet — press c to add one)",
                        Style::default().fg(Color::DarkGray),
                    ))],
                    (0, 0),
                )
            } else {
                let mut body = Vec::new();
                for c in &ui.comments {
                    body.push(Line::from(vec![
                        Span::styled(
                            format!("{:<14}", c.author),
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(" {}", c.created_at),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]));
                    for seg in textwrap_lines(&c.body, area.width.saturating_sub(4) as usize) {
                        body.push(Line::from(Span::raw(format!("    {seg}"))));
                    }
                    body.push(Line::from(""));
                }
                (title, body, (ui.scroll, 0))
            }
        }
        View::Coordinators => {
            let j = &ui.coordinator_jump;
            let title = format!(" coordinators for {} — choose a delivery to focus ", j.id);
            let inner_w = chunks[0].width.saturating_sub(2) as usize;
            let inner_h = chunks[0].height.saturating_sub(2) as usize;
            let mut body: Vec<Line> = wrap_visual(
                "Newest delivery first; Enter focuses the exact pane and never resends.",
                inner_w,
            )
            .into_iter()
            .map(|s| Line::from(Span::styled(s, Style::default().fg(Color::DarkGray))))
            .collect();
            body.push(Line::from(""));
            let mut tops = Vec::with_capacity(j.handoffs.len());
            let mut heights = Vec::with_capacity(j.handoffs.len());
            for (index, handoff) in j.handoffs.iter().enumerate() {
                let marker = if index == j.cursor { "▶" } else { " " };
                let text = format!(
                    " {marker} #{} {} · {} @{} · {}",
                    handoff.id,
                    handoff.project,
                    handoff.pane_id,
                    handoff.machine.as_deref().unwrap_or("local"),
                    handoff.created_at
                );
                let style = if index == j.cursor {
                    Style::default().bg(Color::DarkGray).fg(Color::Black)
                } else {
                    Style::default()
                };
                let segments = wrap_visual(&text, inner_w);
                tops.push(body.len());
                heights.push(segments.len());
                for segment in segments {
                    body.push(Line::from(Span::styled(segment, style)));
                }
            }
            let scroll = follow_scroll(&tops, &heights, body.len(), j.cursor, inner_h, 0);
            (title, body, (scroll as u16, 0))
        }
        View::Handoff => {
            let h = &ui.handoff;
            let title = format!(
                " handoff {} — choose coordinator project @{} ",
                h.id,
                h.machine.as_deref().unwrap_or("local")
            );
            let body = handoff_lines(
                h,
                chunks[0].width.saturating_sub(2) as usize,
                chunks[0].height.saturating_sub(2) as usize,
            );
            (title, body, (0, 0))
        }
        View::Confirm => {
            let c = &ui.confirm;
            let title = format!(" dispatch {} — confirm ", c.id);
            let mut body: Vec<Line> = Vec::new();
            let cwd_style = if !c.cwd_probed {
                Style::default().fg(Color::DarkGray)
            } else if c.cwd_exists {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            };
            let (mlabel, mstyle) = match &c.machine {
                Some(m) => {
                    let target = c
                        .machines
                        .iter()
                        .find(|x| x.label == *m)
                        .map(|x| x.target.clone())
                        .unwrap_or_default();
                    (
                        format!("@{m} ({target})"),
                        if c.machine_reachable {
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                        },
                    )
                }
                None => ("<local>".into(), Style::default().fg(Color::DarkGray)),
            };
            body.push(Line::from(vec![
                Span::styled("machine: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(mlabel, mstyle),
                Span::styled("  (m to cycle)", Style::default().fg(Color::DarkGray)),
            ]));
            body.push(Line::from(vec![
                Span::styled("cwd:     ", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(
                    if c.cwd.is_empty() {
                        "<unset>".into()
                    } else {
                        c.cwd.clone()
                    },
                    cwd_style,
                ),
            ]));
            body.push(Line::from(format!("harness: {}", c.harness)));
            body.push(Line::from(format!("timeout: {} min", c.timeout)));
            if c.bound_workspace.is_empty() {
                body.push(Line::from(Span::styled(
                    "space:   <not pinned — uses this workspace; j/k + w pins one>",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                body.push(Line::from(vec![
                    Span::styled("space:   ", Style::default().add_modifier(Modifier::BOLD)),
                    Span::styled(
                        c.bound_workspace.clone(),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "  pinned (j/k + w changes)",
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
            }
            if c.has_description {
                body.push(Line::from(Span::styled(
                    "description (## Description, inlined into prompt):",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )));
                // Show the actual body (wrapped by the Paragraph), capped so a
                // long note doesn't push the gate controls off-screen.
                const MAX_DESC_LINES: usize = 10;
                let desc_lines: Vec<&str> = c.description.lines().collect();
                let shown = desc_lines.len().min(MAX_DESC_LINES);
                for dl in &desc_lines[..shown] {
                    body.push(Line::from(Span::styled(
                        format!("  {dl}"),
                        Style::default().fg(Color::Green),
                    )));
                }
                if desc_lines.len() > MAX_DESC_LINES {
                    body.push(Line::from(Span::styled(
                        format!(
                            "  …({} more lines — e to open the full note)",
                            desc_lines.len() - MAX_DESC_LINES
                        ),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            } else {
                body.push(Line::from(Span::styled(
                    "description: MISSING — only this section is sent to the agent (a to write, e to edit note)",
                    Style::default().fg(Color::Yellow),
                )));
            }
            if c.note.is_empty() {
                body.push(Line::from(Span::styled(
                    "note: (none — press i to add one-shot instructions)",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                body.push(Line::from(vec![
                    Span::styled("note: ", Style::default().add_modifier(Modifier::BOLD)),
                    Span::raw(c.note.clone()),
                    Span::styled("  (i to edit)", Style::default().fg(Color::DarkGray)),
                ]));
            }
            body.push(Line::from(""));

            if c.needs_binding {
                body.push(Line::from(Span::styled(
                    "⚠ no valid cwd bound. Choose an open workspace to bind it:",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )));
                body.push(Line::from(""));
                if c.workspaces.is_empty() {
                    body.push(Line::from(Span::styled(
                        "(no open workspaces — open the target repo in herdr, then r to reload)",
                        Style::default().fg(Color::DarkGray),
                    )));
                } else {
                    for (i, w) in c.workspaces.iter().enumerate() {
                        let marker = if i == c.ws_cursor {
                            "▶"
                        } else if w.focused {
                            "*"
                        } else {
                            " "
                        };
                        let sty = if i == c.ws_cursor {
                            Style::default().bg(Color::DarkGray).fg(Color::Black)
                        } else if w.focused {
                            Style::default().fg(Color::Cyan)
                        } else {
                            Style::default()
                        };
                        body.push(Line::from(Span::styled(
                            format!(
                                " {marker} {:<5} {:<20} {}{}",
                                w.workspace_id,
                                w.label,
                                w.cwd,
                                if w.machine.is_empty() {
                                    String::new()
                                } else {
                                    format!("  @{}", w.machine)
                                }
                            ),
                            sty,
                        )));
                    }
                    body.push(Line::from(""));
                    body.push(Line::from(Span::styled(
                        "j/k move · Enter/b bind selected cwd · e edit detail note · r reload · q cancel",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            } else {
                body.push(Line::from(Span::styled(
                    "y/Enter to review the exact prompt before dispatching · q cancel · a description · i note · b rebinds",
                    Style::default().fg(Color::Green),
                )));
                if !c.workspaces.is_empty() {
                    body.push(Line::from(""));
                    body.push(Line::from(Span::styled(
                        "open workspaces (j/k choose, w pins space):",
                        Style::default().fg(Color::DarkGray),
                    )));
                    for (i, w) in c.workspaces.iter().take(8).enumerate() {
                        let mark = if i == c.ws_cursor {
                            "▶"
                        } else if w.focused {
                            "*"
                        } else {
                            " "
                        };
                        let sty = if i == c.ws_cursor {
                            Style::default().bg(Color::DarkGray).fg(Color::Black)
                        } else {
                            Style::default()
                        };
                        body.push(Line::from(Span::styled(
                            format!(" {mark} {:<5} {}", w.workspace_id, w.cwd),
                            sty,
                        )));
                    }
                }
            }
            (title, body, (0, 0))
        }
        View::Help => {
            let title = " roadboard help (any key to close) ".to_string();
            let lines_text = [
                ("STATES", "", false),
                ("Space / 0", "open [ ]", false),
                ("> / 1", "ready [>]", false),
                ("/ / 2", "started [/]", false),
                ("! / 3", "blocked [!]", false),
                (
                    "v / 4",
                    "review [?]  (agent stops here; human checks x)",
                    false,
                ),
                ("x / 5", "done [x]  (humans only)", false),
                ("- / 6", "cancelled [-]", false),
                ("", "", false),
                ("TREE", "", false),
                ("j / k  arrows", "move", false),
                ("h / l", "fold / expand chain or group", false),
                (
                    "f",
                    "filter: all → hide done/cancelled → only done/cancelled",
                    false,
                ),
                ("g / G", "first / last row", false),
                ("r", "reload from file", false),
                ("?", "this help", false),
                ("", "", false),
                ("TASK ACTIONS", "", false),
                ("a", "add a new sibling task after the selected node", false),
                (
                    "A",
                    "add a new first child task under the selected node",
                    false,
                ),
                (
                    "T",
                    "append a new ## topic chain at the end, with its first task",
                    true,
                ),
                (
                    "e / E",
                    "edit task/topic title inline / in default editor",
                    false,
                ),
                ("d", "soft-delete: mark [-] cancelled (recoverable)", false),
                (
                    "D",
                    "hard-delete: remove node + children (asks y; blocked if running)",
                    true,
                ),
                (
                    "o",
                    "open/create the task detail note (in Obsidian / detail view)",
                    false,
                ),
                ("c", "comments view; press c there to add a comment", false),
                (
                    "J",
                    "jump to saved coordinator (tree/detail/comments); never creates or resends",
                    true,
                ),
                (
                    "C",
                    "start a fresh project coordinator in a new pane/session",
                    true,
                ),
                (
                    "Enter",
                    "project picker — send to a new coordinator session",
                    true,
                ),
                (
                    "R",
                    "explicit workspace dispatch gate (legacy direct-agent path)",
                    false,
                ),
                ("", "", false),
                ("DISPATCH BINDING (where an agent runs)", "", true),
                (
                    "• resolution order",
                    "task detail frontmatter -> ancestor -> chain config -> default",
                    false,
                ),
                (
                    "• no cwd bound?",
                    "R shows open herdr workspaces for an explicit direct-agent run",
                    false,
                ),
                (
                    "• bind writes",
                    "a cwd line into work/roadmap-details/<id>.md",
                    false,
                ),
                (
                    "• safe",
                    "binding never launches an agent; only y on the gate dispatches",
                    false,
                ),
                ("", "", false),
                (
                    "CLI",
                    "roadboard where <id> · roadboard bind <id> <cwd> · doctor",
                    false,
                ),
            ];
            let mut body = Vec::new();
            for (k, v, hot) in lines_text {
                if k.is_empty() && v.is_empty() {
                    body.push(Line::from(""));
                } else if v.is_empty() {
                    body.push(Line::from(Span::styled(
                        k,
                        Style::default()
                            .fg(Color::Blue)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else {
                    let st = if hot {
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    body.push(Line::from(vec![
                        Span::styled(format!("  {k:<14} "), Style::default().fg(Color::Cyan)),
                        Span::styled(v, st),
                    ]));
                }
            }
            (title, body, (0, 0))
        }
    };

    let body = Paragraph::new(body_lines)
        .block(Block::default().borders(Borders::ALL).title(title))
        .wrap(Wrap { trim: false })
        .scroll(scroll);
    f.render_widget(body, chunks[0]);

    // Status sits above the legend; a composing/adding input gets its own row.
    let mut extra_idx: Option<usize> = None;
    if ui.composing.is_some()
        || ui.adding.is_some()
        || ui.adding_chain.is_some()
        || ui.renaming.is_some()
    {
        extra_idx = Some(2);
    }
    let status_idx = 2 + extra_idx.map_or(0, |_| 1);

    if let Some(idx) = extra_idx {
        let line = if let Some((typed, child)) = &ui.adding {
            Line::from(vec![
                Span::styled(
                    if *child {
                        " new child: "
                    } else {
                        " new task: "
                    },
                    Style::default().fg(Color::Black).bg(Color::Yellow),
                ),
                Span::raw(typed.clone()),
                Span::styled("▏", Style::default().fg(Color::Yellow)),
            ])
        } else if let Some(draft) = &ui.adding_chain {
            let label = match draft.phase {
                ChainPhase::Title => " new topic: ",
                ChainPhase::FirstTask => " first task: ",
            };
            Line::from(vec![
                Span::styled(label, Style::default().fg(Color::Black).bg(Color::Blue)),
                Span::raw(draft.buf.clone()),
                Span::styled("▏", Style::default().fg(Color::Blue)),
            ])
        } else if let Some(draft) = &ui.renaming {
            let label = " edit: ";
            let (text, column) = draft
                .input
                .visible(chunks[idx].width.saturating_sub(label.len() as u16) as usize);
            if chunks[idx].width > label.len() as u16 {
                f.set_cursor_position((
                    chunks[idx].x + label.len() as u16 + column as u16,
                    chunks[idx].y,
                ));
            }
            Line::from(vec![
                Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(text),
            ])
        } else {
            let typed = ui.composing.clone().unwrap_or_default();
            Line::from(vec![
                Span::styled(
                    " comment: ",
                    Style::default().fg(Color::Black).bg(Color::Green),
                ),
                Span::raw(typed),
                Span::styled("▏", Style::default().fg(Color::Green)),
            ])
        };
        f.render_widget(Paragraph::new(line), chunks[idx]);
    }

    let status = Paragraph::new(Line::from(Span::styled(
        &ui.status,
        Style::default().fg(Color::Black).bg(Color::Cyan),
    )));
    f.render_widget(status, chunks[status_idx]);

    // Persistent key legend stays visible, but is grouped into short rows so
    // the popup remains readable instead of becoming one dense status string.
    let legend = Paragraph::new(legend_lines);
    f.render_widget(legend, chunks[1]);

    // Modal cold-start id prompt drawn over everything.
    if let Some(n) = ui.id_prompt {
        draw_id_prompt(f, area, n);
    }
}

fn legend_lines(ui: &Ui) -> Vec<Line<'static>> {
    if ui.composing.is_some() {
        return vec![section_line(
            "COMMENT",
            &[("Enter", "save"), ("Esc", "cancel")],
        )];
    }
    if ui.adding.is_some() {
        return vec![section_line(
            "NEW TASK",
            &[("Enter", "add"), ("Esc", "cancel")],
        )];
    }
    if ui.renaming.is_some() {
        return vec![section_line(
            "RENAME",
            &[
                ("Left/Right", "move"),
                ("Home/End", "jump"),
                ("Del", "delete"),
                ("Enter", "save"),
                ("Esc", "cancel"),
            ],
        )];
    }
    if ui.delete_confirm.is_some() {
        return vec![section_line(
            "DELETE",
            &[("y", "confirm hard delete"), ("other", "cancel")],
        )];
    }

    match ui.view {
        View::Tree => vec![
            section_line(
                "NAV",
                &[("j/k", "move"), ("h/l", "fold"), ("J", "jump coordinator")],
            ),
            section_line("STATE", &[("Space > / ! v x -", "mark"), ("f", "filter")]),
            section_line(
                "EDIT",
                &[
                    ("a/A/T", "task/child/topic"),
                    ("e/E", "inline/editor"),
                    ("d/D", "cancel/delete"),
                ],
            ),
            section_line(
                "OPEN",
                &[
                    ("Enter", "project"),
                    ("C", "coordinator"),
                    ("R", "direct run"),
                    ("o", "detail"),
                    ("c", "comments"),
                    ("?", "help"),
                    ("q", "quit"),
                ],
            ),
        ],
        View::Detail => vec![section_line(
            "DETAIL",
            &[
                ("J", "jump coordinator"),
                ("j/k", "scroll"),
                ("r", "reload"),
                ("q", "back"),
            ],
        )],
        View::Comments => vec![section_line(
            "COMMENTS",
            &[
                ("J", "jump coordinator"),
                ("c", "add"),
                ("j/k", "scroll"),
                ("r", "reload"),
                ("q", "back"),
            ],
        )],
        View::Confirm => vec![
            section_line(
                "BIND",
                &[
                    ("j/k", "choose"),
                    ("a", "description"),
                    ("i", "note"),
                    ("b", "bind cwd"),
                    ("w", "pin space"),
                    ("m", "machine"),
                ],
            ),
            section_line(
                "SEND",
                &[
                    ("y/Enter", "review prompt"),
                    ("r", "reload"),
                    ("q", "cancel"),
                ],
            ),
        ],
        View::Coordinators => vec![
            section_line(
                "HISTORY",
                &[("j/k", "choose delivery"), ("Enter", "focus exact pane")],
            ),
            section_line("EXIT", &[("q/Esc/h", "back"), ("", "never resends a task")]),
        ],
        View::Handoff => vec![
            section_line(
                "PROJECT",
                &[("j/k", "choose"), ("a", "description"), ("i", "note")],
            ),
            section_line(
                "SEND",
                &[
                    ("Enter/y", "review prompt"),
                    ("r", "reload"),
                    ("q", "cancel"),
                ],
            ),
        ],
        View::Prompt => vec![
            section_line(
                "REVIEW",
                &[("j/k", "scroll"), ("a", "description"), ("i", "note")],
            ),
            section_line(
                "SEND",
                &[("y/Enter", "send"), ("r", "reload"), ("q/h", "back")],
            ),
        ],
        View::Help => vec![section_line("HELP", &[("any key", "close")])],
    }
}

/// Use the terminal's own foreground/background rather than imposing a theme.
/// Bold section labels and dim descriptions provide hierarchy on light and
/// dark themes without relying on ANSI color names or RGB values.
fn section_line(title: &str, entries: &[(&str, &str)]) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!(" {title:<8} "),
        Style::default()
            .fg(Color::Reset)
            .add_modifier(Modifier::BOLD),
    )];
    for (index, (key, label)) in entries.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(
                "  ·  ",
                Style::default()
                    .fg(Color::Reset)
                    .add_modifier(Modifier::DIM),
            ));
        }
        spans.push(Span::styled(
            (*key).to_string(),
            Style::default()
                .fg(Color::Reset)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {label}"),
            Style::default()
                .fg(Color::Reset)
                .add_modifier(Modifier::DIM),
        ));
    }
    Line::from(spans)
}

fn draw_id_prompt(f: &mut ratatui::Frame, area: ratatui::layout::Rect, n: usize) {
    use ratatui::widgets::{Clear, Padding};
    let w = (area.width.saturating_mul(8) / 10).clamp(52, 96);
    // 7 content lines (title, blank, 3 explanation, blank, buttons) + 2 borders.
    let content_lines = 7u16;
    let h = (content_lines + 2).min(area.height.saturating_sub(2));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 3;
    let rect = ratatui::layout::Rect {
        x,
        y,
        width: w,
        height: h,
    };
    f.render_widget(Clear, rect);
    let para = Paragraph::new(vec![
        Line::from(Span::styled(
            "Unnumbered tasks detected",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(format!("{n} task(s) on this roadmap have no id yet.")),
        Line::from("Add an inline [[rN]] id + detail note to each, so you can"),
        Line::from("add children, bind a workspace, or dispatch them."),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " y ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" assign  "),
            Span::styled(
                " n ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" skip  "),
            Span::styled(" q ", Style::default().fg(Color::Black).bg(Color::DarkGray)),
            Span::raw(" quit"),
        ]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow))
            .padding(Padding::horizontal(1)),
    );
    f.render_widget(para, rect);
}

/// Naive width-aware wrap for comment bodies so long lines don't overflow.
fn textwrap_lines(s: &str, width: usize) -> Vec<String> {
    let width = width.max(20);
    let mut out = Vec::new();
    for raw in s.split('\n') {
        // Count visual columns treating CJK as 2 is overkill here; split by
        // char count which is safe enough for a sidecar read-only view.
        let chars: Vec<char> = raw.chars().collect();
        if chars.len() <= width {
            out.push(raw.to_string());
            continue;
        }
        let mut start = 0;
        while start < chars.len() {
            let end = (start + width).min(chars.len());
            out.push(chars[start..end].iter().collect());
            start = end;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Chain, Node, NodeId};

    #[test]
    fn inline_title_edits_at_cursor_with_unicode() {
        let mut input = TitleInput::new("a中文z".into());
        let key = |code| KeyEvent::new(code, event::KeyModifiers::NONE);
        input.key(key(KeyCode::Left));
        input.key(key(KeyCode::Left));
        input.key(key(KeyCode::Char('新')));
        assert_eq!(input.text, "a中新文z");
        input.key(key(KeyCode::Delete));
        assert_eq!(input.text, "a中新z");
        input.key(key(KeyCode::Backspace));
        assert_eq!(input.text, "a中z");
        input.key(key(KeyCode::Home));
        input.key(key(KeyCode::Backspace));
        input.key(key(KeyCode::Char('>')));
        assert_eq!(input.text, ">a中z");
        input.key(key(KeyCode::End));
        input.key(key(KeyCode::Right));
        input.key(key(KeyCode::Delete));
        input.key(key(KeyCode::Char('!')));
        assert_eq!(input.text, ">a中z!");
    }

    #[test]
    fn inline_title_scroll_keeps_cursor_visible() {
        let mut input = TitleInput::new("0123456789中文".into());
        let (visible, column) = input.visible(8);
        assert_eq!(visible, "789中文");
        assert_eq!(column, 7);
        input.cursor = 2;
        assert_eq!(input.visible(8), ("01234567".into(), 2));
    }

    #[test]
    fn rename_selects_task_topic_and_group_targets() {
        let mut ui = handoff_ui();
        start_rename(&mut ui);
        assert!(
            matches!(&ui.renaming.as_ref().unwrap().request, Request::RenameTask { id, .. } if id == "r1")
        );
        ui.cursor = 0;
        start_rename(&mut ui);
        assert!(
            matches!(&ui.renaming.as_ref().unwrap().request, Request::RenameTitle { chain, line: 0, expected, .. } if chain == "C" && expected == "C")
        );
        ui.cursor = 1;
        start_rename(&mut ui);
        assert!(
            matches!(&ui.renaming.as_ref().unwrap().request, Request::RenameTitle { line: 1, expected, .. } if expected == "grp")
        );
    }

    #[test]
    fn title_editor_rejects_multiline_without_writing() {
        let (mut client, server) = mock_client(vec![]);
        let mut ui = handoff_ui();
        start_rename(&mut ui);
        let mut draft = ui.renaming.take().unwrap();
        assert!(!save_title(&mut client, &mut ui, &mut draft, "two\nlines").unwrap());
        assert!(!save_title(&mut client, &mut ui, &mut draft, "   ").unwrap());
        server.join().unwrap();
    }

    fn handoff_ui() -> Ui {
        Ui {
            rows: flatten(&sample(), &HashSet::new(), Filter::All),
            cursor: 2,
            collapsed: HashSet::new(),
            filter: Filter::All,
            status: String::new(),
            path: String::new(),
            view: View::Tree,
            scroll: 0,
            tree_scroll: 0,
            detail: DetailView::default(),
            comments: Vec::new(),
            coordinator_handoffs: HashMap::new(),
            coordinator_jump: CoordinatorJumpView::default(),
            composing: None,
            adding: None,
            adding_chain: None,
            renaming: None,
            delete_confirm: None,
            id_prompt: None,
            confirm: ConfirmView::default(),
            handoff: HandoffView::default(),
            preview_mode: PreviewMode::Dispatch,
            preview: PreviewView::default(),
        }
    }

    fn mock_client(
        steps: Vec<(serde_json::Value, crate::protocol::Frame)>,
    ) -> (Client, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("test.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let client = Client::connect(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let _dir = dir;
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for (expected, reply) in steps {
                let line = loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if request["type"] != "hello" {
                        break line;
                    }
                    let hello = crate::protocol::Frame::ok(
                        21,
                        serde_json::json!({
                            "server": "roadboard",
                            "protocol": crate::protocol::PROTOCOL_VERSION,
                            "capabilities": [crate::protocol::COORDINATOR_CAPABILITY],
                        }),
                    );
                    writeln!(stream, "{}", serde_json::to_string(&hello).unwrap()).unwrap();
                };
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&line).unwrap(),
                    expected
                );
                writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            }
        });
        (client, server)
    }

    fn rendered(ui: &mut Ui, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, ui)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn saved_coordinator(node_id: &str, machine: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "id": 42, "node_id": node_id, "project": "learning",
            "pane_id": "w7:p3", "machine": machine,
            "created_at": "2026-11-12T12:00:00Z",
            "socket": "/tmp/original-herdr.sock", "session_id": "original-session"
        })
    }

    fn coordinator_snapshot(handoffs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "path": "/scratch/roadmap.md", "mtime_ms": 0, "size": 0,
            "tree": sample(), "coordinator_handoffs": handoffs
        })
    }

    fn press_key(client: &mut Client, ui: &mut Ui, code: KeyCode) {
        // Fixed viewport avoids querying a real tty; no draw or raw-mode init.
        let mut terminal = ratatui::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(std::io::stdout()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 100, 24)),
            },
        )
        .unwrap();
        let (_, events) = std::sync::mpsc::channel();
        assert!(
            !handle_key(
                &mut terminal,
                client,
                ui,
                &events,
                KeyEvent::new(code, event::KeyModifiers::NONE),
            )
            .unwrap()
        );
    }

    #[test]
    fn coordinator_metadata_rehydrates_on_reopen_in_tree_and_detail() {
        use crate::protocol::Frame;
        use serde_json::json;
        for machine in [None, Some("remote-box")] {
            let snapshot = coordinator_snapshot(json!([saved_coordinator("r1", machine)]));
            let (mut client, server) = mock_client(vec![
                (json!({"type": "get_tree"}), Frame::ok(2, snapshot.clone())),
                (json!({"type": "get_tree"}), Frame::ok(2, snapshot)),
                // Any implicit focus or dispatch would fail this next request.
                (json!({"type": "ping"}), Frame::ok(1, json!({}))),
            ]);
            for _ in 0..2 {
                let mut ui = handoff_ui();
                refresh(&mut client, &mut ui).unwrap();
                let label = format!("learning w7:p3 @{}", machine.unwrap_or("local"));
                let screen = rendered(&mut ui, 100, 24);
                assert!(screen.contains(&format!("[coord: {label}]")), "{screen}");
                assert!(
                    screen
                        .lines()
                        .any(|l| l.contains("r2 solo") && !l.contains("coord:"))
                );
                assert_eq!(
                    ui.coordinator_handoffs["r1"][0].session_id.as_deref(),
                    Some("original-session")
                );
                ui.view = View::Detail;
                ui.detail.id = "r1".into();
                ui.detail.content = "Existing task notes".into();
                let screen = rendered(&mut ui, 100, 24);
                assert!(
                    screen.contains(&format!("Coordinator [J jump]: {label}")),
                    "{screen}"
                );
                assert!(screen.contains("Existing task notes"), "{screen}");
            }
            client.call(&Request::Ping).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn coordinator_refresh_replaces_metadata_and_accepts_old_snapshots() {
        use crate::protocol::Frame;
        use serde_json::json;
        let mut latest = saved_coordinator("r2", None);
        latest["pane_id"] = json!("w8:p9");
        latest.as_object_mut().unwrap().remove("socket");
        latest.as_object_mut().unwrap().remove("session_id");
        let mut legacy = coordinator_snapshot(json!([]));
        legacy
            .as_object_mut()
            .unwrap()
            .remove("coordinator_handoffs");
        let (mut client, server) = mock_client(vec![
            (
                json!({"type": "get_tree"}),
                Frame::ok(
                    2,
                    coordinator_snapshot(json!([saved_coordinator("r1", Some("remote-box"))])),
                ),
            ),
            (
                json!({"type": "get_tree"}),
                Frame::ok(2, coordinator_snapshot(json!([latest]))),
            ),
            (json!({"type": "get_tree"}), Frame::ok(2, legacy)),
        ]);
        let mut ui = handoff_ui();
        refresh(&mut client, &mut ui).unwrap();
        assert!(ui.coordinator_handoffs.contains_key("r1"));
        refresh(&mut client, &mut ui).unwrap();
        assert!(!ui.coordinator_handoffs.contains_key("r1"));
        assert_eq!(ui.coordinator_handoffs["r2"][0].pane_id, "w8:p9");
        assert!(ui.coordinator_handoffs["r2"][0].session_id.is_none());
        refresh(&mut client, &mut ui).unwrap();
        assert!(ui.coordinator_handoffs.is_empty());
        assert!(!rendered(&mut ui, 100, 24).contains("[coord:"));
        server.join().unwrap();
    }

    #[test]
    fn coordinator_jump_key_uses_the_current_views_task_id_only() {
        use crate::protocol::Frame;
        use serde_json::json;
        for view in [View::Tree, View::Detail, View::Comments] {
            let id = if view == View::Tree { "r1" } else { "r2" };
            let (mut client, server) = mock_client(vec![
                (
                    json!({"type": "list_coordinator_handoffs", "id": id}),
                    Frame::ok(32, json!([saved_coordinator(id, Some("remote-box"))])),
                ),
                (
                    json!({"type": "focus_coordinator", "id": id, "handoff_id": 42}),
                    Frame::ok(31, saved_coordinator(id, Some("remote-box"))),
                ),
                (json!({"type": "ping"}), Frame::ok(1, json!({}))),
            ]);
            let mut ui = handoff_ui();
            ui.view = view;
            ui.detail.id = "r2".into();
            ui.handoff.id = "r3".into();
            ui.handoff.bound_project = "not-the-saved-project".into();
            ui.handoff.machine = Some("not-the-saved-machine".into());
            let cursor = ui.cursor;
            press_key(&mut client, &mut ui, KeyCode::Char('J'));
            assert!(ui.view == view);
            assert_eq!(ui.cursor, cursor);
            assert!(ui.status.contains(&format!("focused coordinator for {id}")));
            assert!(ui.status.contains("learning w7:p3 @remote-box"));
            assert_eq!(
                ui.coordinator_handoffs[id][0].socket.as_deref(),
                Some("/tmp/original-herdr.sock")
            );
            client.call(&Request::Ping).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn coordinator_jump_errors_stay_in_view_without_resending() {
        use crate::protocol::Frame;
        use serde_json::json;
        for view in [View::Tree, View::Detail, View::Comments] {
            for error in [
                "missing handoff",
                "stale coordinator pane",
                "machine offline",
            ] {
                let (mut client, server) = mock_client(vec![
                    (
                        json!({"type": "list_coordinator_handoffs", "id": "r1"}),
                        Frame::ok(32, json!([saved_coordinator("r1", None)])),
                    ),
                    (
                        json!({"type": "focus_coordinator", "id": "r1", "handoff_id": 42}),
                        Frame::err(31, "failed", error),
                    ),
                    // A fallback create/send/refresh would be an unexpected request.
                    (json!({"type": "ping"}), Frame::ok(1, json!({}))),
                ]);
                let mut ui = handoff_ui();
                ui.view = view;
                ui.detail.id = "r1".into();
                ui.scroll = 3;
                ui.handoff.note = "Unsent note".into();
                let saved: CoordinatorHandoffDto =
                    serde_json::from_value(saved_coordinator("r1", None)).unwrap();
                ui.coordinator_handoffs.insert("r1".into(), vec![saved]);
                let rows = ui.rows.clone();
                press_key(&mut client, &mut ui, KeyCode::Char('J'));
                assert!(ui.view == view);
                assert_eq!(ui.rows, rows);
                assert_eq!(ui.cursor, 2);
                assert_eq!(ui.scroll, 3);
                assert_eq!(ui.handoff.note, "Unsent note");
                assert_eq!(ui.coordinator_handoffs["r1"][0].pane_id, "w7:p3");
                assert!(ui.status.starts_with("error:"));
                assert!(ui.status.contains(error));
                client.call(&Request::Ping).unwrap();
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn coordinator_history_reopens_and_selects_an_older_delivery() {
        use crate::protocol::Frame;
        use serde_json::json;
        for previous in [View::Tree, View::Detail, View::Comments] {
            for outcome in ["focus", "cancel", "stale"] {
                let old = saved_coordinator("r1", Some("remote-box"));
                let mut newest = saved_coordinator("r1", None);
                newest["id"] = json!(43);
                newest["pane_id"] = json!("w8:p4");
                let history = json!([newest, old]);
                let mut steps = vec![
                    (
                        json!({"type": "get_tree"}),
                        Frame::ok(2, coordinator_snapshot(history.clone())),
                    ),
                    (
                        json!({"type": "list_coordinator_handoffs", "id": "r1"}),
                        Frame::ok(32, history),
                    ),
                ];
                if outcome != "cancel" {
                    steps.push((
                        json!({"type": "focus_coordinator", "id": "r1", "handoff_id": 42}),
                        if outcome == "stale" {
                            Frame::err(
                                31,
                                "failed",
                                "stale historical coordinator; task was not resent",
                            )
                        } else {
                            Frame::ok(31, old)
                        },
                    ));
                }
                steps.push((json!({"type": "ping"}), Frame::ok(1, json!({}))));
                let (mut client, server) = mock_client(steps);
                let mut ui = handoff_ui();
                refresh(&mut client, &mut ui).unwrap();
                assert!(rendered(&mut ui, 120, 24).contains("w8:p4 @local · 2 history"));
                ui.view = View::Detail;
                ui.detail.id = "r1".into();
                assert!(rendered(&mut ui, 120, 24).contains("J jump; choose history"));
                ui.view = previous;
                press_key(&mut client, &mut ui, KeyCode::Char('J'));
                assert_eq!(ui.view, View::Coordinators);
                assert_eq!(ui.coordinator_jump.cursor, 0);
                let screen = rendered(&mut ui, 120, 24);
                assert!(screen.contains("#43 learning · w8:p4 @local"), "{screen}");
                assert!(
                    screen.contains("#42 learning · w7:p3 @remote-box"),
                    "{screen}"
                );
                press_key(&mut client, &mut ui, KeyCode::Char('j'));
                press_key(&mut client, &mut ui, KeyCode::Down);
                assert_eq!(ui.coordinator_jump.cursor, 1);
                press_key(&mut client, &mut ui, KeyCode::Up);
                assert_eq!(ui.coordinator_jump.cursor, 0);
                press_key(&mut client, &mut ui, KeyCode::Char('j'));
                press_key(
                    &mut client,
                    &mut ui,
                    if outcome == "cancel" {
                        KeyCode::Esc
                    } else {
                        KeyCode::Enter
                    },
                );
                assert_eq!(ui.view, previous);
                assert_eq!(ui.coordinator_handoffs["r1"].len(), 2);
                // Focusing history must not turn it into the newest delivery.
                assert_eq!(ui.coordinator_handoffs["r1"][0].pane_id, "w8:p4");
                if outcome == "focus" {
                    assert!(ui.status.contains("learning w7:p3 @remote-box"));
                } else if outcome == "stale" {
                    assert!(ui.status.contains("task was not resent"));
                }
                // No implicit refresh, new coordinator, or prompt on cancel/error.
                client.call(&Request::Ping).unwrap();
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn coordinator_history_empty_or_unavailable_does_not_focus() {
        use crate::protocol::Frame;
        use serde_json::json;
        for unavailable in [false, true] {
            let (mut client, server) = mock_client(vec![
                (
                    json!({"type": "list_coordinator_handoffs", "id": "r1"}),
                    if unavailable {
                        Frame::err(32, "failed", "history unavailable")
                    } else {
                        Frame::ok(32, json!([]))
                    },
                ),
                (json!({"type": "ping"}), Frame::ok(1, json!({}))),
            ]);
            let mut ui = handoff_ui();
            press_key(&mut client, &mut ui, KeyCode::Char('J'));
            assert_eq!(ui.view, View::Tree);
            assert!(ui.status.contains(if unavailable {
                "history unavailable"
            } else {
                "no saved coordinator"
            }));
            client.call(&Request::Ping).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn coordinator_history_wrapped_selection_stays_visible() {
        let mut ui = handoff_ui();
        ui.view = View::Coordinators;
        ui.coordinator_jump.id = "r1".into();
        ui.coordinator_jump.handoffs = (0..30)
            .map(|i| {
                let mut h: CoordinatorHandoffDto =
                    serde_json::from_value(saved_coordinator("r1", None)).unwrap();
                h.id = 100 - i;
                h.project = format!("coordinator-project-with-long-name-{i}");
                h
            })
            .collect();
        for cursor in [0, 10, 29, 5] {
            ui.coordinator_jump.cursor = cursor;
            let screen = rendered(&mut ui, 40, 12);
            assert!(screen.contains(&format!("▶ #{}", 100 - cursor)), "{screen}");
        }
    }

    #[test]
    fn coordinator_jump_without_task_id_is_inert_and_g_navigation_is_unchanged() {
        use crate::protocol::Frame;
        use serde_json::json;
        let (mut client, server) =
            mock_client(vec![(json!({"type": "ping"}), Frame::ok(1, json!({})))]);
        let mut ui = handoff_ui();
        press_key(&mut client, &mut ui, KeyCode::Char('g'));
        assert_eq!(ui.cursor, 0);
        press_key(&mut client, &mut ui, KeyCode::Char('J')); // chain
        ui.cursor = 1;
        press_key(&mut client, &mut ui, KeyCode::Char('J')); // group
        ui.cursor = 2;
        ui.rows[2].id = None;
        press_key(&mut client, &mut ui, KeyCode::Char('J')); // unnumbered task
        for view in [View::Detail, View::Comments] {
            ui.view = view;
            press_key(&mut client, &mut ui, KeyCode::Char('J')); // no detail id
        }
        assert!(ui.status.contains("select a handed-off task"));
        ui.view = View::Tree;
        press_key(&mut client, &mut ui, KeyCode::Char('G'));
        assert_eq!(ui.cursor, ui.rows.len() - 1);
        client.call(&Request::Ping).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn coordinator_handoff_refreshes_saved_link_without_automatic_focus() {
        use crate::protocol::Frame;
        use serde_json::json;
        for mark_failed in [false, true] {
            let saved = saved_coordinator("r1", Some("remote-box"));
            let reply = if mark_failed {
                Frame::err(28, "failed", "delivered but mark CAS failed")
            } else {
                Frame::ok(28, saved.clone())
            };
            let (mut client, server) = mock_client(vec![
                (
                    json!({"type": "handoff_to_coordinator", "id": "r1", "project": "learning", "note": "Staged note", "machine": "remote-box"}),
                    reply,
                ),
                (
                    json!({"type": "get_tree"}),
                    Frame::ok(2, coordinator_snapshot(json!([saved]))),
                ),
                (json!({"type": "ping"}), Frame::ok(1, json!({}))),
            ]);
            let mut ui = handoff_ui();
            ui.view = View::Prompt;
            ui.preview_mode = PreviewMode::Handoff;
            ui.handoff.id = "r1".into();
            ui.handoff.bound_project = "learning".into();
            ui.handoff.machine = Some("remote-box".into());
            ui.handoff.note = "Staged note".into();
            press_key(&mut client, &mut ui, KeyCode::Enter);
            assert!(ui.view == View::Tree);
            assert!(ui.handoff.note.is_empty());
            assert_eq!(ui.coordinator_handoffs["r1"][0].pane_id, "w7:p3");
            assert!(ui.status.contains(if mark_failed {
                "mark CAS failed"
            } else {
                "J jump"
            }));
            assert!(rendered(&mut ui, 100, 24).contains("[coord: learning w7:p3 @remote-box]"));
            client.call(&Request::Ping).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn coordinator_run_update_refreshes_after_editing_without_losing_feedback() {
        use crate::protocol::Frame;
        use serde_json::json;
        assert_eq!(
            refresh_event(r#"{"event":"run_update"}"#).as_deref(),
            Some("run_update")
        );
        assert_eq!(
            refresh_event(r#"{"event":"tree_changed"}"#).as_deref(),
            Some("tree_changed")
        );
        assert!(refresh_event(r#"{"id":2,"ok":true,"result":{"text":"run_update"}}"#).is_none());
        assert!(refresh_event("not JSON").is_none());
        for view in [View::Tree, View::Detail, View::Comments] {
            let (mut client, server) = mock_client(vec![
                (
                    json!({"type": "get_tree"}),
                    Frame::ok(
                        2,
                        coordinator_snapshot(json!([saved_coordinator("r1", None)])),
                    ),
                ),
                (json!({"type": "ping"}), Frame::ok(1, json!({}))),
            ]);
            let mut ui = handoff_ui();
            ui.view = view;
            ui.detail.id = "r1".into();
            ui.detail.content = "Keep the loaded detail".into();
            ui.status = "error: delivered but mark CAS failed".into();
            ui.composing = Some("Unsaved comment".into());
            let mut pending = true;
            refresh_pending(&mut client, &mut ui, &mut pending);
            assert!(pending);
            assert!(ui.coordinator_handoffs.is_empty());
            assert_eq!(ui.composing.as_deref(), Some("Unsaved comment"));
            ui.composing = None;
            refresh_pending(&mut client, &mut ui, &mut pending);
            assert!(!pending);
            assert!(ui.view == view);
            assert_eq!(ui.detail.id, "r1");
            assert_eq!(ui.detail.content, "Keep the loaded detail");
            assert!(ui.status.contains("mark CAS failed"));
            assert_eq!(ui.coordinator_handoffs["r1"][0].pane_id, "w7:p3");
            client.call(&Request::Ping).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn handoff_shows_saved_description_on_open() {
        use crate::protocol::Frame;
        use serde_json::json;
        let (mut client, server) = mock_client(vec![
            (
                json!({"type": "resolve_binding", "id": "r1", "machine": null}),
                Frame::ok(
                    12,
                    json!({"project": "learning", "description": "Saved task instructions"}),
                ),
            ),
            (
                json!({"type": "list_projects"}),
                Frame::ok(
                    26,
                    json!({"projects": [{"slug": "learning", "summary": "active"}]}),
                ),
            ),
        ]);
        let mut ui = handoff_ui();
        open_handoff(&mut client, &mut ui).unwrap();
        server.join().unwrap();
        let screen = rendered(&mut ui, 100, 24);
        assert!(screen.contains("Saved task instructions"), "{screen}");
    }

    #[test]
    fn handoff_description_edit_is_visible_immediately() {
        use crate::protocol::Frame;
        use serde_json::json;
        let (mut client, server) = mock_client(vec![(
            json!({"type": "set_description", "id": "r1", "text": "Updated instructions\nSecond paragraph"}),
            Frame::ok(18, json!({"description_set": true})),
        )]);
        let mut ui = handoff_ui();
        ui.view = View::Handoff;
        ui.handoff.id = "r1".into();
        ui.handoff.note = "Keep my staged note".into();
        apply_gate_text(
            &mut client,
            &mut ui,
            true,
            false,
            "r1",
            "Updated instructions\nSecond paragraph".into(),
        )
        .unwrap();
        server.join().unwrap();
        let screen = rendered(&mut ui, 100, 24);
        assert!(screen.contains("Updated instructions"), "{screen}");
        assert!(screen.contains("Second paragraph"), "{screen}");
        assert!(screen.contains("Keep my staged note"), "{screen}");
    }

    #[test]
    fn handoff_preview_edit_updates_return_gate_too() {
        use crate::protocol::Frame;
        use serde_json::json;
        let (mut client, server) = mock_client(vec![
            (
                json!({"type": "set_description", "id": "r1", "text": "Edited in preview"}),
                Frame::ok(18, json!({"description_set": true})),
            ),
            (
                json!({"type": "preview_prompt", "id": "r1", "note": null, "coordinator": true}),
                Frame::ok(19, json!({"prompt": "Prompt: Edited in preview"})),
            ),
        ]);
        let mut ui = handoff_ui();
        ui.view = View::Prompt;
        ui.preview_mode = PreviewMode::Handoff;
        ui.handoff.id = "r1".into();
        apply_gate_text(
            &mut client,
            &mut ui,
            true,
            false,
            "r1",
            "Edited in preview".into(),
        )
        .unwrap();
        server.join().unwrap();
        assert!(ui.preview.prompt.contains("Edited in preview"));
        ui.view = View::Handoff;
        assert!(rendered(&mut ui, 100, 24).contains("Edited in preview"));
    }

    #[test]
    fn handoff_failed_description_save_keeps_old_text() {
        use crate::protocol::Frame;
        use serde_json::json;
        let (mut client, server) = mock_client(vec![(
            json!({"type": "set_description", "id": "r1", "text": "Rejected edit"}),
            Frame::err(18, "failed", "write refused"),
        )]);
        let mut ui = handoff_ui();
        ui.view = View::Handoff;
        ui.handoff.description = "Previously saved".into();
        apply_gate_text(
            &mut client,
            &mut ui,
            true,
            false,
            "r1",
            "Rejected edit".into(),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(ui.handoff.description, "Previously saved");
        assert!(ui.status.contains("write refused"));
    }

    #[test]
    fn handoff_long_text_keeps_selected_project_visible() {
        let mut ui = handoff_ui();
        ui.view = View::Handoff;
        ui.handoff.description = "Long description with 中文 wrapping. ".repeat(200);
        ui.handoff.note = "First note line\nSecond note line\n".repeat(30);
        ui.handoff.projects = (0..50)
            .map(|i| ProjectItem {
                slug: format!("project-{i}"),
                summary: "active".into(),
            })
            .collect();
        ui.handoff.cursor = 49;
        for (width, height) in [(100, 24), (60, 16)] {
            let screen = rendered(&mut ui, width, height);
            assert!(screen.contains("Description [a]"), "{screen}");
            assert!(screen.contains("Note [i]"), "{screen}");
            assert!(screen.contains("..."), "{screen}");
            assert!(screen.contains("> project-49"), "{screen}");
        }
    }

    #[test]
    fn handoff_empty_description_shows_edit_hint() {
        let mut ui = handoff_ui();
        ui.view = View::Handoff;
        let screen = rendered(&mut ui, 100, 24);
        assert!(
            screen.contains("Description [a]: (empty; press a to edit)"),
            "{screen}"
        );
    }

    #[test]
    fn handoff_identifies_remote_machine_without_creating_a_remote_project() {
        let mut ui = handoff_ui();
        ui.view = View::Handoff;
        ui.handoff.machine = Some("boe-fyq".into());
        ui.handoff.projects = vec![ProjectItem {
            slug: "learning".into(),
            summary: "active".into(),
        }];
        let screen = rendered(&mut ui, 100, 24);
        assert!(screen.contains("Machine: boe-fyq"), "{screen}");
        assert!(screen.contains("Coordinator Project @boe-fyq"), "{screen}");
        assert!(screen.contains("learning"), "{screen}");
        assert!(!screen.contains("herdr-remote"), "{screen}");
    }

    #[test]
    fn handoff_reload_refreshes_description_and_preserves_draft() {
        use crate::protocol::Frame;
        use serde_json::json;
        let (mut client, server) = mock_client(vec![
            (
                json!({"type": "resolve_binding", "id": "r1", "machine": null}),
                Frame::ok(
                    12,
                    json!({"project": "first", "description": "External update"}),
                ),
            ),
            (
                json!({"type": "list_projects"}),
                Frame::ok(
                    26,
                    json!({"projects": [{"slug": "second"}, {"slug": "first"}]}),
                ),
            ),
        ]);
        let mut ui = handoff_ui();
        ui.handoff.projects = vec![ProjectItem {
            slug: "second".into(),
            summary: String::new(),
        }];
        apply_gate_text(
            &mut client,
            &mut ui,
            true,
            true,
            "r1",
            "Staged note\nSecond line".into(),
        )
        .unwrap();
        open_handoff_by_id(&mut client, &mut ui, "r1").unwrap();
        server.join().unwrap();
        assert_eq!(ui.handoff.description, "External update");
        assert_eq!(ui.handoff.note, "Staged note\nSecond line");
        assert_eq!(ui.handoff.projects[ui.handoff.cursor].slug, "second");
        let screen = rendered(&mut ui, 100, 24);
        assert!(screen.contains("External update"), "{screen}");
        assert!(screen.contains("Second line"), "{screen}");
    }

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
            line_count: 8,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![
                    group(
                        1,
                        "grp",
                        vec![task(Some("r1"), 2, "child", Mark::Started, vec![])],
                    ),
                    task(Some("r2"), 3, "solo", Mark::Open, vec![]),
                    task(Some("r3"), 4, "finished", Mark::Done, vec![]),
                    // A group whose every task is done: hidden by Active.
                    group(
                        5,
                        "done-only",
                        vec![task(Some("r4"), 6, "z", Mark::Cancelled, vec![])],
                    ),
                ],
            }],
        }
    }

    #[test]
    fn flatten_includes_header_and_all_nodes() {
        let rows = flatten(&sample(), &HashSet::new(), Filter::All);
        let texts: Vec<_> = rows
            .iter()
            .map(|r| (&r.text[..], r.depth, r.is_chain))
            .collect();
        assert!(rows[0].is_chain);
        assert!(texts.contains(&("grp", 1, false)));
        assert!(texts.contains(&("child", 2, false)));
        assert!(texts.contains(&("solo", 1, false)));
    }

    #[test]
    fn active_filter_hides_finished_tasks_and_empty_groups() {
        let rows = flatten(&sample(), &HashSet::new(), Filter::Active);
        let texts: Vec<_> = rows.iter().map(|r| r.text.clone()).collect();
        // Visible: header + grp + child + solo.
        assert!(texts.contains(&"grp".to_string()));
        assert!(texts.contains(&"child".to_string()));
        assert!(texts.contains(&"solo".to_string()));
        // Hidden: finished/cancelled tasks and the done-only group.
        assert!(!texts.contains(&"finished".to_string()));
        assert!(!texts.contains(&"done-only".to_string()));
        assert!(!texts.contains(&"z".to_string()));
    }

    #[test]
    fn done_filter_shows_only_finished_and_their_frames() {
        let rows = flatten(&sample(), &HashSet::new(), Filter::Done);
        let texts: Vec<_> = rows.iter().map(|r| r.text.clone()).collect();
        assert!(texts.contains(&"finished".to_string()));
        // The done-only group frames the cancelled child; both show.
        assert!(texts.contains(&"done-only".to_string()));
        assert!(texts.contains(&"z".to_string()));
        // Active work and a group with no finished descendants are hidden.
        assert!(!texts.contains(&"solo".to_string()));
        assert!(!texts.contains(&"grp".to_string()));
        assert!(!texts.contains(&"child".to_string()));
        // Chain header is always present.
        assert!(rows[0].is_chain);
    }

    #[test]
    fn filter_cycles_all_active_done() {
        assert_eq!(Filter::All.next(), Filter::Active);
        assert_eq!(Filter::Active.next(), Filter::Done);
        assert_eq!(Filter::Done.next(), Filter::All);
    }

    #[test]
    fn collapsing_group_hides_its_subtree() {
        let mut collapsed = HashSet::new();
        collapsed.insert("C:1".to_string()); // the group
        let rows = flatten(&sample(), &collapsed, Filter::All);
        assert!(rows.iter().any(|r| r.text == "grp")); // header stays
        assert!(!rows.iter().any(|r| r.text == "child")); // child hidden
        assert!(rows.iter().any(|r| r.text == "solo"));
    }

    #[test]
    fn collapsing_chain_hides_everything_under_it() {
        let mut collapsed = HashSet::new();
        collapsed.insert("C:0".to_string());
        let rows = flatten(&sample(), &collapsed, Filter::All);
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
        let rows = flatten(&Tree::default(), &HashSet::new(), Filter::All);
        assert!(rows.is_empty());
        assert_eq!(clamp_cursor(rows.len(), 0), 0);
    }

    #[test]
    fn following_child_detected_by_depth() {
        let rows = flatten(&sample(), &HashSet::new(), Filter::All);
        let grp = rows.iter().position(|r| r.text == "grp").unwrap();
        assert!(has_following_child(&rows, grp));
        let child = rows.iter().position(|r| r.text == "child").unwrap();
        assert!(!has_following_child(&rows, child));
    }

    #[test]
    fn wrap_visual_splits_long_ascii_rows() {
        // 10 chars, width 4 -> 3 segments (4,4,2)
        assert_eq!(wrap_visual("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        // Fits exactly: no wrap.
        assert_eq!(wrap_visual("abcd", 4), vec!["abcd"]);
        // Zero width is treated as 1 so output never explodes.
        assert_eq!(wrap_visual("ab", 0), vec!["a", "b"]);
        // Embedded newline forces a break.
        assert_eq!(wrap_visual("ab\ncd", 10), vec!["ab", "cd"]);
    }

    #[test]
    fn wrap_visual_counts_cjk_as_two_columns() {
        // Three full-width chars = 6 columns; width 4 -> 2 chars then 1.
        assert_eq!(wrap_visual("中文字", 4), vec!["中文", "字"]);
        // A double-width char may not straddle the boundary (3 used, 1 left).
        assert_eq!(wrap_visual("a中文", 4), vec!["a中", "文"]);
    }

    #[test]
    fn follow_scroll_keeps_cursor_in_view() {
        // Five one-line rows in a viewport of 3.
        let tops = vec![0, 1, 2, 3, 4];
        let heights = vec![1; 5];
        // Moving down past the bottom edge scrolls one line at a time.
        let mut sc = 0;
        sc = follow_scroll(&tops, &heights, 5, 3, 3, sc);
        assert_eq!(sc, 1);
        sc = follow_scroll(&tops, &heights, 5, 4, 3, sc);
        assert_eq!(sc, 2);
        // Moving back up brings the row to the top edge.
        sc = follow_scroll(&tops, &heights, 5, 0, 3, sc);
        assert_eq!(sc, 0);
    }

    #[test]
    fn follow_scroll_accounts_for_wrapped_rows() {
        // Rows occupy 1, 3 and 1 visual lines in a viewport of 3.
        let tops = vec![0, 1, 4];
        let heights = vec![1, 3, 1];
        // Row 1 spans visual lines 1..=3; at sc=0 only 0..=2 show, so it
        // scrolls one line to reveal the row's last segment.
        assert_eq!(follow_scroll(&tops, &heights, 5, 1, 3, 0), 1);
        // Selecting row 2 (line 4) scrolls so line 4 is the last visible.
        assert_eq!(follow_scroll(&tops, &heights, 5, 2, 3, 0), 2);
        // Never scrolls past the end: 5 lines, h 3 -> max 2.
        assert_eq!(follow_scroll(&tops, &heights, 5, 2, 3, 9), 2);
    }
}
