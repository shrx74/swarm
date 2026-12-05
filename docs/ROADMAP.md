# Roadmap

Rebuilt 2026-12-04 from `docs/STATUS.md` and the milestones in `CLAUDE.md` (the previous copy was
deleted). One item per branch: `feature/<item-id>-short-name`. Status lives in `docs/STATUS.md`;
add newly found work here instead of growing the current change.

Legend: [x] done · [ ] open

## M0 — Workspace skeleton ✅
- [x] M0.1–M0.9: Cargo workspace (edition 2024, resolver 3), all crates and apps compiling,
  `unsafe_code` forbidden, clippy denies `unwrap`/`expect`/`panic`/`todo`/indexing outside tests,
  layering test, `fake-agent` binary with end-to-end tests, provider flags in `docs/providers.md`,
  CI workflow.
- [x] M0.10 Land the stacked branches on `main` and get CI green on GitHub (PR #4, Windows +
  Ubuntu).

## M1 — Providers and logins (in progress)
- [x] M1.1 Core types (Agent, Provider kind, ids, errors)
- [x] M1.2 Process runner (deadline, capped output, process-tree kill)
- [x] M1.3 Launch resolution (npm `.cmd` shims → `node <script>`, Cursor versions folder)
- [x] M1.4 Profile folders (per-agent, never under `%TEMP%`, deletion never follows links)
- [x] M1.5 Atomic file writes (Windows rename retries)
- [x] M1.6 Provider trait + driver
- [x] M1.7 Claude Code adapter
- [x] M1.8 Codex adapter
- [x] M1.9 Cursor Agent adapter (`USERPROFILE` + `HOME` + `APPDATA` isolation)
- [x] M1.10 Antigravity (`agy`) adapter (one account per OS user)
- [x] M1.11 Interactive login in a pseudo-terminal (ConPTY)
- [x] M1.12 SQLite store, migrations, agents table
- [x] M1.13 `swarm-cli agent add | list | login | status | remove` (`--data-dir`, `--json`; login
  in a raw-mode terminal, Ctrl+] aborts; remove asks or needs `--yes`)
- [x] M1.14 Login-status check for every provider through its own CLI (`claude auth status`,
  `codex login status`, `cursor-agent status`, `agy usage --json`)
- [x] M1.15 Prove isolation with two real Claude logins side by side; record in `providers.md`
- [x] M1.16 Block a second `agy` agent on the same OS user with a clear message (done in M1.13)

## M2 — One task end to end
- [x] M2.1 Tasks table + task states (queued / running / reviewing / merged / failed / held)
- [x] M2.2 `swarm-cli task submit` — returns instantly; inbox you can spam
- [x] M2.3 Worktree manager: create on a short path outside the repo, `core.longpaths`, lock while
  running, unlock + remove after, retry deletes on Windows file locks, never junctions
- [x] M2.4 Dispatch one task to one idle agent; prompt on stdin; stream events to the event log
- [x] M2.5 Ownership check on the real diff (stray files → hold the task); Swarm makes the commit
- [x] M2.6 Project checks from the profile (exit code gate)
- [x] M2.7 Merge queue: one merge at a time, rebase on latest `main`, re-run checks if `main` moved
- [x] M2.8 Deadlines and cancel (kill the whole tree), failure output kept on the task
- [x] M2.9 End-to-end test with `fake-agent`: submit → run → check → merge
- [x] M2.10 Recover held/failed tasks: `task requeue <id>` (back to the queue, worktree and branch
  discarded; a failed task is submitted again), `task accept <id>` (a held result goes on to
  verification and merge), `task discard <id> --yes` (remove worktree and branch, keep the
  record); the same Requeue / Accept / Discard buttons in the app

## M3 — Parallel
- [x] M3.1 Lock manager: path globs + named resources (e.g. `studio`)
- [x] M3.2 Scheduler: idle agent + ready task + no lock overlap (pure `engine::schedule::pick`; not
  wired into a run loop yet)
- [x] M3.3 Per-account concurrency cap (default 1): `pick` also gives work to a `Busy` agent
  still under its cap. One agent = one profile = one login, so the agent's cap is the account's.
