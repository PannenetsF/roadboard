//! LIVE test against a real remote machine over real ssh — NOT part of the
//! normal suite. Skipped unless `ROADBOARD_LIVE_SSH` names an ssh target that
//! is currently reachable, e.g.
//!
//! ```sh
//! ROADBOARD_LIVE_SSH=ec2-fyq-agent cargo test --test live_ssh -- --nocapture
//! ```
//!
//! It exercises exactly the ssh half of the remote contract (the half the
//! stubbed e2e suite cannot prove byte-for-byte on a foreign kernel/shell):
//! provisioning, the embedded POSIX sh shim under the remote `/bin/sh`, the
//! per-spool run.env precedence, spool locking, drain mv/parse, cleanup and
//! the node-scoped gc. No herdr server, roadmap, daemon or vault is involved.
//!
//! Isolation: the node id is unique per run, so the only state touched under
//! the remote XDG base is `spool/<node>` / `staged/<node>` (plus the shared,
//! content-addressed `bin/`/`shim/`/`skill/`). The test creates a neighbouring
//! node and asserts gc never touches it, then removes both namespaces.

use std::time::{SystemTime, UNIX_EPOCH};

use roadboard::herdr_cli::MachineRec;
use roadboard::remote::{ReportTransport, SshBridge};
use roadboard::remote_shim;

fn machine(target: &str) -> MachineRec {
    MachineRec {
        id: "live-ssh-mock".into(),
        label: "live-ssh".into(),
        target: target.into(),
        session: "default".into(),
        enabled: true,
    }
}

/// Run an ad-hoc remote snippet via the bridge's own ssh path.
fn rsh(bridge: &SshBridge, m: &MachineRec, script: &str, args: &[&str]) -> String {
    bridge
        .sh_pub(m, script, args)
        .unwrap_or_else(|e| panic!("live ssh snippet {script:?} args={args:?}: {e:?}"))
}

fn unique_node() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    format!("r{ms}")
}

