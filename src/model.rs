//! Core domain model for the roadmap task tree. FROZEN: leaf modules depend on
//! these exact types.

use serde::{Deserialize, Serialize};

/// The single character inside a checkbox: `- [x]`.
///
/// Mapping (Dataview-native: `status` field is the raw bracket character):
/// - `' '` → [`Mark::Open`]
/// - `'>'` → [`Mark::Ready`]
/// - `'/'` → [`Mark::Started`]
/// - `'!'` → [`Mark::Blocked`]
/// - `'?'` → [`Mark::Review`]
/// - `'x'` / `'X'` → [`Mark::Done`]
/// - `'-'` → [`Mark::Cancelled`]
///
/// Any other character is preserved verbatim as [`Mark::Unknown`] so we never
/// silently drop a line typed by hand.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Mark {
    Open,
    Ready,
    Started,
    Blocked,
    Review,
    Done,
    Cancelled,
    /// A bracket character we don't model. Stored verbatim.
    Unknown(String),
}

impl Mark {
    /// Parse the raw bracket character.
    pub fn from_char(c: char) -> Self {
        match c {
            ' ' => Mark::Open,
            '>' => Mark::Ready,
            '/' => Mark::Started,
            '!' => Mark::Blocked,
            '?' => Mark::Review,
            'x' | 'X' => Mark::Done,
            '-' => Mark::Cancelled,
            other => Mark::Unknown(other.to_string()),
        }
    }

    /// The single character written back inside the brackets.
    pub fn as_char(&self) -> char {
        match self {
            Mark::Open => ' ',
            Mark::Ready => '>',
            Mark::Started => '/',
            Mark::Blocked => '!',
            Mark::Review => '?',
            Mark::Done => 'x',
            Mark::Cancelled => '-',
            Mark::Unknown(s) => s.chars().next().unwrap_or('?'),
        }
    }

    /// Whether Dataview would report `completed` (only x/X).
    pub fn is_done(&self) -> bool {
        matches!(self, Mark::Done)
    }

    /// The key used to set this state from the TUI (`> / ! ? x -`, Space=open).
    pub fn key(&self) -> Option<char> {
        match self {
            Mark::Open => Some(' '),
            Mark::Ready => Some('>'),
            Mark::Started => Some('/'),
            Mark::Blocked => Some('!'),
            Mark::Review => Some('?'),
            Mark::Done => Some('x'),
            Mark::Cancelled => Some('-'),
            Mark::Unknown(_) => None,
        }
    }

    /// Parse a TUI keypress into a mark.
    pub fn from_key(c: char) -> Option<Self> {
        Some(match c {
            ' ' | '0' => Mark::Open,
            '>' | '1' => Mark::Ready,
            '/' | '2' => Mark::Started,
            '!' | '3' => Mark::Blocked,
            '?' | '4' | 'v' => Mark::Review,
            'x' | '5' => Mark::Done,
            '-' | '6' => Mark::Cancelled,
            _ => return None,
        })
    }

    /// Short badge for the TUI.
    pub fn badge(&self) -> &'static str {
        match self {
            Mark::Open => "[ ]",
            Mark::Ready => "[>]",
            Mark::Started => "[/]",
            Mark::Blocked => "[!]",
            Mark::Review => "[?]",
            Mark::Done => "[x]",
            Mark::Cancelled => "[-]",
            // A dynamic char; renderers special-case Unknown.
            Mark::Unknown(_) => "[?]",
        }
    }
}

/// A node id of the form `r12`. Parsed from the Obsidian block id line.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeId(pub String);

impl NodeId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    /// Numeric suffix (`r12` → 12), used to mint fresh ids.
    pub fn num(&self) -> Option<u64> {
        self.0.strip_prefix('r').and_then(|n| n.parse().ok())
    }
}

