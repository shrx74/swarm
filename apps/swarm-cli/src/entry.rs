//! CLI argument parsing and command dispatch (shared by the `swarm-cli` binary and the
//! `swarm` package's bundled `swarm-cli` binary for dist).

use std::io::{IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::keys::{ABORT_HINT, KeyAction, map_key};
use crate::login::{self, LoginInput};
use crate::{
    Cli, agent, data, doctor, preview, recover, run as run_inbox, studio, task, usage, watch,
};
use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand};
use crossterm::event::{self, Event};
use swarm_core::{AgentId, ProviderKind};
use swarm_engine::doctor::run_doctor;
use swarm_platform::process::EndReason;
use swarm_platform::profiles::AppDirs;
use swarm_providers::driver::AgentContext;
use swarm_providers::{LoginIsolation, LoginStatus};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(name = "swarm-cli", version, about = "Project Swarm, headless")]
struct Args {
    /// Swarm's data folder (default: SWARM_HOME, else the per-user data folder).
    #[arg(long, global = true, value_name = "PATH")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check Git, Roblox tools and agent CLI installations.
    Doctor {
        /// Game repository in which to check Roblox tools (default: current folder).
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Manage agents (one provider CLI account each).
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Manage Swarm's data folder (profiles and database).
    #[command(subcommand)]
    Data(DataCommand),
    /// Per-agent token windows and remaining / budget summary.
    Usage {
        /// Show attempts, worker pass rates and tokens grouped by effort tier.
        #[arg(long)]
        by_tier: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect connected Roblox Studio instances via MCP.
    #[command(subcommand)]
    Studio(StudioCommand),
    /// The task inbox.
    #[command(subcommand)]
    Task(TaskCommand),
    /// Show the live board of tasks and agents.
    Watch {
        /// Milliseconds between board refreshes.
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(1..))]
        interval_ms: u64,
        /// Print one frame and exit.
        #[arg(long)]
        once: bool,
    },
    /// Check for a newer Swarm release, or download and install the Windows MSI.
    ///
    /// Refuses to install while any task is `running` or `reviewing` (closing the app for the
    /// MSI would kill those agents). Pass `--force` to install anyway.
    Update {
        /// Only report whether an update is available; do not download or install.
        #[arg(long)]
        check: bool,
        /// Install even if tasks are running or reviewing (may kill agents when the app closes).
        #[arg(long)]
        force: bool,
    },
    /// Work through the inbox with every logged-in agent: triage, plan, run in parallel, merge.
    /// Returns when nothing is left to do. Ctrl+C stops every run.
    Run {
        /// Main checkout of the game repo (must be on the target branch, no tracked changes).
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Branch to merge into.
        #[arg(long, default_value = "main")]
        target: String,
        /// Project profile (TOML) with the checks to run. Without it no checks run.
        #[arg(long, value_name = "PATH")]
        profile: Option<PathBuf>,
        /// Folder the worktrees live in (default: C:\swarm-wt, or /tmp/swarm-wt).
        #[arg(long, value_name = "PATH")]
        worktree_root: Option<PathBuf>,
        /// Minutes one worker run may take before its process tree is killed.
        #[arg(long, default_value_t = 30)]
        timeout_mins: u64,
        /// Minutes one orchestrator question (triage or plan) may take.
        #[arg(long, default_value_t = 10)]
        orchestrator_timeout_mins: u64,
    },
}

