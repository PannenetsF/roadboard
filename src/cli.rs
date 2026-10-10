//! Command-line interface. Subcommands are thin; stateful work goes to the
//! daemon over the socket. `roadboard pane` runs the interactive TUI.

use clap::{Parser, Subcommand};

use crate::client::Client;
use crate::error::RoadResult;
use crate::paths::Paths;
use crate::protocol::{CommentReq, DispatchReq, DoneReq, NodeTarget, Outcome, Request};

#[derive(Parser)]
#[command(name = "roadboard", about = "7-state task tree over an Obsidian roadmap")]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Run the popup TUI (herdr [[panes]] entry).
    Pane,
    /// Alias for pane.
    Tui,
    /// Plugin action: open/focus the board pane (herdr [[actions]] entry).
    Action {
        #[command(subcommand)]
        what: ActionCmd,
    },
    Daemon {
        #[command(subcommand)]
        what: DaemonCmd,
    },
    /// Print the current parsed tree as JSON.
    Show,
    /// Set a node's mark by id (`roadboard set r12 x`).
    Set {
        id: String,
        /// Bracket char or state name: space/> / ! ? x -
        mark: String,
        /// Optional CAS expected mark.
        #[arg(long)]
        expected: Option<String>,
    },
    /// Create/open the detail note for a node.
    Detail { id: String },
    /// Dispatch a node into a herdr agent pane (phase B).
    Run {
        id: String,
        #[arg(long)]
        stage: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        resume: bool,
    },
    /// Agent skill: post a comment.
    Comment {
        body: String,
        #[arg(long)]
        node: Option<String>,
        #[arg(long)]
        run: Option<i64>,
    },
    /// Agent skill: report completion.
    Done {
        #[arg(long)]
        outcome: OutcomeArg,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long)]
        run: Option<i64>,
    },
    /// List runs for a node (JSON).
    Runs { id: String },
    /// Show where a node would dispatch (cwd/harness/timeout/workspace) without
    /// launching an agent — the pre-dispatch confirmation.
    Where { id: String },
    /// List comments for a node (JSON).
    Comments { id: String },
    /// Print the agent skill (SKILL.md body).
    Skill,
    /// Write ~/.config/roadboard/config.toml pointing at a roadmap file, and
    /// install the agent reporting skill.
    Init {
        /// Absolute path to the roadmap markdown file.
        path: String,
        /// Obsidian vault name (the `obsidian vault=<n>` selector). Optional.
        #[arg(long)]
        vault: Option<String>,
        /// Also install the agent skill into ~/.claude/skills/roadboard.
        #[arg(long)]
        install_skill: bool,
    },
    /// Install just the agent reporting skill (~/.claude/skills/roadboard).
    Setup,
    /// Environment smoke checks.
    Doctor,
}

#[derive(Clone, clap::ValueEnum)]
pub enum OutcomeArg {
    Ok,
    Fail,
}

#[derive(Subcommand)]
pub enum ActionCmd {
    Open,
}

#[derive(Subcommand)]
pub enum DaemonCmd {
    /// Idempotent warm/ensure-running (herdr [[startup]]).
    Kick,
    /// Run the foreground server.
    Run,
    /// Ask the daemon to exit.
    Stop,
}