/// One parsed line in the tree: either a task checkbox or a plain group bullet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    /// Assigned lazily; a freshly hand-typed line has no id yet.
    pub id: Option<NodeId>,
    pub kind: NodeKind,
    /// 0-based line index in the source file.
    pub line: usize,
    /// Original indent prefix, verbatim (tabs/spaces preserved).
    pub indent: String,
    /// Line body after the marker, trailing whitespace trimmed for display.
    pub text: String,
    /// Set only for [`NodeKind::Task`].
    pub mark: Option<Mark>,
    /// Child nodes in source order.
    pub children: Vec<Node>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    Task,
    Group,
}

/// A single `## chain` section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chain {
    pub title: String,
    /// 0-based line index of the `## ` header.
    pub line: usize,
    pub children: Vec<Node>,
}

/// The full parsed roadmap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Tree {
    /// H1 / frontmatter title, whichever applies.
    pub title: Option<String>,
    pub chains: Vec<Chain>,
    /// Total source lines, used by the gateway when inserting anchor lines.
    pub line_count: usize,
}

impl Tree {
    /// Depth-first iteration over every task/group node, with its chain title
    /// and ancestor chain (nearest first in `ancestors`).
    pub fn walk(&self) -> impl Iterator<Item = NodeRef<'_>> {
        let mut out: Vec<NodeRef<'_>> = Vec::new();
        for chain in &self.chains {
            for n in &chain.children {
                push_ref(&mut out, &chain.title, n, Vec::new());
            }
        }
        out.into_iter()
    }

    /// Find a node by block id.
    pub fn find(&self, id: &str) -> Option<NodeRef<'_>> {
        self.walk()
            .find(|r| r.node.id.as_ref().map(|i| i.as_str()) == Some(id))
    }

    /// How many nodes carry this id. Normally exactly 1; a hand copy/paste can
    /// produce duplicates, which the daemon refuses to operate on rather than
    /// silently targeting the first.
    pub fn count_id(&self, id: &str) -> usize {
        self.walk()
            .filter(|r| r.node.id.as_ref().map(|i| i.as_str()) == Some(id))
            .count()
    }

    /// Every descendant of `id` that is a task and not done (used for prompt
    /// assembly). Returns node refs in DFS order.
    pub fn open_descendants<'a>(&'a self, id: &str) -> Vec<NodeRef<'a>> {
        match self.find(id) {
            Some(r) => r
                .node
                .children
                .iter()
                .flat_map(|c| subtree(c))
                .filter(|n| n.kind == NodeKind::Task && !n.mark.as_ref().is_some_and(Mark::is_done))
                .map(|n| NodeRef {
                    chain: r.chain,
                    ancestors: vec![],
                    node: n,
                })
                .collect(),
            None => Vec::new(),
        }
    }
}

fn subtree(n: &Node) -> Vec<&Node> {
    let mut out = vec![n];
    for c in &n.children {
        out.extend(subtree(c));
    }
    out
}

fn push_ref<'a>(
    out: &mut Vec<NodeRef<'a>>,
    chain: &'a str,
    node: &'a Node,
    ancestors: Vec<&'a Node>,
) {
    out.push(NodeRef {
        chain,
        node,
        ancestors: ancestors.clone(),
    });
    for child in &node.children {
        let mut a = ancestors.clone();
        a.push(node);
        push_ref(out, chain, child, a);
    }
}

/// Borrowed view of a node in context.
#[derive(Clone, Debug)]
pub struct NodeRef<'a> {
    pub chain: &'a str,
    pub node: &'a Node,
    /// Parent-first ancestors (immediate parent last).
    pub ancestors: Vec<&'a Node>,
}

impl Node {
    /// Whether this task is blocked by unfinished task descendants.
    pub fn has_open_task_children(&self) -> bool {
        self.children
            .iter()
            .flat_map(subtree)
            .any(|n| n.kind == NodeKind::Task && !n.mark.as_ref().is_some_and(Mark::is_done))
    }
}
