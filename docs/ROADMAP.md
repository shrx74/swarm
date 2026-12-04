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
- [ ] M1.15 Prove isolation with two real Claude logins side by side; record in `providers.md`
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
  schema (`$ref` with siblings). Codex read-only on resume is still unverified live.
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
