# Project Swarm — agent guide

These rules apply to every change unless the person explicitly overrides one for a specific task.
`AGENTS.md` is a copy of this file for Codex, Gemini and Cursor; keep the two in sync.

## What we are building

Project Swarm is a native Windows-first desktop app (also Mac/Linux) that turns several AI coding
subscriptions into one team. The user talks to one **orchestrator** agent; it plans, hands work to
**worker** agents that run at the same time, guarantees they never touch the same files, and checks
the result before it lands.

Primary use: Roblox game development with Rojo (code lives in files, synced into Studio).
The engine must stay project-agnostic; Roblox support is a profile, not hard-coded.

### Core features (v1)

1. **Agent objects.** The user adds agents from the UI: pick a provider (Claude Code, Codex CLI,
   Antigravity CLI, Cursor Agent CLI), give it a name, then press *Log in*. Each agent gets its own
   profile folder so two accounts of the same provider (e.g. two Claude accounts) never share a
   login. Swarm never stores tokens itself — the provider's CLI keeps its own credentials inside
   that profile folder.
2. **Choose the orchestrator.** Any logged-in agent can be marked orchestrator (default: a Claude).
   Everyone else is a worker. The orchestrator may also take work itself when it is free.
3. **Task inbox you can spam.** The user types tasks one after another ("fix the button",
   "fix the models", ...). Each is accepted instantly and never blocks the input box.
4. **Triage.** For each task the orchestrator decides:
   - **Simple** → dispatch straight to one free agent with a cleaned-up prompt. No plan, no AI
     review; automatic project checks still run before merge.
   - **Multi-part** → produce a structured plan of subtasks (see *Plan format*), each with the
     files it owns, its dependencies and its acceptance checks, then dispatch them in parallel.
     Planning costs extra time and is worth it here.
   Triage must be cheap: a one-word classification call (`simple` | `multi`), never a full plan.
   **User overrides skip triage:** a task starting with `!quick` is always simple; `!plan` is always
   multi. **Safety net:** if a "simple" task's diff touches more files than a configurable limit,
   or touches files locked by another running task, hold it for orchestrator review instead of
   merging, and show why in the event log.
5. **No overlap, enforced by code.** A lock manager refuses to start a subtask whose owned paths
   (globs) or resources intersect anything running. The orchestrator's plan is a request; the lock
   manager is the authority.
6. **Isolation.** Each running subtask gets its own `git worktree` and branch. Workers never merge.
7. **Verify, then merge.** When a worker finishes: run the project's checks, have the orchestrator
   review the diff against the subtask's acceptance criteria, then merge through a single serial
   merge queue. Failed review → send back to the same worker with feedback (max retries
   configurable), or escalate to the user.
8. **Live view.** Board of tasks (queued / running / reviewing / merged / failed), per-agent live
   output, diffs, and a log of every orchestrator decision.

### Non-goals for v1
Cloud hosting, multi-user teams, calling model APIs directly with API keys (we drive the
subscription CLIs), editing Roblox places directly (Rojo files only; Studio is a lockable resource).

## Tech stack

| Area | Choice |
|---|---|
| Language | Rust (stable, edition 2024), 100% safe Rust |
| GUI | `egui` / `eframe` — thin client over the engine |
| Async runtime | `tokio` |
| Agent processes | `tokio::process` for headless runs; `portable-pty` only for interactive login |
| Serialization | `serde`, `serde_json`; `schemars` for the plan/JSON schemas |
| Persistence | SQLite via `rusqlite` (tasks, agents, events); versioned migrations |
| Errors | `thiserror` in libraries, `anyhow` only in `apps/` |
| Logging | `tracing` + `tracing-subscriber` (file + in-app panel) |
| Globs / paths | `globset`, `dunce` (clean Windows paths) |
| Git | shell out to the `git` CLI (worktrees, merges) through `platform::process` |
| CLI app | `clap` |
| Tests | `cargo test`, `insta` snapshots for prompts/plans, fake-agent binary for end-to-end |

## Workspace map

