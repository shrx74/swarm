//! `swarm-cli agent ...`: add, list, check, show usage and remove agents. (`login` needs a terminal; its
//! loop is in [`crate::login`] and its keyboard handling in `main.rs`.)

use std::io::Write;

use anyhow::{Context as _, bail};
use serde_json::json;
use swarm_core::{AgentId, ProviderKind};
use swarm_providers::driver::AgentContext;
use swarm_providers::{LoginIsolation, LoginStatus};
use swarm_store::{AgentRecord, NewAgent};

use crate::Cli;

/// `agent add`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddOptions {
    /// Unique id (also the profile folder name).
    pub id: AgentId,
    /// Which CLI.
    pub provider: ProviderKind,
    /// Display name (default: the id).
    pub name: Option<String>,
    /// Parallel runs on this login.
    pub concurrency_cap: u8,
    /// Model override.
    pub model: Option<String>,
    /// Make it the orchestrator.
    pub orchestrator: bool,
}

/// Add an agent and create its profile folder. The first Claude agent becomes the orchestrator
/// when none is set.
pub fn add(cli: &mut Cli, opts: AddOptions, out: &mut dyn Write) -> anyhow::Result<AgentRecord> {
    let provider = cli.provider(opts.provider, opts.model.as_deref());
    if cli.store.agent(&opts.id)?.is_some() {
        bail!("an agent named {:?} already exists", opts.id.as_str());
    }
    if provider.login_isolation() == LoginIsolation::MachineWide {
        let existing: Vec<String> = cli
            .store
            .agents()?
            .into_iter()
            .filter(|a| a.provider == opts.provider)
            .map(|a| a.id.as_str().to_owned())
            .collect();
        if !existing.is_empty() {
            bail!(
                "{} keeps one login per OS user (outside any profile folder), so a second agent \
                 would share the account of {}; add one agent per provider like this",
                opts.provider.display_name(),
                existing.join(", ")
            );
        }
    }

    let reused = cli.app.profile_dir(&opts.id).exists();
    let profile = cli
        .app
        .ensure_profile(&opts.id, opts.provider)
        .context("could not set up the profile folder")?;
    let mut new = NewAgent::new(opts.id.clone(), opts.provider);
    if let Some(name) = &opts.name {
        new.display_name.clone_from(name);
    }
    new.concurrency_cap = opts.concurrency_cap;
    new.model.clone_from(&opts.model);
    let mut record = match cli.store.add_agent(new) {
        Ok(record) => record,
        Err(e) => {
            if !reused {
                let _ = cli.app.remove_profile(&opts.id);
            }
            return Err(e.into());
        }
    };

    let make_orchestrator = opts.orchestrator
        || (opts.provider == ProviderKind::Claude && cli.store.orchestrator()?.is_none());
    if make_orchestrator {
        cli.store.set_orchestrator(Some(&record.id))?;
        record.is_orchestrator = true;
    }

    writeln!(
        out,
        "Added agent {} ({}).",
        record.id.as_str(),
        opts.provider.display_name()
    )?;
    if reused {
        writeln!(
            out,
            "Reusing the existing profile folder {:?} (any login inside it is kept).",
            profile.dir
        )?;
    } else {
        writeln!(out, "Profile folder: {:?}", profile.dir)?;
    }
    if record.is_orchestrator {
        writeln!(out, "It is the orchestrator.")?;
    }
    if provider.login_isolation() == LoginIsolation::MachineWide {
        writeln!(
            out,
            "Note: {} keeps its login per OS user, not per profile: this agent uses whatever \
             account the CLI is signed in to on this computer.",
            opts.provider.display_name()
        )?;
    }
    writeln!(out, "Next: swarm-cli agent login {}", record.id.as_str())?;
    Ok(record)
}