- [x] M3.4 Record usage/cost per run (`run_usage` table, `swarm-cli agent usage`)
- [x] M3.4b Prefer the agent with the most headroom in `pick` (`AgentSlot.headroom`, permille;
  known beats unknown; tie-break after running count)
- [x] M3.4c Read headroom from `agy usage --json`. Other providers report unknown quota.
  The runner reads it in the background every 10 minutes per agent (`HEADROOM_REFRESH`).
- [x] M3.5 Rate-limit detection → `RateLimited(until)` → re-queue on another agent (attempt is
  discarded; resuming it on the same agent after reset is M6.5 / M4.6)
- [x] M3.6 `swarm-cli watch`: live board of all tasks and agents (`--once` for plain output)
- [x] M3.7 End-to-end test: several tasks on several fake agents at once, no overlap

## M4 — Orchestrator
- [x] M4.1 Pick the orchestrator agent (setting, default a Claude): first Claude becomes it,
  `agent add --orchestrator`, `agent orchestrator <id> | --none`, and the app's agents panel
- [x] M4.2 Cheap triage: one-word `simple | multi`; `!quick` / `!plan` overrides
- [x] M4.3 Plan type, JSON schema (`schemars`) and validation (`swarm_core::parse_plan`)
- [x] M4.3b Structured-output call per provider + re-ask once on invalid. Check the generated
  schema against each CLI's rules (Codex `--output-schema` strict mode wants every property
  required and `additionalProperties: false`; optional fields may need `null` unions).
- [x] M4.4 Dependencies: shared contract subtask first, others wait for its merge (runner test
  `a_planned_task_runs_its_subtasks_in_dependency_order_then_closes`)
- [x] M4.5 Review step for planned tasks: diff vs acceptance list
- [x] M4.5b Wire the review into the run loop: planned subtasks are reviewed before they merge
- [x] M5.2b Login check off the engine thread (StartRunner login checks moved to the runner
  thread in M5.4b; `CheckLogin` spawns on the engine tokio runtime and reports via
  `LoginStatus`, with per-agent dedupe and cancel on shutdown)
- [x] M4.6 Retry loop that resumes the worker's session with the failure output; cap, then escalate
- [x] M4.6b Retry a worker run that itself failed (error exit, timeout) with its output, and one
  that changed files it does not own ("revert X"); the merge skips the checks when `main` did not
  move since verification
- [x] M4.6c Checks that fail only after the merge-queue rebase go back to the worker (same retry
  budget); with no retries left the task is held, not failed
- [x] M4.9 agy adapter runs with `--mode accept-edits` (default mode denies even reads) and the
  agy worker prompt forbids shell commands: a denied command ends the turn
- [x] M4.3c Read-only planning. Each triage/plan/review runs in a disposable detached checkout of
  the target (edits are logged and thrown away); Claude gets `dontAsk` + Read/Glob/Grep, Codex
  `--sandbox read-only`. Verified live 2026-12-04; the live run found and fixed the Codex strict
  schema (`$ref` with siblings). Codex read-only on resume verified live too.
- [x] M4.3d Reuse orchestrator checkouts (a small pool, reset and cleaned between questions;
  removed when the runner stops; leftovers of a crashed Swarm process removed on next start)
- [x] M4.2b Wire triage + plan into the task loop (submit → triage → dispatch or plan)
- [x] M4.7 Safety net for "simple" tasks that touch too many files or locked files (files another
  running task owns → held; more than `simple_file_limit` (20) → orchestrator review, else held)
- [x] M4.8 Prompt templates in `crates/engine/prompts/` with snapshot tests

## M5 — Desktop app (egui)
- [x] M5.1 App shell, engine runs off the UI thread (`engine::service` + channels)
- [x] M5.2 Agents panel: add, log in, status, usage, choose orchestrator
- [x] M5.3 Task input + board
- [x] M5.4 Live output per agent (run bar: start/stop the runner; output panel per agent; agent
  events are written as they arrive)
- [x] M5.4b Keep the runner alive while the app is open: it stops when the inbox is empty, so
  tasks typed after that wait for the next Start
- [x] M5.5 Diff viewer
- [x] M5.6 Event log (every dispatch, lock, merge, retry)

