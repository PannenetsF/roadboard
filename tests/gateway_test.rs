//! Integration tests for the single-writer vault gateway.
//!
//! Every test is hermetic: stub `obsidian`/`pgrep` binaries on a private PATH,
//! tempdir vaults of shape `<tmp>/work/roadmap.md`, no network. The real
//! Obsidian app can never be invoked — the Gateway's `obsidian_bin` is the
//! bare name "obsidian", resolved only against the stub PATH.

use std::path::{Path, PathBuf};

use roadboard::error::RoadError;
use roadboard::obsidian::{Edit, Gateway};

/// PATH and the STUB_OBSIDIAN_* vars are process-global, so env-mutating
/// tests cannot run in parallel. They all take this shared lock.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    // Tolerate a poisoned guard: a panicking test must not cascade.
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Panic-safe env mutation: restores the previous value on drop.
struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let old = std::env::var(key).ok();
        unsafe { std::env::set_var(key, val) };
        EnvGuard { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

/// Stub `obsidian` CLI: verifies the argv shape (a `code=` argument must be
/// present) and prints a canned reply from `STUB_OBSIDIAN_REPLY`.
const STUB_OBSIDIAN: &str = r#"#!/bin/sh
found=0
for arg in "$@"; do
  case "$arg" in
    code=*) found=1 ;;
  esac
done
if [ "$found" -ne 1 ]; then
  echo "stub: missing code= argument" >&2
  exit 2
fi
printf '%s\n' "$STUB_OBSIDIAN_REPLY"
"#;

/// Stub `pgrep`: always "found" so the gateway chooses the eval path.
const STUB_PGREP_FOUND: &str = r#"#!/bin/sh
exit 0
"#;

fn write_bin(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

/// A tempdir with a stub `obsidian` + `pgrep` on a private PATH and a vault
/// of shape `<root>/work/roadmap.md`.
struct LiveHarness {
    _root: tempfile::TempDir,
    bin: PathBuf,
    roadmap: PathBuf,
}

impl LiveHarness {
    fn new(roadmap_content: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin-live");
        std::fs::create_dir_all(&bin).unwrap();
        write_bin(&bin, "obsidian", STUB_OBSIDIAN);
        write_bin(&bin, "pgrep", STUB_PGREP_FOUND);
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let roadmap = work.join("roadmap.md");
        std::fs::write(&roadmap, roadmap_content).unwrap();
        LiveHarness {
            _root: root,
            bin,
            roadmap,
        }
    }

    fn gateway(&self) -> Gateway {
        Gateway::new("obsidian", "testvault", &self.roadmap).unwrap()
    }

    /// Put the stub dir first on PATH. The returned guard restores it.
    fn activate_path(&self) -> EnvGuard {
        EnvGuard::set("PATH", self.bin.to_str().unwrap())
    }
}

fn set_reply(reply: &str) -> EnvGuard {
    EnvGuard::set("STUB_OBSIDIAN_REPLY", reply)
}

const ROADMAP: &str = "\
- [/] item one
\t^r1
- [x] item two
\t^r2
\t- [ ] sub item
\t\t^r3
- [ ] item with [brackets] in body
\t^r4
";

const DETAIL_REL: &str = "work/roadmap-details/r13.md";

#[test]
fn apply_via_editor_when_envelope_says_editor() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    let _r = set_reply(r#"=> {"ok":true,"via":"editor"}"#);
    let via = h
        .gateway()
        .apply(&[Edit::SetMark {
            anchor: "r1".into(),
            expected: Some('/'),
            mark: 'x',
        }])
        .unwrap();
    assert_eq!(via, "editor");
}

#[test]
fn apply_via_process_when_envelope_says_process() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    let _r = set_reply(r#"=> {"ok":true,"via":"process"}"#);
    let via = h
        .gateway()
        .apply(&[Edit::SetMark {
            anchor: "r1".into(),
            expected: Some('/'),
            mark: 'x',
        }])
        .unwrap();
    assert_eq!(via, "process");
}

#[test]
fn apply_stale_envelope_is_a_stale_error() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    let _r = set_reply(r#"=> {"ok":false,"kind":"stale","message":"anchor missing: r99"}"#);
    let err = h
        .gateway()
        .apply(&[Edit::SetMark {
            anchor: "r99".into(),
            expected: Some('/'),
            mark: 'x',
        }])
        .unwrap_err();
    assert!(matches!(err, RoadError::Stale(_)), "got {err:?}");
}

#[test]
fn apply_error_envelope_with_exit_zero_is_still_a_failure() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    // The stub exits 0; the envelope still says failure.
    let _r = set_reply(r#"=> {"ok":false,"kind":"Error","message":"boom"}"#);
    let err = h
        .gateway()
        .apply(&[Edit::SetMark {
            anchor: "r1".into(),
            expected: Some('/'),
            mark: 'x',
        }])
        .unwrap_err();
    match err {
        RoadError::Gateway(m) => assert!(m.contains("boom"), "got {m}"),
        other => panic!("expected Gateway, got {other:?}"),
    }
}

#[test]
fn apply_unable_to_find_obsidian_falls_back_to_direct() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    let _r = set_reply("unable to find Obsidian");
    let via = h
        .gateway()
        .apply(&[Edit::SetMark {
            anchor: "r1".into(),
            expected: Some('/'),
            mark: 'x',
        }])
        .unwrap();
    assert_eq!(via, "direct");
    // The direct fallback actually performed the edit, in place.
    let after = std::fs::read_to_string(&h.roadmap).unwrap();
    let expected = ROADMAP.replacen("- [/] item one", "- [x] item one", 1);
    assert_eq!(after, expected);
}