/// `agent list`.
pub fn list(cli: &Cli, as_json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let agents = cli.store.agents()?;
    if as_json {
        let rows: Vec<_> = agents
            .iter()
            .map(|a| {
                json!({
                    "id": a.id.as_str(),
                    "name": a.display_name,
                    "provider": a.provider.as_str(),
                    "orchestrator": a.is_orchestrator,
                    "concurrency_cap": a.concurrency_cap,
                    "model": a.model,
                    "profile": cli.app.profile_dir(&a.id),
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&rows)?)?;
        return Ok(());
    }
    if agents.is_empty() {
        writeln!(
            out,
            "No agents yet. Add one with: swarm-cli agent add <provider> <id>"
        )?;
        return Ok(());
    }
    let rows: Vec<Vec<String>> = agents
        .iter()
        .map(|a| {
            vec![
                a.id.as_str().to_owned(),
                a.display_name.clone(),
                a.provider.as_str().to_owned(),
                if a.is_orchestrator {
                    "orchestrator"
                } else {
                    "worker"
                }
                .to_owned(),
                a.concurrency_cap.to_string(),
                a.model.clone().unwrap_or_else(|| "(default)".into()),
            ]
        })
        .collect();
    table(
        out,
        &["ID", "NAME", "PROVIDER", "ROLE", "CAP", "MODEL"],
        &rows,
    )
}

/// `agent usage`: same per-agent windowed summary as `swarm-cli usage`.
pub fn usage(cli: &Cli, as_json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    crate::usage::show(cli, as_json, out)
}

/// Options for `agent budget`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetOptions {
    /// Agent id.
    pub id: AgentId,
    /// Set the 5-hour token budget (`None` = leave unchanged).
    pub tokens_5h: Option<u64>,
    /// Set the 7-day token budget (`None` = leave unchanged).
    pub tokens_7d: Option<u64>,
    /// Clear both budgets.
    pub clear: bool,
}

/// `agent budget`: set or clear optional token budgets (Codex / Cursor estimates).
pub fn budget(cli: &Cli, opts: BudgetOptions, out: &mut dyn Write) -> anyhow::Result<()> {
    let record = cli
        .store
        .agent(&opts.id)?
        .with_context(|| format!("no agent named {:?}", opts.id.as_str()))?;
    if opts.clear {
        cli.store.clear_agent_budget(&opts.id)?;
        writeln!(
            out,
            "Cleared token budgets for {} ({}).",
            record.id.as_str(),
            record.provider.as_str()
        )?;
        return Ok(());
    }
    if opts.tokens_5h.is_none() && opts.tokens_7d.is_none() {
        let b = record.budget;
        match (b.tokens_5h, b.tokens_7d) {
            (None, None) => writeln!(out, "{}: no budget set.", record.id.as_str())?,
            (five, seven) => {
                writeln!(
                    out,
                    "{} budgets (estimate): 5h={}  7d={}",
                    record.id.as_str(),
                    five.map(|v| v.to_string())
                        .unwrap_or_else(|| "(unset)".into()),
                    seven
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "(unset)".into()),
                )?;
            }
        }
        return Ok(());
    }
    let updated =
        cli.store
            .set_agent_budget(&opts.id, opts.tokens_5h.map(Some), opts.tokens_7d.map(Some))?;
    writeln!(
        out,
        "Set token budgets for {} (estimate): 5h={}  7d={}",
        record.id.as_str(),
        updated
            .tokens_5h
            .map(|v| v.to_string())
            .unwrap_or_else(|| "(unset)".into()),
        updated
            .tokens_7d
            .map(|v| v.to_string())
            .unwrap_or_else(|| "(unset)".into()),
    )?;
    Ok(())
}

pub(crate) fn dollars(micros: u64) -> String {
    let units = micros / 100 + u64::from(micros % 100 >= 50);
    format!("{}.{:04}", units / 10_000, units % 10_000)
}

/// One agent's login state, as `agent status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    /// The agent.
    pub id: AgentId,
    /// Its provider.
    pub provider: ProviderKind,
    /// The check's answer, or why it could not run.
    pub login: Result<LoginStatus, String>,
}

impl AgentStatus {
    fn label(&self) -> (&'static str, String) {
        match &self.login {
            Ok(LoginStatus::LoggedIn) => ("logged in", String::new()),
            Ok(LoginStatus::LoggedOut) => (
                "logged out",
                format!("run: swarm-cli agent login {}", self.id.as_str()),
            ),
            Ok(LoginStatus::Unknown { reason }) => ("unknown", reason.clone()),
            Err(e) => ("error", e.clone()),
        }
    }
}

