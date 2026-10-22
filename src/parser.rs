//! Fence-aware, line-level roadmap parser. Pure functions, no I/O.
//!
//! Mirrors the proven state machine in the Vault Task Kanban Python server
//! (`tmp/bug-review-kanban/server.py::parse_roadmap`), extended for:
//!   - any single bracket character (7-state marks), not just `[ xX]`
//!   - Obsidian block-id anchor lines (`\t^r12`) that attach to the bullet
//!     immediately above.
//!
//! Anchor attachment was verified against Obsidian's metadata cache: the `^id`
//! line must be placed directly AFTER the bullet line and BEFORE its first
//! child to attach to the parent item.

use std::sync::LazyLock;

use regex::Regex;

use crate::model::{Chain, Mark, Node, NodeKind, Tree};

// NOTE: `regex` is pulled in transitively; declare it in Cargo.toml. We keep a
// single compiled set.
static TASK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?P<indent>[ \t]*)- \[(?P<mark>.)\] (?P<body>.*)$").unwrap());
static GROUP_RE: LazyLock<Regex> =
    // Plain `- text`; the lookahead "not a checkbox" is enforced in code (the
    // task regex is tried first and bodies starting with '[' are rejected).
    LazyLock::new(|| Regex::new(r"^(?P<indent>[ \t]*)- (?P<body>.+)$").unwrap());

/// Trailing inline id wikilink: `  [[r12]]` or `  [[r12|alias]]`.
/// Captures just the digits-bearing token `r12`; the visible text excludes it.
static INLINE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\[\[r(?P<num>\d+)(?:\|[^\]]*)?\]\]\s*$").unwrap());

/// Split a task/group body into (display text, optional inline id). The id is
/// the stable node identity carried by a trailing `[[rN]]` wikilink; it is
/// stripped from what the user sees.
pub(crate) fn split_inline_id(body: &str) -> (String, Option<String>) {
    if let Some(m) = INLINE_ID_RE.captures(body) {
        let num = m.name("num").unwrap().as_str();
        let text = body[..m.get(0).unwrap().start()].trim_end().to_string();
        (text, Some(format!("r{num}")))
    } else {
        (body.trim_end().to_string(), None)
    }
}

/// Parse the full roadmap document.
///
/// Rules (byte-compatible with the Python reference):
/// - Optional YAML frontmatter at the very top (`---` … `---`); extracts
///   `title:` only, performs no task detection inside.
/// - A line whose `trim_start()` starts with ```` ``` ```` toggles a
///   FILE-LEVEL fence (indentation-insensitive). Fenced lines are skipped
///   entirely, including lines that look like bullets or anchors.
/// - `# ` sets the root label (the LAST H1 wins, matching the Python
///   reference's `root_label` overwrite); `## ` opens a new chain and clears
///   the indent stack; deeper headings are ignored.
/// - Indentation is counted in raw characters (a tab counts as 1), matching
///   the Python `len(group(1))`. Original indent prefix is preserved verbatim.
pub fn parse(text: &str) -> Tree {
    let lines: Vec<&str> = text.lines().collect();
    let mut tree = Tree {
        title: None,
        chains: Vec::new(),
        line_count: lines.len(),
    };

    // Frontmatter title extraction (Python `fm_title`).
    let mut fm_title: Option<String> = None;
    if !lines.is_empty() && lines[0].trim() == "---" {
        for raw in &lines[1..] {
            if raw.trim() == "---" {
                break;
            }
            if let Some(rest) = raw.strip_prefix("title:") {
                let v = rest.trim().trim_matches(['"', '\'']).trim();
                if !v.is_empty() {
                    fm_title = Some(v.to_string());
                }
            }
        }
    }

    let mut in_fence = false;
    let mut current: Option<usize> = None; // index into tree.chains
    // (indent_len, chain-relative node index path). We build with a stack of
    // indices into the current chain's nested children.
    let mut stack: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut h1_title: Option<String> = None;

    for (idx, raw) in lines.iter().enumerate() {
        // File-level fence toggle, indentation-insensitive, fence line skipped.
        if raw.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        if let Some(rest) = raw.strip_prefix("# ") {
            // The Python reference overwrites root_label on every H1, so the
            // LAST H1 wins. A frontmatter title still takes precedence below.
            let v = rest.trim();
            if !v.is_empty() {
                h1_title = Some(v.to_string());
            }
            continue;
        }
        if let Some(rest) = raw.strip_prefix("## ") {
            tree.chains.push(Chain {
                title: rest.trim().to_string(),
                line: idx,
                children: Vec::new(),
            });
            current = Some(tree.chains.len() - 1);
            stack.clear();
            continue;
        }
        // Other headings / prose are ignored (but do not clear the stack).
        let ci = match current {
            Some(ci) => ci,
            None => continue,
        };

        // Anchor line: attach id to the bullet immediately above (the top of
        // stack). Verified against Obsidian's metadata cache: the anchor must
        // directly follow the bullet and precede its first child.
        if let Some(token) = anchor_token(raw) {
            if let Some((_, path)) = stack.last() {
                let node = navigate_mut(&mut tree.chains[ci].children, path);
                if node.id.is_none() {
                    // Preserve the literal token (e.g. a hand-typed ^r007
                    // stays "r007"); do not renormalize its digits.
                    node.id = Some(crate::model::NodeId(token));
                }
            }
            continue;
        }

        if let Some(c) = TASK_RE.captures(raw) {
            let indent = c.name("indent").unwrap().as_str();
            let mark = Mark::from_char(c.name("mark").unwrap().as_str().chars().next().unwrap());
            let body_raw = c.name("body").unwrap().as_str().trim();
            let (body, inline_id) = split_inline_id(body_raw);
            push_node(
                &mut tree.chains[ci].children,
                &mut stack,
                idx,
                indent,
                body,
                Some(mark),
            );
            if let Some(id) = inline_id
                && let Some((_, path)) = stack.last()
            {
                let node = navigate_mut(&mut tree.chains[ci].children, path);
                if node.id.is_none() {
                    node.id = Some(crate::model::NodeId(id));
                }
            }
            continue;
        }
        if let Some(c) = GROUP_RE.captures(raw) {
            let indent = c.name("indent").unwrap().as_str();
            let (body, inline_id) = split_inline_id(c.name("body").unwrap().as_str().trim());
            // Reject a checkbox body (task regex should have consumed it; this
            // guards the malformed `- [x]` shape so it is never a "group").
            if body.starts_with('[') {
                continue;
            }
            push_node(
                &mut tree.chains[ci].children,
                &mut stack,
                idx,
                indent,
                body,
                None,
            );
            if let Some(id) = inline_id
                && let Some((_, path)) = stack.last()
            {
                let node = navigate_mut(&mut tree.chains[ci].children, path);
                if node.kind == NodeKind::Group && node.id.is_none() {
                    node.id = Some(crate::model::NodeId(id));
                }
            }
            continue;
        }
    }

    tree.title = fm_title.or(h1_title);
    tree
}

