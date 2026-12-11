//! Application state, inline editors, modal overlays, and mouse hit-testing
//! for the Ovis-inspired Roadboard TUI.

use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthChar;

use crate::protocol::{CoordinatorHandoffDto, Request};

use super::index::{
    ALL_MARKS, FilterCriteria, GroupMode, IndexedNode, IndexedTree, KnownMark, NodeBundleDto,
    StatusFilter, TreeEntry,
};

/// Unicode/CJK-aware single-line text input with cursor navigation.
#[derive(Clone, Debug, Default)]
pub struct TextInput {
    pub text: String,
    /// Cursor position as a Unicode scalar (`char`) index.
    pub cursor: usize,
}

impl TextInput {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.chars().count();
        Self { text, cursor }
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    fn byte_index(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map_or(self.text.len(), |(idx, _)| idx)
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => {
                let len = self.text.chars().count();
                self.cursor = (self.cursor + 1).min(len);
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.chars().count(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.text.chars().count(),
            KeyCode::Char('u') if ctrl => {
                let byte = self.byte_index(self.cursor);
                self.text.drain(..byte);
                self.cursor = 0;
            }
            KeyCode::Char('w') if ctrl => {
                // Delete previous word.
                let chars: Vec<char> = self.text.chars().collect();
                let mut pos = self.cursor;
                while pos > 0 && chars[pos - 1].is_whitespace() {
                    pos -= 1;
                }
                while pos > 0 && !chars[pos - 1].is_whitespace() {
                    pos -= 1;
                }
                let start = self.byte_index(pos);
                let end = self.byte_index(self.cursor);
                self.text.drain(start..end);
                self.cursor = pos;
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let start = self.byte_index(self.cursor - 1);
                    let end = self.byte_index(self.cursor);
                    self.text.drain(start..end);
                    self.cursor -= 1;
                }
            }
            KeyCode::Delete => {
                let len = self.text.chars().count();
                if self.cursor < len {
                    let start = self.byte_index(self.cursor);
                    let end = self.byte_index(self.cursor + 1);
                    self.text.drain(start..end);
                }
            }
            KeyCode::Char(c) if !ctrl => {
                let byte = self.byte_index(self.cursor);
                self.text.insert(byte, c);
                self.cursor += 1;
            }
            _ => {}
        }
    }