/// `agent status`: ask each provider CLI (in parallel) whether the agent's profile is logged in.
pub async fn status(
    cli: &Cli,
    only: Option<&AgentId>,
    as_json: bool,
    out: &mut dyn Write,
) -> anyhow::Result<Vec<AgentStatus>> {
    let agents = match only {
        Some(id) => vec![
            cli.store
                .agent(id)?
                .with_context(|| format!("no agent named {:?}", id.as_str()))?,
        ],
        None => cli.store.agents()?,
    };
    let mut handles = Vec::new();
    for a in &agents {
        let provider = cli.provider(a.provider, a.model.as_deref());
        let profile = cli.app.ensure_profile(&a.id, a.provider);
        let (id, kind) = (a.id.clone(), a.provider);
        handles.push(tokio::spawn(async move {
            let login = async {
                let profile = profile.map_err(|e| e.to_string())?;
                let ctx =
                    AgentContext::resolve(provider.as_ref(), profile).map_err(|e| e.to_string())?;
                crate::login::check(provider.as_ref(), &ctx)
                    .await
                    .map_err(|e| format!("{e:#}"))
            }
            .await;
            AgentStatus {
                id,
                provider: kind,
                login,
            }
        }));
    }
    let mut results = Vec::new();
    for (handle, a) in handles.into_iter().zip(&agents) {
        results.push(handle.await.unwrap_or_else(|e| AgentStatus {
            id: a.id.clone(),
            provider: a.provider,
            login: Err(format!("check failed: {e}")),
        }));
    }

    if as_json {
        let rows: Vec<_> = results
            .iter()
            .map(|s| {
                let (state, detail) = s.label();
                json!({
                    "id": s.id.as_str(),
                    "provider": s.provider.as_str(),
                    "login": state,
                    "detail": detail,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&rows)?)?;
    } else if results.is_empty() {
        writeln!(out, "No agents yet.")?;
    } else {
        let rows: Vec<Vec<String>> = results
            .iter()
            .map(|s| {
                let (state, detail) = s.label();
                vec![
                    s.id.as_str().to_owned(),
                    s.provider.as_str().to_owned(),
                    state.to_owned(),
                    one_line(&detail),
                ]
            })
            .collect();
        table(out, &["ID", "PROVIDER", "LOGIN", "DETAIL"], &rows)?;
    }
    Ok(results)
}

/// `agent orchestrator`: make `id` the orchestrator, or clear the role with `None`.
///
/// Same rules as the app's `SetOrchestrator`: any existing agent may be chosen (login is not
/// checked here). At most one orchestrator, cleared and set in one store transaction.
pub fn set_orchestrator(
    cli: &mut Cli,
    id: Option<&AgentId>,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let previous = cli.store.orchestrator()?.map(|a| a.id);
    if let Some(id) = id
        && cli.store.agent(id)?.is_none()
    {
        bail!("no agent named {:?}", id.as_str());
    }
    cli.store.set_orchestrator(id)?;
    let message = match id {
        Some(id) => format!("set to {}", id.as_str()),
        None => "cleared".to_owned(),
    };
    cli.store
        .add_event("orchestrator", None, id, &message)
        .context("could not write the orchestrator event")?;

    match (previous.as_ref(), id) {
        (Some(prev), Some(next)) if prev == next => {
            writeln!(out, "Orchestrator is already {}.", next.as_str())?;
        }
        (Some(prev), Some(next)) => {
            writeln!(
                out,
                "Orchestrator is now {} (was {}).",
                next.as_str(),
                prev.as_str()
            )?;
        }
        (None, Some(next)) => {
            writeln!(out, "Orchestrator is now {}.", next.as_str())?;
        }
        (Some(prev), None) => {
            writeln!(out, "Cleared the orchestrator (was {}).", prev.as_str())?;
        }
        (None, None) => {
            writeln!(out, "No orchestrator was set.")?;
        }
    }
    Ok(())
}

/// `agent remove`: delete the agent, and its profile folder (with the login inside) unless
/// `keep_profile`.
pub fn remove(
    cli: &Cli,
    id: &AgentId,
    keep_profile: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let record = cli
        .store
        .agent(id)?
        .with_context(|| format!("no agent named {:?}", id.as_str()))?;
    cli.store.remove_agent(id)?;
    writeln!(out, "Removed agent {}.", id.as_str())?;
    if record.is_orchestrator {
        writeln!(
            out,
            "It was the orchestrator; there is none now (add one with --orchestrator)."
        )?;
    }
    let dir = cli.app.profile_dir(id);
    if keep_profile {
        writeln!(out, "Kept its profile folder {dir:?}.")?;
    } else {
        match cli.app.remove_profile(id) {
            Ok(true) => writeln!(
                out,
                "Deleted its profile folder {dir:?} and the login in it."
            )?,
            Ok(false) => {}
            Err(e) => bail!("the agent is removed, but its profile folder was not deleted: {e}"),
        }
    }
    Ok(())
}

fn one_line(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut short: String = flat.chars().take(100).collect();
    if flat.chars().count() > 100 {
        short.push('…');
    }
    short
}

/// Left-aligned columns separated by two spaces.
pub(crate) fn table(
    out: &mut dyn Write,
    header: &[&str],
    rows: &[Vec<String>],
) -> anyhow::Result<()> {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| -> String {
        let mut s = String::new();
        for (i, (cell, w)) in cells.iter().zip(&widths).enumerate() {
            if i > 0 {
                s.push_str("  ");
            }
            s.push_str(cell);
            if i + 1 < widths.len() {
                s.extend(std::iter::repeat_n(
                    ' ',
                    w.saturating_sub(cell.chars().count()),
                ));
            }
        }
        s.trim_end().to_owned()
    };
    writeln!(out, "{}", line(header.to_vec()))?;
    for row in rows {
        writeln!(out, "{}", line(row.iter().map(String::as_str).collect()))?;
    }
    Ok(())
}
