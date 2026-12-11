//! Ovis-inspired 3-pane interactive TUI for Roadboard.
//!
//! Layout:
//! - Top bar: title, live progress pill, active filter chips, view/panel toggles, search (`/`)
//! - Left rail: Status (7 states + All/Active), Chains, Projects filters with live counts
//! - Center tree: Hierarchy or Status-grouped task tree with lineage guides, progress rollups,
//!   inline badges, and docked quick-add/edit bar
//! - Right inspector: live detail view for the selected node (breadcrumbs, 7-state pills,
//!   progress/children, Project/Machine/Cwd bindings, Markdown notes, Handoffs/Runs, Comments)
//! - Overlays: Fuzzy Command Palette (`/` or `Ctrl+K`), Status Picker (`s`), Bind Pickers,
//!   Streamlined Handoff (`C`) & Dispatch (`R`) modals with in-place prompt preview,
//!   Coordinator History Chooser (`J`), and Help (`?`).

pub mod index;
pub mod state;

mod actions;
mod render;

use std::collections::HashSet;
use std::io;
use std::time::Duration;

use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event};
use crossterm::execute;

use crate::client::Client;
use crate::error::RoadResult;
use crate::model::{Mark, Node, NodeKind, Tree};
use crate::paths::Paths;

use self::state::{App, Overlay};

pub use self::render::wrap_visual;

/* ---------- Public Entry Point ---------- */

struct MouseGuard;

impl MouseGuard {
    fn enable() -> Self {
        let _ = execute!(io::stdout(), EnableMouseCapture);
        Self
    }
}

impl Drop for MouseGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableMouseCapture);
    }
}

pub fn run(paths: &Paths) -> RoadResult<()> {
    let mut client = Client::connect(&paths.client_socket())?;
    let mut app = App::default();
    actions::refresh_snapshot(&mut client, &mut app)?;

    if app.tree.unnumbered_tasks > 0 {
        app.overlay = Some(Overlay::IdPrompt {
            unnumbered: app.tree.unnumbered_tasks,
        });
    }

    // Background event reader: a SECOND socket connection receives broadcast
    // frames (`tree_changed`, `run_update`). Never clone `client`'s stream here
    // — sharing the RPC socket fd causes the reader thread to steal RPC replies
    // and deadlock the UI.
    let (ev_tx, ev_rx) = std::sync::mpsc::channel::<String>();
    let sock = paths.client_socket();
    std::thread::spawn(move || {
        if let Ok(mut ev_client) = Client::connect(&sock) {
            let _ = ev_client.underlying().set_read_timeout(None);
            while let Ok(Some(line)) = ev_client.read_event() {
                if refresh_event(&line).is_some() && ev_tx.send(line).is_err() {
                    break;
                }
            }
        }
    });

    let mut terminal = ratatui::init();
    let _mouse_guard = MouseGuard::enable();
    let res = loop_main(&mut terminal, &mut client, &mut app, &ev_rx);
    drop(_mouse_guard);
    ratatui::restore();
    res
}

fn refresh_event(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let ev = v["event"].as_str()?;
    matches!(ev, "tree_changed" | "run_update").then(|| ev.to_string())
}

fn should_defer_refresh(app: &App) -> bool {
    app.inline_bar.is_some()
        || matches!(
            app.overlay,
            Some(
                Overlay::Handoff(_)
                    | Overlay::Dispatch(_)
                    | Overlay::Palette { .. }
                    | Overlay::DeleteConfirm { .. }
            )
        )
}