#[test]
fn real_ssh_spool_drain_gc_contract() {
    let Ok(target) = std::env::var("ROADBOARD_LIVE_SSH") else {
        eprintln!("skip: set ROADBOARD_LIVE_SSH=<ssh target> to run the live ssh test");
        return;
    };
    let bridge = SshBridge::new(std::env::temp_dir().join(format!("rb-live-ssh-{target}")));
    let m = machine(&target);

    // A failed health check is an environment skip, never a red build.
    if bridge.health(&m).is_err() {
        eprintln!("skip: live ssh target {target:?} is not reachable right now");
        return;
    }

    let node = unique_node();
    let neighbor = format!("{node}n");
    let token = "0123456789abcdef0123456789abcdef";
    eprintln!("live ssh: target={target} node={node}");

    // 1) Discovery + provisioning installs the real shim and the __version
    //    probe matches the content-addressed id.
    let rb = bridge
        .discover(&m)
        .expect("discover HOME/base/PATH on the remote host");
    bridge.provision(&m, &rb).expect("provision shim + skill");
    let ver = rsh(&bridge, &m, r#""$1"/bin/roadboard __version"#, &[&rb.base]);
    let id = remote_shim::shim_id();
    assert!(
        ver.trim().ends_with(&id),
        "remote __version {ver:?} must end with {id:?}"
    );

    // 2) prepare_run creates the node spool and a 0600 run.env.
    let sys = "STAGE SYSTEM PROMPT — live ssh smoke\n## roadboard protocol\n";
    let prepared = bridge
        .prepare_run(&m, &rb, &node, 1001, token, Some(sys))
        .expect("prepare_run");
    assert_eq!(prepared.spool, format!("{}/spool/{}", rb.base, node));
    let staged = prepared.staged.expect("a non-empty prompt is staged");
    let mode = rsh(
        &bridge,
        &m,
        r#"stat -c '%a' "$1/run.env" 2>/dev/null || stat -f '%Lp' "$1/run.env""#,
        &[&prepared.spool],
    );
    assert_eq!(mode.trim(), "600", "run.env must be 0600");
    let env_body = rsh(&bridge, &m, r#"cat -- "$1/run.env""#, &[&prepared.spool]);
    assert!(env_body.contains("ROADBOARD_RUN_ID='1001'"), "{env_body}");
    assert!(
        env_body.contains(&format!("ROADBOARD_NODE_ID='{node}'")),
        "{env_body}"
    );

    // A neighbour namespace that gc must never remove.
    rsh(
        &bridge,
        &m,
        r#"mkdir -p -- "$1/spool/$2" "$1/staged/$2"; printf keep > "$1/spool/$2/marker""#,
        &[&rb.base, &neighbor],
    );

    // 3) ensure_staged_file: no-op when intact, restored when gc'd.
    bridge
        .ensure_staged_file(&m, &staged, sys)
        .expect("ensure intact");
    let intact = rsh(&bridge, &m, r#"cat -- "$1""#, &[&staged]);
    assert!(intact.contains("roadboard protocol"));
    rsh(&bridge, &m, r#"rm -rf -- "$(dirname "$1")""#, &[&staged]);
    bridge
        .ensure_staged_file(&m, &staged, sys)
        .expect("re-stage after the staged subtree was removed");
    let restored = rsh(&bridge, &m, r#"cat -- "$1""#, &[&staged]);
    assert!(restored.contains("roadboard protocol"), "snapshot restored");

    // 4) Run the ACTUAL embedded shim remotely via the stable bin symlink,
    //    with a deliberately stale run id exported in the pane env. The v3
    //    shim must source run.env first and bind the frames to run 1001.
    rsh(
        &bridge,
        &m,
        r#"cd -- "$1" || exit 1
ROADBOARD_SPOOL="$1" ROADBOARD_RUN_ID=999 ROADBOARD_NODE_ID=rWRONG \
ROADBOARD_TOKEN=ffffffffffffffffffffffffffffffff \
  "$2/bin/roadboard" comment "live ssh backlog α"
ROADBOARD_SPOOL="$1" ROADBOARD_RUN_ID=999 \
  "$2/bin/roadboard" done --outcome ok --summary "live ssh done"
printf 'DONE\n'"#,
        &[&prepared.spool, &rb.base],
    );
    let seq = rsh(&bridge, &m, r#"cat -- "$1/seq""#, &[&prepared.spool]);
    assert_eq!(seq.trim(), "2", "one seq per well-formed frame");

    // 5) drain returns both frames, pinned to the run.env identity (not 999),
    //    and the live file has been rotated away.
    let batches = bridge.drain(&m, &prepared.spool).expect("drain");
    let frames: Vec<_> = batches.iter().flat_map(|b| b.frames.iter()).collect();
    assert_eq!(frames.len(), 2, "exactly the two well-formed frames");
    assert_eq!(frames[0].run, 1001, "run.env must override the stale env");
    assert_eq!(frames[0].node, node);
    assert_eq!(frames[0].token, token);
    assert!(
        frames[0].body.as_deref() == Some("live ssh backlog α"),
        "{:?}",
        frames[0].body
    );
    assert_eq!(frames[1].outcome.as_deref(), Some("ok"));
    assert_eq!(frames[1].summary.as_deref(), Some("live ssh done"));
    assert!(
        batches.iter().all(|b| b.undecoded == 0),
        "no torn lines: {:?}",
        batches.iter().map(|b| b.undecoded).collect::<Vec<_>>()
    );
    let drained: Vec<String> = batches.iter().map(|b| b.file.clone()).collect();

    // 6) cleanup removes exactly the drained files; a second drain is empty
    //    (the empty-comment failure left no partial frame behind).
    bridge
        .cleanup(&m, &prepared.spool, &drained)
        .expect("cleanup drained files");
    let left = rsh(
        &bridge,
        &m,
        r#"for f in "$1"/spool.ndjson.drain-*; do [ -e "$f" ] && basename "$f"; done; true"#,
        &[&prepared.spool],
    );
    assert!(left.trim().is_empty(), "drain files left behind: {left}");
    let again = bridge.drain(&m, &prepared.spool).expect("second drain");
    assert!(
        again.iter().all(|b| b.frames.is_empty()),
        "no frames survive cleanup"
    );
    // 7) gc removes ONLY this node's namespaces; the neighbour survives.
    bridge.gc(&m, &prepared.spool).expect("gc");
    let gone = rsh(
        &bridge,
        &m,
        r#"for p in "$1/spool/$2" "$1/staged/$2"; do [ -e "$p" ] && echo PRESENT:$p; done; true"#,
        &[&rb.base, &node],
    );
    assert!(gone.trim().is_empty(), "node namespace survived gc: {gone}");
    let neigh = rsh(
        &bridge,
        &m,
        r#"cat -- "$1/spool/$2/marker""#,
        &[&rb.base, &neighbor],
    );
    assert_eq!(neigh.trim(), "keep", "gc must not touch the neighbour node");

    // 8) Teardown the neighbour (its namespace never goes through gc).
    rsh(
        &bridge,
        &m,
        r#"rm -rf -- "$1/spool/$2" "$1/staged/$2""#,
        &[&rb.base, &neighbor],
    );
    eprintln!("live ssh: contract verified on {target}, namespaces removed");
}
