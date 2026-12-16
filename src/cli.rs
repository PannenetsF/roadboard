//! Command-line interface. Subcommands are thin; stateful work goes to the
//! daemon over the socket. `roadboard pane` runs the interactive TUI.

use clap::{Parser, Subcommand};

use crate::client::Client;
use crate::error::RoadResult;
use crate::paths::Paths;
use crate::protocol::{CommentReq, DispatchReq, DoneReq, NodeTarget, Outcome, Request};

#[derive(Parser)]
#[command(
    name = "roadboard",
    about = "7-state task tree over an Obsidian roadmap"
)]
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
    #[command(about = "List issue files, attach local copies or remove a copy by key")]
    Attachments {
        id: String,
        #[arg(long, num_args = 1.., conflicts_with = "remove")]
        add: Vec<std::path::PathBuf>,
        #[arg(long)]
        remove: Option<String>,
        #[arg(long, conflicts_with_all = ["add", "remove"], help = "Attach a clipboard image as PNG (macOS)")]
        paste_image: bool,
    },
    #[command(about = "Read a note, or save Markdown with --expected and --body")]
    Note {
        #[arg(required_unless_present = "chain", conflicts_with = "chain")]
        id: Option<String>,
        #[arg(long, requires_all = ["line", "body"])]
        chain: Option<String>,
        #[arg(long, requires = "chain")]
        line: Option<usize>,
        #[arg(
            long,
            requires = "body",
            help = "Note revision or unnumbered group title"
        )]
        expected: Option<String>,
        #[arg(long, requires = "expected")]
        body: Option<String>,
    },
    /// Dispatch a node into a herdr agent pane (phase B).
    Run {
        id: String,
        #[arg(long)]
        stage: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        resume: bool,
        /// One-shot instructions for this run (inlined into the prompt).
        #[arg(long)]
        note: Option<String>,
        /// Dispatch onto a saved REMOTE herdr machine (`herdr machine list`).
        #[arg(long)]
        machine: Option<String>,
    },
    /// Write the detail note's `## Description` section (what gets sent to an agent).
    Desc { id: String, text: String },
    /// Print the exact run prompt (user + system) that dispatch would send, without launching.
    Preview {
        id: String,
        #[arg(long)]
        note: Option<String>,
        /// Preview the coordinator-handoff prompt instead of an agent dispatch.
        #[arg(long)]
        coordinator: bool,
    },
    /// Start a fresh project coordinator in a new pane and send it this node.
    Handoff {
        id: String,
        /// Target project slug; defaults to the node's resolved `project:` binding.
        #[arg(long)]
        project: Option<String>,
        #[arg(
            long,
            help = "Saved Herdr machine hosting the project (default: local)"
        )]
        machine: Option<String>,
        /// One-shot instructions for this handoff (inlined into the prompt).
        #[arg(long)]
        note: Option<String>,
        #[arg(
            long = "attachment",
            help = "Reviewed file key, repeat for every attached file"
        )]
        attachments: Vec<String>,
    },
    /// Jump to one of this task's delivered coordinators without resending it.
    Focus {
        id: String,
        /// A specific handoff row id; omit for the most recent delivery.
        #[arg(long)]
        handoff: Option<i64>,
    },
    /// List every coordinator this task was delivered to (newest first).
    Handoffs { id: String },
    /// List active herdr-projects projects (for coordinator handoff).
    Projects {
        #[arg(
            long,
            help = "List projects on this saved Herdr machine (default: local)"
        )]
        machine: Option<String>,
    },
    /// Bind a node to a herdr-projects slug (detail frontmatter `project:`).
    #[command(name = "bind-project")]
    BindProject { id: String, project: String },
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
    /// Show where a node would dispatch (cwd/harness/timeout/workspace/machine)
    /// without launching an agent — the pre-dispatch confirmation.
    Where {
        id: String,
        /// Preview resolution AS IF the node were bound to this machine.
        #[arg(long)]
        machine: Option<String>,
    },
    /// Bind a node's dispatch cwd (writes it into its detail frontmatter).
    /// With --machine the cwd is validated on that remote herdr machine.
    Bind {
        id: String,
        cwd: String,
        #[arg(long)]
        machine: Option<String>,
    },
    /// Bind a node to a saved remote herdr machine label (frontmatter `machine`).
    #[command(name = "bind-machine")]
    BindMachine { id: String, machine: String },
    /// Pin a node's herdr workspace id (wins over the current workspace).
    BindSpace { id: String, workspace: String },
    /// Remote herdr machines: catalog, provisioning and reaping.
    Machine {
        #[command(subcommand)]
        what: MachineCmd,
    },
    /// Create a new task next to (--sibling, default) or under (--child) a node.
    Add {
        id: String,
        text: String,
        #[arg(long)]
        child: bool,
    },
    #[command(about = "Add the first task to an empty topic or group using its zero-based line")]
    AddUnder {
        #[arg(long)]
        chain: String,
        #[arg(long)]
        line: usize,
        #[arg(long)]
        expected: String,
        text: String,
    },
    #[command(about = "Add a sibling task after an unnumbered group and its descendants")]
    AddAfter {
        #[arg(long)]
        chain: String,
        #[arg(long)]
        line: usize,
        #[arg(long)]
        expected: String,
        text: String,
    },
    /// Append a new `## title` topic chain at the end of the roadmap.
    #[command(name = "add-chain")]
    AddChain {
        title: String,
        /// Also create this first open task under the new topic (the TUI
        /// always asks for one; task-less chains stay hidden in the tree).
        #[arg(long)]
        task: Option<String>,
    },
    /// Rename a task's visible text (id/detail preserved).
    Rename { id: String, text: String },
    /// Delete a task: soft (mark [-] cancelled, default) or --hard (remove subtree).
    Delete {
        id: String,
        #[arg(long)]
        hard: bool,
    },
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
    /// Print the unix-socket path clients should dial (ROADBOARD_SOCKET-aware).
    SocketPath,
    /// Print (creating if absent) or rotate the loopback WebSocket bearer token.
    #[command(name = "web-token")]
    WebToken {
        /// Generate and atomically replace the token on disk.
        #[arg(long)]
        rotate: bool,
    },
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

