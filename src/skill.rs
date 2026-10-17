//! Prints/installs the agent skill that teaches dispatched agents the
//! `roadboard comment` / `roadboard done` contract.

/// The skill body installed into an agent's user-level skills directory.
pub const SKILL: &str = r#"---
name: roadboard
description: Report progress on a roadboard node from inside a dispatched run. Use whenever you need to comment on or finish the node identified by $ROADBOARD_NODE_ID.
---

# roadboard

You are running as one stage of a node on the user's roadmap tree. `$ROADBOARD_NODE_ID`
(like `r12`) and `$ROADBOARD_RUN_ID` are preset in your environment (on a remote
machine a small `roadboard` shim provides the same verbs — nothing else changes).

Rules — follow exactly:

1. **Always comment before `roadboard done`.** The next stage and the human read your comment.
2. `roadboard done --outcome ok` means the stage goal was genuinely met.
   `--outcome fail` is a semantic verdict, not merely a recovered tool error.
3. **Never move, cancel, or retry your own node**, and never edit `roadmap.md` or
   `roadmap-details/`. The daemon owns state transitions.
4. On success the node goes to review (`?`); the human checks the final box (`x`).
   On failure it goes to blocked (`!`) with your summary.
5. If blocked on a human decision: comment the question, then `roadboard done --outcome fail`.

```bash
roadboard comment "Implemented X; tests green. Touched src/foo.rs."
roadboard done --outcome ok --summary "feature X shipped, tests green"
roadboard done --outcome fail --summary "2 integration tests still fail; needs schema work"
```

Node/run ids default to the environment, so you usually pass neither.
"#;

/// Print the skill to stdout (for `roadboard skill`).
pub fn print() {
    print!("{SKILL}");
}

/// Install the skill into the user-level Claude skills directory that
/// herdr-spawned `--kind claude` agents read: ~/.claude/skills/roadboard/.
pub fn install() -> crate::error::RoadResult<()> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| crate::RoadError::Other("HOME not set; cannot install skill".into()))?;
    let dir = home.join(".claude/skills/roadboard");
    std::fs::create_dir_all(&dir)?;
    let target = dir.join("SKILL.md");
    std::fs::write(&target, SKILL)?;
    println!("installed skill → {}", target.display());
    println!("dispatched claude agents can now use roadboard comment / done");
    Ok(())
}
