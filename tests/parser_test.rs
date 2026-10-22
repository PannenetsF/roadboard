//! Integration tests for the fence-aware parser and reconcile, driven by
//! fixture files under `tests/fixtures/parser/`. Hermetic: tempdir vaults of
//! shape `<tmp>/work/roadmap.md`, a stub `pgrep` on PATH so the real Obsidian
//! process is never probed or launched, and a bogus obsidian binary path so
//! the eval path can never invoke the real app.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use roadboard::model::{Mark, Node, Tree};
use roadboard::obsidian::Gateway;
use roadboard::parser::parse;
use roadboard::reconcile;
use roadboard::store::Store;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/parser")
        .join(name)
}

fn read_fixture(name: &str) -> String {
    std::fs::read_to_string(fixture(name)).unwrap()
}

fn marks(t: &Tree) -> Vec<(String, Mark)> {
    let mut out = Vec::new();
    for r in t.walk() {
        if let Some(m) = &r.node.mark {
            out.push((r.node.text.clone(), m.clone()));
        }
    }
    out
}

fn node_by_text<'a>(t: &'a Tree, text: &str) -> &'a Node {
    t.walk().map(|r| r.node).find(|n| n.text == text).unwrap()
}

// ---- fixture-driven parser cases ----------------------------------------

#[test]
fn fixture_tabs_three_depths() {
    let t = parse(&read_fixture("tabs_three_depths.md"));
    assert_eq!(t.chains.len(), 1);
    let root = &t.chains[0].children[0];
    assert_eq!(root.text, "root group");
    assert_eq!(root.indent, "");
    let d1 = &root.children[0];
    assert_eq!(d1.text, "depth one");
    assert_eq!(d1.indent, "\t");
    let d2 = &d1.children[0];
    assert_eq!(d2.text, "depth two");
    assert_eq!(d2.indent, "\t\t");
    let d3 = &d2.children[0];
    assert_eq!(d3.text, "depth three task");
    assert_eq!(d3.indent, "\t\t\t");
    assert_eq!(d3.mark, Some(Mark::Done));
}

#[test]
fn fixture_unclosed_fence_swallows_rest() {
    let t = parse(&read_fixture("unclosed_fence.md"));
    assert_eq!(t.chains.len(), 1);
    let texts: Vec<_> = t.walk().map(|r| r.node.text.clone()).collect();
    assert_eq!(texts, vec!["before".to_string()]);
}

#[test]
fn fixture_fenced_fakes_are_ignored() {
    let t = parse(&read_fixture("fenced_fakes.md"));
    let texts: Vec<_> = marks(&t).into_iter().map(|(x, _)| x).collect();
    assert!(texts.contains(&"real".to_string()));
    assert!(texts.contains(&"after".to_string()));
    assert!(!texts.iter().any(|x| x.contains("fake")));
}

#[test]
fn fixture_seven_states_map_correctly() {
    let t = parse(&read_fixture("seven_states.md"));
    let m = marks(&t);
    let get = |name: &str| m.iter().find(|(x, _)| x == name).unwrap().1.clone();
    assert_eq!(get("open"), Mark::Open);
    assert_eq!(get("ready"), Mark::Ready);
    assert_eq!(get("started"), Mark::Started);
    assert_eq!(get("blocked"), Mark::Blocked);
    assert_eq!(get("review"), Mark::Review);
    assert_eq!(get("done"), Mark::Done);
    assert_eq!(get("cancelled"), Mark::Cancelled);
}

#[test]
fn fixture_unknown_chars_preserved() {
    let t = parse(&read_fixture("unknown_char.md"));
    let m = marks(&t);
    assert_eq!(
        m.iter().find(|(x, _)| x == "weird").unwrap().1,
        Mark::Unknown("~".into())
    );
    assert_eq!(
        m.iter().find(|(x, _)| x == "maybe").unwrap().1,
        Mark::Unknown("M".into())
    );
}

#[test]
fn fixture_anchors_at_all_three_depths() {
    let t = parse(&read_fixture("anchors_three_depths.md"));
    let root = &t.chains[0].children[0];
    assert_eq!(root.id.as_ref().unwrap().as_str(), "r1");
    let d1 = &root.children[0];
    assert_eq!(d1.id.as_ref().unwrap().as_str(), "r2");
    let d2 = &d1.children[0];
    assert_eq!(d2.id.as_ref().unwrap().as_str(), "r3");
}