pub fn execute(cli: Cli) -> RoadResult<()> {
    let paths = Paths::default();
    match cli.cmd {
        Cmd::Pane | Cmd::Tui => {
            crate::daemon::kick(&paths)?;
            crate::tui::run(&paths)
        }
        Cmd::Action { what } => match what {
            ActionCmd::Open => {
                crate::daemon::kick(&paths)?;
                // Opening the pane is herdr's job when invoked as an action; in a
                // bare shell just launch the TUI so the command is usable.
                crate::tui::run(&paths)
            }
        },
        Cmd::Daemon { what } => match what {
            DaemonCmd::Kick => crate::daemon::kick(&paths),
            DaemonCmd::Run => crate::daemon::run(),
            DaemonCmd::Stop => {
                let mut c = Client::connect(&paths.socket())?;
                let v = c.call(&Request::Shutdown)?;
                println!("{v}");
                Ok(())
            }
        },
        Cmd::Show => with_daemon(&paths, |c| {
            let v = c.call(&Request::GetTree)?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }),
        Cmd::Set { id, mark, expected } => {
            let ch = normalize_mark(&mark)?;
            with_daemon(&paths, |c| {
                let v = c.call(&Request::SetMark {
                    target: NodeTarget::Id(id),
                    mark: ch.to_string(),
                    expected,
                    run_id: None,
                })?;
                println!("{v}");
                Ok(())
            })
        }
        Cmd::Detail { id } => with_daemon(&paths, |c| {
            let v = c.call(&Request::OpenDetail { target: NodeTarget::Id(id) })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Run { id, stage, cwd, resume } => with_daemon(&paths, |c| {
            // Capture the workspace from THIS client's env and carry both cwd
            // and workspace in the request body; the daemon must not rely on its
            // own spawn-time environment.
            let workspace = std::env::var("HERDR_WORKSPACE_ID").ok();
            let v = c.call(&Request::Dispatch(DispatchReq {
                id,
                stage,
                harness: None,
                cwd,
                resume,
                workspace,
            }))?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Comment { body, node, run } => with_daemon(&paths, |c| {
            let v = c.call(&Request::Comment(CommentReq { run_id: run, node_id: node, body }))?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Done { outcome, summary, run } => with_daemon(&paths, |c| {
            let out = match outcome {
                OutcomeArg::Ok => Outcome::Ok,
                OutcomeArg::Fail => Outcome::Fail,
            };
            let v = c.call(&Request::Done(DoneReq { run_id: run, outcome: out, summary }))?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Runs { id } => with_daemon(&paths, |c| {
            let v = c.call(&Request::ListRuns { id })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Where { id } => with_daemon(&paths, |c| {
            let v = c.call(&Request::ResolveBinding { id })?;
            print_binding(&v);
            Ok(())
        }),
        Cmd::Comments { id } => with_daemon(&paths, |c| {
            let v = c.call(&Request::ListComments { id })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Skill => {
            crate::skill::print();
            println!();
            Ok(())
        }
        Cmd::Init { path, vault, install_skill } => init_config(&paths, &path, vault.as_deref(), install_skill),
        Cmd::Setup => crate::skill::install(),
        Cmd::Doctor => doctor(&paths),
    }
}

/// Validate the chosen roadmap path and write the config file. Details dir is
/// derived, never separately configured.
fn init_config(paths: &Paths, roadmap: &str, vault: Option<&str>, install_skill: bool) -> RoadResult<()> {
    let roadmap = std::fs::canonicalize(roadmap).unwrap_or_else(|_| std::path::PathBuf::from(roadmap));
    if !roadmap.is_file() {
        return Err(crate::RoadError::Other(format!(
            "roadmap not found: {}. Create it first (an .md with ## chain headings and - [ ] tasks).",
            roadmap.display()
        )));
    }
    // Derive the details dir for display/validation (sibling of the roadmap).
    let details = roadmap
        .parent()
        .map(|d| d.join("roadmap-details"))
        .unwrap_or_else(|| std::path::PathBuf::from("roadmap-details"));

    let cfg_dir = paths.config_dir.clone();
    std::fs::create_dir_all(&cfg_dir)?;
    let vault_line = vault
        .map(|v| format!("vault_name = {}\n", toml_lit(v)))
        .unwrap_or_default();
    let path_lit = toml_lit(&roadmap.to_string_lossy());
    let details_lit = details.display().to_string();
    let body = format!(
        "# Generated by `roadboard init`. Edit by hand as needed.\n\
         {vault_line}\
         path = {path_lit}\n\
         # Per-task detail notes are DERIVED (not separately configured):\n\
         # {details_lit}\n\
         # Moving the roadmap moves this sibling directory with it.\n\
         obsidian_bin = \"obsidian\"\n\
         herdr_bin = \"herdr\"\n\n\
         [dispatch]\n\
         harness = \"claude\"\n\
         cwd = \"{home}/Documents/workspace\"\n\
         default_timeout_minutes = 30\n",
        home = std::env::var("HOME").unwrap_or_default(),
    );
    let cfg_file = cfg_dir.join("config.toml");
    std::fs::write(&cfg_file, body)?;

    println!("wrote {}", cfg_file.display());
    println!("roadmap:       {}", roadmap.display());
    println!("details dir:   {} (created lazily per task)", details.display());
    if let Some(v) = vault {
        println!("vault:         {v}");
    }
    println!("override with: ROADBOARD_PATH=<other.md> roadboard pane");

    if install_skill {
        crate::skill::install()?;
    } else {
        println!("tip: run `roadboard setup` to install the agent reporting skill");
    }
    Ok(())
}

/// Minimal TOML basic-string literal (escape backslash/quote/newline).
fn toml_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn with_daemon<F>(paths: &Paths, f: F) -> RoadResult<()>
where
    F: FnOnce(&mut Client) -> RoadResult<()>,
{
    crate::daemon::kick(paths)?;
    let mut c = Client::connect(&paths.socket())?;
    f(&mut c)
}

/// Human-readable pre-dispatch resolution (from ResolveBinding).
fn print_binding(v: &serde_json::Value) {
    let cwd = v["cwd"].as_str().unwrap_or("<unset>");
    let exists = v["cwd_exists"].as_bool().unwrap_or(false);
    let harness = v["cwd"].as_str().map(|_| v["harness"].as_str().unwrap_or("-")).unwrap_or("-");
    let timeout = v["timeout_minutes"].as_u64().unwrap_or(0);
    println!("node:    {}", v["id"].as_str().unwrap_or("?"));
    println!("cwd:     {cwd}{}", if exists { "" } else { "   ⚠ MISSING DIR" });
    println!("harness: {harness}");
    println!("timeout: {timeout} min");
    if let Some(s) = v["sources"].as_object() {
        for k in ["cwd", "harness", "timeout_minutes"] {
            if let Some(src) = s.get(k).and_then(|x| x.as_str()) {
                println!("  {k} <- {src}");
            }
        }
    }
    if let Some(ws) = v["workspace"].as_object() {
        if let Some(m) = ws.get("matched").and_then(|x| x.as_str()) {
            println!("workspace: {m} (matched by cwd)");
        } else if let Some(f) = ws.get("focused").and_then(|x| x.as_str()) {
            println!("workspace: {f} (no cwd match; will use focused)");
        } else {
            println!("workspace: ⚠ none matched/focused — open the target workspace");
        }
    }
}

/// Accept a raw bracket char or a state name.
fn normalize_mark(s: &str) -> RoadResult<char> {
    let mut chars = s.chars();
    let first = chars.next();
    if let Some(c) = first
        && matches!(c, ' ' | '>' | '/' | '!' | '?' | 'x' | 'X' | '-')
        && chars.next().is_none()
    {
        return Ok(c);
    }
    let named = match s.to_ascii_lowercase().as_str() {
        "open" => ' ',
        "ready" => '>',
        "started" | "doing" => '/',
        "blocked" => '!',
        "review" => '?',
        "done" => 'x',
        "cancelled" | "canceled" => '-',
        _ => return Err(crate::RoadError::Other(format!("unknown mark '{s}'"))),
    };
    Ok(named)
}

fn doctor(paths: &Paths) -> RoadResult<()> {
    println!("data dir: {}", paths.data_dir.display());
    println!("socket:   {}", paths.socket().display());
    println!("config:   {}", paths.config_file().display());
    // Show the roadmap + derived details dir actually in effect (config, then
    // ROADBOARD_PATH override), so the file layout is never a guess.
    if let Ok(cfg) = crate::config::Config::load(&paths.config_file()) {
        println!("roadmap:  {}", cfg.path.display());
        let details = crate::paths::details_dir(&cfg.path);
        let state = if details.is_dir() { "exists" } else { "not created yet" };
        println!("details:  {} ({state})", details.display());
    }
    match Client::connect(&paths.socket()) {
        Ok(mut c) => match c.call(&Request::Ping) {
            Ok(v) => println!("daemon:   up ({v})"),
            Err(e) => println!("daemon:   error ({e})"),
        },
        Err(e) => println!("daemon:   down ({e})"),
    }
    println!("obsidian: {}", if crate::obsidian::running() { "running" } else { "not detected" });
    Ok(())
}