#[test]
fn apply_offline_does_in_place_rewrite_with_expected_mark_cas() {
    let _g = env_lock();
    let root = tempfile::tempdir().unwrap();
    // Private PATH with NO pgrep -> obsidian_running() is false.
    let bin = root.path().join("bin-offline");
    std::fs::create_dir_all(&bin).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    std::fs::write(&roadmap, ROADMAP).unwrap();
    let _p = EnvGuard::set("PATH", bin.to_str().unwrap());

    let gw = Gateway::new("obsidian", "testvault", &roadmap).unwrap();
    let via = gw
        .apply(&[Edit::SetMark {
            anchor: "r1".into(),
            expected: Some('/'),
            mark: 'x',
        }])
        .unwrap();
    assert_eq!(via, "direct");
    let expected = ROADMAP.replacen("- [/] item one", "- [x] item one", 1);
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), expected);

    // CAS mismatch -> Stale, file byte-for-byte untouched.
    let err = gw
        .apply(&[Edit::SetMark {
            anchor: "r1".into(),
            expected: Some('/'),
            mark: '!',
        }])
        .unwrap_err();
    assert!(matches!(err, RoadError::Stale(_)), "got {err:?}");
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), expected);
}

#[test]
fn apply_offline_add_anchor_inserts_line_with_matching_indent() {
    let _g = env_lock();
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin-offline");
    std::fs::create_dir_all(&bin).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    std::fs::write(&roadmap, ROADMAP).unwrap();
    let _p = EnvGuard::set("PATH", bin.to_str().unwrap());

    let gw = Gateway::new("obsidian", "testvault", &roadmap).unwrap();
    // Line 4 is the tab-indented sub-item; line 6's body contains '['.
    // Descending order: an insert shifts later indices, so do line 6 first.
    let via = gw
        .apply(&[
            Edit::AddAnchor {
                line: 6,
                anchor: "r11".into(),
            },
            Edit::AddAnchor {
                line: 4,
                anchor: "r10".into(),
            },
        ])
        .unwrap();
    assert_eq!(via, "direct");
    let after = std::fs::read_to_string(&roadmap).unwrap();
    // Tab-indented anchor under the tab-indented sub-item.
    assert!(
        after.contains("\t- [ ] sub item\n\t^r10\n\t\t^r3\n"),
        "anchor indent wrong: {after}"
    );
    // Anchor under the bullet whose body contains '['.
    assert!(
        after.contains("- [ ] item with [brackets] in body\n^r11\n"),
        "body-anchor wrong: {after}"
    );
}

