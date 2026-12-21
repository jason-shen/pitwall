//! pitwall — an agent multiplexer for the terminal.
//!
//! One binary: `pitwall daemon` runs the supervisor; every other subcommand is a
//! client that talks to it over `~/.pitwall/pitwall.sock` (auto-starting it).

mod cli;
mod daemon;
mod tui;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "pitwall",
    version,
    about = "Agent-first terminal workspace: run coding agents side by side, watch them, edit, diff and undo alongside them. Run with no arguments for the TUI."
)]
struct Cli {
    /// No subcommand: open the TUI.
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground (normally auto-started).
    Daemon,
    /// Stop the daemon and every task it runs.
    Stop,
    /// Write the default config to ~/.pitwall/config.toml.
    Init {
        #[arg(long)]
        force: bool,
    },

    /// Start an agent task. Inside a git repo it gets its own worktree + branch.
    New {
        /// Task name (becomes the id, and the branch unless --branch says).
        name: String,
        /// Agent from [agents] in the config.
        #[arg(short, long, default_value = "claude")]
        agent: String,
        /// Repo to branch from (default: the current directory if it is a git repo).
        #[arg(short, long)]
        repo: Option<String>,
        /// Base ref for the new branch.
        #[arg(short, long)]
        base: Option<String>,
        /// Name for the new branch.
        #[arg(long)]
        branch: Option<String>,
        /// Run in place instead of creating a worktree.
        #[arg(long)]
        here: bool,
        /// Initial prompt.
        #[arg(short, long)]
        prompt: Option<String>,
        /// Attach right away.
        #[arg(long)]
        attach: bool,
        /// Extra arguments for the agent command (after `--`).
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// List tasks.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Attach your terminal to a task (detach with Ctrl-]).
    Attach { id: String },
    /// Type text into a task (Enter is sent unless --no-enter).
    Send {
        id: String,
        text: Vec<String>,
        #[arg(long)]
        no_enter: bool,
    },
    /// Agents and terminals, for agents finding each other: id, status, folder, what it's doing.
    Agents {
        #[arg(long)]
        json: bool,
    },
    /// Message an agent: typed into its prompt and submitted. From inside an
    /// agent, it's told who sent it and how to reply.
    Tell { id: String, text: Vec<String> },
    /// The brief this agent was handed: its steps, numbered.
    /// `pitwall brief tick 2` marks step 2 done; `untick` undoes it.
    Brief {
        #[arg(value_parser = ["tick", "untick"])]
        action: Option<String>,
        step: Option<usize>,
        /// The task (default: the agent this runs in).
        #[arg(long)]
        id: Option<String>,
    },
    /// Print the last lines of a task's screen.
    Read {
        id: String,
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
    },
    /// Wait until an agent finishes its turn (idle, waiting on you, or exited).
    Wait {
        id: String,
        /// Give up after this many seconds.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// How agents work together in pitwall (what Claude Code agents are told).
    Guide,

    /// Keep something a later session should know about this project and
    /// couldn't see from the code: `pitwall remember "staging resets nightly"`.
    Remember {
        /// decision, convention, gotcha, fact, note, or handoff (where work
        /// on this branch stands).
        #[arg(long, short, default_value = "fact")]
        kind: String,
        /// A file or folder it's about; repeat for more. When they change,
        /// it's marked as possibly out of date.
        #[arg(long = "path", short = 'p')]
        paths: Vec<String>,
        /// Hand it to every session, not only when it matches.
        #[arg(long)]
        pin: bool,
        /// For every project, not only this one.
        #[arg(long)]
        global: bool,
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// Search what earlier sessions learned about this project.
    Recall {
        #[arg(short = 'n', long, default_value_t = 8)]
        limit: usize,
        /// Suggestions waiting for review and archived ones too.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        query: Vec<String>,
    },
    /// This project's memory: list it, review what was learned, pin, edit, forget.
    Memory {
        #[command(subcommand)]
        cmd: Option<MemoryCmd>,
    },

    /// Kill a task's process (keeps worktree and snapshots).
    Kill { id: String },
    /// Remove a task. --prune also deletes its worktree and snapshots, and its branch if it's merged.
    Rm {
        id: String,
        #[arg(long)]
        prune: bool,
    },

    /// Everything waiting on you: tasks needing attention and pending approvals.
    Inbox,
    /// Approve a pending command.
    Approve { id: u64 },
    /// Deny a pending command.
    Deny { id: u64 },
    /// Auto mode for a task: `on` approves what pitwall would ask about
    /// (deny rules still hold), `off` asks again.
    Auto { id: String, state: String },

    /// Take a snapshot of a task's working tree now.
    Snap { id: String, label: Vec<String> },
    /// List a task's snapshots (newest first).
    Snaps { id: String },
    /// Diff a task: everything since start, or between snapshots (`#3`, `<sha>`, `#5^`).
    Diff {
        id: String,
        from: Option<String>,
        to: Option<String>,
    },
    /// Restore a task's files to a snapshot (a safety snapshot is taken first).
    Revert { id: String, snapshot: String },

    /// List configured hosts.
    Hosts,
    /// Run a command across hosts: `pitwall run tag:prod -- uptime`.
    Run {
        selector: String,
        /// Skip the confirmation prompt for mutating commands.
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Ask an LLM to investigate across your fleet: `pitwall ask "why is prod-3 returning 502s?"`.
    Ask {
        question: Vec<String>,
        /// Restrict to a host selector.
        #[arg(long)]
        hosts: Option<String>,
    },
    /// Show how the policy classifies a command.
    Classify { command: Vec<String> },

    /// Hook entry point used by agents (e.g. `pitwall hook claude`). Reads JSON on stdin.
    #[command(hide = true)]
    Hook { kind: String },

    /// One tmux pane on a Tiller host, shown in this terminal. The Tiller
    /// tab's cards run it, as SSH session cards run `ssh`.
    #[command(hide = true)]
    TillerPane {
        /// The host's name, for messages.
        #[arg(long)]
        name: String,
        /// `user@host` or `host`.
        #[arg(long, default_value = "")]
        ssh: String,
        /// tillerd on this machine, no SSH.
        #[arg(long)]
        local: bool,
        #[arg(long, default_value_t = 22)]
        port: u16,
        /// Command that runs tillerd's stdio bridge on the host.
        #[arg(long)]
        helper: Option<String>,
        /// The host's iroh address (JSON), from its pairing code.
        #[arg(long, default_value = "")]
        addr: String,
        /// auto, ssh or iroh.
        #[arg(long, default_value = "auto")]
        transport: String,
        /// The host's own iroh relay, from its pairing code.
        #[arg(long, default_value = "")]
        relay: String,
        #[arg(long)]
        session: String,
        /// Default: the session's active pane.
        #[arg(long)]
        pane: Option<u32>,
    },

    /// What `claude` and the other agent CLIs run in a pitwall terminal: the
    /// real one, in the terminal's own worktree when you're in a repo.
    /// Its own --help would hide the agent's.
    #[command(hide = true, disable_help_flag = true)]
    Wrap {
        program: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// Every memory for this project (the default).
    List {
        /// Suggestions waiting for review and archived ones too.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// What sessions taught it that waits for you.
    Review,
    /// Keep these suggestions.
    Accept {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Throw these suggestions away.
    Reject {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Hand it to every session.
    Pin { id: i64 },
    Unpin { id: i64 },
    /// Rewrite it.
    Edit {
        id: i64,
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// Still true as it stands: no longer marked as possibly out of date.
    Confirm { id: i64 },
    /// Kept, but no longer handed to agents.
    Archive {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Delete these.
    Forget {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
}

fn main() {
    pitwall_core::rename::migrate();
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let res = rt.block_on(async move {
        let Some(cmd) = cli.cmd else {
            return tui::run().await;
        };
        match cmd {
            Cmd::Daemon => {
                tracing_subscriber::fmt()
                    .with_env_filter(
                        tracing_subscriber::EnvFilter::try_from_default_env()
                            .unwrap_or_else(|_| "info".into()),
                    )
                    .with_target(false)
                    .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
                    .init();
                daemon::run().await
            }
            Cmd::Hook { kind } => cli::hook(&kind).await,
            Cmd::Wrap { program, args } => cli::wrap::run(&program, &args).await,
            Cmd::TillerPane { name, ssh, local, port, helper, addr, transport, relay, session, pane } => {
                let (user, host) = match ssh.split_once('@') {
                    Some((u, h)) => (u.to_string(), h.to_string()),
                    None => (String::new(), ssh),
                };
                let h = pitwall_core::tiller::TillerHost {
                    name,
                    ssh_host: host,
                    ssh_port: port,
                    ssh_user: user,
                    helper,
                    local,
                    addr,
                    transport: pitwall_core::tiller::Transport::parse(&transport).unwrap_or_default(),
                    relay,
                    ..Default::default()
                };
                let r = cli::tiller::pane(h, &session, pane).await;
                if let Err(e) = &r {
                    eprintln!("\r\npitwall: {e:#}");
                }
                // stdin is read on a blocking thread the runtime would wait
                // for, so leave now rather than on the next keypress.
                std::process::exit(if r.is_ok() { 0 } else { 1 });
            }
            Cmd::Init { force } => cli::init(force),
            Cmd::Classify { command } => cli::classify(&command.join(" ")),
            Cmd::Stop => cli::stop().await,
            Cmd::Guide => {
                println!("{}", pitwall_core::agents::GUIDE);
                Ok(())
            }
            other => cli::dispatch(other).await,
        }
    });
    if let Err(e) = res {
        eprintln!("pitwall: {e:#}");
        std::process::exit(1);
    }
}