```
Project Swarm/
  Cargo.toml                 # workspace
  apps/
    swarm/                   # desktop app (egui) — L5
    swarm-cli/               # headless CLI: add agent, submit task, watch — L5
  crates/
    core/          L0  ids, domain types (Agent, Task, Subtask, Plan, Lock), error types
    platform/      L1  process runner, profile dirs, atomic file writes, Windows job objects
    git/           L2  worktree create/remove, branch, diff, merge, conflict detection
    providers/     L2  one adapter per CLI (claude, codex, gemini, cursor) behind a trait
    locks/         L2  path-glob + resource lock manager
    store/         L2  SQLite persistence + migrations
    engine/        L3  scheduler, triage, planner, dispatcher, reviewer, merge queue, event bus
    ui/            L4  egui views; the only crate allowed to depend on egui/eframe
    testkit/           fake agent binary, temp repos, fixtures
  profiles/
    roblox.toml              # checks + rules for Rojo projects
  docs/
    ROADMAP.md  STATUS.md  pitfalls.md  providers.md
```

**Layers:** a crate may depend only on lower layers. `ui` never talks to processes, git or SQLite
directly — it sends commands to `engine` and renders events. Everything the GUI can do, the CLI can
do (headless first).

## Key designs

### Provider adapters
`trait Provider` with: `login_command(profile)`, `is_logged_in(profile)`,
`run(task_prompt, worktree, profile) -> stream of AgentEvent`, `resume(session_id, prompt)`,
`detect_rate_limit(event)`, `usage(result) -> Option<Usage>`.
`docs/providers.md` is the source of truth for flags; every row there carries the CLI version and
date it was verified. Re-verify when a CLI updates — these tools change monthly.

Baseline invocations (researched 2026-12-04; confirm against `docs/providers.md`):
- **Claude Code:** `claude -p --output-format stream-json --verbose --permission-mode acceptEdits
  --permission-prompts none --allowedTools "<list>"`, profile via `CLAUDE_CONFIG_DIR`.
  Since v2.1.302 `-p` starts in Manual mode, so without a permission mode/allow list edits are
  silently denied. **Never `--bare`** (it ignores the subscription login). Plans use
  `--output-format json --json-schema` → read `structured_output` and treat a missing field as
  failure. Rate limits arrive as `system/api_retry` events with `error: "rate_limit"`; the final
  `result` carries a client-side cost estimate. Retries reuse the session with `--resume <id>`.
- **Codex CLI:** `codex exec --json --sandbox workspace-write -C <worktree> -` (prompt on stdin),
  profile via `CODEX_HOME` (not under `%TEMP%`). Plans use `--output-schema <file>`. `--full-auto`
  is gone. JSONL events include `turn.completed`, `turn.failed`, `error`. Retries: `codex exec resume`.
- **Antigravity CLI (`agy`) — Google provider.** Gemini CLI stopped serving Google AI Pro/Ultra
  and free accounts on 2026-06-18; it only works with paid API keys (a non-goal), so the Google
  agent uses `agy`. Headless: `agy --input-format stream-json --output-format stream-json
  --mode accept-edits --print-timeout <n>s` with the prompt on stdin as one
  `{"event":"user","message":{"role":"user","content":"..."}}` line (no BOM). `-p` takes the
  prompt only as its argument (`-p -` sends a literal "-"). Plans: `--json-schema <file>` →
  `result.structured_output`; resume: `--conversation <id>`. Headless mode denies shell commands
  and still reports `SUCCESS` with exit 0 (empty `response`, `denied_actions`, note on stderr), so
  check `status`, `response` and `denied_actions`, never only the exit code; capture stderr;
  enforce a deadline (some versions reportedly hang when stdout is not a TTY). Login check:
  `agy usage --json` (also gives quota headroom); no login subcommand — run `agy` once to sign
  in. **One account per OS user:** on Windows the login is in Credential Manager
  (`gemini:antigravity`), which no folder override isolates (verified 2026-12-04). A per-profile
  `USERPROFILE`/`HOME` only moves conversations and state.