#[test]
fn fixture_crlf_is_tolerated() {
    let t = parse(&read_fixture("crlf.md"));
    assert_eq!(t.chains.len(), 1);
    let task = &t.chains[0].children[0];
    assert_eq!(task.mark, Some(Mark::Open));
    assert_eq!(task.text, "crlf task");
    let child = &task.children[0];
    assert_eq!(child.mark, Some(Mark::Done));
    assert_eq!(child.text, "crlf child");
}

// ---- reconcile ------------------------------------------------------------

#[test]
fn reconcile_load_reads_tempdir_vault() {
    let dir = tempfile::tempdir().unwrap();
    let roadmap = dir.path().join("work/roadmap.md");
    std::fs::create_dir_all(roadmap.parent().unwrap()).unwrap();
    std::fs::write(&roadmap, "## C\n- [ ] one\n\t^r9\n").unwrap();

    let loaded = reconcile::load(&roadmap).unwrap();
    assert_eq!(loaded.tree.chains.len(), 1);
    assert_eq!(
        loaded.tree.chains[0].children[0]
            .id
            .as_ref()
            .unwrap()
            .as_str(),
        "r9"
    );
    assert!(loaded.text.contains("one"));
    assert!(loaded.size > 0);
    assert!(loaded.mtime_ms >= 0);
}

#[test]
fn reconcile_snapshot_populates_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.sqlite")).unwrap();
    let tree = parse("## C\n- [ ] no id\n\t- [x] has id\n\t\t^r4\n");
    reconcile::snapshot(&store, &tree).unwrap();

    // Only id'd nodes register; max id reflects the parse.
    assert_eq!(store.max_node_num().unwrap(), 4);

    // Inspect the row via a second raw connection (WAL allows concurrent
    // readers).
    let conn = rusqlite::Connection::open(dir.path().join("db.sqlite")).unwrap();
    let (kind, text, indent): (String, String, String) = conn
        .query_row(
            "SELECT kind, text, indent FROM nodes WHERE id='r4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(kind, "task");
    assert_eq!(text, "has id");
    assert_eq!(indent, "\t");
    // The un-id'd parent does not become a parent_id; r4 stays a root.
    let parent: Option<String> = conn
        .query_row("SELECT parent_id FROM nodes WHERE id='r4'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(parent.is_none());
    // The un-id'd node itself was not registered.
    let cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cnt, 1);
}

