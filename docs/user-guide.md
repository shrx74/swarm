# Project Swarm — User Guide

Project Swarm turns several AI coding CLI subscriptions into one local team. You submit tasks to an inbox; one **orchestrator** agent triages them and breaks multi-part work into subtasks, **worker** agents run in parallel inside isolated `git` worktrees, a lock manager stops two runs touching the same files or resources, and every finished branch is verified (project checks and, for planned subtasks, an orchestrator review) before a serial merge queue rebases and fast-forwards it into `main`.

This guide covers using Swarm on Windows with a Rojo game repository and any mix of Claude Code, Codex CLI, Cursor Agent, and Antigravity CLI (`agy`).

## Install (Windows)

1. Download the **Swarm** Windows installer (`Swarm-…msi` / `swarm-…-pc-windows-msvc.msi`) from the [GitHub Releases](https://github.com/shrx74/swarm/releases) page.
2. Run the MSI (per-user, no admin). It installs `swarm.exe`, `swarm-cli.exe`, and `profiles\` into the same folder under `%LOCALAPPDATA%\Programs\Swarm` (binaries and `profiles\` sit side by side — no `bin\` subfolder), adds that folder to your user `PATH`, and creates a Start Menu shortcut named **Swarm**.
3. Open **Swarm** from the Start Menu. Data defaults to `%LOCALAPPDATA%\Swarm` (override with `SWARM_HOME` or `--data-dir`).
4. You still need the provider CLIs (Claude Code, Codex, Cursor Agent, and/or `agy`) installed and on `PATH`, plus `git`. For Roblox projects, install the tools listed in the Roblox profile (`selene`, `stylua`, `rojo`).

One MSI ships both the app and the CLI — do not install a separate swarm-cli package. Zip / PowerShell / shell installers also place both binaries in one folder.

**Upgrading from the old v0.1.0 MSIs:** those installs were per-machine (under Program Files) and used separate "swarm" / "swarm-cli" packages. A per-user MSI cannot upgrade a per-machine one — uninstall **swarm** and **swarm-cli** from Settings → Apps first, then run the new Swarm MSI. If you only used a zip/portable layout, just run the new MSI (no uninstall step).

To build a zip yourself from a checkout, run `.\scripts\package.ps1` (or `./scripts/package.sh` on Linux/macOS).

Run `swarm-cli doctor` to check Git (2.38 or newer), the Roblox tools, and the agent CLIs.
Use `--repo <path>` to check Roblox tools from your game checkout so Rokit can find its
`rokit.toml`. Use `--json` for a machine-readable report. Missing tools and warnings appear
in the report. The command exits with code 1 if Git is missing, too old, or fails to run.

## First run

The first time you open the desktop app (`swarm.exe`), or when no agents and no game repository
are configured yet, Swarm shows a 5-step **Setup wizard**:

1. **Check tools** — runs the same tool checks as `swarm-cli doctor` and shows status, detected
   versions, and copyable install hints. Click **Run again** after installing a tool.
2. **Game repo** — enter the path to your game checkout and click **Check** to confirm Git and
   `default.project.json`, then pick a project profile (such as `roblox`) or none.
3. **Add agents** — add one or more agents (provider, id, optional display name, concurrency cap,
   and model override).
4. **Log in** — open each agent's interactive login window (**Log in**) and watch its live login
   status update.
5. **Orchestrator** — pick one logged-in agent as the orchestrator, then click **Finish** to open
   the task board.

Every step can be skipped, and you can reopen the wizard at any time from the **Setup wizard**
button in the top run bar. Your repo, profile, and completion state are saved in `wizard.json`
inside Swarm's data folder.

## 1. Build and run

Build both binaries from the repository root:

```powershell
cargo build --release
```

This produces two executables:

- `target\release\swarm.exe` — the desktop app (`egui`).
- `target\release\swarm-cli.exe` — the headless CLI.

Both share the same SQLite database and profile folders, stored in `%LOCALAPPDATA%\Swarm` by default. You can override that location with `SWARM_HOME` or `--data-dir <PATH>` (accepted by both `swarm` and `swarm-cli`). Do not put the data folder under `%TEMP%`.

```powershell
.\target\release\swarm.exe
.\target\release\swarm-cli.exe --help
```

Everything you can run from the desktop app has a CLI equivalent. Interactive agent login can be started from the app or from `swarm-cli`.

## 2. Add agents and log them in

Each agent is one subscription login for one provider CLI. Swarm creates a separate profile folder at `<data>\profiles\<agent-id>\` and points the CLI at it (`CLAUDE_CONFIG_DIR` for Claude, `CODEX_HOME` for Codex, `USERPROFILE` + `HOME` + `APPDATA` for Cursor). Swarm never stores or reads tokens itself — each CLI keeps its own credentials inside that folder.

Supported provider names: `claude` (or `claude-code`), `codex`, `cursor` (or `cursor-agent`), and `antigravity` (or `agy`).

Add agents from the CLI (or from the **Agents** panel in the desktop app):

```powershell
swarm-cli agent add claude claude-1
swarm-cli agent add codex codex-1 --cap 1
swarm-cli agent add cursor cursor-1 --name "Cursor worker"
swarm-cli agent add antigravity agy-1
```

Optional flags on `agent add`: `--name <NAME>`, `--cap <1-16>` (parallel runs on this login, default `1`; the app slider offers `1-8`), `--model <MODEL>`, and `--orchestrator`.

### Log in from the desktop app

In the **Agents** panel, each logged-out agent has a **Log in** button (logged-in agents show **Log in again**). On Windows the app opens a new console window running `swarm-cli agent login <id>` with the same data folder as the app; when that window closes, Swarm re-checks login status and updates the panel. The button stays disabled while the window is open. The Swarm installer keeps `swarm-cli` next to `swarm.exe`; if it is missing, reinstall with the Swarm MSI (or run `swarm-cli agent login <id>` yourself).

### Log in from the CLI

You can also log each agent in from an interactive terminal (press `Ctrl+]` to abort):

```powershell
swarm-cli agent login claude-1
swarm-cli agent login codex-1
swarm-cli agent login cursor-1
swarm-cli agent login agy-1
```

Useful options and checks:

```powershell
swarm-cli agent login claude-1 --force --timeout-mins 15
swarm-cli agent status
swarm-cli agent list
swarm-cli usage
swarm-cli agent usage
swarm-cli agent remove codex-1 --yes
```

Pass `--keep-profile` to `agent remove` if you want to keep the profile folder and its login on disk.

### Usage and budgets

`swarm-cli usage` (and `swarm-cli agent usage`) prints one block per agent: provider, tokens over the last 5 hours / 24 hours / 7 days, a cost estimate when the CLI reported one, and a remaining line:

- **Antigravity (`agy`):** exact remaining percentages and reset times from the last successful `agy usage --json` snapshot Swarm stored (refreshed while the runner is active).
- **Claude:** `ok`, or `rate-limited, resets in …` from Swarm's recorded rate-limit state.
- **Codex / Cursor:** used vs an optional token budget you set (labelled an **estimate**). With no budget: `no budget set`.

```powershell
swarm-cli usage
swarm-cli usage --json
swarm-cli agent budget codex-1 --5h 200000 --7d 2000000
swarm-cli agent budget codex-1 --clear
```

Run `swarm-cli usage --by-tier` for attempts and reported tokens across all provider roles,
plus the worker pass rate for Light, Standard, and Heavy. Add `--json` for a machine-readable report.
Pass rates use completed worker attempts with a scored outcome. Running, rate-limited, and
cancelled attempts are excluded from the rate. The report starts with attempts recorded after
the run history upgrade.


**Antigravity (`agy`) note:** on Windows, `agy` stores its credentials in Windows Credential Manager (`gemini:antigravity`), not in a folder. That means only one Antigravity account is supported per Windows user, and Swarm refuses to add a second `agy` agent. `agy` also has no login subcommand: `swarm-cli agent login agy-1` launches `agy` interactively — sign in, then exit it.

## 3. Pick the orchestrator

The first `claude` agent you add becomes the orchestrator automatically when none is set. You can choose a different agent when adding it:

```powershell
swarm-cli agent add codex codex-1 --orchestrator
```

To switch the orchestrator later, click **Make orchestrator** on the agent in the app's **Agents** panel, or:

```powershell
swarm-cli agent orchestrator codex-1
```

`swarm-cli agent orchestrator --none` clears the role.

If no logged-in orchestrator is set when you run, every task is treated as simple and any `!plan` task fails.

## 4. Submit tasks

Queue tasks one after another; submission writes to the database and returns immediately without starting an agent.

```powershell
swarm-cli task submit fix the shop buy button alignment
swarm-cli task submit "!quick" rename CoinLabel to GoldLabel in src/client/Hud.luau
swarm-cli task submit "!plan" add a daily reward system with server validation and client UI
```

To read a longer prompt from stdin:

```powershell
Get-Content prompt.txt -Raw | swarm-cli task submit --stdin
```

In the desktop app, type into the **Task** box at the top of the board: `Enter` submits, `Shift+Enter` inserts a new line.

### How triage works

- **Plain text:** the orchestrator makes one short classification call (`simple` or `multi`).
- **`!quick` prefix:** skips triage and runs as `simple`.
- **`!plan` prefix:** skips triage and runs as `multi`.
- **`!light` and `!heavy` prefixes** choose the worker's effort. Combine either with `!quick` or `!plan` in either order, for example `!quick !light fix the label`.

Triage chooses Light, Standard, or Heavy for the worker in the same call. Without triage or an
explicit tier, workers start at Standard. Triage itself uses Light. Planning, review, and every
worker retry use Heavy. Project profiles can also require Heavy for whole words in the task text or for
planned subtasks whose owned paths overlap configured globs. These rules take precedence over
`!light`. The event log records the selected tier and any escalation.

A **simple** task goes straight to one free agent with no plan and no AI review; project checks and the simple-task safety net still run before merge. A **multi** task is planned by the orchestrator into child subtasks — each with owned file globs, dependencies, resources and acceptance criteria — which then run in parallel whenever their dependencies are merged and their locks do not overlap.

## 5. Run the inbox

Before running on a Rojo game repo, install `selene`, `stylua`, and `rojo` on `PATH` and add `.swarm-check.rbxl` to your game repo's `.gitignore` (see [docs/roblox.md](roblox.md)). Make sure your main checkout is on `main` with no tracked changes, and keep `rojo serve` running only in the main checkout.

### From the CLI

```powershell
swarm-cli run --repo C:\path\to\my-game --profile profiles\roblox.toml
```

Other flags on `swarm-cli run`:

- `--target <BRANCH>` — branch to merge into (default `main`).
- `--worktree-root <PATH>` — folder for task worktrees (default `C:\swarm-wt`).
- `--timeout-mins <N>` — per-worker run deadline (default `30`).
- `--orchestrator-timeout-mins <N>` — per-orchestrator question deadline (default `10`).

Planned subtasks use cross-model review by default. Swarm picks an available signed-in agent
from a different provider, preferring the one with the most known quota headroom. If none is
eligible, Swarm logs the reason and uses the configured orchestrator if it is a different
agent from the worker. When no eligible reviewer remains, the subtask is held.

Use the optional profile settings below to change the default and override it for a task type.
Swarm derives the task type from the first two literal path segments of the first owned glob.

```toml
[review]
cross_model = false