#[test]
fn ensure_detail_live_ok_is_ok() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    let _r = set_reply(r#"=> {"ok":true,"via":"process"}"#);
    h.gateway().ensure_detail(DETAIL_REL, "# r13\n").unwrap();
}

#[test]
fn ensure_detail_live_exists_kind_is_ok_and_creates_nothing() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    let _r =
        set_reply(r#"=> {"ok":false,"kind":"exists","message":"work/roadmap-details/r13.md"}"#);
    let gw = h.gateway();
    gw.ensure_detail(DETAIL_REL, "# r13\n").unwrap();
    // The exists-kind envelope must NOT fall through to a local create.
    assert!(!h._root.path().join(DETAIL_REL).exists());
}

#[test]
fn ensure_detail_eval_error_falls_back_to_direct_create() {
    let _g = env_lock();
    let h = LiveHarness::new(ROADMAP);
    let _p = h.activate_path();
    let _r = set_reply(r#"=> {"ok":false,"kind":"Error","message":"boom"}"#);
    let gw = h.gateway();
    gw.ensure_detail(DETAIL_REL, "# r13\nbody\n").unwrap();
    let created = std::fs::read_to_string(h._root.path().join(DETAIL_REL)).unwrap();
    assert_eq!(created, "# r13\nbody\n");
}

#[test]
fn ensure_detail_offline_creates_and_is_idempotent() {
    let _g = env_lock();
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin-offline");
    std::fs::create_dir_all(&bin).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    std::fs::write(&roadmap, ROADMAP).unwrap();
    let _p = EnvGuard::set("PATH", bin.to_str().unwrap());

    let gw = Gateway::new("obsidian", "testvault", &roadmap).unwrap();
    gw.ensure_detail(DETAIL_REL, "# r13\n").unwrap();
    let abs = root.path().join(DETAIL_REL);
    assert_eq!(std::fs::read_to_string(&abs).unwrap(), "# r13\n");

    // Second call must not clobber.
    gw.ensure_detail(DETAIL_REL, "# DIFFERENT\n").unwrap();
    assert_eq!(std::fs::read_to_string(&abs).unwrap(), "# r13\n");
}

#[test]
fn ensure_detail_offline_does_not_overwrite_existing_file() {
    let _g = env_lock();
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin-offline");
    std::fs::create_dir_all(&bin).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    std::fs::write(&roadmap, ROADMAP).unwrap();
    let abs = root.path().join(DETAIL_REL);
    std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
    std::fs::write(&abs, "ORIGINAL\n").unwrap();
    let _p = EnvGuard::set("PATH", bin.to_str().unwrap());

    let gw = Gateway::new("obsidian", "testvault", &roadmap).unwrap();
    gw.ensure_detail(DETAIL_REL, "NEW CONTENT\n").unwrap();
    assert_eq!(std::fs::read_to_string(&abs).unwrap(), "ORIGINAL\n");
}

// ---- ReplaceText / RemoveLines (offline direct path) ----------------------

const RENAME_ROADMAP: &str = "\
- [/] item one
\t^r1
\t- [ ] indented item  [[r5]]
\t- [ ] aliased item  [[r6|note]]
";

#[test]
fn replace_text_offline_preserves_indent_bracket_and_inline_id() {
    let _g = env_lock();
    let root = tempfile::tempdir().unwrap();
    // Private PATH with NO pgrep -> obsidian_running() is false.
    let bin = root.path().join("bin-offline");
    std::fs::create_dir_all(&bin).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    std::fs::write(&roadmap, RENAME_ROADMAP).unwrap();
    let _p = EnvGuard::set("PATH", bin.to_str().unwrap());

    let gw = Gateway::new("obsidian", "testvault", &roadmap).unwrap();
    // Lines 2 and 3 carry inline ids (plain and aliased). ReplaceText never
    // moves lines, so batching both is order-independent.
    let via = gw
        .apply(&[
            Edit::ReplaceText {
                anchor: "r5".into(),
                text: "renamed indented".into(),
            },
            Edit::ReplaceText {
                anchor: "r6".into(),
                text: "renamed aliased".into(),
            },
        ])
        .unwrap();
    assert_eq!(via, "direct");
    assert_eq!(
        std::fs::read_to_string(&roadmap).unwrap(),
        "- [/] item one\n\t^r1\n\t- [ ] renamed indented  [[r5]]\n\t- [ ] renamed aliased  [[r6|note]]\n"
    );

    // Empty / whitespace-only replacement text is rejected before any write.
    let before = std::fs::read_to_string(&roadmap).unwrap();
    let err = gw
        .apply(&[Edit::ReplaceText {
            anchor: "r5".into(),
            text: "   ".into(),
        }])
        .unwrap_err();
    assert!(
        matches!(err, RoadError::Gateway(ref m) if m.contains("empty")),
        "got {err:?}"
    );
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), before);
}

