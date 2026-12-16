//! Keyboard, mouse, and daemon RPC action handlers for the Roadboard TUI.

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use std::io;

use crate::client::Client;
use crate::editor::Draft;
use crate::error::RoadResult;
use crate::model::NodeKind;
use crate::protocol::{
    CommentDto, CommentReq, CoordinatorHandoffDto, DispatchReq, NodeTarget, Request, RunDto,
    TreeSnapshot,
};

use super::index::{
    ALL_MARKS, IndexedKind, IndexedTree, KnownMark, NodeBundleDto, NodeDetailDto,
    strip_desc_heading,
};
use super::state::{
    App, ClickAction, DispatchModal, FocusPane, HandoffModal, InlineBar, Overlay, PickerOption,
    PromptPreview, TextInput, WorkspaceItem, rect_contains,
};

pub fn refresh_snapshot(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let tree = match client.call(&Request::GetBoardSnapshot) {
        Ok(val) => IndexedTree::from_snapshot_value(&val)?,
        Err(_) => {
            // Backwards-compatible fallback for older daemons.
            let val = client.call(&Request::GetTree)?;
            let handoffs: Vec<CoordinatorHandoffDto> = val
                .get("coordinator_handoffs")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let snap: TreeSnapshot = serde_json::from_value(val)?;
            IndexedTree::from_tree_snapshot(snap.tree, snap.path, handoffs)
        }
    };
    app.tree = tree;
    app.bundles.clear();
    app.bundle_error = None;
    app.rebuild_views();
    ensure_selected_bundle(client, app);
    Ok(())
}

pub fn ensure_selected_bundle(client: &mut Client, app: &mut App) {
    let Some((_, node)) = app.selected_node() else {
        return;
    };
    let Some(id) = node.id.clone() else {
        return;
    };
    if app.bundles.contains_key(&id) {
        return;
    }
    match fetch_node_bundle(client, &id) {
        Ok(bundle) => {
            app.bundles.insert(id, bundle);
            app.bundle_error = None;
        }
        Err(e) => {
            app.bundle_error = Some(e.to_string());
        }
    }
}