## M6 — Roblox and polish
- [x] M6.1 Roblox profile: `selene`, `stylua --check`, `rojo build`
- [x] M6.2 `studio` resource lock (one agent drives Studio via MCP at a time): plan `resources`
  go through the lock manager (parallel test `planned_tasks_serialize_overlapping_paths_and_shared_studio`)
- [x] M6.3 Optional per-task Rojo preview port
- [x] M6.3b Start/stop `rojo serve` for a task's preview port (CLI; app button left as M6.3c)
- [x] M6.3c App button to start/stop a task's preview (engine reports whether the profile runs
  Rojo; previews stop when the task leaves running/reviewing/held, the runner stops or the app
  exits)
- [x] T.1 Flaky test: `preview::tests::release_frees_port_for_reuse` probes an OS-picked port
  that another socket can take between release and reuse (failed once in many full runs)
- [x] M6.4 Early conflict warnings with `git merge-tree --write-tree` between running branches
- [x] M6.4b Run the conflict scan periodically while tasks run and show warnings on the board
- [x] M6.5 Rate-limit failover polish: provider reset time when in the future, otherwise backoff
  1, 2, 4 … 30 min (reset after a good run); `rate_limit_over` event when it lifts; a subtask
  whose preferred agent is limited may go to another agent
- [ ] M6.6 Packaging and first real week of use on the game; collect pain points here. Done:
  `scripts/package.ps1` / `package.sh` build a release zip/tar.gz and a root README. Left: the
  real week of use

---

# Next: features (added 2026-12-04)