fn loop_main(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
    events: &std::sync::mpsc::Receiver<String>,
) -> RoadResult<()> {
    let mut pending_refresh = false;

    loop {
        let mut last_width = 120u16;
        terminal.draw(|f| {
            last_width = f.area().width;
            render::draw(f, app);
        })?;

        // Drain daemon broadcast events.
        while let Ok(line) = events.try_recv() {
            if refresh_event(&line).is_some() {
                pending_refresh = true;
            }
        }
        if pending_refresh && !should_defer_refresh(app) {
            pending_refresh = false;
            if let Err(e) = actions::refresh_snapshot(client, app) {
                app.set_error(format!("refresh failed: {e}"));
            }
            continue;
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) => {
                    if actions::handle_key(terminal, client, app, key, last_width)? {
                        return Ok(());
                    }
                }
                Event::Mouse(mouse) => {
                    if actions::handle_mouse(terminal, client, app, mouse, last_width)? {
                        return Ok(());
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
}

/* ---------- Legacy Pure Projection Helpers (Kept for API Compatibility) ---------- */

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

fn key_of(chain: &str, line: usize) -> String {
    format!("{chain}:{line}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Active,
    Done,
}

impl Filter {
    fn accepts(self, mark: Option<&Mark>) -> bool {
        let done = matches!(mark, Some(Mark::Done | Mark::Cancelled));
        match self {
            Filter::All => true,
            Filter::Active => !done,
            Filter::Done => done,
        }
    }
}

fn subtree_has_visible(n: &Node, filter: Filter) -> bool {
    match n.kind {
        NodeKind::Task => filter.accepts(n.mark.as_ref()),
        NodeKind::Group => n.children.iter().any(|c| subtree_has_visible(c, filter)),
    }
}

pub fn flatten(tree: &Tree, collapsed: &HashSet<String>, filter: Filter) -> Vec<Row> {
    let mut rows = Vec::new();
    for chain in &tree.chains {
        if !chain
            .children
            .iter()
            .any(|n| subtree_has_visible(n, filter))
        {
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
        let keep = match n.kind {
            NodeKind::Group => subtree_has_visible(n, filter),
            NodeKind::Task => filter.accepts(n.mark.as_ref()),
        };
        if !keep {
            continue;
        }
        out.push(Row {
            chain: chain.to_string(),
            line: n.line,
            depth,
            id: n.id.as_ref().map(|i| i.0.clone()),
            kind: n.kind,
            mark: n.mark.clone(),
            text: n.text.clone(),
            is_chain: false,
        });
        if !collapsed.contains(&key_of(chain, n.line)) {
            push_nodes(out, chain, &n.children, depth + 1, collapsed, filter);
        }
    }
}

pub fn clamp_cursor(len: usize, cursor: usize) -> usize {
    cursor.min(len.saturating_sub(1))
}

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

pub fn has_following_child(rows: &[Row], idx: usize) -> bool {
    idx + 1 < rows.len() && rows[idx + 1].depth > rows[idx].depth
}

/* ---------- Tests ---------- */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Chain, NodeId};
    use crate::protocol::{CoordinatorHandoffDto, Frame};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use index::{FilterCriteria, GroupMode, IndexedTree, KnownMark, StatusFilter};
    use state::{FocusPane, TextInput};

    fn sample_snapshot() -> serde_json::Value {
        serde_json::json!({
            "meta": {
                "title": "Work Roadmap",
                "path": "/tmp/roadmap.md",
                "vault_name": "obsidian",
            },
            "machines": [
                { "label": "boe", "target": "user@boe", "enabled": true, "reachable": true }
            ],
            "projects": [
                { "slug": "nix-hm", "summary": "Home Manager dotfiles" },
                { "slug": "ovis", "summary": "Web terminal" }
            ],
            "tree": {
                "title": "Work Roadmap",
                "line_count": 20,
                "chains": [
                    {
                        "title": "Migration",
                        "line": 1,
                        "children": [
                            {
                                "id": "r1",
                                "kind": "Task",
                                "line": 2,
                                "indent": "",
                                "text": "Coordinator task",
                                "mark": "Started",
                                "children": [
                                    {
                                        "id": "r2",
                                        "kind": "Task",
                                        "line": 3,
                                        "indent": "  ",
                                        "text": "Subtask done",
                                        "mark": "Done",
                                        "children": []
                                    },
                                    {
                                        "id": "r3",
                                        "kind": "Task",
                                        "line": 4,
                                        "indent": "  ",
                                        "text": "Cancelled noise",
                                        "mark": "Cancelled",
                                        "children": []
                                    }
                                ]
                            }
                        ]
                    },
                    {
                        "title": "Torch 2.15",
                        "line": 8,
                        "children": [
                            {
                                "id": null,
                                "kind": "Group",
                                "line": 9,
                                "indent": "",
                                "text": "Compiler fixes",
                                "mark": null,
                                "children": [
                                    {
                                        "id": "r4",
                                        "kind": "Task",
                                        "line": 10,
                                        "indent": "  ",
                                        "text": "!!! Fix inductor crash",
                                        "mark": "Blocked",
                                        "children": []
                                    }
                                ]
                            }
                        ]
                    }
                ]
            },
            "node_summaries": {
                "r1": {
                    "own_project": "nix-hm",
                    "comment_count": 2,
                    "run_count": 1,
                    "handoff_count": 2,
                    "latest_handoff": {
                        "id": 12,
                        "node_id": "r1",
                        "project": "nix-hm",
                        "pane_id": "w1:p9",
                        "machine": null,
                        "created_at": "2026-12-11T09:30:00Z"
                    },
                    "has_description": true
                },
                "r4": {
                    "own_project": "ovis",
                    "comment_count": 0,
                    "run_count": 0,
                    "handoff_count": 0,
                    "has_description": false
                }
            }
        })
    }

    fn test_app() -> App {
        let mut app = App::default();
        app.tree = IndexedTree::from_snapshot_value(&sample_snapshot()).unwrap();
        app.rebuild_views();
        app
    }

    fn rendered(app: &mut App, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| render::draw(f, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn mock_client(
        steps: Vec<(serde_json::Value, Frame)>,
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
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for (expected, reply) in steps {
                let line = loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if req["type"] != "hello" {
                        break line;
                    }
                    let hello = Frame::ok(
                        21,
                        serde_json::json!({
                            "server": "roadboard",
                            "protocol": crate::protocol::PROTOCOL_VERSION,
                            "capabilities": [
                                crate::protocol::COORDINATOR_CAPABILITY,
                                crate::protocol::WEB_SNAPSHOT_CAPABILITY,
                            ],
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

    #[test]
    fn text_input_edits_unicode_and_scrolls_cursor() {
        let mut input = TextInput::new("a中文z");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        input.handle_key(key(KeyCode::Left));
        input.handle_key(key(KeyCode::Left));
        input.handle_key(key(KeyCode::Char('新')));
        assert_eq!(input.text, "a中新文z");
        input.handle_key(key(KeyCode::Delete));
        assert_eq!(input.text, "a中新z");
        input.handle_key(key(KeyCode::Backspace));
        assert_eq!(input.text, "a中z");

        let mut wide = TextInput::new("0123456789中文");
        let (vis, col) = wide.visible(8);
        assert_eq!(vis, "789中文");
        assert_eq!(col, 7);
        wide.cursor = 2;
        assert_eq!(wide.visible(8), ("01234567".into(), 2));
    }

    #[test]
    fn indexed_tree_inherits_project_and_rolls_up_excluding_cancelled() {
        let app = test_app();
        // Stats: r1 Started, r2 Done, r3 Cancelled, r4 Blocked => 1 done of 3 non-cancelled.
        assert_eq!(app.tree.stats.total, 4);
        assert_eq!(app.tree.stats.done, 1);
        assert_eq!(app.tree.stats.active, 2);
        assert_eq!(app.tree.stats.cancelled, 1);
        assert_eq!(app.tree.stats.non_cancelled, 3);

        // r2 inherits nix-hm from r1.
        let (_, r2) = app.tree.node_by_key("r2").unwrap();
        assert_eq!(r2.effective_project.as_deref(), Some("nix-hm"));
        assert_eq!(r2.project_inherited_from.as_deref(), Some("r1"));

        // Migration chain rollup: 1 done / 2 non-cancelled (r3 cancelled excluded).
        let (c0_idx, _) = app.tree.node_by_key("c:0").unwrap();
        let rollup = app.tree.rollup(c0_idx);
        assert_eq!(rollup.done, 1);
        assert_eq!(rollup.non_cancelled, 2);
        assert_eq!(rollup.cancelled, 1);
    }

    #[test]
    fn filters_preserve_ancestors_and_status_grouping_lists_sections() {
        let mut app = test_app();
        app.filter = FilterCriteria {
            status: StatusFilter::Mark(KnownMark::Blocked),
            chain_index: None,
            project: None,
        };
        app.rebuild_views();
        let texts: Vec<&str> = app
            .entries
            .iter()
            .filter_map(|e| match e {
                index::TreeEntry::Node(r) => Some(app.tree.nodes[r.node_idx].text.as_str()),
                _ => None,
            })
            .collect();
        // Ancestors (Torch 2.15 -> Compiler fixes) stay visible to frame r4.
        assert_eq!(
            texts,
            vec!["Torch 2.15", "Compiler fixes", "!!! Fix inductor crash"]
        );

        app.filter.clear();
        app.group_mode = GroupMode::Status;
        app.rebuild_views();
        let headers: Vec<KnownMark> = app
            .entries
            .iter()
            .filter_map(|e| match e {
                index::TreeEntry::StatusHeader { mark, .. } => Some(*mark),
                _ => None,
            })
            .collect();
        assert_eq!(
            headers,
            vec![
                KnownMark::Started,
                KnownMark::Blocked,
                KnownMark::Done,
                KnownMark::Cancelled
            ]
        );
    }

    #[test]
    fn fuzzy_search_ranks_and_reveal_clears_conflicting_filter() {
        let mut app = test_app();
        let hits = app.tree.search("inductor", 10);
        assert!(!hits.is_empty());
        assert_eq!(app.tree.nodes[hits[0].node_idx].id.as_deref(), Some("r4"));

        // Filter to Done only, then reveal r4 (Blocked) — filter auto-clears!
        app.filter.status = StatusFilter::Mark(KnownMark::Done);
        app.rebuild_views();
        app.reveal_key("r4");
        assert!(!app.filter.is_active());
        assert_eq!(app.selected_key.as_deref(), Some("r4"));
    }

    #[test]
    fn responsive_3pane_renders_cleanly_across_widths() {
        let mut app = test_app();
        let wide = rendered(&mut app, 130, 34);
        assert!(wide.contains("Roadboard"));
        assert!(wide.contains("Filters"));
        assert!(wide.contains("Inspector"));
        assert!(wide.contains("Coordinator task"));
        assert!(wide.contains("2 history"));
        assert!(wide.contains("1/3"));

        // Narrow terminal hides rail & inspector gracefully without panicking.
        let narrow = rendered(&mut app, 64, 20);
        assert!(narrow.contains("Coordinator task"));
        assert!(!narrow.contains("Filters"));
    }

    #[test]
    fn coordinator_history_chooser_matches_acceptance_contract() {
        let mut app = test_app();
        let h_latest = CoordinatorHandoffDto {
            id: 20,
            node_id: "r1".into(),
            project: "nix-hm".into(),
            pane_id: "w1:p9".into(),
            machine: None,
            created_at: "2026-12-11T10:00:00Z".into(),
            socket: None,
            session_id: None,
        };
        let h_first = CoordinatorHandoffDto {
            id: 10,
            node_id: "r1".into(),
            project: "nix-hm".into(),
            pane_id: "w1:p2".into(),
            machine: None,
            created_at: "2026-12-11T09:00:00Z".into(),
            socket: None,
            session_id: None,
        };

        let (mut client, server) = mock_client(vec![
            (
                serde_json::json!({ "type": "get_node_bundle", "id": "r1", "probe_binding": false }),
                Frame::ok(34, serde_json::json!({ "id": "r1", "comments": [], "runs": [], "handoffs": [] })),
            ),
            (
                serde_json::json!({ "type": "list_coordinator_handoffs", "id": "r1" }),
                Frame::ok(32, serde_json::json!({ "handoffs": [h_latest, h_first] })),
            ),
            (
                serde_json::json!({ "type": "focus_coordinator", "id": "r1", "handoff_id": 10 }),
                Frame::ok(31, serde_json::json!({ "pane_id": "w1:p2", "project": "nix-hm" })),
            ),
        ]);

        let backend = ratatui::backend::TestBackend::new(120, 30);
        let _ = backend;
        // Simulate j -> J -> inspect chooser -> j -> Enter
        let mut dummy_term = ratatui::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(io::stdout()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 120, 30)),
            },
        )
        .unwrap();

        let press = |c| KeyEvent::new(c, KeyModifiers::NONE);
        actions::handle_key(&mut dummy_term, &mut client, &mut app, press(KeyCode::Char('j')), 120).unwrap();
        assert_eq!(app.selected_key.as_deref(), Some("r1"));
        actions::handle_key(&mut dummy_term, &mut client, &mut app, press(KeyCode::Char('J')), 120).unwrap();

        let screen = rendered(&mut app, 120, 30);
        assert!(screen.contains("choose a delivery to focus"));
        assert!(screen.find("w1:p9").unwrap() < screen.find("w1:p2").unwrap());

        actions::handle_key(&mut dummy_term, &mut client, &mut app, press(KeyCode::Char('j')), 120).unwrap();
        actions::handle_key(&mut dummy_term, &mut client, &mut app, press(KeyCode::Enter), 120).unwrap();
        assert!(app.overlay.is_none());
        assert!(app.status.contains("w1:p2"));
        server.join().unwrap();
    }

    #[test]
    fn ovis_status_hotkeys_match_0_through_6() {
        assert_eq!(KnownMark::from_hotkey('0'), Some(KnownMark::Open));
        assert_eq!(KnownMark::from_hotkey('1'), Some(KnownMark::Ready));
        assert_eq!(KnownMark::from_hotkey('2'), Some(KnownMark::Started));
        assert_eq!(KnownMark::from_hotkey('3'), Some(KnownMark::Review));
        assert_eq!(KnownMark::from_hotkey('4'), Some(KnownMark::Blocked));
        assert_eq!(KnownMark::from_hotkey('5'), Some(KnownMark::Done));
        assert_eq!(KnownMark::from_hotkey('6'), Some(KnownMark::Cancelled));
    }

    #[test]
    fn tab_cycles_visible_panes() {
        let mut app = test_app();
        assert_eq!(app.focus, FocusPane::Tree);
        let (mut client, server) = mock_client(vec![]);
        let mut dummy_term = ratatui::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(io::stdout()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 130, 30)),
            },
        )
        .unwrap();
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        actions::handle_key(&mut dummy_term, &mut client, &mut app, tab, 130).unwrap();
        assert_eq!(app.focus, FocusPane::Inspector);
        actions::handle_key(&mut dummy_term, &mut client, &mut app, tab, 130).unwrap();
        assert_eq!(app.focus, FocusPane::Rail);
        actions::handle_key(&mut dummy_term, &mut client, &mut app, tab, 130).unwrap();
        assert_eq!(app.focus, FocusPane::Tree);
        server.join().unwrap();
    }

    #[test]
    fn legacy_flatten_and_wrap_helpers_still_work() {
        let tree = Tree {
            title: Some("Demo".into()),
            line_count: 3,
            chains: vec![Chain {
                title: "C".into(),
                line: 0,
                children: vec![Node {
                    id: Some(NodeId("r1".into())),
                    kind: NodeKind::Task,
                    line: 1,
                    indent: String::new(),
                    text: "One".into(),
                    mark: Some(Mark::Open),
                    children: vec![],
                }],
            }],
        };
        let rows = flatten(&tree, &HashSet::new(), Filter::Active);
        assert_eq!(rows.len(), 2);
        assert_eq!(wrap_visual("中文测试", 4), vec!["中文", "测试"]);
    }
}