#[test]
fn replace_text_offline_legacy_anchor_file_anchor_untouched() {
    let _g = env_lock();
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin-offline");
    std::fs::create_dir_all(&bin).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    // Legacy file: the id lives on a separate ^r1 line below the bullet.
    std::fs::write(&roadmap, "- [ ] old body\n\t^r1\n").unwrap();
    let _p = EnvGuard::set("PATH", bin.to_str().unwrap());

    let gw = Gateway::new("obsidian", "testvault", &roadmap).unwrap();
    let via = gw
        .apply(&[Edit::ReplaceText {
            anchor: "r1".into(),
            text: "new body".into(),
        }])
        .unwrap();
    assert_eq!(via, "direct");
    // Bullet body renamed; the standalone anchor line is byte-for-byte intact.
    assert_eq!(
        std::fs::read_to_string(&roadmap).unwrap(),
        "- [ ] new body\n\t^r1\n"
    );
}

const REMOVE_ROADMAP: &str = "\
- [ ] keep me
- [ ] remove me
\t^r7
- [ ] also keep
";

#[test]
fn remove_lines_offline_descending_range_with_anchor_and_oob() {
    let _g = env_lock();
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin-offline");
    std::fs::create_dir_all(&bin).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let roadmap = work.join("roadmap.md");
    std::fs::write(&roadmap, REMOVE_ROADMAP).unwrap();
    let _p = EnvGuard::set("PATH", bin.to_str().unwrap());

    let gw = Gateway::new("obsidian", "testvault", &roadmap).unwrap();
    // Descending removal of the contiguous range 1..=2 (bullet + its anchor).
    let via = gw
        .apply(&[Edit::RemoveLines { lines: vec![2, 1] }])
        .unwrap();
    assert_eq!(via, "direct");
    assert_eq!(
        std::fs::read_to_string(&roadmap).unwrap(),
        "- [ ] keep me\n- [ ] also keep\n"
    );

    // Out-of-range target -> Stale, file untouched.
    let before = std::fs::read_to_string(&roadmap).unwrap();
    let err = gw
        .apply(&[Edit::RemoveLines { lines: vec![99] }])
        .unwrap_err();
    assert!(
        matches!(err, RoadError::Stale(ref m) if m.contains("out of range")),
        "got {err:?}"
    );
    assert_eq!(std::fs::read_to_string(&roadmap).unwrap(), before);
}