Suggested order: merge the open PRs (#7 → #8 → #9 → #10), **M6.6 real week first**, then M7 →
M8 → M9 → M10, then M11–M13 in whatever order the real week shows matters. Re-order freely after
M6.6. Provider and tool flags below are unverified until checked with `--help` and recorded in
`docs/providers.md`.

## M6.7 — Known small fixes
- [x] M6.7.1 Log in from the app (today only `swarm-cli agent login`): open the provider's login
  in a terminal window from the agents panel and re-check status when it closes
- [x] M6.7.2 Stale preview file: detect a leftover `.swarm-preview.project.json` from a crashed
  run and remove it (or offer to) instead of refusing to start

## M7 — Installer and first-run setup
- [x] M7.1 Release build in CI on tag: Windows installer (MSI and/or a one-line PowerShell
  install) published to GitHub Releases; evaluate `dist` (formerly cargo-dist) first
- [x] M7.2 Install layout: Start Menu shortcut for `swarm`, `swarm-cli` on PATH, data in
  `%LOCALAPPDATA%\Swarm`, profiles shipped alongside; uninstall asks before deleting data and
  agent profiles
- [x] M7.3 `swarm-cli doctor`: Git (2.38+ for `merge-tree`), Rojo, selene, stylua, and each agent
  CLI (claude, codex, cursor-agent, agy) — found / version / missing, with where to get it;
  `--json` for the app
- [x] M7.4 First-run wizard in the app: run doctor, pick the game repo and profile, add agents,
  log in, choose the orchestrator
- [x] M7.5 Update check: "new version available" in the app; self-update if the installer tool
  supports it
- [x] M7.6 Upgrade safety: store migrations run on start with a backup of the database first;
  test upgrading from the previous release
- [ ] M7.7 (optional) Code signing so Windows SmartScreen stops warning
- [x] M7.8 One installer (app + CLI in one folder) and in-app update: one Windows MSI named
  Swarm installs `swarm.exe` + `swarm-cli.exe` + `profiles\` per-user; **Update now** /
  `swarm-cli update` download, SHA-256-verify, and launch the MSI
- [ ] M7.9 First-run wizard: one-click "Set up from open Studio place" (detect the place open
  in Studio, create or pick the Rojo repo and profile from it)
- [ ] M7.10 Verify the MSI on a real machine: v0.1.0 zip → v0.2.0 MSI, then "Update now" to the
  next release; uninstall with and without the delete-data box

## M8 — Stronger verification
- [x] M8.1 `luau-lsp analyze` as a profile check, with `rojo sourcemap` generated first (scratch
  file, never committed)
- [x] M8.2 Lune runner for pure-logic tests (`*.spec.luau` under a configured folder)
- [x] M8.3 Jest Lua tests through a CLI runner (Studio backend first; Open Cloud later in M13)
- [x] M8.4 Pluggable verify pipeline: ordered steps per task type (fast checks → Lune → Jest →
  review), configured in the profile
- [x] M8.5 Test-first mode for bugs (`!bug`): worker writes a failing test, then the fix; verify
  proves the test now passes
- [x] M8.6 Update `docs/roblox.md` and the Roblox profile with the new checks

## M9 — Auto effort mode
- [x] M9.1 Tiers Light / Standard / Heavy; triage returns `simple|multi` plus a tier in the same
  single call
- [x] M9.2 Overrides `!light` / `!heavy` (combine with `!quick` / `!plan`)
- [x] M9.3 Always-Heavy rules: planning, review, retries, and tasks touching DataStores,
  purchases or RemoteEvents (path globs + keywords in the profile)
- [x] M9.4 Per-provider tier table (model + effort flags) as data, verified in `providers.md`
- [x] M9.5 Escalate on failure: a failed Light run retries at Standard, then Heavy
- [x] M9.6 Record tier per run; show pass rate and tokens by tier; suggest default changes

## M10 — Dashboards
- [x] M10.1 Usage model per agent: tokens per window; exact remaining for agy; status + reset
  countdown from Claude's rate-limit events; Codex / Cursor as "used vs your budget" (budget
  set per agent, clearly labelled an estimate)
- [x] M10.2 Usage dashboard in the app: card per agent, tokens over time, cost per task and tier,
  "near limit → routing elsewhere" warnings
- [x] M10.3 Live map: orchestrator → agents → tasks, coloured by state, dependency arrows, lock
  tags; click a node for output / diff
- [x] M10.4 Timeline: one lane per agent, task bars over time, idle gaps, rate-limit pauses,
  retries
- [x] M10.5 `swarm-cli usage` text summary for the terminal

## M11 — Studio superpowers
- [x] M11.1 Studio MCP client in the engine (connect, list Studio instances, target by id)
- [ ] M11.2 Playtest verify step: start play, run a scripted input sequence, screenshot, read
  console output, stop; attach screenshot + errors to the task and the review
- [ ] M11.3 Studio pool: replace the single `studio` lock with N instances (default 2), each
  bound to a task's preview port
- [ ] M11.4 Saved playtest scripts as gameplay regression tests, replayed after merges

## M12 — Quality multipliers
- [x] M12.1 Cross-model review: a different provider than the worker reviews the diff
  (configurable per task type)
- [x] M12.2 `!best3` best-of-N: same task on N agents in separate worktrees; only candidates that
  pass verify compete; orchestrator or user picks; losers discarded
- [x] M12.3 Routing by results: prefer the agent with the best check pass rate for that task type
- [ ] M12.4 Follow-ups found in rounds 15–17 (added 2026-12-04):
  effort tier in `recent_task_usage` is implemented (M12.2); the uninstall data prompt is M7.2b
  and self-update is M7.8; timing flakes under load:
  `orchestrator_worktree_*` runner tests, `checks::cancels_a_running_check_and_keeps_its_output`
  and `preview::serves_a_custom_project_and_cleans_up_when_cancelled` (fixed start-up timeouts on
  slow CI runners); Linux `checks::tests::failing_prepare_fails_check_and_skips_main_command`
  hit ETXTBSY ("Text file busy") spawning a freshly written fake check while other tests fork;
  the preview test also saw "no free preview port" on CI (round 18)

## M13 — Cloud CI and assets (experimental)
- [x] M13.1 Open Cloud Luau Execution tests in GitHub Actions for the game repo (test place, API
  key with the right scope; verify results by re-reading — a missing scope can report success)
- [ ] M13.2 Turn on "Require status checks" in the game repo's ruleset once M13.1 is green
  (note: rulesets / required checks on a private repo need GitHub Pro — the user's call)
- [ ] M13.3 Asphalt for assets: assets referenced by name from generated Luau, lockfile in Git
- [ ] M13.4 Asset agent: Blender MCP and Studio mesh/material generation as a separate agent
  role working on models while code agents work on scripts
