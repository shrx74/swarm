# Status

_Last updated: 2026-12-05_

## Overnight report (2026-12-04)

Merge in this order, retargeting each to `main` after the one below it merges:
#7 (round 5) → #8 (round 6) → #9 (round 7) → #10 (rounds 8–14).
All four passed `cargo fmt`, `cargo clippy -D warnings` (Windows and Linux target) and
`cargo test --workspace` (last: 55 suites, 503 passed, 0 failed). Fake agents only: no live
provider, Rojo or Studio run.

- Nothing needed your decision. Codex hit its usage limit at the very end of round 14 (its
  work was finished; Claude ran the final gate).
- Needs you: M6.6 a first real week on the game. (M1.15 two Claude logins verified 2026-12-04.)
  (M4.3c's live check was done 2026-12-04 and fixed the Codex plan schema.)
- `swarm-cli task preview` refuses to start while an old `.swarm-preview.project.json` is in
  the worktree (e.g. after a crash); delete it by hand.

## Done
- **M0 — workspace skeleton (M0.1–M0.9 all done).** Cargo workspace (edition 2024, resolver 3) with crates `core`,
  `platform`, `git`, `providers`, `locks`, `store`, `engine`, `ui`, `testkit` and apps `swarm`,
  `swarm-cli`. All empty but compiling; `unsafe_code` forbidden; clippy denies
  `unwrap`/`expect`/`panic`/`todo`/indexing outside tests. `fake-agent` binary in `testkit` with
  end-to-end tests. Provider flags recorded in `docs/providers.md`.
- **M1.1–M1.14.** Core types, process runner, launch resolution, profile folders, atomic writes,
  provider trait + driver, Claude / Codex / Cursor / Antigravity adapters, interactive login,
  SQLite store and agents table, `swarm-cli agent add|list|login|status|remove` (also blocks a
  second agy agent). **M1.14** login-status check through each CLI (`claude auth status --json`,
  `codex login status`, `cursor-agent status --format json`, `agy usage --json`), used by
  `agent status` and after login.
- **M2.1** Tasks table and task states (`queued` / `running` / `reviewing` / `merged` / `failed` /
  `held`). Transitions go through the state machine; a refused change is not written.
- **M2.2** `swarm-cli task submit` queues a task and returns without starting an agent. `task list`
  shows the inbox.
- **M2.3** Worktree manager: short path outside the repo, `core.longpaths`, lock while the agent
  runs, unlock, remove with retries, refuse symlinks and junctions.
- **M2.4** `dispatch_one` gives the oldest queued task to one idle agent (prompt on stdin) and
  writes the event log. `swarm-cli task run` is the command. The worktree stays until merge.
- **M2.5** After a successful run, Swarm diffs the worktree: paths outside `owns` (or `.git` /
  lock files) hold the task; otherwise Swarm commits on the task branch. Empty `owns` = simple
  task (anything except never-valid paths).
- **M2.6** Project profile checks library (`ProjectProfile` / `run_checks`); empty checks pass;
  non-zero / timeout / cancel fail the gate. Not wired into dispatch yet (merge does that in M2.7).
- **M2.8** `task cancel`, store cancel flag + `last_output`, dispatch watches cancel and keeps a
  failure tail; timeouts kill the process tree.
- **M2.7** Merge queue (`engine::MergeQueue`): one merge at a time; rebase the task branch onto
  the latest target in its own worktree, run the profile checks there, fast-forward the main
  checkout (must be on the target, no tracked changes). Target moved during checks → rebase and
  re-check (capped, then held). Conflict / dirty main → held; failed checks → failed with output
  kept. After merge the worktree and branch are removed; a failed removal is logged.
- **M2.9** `swarm-cli task merge <id> --repo <path> [--profile <toml>] [--target main]` runs
  the merge queue. End-to-end test with `fake-agent`: two tasks submitted, both run, both pass
  checks and merge in order (the second rebases onto the first), linear history, worktrees and
  branches gone; failing checks leave `main` untouched and keep the output on the task.
- **M2.10 (CLI)** `swarm-cli task requeue`, `task accept`, and `task discard --yes` recover
  held or failed tasks.
- **M3.1** Lock manager: path-glob + named-resource acquire/release with conflict detail.
- **M3.2** `engine::schedule::pick`: pure, in queue order; lock manager decides overlap; a
  blocked task does not block later ones; preferred agent; deterministic agent choice.
- **M3.3** A `Busy` agent under its concurrency cap can take more work (cap per agent = per
  login).
- **M3.5** A run that hits a usage limit marks the agent limited (provider reset time, else
  backoff 1 min doubling to 1 h; migration 6), throws the attempt away (worktree + `swarm/`
  branch) and puts the task back in the queue; a success clears the streak. If cleanup fails
  the task is held. `task run` refuses a limited agent.
- **M3.4** Usage per run in `run_usage` (migration 5), recorded by dispatch from the final
  event; per-agent totals; `swarm-cli agent usage [--json]` (cost labelled as an estimate).
- **M4.3** `swarm_core::Plan` + `plan_json_schema()` + `parse_plan()`: rejects unknown
  fields and reports every problem at once (ids, deps, cycles, paths, empty owns/acceptance,
  identical owns between independent subtasks); at most 64 subtasks.

- **M3.6** `swarm-cli watch [--interval-ms N] [--once]`: tasks grouped by state, agents with
  load and usage, recent events, from one consistent read (`Store::board_snapshot`). Terminal
  control characters in prompts are neutralised.
- **M4.8** Prompt templates (`triage`, `plan`, `worker`, `review`, `retry`) in
  `crates/engine/prompts/`, rendered by `engine::prompts` with strict placeholders, diff budget
  for reviews, and `insta` snapshots.
- **M5.1** `swarm` desktop app: egui window (eframe 0.38) over `engine::service`, a background
  thread that owns the store; the UI only sends commands and drains events. Shows agents, the
  task board and a task box. Not yet checked with a live window in CI.

- **M4.2 / M4.3b** `engine::orchestrator`: `!quick` / `!plan` skip triage; otherwise one call
  answered with exactly `simple` or `multi` (re-asked once). Plans: JSON per
  `plan_json_schema`, validated by `parse_plan`, re-asked once in the same conversation with the
  problems, then `InvalidPlan`. Structured output first, else a JSON final message (Cursor).
  Codex gets a strict schema (`codex::strict_schema`). Not yet called from the task loop (M4.2b).
- **M4.9** `Provider::allows_shell_commands` (false for agy); worker prompts then forbid commands.
- **M6.1** `profiles/roblox.toml`: `selene src`, `stylua --check src`,
  `rojo build default.project.json --output .swarm-check.rbxl` (ignore that file in the game
  repo); guide in `docs/roblox.md`.
- **M5.3 / M5.6** Desktop app: board with six state columns, task details, task input
  (Enter submits, Shift+Enter new line), event log with filters, error banner. The engine thread
  refreshes every second and only sends changed snapshots. No live window checked yet.

- **M6.4** `swarm-cli task conflicts --repo <path> [--target main] [--json]`: previews each
  running/reviewing task branch against the target and against each other with
  `git merge-tree --write-tree` (Git 2.38+; nothing checked out is touched). `ConflictWatch`
  logs `conflict_warning` / `conflict_cleared` once per change.
- **M6.4b** The runner scans active task branch tips in the background every two minutes and
  records warnings and clearances in the event log.

- **M4.2b** Run loop (`engine::runner`, `swarm-cli run --repo <path> [--profile <toml>]`):
  triage → simple tasks straight to a free agent, multi tasks planned into child tasks
  (migration 7: `triage`, `parent_id`, versioned `spec_json`) that start when their dependencies
  merge → runs in parallel under the lock manager, one thread + DB connection each → serial
  merge queue → a planned task closes when all subtasks merge, or is held when one fails.
  Fixed on the way: IMMEDIATE write transactions (two writers got "database is locked") and
  serialised worktree create/remove (git's `.git/config` lock).
- **M4.5** `engine::review`: typed pass/fail review of a diff against the acceptance list,
  re-asked once.
- **M4.5b + M4.6** The run loop verifies every finished run before merge: project checks in the
  task's worktree, then (planned subtasks) the orchestrator's review of `git diff main...branch`.
  A rejected run goes back to the same agent, resuming its session with the check output or the
  review reasons (`max_retries`, default 2; counted from `retry` events, so a restart keeps the
  count), then the task is held. A task keeps its locks until it merges, fails, is held or
  re-queued. Agent output is written to the event log as it arrives.
- **M3.4b** `pick` breaks ties by usage headroom (known beats unknown).
- **M3.4c** `driver::check_headroom` reads Antigravity's tightest quota bucket from
  `agy usage --json` (permille); the runner refreshes it per agent every 10 minutes in the
  background and `pick` prefers the agent with the most left. Other providers report unknown.
- **M4.7** Safety net for simple tasks: a branch that changes a file another running task owns
  is held; more than `simple_file_limit` (20) changed files → the orchestrator reviews it against
  the task text, or it is held when no orchestrator is free.
- **M6.3b** `swarm-cli task preview <id>` serves a task's worktree on a dedicated localhost port.
  It logs start and stop, removes the temporary project on exit, and prints Rojo's recent output
  when Rojo exits unexpectedly. The app button is tracked in M6.3c.
- **M3.7** `crates/engine/tests/parallel.rs`: several tasks on several fake agents, cap 2 on one
  agent, overlapping globs and `studio` serialised, rate-limit failover, cancel stops all runs.
- **M5.4** App run bar (start/stop the runner on its own thread) and a live output panel per
  agent.
- **M5.4b** Runner keepalive: after Start, the runner thread loops `run_until_idle` + ~1 s idle
  poll (cancel-aware) so tasks typed after the inbox empties start without pressing Start again.
  Run bar shows `running — idle, waiting for tasks` / `running — N in flight` (deduped).
  StartRunner login checks run on the runner thread (CheckLogin still blocks the engine thread).
- **M5.5** Diff viewer: `Command::LoadDiff` → `Event::Diff` (`DiffBody::Text` /
  `Unavailable`, capped at 2 MB); board selection / Diff button loads it; virtualised monospace
  panel with coloured lines.
- **M5.2** Agents panel: add / remove / make orchestrator / check login from the app (login
  itself still `swarm-cli agent login <id>`).
- **M4.6c** Checks that fail only after the merge-queue rebase send the task back to its worker
  (resumed session, rebased worktree, capped check output); with no retries left it is held.
- **M4.1** `swarm-cli agent orchestrator <id>` (or `--none`) changes the orchestrator later; the
  CLI and the app use the same store change and both log an `orchestrator` event.
- **M5.2b** The app's login Check runs off the engine thread, so other commands keep working
  while a CLI answers slowly.
- **M6.5** Rate limits: the provider's reset time when it is in the future, otherwise backoff
  1, 2, 4 … 30 min per agent (`RunnerConfig`), reset after a successful run. Each limit and
  each lift is an event. A subtask whose preferred agent is limited may run on another agent.
- **M4.3c** Orchestrator questions run in a disposable detached checkout with read-only
  flags where documented; anything it edits is logged as a warning and thrown away. Live check
  (Claude 2.1.336, Codex 0.174.0): both refused writes and shell writes; Codex rejected the
  plan schema (`$ref` with a sibling `description`), now fixed in `strict_schema`.
- **M1.15** Two real Claude Pro accounts as two Swarm agents: different account per profile,
  machine login untouched, both ran `claude -p` at once with sessions kept in their own profile
  (details in docs/providers.md).
- **M4.3d** Orchestrator checkouts are reused (reset + `git clean` between questions) and
  removed when the runner stops; a crashed run's leftovers are removed on the next start.
- **M6.6 (packaging)** `scripts/package.ps1` (Windows zip) and `scripts/package.sh` (tar.gz)
  build release binaries and bundle them with `profiles/`, the user guide and the README.
- **M6.3c** Preview button in the app: starts/stops `rojo serve` for the selected task on its
  own port; disabled unless the engine says the profile runs Rojo and the task has a worktree.
- **M6.3** `engine::preview`: per-task Rojo port pool and `.swarm-preview.project.json`.
  Swarm's scratch files (`SWARM_SCRATCH_FILES`) are never listed as changes nor committed.
- **Docs** `docs/user-guide.md`: how to use Swarm today.
- **Rounds 15–17 (2026-12-04), branches `feature/round-15/16/17`, fake agents only.**
  - **M7** `swarm-cli doctor` (M7.3); store upgrade test with a backup first (M7.6); first-run
    wizard in the app (M7.4); release workflow with `dist` on version tags: MSI, PowerShell and
    shell installers (M7.1); data folder is now `%LOCALAPPDATA%\Swarm` — an existing
    `Project Swarm` folder is **renamed** on first start (never copied or deleted; if the rename
    fails Swarm keeps using the old folder and says so), Start Menu shortcut (M7.2); uninstall
    keeps data by default — MSI checkbox / `PURGEDATA=1`, and `swarm-cli data remove --yes` for
    non-MSI installs (M7.2b); update check against GitHub Releases (M7.5); **M7.8** one Swarm
    MSI (app + CLI + profiles, per-user flat layout) and in-app / `swarm-cli update` (download,
    SHA-256, msiexec; refuses while tasks run; URL allow-list hardened).
  - **M6.7** log in from the app; stale preview file detected and removed.
  - **M8** `rojo sourcemap` prepare step for `luau-lsp analyze`, Lune spec runner, Jest Lua
    runner, Roblox check docs (M8.1–M8.3, M8.6); pluggable `[verify]` pipeline per task type
    (M8.4); `!bug` test-first mode with base-fail / task-pass proof (M8.5).
  - **M9** effort tier from the single triage call, `!light` / `!heavy`, always-Heavy rules,
    per-provider tier table, Light → Standard → Heavy escalation, tier recorded per run with
    pass rate and tokens by tier (M9.1–M9.6).
  - **M10** usage model per agent, usage dashboard, live map, timeline, `swarm-cli usage`
    (M10.1–M10.5).
  - **M11.1** Studio MCP client (`swarm-studio`) and `swarm-cli studio list`.
  - **M12** typed `run_attempts` history (migration 0010) behind routing by results (M12.3) and
    the timeline; cross-model review by a different provider, falling back to the orchestrator
    with a logged event (M12.1). A planned subtask with no eligible reviewer is held.
  - Gate for round 17: fmt, clippy (Windows + Linux target) clean, 631 passed, 0 failed.

- **M12.2** `!best2`, `!best3`, and `!best4` run verified candidates in separate worktrees.
  Use `!plan` to apply best-of-N to each planned subtask. The orchestrator selects a candidate
  with JSON. For manual selection, set `best_of = false` under `[review.by_type]` or run without
  an orchestrator. The hold lists the candidate IDs. Run `swarm-cli task pick <task> <candidate>`,
  then resume the inbox runner with the same repository and profile if it has stopped.
- **M12.4** Recent task usage reports the latest recorded effort tier.
- **Round 18** merges M8.4/M8.5, M12.2, M7.2b and M7.8; best-of candidates run the verify
  pipeline without its review step (the orchestrator compares them instead). Licence metadata
  removed (personal use). The new MSI has not been built or installed yet: it is built by the
  release workflow on the next tag.
- **M13.1** (game repo) CI runs selene, stylua, `rojo build` and an Open Cloud smoke test on a
  test experience; merged 2026-12-05.

## In progress
- Antigravity allows only one login per Windows user (Credential Manager); Swarm can run one agy agent per machine user.

## Known gaps
- `git` is layer 2 (above `platform`, which it uses for every git command). Crates that are still
  stubs add their real dependencies when they get code.
- **M0.10** everything through M4.3 is on `main`; CI is green on Windows and Ubuntu.
- **M2.10** Desktop app recovery buttons are in progress.
