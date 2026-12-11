//! Normalized tree index, filter visibility, rollups, and snapshot/bundle DTOs
//! mirroring Ovis's Roadboard workspace model.

use std::collections::{BTreeSet, HashMap, HashSet};

use ratatui::style::{Color, Modifier, Style};
use serde::Deserialize;

use crate::model::{Mark, Node, NodeKind, Tree};
use crate::protocol::{CommentDto, CoordinatorHandoffDto, RunDto};

/// The 7 canonical task states in Ovis order (hotkeys 0..=6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KnownMark {
    Open,
    Ready,
    Started,
    Review,
    Blocked,
    Done,
    Cancelled,
}

pub const ALL_MARKS: [KnownMark; 7] = [
    KnownMark::Open,
    KnownMark::Ready,
    KnownMark::Started,
    KnownMark::Review,
    KnownMark::Blocked,
    KnownMark::Done,
    KnownMark::Cancelled,
];

impl KnownMark {
    pub fn from_model(m: Option<&Mark>) -> Self {
        match m {
            Some(Mark::Open) | None => KnownMark::Open,
            Some(Mark::Ready) => KnownMark::Ready,
            Some(Mark::Started) => KnownMark::Started,
            Some(Mark::Review) => KnownMark::Review,
            Some(Mark::Blocked) => KnownMark::Blocked,
            Some(Mark::Done) => KnownMark::Done,
            Some(Mark::Cancelled) => KnownMark::Cancelled,
            Some(Mark::Unknown(_)) => KnownMark::Open,
        }
    }

    pub fn to_model(self) -> Mark {
        match self {
            KnownMark::Open => Mark::Open,
            KnownMark::Ready => Mark::Ready,
            KnownMark::Started => Mark::Started,
            KnownMark::Review => Mark::Review,
            KnownMark::Blocked => Mark::Blocked,
            KnownMark::Done => Mark::Done,
            KnownMark::Cancelled => Mark::Cancelled,
        }
    }

    pub fn as_wire_char(self) -> char {
        self.to_model().as_char()
    }

    pub fn hotkey(self) -> char {
        match self {
            KnownMark::Open => '0',
            KnownMark::Ready => '1',
            KnownMark::Started => '2',
            KnownMark::Review => '3',
            KnownMark::Blocked => '4',
            KnownMark::Done => '5',
            KnownMark::Cancelled => '6',
        }
    }

    pub fn from_hotkey(c: char) -> Option<Self> {
        match c {
            '0' => Some(KnownMark::Open),
            '1' | '>' => Some(KnownMark::Ready),
            '2' => Some(KnownMark::Started),
            '3' => Some(KnownMark::Review),
            '4' | '!' => Some(KnownMark::Blocked),
            '5' => Some(KnownMark::Done),
            '6' | '-' => Some(KnownMark::Cancelled),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KnownMark::Open => "Open",
            KnownMark::Ready => "Ready",
            KnownMark::Started => "Started",
            KnownMark::Review => "Review",
            KnownMark::Blocked => "Blocked",
            KnownMark::Done => "Done",
            KnownMark::Cancelled => "Cancelled",
        }
    }