[review.by_type]
"src/server" = true
```

Without `--profile`, Swarm merges without running project checks. `swarm-cli run` exits when nothing is queued, running, or waiting to merge; `Ctrl+C` cancels all active runs and kills their process trees.

(For manual single-task dispatch without triage or auto-merge, `swarm-cli task run <agent> --repo <PATH>` dispatches the oldest queued task to that agent.)

### From the desktop app

Fill in the **Run** bar at the top of the window (`repo`, `target`, optional `profile`, optional `worktrees`) and click **Start**. The runner stays alive while started — showing `running — idle, waiting for tasks` when the inbox is empty and `running — N in flight` while work is active — so tasks submitted later start automatically without clicking **Start** again. Click **Stop** to cancel.

### Task states

Every task moves through six states:

| State | Meaning |
|---|---|
| `queued` | Waiting in the inbox (or waiting for dependencies / a free agent / locks). |
| `running` | An agent is working in its worktree, or a planned parent task has subtasks in flight. |
| `reviewing` | Worker finished and Swarm committed its changes; waiting on checks, orchestrator review, or the merge queue. |
| `merged` | Rebased onto `target`, checks passed, fast-forwarded into `target`, worktree and branch removed. |
| `held` | Paused for human review or intervention (or briefly held while a retry is queued); worktree and branch are kept. |
| `failed` | Stopped because of an error, cancellation, failed merge-queue checks, or being discarded; worktree is kept unless discarded. |

### Event log kinds

Every decision and side effect is recorded in the event log:

- `triage` — task classified as `simple` or `multi` (by override or orchestrator).
- `plan` — orchestrator created subtasks for a `multi` task, reopened a held parent, or closed it once all subtasks merged.
- `wait` — a ready task or retry is waiting (lock held, no free agent, or rate-limited agent/orchestrator).
- `dispatch` — task started on an agent.
- `worktree` — worktree created (shows branch and path) or removed after merge or recovery.
- `lock` / `unlock` — `git worktree lock` acquired before a run and released after.
- `text`, `tool`, `warning`, `error` — live agent output, tool calls, stderr/warnings, and errors.
- `usage` — token counts and estimated cost recorded from the run's final event.
- `finished` — agent process ended (success, failed, timed out, cancelled, or rate limited).
- `run_failed` — worker exited non-zero or timed out during `run`; held so the runner can send it back while retries remain.
- `diff` — number of changed paths in the worktree after a run.
- `ownership` — stray files detected outside `owns` (or `.git` / lock files); held and sent back if retries remain.
- `commit` — Swarm committed the worktree changes onto the task branch.
- `review` — verification verdict (project checks and, for subtasks, orchestrator review): approved or rejected for retry.
- `retry` — rejected, failed, timed-out, or stray-edit task sent back to the same agent, resuming its session when recorded (default `2` retries).
- `safety` — simple-task safety net held the task.
- `hold` — task held (`sending it back` when a retry is queued, `no retries left` when retries are exhausted, rebase conflict, dirty main checkout, or a failed/held subtask).
- `merge` — merge queue started, retried after `target` moved, or finished fast-forwarding.
- `rebase` — task branch rebased onto the latest `target`.
- `checks` — project checks passed in the merge queue, or were skipped (`checks already passed`) when `target` did not move since verification.
- `branch` — task branch deleted after merge or cleanup.
- `rate_limit` / `requeue` — agent hit a usage limit (attempt discarded and task returned to `queued`), or you requeued a held/failed task.
- `accept` / `discard` — you accepted a held result for verification and merge, or discarded a held/failed attempt.
- `cancel` — task cancelled before starting or running process tree killed.
- `preview` — `task preview` started or stopped serving a worktree.
- `conflict_warning` / `conflict_cleared` — merge-preview conflict found or cleared by `task conflicts`.

## 6. When a task is held or failed

Check the reason and saved failure output with:

```powershell
swarm-cli task list --json
```

Common reasons:

- **Stray files (`ownership`):** the agent edited a path outside its subtask's `owns` globs, or touched `.git` or a lock file (`Cargo.lock`, `package-lock.json`, etc.). The runner asks the agent to revert those files (up to 2 retries) before leaving the task held.
- **Worker crash or timeout (`run_failed`):** the agent exited non-zero or hit `--timeout-mins`. The runner sends the failure output back to the same agent (up to 2 retries) before leaving the task held; one-shot `task run` moves straight to `failed`.
- **Safety net (`safety`):** a simple task changed a file owned by another running task, or changed more than 20 files and either no orchestrator was free or the orchestrator rejected the diff.
- **Retries used up (`hold`):** project checks, orchestrator review, stray-file cleanup, or worker crashes/timeouts still failed after 2 retries (`no retries left`).
- **Conflicts or dirty main checkout (`hold`):** rebasing onto `main` conflicted, the main checkout was on the wrong branch or had tracked changes, or `main` kept moving past 3 rebases.
- **Checks failed after rebase (`failed`):** project checks failed in the merge queue after rebasing onto a moved `target`; the tail of the check output is saved in `last_output`.
- **Cancelled or discarded (`failed`):** the task was cancelled, or you discarded its attempt.

### Recovering or cancelling a task

For a `held` or `failed` task, you can recover or clean it up from the CLI or with the **Requeue**, **Accept**, and **Discard** buttons in the desktop app (for a planned task with subtasks, act on the subtasks — requeuing or accepting a held subtask puts its held parent back to `running`):

```powershell
swarm-cli task requeue t7 --repo C:\path\to\my-game
swarm-cli task accept t7
swarm-cli task discard t7 --repo C:\path\to\my-game --yes
```

- **Requeue:** removes the worktree and branch and puts a `held` task back in `queued`. Because a `failed` task keeps its record as it ended, requeuing a failed top-level task submits it again as a new task with the same prompt.
- **Accept:** moves a `held` task's result on to verification and merge as it is. The simple-task safety net is skipped for an accepted result, while project checks (and orchestrator review for subtasks) still run.
- **Discard:** removes the worktree and branch and leaves the task `failed`.

Other task actions:

- Cancel a `queued` or `running` task: `swarm-cli task cancel t7`
- Merge a simple task in `reviewing` (for example after `swarm-cli task run`). Use the runner to review and merge planned subtasks.
  ```powershell
  swarm-cli task merge t7 --repo C:\path\to\my-game --profile profiles\roblox.toml
  ```
- Inspect a kept worktree directly under `C:\swarm-wt\<task-id>` (check the `worktree` event for the exact path and branch) with `git status` / `git diff` if you want to look before accepting or discarding.

## 7. Watching progress

### From the CLI

```powershell
swarm-cli watch
swarm-cli watch --interval-ms 500
swarm-cli watch --once
```

`watch` shows agents (load, tokens, estimated cost), tasks grouped by state, and recent events.

To preview merge conflicts between active task branches and `main` (and between active branches) without touching any checkout (requires Git 2.38+):

```powershell
swarm-cli task conflicts --repo C:\path\to\my-game --target main
```

Pass `--json` for machine-readable output.

### From the desktop app

- **Board:** six columns by state (`queued`, `running`, `reviewing`, `held`, `failed`, `merged`). Click a card to open the **Task** detail panel and load its diff.
- **Live Map tab:** visual graph with the orchestrator at the top, worker agents in a row below it, and tasks/planned subtasks stacked under the agent running them (with unassigned queued tasks in their own column). Nodes are coloured by agent or task state with a legend at the top, cyan arrows show `depends_on` relationships between subtasks, and running nodes display shortened lock tags for their `owns` globs and exclusive `resources`. Click a task node to select it in the Task detail, Diff, and Output panels (or click an agent node to jump straight to its live output).
- **Usage tab:** one card per agent (tokens over 5h / 24h / 7d, cost estimate, remaining / budget line, tokens-per-hour chart). Shows a "near limit → routing elsewhere" warning when an agent is rate-limited, Antigravity remaining is under 10%, or a Codex/Cursor budget is at least 90% used. Below the cards, a table lists recent tasks with tokens, cost, and tier (`-` until runs record a tier). Refreshes about every 10 seconds while the tab is open, and again when a run finishes.
- **Timeline tab:** one lane per agent for the last 6 hours. Bars are runs (blue), retries (purple), and rate-limit pauses (orange); idle time is empty space. Hover a bar for the task title and times; click a bar to select that task on the board. Same refresh cadence as Usage.
- **Diff panel:** shows the unified diff of the selected task's branch against the merge target (capped at 2 MB). Click **Diff** on a card or **Refresh** in the panel to reload.
- **Output panel:** per-agent live stream (`text`, `tool`, `warning`, `error`, `rate_limit`), with one tab per agent.
- **Event log:** newest-first log with filters by event kind and by the selected task.

## 8. Preview a task in Studio before it merges

While a task's worktree is still on disk (for example while it is `reviewing` or `held`), you can serve it to a separate Roblox Studio place on its own localhost port (see [docs/roblox.md](roblox.md)):

```powershell
swarm-cli task preview t7
```

Connect the Rojo plugin in a separate Studio place to the printed `localhost` port, then press `Ctrl+C` to stop the server and remove the temporary `.swarm-preview.project.json`. Optional flags:

- `--port <PORT>` — localhost port (defaults to a free port from the preview pool).
- `--project <FILE>` — project file relative to the task worktree (default `default.project.json`).
- `--rojo <PROGRAM>` — Rojo executable name or path (default `rojo`).

## 9. Limits and gotchas

- **Per-account concurrency cap:** default is `1`. Running two tasks at once on the same subscription login shares one usage limit and hits rate limits sooner.
- **Rate limits:** if a worker hits its provider's usage limit, Swarm marks the agent `RateLimited` (using the provider's reset time, or exponential backoff from 1 minute up to 1 hour), discards the attempt's worktree and branch, and re-queues the task for another agent. If the orchestrator hits its limit, triage, planning, and review wait.
- **Antigravity headless mode:** `agy` denies shell commands in headless mode. Swarm instructs `agy` workers not to run commands and runs the project checks itself.
- **Codex sandbox:** Codex runs with `workspace-write`, which cannot write to the main repo's `.git/worktrees/` index, so Codex workers cannot run `git add` or `git commit`. Swarm makes the commit itself.
- **Windows worktrees and antivirus:** worktrees live on a short path (`C:\swarm-wt\<task-id>`). **Never create junctions or symlinks to shared folders between worktrees** — removing a worktree on Windows can follow a junction and delete files in the main repo. Antivirus and search indexers can briefly lock files during cleanup; Swarm retries deletes with backoff and logs any failure.
- **Known current rough edges:**
  - Conflict previews (`task conflicts`) are one-shot rather than running periodically in the background.
  - Project checks that fail only after the merge-queue rebase are not automatically retried (the task ends `failed`).
  - Task previews are CLI-only (`swarm-cli task preview`); an app button is not wired yet.

## Uninstalling

Swarm keeps its SQLite database and agent profile folders (provider logins) in `%LOCALAPPDATA%\Swarm` by default. Uninstalling the app **does not** delete that folder unless you opt in — your agent logins are kept by default.

### Windows MSI

1. Uninstall **Swarm** from Apps & features, or run `msiexec /x path\to\Swarm.msi` with a UI (not quiet).
2. In the full uninstall UI, a dialog appears with an **unchecked** checkbox: *Also delete Swarm's data and agent logins (%LOCALAPPDATA%\Swarm)*. Leave it unchecked to keep data; check it only if you want to erase logins on this PC.
3. If that checkbox does not appear (for example a reduced-UI or quiet uninstall), data is kept. Delete it beforehand with `swarm-cli data remove --yes` if you want a clean wipe, or pass the public property `PURGEDATA=1` on a quiet uninstall:

```powershell
msiexec /x path\to\Swarm.msi /qn PURGEDATA=1
```

The MSI only ever targets `%LOCALAPPDATA%\Swarm` — never the legacy `Project Swarm` folder. Upgrading with a newer Swarm MSI keeps your data. If deletion fails, uninstall still completes.

### Zip / PowerShell / shell installs

There is no MSI dialog. After removing the program files, delete data only when you mean to:

```powershell
swarm-cli data remove
swarm-cli data remove --yes
```

Without `--yes`, the command prints the data folder path and the number of agent profiles and deletes nothing. With `--yes`, it deletes that folder. It refuses paths that are not a Swarm data folder (no `swarm.db` and no agent profiles), refuses the drive root and your user home, and never follows junctions or symlinks. Use `--data-dir` or `SWARM_HOME` if your data lives somewhere other than the default.

## Updates

- The desktop app checks GitHub Releases for this repository and shows a "new version available" banner when a newer stable release exists.
- On Windows, click **Update now** in the banner: Swarm downloads the release MSI and its `.sha256`, verifies the hash, launches the installer, and asks you to close the app so files can be replaced. The button is disabled while any task is running or reviewing (hover text explains why) and while a download is already in progress. Any failure (missing asset, hash mismatch, download error) is shown in the app and nothing is installed.
- From a terminal: `swarm-cli update` does the same download / verify / install flow, and refuses if tasks are running or reviewing (pass `--force` to override). `swarm-cli update --check` only reports whether a newer release exists.
- On non-Windows, use **Open release page** (or open the URL `swarm-cli update` prints) and install manually.
- Update checks are best-effort: a failed check is silent in the UI; a failed install is not.