    /// Return the visible substring and 0-based display column of the cursor
    /// inside a viewport of `width` terminal columns.
    pub fn visible(&self, width: usize) -> (String, usize) {
        let width = width.max(1);
        let chars: Vec<char> = self.text.chars().collect();
        let widths: Vec<usize> = chars
            .iter()
            .map(|c| UnicodeWidthChar::width(*c).unwrap_or(0))
            .collect();
        let cursor = self.cursor.min(chars.len());
        let mut start = 0usize;
        let mut cursor_col: usize = widths[..cursor].iter().sum();
        while cursor_col >= width && start < cursor {
            cursor_col = cursor_col.saturating_sub(widths[start]);
            start += 1;
        }
        let mut out = String::new();
        let mut col = 0usize;
        for i in start..chars.len() {
            let w = widths[i];
            if col + w > width {
                break;
            }
            out.push(chars[i]);
            col += w;
        }
        (out, cursor_col.min(width.saturating_sub(1)))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusPane {
    Rail,
    #[default]
    Tree,
    Inspector,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RailItem {
    Header(&'static str),
    Status(StatusFilter),
    AllChains,
    Chain(usize),
    Project(String),
}

impl RailItem {
    pub fn is_selectable(&self) -> bool {
        !matches!(self, RailItem::Header(_))
    }
}

#[derive(Clone, Debug)]
pub enum InlineBar {
    AddTask {
        target_key: String,
        target_label: String,
        as_child: bool,
        input: TextInput,
    },
    AddChain {
        title: Option<String>,
        input: TextInput,
    },
    Rename {
        request: Request,
        original: String,
        label: String,
        input: TextInput,
    },
    Comment {
        node_id: String,
        input: TextInput,
    },
    BindCwd {
        node_id: String,
        machine: Option<String>,
        input: TextInput,
    },
}

#[derive(Clone, Debug)]
pub struct PickerOption {
    pub value: Option<String>,
    pub label: String,
    pub hint: String,
    pub active: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PromptPreview {
    pub system: String,
    pub prompt: String,
    pub scroll: u16,
}

#[derive(Clone, Debug, Default)]
pub struct WorkspaceItem {
    pub workspace_id: String,
    pub name: String,
    pub cwd: String,
    pub focused: bool,
}

#[derive(Clone, Debug, Default)]
pub struct HandoffModal {
    pub node_id: String,
    pub node_title: String,
    pub description: String,
    pub bound_project: String,
    pub project_source: String,
    pub projects: Vec<PickerOption>,
    pub cursor: usize,
    pub scroll: u16,
    pub machine: Option<String>,
    pub machines: Vec<Option<String>>,
    pub note: TextInput,
    pub editing_note: bool,
    pub preview: Option<PromptPreview>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DispatchModal {
    pub node_id: String,
    pub node_title: String,
    pub description: String,
    pub cwd: String,
    pub cwd_source: String,
    pub cwd_exists: Option<bool>,
    pub harness: String,
    pub timeout_minutes: u64,
    pub bound_workspace: Option<String>,
    pub needs_binding: bool,
    pub workspaces: Vec<WorkspaceItem>,
    pub ws_cursor: usize,
    pub machine: Option<String>,
    pub machine_reachable: Option<bool>,
    pub machines: Vec<Option<String>>,
    pub note: TextInput,
    pub editing_note: bool,
    pub preview: Option<PromptPreview>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum Overlay {
    IdPrompt {
        unnumbered: usize,
    },
    Palette {
        input: TextInput,
        cursor: usize,
        scroll: usize,
    },
    StatusPicker {
        task_id: String,
        current: KnownMark,
        cursor: usize,
    },
    BindProject {
        node_id: String,
        items: Vec<PickerOption>,
        cursor: usize,
        scroll: usize,
    },
    BindMachine {
        node_id: String,
        items: Vec<PickerOption>,
        cursor: usize,
        scroll: usize,
    },
    Handoff(HandoffModal),
    Dispatch(DispatchModal),
    CoordinatorHistory {
        node_id: String,
        items: Vec<CoordinatorHandoffDto>,
        cursor: usize,
        scroll: u16,
    },
    DeleteConfirm {
        node_id: String,
        title: String,
    },
    Help {
        scroll: u16,
    },
}

/// Interactive click targets recorded during each frame render.
#[derive(Clone, Debug)]
pub enum ClickAction {
    ToggleRail,
    ToggleInspector,
    SetGroupMode(GroupMode),
    OpenPalette,
    Refresh,
    OpenHelp,
    ClearStatusFilter,
    ClearChainFilter,
    ClearProjectFilter,
    ClearAllFilters,
    SelectRailItem(usize),
    SelectTreeNode(String),
    ToggleFold(String),
    OpenStatusPicker { key: String, shift_toggle: bool },
    QuickAddTask,
    QuickAddChain,
    ExpandAll,
    CollapseAll,
    SetMark { node_id: String, mark: KnownMark },
    JumpNode(String),
    StartRename,
    EditNotes,
    OpenBindProject,
    OpenBindMachine,
    StartBindCwd,
    StartAddSubtask,
    StartHardDelete,
    OpenHandoff,
    OpenDispatch,
    FocusCoordinator { node_id: String, handoff_id: Option<i64> },
    StartComment,
    /// Click inside an active overlay list row.
    OverlaySelectRow(usize),
    OverlayConfirm,
    OverlayTogglePreview,
    OverlayClose,
}

#[derive(Clone, Debug)]
pub struct HitTarget {
    pub rect: Rect,
    pub action: ClickAction,
}

#[derive(Clone, Debug, Default)]
pub struct HitMap {
    pub targets: Vec<HitTarget>,
    pub overlay_rect: Option<Rect>,
    pub rail_rect: Option<Rect>,
    pub tree_rect: Option<Rect>,
    pub inspector_rect: Option<Rect>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.targets.clear();
        self.overlay_rect = None;
        self.rail_rect = None;
        self.tree_rect = None;
        self.inspector_rect = None;
    }

    pub fn push(&mut self, rect: Rect, action: ClickAction) {
        if rect.width > 0 && rect.height > 0 {
            self.targets.push(HitTarget { rect, action });
        }
    }

    /// Last-pushed target wins (so nested buttons beat row backgrounds).
    pub fn hit(&self, col: u16, row: u16) -> Option<&ClickAction> {
        self.targets
            .iter()
            .rev()
            .find(|t| rect_contains(t.rect, col, row))
            .map(|t| &t.action)
    }
}

pub fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.x.saturating_add(r.width) && row >= r.y && row < r.y.saturating_add(r.height)
}

#[derive(Clone, Debug, Default)]
pub struct App {
    pub tree: IndexedTree,
    pub collapsed: HashSet<String>,
    pub filter: FilterCriteria,
    pub group_mode: GroupMode,
    pub focus: FocusPane,
    /// `None` = responsive auto; `Some(bool)` = explicit user toggle.
    pub rail_pref: Option<bool>,
    pub inspector_pref: Option<bool>,
    pub selected_key: Option<String>,
    pub entries: Vec<TreeEntry>,
    pub tree_scroll: u16,
    pub rail_items: Vec<RailItem>,
    pub rail_cursor: usize,
    pub rail_scroll: u16,
    pub inspector_scroll: u16,
    pub bundles: HashMap<String, NodeBundleDto>,
    pub bundle_error: Option<String>,
    pub inline_bar: Option<InlineBar>,
    pub overlay: Option<Overlay>,
    pub status: String,
    pub status_is_error: bool,
    pub hits: HitMap,
}

impl App {
    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_is_error = false;
    }

    pub fn set_error(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_is_error = true;
    }

    pub fn rail_visible(&self, total_width: u16) -> bool {
        match self.rail_pref {
            Some(v) => v && total_width >= 48,
            None => total_width >= 104,
        }
    }

    pub fn inspector_visible(&self, total_width: u16) -> bool {
        match self.inspector_pref {
            Some(v) => v && total_width >= 56,
            None => total_width >= 76,
        }
    }

    pub fn rebuild_views(&mut self) {
        self.rebuild_rail_items();
        self.entries = self
            .tree
            .visible_rows(&self.collapsed, &self.filter, self.group_mode);

        // Keep selection pointing to a visible node when possible.
        let still_visible = self.selected_key.as_deref().is_some_and(|key| {
            self.entries.iter().any(|e| match e {
                TreeEntry::Node(r) => self.tree.nodes[r.node_idx].key == key,
                TreeEntry::StatusHeader { .. } => false,
            })
        });
        if !still_visible {
            self.selected_key = self.entries.iter().find_map(|e| match e {
                TreeEntry::Node(r) => Some(self.tree.nodes[r.node_idx].key.clone()),
                TreeEntry::StatusHeader { .. } => None,
            });
            self.inspector_scroll = 0;
        }
    }

    fn rebuild_rail_items(&mut self) {
        let mut items = Vec::new();
        items.push(RailItem::Header("STATUS"));
        items.push(RailItem::Status(StatusFilter::All));
        items.push(RailItem::Status(StatusFilter::Active));
        for m in ALL_MARKS {
            items.push(RailItem::Status(StatusFilter::Mark(m)));
        }
        items.push(RailItem::Header("CHAINS"));
        items.push(RailItem::AllChains);
        for (ci, _) in self.tree.chain_indices.iter().enumerate() {
            items.push(RailItem::Chain(ci));
        }
        if !self.tree.projects.is_empty() {
            items.push(RailItem::Header("PROJECTS"));
            for proj in &self.tree.projects {
                items.push(RailItem::Project(proj.clone()));
            }
        }
        self.rail_items = items;
        if self.rail_cursor >= self.rail_items.len()
            || !self
                .rail_items
                .get(self.rail_cursor)
                .is_some_and(RailItem::is_selectable)
        {
            self.rail_cursor = self
                .rail_items
                .iter()
                .position(RailItem::is_selectable)
                .unwrap_or(0);
        }
    }

    pub fn selected_node(&self) -> Option<(usize, &IndexedNode)> {
        let key = self.selected_key.as_deref()?;
        self.tree.node_by_key(key)
    }

    pub fn selected_entry_index(&self) -> Option<usize> {
        let key = self.selected_key.as_deref()?;
        self.entries.iter().position(|e| match e {
            TreeEntry::Node(r) => self.tree.nodes[r.node_idx].key == key,
            TreeEntry::StatusHeader { .. } => false,
        })
    }

    pub fn select_key(&mut self, key: String) {
        if self.selected_key.as_deref() != Some(key.as_str()) {
            self.selected_key = Some(key);
            self.inspector_scroll = 0;
            self.bundle_error = None;
        }
    }

    /// Ensure all ancestors of `key` are expanded so it is visible in the tree.
    pub fn reveal_key(&mut self, key: &str) {
        if let Some((idx, _)) = self.tree.node_by_key(key) {
            let ancs = self.tree.ancestors(idx);
            for a in ancs {
                self.collapsed.remove(&self.tree.nodes[a].key);
            }
        }
        self.rebuild_views();
        let visible = self.entries.iter().any(|e| match e {
            TreeEntry::Node(r) => self.tree.nodes[r.node_idx].key == key,
            TreeEntry::StatusHeader { .. } => false,
        });
        if !visible && self.filter.is_active() {
            self.filter.clear();
            self.rebuild_views();
        }
        self.select_key(key.to_string());
    }

    pub fn move_tree_selection(&mut self, delta: isize) {
        let selectable: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| matches!(e, TreeEntry::Node(_)).then_some(i))
            .collect();
        if selectable.is_empty() {
            return;
        }
        let cur_pos = self
            .selected_entry_index()
            .and_then(|ei| selectable.iter().position(|&x| x == ei));
        let next_pos = match cur_pos {
            None => 0,
            Some(p) => {
                if delta < 0 {
                    p.saturating_sub(delta.unsigned_abs())
                } else {
                    (p + delta as usize).min(selectable.len() - 1)
                }
            }
        };
        if let TreeEntry::Node(r) = &self.entries[selectable[next_pos]] {
            let key = self.tree.nodes[r.node_idx].key.clone();
            self.select_key(key);
        }
    }

    pub fn move_tree_to_edge(&mut self, top: bool) {
        let target = if top {
            self.entries.iter().find_map(|e| match e {
                TreeEntry::Node(r) => Some(self.tree.nodes[r.node_idx].key.clone()),
                _ => None,
            })
        } else {
            self.entries.iter().rev().find_map(|e| match e {
                TreeEntry::Node(r) => Some(self.tree.nodes[r.node_idx].key.clone()),
                _ => None,
            })
        };
        if let Some(key) = target {
            self.select_key(key);
        }
    }

    pub fn move_rail_cursor(&mut self, delta: isize) {
        if self.rail_items.is_empty() {
            return;
        }
        let mut pos = self.rail_cursor as isize;
        let step = if delta >= 0 { 1 } else { -1 };
        let steps = delta.unsigned_abs().max(1);
        for _ in 0..steps {
            let mut next = pos + step;
            while next >= 0 && (next as usize) < self.rail_items.len() {
                if self.rail_items[next as usize].is_selectable() {
                    pos = next;
                    break;
                }
                next += step;
            }
        }
        self.rail_cursor = pos.clamp(0, (self.rail_items.len() - 1) as isize) as usize;
    }

    pub fn apply_rail_item(&mut self, idx: usize) {
        let Some(item) = self.rail_items.get(idx).cloned() else {
            return;
        };
        match item {
            RailItem::Header(_) => return,
            RailItem::Status(st) => {
                self.filter.status = st;
                self.set_status(format!("Filter: Status = {}", st.label()));
            }
            RailItem::AllChains => {
                self.filter.chain_index = None;
                self.set_status("Filter: All chains");
            }
            RailItem::Chain(ci) => {
                if self.filter.chain_index == Some(ci) {
                    self.filter.chain_index = None;
                    self.set_status("Cleared chain filter");
                } else {
                    self.filter.chain_index = Some(ci);
                    let name = self
                        .tree
                        .chain_indices
                        .get(ci)
                        .map(|&ni| self.tree.nodes[ni].text.clone())
                        .unwrap_or_else(|| format!("#{}", ci + 1));
                    self.set_status(format!("Filter: Chain = {name}"));
                }
            }
            RailItem::Project(proj) => {
                if self.filter.project.as_deref() == Some(proj.as_str()) {
                    self.filter.project = None;
                    self.set_status("Cleared project filter");
                } else {
                    self.set_status(format!("Filter: Project = {proj}"));
                    self.filter.project = Some(proj);
                }
            }
        }
        self.rail_cursor = idx;
        self.rebuild_views();
    }

    pub fn active_bundle(&self) -> Option<&NodeBundleDto> {
        let (_, node) = self.selected_node()?;
        let id = node.id.as_deref()?;
        self.bundles.get(id)
    }

    pub fn toggle_fold(&mut self, key: &str) {
        if self.collapsed.contains(key) {
            self.collapsed.remove(key);
        } else {
            self.collapsed.insert(key.to_string());
        }
        self.rebuild_views();
    }

    pub fn expand_all(&mut self) {
        self.collapsed.clear();
        self.rebuild_views();
        self.set_status("Expanded all");
    }

    pub fn collapse_all(&mut self) {
        self.collapsed.clear();
        let mut any_inner = false;
        for node in &self.tree.nodes {
            if matches!(node.kind, super::index::IndexedKind::Group | super::index::IndexedKind::Task)
                && !node.children.is_empty()
            {
                self.collapsed.insert(node.key.clone());
                any_inner = true;
            }
        }
        if !any_inner {
            for &ci in &self.tree.chain_indices {
                if !self.tree.nodes[ci].children.is_empty() {
                    self.collapsed.insert(self.tree.nodes[ci].key.clone());
                }
            }
        }
        self.rebuild_views();
        self.set_status("Collapsed all");
    }
}