    /// Crisp single-cell glyph matching Ovis's SVG status marks.
    pub fn glyph(self) -> &'static str {
        match self {
            KnownMark::Open => "○",
            KnownMark::Ready => "▸",
            KnownMark::Started => "◐",
            KnownMark::Review => "?",
            KnownMark::Blocked => "!",
            KnownMark::Done => "●",
            KnownMark::Cancelled => "⊘",
        }
    }

    pub fn is_active(self) -> bool {
        !matches!(self, KnownMark::Done | KnownMark::Cancelled)
    }

    pub fn color(self) -> Color {
        match self {
            KnownMark::Open => Color::Reset,
            KnownMark::Ready => Color::Cyan,
            KnownMark::Started => Color::Yellow,
            KnownMark::Review => Color::Magenta,
            KnownMark::Blocked => Color::Red,
            KnownMark::Done => Color::Green,
            KnownMark::Cancelled => Color::DarkGray,
        }
    }

    pub fn glyph_style(self) -> Style {
        let base = Style::default().fg(self.color());
        match self {
            KnownMark::Open | KnownMark::Cancelled => base.add_modifier(Modifier::DIM),
            KnownMark::Started | KnownMark::Blocked => base.add_modifier(Modifier::BOLD),
            _ => base,
        }
    }

    pub fn text_style(self) -> Style {
        match self {
            KnownMark::Started => Style::default().add_modifier(Modifier::BOLD),
            KnownMark::Blocked => Style::default().fg(Color::Red),
            KnownMark::Done => Style::default().add_modifier(Modifier::DIM),
            KnownMark::Cancelled => Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM | Modifier::CROSSED_OUT),
            _ => Style::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexedKind {
    Chain,
    Group,
    Task,
}

#[derive(Clone, Debug)]
pub struct IndexedNode {
    pub key: String,
    pub id: Option<String>,
    pub kind: IndexedKind,
    pub chain_title: String,
    pub chain_index: usize,
    pub text: String,
    pub mark: Option<KnownMark>,
    pub raw_mark: Option<Mark>,
    /// 0-based line index in roadmap.md (matches daemon protocol).
    pub line0: usize,
    /// 1-based line number for display (`L#`).
    pub line1: usize,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub priority: bool,
    pub own_project: Option<String>,
    pub effective_project: Option<String>,
    pub project_inherited_from: Option<String>,
    pub own_machine: Option<String>,
    pub own_cwd: Option<String>,
    pub latest_handoff: Option<CoordinatorHandoffDto>,
    pub handoff_count: usize,
    pub comment_count: usize,
    pub run_count: usize,
    pub latest_run_status: Option<String>,
    pub has_description: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rollup {
    pub total: usize,
    pub done: usize,
    pub active: usize,
    pub cancelled: usize,
    pub non_cancelled: usize,
    pub started: usize,
    pub blocked: usize,
    pub review: usize,
}

#[derive(Clone, Debug, Default)]
pub struct GlobalStats {
    pub total: usize,
    pub active: usize,
    pub done: usize,
    pub cancelled: usize,
    pub non_cancelled: usize,
    pub counts: [usize; 7],
}

impl GlobalStats {
    pub fn count(&self, m: KnownMark) -> usize {
        self.counts[mark_index(m)]
    }
}

fn mark_index(m: KnownMark) -> usize {
    match m {
        KnownMark::Open => 0,
        KnownMark::Ready => 1,
        KnownMark::Started => 2,
        KnownMark::Review => 3,
        KnownMark::Blocked => 4,
        KnownMark::Done => 5,
        KnownMark::Cancelled => 6,
    }
}

#[derive(Clone, Debug, Default)]
pub struct MachineSummary {
    pub label: String,
    pub target: String,
    pub enabled: bool,
    pub reachable: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectSummary {
    pub slug: String,
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct IndexedTree {
    pub title: String,
    pub file_path: String,
    pub nodes: Vec<IndexedNode>,
    pub by_key: HashMap<String, usize>,
    pub by_id: HashMap<String, usize>,
    pub chain_indices: Vec<usize>,
    pub all_task_indices: Vec<usize>,
    pub projects: Vec<String>,
    pub project_counts: HashMap<String, usize>,
    pub project_infos: Vec<ProjectSummary>,
    pub machines: Vec<MachineSummary>,
    pub stats: GlobalStats,
    pub unnumbered_tasks: usize,
}

impl IndexedTree {
    pub fn from_snapshot_value(val: &serde_json::Value) -> Result<Self, serde_json::Error> {
        let dto: BoardSnapshotDto = serde_json::from_value(val.clone())?;
        Ok(Self::build(
            dto.tree,
            dto.meta.title.or(dto.meta.vault_name),
            dto.meta.path.or(dto.meta.file).unwrap_or_default(),
            dto.node_summaries,
            dto.projects,
            dto.machines,
        ))
    }

    /// Fallback builder for older daemons that only support `GetTree`.
    pub fn from_tree_snapshot(
        tree: Tree,
        path: String,
        handoffs: Vec<CoordinatorHandoffDto>,
    ) -> Self {
        let mut summaries: HashMap<String, NodeSummaryDto> = HashMap::new();
        for h in handoffs {
            let entry = summaries.entry(h.node_id.clone()).or_default();
            entry.handoff_count += 1;
            if entry.latest_handoff.is_none() {
                entry.latest_handoff = Some(h);
            }
        }
        Self::build(tree, None, path, summaries, Vec::new(), Vec::new())
    }

    fn build(
        tree: Tree,
        meta_title: Option<String>,
        file_path: String,
        summaries: HashMap<String, NodeSummaryDto>,
        projects: Vec<ProjectInfoDto>,
        machines: Vec<MachineInfoDto>,
    ) -> Self {
        let title = tree
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or(meta_title)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Roadmap".to_string());

        let mut indexed = IndexedTree {
            title,
            file_path,
            project_infos: projects
                .into_iter()
                .filter_map(|p| {
                    let slug = p.slug.or(p.name)?;
                    Some(ProjectSummary {
                        slug,
                        summary: p.summary,
                    })
                })
                .collect(),
            machines: machines
                .into_iter()
                .filter_map(|m| {
                    let label = m.label.or(m.name)?;
                    Some(MachineSummary {
                        label,
                        target: m.target.unwrap_or_default(),
                        enabled: m.enabled.unwrap_or(true),
                        reachable: m.reachable,
                    })
                })
                .collect(),
            ..Default::default()
        };

        for (chain_index, chain) in tree.chains.iter().enumerate() {
            let chain_key = format!("c:{chain_index}");
            let chain_idx = indexed.nodes.len();
            indexed.nodes.push(IndexedNode {
                key: chain_key.clone(),
                id: None,
                kind: IndexedKind::Chain,
                chain_title: chain.title.clone(),
                chain_index,
                text: if chain.title.is_empty() {
                    format!("Chain {}", chain_index + 1)
                } else {
                    chain.title.clone()
                },
                mark: None,
                raw_mark: None,
                line0: chain.line,
                line1: chain.line + 1,
                parent: None,
                children: Vec::new(),
                priority: false,
                own_project: None,
                effective_project: None,
                project_inherited_from: None,
                own_machine: None,
                own_cwd: None,
                latest_handoff: None,
                handoff_count: 0,
                comment_count: 0,
                run_count: 0,
                latest_run_status: None,
                has_description: false,
            });
            indexed.by_key.insert(chain_key, chain_idx);
            indexed.chain_indices.push(chain_idx);

            indexed.attach_nodes(
                &chain.children,
                chain_idx,
                &chain.title,
                chain_index,
                None,
                None,
                &summaries,
            );
        }

        let mut project_set: BTreeSet<String> = indexed
            .project_infos
            .iter()
            .map(|p| p.slug.clone())
            .collect();
        for &task_idx in &indexed.all_task_indices {
            let task = &indexed.nodes[task_idx];
            let m = task.mark.unwrap_or(KnownMark::Open);
            indexed.stats.total += 1;
            indexed.stats.counts[mark_index(m)] += 1;
            match m {
                KnownMark::Done => indexed.stats.done += 1,
                KnownMark::Cancelled => indexed.stats.cancelled += 1,
                _ => indexed.stats.active += 1,
            }
            if task.id.is_none() {
                indexed.unnumbered_tasks += 1;
            }
            if let Some(proj) = &task.effective_project {
                project_set.insert(proj.clone());
                *indexed.project_counts.entry(proj.clone()).or_insert(0) += 1;
            }
        }
        indexed.stats.non_cancelled = indexed.stats.done + indexed.stats.active;
        indexed.projects = project_set.into_iter().collect();

        indexed
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_nodes(
        &mut self,
        raw_nodes: &[Node],
        parent_idx: usize,
        chain_title: &str,
        chain_index: usize,
        inherited_project: Option<&str>,
        inherited_from: Option<&str>,
        summaries: &HashMap<String, NodeSummaryDto>,
    ) {
        for raw in raw_nodes {
            let is_task = raw.kind == NodeKind::Task;
            let line1 = raw.line + 1;
            let node_id = raw.id.as_ref().map(|i| i.0.clone());
            let key = match (is_task, &node_id) {
                (true, Some(id)) => id.clone(),
                (true, None) => format!("t:{chain_index}:{line1}"),
                (false, Some(id)) => format!("g:{id}"),
                (false, None) => format!("g:{chain_index}:{line1}"),
            };
            let summary = node_id.as_deref().and_then(|id| summaries.get(id));
            let own_project = summary.and_then(|s| s.own_project.clone());
            let effective_project = own_project
                .clone()
                .or_else(|| inherited_project.map(str::to_string));
            let project_inherited_from = if own_project.is_none() {
                inherited_from.map(str::to_string)
            } else {
                None
            };
            let mark = is_task.then(|| KnownMark::from_model(raw.mark.as_ref()));
            let handoff_count = summary
                .map(|s| {
                    if s.handoff_count > 0 {
                        s.handoff_count
                    } else if s.latest_handoff.is_some() {
                        1
                    } else {
                        0
                    }
                })
                .unwrap_or(0);

            let idx = self.nodes.len();
            self.nodes.push(IndexedNode {
                key: key.clone(),
                id: node_id.clone(),
                kind: if is_task {
                    IndexedKind::Task
                } else {
                    IndexedKind::Group
                },
                chain_title: chain_title.to_string(),
                chain_index,
                text: raw.text.clone(),
                mark,
                raw_mark: if is_task { raw.mark.clone() } else { None },
                line0: raw.line,
                line1,
                parent: Some(parent_idx),
                children: Vec::new(),
                priority: is_task && raw.text.trim_start().starts_with("!!!"),
                own_project: own_project.clone(),
                effective_project: effective_project.clone(),
                project_inherited_from,
                own_machine: summary.and_then(|s| s.own_machine.clone()),
                own_cwd: summary.and_then(|s| s.own_cwd.clone()),
                latest_handoff: summary.and_then(|s| s.latest_handoff.clone()),
                handoff_count,
                comment_count: summary.map(|s| s.comment_count).unwrap_or(0),
                run_count: summary.map(|s| s.run_count).unwrap_or(0),
                latest_run_status: summary
                    .and_then(|s| s.latest_run.as_ref())
                    .map(|r| r.status.clone()),
                has_description: summary.map(|s| s.has_description).unwrap_or(false),
            });

            self.by_key.insert(key.clone(), idx);
            if let Some(id) = &node_id {
                self.by_id.insert(id.clone(), idx);
            }
            if is_task {
                self.all_task_indices.push(idx);
            }
            self.nodes[parent_idx].children.push(idx);

            let next_proj = own_project
                .as_deref()
                .or(inherited_project);
            let next_from = if own_project.is_some() {
                node_id.as_deref().or(Some(key.as_str()))
            } else {
                inherited_from
            };
            self.attach_nodes(
                &raw.children,
                idx,
                chain_title,
                chain_index,
                next_proj,
                next_from,
                summaries,
            );
        }
    }

    pub fn node_by_key(&self, key: &str) -> Option<(usize, &IndexedNode)> {
        let &idx = self.by_key.get(key).or_else(|| self.by_id.get(key))?;
        Some((idx, &self.nodes[idx]))
    }

    pub fn ancestors(&self, idx: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut cur = self.nodes.get(idx).and_then(|n| n.parent);
        while let Some(p) = cur {
            out.push(p);
            cur = self.nodes[p].parent;
        }
        out.reverse();
        out
    }

    pub fn breadcrumb_text(&self, idx: usize) -> String {
        self.ancestors(idx)
            .into_iter()
            .map(|a| self.nodes[a].text.as_str())
            .collect::<Vec<_>>()
            .join(" / ")
    }

    pub fn rollup(&self, idx: usize) -> Rollup {
        let mut r = Rollup::default();
        self.walk_rollup(idx, &mut r);
        r.non_cancelled = r.done + r.active;
        r
    }

    fn walk_rollup(&self, idx: usize, r: &mut Rollup) {
        for &child in &self.nodes[idx].children {
            let n = &self.nodes[child];
            if n.kind == IndexedKind::Task {
                r.total += 1;
                match n.mark.unwrap_or(KnownMark::Open) {
                    KnownMark::Done => r.done += 1,
                    KnownMark::Cancelled => r.cancelled += 1,
                    m => {
                        r.active += 1;
                        match m {
                            KnownMark::Started => r.started += 1,
                            KnownMark::Blocked => r.blocked += 1,
                            KnownMark::Review => r.review += 1,
                            _ => {}
                        }
                    }
                }
            }
            self.walk_rollup(child, r);
        }
    }

    pub fn compute_visibility(&self, filter: &FilterCriteria) -> FilterVisibility {
        let mut direct_matches = HashSet::new();
        let mut visible = HashSet::new();
        if !filter.is_active() {
            for idx in 0..self.nodes.len() {
                visible.insert(idx);
            }
            return FilterVisibility {
                direct_matches,
                visible,
            };
        }

        for &task_idx in &self.all_task_indices {
            if filter.matches_task(&self.nodes[task_idx]) {
                direct_matches.insert(task_idx);
                visible.insert(task_idx);
                for anc in self.ancestors(task_idx) {
                    visible.insert(anc);
                }
            }
        }

        // Chain-only filter preserves empty groups inside that chain (matches Ovis).
        if filter.chain_index.is_some()
            && filter.status == StatusFilter::All
            && filter.project.is_none()
        {
            if let Some(ci) = filter.chain_index {
                if let Some(&chain_idx) = self.chain_indices.get(ci) {
                    self.mark_descendants(chain_idx, &mut visible);
                }
            }
        }

        FilterVisibility {
            direct_matches,
            visible,
        }
    }

    fn mark_descendants(&self, idx: usize, visible: &mut HashSet<usize>) {
        visible.insert(idx);
        for &child in &self.nodes[idx].children {
            self.mark_descendants(child, visible);
        }
    }

    /// Build the ordered visible rows for the center Tree canvas.
    pub fn visible_rows(
        &self,
        collapsed: &HashSet<String>,
        filter: &FilterCriteria,
        group_mode: GroupMode,
    ) -> Vec<TreeEntry> {
        let filtering = filter.is_active();
        let vis = self.compute_visibility(filter);
        let mut out = Vec::new();

        match group_mode {
            GroupMode::Status => {
                for state in ALL_MARKS {
                    let matching: Vec<usize> = self
                        .all_task_indices
                        .iter()
                        .copied()
                        .filter(|&idx| {
                            self.nodes[idx].mark == Some(state)
                                && (!filtering || vis.direct_matches.contains(&idx))
                        })
                        .collect();
                    if matching.is_empty() {
                        continue;
                    }
                    out.push(TreeEntry::StatusHeader {
                        mark: state,
                        count: matching.len(),
                    });
                    for idx in matching {
                        out.push(TreeEntry::Node(VisibleNodeRow {
                            node_idx: idx,
                            depth: 0,
                            guides: Vec::new(),
                            is_last: false,
                            has_children: false,
                            is_collapsed: false,
                            is_ancestor_context: false,
                            show_crumb: true,
                        }));
                    }
                }
            }
            GroupMode::Hierarchy => {
                for &chain_idx in &self.chain_indices {
                    if filtering && !vis.visible.contains(&chain_idx) {
                        continue;
                    }
                    let chain = &self.nodes[chain_idx];
                    let visible_kids: Vec<usize> = chain
                        .children
                        .iter()
                        .copied()
                        .filter(|c| !filtering || vis.visible.contains(c))
                        .collect();
                    let has_children = !chain.children.is_empty();
                    let is_collapsed = !filtering && collapsed.contains(&chain.key);
                    out.push(TreeEntry::Node(VisibleNodeRow {
                        node_idx: chain_idx,
                        depth: 0,
                        guides: Vec::new(),
                        is_last: false,
                        has_children,
                        is_collapsed,
                        is_ancestor_context: false,
                        show_crumb: false,
                    }));
                    if !is_collapsed {
                        let count = visible_kids.len();
                        for (pos, child_idx) in visible_kids.into_iter().enumerate() {
                            self.push_hierarchy_node(
                                child_idx,
                                1,
                                Vec::new(),
                                pos + 1 == count,
                                collapsed,
                                filtering,
                                &vis,
                                &mut out,
                            );
                        }
                    }
                }
            }
        }

        out
    }

    #[allow(clippy::too_many_arguments)]
    fn push_hierarchy_node(
        &self,
        node_idx: usize,
        depth: usize,
        guides: Vec<bool>,
        is_last: bool,
        collapsed: &HashSet<String>,
        filtering: bool,
        vis: &FilterVisibility,
        out: &mut Vec<TreeEntry>,
    ) {
        let node = &self.nodes[node_idx];
        let has_children = !node.children.is_empty();
        let is_collapsed = !filtering && collapsed.contains(&node.key);
        let is_ancestor_context =
            filtering && node.kind == IndexedKind::Task && !vis.direct_matches.contains(&node_idx);

        out.push(TreeEntry::Node(VisibleNodeRow {
            node_idx,
            depth,
            guides: guides.clone(),
            is_last,
            has_children,
            is_collapsed,
            is_ancestor_context,
            show_crumb: false,
        }));

        if is_collapsed {
            return;
        }

        let visible_kids: Vec<usize> = node
            .children
            .iter()
            .copied()
            .filter(|c| !filtering || vis.visible.contains(c))
            .collect();
        let count = visible_kids.len();
        let mut child_guides = guides;
        if depth >= 2 {
            child_guides.push(!is_last);
        }
        for (pos, child_idx) in visible_kids.into_iter().enumerate() {
            self.push_hierarchy_node(
                child_idx,
                depth + 1,
                child_guides.clone(),
                pos + 1 == count,
                collapsed,
                filtering,
                vis,
                out,
            );
        }
    }

    /// Fuzzy search across all chains, groups, tasks, IDs, projects, and breadcrumbs.
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let mut hits = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            let crumb = self.breadcrumb_text(idx);
            let haystack = format!(
                "{} {} {} {}",
                node.id.as_deref().unwrap_or(""),
                node.text,
                node.effective_project.as_deref().unwrap_or(""),
                crumb
            );
            if let Some(score) = fuzzy_score(&haystack, query) {
                hits.push(SearchHit {
                    node_idx: idx,
                    crumb,
                    score,
                });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| self.nodes[a.node_idx].line1.cmp(&self.nodes[b.node_idx].line1))
        });
        hits.truncate(limit);
        hits
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StatusFilter {
    #[default]
    All,
    Active,
    Mark(KnownMark),
}

impl StatusFilter {
    pub fn label(self) -> &'static str {
        match self {
            StatusFilter::All => "All",
            StatusFilter::Active => "Active",
            StatusFilter::Mark(m) => m.label(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterCriteria {
    pub status: StatusFilter,
    pub chain_index: Option<usize>,
    pub project: Option<String>,
}

impl FilterCriteria {
    pub fn is_active(&self) -> bool {
        self.status != StatusFilter::All || self.chain_index.is_some() || self.project.is_some()
    }

    pub fn clear(&mut self) {
        self.status = StatusFilter::All;
        self.chain_index = None;
        self.project = None;
    }

    pub fn matches_task(&self, node: &IndexedNode) -> bool {
        if node.kind != IndexedKind::Task {
            return false;
        }
        if let Some(ci) = self.chain_index {
            if node.chain_index != ci {
                return false;
            }
        }
        if let Some(proj) = &self.project {
            if node.effective_project.as_deref() != Some(proj.as_str()) {
                return false;
            }
        }
        match self.status {
            StatusFilter::All => true,
            StatusFilter::Active => node.mark.is_some_and(KnownMark::is_active),
            StatusFilter::Mark(m) => node.mark == Some(m),
        }
    }
}

pub struct FilterVisibility {
    pub direct_matches: HashSet<usize>,
    pub visible: HashSet<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GroupMode {
    #[default]
    Hierarchy,
    Status,
}

impl GroupMode {
    pub fn toggle(self) -> Self {
        match self {
            GroupMode::Hierarchy => GroupMode::Status,
            GroupMode::Status => GroupMode::Hierarchy,
        }
    }
}

#[derive(Clone, Debug)]
pub enum TreeEntry {
    StatusHeader { mark: KnownMark, count: usize },
    Node(VisibleNodeRow),
}

#[derive(Clone, Debug)]
pub struct VisibleNodeRow {
    pub node_idx: usize,
    pub depth: usize,
    pub guides: Vec<bool>,
    pub is_last: bool,
    pub has_children: bool,
    pub is_collapsed: bool,
    pub is_ancestor_context: bool,
    pub show_crumb: bool,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub node_idx: usize,
    pub crumb: String,
    pub score: i32,
}

/// Fuzzy score mirroring Ovis's `RoadboardPalette.tsx`.
pub fn fuzzy_score(haystack: &str, query: &str) -> Option<i32> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(1);
    }
    let h = haystack.to_lowercase();
    if h == q {
        return Some(1000);
    }
    if let Some(pos) = h.find(&q) {
        return Some(500 - pos.min(400) as i32);
    }
    let q_chars: Vec<char> = q.chars().collect();
    let mut qi = 0usize;
    let mut score = 0i32;
    let mut streak = 0i32;
    for ch in h.chars() {
        if qi < q_chars.len() && ch == q_chars[qi] {
            qi += 1;
            streak += 1;
            score += 10 + streak * 4;
        } else {
            streak = 0;
        }
    }
    (qi == q_chars.len()).then_some(score)
}

/// Strip a leading `# Description` / `## Description` heading for clean display.
pub fn strip_desc_heading(markdown: &str) -> String {
    let trimmed = markdown.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("## Description")
        .or_else(|| trimmed.strip_prefix("# Description"))
        .or_else(|| trimmed.strip_prefix("## description"))
        .or_else(|| trimmed.strip_prefix("# description"))
    {
        if rest.is_empty() || rest.starts_with('\n') || rest.starts_with('\r') {
            return rest.trim().to_string();
        }
    }
    markdown.trim().to_string()
}

/* ---------- Wire DTOs for GetBoardSnapshot & GetNodeBundle ---------- */

#[derive(Clone, Debug, Default, Deserialize)]
struct BoardSnapshotDto {
    #[serde(default)]
    meta: MetaDto,
    #[serde(default)]
    machines: Vec<MachineInfoDto>,
    #[serde(default)]
    projects: Vec<ProjectInfoDto>,
    #[serde(default)]
    tree: Tree,
    #[serde(default)]
    node_summaries: HashMap<String, NodeSummaryDto>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct MetaDto {
    path: Option<String>,
    file: Option<String>,
    title: Option<String>,
    vault_name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct MachineInfoDto {
    label: Option<String>,
    name: Option<String>,
    target: Option<String>,
    enabled: Option<bool>,
    reachable: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ProjectInfoDto {
    slug: Option<String>,
    name: Option<String>,
    summary: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct NodeSummaryDto {
    #[serde(default)]
    own_project: Option<String>,
    #[serde(default)]
    own_machine: Option<String>,
    #[serde(default)]
    own_cwd: Option<String>,
    #[serde(default)]
    comment_count: usize,
    #[serde(default)]
    run_count: usize,
    #[serde(default)]
    handoff_count: usize,
    #[serde(default)]
    latest_run: Option<RunDto>,
    #[serde(default)]
    latest_handoff: Option<CoordinatorHandoffDto>,
    #[serde(default)]
    has_description: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeBundleDto {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub detail: Option<NodeDetailDto>,
    #[serde(default)]
    pub comments: Vec<CommentDto>,
    #[serde(default)]
    pub runs: Vec<RunDto>,
    #[serde(default)]
    pub handoffs: Vec<CoordinatorHandoffDto>,
    #[serde(default)]
    pub binding: Option<BundleBindingDto>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeDetailDto {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub frontmatter: HashMap<String, String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BundleBindingDto {
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub cwd_exists: Option<bool>,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub timeout_minutes: u64,
    #[serde(default)]
    pub machine: Option<String>,
    #[serde(default)]
    pub machine_reachable: Option<bool>,
    #[serde(default)]
    pub bound_workspace: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub sources: HashMap<String, String>,
    #[serde(default)]
    pub has_description: bool,
    #[serde(default)]
    pub needs_binding: bool,
}