#[derive(Subcommand)]
pub enum MachineCmd {
    /// Saved remote machines + reachability (JSON).
    List,
    /// Connectivity, discovery and shim version for one machine.
    Doctor { machine: String },
    /// Install/refresh the roadboard shim + skill on a machine (usually
    /// automatic on first remote dispatch; use to pre-provision).
    Provision { machine: String },
    /// Remove a node's remote spool when its runs are long finished.
    Reap { machine: String },
    /// Print the POSIX sh shim that gets installed on remote machines.
    Shim,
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
                let mut c = Client::connect(&paths.client_socket())?;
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
            let v = c.call(&Request::OpenDetail {
                target: NodeTarget::Id(id),
            })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Attachments {
            id,
            add,
            remove,
            paste_image,
        } => {
            let image = paste_image
                .then(crate::attachments::clipboard_image)
                .transpose()?;
            let mut add = add
                .into_iter()
                .map(std::path::absolute)
                .collect::<std::io::Result<Vec<_>>>()?;
            if let Some(file) = &image {
                add.push(file.path().to_owned());
            }
            with_daemon(&paths, |client| {
                let result = client.call(&Request::Attachments { id, add, remove })?;
                println!("{result}");
                Ok(())
            })
        }
        Cmd::Note {
            id,
            chain,
            line,
            expected,
            body,
        } => with_daemon(&paths, |client| {
            let request = match (id, chain, line, expected, body) {
                (Some(id), None, None, None, None) => Request::GetDetail { id },
                (Some(id), None, None, Some(expected), Some(body)) => Request::SaveDetail {
                    target: NodeTarget::Id(id),
                    expected,
                    body,
                },
                (None, Some(chain), Some(line), Some(expected), Some(body)) => {
                    Request::SaveDetail {
                        target: NodeTarget::Line { chain, line },
                        expected,
                        body,
                    }
                }
                _ => return Err(crate::RoadError::other("invalid note target")),
            };
            let note = client.call(&request)?;
            println!("{note}");
            Ok(())
        }),
        Cmd::Run {
            id,
            stage,
            cwd,
            resume,
            note,
            machine,
        } => with_daemon(&paths, |c| {
            // Capture the workspace from THIS client's env and carry both cwd
            // and workspace in the request body; the daemon must not rely on its
            // own spawn-time environment. A LOCAL workspace id can never name a
            // pane on a remote server, so it is intentionally dropped for
            // `--machine` runs (remote dispatch matches cwd remotely).
            let workspace = if machine.is_some() {
                None
            } else {
                std::env::var("HERDR_WORKSPACE_ID").ok()
            };
            // Warn (non-fatal) when there is no description to inline.
            if let Ok(v) = c.call(&Request::ResolveBinding {
                id: id.clone(),
                machine: machine.clone(),
            }) && !v["has_description"].as_bool().unwrap_or(false)
            {
                eprintln!(
                    "warning: node {id} has no `## Description` section; the run prompt will omit it (use `roadboard desc {id} <text>`)"
                );
            }
            let v = c.call(&Request::Dispatch(DispatchReq {
                id,
                stage,
                harness: None,
                cwd,
                resume,
                workspace,
                note,
                machine,
            }))?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Desc { id, text } => with_daemon(&paths, |c| {
            let v = c.call(&Request::SetDescription { id, text })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Preview {
            id,
            note,
            coordinator,
        } => with_daemon(&paths, |c| {
            let v = c.call(&Request::PreviewPrompt {
                id,
                note,
                coordinator,
            })?;
            if coordinator {
                println!("===== COORDINATOR HANDOFF PROMPT =====");
                println!("{}", v["prompt"].as_str().unwrap_or(""));
                return Ok(());
            }
            println!("===== USER PROMPT =====");
            println!("{}", v["prompt"].as_str().unwrap_or(""));
            if let Some(sys) = v["system"].as_str() {
                println!("\n===== SYSTEM PROMPT =====");
                println!("{sys}");
            }
            Ok(())
        }),
        Cmd::Handoff {
            id,
            project,
            machine,
            note,
            attachments,
        } => with_daemon(&paths, |c| {
            let v = c.call(&Request::HandoffToCoordinator {
                id,
                project,
                note,
                machine,
                attachments,
            })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Focus { id, handoff } => with_daemon(&paths, |c| {
            let v = c.call(&Request::FocusCoordinator {
                id,
                handoff_id: handoff,
            })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Handoffs { id } => with_daemon(&paths, |c| {
            let v = c.call(&Request::ListCoordinatorHandoffs { id })?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }),
        Cmd::Projects { machine } => with_daemon(&paths, |c| {
            let v = c.call(&Request::ListProjects { machine })?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }),
        Cmd::BindProject { id, project } => with_daemon(&paths, |c| {
            let v = c.call(&Request::BindProject { id, project })?;
            println!("bound: {v}");
            Ok(())
        }),
        Cmd::Comment { body, node, run } => with_daemon(&paths, |c| {
            // In a dispatched pane, default node/run from the injected environment.
            let node = node.or_else(|| std::env::var("ROADBOARD_NODE_ID").ok());
            let run = run.or_else(|| {
                std::env::var("ROADBOARD_RUN_ID")
                    .ok()
                    .and_then(|v| v.parse().ok())
            });
            let v = c.call(&Request::Comment(CommentReq {
                run_id: run,
                node_id: node,
                body,
            }))?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Done {
            outcome,
            summary,
            run,
        } => with_daemon(&paths, |c| {
            let out = match outcome {
                OutcomeArg::Ok => Outcome::Ok,
                OutcomeArg::Fail => Outcome::Fail,
            };
            let run = run.or_else(|| {
                std::env::var("ROADBOARD_RUN_ID")
                    .ok()
                    .and_then(|v| v.parse().ok())
            });
            let v = c.call(&Request::Done(DoneReq {
                run_id: run,
                outcome: out,
                summary,
            }))?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Runs { id } => with_daemon(&paths, |c| {
            let v = c.call(&Request::ListRuns { id })?;
            println!("{v}");
            Ok(())
        }),
        Cmd::Where { id, machine } => with_daemon(&paths, |c| {
            let v = c.call(&Request::ResolveBinding { id, machine })?;
            print_binding(&v);
            Ok(())
        }),
        Cmd::Bind { id, cwd, machine } => with_daemon(&paths, |c| {
            let v = c.call(&Request::BindCwd { id, cwd, machine })?;
            if let Some(w) = v["warning"].as_str() {
                eprintln!("warning: {w}");
            }
            println!("bound: {v}");
            Ok(())
        }),
        Cmd::BindMachine { id, machine } => with_daemon(&paths, |c| {
            let v = c.call(&Request::BindMachine { id, machine })?;
            println!("bound: {v}");
            Ok(())
        }),
        Cmd::BindSpace { id, workspace } => with_daemon(&paths, |c| {
            let v = c.call(&Request::BindWorkspace { id, workspace })?;
            println!("bound: {v}");
            Ok(())
        }),
        Cmd::Machine { what } => match what {
            MachineCmd::List => with_daemon(&paths, |c| {
                let v = c.call(&Request::RemoteStatus)?;
                for m in v["machines"].as_array().cloned().unwrap_or_default() {
                    let reach = match m["reachable"].as_bool() {
                        Some(true) => "reachable",
                        Some(false) => "OFFLINE ",
                        None => "unknown  ",
                    };
                    let enabled = if m["enabled"].as_bool().unwrap_or(true) {
                        ""
                    } else {
                        " [disabled]"
                    };
                    println!(
                        "{reach}  {:<16} {:<28} base={}{}",
                        m["label"].as_str().unwrap_or("?"),
                        m["target"].as_str().unwrap_or(""),
                        m["remote_base"].as_str().unwrap_or("(not provisioned)"),
                        enabled,
                    );
                }
                Ok(())
            }),
            MachineCmd::Doctor { machine } => with_daemon(&paths, |c| {
                let v = c.call(&Request::RemoteProvision {
                    machine: machine.clone(),
                })?;
                println!("machine: {}", v["machine"].as_str().unwrap_or(&machine));
                println!("base:    {}", v["base"].as_str().unwrap_or("?"));
                println!("shim:    {}", v["shim"].as_str().unwrap_or("?"));
                Ok(())
            }),
            MachineCmd::Provision { machine } => with_daemon(&paths, |c| {
                let v = c.call(&Request::RemoteProvision { machine })?;
                println!("provisioned: {v}");
                Ok(())
            }),
            MachineCmd::Reap { machine } => with_daemon(&paths, |c| {
                let v = c.call(&Request::RemoteReap { machine })?;
                println!("reaped: {v}");
                Ok(())
            }),
            MachineCmd::Shim => {
                std::io::Write::write_all(
                    &mut std::io::stdout(),
                    &crate::remote_shim::shim_bytes(),
                )?;
                Ok(())
            }
        },
        Cmd::Add { id, text, child } => with_daemon(&paths, |c| {
            let v = c.call(&Request::AddTask {
                target_id: id,
                text,
                as_child: child,
            })?;
            println!("added: {v}");
            Ok(())
        }),
        Cmd::AddUnder {
            chain,
            line,
            expected,
            text,
        } => with_daemon(&paths, |client| {
            let result = client.call(&Request::AddUnder {
                chain,
                line,
                expected,
                text,
            })?;
            println!("added: {result}");
            Ok(())
        }),
        Cmd::AddAfter {
            chain,
            line,
            expected,
            text,
        } => with_daemon(&paths, |client| {
            let result = client.call(&Request::AddAfter {
                chain,
                line,
                expected,
                text,
            })?;
            println!("added: {result}");
            Ok(())
        }),
        Cmd::AddChain { title, task } => with_daemon(&paths, |c| {
            let v = c.call(&Request::AddChain {
                title,
                first_task: task,
            })?;
            println!("added: {v}");
            Ok(())
        }),
        Cmd::Rename { id, text } => with_daemon(&paths, |c| {
            let v = c.call(&Request::RenameTask { id, text })?;
            println!("renamed: {v}");
            Ok(())
        }),
        Cmd::Delete { id, hard } => with_daemon(&paths, |c| {
            let v = c.call(&Request::DeleteTask { id, hard })?;
            println!("deleted: {v}");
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
        Cmd::Init {
            path,
            vault,
            install_skill,
        } => init_config(&paths, &path, vault.as_deref(), install_skill),
        Cmd::Setup => crate::skill::install(),
        Cmd::Doctor => doctor(&paths),
        Cmd::SocketPath => {
            println!("{}", paths.client_socket().display());
            Ok(())
        }
        Cmd::WebToken { rotate } => {
            let token = if rotate {
                crate::web_ws::rotate_web_token(&paths)?
            } else {
                crate::web_ws::ensure_web_token(&paths)?
            };
            println!("{token}");
            Ok(())
        }
    }
}

/// Validate the chosen roadmap path and write the config file. Details dir is
/// derived, never separately configured.
fn init_config(
    paths: &Paths,
    roadmap: &str,
    vault: Option<&str>,
    install_skill: bool,
) -> RoadResult<()> {
    let roadmap =
        std::fs::canonicalize(roadmap).unwrap_or_else(|_| std::path::PathBuf::from(roadmap));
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
    println!(
        "details dir:   {} (created lazily per task)",
        details.display()
    );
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
    let mut c = Client::connect(&paths.client_socket())?;
    f(&mut c)
}

/// Human-readable pre-dispatch resolution (from ResolveBinding).
fn print_binding(v: &serde_json::Value) {
    let id = v["id"].as_str().unwrap_or("?");
    let machine = v["machine"].as_str();
    let cwd_exists = v["cwd_exists"].as_bool();
    let needs_binding = v["needs_binding"].as_bool().unwrap_or(false);
    println!("node:    {}", id);
    match machine {
        Some(m) => println!(
            "machine: @{m} ({})",
            if v["machine_reachable"].as_bool().unwrap_or(false) {
                "reachable"
            } else {
                "OFFLINE"
            }
        ),
        None => println!("machine: <local>"),
    }
    match v["cwd"].as_str() {
        Some(cwd) => {
            let tag = match cwd_exists {
                Some(true) => "",
                Some(false) => "   ⚠ MISSING DIR",
                None => "   (not probed — checked at dispatch)",
            };
            println!("cwd:     {cwd}{tag}");
        }
        None => println!("cwd:     <unset>"),
    }
    if let Some(err) = v["machine_error"].as_str() {
        eprintln!("machine error: {err}");
    }
    println!("harness: {}", v["harness"].as_str().unwrap_or("-"));
    println!(
        "timeout: {} min",
        v["timeout_minutes"].as_u64().unwrap_or(0)
    );
    match v["bound_workspace"].as_str() {
        Some(ws) => println!("space:   {ws}  (pinned — beats your current workspace)"),
        None => println!("space:   <not pinned; falls back to current workspace, then cwd match>"),
    }
    if let Some(s) = v["sources"].as_object() {
        for k in ["cwd", "harness", "timeout_minutes", "workspace", "machine"] {
            if let Some(src) = s.get(k).and_then(|x| x.as_str()) {
                println!("  {k} <- {src}");
            }
        }
    }

    // Open workspaces the user could reuse / bind to (on the effective server).
    if let Some(ws) = v["open_workspaces"].as_array()
        && !ws.is_empty()
    {
        println!(
            "open workspaces{}:",
            machine.map(|m| format!(" on @{m}")).unwrap_or_default()
        );
        for w in ws {
            let mark = if w["focused"].as_bool().unwrap_or(false) {
                "*"
            } else {
                " "
            };
            println!(
                " {mark} {:<5} {:<24} {}",
                w["workspace_id"].as_str().unwrap_or("?"),
                w["label"].as_str().unwrap_or(""),
                w["cwd"].as_str().unwrap_or(""),
            );
        }
    } else {
        println!("open workspaces: (none reachable)");
    }

    if needs_binding {
        println!();
        println!("⚠ no valid cwd is bound to this node/ancestor/chain. Fix one of:");
        match machine {
            Some(m) => {
                println!(
                    "  • open the target herdr workspace on @{m}, then bind: roadboard bind {id} <remote-cwd> --machine {m}"
                );
            }
            None => {
                println!(
                    "  • open the target herdr workspace, then bind it: roadboard bind {id} <cwd>"
                );
            }
        }
        println!("  • add a cwd line to the detail note frontmatter (roadboard detail {id})");
        println!("  • set a [[chains]] cwd for this chain in ~/.config/roadboard/config.toml");
    } else if let Some(m) = v["workspace"]["matched"].as_str() {
        println!("dispatch will reuse workspace {m} (matched by cwd)");
    } else if let Some(f) = v["focused_workspace"].as_str() {
        println!("no workspace matches the cwd; dispatch would fall back to focused workspace {f}");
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
        let state = if details.is_dir() {
            "exists"
        } else {
            "not created yet"
        };
        println!("details:  {} ({state})", details.display());
    }
    match Client::connect(&paths.client_socket()) {
        Ok(mut c) => match c.call(&Request::Ping) {
            Ok(v) => println!("daemon:   up ({v})"),
            Err(e) => println!("daemon:   error ({e})"),
        },
        Err(e) => println!("daemon:   down ({e})"),
    }
    println!(
        "obsidian: {}",
        if crate::obsidian::running() {
            "running"
        } else {
            "not detected"
        }
    );
    Ok(())
}