- **Cursor Agent CLI:** `cursor-agent -p --force --trust --output-format stream-json
  --workspace <worktree>` (binary also named `agent`), profile via `USERPROFILE` + `HOME` +
  `APPDATA` override (the login lives under `%APPDATA%`; without it a profile still sees the
  machine's own login — verified 2026-12-04). The Windows launcher (`agent.cmd`/`.ps1`) runs
  PowerShell 5.1, which strips `"` from arguments and does not pass stdin on — invoke the CLI's
  `node` entry directly and send the prompt on stdin. On Windows it has been seen
  importing Claude Code hooks from `~/.claude/settings.json`; give it a clean profile. A Cursor team
  admin can disable headless mode — surface that error clearly.

**All providers:** deliver prompts via stdin or a temp file, never as one giant argv string
(Windows command lines cap at ~32K chars and quoting breaks). Resolve npm `.cmd` shims explicitly.
Adapters parse structured output only — never scrape free text when a JSON mode exists.

### Accounts, limits and usage
- **Per-account concurrency cap** (default 1, configurable): two Swarm runs on one login share one
  usage limit, so more parallel runs on the same account just hit the cap sooner.
- Record usage/cost from every result into the store and show it per agent; pick the agent with
  the most headroom when several are idle.
- `RateLimited(until)`: parse reset time when the provider gives one, otherwise back off
  exponentially; re-queue the subtask to another agent.
- As of 2026-12-04, `claude -p` signed in with a Claude plan draws from normal plan limits
  (Anthropic paused its separate Agent-SDK credit pool). Re-check this in `docs/providers.md` —
  it has changed several times in 2026.

### Agent states
`LoggedOut → Idle → Busy(subtask) → Idle`, plus `RateLimited(until)` and `Error`. The scheduler
only assigns to `Idle` agents. Rate-limit detection moves an agent to `RateLimited` and re-queues
its subtask for another agent.

### Plan format (orchestrator output)
The orchestrator must answer with JSON validated against a `schemars` schema:
```json
{
  "kind": "simple | multi",
  "subtasks": [{
    "id": "s1",
    "title": "Shop server validation",
    "prompt": "Full standalone instructions for the worker...",
    "owns": ["src/server/Shop/**"],
    "reads": ["src/shared/Types.luau"],
    "resources": ["studio"],
    "depends_on": [],
    "preferred_agent": "claude-2 | any",
    "acceptance": ["Purchases validated server-side", "selene passes"]
  }]
}
```
Invalid JSON → re-ask once with the validation error, then fail the task visibly. Decisions use
typed fields only, never English text in the response.

### Scheduling rule
A subtask starts only when: all `depends_on` are merged, an `Idle` agent exists, and its `owns` +
`resources` do not intersect any running subtask's `owns` + `resources`. Shared contract files
(e.g. `src/shared/Types.luau`) are written first by their own subtask that the others depend on.

### Ownership is checked on the real diff
Agents act as if they own the whole folder. After every run (simple or planned), Swarm diffs the
worktree: any changed path outside the subtask's `owns` → hold the task, show the stray files, and
either send it back ("revert files X, Y") or ask the user. Lock files and `.git` are never valid
edits. Swarm, not the agent, makes the commit on the task branch.

### Verification
Per subtask: project checks from the profile (Roblox: `selene`, `stylua --check`, `rojo build`)
→ orchestrator reviews the diff vs. acceptance list (planned tasks only) → merge queue (one merge
at a time, rebase onto latest main, re-run checks if main moved) → remove worktree.
- **Early conflict warning:** while tasks run, periodically simulate merging each branch with
  `git merge-tree --write-tree` against main and the other running branches; flag conflicts on
  the board before work is wasted.
- **Semantic conflicts** (files merge cleanly but behaviour breaks) are why checks re-run after
  every rebase. Never skip them because "git said it merged".
- **Retries resume the same session** (provider `resume`) with the failure output, instead of
  starting cold. Cap retries; then escalate to the user.
- Every run has a deadline; on timeout kill the whole process tree and mark the task failed with
  the last output attached.

### Worktree rules (Windows)
- Create worktrees outside the game repo on a short path (e.g. `C:\swarm-wt\<task-id>`), with
  `core.longpaths=true`.
- `git worktree lock` while an agent runs; `unlock` + `remove` after merge.
- **Never junction or symlink shared folders between worktrees.** On Windows, removing a worktree
  can follow a junction and delete the main repo's files. Each worktree installs its own deps.
- Always call `git.exe` with Windows paths; agents must never touch `.git` files. If a worktree's
  `.git` pointer breaks, run `git worktree repair`.
- Antivirus and indexers can hold file locks: retry deletes with backoff and report failures —
  never swallow them.

### Roblox profile notes
- Only the main checkout runs `rojo serve` into Studio; Studio sees work after it merges.
- Optional per-task preview: a worktree may get its own Rojo `servePort` so the user can connect a
  separate Studio place to it; free the port when the task ends.
- `studio` is a lockable resource (one agent driving Studio via MCP at a time).

## Golden rules

1. **Never crash the app.** No `unwrap`, `expect`, `panic!`, `todo!` or unchecked indexing outside
   tests. Agent output is untrusted input; parse defensively.
2. **Safe Rust only.** `#![forbid(unsafe_code)]` in every crate.
3. **All external processes go through `platform::process`**, never `std::process::Command`
   directly: closed stdin unless needed, timeout, capped output, and kill the whole process tree
   (Windows job objects) on cancel or app exit. No orphaned agents.
4. **Slow work never runs on the UI thread.**
5. **No secrets anywhere** in code, logs, tests or the database. Swarm never reads provider token
   files; it only checks login status through the provider CLI.
   **Provider terms:** Swarm only launches the official, unmodified CLIs, and every login happens
   through the CLI's own sign-in flow. Never extract, copy or reuse tokens, never call provider
   backends directly, and never let one person's login serve someone else. Swarm is a personal,
   local tool; turning it into a hosted service for other users needs a different design.
6. **Everything persisted carries a version** and has a migration path.
7. **Every side effect is visible** in the event log: dispatches, locks, merges, retries.
8. **Windows paths are first-class.** Use `dunce`, handle spaces (the repo folder itself is
   "Project Swarm"), and test on Windows.
9. **Prompts are data.** Orchestrator/worker prompt templates live in `crates/engine/prompts/`
   and are snapshot-tested.

## How to work in this repo

- **Before coding:** read `docs/ROADMAP.md` and `docs/STATUS.md`; pick one roadmap item.
- **Git:** never commit to `main`. Branch as `feature/<roadmap-id>-short-name`; one roadmap item per
  branch; no drive-by reformatting.
- **Found extra work?** Add it to `docs/ROADMAP.md`; don't expand the current change.
- **Parallel agents on this repo:** each uses its own worktree and its own `CARGO_TARGET_DIR`.
- **Done means:**
  ```
  cargo fmt --all
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  ```
  New behaviour has tests; every bug fix gets a regression test. Engine features get an end-to-end
  test using the fake agent from `testkit` (no real subscriptions in tests).
- **Report honestly:** say what you ran and what you didn't. Never claim a live run with a real
  provider that didn't happen.
- Update `docs/STATUS.md` when a feature lands.

## Build order (milestones)

- **M0** Workspace skeleton, layers, CI commands, fake agent binary.
- **M1** Providers: add agent, profile dir, interactive login, login check (CLI only).
- **M2** Single task: submit → one agent → worktree → ownership diff check → checks → merge.
  Task queue you can spam. Deadlines and process-tree kill from day one.
- **M3** Parallel: lock manager + scheduler + per-account concurrency cap; several simple tasks run
  on several agents at once; usage recorded per agent.
- **M4** Orchestrator: triage, plan JSON, dependencies, review step, retry loop.
- **M5** egui app: agents panel, task board, live output, diff viewer, event log.
- **M6** Roblox profile, rate-limit failover, early conflict warnings (`git merge-tree`),
  session-resume retries, Studio resource lock, polish.

Detailed, numbered items live in `docs/ROADMAP.md`.

**Keep the guide on `main`:** `CLAUDE.md`, `AGENTS.md` and `docs/` must be committed to `main`
(and merged forward), never left local-only — switching branches has already overwritten them
once.