fn fetch_node_bundle(client: &mut Client, id: &str) -> RoadResult<NodeBundleDto> {
    match client.call(&Request::GetNodeBundle {
        id: id.to_string(),
        probe_binding: false,
    }) {
        Ok(val) => Ok(serde_json::from_value(val)?),
        Err(_) => {
            // Fallback for older daemons.
            let detail = client.call(&Request::GetDetail { id: id.to_string() }).ok();
            let comments: Vec<CommentDto> = client
                .call(&Request::ListComments { id: id.to_string() })
                .ok()
                .and_then(|v| v.get("comments").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let runs: Vec<RunDto> = client
                .call(&Request::ListRuns { id: id.to_string() })
                .ok()
                .and_then(|v| v.get("runs").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let handoffs: Vec<CoordinatorHandoffDto> = client
                .call(&Request::ListCoordinatorHandoffs { id: id.to_string() })
                .ok()
                .and_then(|v| v.get("handoffs").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let detail_dto = detail.map(|v| NodeDetailDto {
                path: v["path"].as_str().unwrap_or_default().to_string(),
                exists: v["exists"].as_bool().unwrap_or(false),
                content: v["content"].as_str().unwrap_or_default().to_string(),
                frontmatter: Default::default(),
                description: v["description"].as_str().map(str::to_string),
            });
            Ok(NodeBundleDto {
                id: id.to_string(),
                detail: detail_dto,
                comments,
                runs,
                handoffs,
                binding: None,
            })
        }
    }
}

fn run_in_editor(
    terminal: &mut ratatui::DefaultTerminal,
    initial: &str,
) -> RoadResult<Option<String>> {
    let draft = Draft::new(initial)?;
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    let edited = draft.edit();
    *terminal = ratatui::init();
    let _ = execute!(io::stdout(), EnableMouseCapture);
    edited
}

fn target_for_selected(app: &App) -> Option<NodeTarget> {
    let (_, node) = app.selected_node()?;
    if let Some(id) = &node.id {
        Some(NodeTarget::Id(id.clone()))
    } else if node.kind != IndexedKind::Chain {
        Some(NodeTarget::Line {
            chain: node.chain_title.clone(),
            line: node.line0,
        })
    } else {
        None
    }
}

/// Ensure the currently selected task/group has a stable `rN` id, minting one if absent.
fn ensure_selected_id(client: &mut Client, app: &mut App) -> RoadResult<Option<String>> {
    let Some((_, node)) = app.selected_node() else {
        return Ok(None);
    };
    if let Some(id) = &node.id {
        return Ok(Some(id.clone()));
    }
    if node.kind == IndexedKind::Chain {
        return Ok(None);
    }
    let target = NodeTarget::Line {
        chain: node.chain_title.clone(),
        line: node.line0,
    };
    let res = client.call(&Request::OpenDetail { target })?;
    let id = res["id"].as_str().map(str::to_string);
    if let Some(ref minted) = id {
        refresh_snapshot(client, app)?;
        app.reveal_key(minted);
        ensure_selected_bundle(client, app);
    }
    Ok(id)
}

/* ---------- Main Key Dispatcher ---------- */

pub fn handle_key(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
    key: KeyEvent,
    term_width: u16,
) -> RoadResult<bool> {
    if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
        return Ok(false);
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        return Ok(true);
    }

    // 1. Active modal overlay takes priority.
    if app.overlay.is_some() {
        return handle_overlay_key(terminal, client, app, key);
    }

    // 2. Active inline composition bar takes priority.
    if app.inline_bar.is_some() {
        return handle_inline_bar_key(client, app, key);
    }

    // 3. Global workspace shortcuts.
    if ctrl && key.code == KeyCode::Char('k') {
        open_palette(app);
        return Ok(false);
    }
    match key.code {
        KeyCode::Char('q') => return Ok(true),
        KeyCode::Char('/') => {
            open_palette(app);
            return Ok(false);
        }
        KeyCode::Char('?') => {
            app.overlay = Some(Overlay::Help { scroll: 0 });
            return Ok(false);
        }
        KeyCode::Char('[') => {
            let currently = app.rail_visible(term_width);
            app.rail_pref = Some(!currently);
            if currently && app.focus == FocusPane::Rail {
                app.focus = FocusPane::Tree;
            }
            return Ok(false);
        }
        KeyCode::Char(']') => {
            let currently = app.inspector_visible(term_width);
            app.inspector_pref = Some(!currently);
            if currently && app.focus == FocusPane::Inspector {
                app.focus = FocusPane::Tree;
            }
            return Ok(false);
        }
        KeyCode::Tab => {
            cycle_focus(app, term_width, true);
            return Ok(false);
        }
        KeyCode::BackTab => {
            cycle_focus(app, term_width, false);
            return Ok(false);
        }
        KeyCode::Char('v') => {
            app.group_mode = app.group_mode.toggle();
            app.rebuild_views();
            ensure_selected_bundle(client, app);
            app.set_status(format!(
                "Grouping: {}",
                match app.group_mode {
                    super::index::GroupMode::Hierarchy => "Hierarchy",
                    super::index::GroupMode::Status => "Status",
                }
            ));
            return Ok(false);
        }
        KeyCode::Char('r') => {
            refresh_snapshot(client, app)?;
            app.set_status("Refreshed");
            return Ok(false);
        }
        KeyCode::Char('F') => {
            if app.filter.is_active() {
                app.filter.clear();
                app.rebuild_views();
                ensure_selected_bundle(client, app);
                app.set_status("Cleared all filters");
            }
            return Ok(false);
        }
        _ => {}
    }

    // 4. Pane-specific navigation.
    match app.focus {
        FocusPane::Rail => match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                app.move_rail_cursor(1);
                return Ok(false);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                app.move_rail_cursor(-1);
                return Ok(false);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let idx = app.rail_cursor;
                app.apply_rail_item(idx);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Esc => {
                app.focus = FocusPane::Tree;
                return Ok(false);
            }
            _ => {}
        },
        FocusPane::Inspector => match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                app.inspector_scroll = app.inspector_scroll.saturating_add(1);
                return Ok(false);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                app.inspector_scroll = app.inspector_scroll.saturating_sub(1);
                return Ok(false);
            }
            KeyCode::PageDown => {
                app.inspector_scroll = app.inspector_scroll.saturating_add(10);
                return Ok(false);
            }
            KeyCode::PageUp => {
                app.inspector_scroll = app.inspector_scroll.saturating_sub(10);
                return Ok(false);
            }
            KeyCode::Char('d') if ctrl => {
                app.inspector_scroll = app.inspector_scroll.saturating_add(10);
                return Ok(false);
            }
            KeyCode::Char('u') if ctrl => {
                app.inspector_scroll = app.inspector_scroll.saturating_sub(10);
                return Ok(false);
            }
            KeyCode::Char('g') => {
                app.inspector_scroll = 0;
                return Ok(false);
            }
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Esc => {
                app.focus = FocusPane::Tree;
                return Ok(false);
            }
            _ => {}
        },
        FocusPane::Tree => match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                app.move_tree_selection(1);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                app.move_tree_selection(-1);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::PageDown => {
                app.move_tree_selection(10);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::PageUp => {
                app.move_tree_selection(-10);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::Char('d') if ctrl => {
                app.move_tree_selection(10);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::Char('u') if ctrl => {
                app.move_tree_selection(-10);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::Char('g') => {
                app.move_tree_to_edge(true);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::Char('G') => {
                app.move_tree_to_edge(false);
                ensure_selected_bundle(client, app);
                return Ok(false);
            }
            KeyCode::Char('h') | KeyCode::Left => {
                if let Some((_, node)) = app.selected_node() {
                    let key_s = node.key.clone();
                    let has_kids = !node.children.is_empty();
                    let parent = node.parent;
                    if has_kids && !app.collapsed.contains(&key_s) && !app.filter.is_active() {
                        app.toggle_fold(&key_s);
                    } else if let Some(pidx) = parent {
                        let pkey = app.tree.nodes[pidx].key.clone();
                        app.select_key(pkey);
                        ensure_selected_bundle(client, app);
                    }
                }
                return Ok(false);
            }
            KeyCode::Char('l') | KeyCode::Right => {
                if let Some((_, node)) = app.selected_node() {
                    let key_s = node.key.clone();
                    let has_kids = !node.children.is_empty();
                    if has_kids && app.collapsed.contains(&key_s) && !app.filter.is_active() {
                        app.toggle_fold(&key_s);
                    } else {
                        app.inspector_pref = Some(true);
                        app.focus = FocusPane::Inspector;
                    }
                }
                return Ok(false);
            }
            KeyCode::Char(' ') => {
                if let Some((_, node)) = app.selected_node() {
                    if !node.children.is_empty() && !app.filter.is_active() {
                        let key_s = node.key.clone();
                        app.toggle_fold(&key_s);
                    }
                }
                return Ok(false);
            }
            KeyCode::Enter => {
                if let Some((_, node)) = app.selected_node() {
                    if node.kind != IndexedKind::Task && !node.children.is_empty() && !app.filter.is_active() {
                        let key_s = node.key.clone();
                        app.toggle_fold(&key_s);
                    } else {
                        app.inspector_pref = Some(true);
                        app.focus = FocusPane::Inspector;
                        ensure_selected_bundle(client, app);
                    }
                }
                return Ok(false);
            }
            KeyCode::Char('z') => {
                app.collapse_all();
                return Ok(false);
            }
            KeyCode::Char('Z') => {
                app.expand_all();
                return Ok(false);
            }
            KeyCode::Char('f') => {
                app.rail_pref = Some(true);
                app.focus = FocusPane::Rail;
                return Ok(false);
            }
            KeyCode::Esc => {
                if app.filter.is_active() {
                    app.filter.clear();
                    app.rebuild_views();
                    ensure_selected_bundle(client, app);
                    app.set_status("Cleared filters");
                }
                return Ok(false);
            }
            _ => {}
        },
    }

    // 5. Shared node action keys (work identically from Tree and Inspector!).
    if matches!(app.focus, FocusPane::Tree | FocusPane::Inspector) {
        match key.code {
            KeyCode::Char('x') => toggle_done(client, app)?,
            KeyCode::Char('s') => open_status_picker(app),
            KeyCode::Char('a') => start_add_task(client, app, false)?,
            KeyCode::Char('A') => start_add_task(client, app, true)?,
            KeyCode::Char('T') => start_add_chain(app),
            KeyCode::Char('e') => start_rename(app),
            KeyCode::Char('E') => edit_title_in_editor(terminal, client, app)?,
            KeyCode::Char('n') => edit_notes_in_editor(terminal, client, app)?,
            KeyCode::Char('o') => open_detail_obsidian(client, app)?,
            KeyCode::Char('c') => start_comment(client, app)?,
            KeyCode::Char('p') => open_bind_project(client, app)?,
            KeyCode::Char('m') => open_bind_machine(client, app)?,
            KeyCode::Char('w') => start_bind_cwd(client, app)?,
            KeyCode::Char('C') => open_handoff_modal(client, app)?,
            KeyCode::Char('R') => open_dispatch_modal(client, app)?,
            KeyCode::Char('J') => focus_or_choose_coordinator(client, app)?,
            KeyCode::Char('d') if !ctrl => soft_delete_selected(client, app)?,
            KeyCode::Char('D') => start_hard_delete(app),
            KeyCode::Char(ch) if !ctrl => {
                if let Some(mark) = KnownMark::from_hotkey(ch) {
                    set_mark(client, app, mark)?;
                }
            }
            _ => {}
        }
    }

    Ok(false)
}

fn cycle_focus(app: &mut App, term_width: u16, forward: bool) {
    let mut panes = Vec::new();
    if app.rail_visible(term_width) {
        panes.push(FocusPane::Rail);
    }
    panes.push(FocusPane::Tree);
    if app.inspector_visible(term_width) {
        panes.push(FocusPane::Inspector);
    }
    if panes.len() <= 1 {
        app.focus = FocusPane::Tree;
        return;
    }
    let idx = panes.iter().position(|&p| p == app.focus).unwrap_or(0);
    let next = if forward {
        (idx + 1) % panes.len()
    } else {
        (idx + panes.len() - 1) % panes.len()
    };
    app.focus = panes[next];
}

/* ---------- Mouse Dispatcher ---------- */

pub fn handle_mouse(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
    mouse: MouseEvent,
    term_width: u16,
) -> RoadResult<bool> {
    let col = mouse.column;
    let row = mouse.row;
    let shift = mouse.modifiers.contains(KeyModifiers::SHIFT);

    match mouse.kind {
        MouseEventKind::ScrollDown => {
            scroll_at(app, col, row, 3);
            return Ok(false);
        }
        MouseEventKind::ScrollUp => {
            scroll_at(app, col, row, -3);
            return Ok(false);
        }
        MouseEventKind::Down(MouseButton::Left) => {}
        _ => return Ok(false),
    }

    // If an overlay is open, check overlay hit targets or click-outside to dismiss.
    if app.overlay.is_some() {
        if let Some(action) = app.hits.hit(col, row).cloned() {
            return execute_click(terminal, client, app, action, term_width, shift);
        }
        if let Some(rect) = app.hits.overlay_rect {
            if !rect_contains(rect, col, row) {
                if !matches!(app.overlay, Some(Overlay::IdPrompt { .. })) {
                    app.overlay = None;
                }
            }
        }
        return Ok(false);
    }

    if let Some(action) = app.hits.hit(col, row).cloned() {
        return execute_click(terminal, client, app, action, term_width, shift);
    }

    // Clicking empty space in a pane focuses that pane.
    if app.hits.rail_rect.is_some_and(|r| rect_contains(r, col, row)) {
        app.focus = FocusPane::Rail;
    } else if app.hits.tree_rect.is_some_and(|r| rect_contains(r, col, row)) {
        app.focus = FocusPane::Tree;
    } else if app
        .hits
        .inspector_rect
        .is_some_and(|r| rect_contains(r, col, row))
    {
        app.focus = FocusPane::Inspector;
    }
    Ok(false)
}

fn scroll_at(app: &mut App, col: u16, row: u16, delta: isize) {
    if let Some(overlay) = &mut app.overlay {
        match overlay {
            Overlay::Palette { cursor, .. } => {
                if delta > 0 {
                    *cursor = cursor.saturating_add(1);
                } else {
                    *cursor = cursor.saturating_sub(1);
                }
            }
            Overlay::Help { scroll } => {
                *scroll = add_scroll(*scroll, delta);
            }
            Overlay::Handoff(m) => {
                if let Some(p) = &mut m.preview {
                    p.scroll = add_scroll(p.scroll, delta);
                } else if !m.projects.is_empty() {
                    m.cursor = move_idx(m.cursor, m.projects.len(), delta.signum());
                }
            }
            Overlay::Dispatch(m) => {
                if let Some(p) = &mut m.preview {
                    p.scroll = add_scroll(p.scroll, delta);
                } else if !m.workspaces.is_empty() {
                    m.ws_cursor = move_idx(m.ws_cursor, m.workspaces.len(), delta.signum());
                }
            }
            Overlay::CoordinatorHistory { items, cursor, .. } => {
                if !items.is_empty() {
                    *cursor = move_idx(*cursor, items.len(), delta.signum());
                }
            }
            Overlay::BindProject { items, cursor, .. }
            | Overlay::BindMachine { items, cursor, .. } => {
                if !items.is_empty() {
                    *cursor = move_idx(*cursor, items.len(), delta.signum());
                }
            }
            _ => {}
        }
        return;
    }

    if app.hits.rail_rect.is_some_and(|r| rect_contains(r, col, row)) {
        app.rail_scroll = add_scroll(app.rail_scroll, delta);
    } else if app
        .hits
        .inspector_rect
        .is_some_and(|r| rect_contains(r, col, row))
    {
        app.inspector_scroll = add_scroll(app.inspector_scroll, delta);
    } else if app.hits.tree_rect.is_some_and(|r| rect_contains(r, col, row)) {
        app.tree_scroll = add_scroll(app.tree_scroll, delta);
    }
}

fn add_scroll(cur: u16, delta: isize) -> u16 {
    if delta >= 0 {
        cur.saturating_add(delta as u16)
    } else {
        cur.saturating_sub(delta.unsigned_abs() as u16)
    }
}

fn move_idx(cur: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    if delta < 0 {
        cur.saturating_sub(delta.unsigned_abs())
    } else {
        (cur + delta as usize).min(len - 1)
    }
}

fn execute_click(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
    action: ClickAction,
    term_width: u16,
    shift: bool,
) -> RoadResult<bool> {
    match action {
        ClickAction::ToggleRail => {
            let cur = app.rail_visible(term_width);
            app.rail_pref = Some(!cur);
            if cur && app.focus == FocusPane::Rail {
                app.focus = FocusPane::Tree;
            }
        }
        ClickAction::ToggleInspector => {
            let cur = app.inspector_visible(term_width);
            app.inspector_pref = Some(!cur);
            if cur && app.focus == FocusPane::Inspector {
                app.focus = FocusPane::Tree;
            }
        }
        ClickAction::SetGroupMode(mode) => {
            if app.group_mode != mode {
                app.group_mode = mode;
                app.rebuild_views();
                ensure_selected_bundle(client, app);
            }
        }
        ClickAction::OpenPalette => open_palette(app),
        ClickAction::Refresh => {
            refresh_snapshot(client, app)?;
            app.set_status("Refreshed");
        }
        ClickAction::OpenHelp => {
            app.overlay = Some(Overlay::Help { scroll: 0 });
        }
        ClickAction::ClearStatusFilter => {
            app.filter.status = super::index::StatusFilter::All;
            app.rebuild_views();
            ensure_selected_bundle(client, app);
        }
        ClickAction::ClearChainFilter => {
            app.filter.chain_index = None;
            app.rebuild_views();
            ensure_selected_bundle(client, app);
        }
        ClickAction::ClearProjectFilter => {
            app.filter.project = None;
            app.rebuild_views();
            ensure_selected_bundle(client, app);
        }
        ClickAction::ClearAllFilters => {
            app.filter.clear();
            app.rebuild_views();
            ensure_selected_bundle(client, app);
        }
        ClickAction::SelectRailItem(idx) => {
            app.focus = FocusPane::Rail;
            app.apply_rail_item(idx);
            ensure_selected_bundle(client, app);
        }
        ClickAction::SelectTreeNode(key) => {
            app.focus = FocusPane::Tree;
            app.select_key(key);
            ensure_selected_bundle(client, app);
        }
        ClickAction::ToggleFold(key) => {
            app.focus = FocusPane::Tree;
            app.select_key(key.clone());
            if !app.filter.is_active() {
                app.toggle_fold(&key);
            }
            ensure_selected_bundle(client, app);
        }
        ClickAction::OpenStatusPicker { key, shift_toggle } => {
            app.focus = FocusPane::Tree;
            app.select_key(key);
            ensure_selected_bundle(client, app);
            if shift || shift_toggle {
                toggle_done(client, app)?;
            } else {
                open_status_picker(app);
            }
        }
        ClickAction::QuickAddTask => start_add_task(client, app, false)?,
        ClickAction::QuickAddChain => start_add_chain(app),
        ClickAction::ExpandAll => app.expand_all(),
        ClickAction::CollapseAll => app.collapse_all(),
        ClickAction::SetMark { node_id, mark } => {
            app.reveal_key(&node_id);
            set_mark(client, app, mark)?;
        }
        ClickAction::JumpNode(key) => {
            app.reveal_key(&key);
            ensure_selected_bundle(client, app);
        }
        ClickAction::StartRename => start_rename(app),
        ClickAction::EditNotes => edit_notes_in_editor(terminal, client, app)?,
        ClickAction::OpenBindProject => open_bind_project(client, app)?,
        ClickAction::OpenBindMachine => open_bind_machine(client, app)?,
        ClickAction::StartBindCwd => start_bind_cwd(client, app)?,
        ClickAction::StartAddSubtask => start_add_task(client, app, true)?,
        ClickAction::StartHardDelete => start_hard_delete(app),
        ClickAction::OpenHandoff => open_handoff_modal(client, app)?,
        ClickAction::OpenDispatch => open_dispatch_modal(client, app)?,
        ClickAction::FocusCoordinator {
            node_id,
            handoff_id,
        } => {
            if let Some(hid) = handoff_id {
                focus_specific_coordinator(client, app, &node_id, Some(hid))?;
            } else {
                focus_or_choose_coordinator(client, app)?;
            }
        }
        ClickAction::StartComment => start_comment(client, app)?,
        ClickAction::OverlaySelectRow(idx) => {
            return handle_overlay_click_row(client, app, idx);
        }
        ClickAction::OverlayConfirm => {
            return handle_overlay_key(
                terminal,
                client,
                app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            );
        }
        ClickAction::OverlayTogglePreview => {
            return handle_overlay_key(
                terminal,
                client,
                app,
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            );
        }
        ClickAction::OverlayClose => {
            app.overlay = None;
        }
    }
    Ok(false)
}

/* ---------- Overlay Handlers ---------- */

fn handle_overlay_click_row(
    client: &mut Client,
    app: &mut App,
    idx: usize,
) -> RoadResult<bool> {
    let Some(overlay) = app.overlay.take() else {
        return Ok(false);
    };
    match overlay {
        Overlay::Palette { input, .. } => {
            let hits = app.tree.search(&input.text, 60);
            if let Some(hit) = hits.get(idx) {
                let key = app.tree.nodes[hit.node_idx].key.clone();
                app.reveal_key(&key);
                app.focus = FocusPane::Tree;
                ensure_selected_bundle(client, app);
            }
        }
        Overlay::StatusPicker { .. } => {
            if let Some(&mark) = ALL_MARKS.get(idx) {
                set_mark(client, app, mark)?;
            }
        }
        Overlay::BindProject { node_id, items, .. } => {
            if let Some(opt) = items.get(idx) {
                apply_bind_project(client, app, &node_id, opt.value.as_deref())?;
            }
        }
        Overlay::BindMachine { node_id, items, .. } => {
            if let Some(opt) = items.get(idx) {
                apply_bind_machine(client, app, &node_id, opt.value.as_deref())?;
            }
        }
        Overlay::Handoff(mut m) => {
            if idx < m.projects.len() {
                m.cursor = idx;
                m.editing_note = false;
            }
            app.overlay = Some(Overlay::Handoff(m));
        }
        Overlay::Dispatch(mut m) => {
            if idx < m.workspaces.len() {
                m.ws_cursor = idx;
                m.editing_note = false;
            }
            app.overlay = Some(Overlay::Dispatch(m));
        }
        Overlay::CoordinatorHistory {
            node_id, items, ..
        } => {
            if let Some(item) = items.get(idx) {
                let hid = item.id;
                focus_specific_coordinator(client, app, &node_id, Some(hid))?;
            }
        }
        other => {
            app.overlay = Some(other);
        }
    }
    Ok(false)
}

fn handle_overlay_key(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
    key: KeyEvent,
) -> RoadResult<bool> {
    let Some(overlay) = app.overlay.take() else {
        return Ok(false);
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    match overlay {
        Overlay::IdPrompt { unnumbered } => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => match client.call(&Request::EnsureAllIds) {
                Ok(v) => {
                    let cnt = v["count"].as_u64().unwrap_or(0);
                    refresh_snapshot(client, app)?;
                    app.set_status(format!("Assigned IDs to {cnt} tasks"));
                }
                Err(e) => app.set_error(format!("{e}")),
            },
            KeyCode::Char('n') | KeyCode::Char('N') => {
                app.set_status(format!(
                    "Skipped ID assignment ({unnumbered} tasks unnumbered)"
                ));
            }
            KeyCode::Char('q') | KeyCode::Esc => return Ok(true),
            _ => app.overlay = Some(Overlay::IdPrompt { unnumbered }),
        },

        Overlay::Palette {
            mut input,
            mut cursor,
            scroll,
        } => {
            if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('k')) {
                return Ok(false);
            }
            let hits = app.tree.search(&input.text, 60);
            match key.code {
                KeyCode::Down => {
                    if !hits.is_empty() {
                        cursor = (cursor + 1).min(hits.len() - 1);
                    }
                    app.overlay = Some(Overlay::Palette {
                        input,
                        cursor,
                        scroll,
                    });
                }
                KeyCode::Char('n') if ctrl => {
                    if !hits.is_empty() {
                        cursor = (cursor + 1).min(hits.len() - 1);
                    }
                    app.overlay = Some(Overlay::Palette {
                        input,
                        cursor,
                        scroll,
                    });
                }
                KeyCode::Up => {
                    cursor = cursor.saturating_sub(1);
                    app.overlay = Some(Overlay::Palette {
                        input,
                        cursor,
                        scroll,
                    });
                }
                KeyCode::Char('p') if ctrl => {
                    cursor = cursor.saturating_sub(1);
                    app.overlay = Some(Overlay::Palette {
                        input,
                        cursor,
                        scroll,
                    });
                }
                KeyCode::Enter => {
                    if let Some(hit) = hits.get(cursor) {
                        let key_s = app.tree.nodes[hit.node_idx].key.clone();
                        app.reveal_key(&key_s);
                        app.focus = FocusPane::Tree;
                        ensure_selected_bundle(client, app);
                    }
                }
                _ => {
                    input.handle_key(key);
                    app.overlay = Some(Overlay::Palette {
                        input,
                        cursor: 0,
                        scroll: 0,
                    });
                }
            }
        }

        Overlay::StatusPicker {
            task_id,
            current,
            mut cursor,
        } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Char('j') | KeyCode::Down => {
                cursor = (cursor + 1).min(ALL_MARKS.len() - 1);
                app.overlay = Some(Overlay::StatusPicker {
                    task_id,
                    current,
                    cursor,
                });
            }
            KeyCode::Char('k') | KeyCode::Up => {
                cursor = cursor.saturating_sub(1);
                app.overlay = Some(Overlay::StatusPicker {
                    task_id,
                    current,
                    cursor,
                });
            }
            KeyCode::Enter => {
                let chosen = ALL_MARKS[cursor];
                set_mark(client, app, chosen)?;
            }
            KeyCode::Char(c) => {
                if let Some(m) = KnownMark::from_hotkey(c) {
                    set_mark(client, app, m)?;
                } else {
                    app.overlay = Some(Overlay::StatusPicker {
                        task_id,
                        current,
                        cursor,
                    });
                }
            }
            _ => {
                app.overlay = Some(Overlay::StatusPicker {
                    task_id,
                    current,
                    cursor,
                });
            }
        },

        Overlay::BindProject {
            node_id,
            items,
            mut cursor,
            scroll,
        } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Char('j') | KeyCode::Down => {
                cursor = move_idx(cursor, items.len(), 1);
                app.overlay = Some(Overlay::BindProject {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
            KeyCode::Char('k') | KeyCode::Up => {
                cursor = move_idx(cursor, items.len(), -1);
                app.overlay = Some(Overlay::BindProject {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
            KeyCode::Enter => {
                if let Some(opt) = items.get(cursor) {
                    apply_bind_project(client, app, &node_id, opt.value.as_deref())?;
                }
            }
            _ => {
                app.overlay = Some(Overlay::BindProject {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
        },

        Overlay::BindMachine {
            node_id,
            items,
            mut cursor,
            scroll,
        } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Char('j') | KeyCode::Down => {
                cursor = move_idx(cursor, items.len(), 1);
                app.overlay = Some(Overlay::BindMachine {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
            KeyCode::Char('k') | KeyCode::Up => {
                cursor = move_idx(cursor, items.len(), -1);
                app.overlay = Some(Overlay::BindMachine {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
            KeyCode::Enter => {
                if let Some(opt) = items.get(cursor) {
                    apply_bind_machine(client, app, &node_id, opt.value.as_deref())?;
                }
            }
            _ => {
                app.overlay = Some(Overlay::BindMachine {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
        },

        Overlay::Handoff(modal) => {
            handle_handoff_modal_key(terminal, client, app, modal, key)?;
        }

        Overlay::Dispatch(modal) => {
            handle_dispatch_modal_key(terminal, client, app, modal, key)?;
        }

        Overlay::CoordinatorHistory {
            node_id,
            items,
            mut cursor,
            scroll,
        } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('h') | KeyCode::Left => {}
            KeyCode::Char('j') | KeyCode::Down => {
                cursor = move_idx(cursor, items.len(), 1);
                app.overlay = Some(Overlay::CoordinatorHistory {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
            KeyCode::Char('k') | KeyCode::Up => {
                cursor = move_idx(cursor, items.len(), -1);
                app.overlay = Some(Overlay::CoordinatorHistory {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
            KeyCode::Enter => {
                if let Some(chosen) = items.get(cursor) {
                    let hid = chosen.id;
                    if let Err(e) = focus_specific_coordinator(client, app, &node_id, Some(hid)) {
                        app.set_error(format!("{e}"));
                        app.overlay = Some(Overlay::CoordinatorHistory {
                            node_id,
                            items,
                            cursor,
                            scroll,
                        });
                    }
                }
            }
            _ => {
                app.overlay = Some(Overlay::CoordinatorHistory {
                    node_id,
                    items,
                    cursor,
                    scroll,
                });
            }
        },

        Overlay::DeleteConfirm { node_id, title } => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                match client.call(&Request::DeleteTask {
                    id: node_id.clone(),
                    hard: true,
                }) {
                    Ok(v) => {
                        let lines = v["removed_lines"].as_u64().unwrap_or(0);
                        app.collapsed.clear();
                        refresh_snapshot(client, app)?;
                        app.set_status(format!("Deleted {node_id} ({lines} lines)"));
                    }
                    Err(e) => app.set_error(format!("{e}")),
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                app.set_status("Delete cancelled");
            }
            _ => {
                app.overlay = Some(Overlay::DeleteConfirm { node_id, title });
            }
        },

        Overlay::Help { mut scroll } => match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                scroll = scroll.saturating_add(1);
                app.overlay = Some(Overlay::Help { scroll });
            }
            KeyCode::Char('k') | KeyCode::Up => {
                scroll = scroll.saturating_sub(1);
                app.overlay = Some(Overlay::Help { scroll });
            }
            _ => {}
        },
    }

    Ok(false)
}

/* ---------- Inline Bar Handlers ---------- */

fn handle_inline_bar_key(
    client: &mut Client,
    app: &mut App,
    key: KeyEvent,
) -> RoadResult<bool> {
    let Some(bar) = app.inline_bar.take() else {
        return Ok(false);
    };

    match bar {
        InlineBar::AddTask {
            target_key,
            target_label,
            as_child,
            mut input,
        } => match key.code {
            KeyCode::Esc => {
                app.set_status("Add task cancelled");
            }
            KeyCode::Enter => {
                let text = input.text.trim().to_string();
                if text.is_empty() {
                    app.set_status("Task title cannot be empty");
                } else {
                    submit_add_task(client, app, &target_key, text, as_child)?;
                }
            }
            _ => {
                input.handle_key(key);
                app.inline_bar = Some(InlineBar::AddTask {
                    target_key,
                    target_label,
                    as_child,
                    input,
                });
            }
        },

        InlineBar::AddChain { title, mut input } => match key.code {
            KeyCode::Esc => {
                app.set_status("Add chain cancelled");
            }
            KeyCode::Enter => match title {
                None => {
                    let t = input.text.trim().to_string();
                    if t.is_empty() {
                        app.set_error("Chain title cannot be empty — Esc cancels");
                        app.inline_bar = Some(InlineBar::AddChain { title: None, input });
                    } else {
                        app.set_status("Optional first task (Enter creates, Esc cancels)");
                        app.inline_bar = Some(InlineBar::AddChain {
                            title: Some(t),
                            input: TextInput::default(),
                        });
                    }
                }
                Some(chain_title) => {
                    let first = input.text.trim().to_string();
                    let first_opt = (!first.is_empty()).then_some(first);
                    match client.call(&Request::AddChain {
                        title: chain_title.clone(),
                        first_task: first_opt,
                    }) {
                        Ok(v) => {
                            let new_id = v["id"].as_str().map(str::to_string);
                            app.collapsed.clear();
                            refresh_snapshot(client, app)?;
                            if let Some(id) = new_id {
                                app.reveal_key(&id);
                                ensure_selected_bundle(client, app);
                                app.set_status(format!("Added chain \"{chain_title}\" ({id})"));
                            } else {
                                if let Some(&ci) = app.tree.chain_indices.last() {
                                    let k = app.tree.nodes[ci].key.clone();
                                    app.reveal_key(&k);
                                }
                                app.set_status(format!("Added chain \"{chain_title}\""));
                            }
                        }
                        Err(e) => app.set_error(format!("{e}")),
                    }
                }
            },
            _ => {
                input.handle_key(key);
                app.inline_bar = Some(InlineBar::AddChain { title, input });
            }
        },

        InlineBar::Rename {
            mut request,
            original,
            label,
            mut input,
        } => match key.code {
            KeyCode::Esc => {
                app.set_status("Rename cancelled");
            }
            KeyCode::Enter => {
                let text = input.text.clone();
                if !save_rename(client, app, &mut request, &original, &text)? {
                    app.inline_bar = Some(InlineBar::Rename {
                        request,
                        original,
                        label,
                        input,
                    });
                }
            }
            _ => {
                input.handle_key(key);
                app.inline_bar = Some(InlineBar::Rename {
                    request,
                    original,
                    label,
                    input,
                });
            }
        },

        InlineBar::Comment { node_id, mut input } => match key.code {
            KeyCode::Esc => {
                app.set_status("Comment cancelled");
            }
            KeyCode::Enter => {
                let body = input.text.trim().to_string();
                if !body.is_empty() {
                    match client.call(&Request::Comment(CommentReq {
                        node_id: Some(node_id.clone()),
                        run_id: None,
                        body,
                    })) {
                        Ok(_) => {
                            refresh_snapshot(client, app)?;
                            app.set_status(format!("Posted comment on {node_id}"));
                        }
                        Err(e) => app.set_error(format!("{e}")),
                    }
                }
            }
            _ => {
                input.handle_key(key);
                app.inline_bar = Some(InlineBar::Comment { node_id, input });
            }
        },

        InlineBar::BindCwd {
            node_id,
            machine,
            mut input,
        } => match key.code {
            KeyCode::Esc => {
                app.set_status("Bind cwd cancelled");
            }
            KeyCode::Enter => {
                let cwd = input.text.trim().to_string();
                match client.call(&Request::BindCwd {
                    id: node_id.clone(),
                    cwd: cwd.clone(),
                    machine,
                }) {
                    Ok(_) => {
                        refresh_snapshot(client, app)?;
                        if cwd.is_empty() {
                            app.set_status(format!("Cleared cwd binding on {node_id}"));
                        } else {
                            app.set_status(format!("Bound {node_id} cwd → {cwd}"));
                        }
                    }
                    Err(e) => {
                        app.set_error(format!("{e}"));
                    }
                }
            }
            _ => {
                input.handle_key(key);
                app.inline_bar = Some(InlineBar::BindCwd {
                    node_id,
                    machine,
                    input,
                });
            }
        },
    }

    Ok(false)
}

/* ---------- Core Node Actions ---------- */

fn open_palette(app: &mut App) {
    app.overlay = Some(Overlay::Palette {
        input: TextInput::default(),
        cursor: 0,
        scroll: 0,
    });
}

fn open_status_picker(app: &mut App) {
    let Some((_, node)) = app.selected_node() else {
        return;
    };
    if node.kind != IndexedKind::Task {
        app.set_status("Only tasks have a status mark");
        return;
    }
    let current = node.mark.unwrap_or(KnownMark::Open);
    let cursor = ALL_MARKS.iter().position(|&m| m == current).unwrap_or(0);
    app.overlay = Some(Overlay::StatusPicker {
        task_id: node.id.clone().unwrap_or_else(|| node.key.clone()),
        current,
        cursor,
    });
}

fn toggle_done(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some((_, node)) = app.selected_node() else {
        return Ok(());
    };
    if node.kind != IndexedKind::Task {
        return Ok(());
    }
    let next = if node.mark == Some(KnownMark::Done) {
        KnownMark::Open
    } else {
        KnownMark::Done
    };
    set_mark(client, app, next)
}

fn set_mark(client: &mut Client, app: &mut App, mark: KnownMark) -> RoadResult<()> {
    let Some((_, node)) = app.selected_node() else {
        return Ok(());
    };
    if node.kind != IndexedKind::Task {
        app.set_status("Select a task to change status");
        return Ok(());
    }
    let Some(target) = target_for_selected(app) else {
        return Ok(());
    };
    let expected = node.raw_mark.as_ref().map(|m| m.as_char().to_string());
    match client.call(&Request::SetMark {
        target,
        mark: mark.as_wire_char().to_string(),
        expected,
        run_id: None,
    }) {
        Ok(v) => {
            let id = v["id"].as_str().map(str::to_string);
            refresh_snapshot(client, app)?;
            if let Some(id) = id {
                app.select_key(id.clone());
                ensure_selected_bundle(client, app);
                app.set_status(format!("{id} → {}", mark.label()));
            } else {
                app.set_status(format!("Status → {}", mark.label()));
            }
        }
        Err(e) => app.set_error(format!("{e}")),
    }
    Ok(())
}

fn start_add_task(client: &mut Client, app: &mut App, as_child: bool) -> RoadResult<()> {
    let Some((idx, node)) = app.selected_node() else {
        app.set_status("Add a chain first (press T)");
        return Ok(());
    };
    let target_label = if as_child {
        format!("Subtask under {}", node.id.as_deref().unwrap_or(&node.text))
    } else {
        format!("Task after {}", node.id.as_deref().unwrap_or(&node.text))
    };

    // Resolve an id-bearing target node (minting an id automatically if needed).
    let (target_key, effective_as_child) = if node.kind == IndexedKind::Chain {
        // Under a chain header, append after its last child that has an id.
        let last_id = node
            .children
            .iter()
            .rev()
            .find_map(|&c| app.tree.nodes[c].id.clone());
        if let Some(id) = last_id {
            (id, false)
        } else if let Some(&first_child) = node.children.first() {
            let child_key = app.tree.nodes[first_child].key.clone();
            app.select_key(child_key);
            if let Some(id) = ensure_selected_id(client, app)? {
                (id, false)
            } else {
                app.set_error("Chain has no tasks yet; add a task under a numbered node or press T");
                return Ok(());
            }
        } else {
            app.set_error("Empty chain — add a task in Obsidian or press T for a new chain");
            return Ok(());
        }
    } else if node.id.is_some() {
        (node.id.clone().unwrap(), as_child)
    } else {
        // Mint an ID on the selected node automatically so quick-add never stalls!
        let _ = idx;
        match ensure_selected_id(client, app)? {
            Some(id) => (id, as_child),
            None => {
                app.set_error("Could not mint an ID for this node");
                return Ok(());
            }
        }
    };

    app.inline_bar = Some(InlineBar::AddTask {
        target_key,
        target_label,
        as_child: effective_as_child,
        input: TextInput::default(),
    });
    Ok(())
}

fn submit_add_task(
    client: &mut Client,
    app: &mut App,
    target_id: &str,
    text: String,
    as_child: bool,
) -> RoadResult<()> {
    match client.call(&Request::AddTask {
        target_id: target_id.to_string(),
        text,
        as_child,
    }) {
        Ok(v) => {
            let new_id = v["id"].as_str().map(str::to_string);
            app.collapsed.clear();
            refresh_snapshot(client, app)?;
            if let Some(id) = new_id {
                app.reveal_key(&id);
                ensure_selected_bundle(client, app);
                app.set_status(format!("Added {id}"));
            } else {
                app.set_status("Added task");
            }
        }
        Err(e) => app.set_error(format!("{e}")),
    }
    Ok(())
}

fn start_add_chain(app: &mut App) {
    app.inline_bar = Some(InlineBar::AddChain {
        title: None,
        input: TextInput::default(),
    });
}

fn rename_request_for_selected(app: &App) -> Option<(Request, String, String)> {
    let (_, node) = app.selected_node()?;
    let request = match &node.id {
        Some(id) => Request::RenameTask {
            id: id.clone(),
            text: String::new(),
        },
        None => Request::RenameTitle {
            chain: node.chain_title.clone(),
            line: node.line0,
            expected: node.text.clone(),
            text: String::new(),
        },
    };
    let label = match node.kind {
        IndexedKind::Chain => "Rename chain".to_string(),
        IndexedKind::Group => "Rename group".to_string(),
        IndexedKind::Task => format!(
            "Rename {}",
            node.id.as_deref().unwrap_or("task")
        ),
    };
    Some((request, node.text.clone(), label))
}

fn start_rename(app: &mut App) {
    let Some((request, original, label)) = rename_request_for_selected(app) else {
        return;
    };
    app.inline_bar = Some(InlineBar::Rename {
        request,
        input: TextInput::new(original.clone()),
        original,
        label,
    });
}

fn save_rename(
    client: &mut Client,
    app: &mut App,
    request: &mut Request,
    original: &str,
    raw_text: &str,
) -> RoadResult<bool> {
    if raw_text.contains('\n') || raw_text.contains('\r') {
        app.set_error("Title must be a single line");
        return Ok(false);
    }
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        app.set_error("Title cannot be empty");
        return Ok(false);
    }
    if trimmed == original {
        app.set_status("Title unchanged");
        return Ok(true);
    }
    match request {
        Request::RenameTask { text, .. } | Request::RenameTitle { text, .. } => {
            *text = trimmed.to_string();
        }
        _ => return Ok(true),
    }
    match client.call(request) {
        Ok(_) => {
            refresh_snapshot(client, app)?;
            app.set_status("Renamed");
            Ok(true)
        }
        Err(e) => {
            app.set_error(format!("{e}"));
            Ok(false)
        }
    }
}

fn edit_title_in_editor(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
) -> RoadResult<()> {
    let Some((mut request, original, _)) = rename_request_for_selected(app) else {
        return Ok(());
    };
    match run_in_editor(terminal, &original) {
        Ok(Some(edited)) => {
            let cleaned = edited.trim_end_matches(['\r', '\n']);
            let _ = save_rename(client, app, &mut request, &original, cleaned)?;
        }
        Ok(None) => app.set_status("Title unchanged"),
        Err(e) => app.set_error(format!("{e}")),
    }
    Ok(())
}

fn edit_notes_in_editor(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
) -> RoadResult<()> {
    let Some(id) = ensure_selected_id(client, app)? else {
        app.set_status("Select a task or group to edit notes");
        return Ok(());
    };
    ensure_selected_bundle(client, app);
    let current = app
        .bundles
        .get(&id)
        .and_then(|b| b.detail.as_ref())
        .and_then(|d| d.description.as_deref())
        .map(strip_desc_heading)
        .unwrap_or_default();

    match run_in_editor(terminal, &current) {
        Ok(Some(edited)) => {
            let trimmed = edited.trim().to_string();
            match client.call(&Request::SetDescription {
                id: id.clone(),
                text: trimmed,
            }) {
                Ok(_) => {
                    refresh_snapshot(client, app)?;
                    app.set_status(format!("Saved notes for {id}"));
                }
                Err(e) => app.set_error(format!("{e}")),
            }
        }
        Ok(None) => app.set_status("Notes unchanged"),
        Err(e) => app.set_error(format!("{e}")),
    }
    Ok(())
}

fn open_detail_obsidian(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some(target) = target_for_selected(app) else {
        app.set_status("Select a task or group to open detail note");
        return Ok(());
    };
    match client.call(&Request::OpenDetail { target }) {
        Ok(v) => {
            let id = v["id"].as_str().unwrap_or("node");
            let path = v["path"].as_str().unwrap_or("");
            refresh_snapshot(client, app)?;
            app.set_status(format!("Detail ensured for {id}: {path}"));
        }
        Err(e) => app.set_error(format!("{e}")),
    }
    Ok(())
}

fn start_comment(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some(id) = ensure_selected_id(client, app)? else {
        app.set_status("Select a task or group to comment");
        return Ok(());
    };
    app.inspector_pref = Some(true);
    app.inline_bar = Some(InlineBar::Comment {
        node_id: id,
        input: TextInput::default(),
    });
    Ok(())
}

fn open_bind_project(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some(id) = ensure_selected_id(client, app)? else {
        app.set_status("Select a task or group to bind a project");
        return Ok(());
    };
    let own_proj = app
        .tree
        .node_by_key(&id)
        .and_then(|(_, n)| n.own_project.clone());
    let inherited = app
        .tree
        .node_by_key(&id)
        .and_then(|(_, n)| n.effective_project.clone());

    let mut items = Vec::new();
    items.push(PickerOption {
        value: None,
        label: "(clear / inherit)".to_string(),
        hint: inherited
            .filter(|_| own_proj.is_none())
            .map(|p| format!("inherited: {p}"))
            .unwrap_or_else(|| "remove explicit project binding".to_string()),
        active: own_proj.is_none(),
    });
    for p in &app.tree.project_infos {
        items.push(PickerOption {
            value: Some(p.slug.clone()),
            label: p.slug.clone(),
            hint: p.summary.clone().unwrap_or_default(),
            active: own_proj.as_deref() == Some(p.slug.as_str()),
        });
    }
    for slug in &app.tree.projects {
        if !items.iter().any(|o| o.value.as_deref() == Some(slug.as_str())) {
            items.push(PickerOption {
                value: Some(slug.clone()),
                label: slug.clone(),
                hint: String::new(),
                active: own_proj.as_deref() == Some(slug.as_str()),
            });
        }
    }
    let cursor = items.iter().position(|i| i.active).unwrap_or(0);
    app.overlay = Some(Overlay::BindProject {
        node_id: id,
        items,
        cursor,
        scroll: 0,
    });
    Ok(())
}

fn apply_bind_project(
    client: &mut Client,
    app: &mut App,
    node_id: &str,
    project: Option<&str>,
) -> RoadResult<()> {
    match client.call(&Request::BindProject {
        id: node_id.to_string(),
        project: project.unwrap_or("").to_string(),
    }) {
        Ok(_) => {
            refresh_snapshot(client, app)?;
            if let Some(p) = project {
                app.set_status(format!("Bound {node_id} → project {p}"));
            } else {
                app.set_status(format!("Cleared project binding on {node_id}"));
            }
        }
        Err(e) => app.set_error(format!("{e}")),
    }
    Ok(())
}

fn open_bind_machine(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some(id) = ensure_selected_id(client, app)? else {
        app.set_status("Select a task or group to bind a machine");
        return Ok(());
    };
    let own_machine = app
        .tree
        .node_by_key(&id)
        .and_then(|(_, n)| n.own_machine.clone());

    let mut items = Vec::new();
    items.push(PickerOption {
        value: None,
        label: "local (default)".to_string(),
        hint: "run on this machine / inherit".to_string(),
        active: own_machine.is_none(),
    });
    for m in &app.tree.machines {
        let reach = match m.reachable {
            Some(true) => "online",
            Some(false) => "offline",
            None => "saved",
        };
        items.push(PickerOption {
            value: Some(m.label.clone()),
            label: m.label.clone(),
            hint: if m.target.is_empty() {
                reach.to_string()
            } else {
                format!("{} · {reach}", m.target)
            },
            active: own_machine.as_deref() == Some(m.label.as_str()),
        });
    }
    let cursor = items.iter().position(|i| i.active).unwrap_or(0);
    app.overlay = Some(Overlay::BindMachine {
        node_id: id,
        items,
        cursor,
        scroll: 0,
    });
    Ok(())
}

fn apply_bind_machine(
    client: &mut Client,
    app: &mut App,
    node_id: &str,
    machine: Option<&str>,
) -> RoadResult<()> {
    match client.call(&Request::BindMachine {
        id: node_id.to_string(),
        machine: machine.unwrap_or("").to_string(),
    }) {
        Ok(_) => {
            refresh_snapshot(client, app)?;
            if let Some(m) = machine {
                app.set_status(format!("Bound {node_id} → machine {m}"));
            } else {
                app.set_status(format!("Cleared machine binding on {node_id}"));
            }
        }
        Err(e) => app.set_error(format!("{e}")),
    }
    Ok(())
}

fn start_bind_cwd(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some(id) = ensure_selected_id(client, app)? else {
        app.set_status("Select a task or group to bind a working directory");
        return Ok(());
    };
    ensure_selected_bundle(client, app);
    let current_cwd = app
        .bundles
        .get(&id)
        .and_then(|b| b.detail.as_ref())
        .and_then(|d| d.frontmatter.get("cwd").cloned())
        .or_else(|| {
            app.bundles
                .get(&id)
                .and_then(|b| b.binding.as_ref())
                .map(|b| b.cwd.clone())
        })
        .unwrap_or_default();
    let machine = app
        .bundles
        .get(&id)
        .and_then(|b| b.binding.as_ref())
        .and_then(|b| b.machine.clone());
    app.inline_bar = Some(InlineBar::BindCwd {
        node_id: id,
        machine,
        input: TextInput::new(current_cwd),
    });
    Ok(())
}

fn soft_delete_selected(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some((_, node)) = app.selected_node() else {
        return Ok(());
    };
    if node.kind != IndexedKind::Task {
        app.set_status("Only tasks can be cancelled");
        return Ok(());
    }
    set_mark(client, app, KnownMark::Cancelled)
}

fn start_hard_delete(app: &mut App) {
    let Some((_, node)) = app.selected_node() else {
        return;
    };
    let Some(id) = node.id.clone() else {
        app.set_status("Only numbered nodes can be hard-deleted");
        return;
    };
    app.overlay = Some(Overlay::DeleteConfirm {
        node_id: id,
        title: node.text.clone(),
    });
}

/* ---------- Coordinator Focus & History ---------- */

fn focus_or_choose_coordinator(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some((_, node)) = app.selected_node() else {
        return Ok(());
    };
    let Some(id) = node.id.clone() else {
        app.set_status("No coordinator linked to this row");
        return Ok(());
    };
    let handoffs: Vec<CoordinatorHandoffDto> = match client
        .call(&Request::ListCoordinatorHandoffs { id: id.clone() })
    {
        Ok(v) => serde_json::from_value(v["handoffs"].clone()).unwrap_or_default(),
        Err(e) => {
            app.set_error(format!("{e}"));
            return Ok(());
        }
    };
    if handoffs.is_empty() {
        app.set_status(format!("{id} has no coordinator handoff yet (press C to hand off)"));
        return Ok(());
    }
    if handoffs.len() == 1 {
        let hid = handoffs[0].id;
        if let Err(e) = focus_specific_coordinator(client, app, &id, Some(hid)) {
            app.set_error(format!("{e}"));
        }
        return Ok(());
    }
    app.overlay = Some(Overlay::CoordinatorHistory {
        node_id: id,
        items: handoffs,
        cursor: 0,
        scroll: 0,
    });
    Ok(())
}

fn focus_specific_coordinator(
    client: &mut Client,
    app: &mut App,
    id: &str,
    handoff_id: Option<i64>,
) -> RoadResult<()> {
    let v = client.call(&Request::FocusCoordinator {
        id: id.to_string(),
        handoff_id,
    })?;
    let pane = v["pane_id"].as_str().unwrap_or("");
    let project = v["project"].as_str().unwrap_or("");
    app.set_status(format!("Focused coordinator {project} ({pane})"));
    Ok(())
}

/* ---------- Streamlined Handoff Modal (C) ---------- */

fn open_handoff_modal(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some((_, node)) = app.selected_node() else {
        return Ok(());
    };
    if node.kind != IndexedKind::Task {
        app.set_status("Select a task to hand off to a coordinator");
        return Ok(());
    }
    let Some(id) = ensure_selected_id(client, app)? else {
        return Ok(());
    };
    let node_title = app
        .tree
        .node_by_key(&id)
        .map(|(_, n)| n.text.clone())
        .unwrap_or_default();

    let mut modal = HandoffModal {
        node_id: id,
        node_title,
        machines: build_machine_cycle(app),
        ..Default::default()
    };
    populate_handoff_modal(client, &mut modal)?;
    app.overlay = Some(Overlay::Handoff(modal));
    Ok(())
}

fn build_machine_cycle(app: &App) -> Vec<Option<String>> {
    let mut list = vec![None];
    for m in &app.tree.machines {
        if m.enabled {
            list.push(Some(m.label.clone()));
        }
    }
    list
}

fn populate_handoff_modal(client: &mut Client, modal: &mut HandoffModal) -> RoadResult<()> {
    modal.error = None;
    let bundle = fetch_node_bundle(client, &modal.node_id)?;
    if let Some(detail) = bundle.detail {
        modal.description = detail
            .description
            .as_deref()
            .map(strip_desc_heading)
            .unwrap_or_default();
    }
    if let Some(binding) = bundle.binding {
        modal.bound_project = binding.project.unwrap_or_default();
        modal.project_source = binding
            .sources
            .get("project")
            .cloned()
            .unwrap_or_default();
        if modal.machine.is_none() {
            modal.machine = binding.machine;
        }
    }
    // Load projects for the selected machine (local or remote).
    match client.call(&Request::ListProjects {
        machine: modal.machine.clone(),
    }) {
        Ok(v) => {
            let mut projects = Vec::new();
            if let Some(arr) = v["projects"].as_array() {
                for p in arr {
                    let slug = p["slug"].as_str().unwrap_or_default().to_string();
                    if slug.is_empty() {
                        continue;
                    }
                    let summary = p["summary"].as_str().unwrap_or_default().to_string();
                    let active = slug == modal.bound_project;
                    projects.push(PickerOption {
                        value: Some(slug.clone()),
                        label: slug,
                        hint: summary,
                        active,
                    });
                }
            }
            modal.cursor = projects.iter().position(|p| p.active).unwrap_or(0);
            modal.projects = projects;
        }
        Err(e) => {
            modal.projects.clear();
            modal.cursor = 0;
            modal.error = Some(format!("Could not list projects: {e}"));
        }
    }
    Ok(())
}

fn handle_handoff_modal_key(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
    mut modal: HandoffModal,
    key: KeyEvent,
) -> RoadResult<()> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // Inline note typing mode inside the modal.
    if modal.editing_note {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                modal.editing_note = false;
            }
            KeyCode::Char('e') if ctrl => {
                match run_in_editor(terminal, &modal.note.text) {
                    Ok(Some(edited)) => modal.note = TextInput::new(edited.trim().to_string()),
                    Ok(None) => {}
                    Err(e) => modal.error = Some(format!("{e}")),
                }
                modal.editing_note = false;
            }
            _ => modal.note.handle_key(key),
        }
        app.overlay = Some(Overlay::Handoff(modal));
        return Ok(());
    }

    // Prompt preview sub-mode inside the modal.
    if let Some(mut preview) = modal.preview.take() {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('p') | KeyCode::Char('h') | KeyCode::Left => {
                app.overlay = Some(Overlay::Handoff(modal));
                return Ok(());
            }
            KeyCode::Char('j') | KeyCode::Down => {
                preview.scroll = preview.scroll.saturating_add(1);
                modal.preview = Some(preview);
                app.overlay = Some(Overlay::Handoff(modal));
                return Ok(());
            }
            KeyCode::Char('k') | KeyCode::Up => {
                preview.scroll = preview.scroll.saturating_sub(1);
                modal.preview = Some(preview);
                app.overlay = Some(Overlay::Handoff(modal));
                return Ok(());
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                send_handoff(client, app, modal)?;
                return Ok(());
            }
            _ => {
                modal.preview = Some(preview);
                app.overlay = Some(Overlay::Handoff(modal));
                return Ok(());
            }
        }
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.set_status("Handoff cancelled");
        }
        KeyCode::Char('j') | KeyCode::Down => {
            modal.cursor = move_idx(modal.cursor, modal.projects.len(), 1);
            app.overlay = Some(Overlay::Handoff(modal));
        }
        KeyCode::Char('k') | KeyCode::Up => {
            modal.cursor = move_idx(modal.cursor, modal.projects.len(), -1);
            app.overlay = Some(Overlay::Handoff(modal));
        }
        KeyCode::Char('i') => {
            modal.editing_note = true;
            app.overlay = Some(Overlay::Handoff(modal));
        }
        KeyCode::Char('n') | KeyCode::Char('a') => {
            match run_in_editor(terminal, &modal.description) {
                Ok(Some(edited)) => {
                    let trimmed = edited.trim().to_string();
                    match client.call(&Request::SetDescription {
                        id: modal.node_id.clone(),
                        text: trimmed.clone(),
                    }) {
                        Ok(_) => modal.description = trimmed,
                        Err(e) => modal.error = Some(format!("{e}")),
                    }
                }
                Ok(None) => {}
                Err(e) => modal.error = Some(format!("{e}")),
            }
            app.overlay = Some(Overlay::Handoff(modal));
        }
        KeyCode::Char('m') => {
            if modal.machines.len() > 1 {
                let pos = modal
                    .machines
                    .iter()
                    .position(|m| m == &modal.machine)
                    .unwrap_or(0);
                modal.machine = modal.machines[(pos + 1) % modal.machines.len()].clone();
                let _ = populate_handoff_modal(client, &mut modal);
            }
            app.overlay = Some(Overlay::Handoff(modal));
        }
        KeyCode::Char('p') => {
            let note_opt = (!modal.note.is_empty()).then(|| modal.note.text.trim().to_string());
            match client.call(&Request::PreviewPrompt {
                id: modal.node_id.clone(),
                note: note_opt,
                coordinator: true,
            }) {
                Ok(v) => {
                    modal.preview = Some(PromptPreview {
                        system: v["system"].as_str().unwrap_or_default().to_string(),
                        prompt: v["prompt"].as_str().unwrap_or_default().to_string(),
                        scroll: 0,
                    });
                }
                Err(e) => modal.error = Some(format!("{e}")),
            }
            app.overlay = Some(Overlay::Handoff(modal));
        }
        KeyCode::Enter | KeyCode::Char('y') => {
            send_handoff(client, app, modal)?;
        }
        _ => {
            app.overlay = Some(Overlay::Handoff(modal));
        }
    }
    Ok(())
}

fn send_handoff(client: &mut Client, app: &mut App, mut modal: HandoffModal) -> RoadResult<()> {
    let chosen_project = modal
        .projects
        .get(modal.cursor)
        .and_then(|p| p.value.clone())
        .or_else(|| (!modal.bound_project.is_empty()).then(|| modal.bound_project.clone()));
    let Some(project) = chosen_project else {
        modal.error = Some("No project available to hand off to".to_string());
        app.overlay = Some(Overlay::Handoff(modal));
        return Ok(());
    };
    let note_opt = (!modal.note.is_empty()).then(|| modal.note.text.trim().to_string());
    match client.call(&Request::HandoffToCoordinator {
        id: modal.node_id.clone(),
        project: Some(project.clone()),
        note: note_opt,
        machine: modal.machine.clone(),
        attachments: Vec::new(),
    }) {
        Ok(v) => {
            let pane = v["pane_id"].as_str().unwrap_or("");
            refresh_snapshot(client, app)?;
            app.set_status(format!(
                "Handed off {} → {project} ({pane})",
                modal.node_id
            ));
        }
        Err(e) => {
            modal.error = Some(format!("{e}"));
            app.overlay = Some(Overlay::Handoff(modal));
        }
    }
    Ok(())
}

/* ---------- Streamlined Direct Dispatch Modal (R) ---------- */

fn open_dispatch_modal(client: &mut Client, app: &mut App) -> RoadResult<()> {
    let Some((_, node)) = app.selected_node() else {
        return Ok(());
    };
    if node.kind != IndexedKind::Task {
        app.set_status("Select a task to dispatch");
        return Ok(());
    }
    let Some(id) = ensure_selected_id(client, app)? else {
        return Ok(());
    };
    let node_title = app
        .tree
        .node_by_key(&id)
        .map(|(_, n)| n.text.clone())
        .unwrap_or_default();

    let mut modal = DispatchModal {
        node_id: id,
        node_title,
        machines: build_machine_cycle(app),
        ..Default::default()
    };
    populate_dispatch_modal(client, &mut modal)?;
    app.overlay = Some(Overlay::Dispatch(modal));
    Ok(())
}

fn populate_dispatch_modal(client: &mut Client, modal: &mut DispatchModal) -> RoadResult<()> {
    modal.error = None;
    let res = client.call(&Request::ResolveBinding {
        id: modal.node_id.clone(),
        machine: modal.machine.clone(),
    })?;
    modal.cwd = res["cwd"].as_str().unwrap_or_default().to_string();
    modal.cwd_source = res["sources"]["cwd"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    modal.cwd_exists = res["cwd_exists"].as_bool();
    modal.harness = res["harness"].as_str().unwrap_or("claude").to_string();
    modal.timeout_minutes = res["timeout_minutes"].as_u64().unwrap_or(30);
    modal.bound_workspace = res["bound_workspace"].as_str().map(str::to_string);
    modal.needs_binding = res["needs_binding"].as_bool().unwrap_or(false);
    modal.machine = res["machine"].as_str().map(str::to_string);
    modal.machine_reachable = res["machine_reachable"].as_bool();
    modal.description = res["description"]
        .as_str()
        .map(strip_desc_heading)
        .unwrap_or_default();

    let mut workspaces = Vec::new();
    if let Some(arr) = res["open_workspaces"].as_array() {
        for w in arr {
            workspaces.push(WorkspaceItem {
                workspace_id: w["workspace_id"].as_str().unwrap_or_default().to_string(),
                name: w["name"].as_str().unwrap_or_default().to_string(),
                cwd: w["cwd"].as_str().unwrap_or_default().to_string(),
                focused: w["focused"].as_bool().unwrap_or(false),
            });
        }
    }
    modal.ws_cursor = modal.ws_cursor.min(workspaces.len().saturating_sub(1));
    modal.workspaces = workspaces;
    Ok(())
}

fn handle_dispatch_modal_key(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut Client,
    app: &mut App,
    mut modal: DispatchModal,
    key: KeyEvent,
) -> RoadResult<()> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    if modal.editing_note {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => modal.editing_note = false,
            KeyCode::Char('e') if ctrl => {
                match run_in_editor(terminal, &modal.note.text) {
                    Ok(Some(edited)) => modal.note = TextInput::new(edited.trim().to_string()),
                    Ok(None) => {}
                    Err(e) => modal.error = Some(format!("{e}")),
                }
                modal.editing_note = false;
            }
            _ => modal.note.handle_key(key),
        }
        app.overlay = Some(Overlay::Dispatch(modal));
        return Ok(());
    }

    if let Some(mut preview) = modal.preview.take() {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('p') | KeyCode::Char('h') | KeyCode::Left => {
                app.overlay = Some(Overlay::Dispatch(modal));
                return Ok(());
            }
            KeyCode::Char('j') | KeyCode::Down => {
                preview.scroll = preview.scroll.saturating_add(1);
                modal.preview = Some(preview);
                app.overlay = Some(Overlay::Dispatch(modal));
                return Ok(());
            }
            KeyCode::Char('k') | KeyCode::Up => {
                preview.scroll = preview.scroll.saturating_sub(1);
                modal.preview = Some(preview);
                app.overlay = Some(Overlay::Dispatch(modal));
                return Ok(());
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                send_dispatch(client, app, modal)?;
                return Ok(());
            }
            _ => {
                modal.preview = Some(preview);
                app.overlay = Some(Overlay::Dispatch(modal));
                return Ok(());
            }
        }
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.set_status("Dispatch cancelled");
        }
        KeyCode::Char('j') | KeyCode::Down => {
            modal.ws_cursor = move_idx(modal.ws_cursor, modal.workspaces.len(), 1);
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Char('k') | KeyCode::Up => {
            modal.ws_cursor = move_idx(modal.ws_cursor, modal.workspaces.len(), -1);
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Char('i') => {
            modal.editing_note = true;
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Char('n') | KeyCode::Char('a') => {
            match run_in_editor(terminal, &modal.description) {
                Ok(Some(edited)) => {
                    let trimmed = edited.trim().to_string();
                    match client.call(&Request::SetDescription {
                        id: modal.node_id.clone(),
                        text: trimmed.clone(),
                    }) {
                        Ok(_) => modal.description = trimmed,
                        Err(e) => modal.error = Some(format!("{e}")),
                    }
                }
                Ok(None) => {}
                Err(e) => modal.error = Some(format!("{e}")),
            }
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Char('b') => {
            if let Some(ws) = modal.workspaces.get(modal.ws_cursor).cloned() {
                if !ws.cwd.is_empty() {
                    match client.call(&Request::BindCwd {
                        id: modal.node_id.clone(),
                        cwd: ws.cwd,
                        machine: modal.machine.clone(),
                    }) {
                        Ok(_) => {
                            let _ = populate_dispatch_modal(client, &mut modal);
                        }
                        Err(e) => modal.error = Some(format!("{e}")),
                    }
                }
            }
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Char('w') => {
            if modal.machine.is_some() {
                modal.error = Some("Workspace pins are local-only".to_string());
            } else if let Some(ws) = modal.workspaces.get(modal.ws_cursor).cloned() {
                match client.call(&Request::BindWorkspace {
                    id: modal.node_id.clone(),
                    workspace: ws.workspace_id,
                }) {
                    Ok(_) => {
                        let _ = populate_dispatch_modal(client, &mut modal);
                    }
                    Err(e) => modal.error = Some(format!("{e}")),
                }
            }
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Char('m') => {
            if modal.machines.len() > 1 {
                let pos = modal
                    .machines
                    .iter()
                    .position(|m| m == &modal.machine)
                    .unwrap_or(0);
                modal.machine = modal.machines[(pos + 1) % modal.machines.len()].clone();
                let _ = populate_dispatch_modal(client, &mut modal);
            }
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Char('p') => {
            let note_opt = (!modal.note.is_empty()).then(|| modal.note.text.trim().to_string());
            match client.call(&Request::PreviewPrompt {
                id: modal.node_id.clone(),
                note: note_opt,
                coordinator: false,
            }) {
                Ok(v) => {
                    modal.preview = Some(PromptPreview {
                        system: v["system"].as_str().unwrap_or_default().to_string(),
                        prompt: v["prompt"].as_str().unwrap_or_default().to_string(),
                        scroll: 0,
                    });
                }
                Err(e) => modal.error = Some(format!("{e}")),
            }
            app.overlay = Some(Overlay::Dispatch(modal));
        }
        KeyCode::Enter | KeyCode::Char('y') => {
            send_dispatch(client, app, modal)?;
        }
        _ => {
            app.overlay = Some(Overlay::Dispatch(modal));
        }
    }
    Ok(())
}

fn send_dispatch(client: &mut Client, app: &mut App, mut modal: DispatchModal) -> RoadResult<()> {
    let workspace = if modal.machine.is_some() {
        None
    } else {
        std::env::var("HERDR_WORKSPACE_ID")
            .ok()
            .filter(|s| !s.is_empty())
    };
    let note_opt = (!modal.note.is_empty()).then(|| modal.note.text.trim().to_string());
    match client.call(&Request::Dispatch(DispatchReq {
        id: modal.node_id.clone(),
        stage: None,
        harness: None,
        cwd: None,
        resume: false,
        workspace,
        note: note_opt,
        machine: modal.machine.clone(),
    })) {
        Ok(v) => {
            let pane = v["pane_id"].as_str().unwrap_or("");
            let run_id = v["run_id"].as_i64().unwrap_or(0);
            refresh_snapshot(client, app)?;
            app.set_status(format!(
                "Dispatched {} → run #{run_id} ({pane})",
                modal.node_id
            ));
        }
        Err(e) => {
            modal.error = Some(format!("{e}"));
            app.overlay = Some(Overlay::Dispatch(modal));
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn _node_kind_is_task(k: NodeKind) -> bool {
    k == NodeKind::Task
}