/// Match a standalone block-id anchor line `^r12` (leading indent allowed). Returns the LITERAL id token, preserving any leading zeros (a hand-typed
/// `^r007` yields "r007", not "r7"). This is the ONLY anchor syntax recognized.
pub(crate) fn anchor_token(raw: &str) -> Option<String> {
    let token = raw.trim_start().strip_prefix('^')?.trim_end();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    let digits = token.strip_prefix('r')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(token.to_string())
}

/// Whether a string is a legal node id token (`r` followed by digits), used to
/// validate ids before they reach filesystem paths or the JS gateway.
pub fn is_valid_id(token: &str) -> bool {
    matches!(token.strip_prefix('r'), Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn push_node(
    roots: &mut Vec<Node>,
    stack: &mut Vec<(usize, Vec<usize>)>,
    line: usize,
    indent: &str,
    text: String,
    mark: Option<Mark>,
) {
    let indent_len = indent.len();
    while stack.last().is_some_and(|(ind, _)| *ind >= indent_len) {
        stack.pop();
    }
    let node = Node {
        id: None,
        kind: if mark.is_some() {
            NodeKind::Task
        } else {
            NodeKind::Group
        },
        line,
        indent: indent.to_string(),
        text,
        mark,
        children: Vec::new(),
    };
    let path = match stack.last() {
        Some((_, parent_path)) => {
            let mut p = parent_path.clone();
            let parent = navigate_mut(roots, &p);
            p.push(parent.children.len());
            parent.children.push(node);
            p
        }
        None => {
            let p = vec![roots.len()];
            roots.push(node);
            p
        }
    };
    stack.push((indent_len, path));
}

/// Follow an index path through nested `children`.
fn navigate_mut<'n>(roots: &'n mut [Node], path: &[usize]) -> &'n mut Node {
    let mut node = &mut roots[path[0]];
    for &i in &path[1..] {
        node = &mut node.children[i];
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Mark, NodeKind};

    fn marks(t: &Tree) -> Vec<(String, Mark)> {
        let mut out = Vec::new();
        for r in t.walk() {
            if let Some(m) = &r.node.mark {
                out.push((r.node.text.clone(), m.clone()));
            }
        }
        out
    }

    #[test]
    fn parses_chains_nesting_and_marks() {
        let doc = "## Chain A\n- group\n\t- [/] doing\n\t\t- [x] child done\n\t- [ ] todo\n## B\n- [>] ready\n";
        let t = parse(doc);
        assert_eq!(t.chains.len(), 2);
        assert_eq!(t.chains[0].title, "Chain A");
        let group = &t.chains[0].children[0];
        assert_eq!(group.kind, NodeKind::Group);
        assert_eq!(group.children.len(), 2);
        assert_eq!(group.children[0].mark, Some(Mark::Started));
        assert_eq!(group.children[0].children[0].mark, Some(Mark::Done));
        assert_eq!(group.children[1].mark, Some(Mark::Open));
        assert_eq!(
            marks(&t).iter().find(|(x, _)| x == "ready").unwrap().1,
            Mark::Ready
        );
    }

    #[test]
    fn ignores_fenced_fake_bullets_file_level() {
        let doc =
            "## C\n- [ ] real\n```\n- [x] fake in fence\n## not a chain\n```\n- [!] blocked\n";
        let t = parse(doc);
        assert_eq!(t.chains.len(), 1);
        let texts: Vec<_> = marks(&t).into_iter().map(|(x, _)| x).collect();
        assert!(texts.contains(&"real".to_string()));
        assert!(texts.contains(&"blocked".to_string()));
        assert!(!texts.iter().any(|x| x.contains("fake")));
    }

    #[test]
    fn anchor_attaches_to_parent_before_children() {
        let doc = "## C\n- [ ] parent\n\t^r7\n\t- [ ] child\n\t- [ ] other\n";
        let t = parse(doc);
        let p = &t.chains[0].children[0];
        assert_eq!(p.id.as_ref().unwrap().as_str(), "r7");
        assert!(p.children[0].id.is_none());
    }

    #[test]
    fn unknown_mark_is_preserved() {
        let doc = "## C\n- [~] weird\n";
        let t = parse(doc);
        assert_eq!(
            t.chains[0].children[0].mark,
            Some(Mark::Unknown("~".into()))
        );
    }

    #[test]
    fn frontmatter_title() {
        let doc = "---\ntitle: Job!\nstatus: active\n---\n# H1 ignored title\n## c\n- [ ] a\n";
        let t = parse(doc);
        assert_eq!(t.title.as_deref(), Some("Job!"));
    }

    #[test]
    fn double_space_group_and_trailing_ws() {
        let doc = "## c\n-  two spaces group   \n\t- [ ] child   \n";
        let t = parse(doc);
        assert_eq!(t.chains[0].children[0].text, "two spaces group");
        assert_eq!(t.chains[0].children[0].children[0].text, "child");
    }

    #[test]
    fn h1_title_fallback_last_h1_wins() {
        let doc = "# First\n## c\n- [ ] a\n# Second\n";
        let t = parse(doc);
        assert_eq!(t.title.as_deref(), Some("Second"));
    }

    #[test]
    fn anchor_after_prose_still_attaches_to_last_bullet() {
        let doc = "## c\n- [ ] bullet\n\tsome prose line\n\t^r4\n";
        let t = parse(doc);
        assert_eq!(t.chains[0].children[0].id.as_ref().unwrap().as_str(), "r4");
    }

    #[test]
    fn column_zero_anchor_attaches_to_last_bullet() {
        let doc = "## c\n- [ ] bullet\n^r8\n";
        let t = parse(doc);
        assert_eq!(t.chains[0].children[0].id.as_ref().unwrap().as_str(), "r8");
    }

    #[test]
    fn duplicate_anchor_keeps_first() {
        let doc = "## c\n- [ ] bullet\n\t^r1\n\t^r2\n";
        let t = parse(doc);
        assert_eq!(t.chains[0].children[0].id.as_ref().unwrap().as_str(), "r1");
    }

    #[test]
    fn deeper_headings_and_prose_are_ignored() {
        let doc = "## c\n- [ ] real\n### not a chain\nplain prose\n- [ ] also real\n";
        let t = parse(doc);
        assert_eq!(t.chains.len(), 1);
        let texts: Vec<_> = marks(&t).into_iter().map(|(x, _)| x).collect();
        assert_eq!(texts, vec!["real".to_string(), "also real".to_string()]);
    }
}

#[cfg(test)]
mod inline_tests {
    use super::*;
    #[test]
    fn inline_wikilink_id_on_single_chain() {
        let t = parse("## C\n- [x] hello  [[r1]]\n");
        let n = t.walk().next().unwrap();
        assert_eq!(n.node.id.as_ref().unwrap().as_str(), "r1");
        assert_eq!(n.node.text, "hello");
        assert_eq!(n.node.mark, Some(Mark::Done));
    }
}