#[derive(Debug, Subcommand)]
enum DataCommand {
    /// Delete the data folder and agent profile logins.
    ///
    /// Prints the path and profile count first. Without `--yes`, deletes nothing.
    Remove {
        /// Actually delete (required).
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum StudioCommand {
    /// List connected Roblox Studio instances.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Custom MCP server command (`--command <program> [args...]`).
        #[arg(long, num_args = 1.., value_name = "PROGRAM")]
        command: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum TaskCommand {
    /// Queue a task and return immediately. Does not start an agent.
    Submit {
        /// The task. Several words are joined. Omit with --stdin to read stdin.
        #[arg(required_unless_present = "stdin", num_args = 1..)]
        prompt: Vec<String>,
        /// Read the task text from stdin.
        #[arg(long)]
        stdin: bool,
    },
    /// List tasks, oldest first.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Dispatch the oldest queued task to one logged-in agent.
    Run {
        /// Agent id.
        agent: AgentId,
        /// Game repo to branch the worktree from.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Folder for worktrees (default: C:\swarm-wt, or /tmp/swarm-wt).
        #[arg(long, value_name = "PATH")]
        worktree_root: Option<PathBuf>,
        /// Give up on the agent after this many minutes.
        #[arg(long, default_value_t = 30)]
        timeout_mins: u64,
    },
    /// Merge a reviewed task: rebase on the target, run the project checks, fast-forward.
    Merge {
        /// Task id, e.g. t7.
        #[arg(value_parser = task::parse_task_id)]
        id: swarm_core::TaskId,
        /// Main checkout of the game repo (must be on the target branch, no tracked changes).
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Branch to merge into.
        #[arg(long, default_value = "main")]
        target: String,
        /// Project profile (TOML) with the checks to run. Without it no checks run.
        #[arg(long, value_name = "PATH")]
        profile: Option<PathBuf>,
        /// Folder the worktrees live in (default: C:\swarm-wt, or /tmp/swarm-wt).
        #[arg(long, value_name = "PATH")]
        worktree_root: Option<PathBuf>,
    },
    /// Cancel a task: a queued one never starts; a running one has its agent killed.
    Cancel {
        /// Task id, e.g. t7.
        #[arg(value_parser = task::parse_task_id)]
        id: swarm_core::TaskId,
    },
    /// Queue a held task again or resubmit a failed top-level task.
    Requeue(recover::AttemptArgs),
    /// Send a held result on to verification and merge.
    Accept {
        /// Task id, e.g. t7.
        #[arg(value_parser = task::parse_task_id)]
        id: swarm_core::TaskId,
    },
    /// Select a verified candidate for the inbox runner to merge.
    Pick {
        /// The held best-of task.
        #[arg(value_parser = task::parse_task_id)]
        id: swarm_core::TaskId,
        /// The candidate task ID shown in the hold reason.
        #[arg(value_parser = task::parse_task_id)]
        candidate: swarm_core::TaskId,
    },
    /// Delete the attempt's worktree and branch and leave the task failed.
    Discard(recover::DiscardArgs),
    /// Serve a task's worktree to the Rojo Studio plugin until Ctrl+C.
    Preview {
        /// Task id, e.g. t7.
        #[arg(value_parser = task::parse_task_id)]
        id: swarm_core::TaskId,
        #[command(flatten)]
        options: preview::PreviewOptions,
    },
    /// Preview conflicts between active task branches and the target.
    Conflicts {
        /// Game repository.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Branch to preview merges into.
        #[arg(long, default_value = "main")]
        target: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Add an agent: claude, codex, antigravity (agy) or cursor.
    Add {
        /// Provider CLI.
        provider: ProviderKind,
        /// Unique id, e.g. claude-1 (letters, digits, '-', '_').
        id: AgentId,
        /// Name shown in the UI.
        #[arg(long)]
        name: Option<String>,
        /// Runs that may share this login at once (1-16).
        #[arg(long, default_value_t = 1)]
        cap: u8,
        /// Model override (default: the account's default model).
        #[arg(long)]
        model: Option<String>,
        /// Make this agent the orchestrator.
        #[arg(long)]
        orchestrator: bool,
    },
    /// List agents.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show per-agent token windows and remaining / budget summary.
    Usage {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set or clear optional token budgets for Codex / Cursor estimates.
    Budget {
        /// Agent id.
        id: AgentId,
        /// Token ceiling for a rolling 5-hour window.
        #[arg(long = "5h", value_name = "TOKENS")]
        tokens_5h: Option<u64>,
        /// Token ceiling for a rolling 7-day window.
        #[arg(long = "7d", value_name = "TOKENS")]
        tokens_7d: Option<u64>,
        /// Clear both budgets.
        #[arg(long)]
        clear: bool,
    },
    /// Sign an agent in, in this terminal.
    Login {
        /// Agent id.
        id: AgentId,
        /// Log in again even if already logged in.
        #[arg(long)]
        force: bool,
        /// Give up after this many minutes.
        #[arg(long, default_value_t = 15)]
        timeout_mins: u64,
    },
    /// Ask each provider CLI whether its agent is logged in.
    Status {
        /// Only this agent.
        id: Option<AgentId>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove an agent and delete its profile folder (and the login inside it).
    Remove {
        /// Agent id.
        id: AgentId,
        /// Keep the profile folder.
        #[arg(long)]
        keep_profile: bool,
        /// Don't ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Make an agent the orchestrator, or clear the role with --none.
    Orchestrator {
        /// Agent id.
        #[arg(required_unless_present = "none", conflicts_with = "none")]
        id: Option<AgentId>,
        /// Clear the orchestrator (no agent has the role).
        #[arg(long)]
        none: bool,
    },
}

pub fn entry() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> anyhow::Result<ExitCode> {
    let resolve_app = || -> anyhow::Result<AppDirs> {
        match &args.data_dir {
            Some(dir) => {
                let dir = std::path::absolute(dir)
                    .with_context(|| format!("invalid data folder {dir:?}"))?;
                Ok(AppDirs::new(dir, &std::env::temp_dir())?)
            }
            None => Ok(AppDirs::from_env()?),
        }
    };
    let open_cli = || -> anyhow::Result<Cli> { Cli::open(resolve_app()?, crate::real_providers()) };
    let mut out = std::io::stdout();
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    };
    match args.command {
        Command::Data(DataCommand::Remove { yes }) => {
            // Do not open/create the database — only inspect and optionally delete.
            let root = match &args.data_dir {
                Some(dir) => std::path::absolute(dir)
                    .with_context(|| format!("invalid data folder {dir:?}"))?,
                None => resolve_app()?.root().to_path_buf(),
            };
            data::remove(&root, yes, &mut out)?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Doctor { repo, json } => {
            let report = runtime()?
                .block_on(async { run_doctor(repo.as_deref(), cancel_on_ctrl_c()).await });
            doctor::print(&report, json, &mut out)?;
            return Ok(if report.git_failed() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            });
        }
        Command::Update { check, force } => {
            let data_root = match &args.data_dir {
                Some(dir) => std::path::absolute(dir)
                    .with_context(|| format!("invalid data folder {dir:?}"))?,
                None => resolve_app()?.root().to_path_buf(),
            };
            return runtime()?.block_on(update_command(check, force, &data_root, &mut out));
        }
        Command::Studio(StudioCommand::List { json, command }) => {
            let launch = studio::resolve_launch(&command)?;
            runtime()?.block_on(studio::list(
                launch,
                json,
                studio::DEFAULT_TIMEOUT,
                &mut out,
            ))?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Watch { interval_ms, once } => {
            watch::run(
                &open_cli()?.store,
                Duration::from_millis(interval_ms),
                once,
                &mut out,
            )?;
        }
        Command::Usage { json, by_tier } => {
            let cli = open_cli()?;
            if by_tier {
                usage::show_by_tier(&cli, json, &mut out)?;
            } else {
                usage::show(&cli, json, &mut out)?;
            }
        }
        Command::Task(command) => {
            let mut cli = open_cli()?;
            return runtime()?.block_on(task_command(&mut cli, command, &mut out));
        }
        Command::Run {
            repo,
            target,
            profile,
            worktree_root,
            timeout_mins,
            orchestrator_timeout_mins,
        } => {
            let mut cli = open_cli()?;
            let repo =
                std::path::absolute(&repo).with_context(|| format!("invalid repo {repo:?}"))?;
            let root = match worktree_root {
                Some(path) => std::path::absolute(&path)
                    .with_context(|| format!("invalid worktree folder {path:?}"))?,
                None => swarm_git::default_root(),
            };
            let opts = run_inbox::RunOptions {
                repo: &repo,
                target: &target,
                profile: profile.as_deref(),
                worktree_root: &root,
                run_timeout: Duration::from_secs(timeout_mins.max(1).saturating_mul(60)),
                orchestrator_timeout: Duration::from_secs(
                    orchestrator_timeout_mins.max(1).saturating_mul(60),
                ),
            };
            runtime()?.block_on(async {
                run_inbox::run(&mut cli, &opts, cancel_on_ctrl_c(), &mut out).await
            })?;
        }
        Command::Agent(command) => {
            let mut cli = open_cli()?;
            match command {
                AgentCommand::Add {
                    provider,
                    id,
                    name,
                    cap,
                    model,
                    orchestrator,
                } => {
                    let opts = agent::AddOptions {
                        id,
                        provider,
                        name,
                        concurrency_cap: cap,
                        model,
                        orchestrator,
                    };
                    agent::add(&mut cli, opts, &mut out)?;
                }
                AgentCommand::List { json } => agent::list(&cli, json, &mut out)?,
                AgentCommand::Usage { json } => agent::usage(&cli, json, &mut out)?,
                AgentCommand::Budget {
                    id,
                    tokens_5h,
                    tokens_7d,
                    clear,
                } => {
                    if clear && (tokens_5h.is_some() || tokens_7d.is_some()) {
                        bail!("pass --clear alone, or --5h/--7d, not both");
                    }
                    agent::budget(
                        &cli,
                        agent::BudgetOptions {
                            id,
                            tokens_5h,
                            tokens_7d,
                            clear,
                        },
                        &mut out,
                    )?;
                }
                AgentCommand::Status { id, json } => {
                    runtime()?.block_on(agent::status(&cli, id.as_ref(), json, &mut out))?;
                }
                AgentCommand::Remove {
                    id,
                    keep_profile,
                    yes,
                } => {
                    if !yes && !keep_profile && !confirm_remove(&cli, &id)? {
                        writeln!(out, "Nothing removed.")?;
                        return Ok(ExitCode::FAILURE);
                    }
                    agent::remove(&cli, &id, keep_profile, &mut out)?;
                }
                AgentCommand::Orchestrator { id, none: _ } => {
                    agent::set_orchestrator(&mut cli, id.as_ref(), &mut out)?;
                }
                AgentCommand::Login {
                    id,
                    force,
                    timeout_mins,
                } => {
                    let timeout = Duration::from_secs(timeout_mins.max(1).saturating_mul(60));
                    return runtime()?.block_on(login_command(&cli, &id, force, timeout));
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn task_command(
    cli: &mut Cli,
    command: TaskCommand,
    out: &mut std::io::Stdout,
) -> anyhow::Result<ExitCode> {
    match command {
        TaskCommand::Submit { prompt, stdin } => {
            let text = if stdin {
                if !prompt.is_empty() {
                    bail!("pass the task as arguments or --stdin, not both");
                }
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                buf
            } else {
                prompt.join(" ")
            };
            task::submit(cli, &text, out)?;
        }
        TaskCommand::List { json } => task::list(cli, json, out)?,
        TaskCommand::Cancel { id } => {
            task::cancel(cli, id, out)?;
        }
        TaskCommand::Requeue(args) => recover::requeue(cli, &args, out).await?,
        TaskCommand::Accept { id } => recover::accept(cli, id, out)?,
        TaskCommand::Pick { id, candidate } => {
            swarm_engine::pick_candidate(&mut cli.store, id, candidate)?;
            writeln!(
                out,
                "{id}: selected {candidate} for the inbox runner to merge."
            )?;
        }
        TaskCommand::Discard(args) => recover::discard(cli, &args, out).await?,
        TaskCommand::Preview { id, options } => {
            preview::run(cli, id, &options, cancel_on_ctrl_c(), out).await?;
        }
        TaskCommand::Conflicts { repo, target, json } => {
            task::conflicts(cli, &repo, &target, json, out).await?;
        }
        TaskCommand::Merge {
            id,
            repo,
            target,
            profile,
            worktree_root,
        } => {
            let repo =
                std::path::absolute(&repo).with_context(|| format!("invalid repo {repo:?}"))?;
            let root = match worktree_root {
                Some(path) => std::path::absolute(&path)
                    .with_context(|| format!("invalid worktree folder {path:?}"))?,
                None => swarm_git::default_root(),
            };
            let opts = task::MergeOptions {
                repo: &repo,
                target: &target,
                profile: profile.as_deref(),
                worktree_root: &root,
            };
            task::merge(cli, id, &opts, out).await?;
        }
        TaskCommand::Run {
            agent,
            repo,
            worktree_root,
            timeout_mins,
        } => {
            let repo =
                std::path::absolute(&repo).with_context(|| format!("invalid repo {repo:?}"))?;
            let root = match worktree_root {
                Some(path) => std::path::absolute(&path)
                    .with_context(|| format!("invalid worktree folder {path:?}"))?,
                None => swarm_git::default_root(),
            };
            let timeout = Duration::from_secs(timeout_mins.max(1).saturating_mul(60));
            task::run_one(cli, &agent, &repo, &root, timeout, out).await?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn update_command(
    check_only: bool,
    force: bool,
    data_root: &std::path::Path,
    out: &mut std::io::Stdout,
) -> anyhow::Result<ExitCode> {
    let current = env!("CARGO_PKG_VERSION");
    let repository = env!("CARGO_PKG_REPOSITORY");
    let Some(update) = swarm_engine::check_for_update(current, repository).await else {
        writeln!(out, "Swarm {current} is up to date.")?;
        return Ok(ExitCode::SUCCESS);
    };
    writeln!(
        out,
        "Update available: {} → {} ({})",
        current, update.version, update.url
    )?;
    if check_only {
        return Ok(ExitCode::SUCCESS);
    }
    if !cfg!(windows) {
        writeln!(
            out,
            "Download and install from the release page (in-app MSI update is Windows-only)."
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    if !force
        && let Some(count) = busy_task_count(data_root)?
        && count > 0
    {
        writeln!(
            out,
            "error: {count} task(s) are running or reviewing — finish or cancel them first, or pass --force"
        )?;
        return Ok(ExitCode::FAILURE);
    }
    let temp_root = std::env::temp_dir();
    match swarm_engine::install_windows_update(&update, repository, &temp_root).await {
        Ok(launched) => {
            writeln!(
                out,
                "Installer launched: {}. Close Swarm if it is still running so the upgrade can finish.",
                launched.msi_path.display()
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            writeln!(out, "error: update failed: {e}")?;
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Count tasks in `running` or `reviewing`. `None` if there is no database yet (nothing busy).
fn busy_task_count(data_root: &std::path::Path) -> anyhow::Result<Option<usize>> {
    use swarm_core::TaskState;
    use swarm_store::{DB_FILE, Store};

    let db = data_root.join(DB_FILE);
    if !db.is_file() {
        return Ok(None);
    }
    let store = Store::open(&db).with_context(|| format!("could not open the database {db:?}"))?;
    let tasks = store.tasks()?;
    let count = tasks
        .iter()
        .filter(|t| matches!(t.state(), TaskState::Running | TaskState::Reviewing))
        .count();
    Ok(Some(count))
}

fn cancel_on_ctrl_c() -> CancellationToken {
    let cancel = CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    cancel
}

fn confirm_remove(cli: &Cli, id: &AgentId) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("removing an agent deletes its profile folder and login; pass --yes to confirm");
    }
    print!(
        "Remove agent {} and delete its profile folder {:?} (the login in it is lost)? [y/N] ",
        id.as_str(),
        cli.app.profile_dir(id)
    );
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

async fn login_command(
    cli: &Cli,
    id: &AgentId,
    force: bool,
    timeout: Duration,
) -> anyhow::Result<ExitCode> {
    let record = cli
        .store
        .agent(id)?
        .with_context(|| format!("no agent named {:?}", id.as_str()))?;
    let provider = cli.provider(record.provider, record.model.as_deref());
    let profile = cli.app.ensure_profile(id, record.provider)?;
    let ctx = AgentContext::resolve(provider.as_ref(), profile)?;
    let name = record.provider.display_name();

    if !force && login::check(provider.as_ref(), &ctx).await? == LoginStatus::LoggedIn {
        println!(
            "{} is already logged in. Use --force to log in again.",
            id.as_str()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("logging in needs an interactive terminal");
    }
    println!(
        "Logging in {} ({name}). Follow the prompts; press {ABORT_HINT} to give up.",
        id.as_str()
    );
    if record.provider == ProviderKind::Antigravity {
        println!("agy has no login command: sign in inside agy, then exit it.");
    }
    if provider.login_isolation() == LoginIsolation::MachineWide {
        println!("Note: {name} keeps its login per OS user, not per agent.");
    }
    println!();

    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let (tx, rx) = mpsc::channel(256);
    let stop = Arc::new(AtomicBool::new(false));
    let raw = RawMode::enable()?;
    let reader = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || read_keys(&tx, &stop))
    };
    let mut stdout = std::io::stdout();
    let result = login::drive(
        provider.as_ref(),
        &ctx,
        (rows, cols),
        rx,
        &mut stdout,
        timeout,
    )
    .await;
    stop.store(true, Ordering::Relaxed);
    let _ = reader.join();
    drop(raw);
    println!();

    let (outcome, status) = result?;
    match outcome.end {
        EndReason::Cancelled => println!("Login stopped."),
        EndReason::TimedOut => println!("Login timed out."),
        EndReason::Exited => {}
    }
    match status {
        LoginStatus::LoggedIn => {
            println!("{} is logged in.", id.as_str());
            Ok(ExitCode::SUCCESS)
        }
        LoginStatus::LoggedOut => {
            println!("{} is not logged in.", id.as_str());
            Ok(ExitCode::FAILURE)
        }
        LoginStatus::Unknown { reason } => {
            println!(
                "Could not tell whether {} is logged in: {reason}",
                id.as_str()
            );
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Forward key presses until `stop` is set or the login has gone.
fn read_keys(tx: &mpsc::Sender<LoginInput>, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        match event::poll(Duration::from_millis(100)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => return,
        }
        let msg = match event::read() {
            Ok(Event::Key(key)) => match map_key(&key) {
                KeyAction::Send(bytes) => LoginInput::Keys(bytes),
                KeyAction::Abort => LoginInput::Abort,
                KeyAction::Ignore => continue,
            },
            Ok(Event::Paste(text)) => LoginInput::Keys(text.into_bytes()),
            Ok(Event::Resize(cols, rows)) => LoginInput::Resize { rows, cols },
            Ok(_) => continue,
            Err(_) => return,
        };
        if tx.blocking_send(msg).is_err() {
            return;
        }
    }
}

/// Raw keyboard mode for the length of a login; restored on drop, also on error.
struct RawMode;

impl RawMode {
    fn enable() -> anyhow::Result<Self> {
        // Any crossterm command turns on escape-sequence output on older Windows consoles.
        crossterm::execute!(std::io::stdout(), crossterm::cursor::Show)?;
        crossterm::terminal::enable_raw_mode()
            .context("could not switch the terminal to raw mode")?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