// ---- ensure_id end-to-end (offline direct-write path) ----------------------

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Run `f` with PATH pinned to a tempdir containing only a stub `pgrep` that
/// reports no Obsidian process, so `obsidian_running()` is false and the
/// offline direct-write path is used. Serialized because `set_var` is
/// process-global and unsafe to race.
fn with_offline_path<T>(f: impl FnOnce(&Path) -> T) -> T {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pgrep = dir.path().join("pgrep");
    std::fs::write(&pgrep, "#!/bin/sh\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o755)).unwrap();

    let old_path = std::env::var_os("PATH");
    // SAFETY: all env-touching tests in this binary are serialized by
    // ENV_LOCK, so no other thread in this process reads env concurrently.
    unsafe { std::env::set_var("PATH", dir.path()) };
    let result = f(dir.path());
    unsafe {
        match old_path {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
    }
    result
}

/// Build a tempdir vault with `content` at work/roadmap.md plus a Gateway
/// pointing at a bogus obsidian binary and a fresh Store.
fn offline_vault(content: &str) -> (tempfile::TempDir, Gateway, Store, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let roadmap = dir.path().join("work/roadmap.md");
    std::fs::create_dir_all(roadmap.parent().unwrap()).unwrap();
    std::fs::write(&roadmap, content).unwrap();
    let gateway = Gateway::new("/nonexistent/roadboard-obsidian-bin", "vault", &roadmap).unwrap();
    let store = Store::open(&dir.path().join("db.sqlite")).unwrap();
    (dir, gateway, store, roadmap)
}

#[test]
fn ensure_id_mints_offline_then_reparse_attaches() {
    with_offline_path(|_| {
        let (_dir, gateway, store, roadmap) =
            offline_vault("## Chain\n- [ ] mint me\n\t- [ ] child\n");
        let loaded = reconcile::load(&roadmap).unwrap();

        let bullet_line = 1; // 0-based: line 0 is the H2
        let id = reconcile::ensure_id(&gateway, &store, &loaded, &roadmap, "Chain", bullet_line)
            .unwrap();
        assert_eq!(id, "r1");

        // The id is appended inline to the bullet line (no extra line), and a
        // paired detail note is created. Child stays on the next line un-id'd.
        let new_text = std::fs::read_to_string(&roadmap).unwrap();
        let new_lines: Vec<_> = new_text.lines().collect();
        assert_eq!(new_lines[1], "- [ ] mint me  [[r1]]");
        assert_eq!(new_lines[2], "\t- [ ] child");
        assert!(std::path::Path::new(&new_lines[1]).is_relative()); // sanity: no line inserted
        assert!(
            _dir.path().join("work/roadmap-details/r1.md").exists(),
            "detail note created"
        );

        // Re-parse attaches the inline id; the child stays un-id'd.
        let re_tree = parse(&new_text);
        let node = re_tree
            .walk()
            .map(|r| r.node)
            .find(|n| n.line == bullet_line)
            .unwrap();
        assert_eq!(node.id.as_ref().unwrap().as_str(), "r1");
        assert_eq!(node.text, "mint me");
        assert!(node.children[0].id.is_none());

        // The minted node is registered in the store.
        assert_eq!(store.max_node_num().unwrap(), 1);
    });
}

#[test]
fn ensure_id_is_idempotent_on_reloaded_tree() {
    with_offline_path(|_| {
        let (_dir, gateway, store, roadmap) =
            offline_vault("## Chain\n- [ ] mint me\n\t- [ ] child\n");

        let loaded = reconcile::load(&roadmap).unwrap();
        let first = reconcile::ensure_id(&gateway, &store, &loaded, &roadmap, "Chain", 1).unwrap();
        assert_eq!(first, "r1");

        // Re-load from the mutated file: the node now carries its id, so a
        // second ensure_id returns the same id without writing again.
        let reloaded = reconcile::load(&roadmap).unwrap();
        let before = std::fs::read_to_string(&roadmap).unwrap();
        let second =
            reconcile::ensure_id(&gateway, &store, &reloaded, &roadmap, "Chain", 1).unwrap();
        assert_eq!(second, "r1");
        let after = std::fs::read_to_string(&roadmap).unwrap();
        assert_eq!(before, after);
    });
}

#[test]
fn ensure_id_advances_to_child_and_past_existing_file_ids() {
    with_offline_path(|_| {
        let (_dir, gateway, store, roadmap) =
            offline_vault("## Chain\n- [ ] mint me\n\t- [ ] child\n");

        let loaded = reconcile::load(&roadmap).unwrap();
        let r1 = reconcile::ensure_id(&gateway, &store, &loaded, &roadmap, "Chain", 1).unwrap();
        assert_eq!(r1, "r1");

        // Mint the child from the RE-LOADED tree (its line shifted by the
        // inserted anchor): max-id minting advances to r2.
        let reloaded = reconcile::load(&roadmap).unwrap();
        let child_line = node_by_text(&reloaded.tree, "child").line;
        let r2 = reconcile::ensure_id(&gateway, &store, &reloaded, &roadmap, "Chain", child_line)
            .unwrap();
        assert_eq!(r2, "r2");
        assert_eq!(store.max_node_num().unwrap(), 2);

        // A fresh node in a vault that already has r5 mints r6.
        let (_dir2, gw2, store2, roadmap2) =
            offline_vault("## Chain\n- [ ] existing\n\t^r5\n- [ ] mint me\n");
        let loaded2 = reconcile::load(&roadmap2).unwrap();
        let line = node_by_text(&loaded2.tree, "mint me").line;
        let r6 = reconcile::ensure_id(&gw2, &store2, &loaded2, &roadmap2, "Chain", line).unwrap();
        assert_eq!(r6, "r6");
        assert_eq!(store2.max_node_num().unwrap(), 6);
    });
}

#[test]
fn ensure_id_returns_existing_id_without_writing() {
    with_offline_path(|_| {
        let (_dir, gateway, store, roadmap) = offline_vault("## Chain\n- [ ] has id\n\t^r3\n");
        let loaded = reconcile::load(&roadmap).unwrap();
        let before = std::fs::read_to_string(&roadmap).unwrap();
        let id = reconcile::ensure_id(&gateway, &store, &loaded, &roadmap, "Chain", 1).unwrap();
        assert_eq!(id, "r3");
        let after = std::fs::read_to_string(&roadmap).unwrap();
        assert_eq!(before, after);
    });
}
