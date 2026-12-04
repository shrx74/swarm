# Roadmap

One item per branch: `feature/<id>-short-name` (e.g. `feature/M1.3-claude-adapter`).
`[x]` done · `[ ]` open.

## M0 — Workspace skeleton
- [x] M0.1 Cargo workspace with all crates/apps from the workspace map, compiling.
- [x] M0.2 Workspace lints: forbid unsafe; deny unwrap/expect/panic/todo/indexing outside tests.
- [x] M0.3 `testkit` fake-agent binary (stream-json lines, file writes, sleep, rate-limit, exit codes, garbage line) + tests.
- [x] M0.4 Layer constants and a layering test.
- [x] M0.5 `docs/providers.md` from real `--help` output.
- [x] M0.6 ROADMAP, STATUS, pitfalls docs.
- [ ] M0.7 `git init`, initial commit on `main`, branch protection habit.
- [ ] M0.8 CI script (`fmt`, `clippy -D warnings`, `test`) for Windows + Linux.
- [ ] M0.9 Automated layer check (cargo metadata: a crate depends only on lower layers; only `ui` may use egui).

## M1 — Providers and logins (CLI only)
- [ ] M1.1 `core`: `AgentId`, `ProviderKind`, `Agent`, `AgentState` (LoggedOut/Idle/Busy/RateLimited/Error), error types.
- [ ] M1.2 `platform::process`: spawn with closed stdin, timeout, capped output, line stream; Windows job object kill-tree.
- [ ] M1.3 `platform::process`: resolve npm `.cmd` shims on Windows; paths with spaces.
- [ ] M1.4 `platform::profiles`: per-agent profile folder under app data (never `%TEMP%`), `dunce` paths.
- [ ] M1.5 `platform::fs`: atomic file writes.
- [ ] M1.6 `providers`: `Provider` trait (`login_command`, `is_logged_in`, `run`, `detect_rate_limit`) + `AgentEvent`.
- [ ] M1.7 Claude adapter (`CLAUDE_CONFIG_DIR`, `auth status --json`, stream-json parser).
- [ ] M1.8 Codex adapter (`CODEX_HOME`, `login status`, `exec --json` parser).
- [ ] M1.9 Cursor adapter (`HOME`/`USERPROFILE` override, `status --format json`, stream-json parser).
- [ ] M1.10 Gemini adapter: verify isolation + design login check, then implement.
- [ ] M1.11 Interactive login via `portable-pty`.
- [ ] M1.12 `store`: SQLite, versioned migrations, agents table.
- [ ] M1.13 `swarm-cli agent add|list|login|status|remove`.
- [ ] M1.14 Parser snapshot tests from recorded (scrubbed) sample outputs + fake-agent tests.

## M2 — Single task end to end
- [ ] M2.1 `core`: `Task`, `Subtask`, `TaskState`; store tables + migration.
- [ ] M2.2 `git`: create/remove worktree + branch, diff, detect conflicts.
- [ ] M2.3 `engine`: event bus + persisted event log.
- [ ] M2.4 `engine`: task queue — submit returns instantly; many tasks queue without blocking.
- [ ] M2.5 `engine`: dispatcher runs one agent in a worktree and streams events.
- [ ] M2.6 Profile checks runner (commands from a profile TOML).
- [ ] M2.7 Serial merge queue: rebase onto main, re-run checks if main moved, merge, remove worktree.
- [ ] M2.8 Cancel + app-exit cleanup (no orphaned agents, worktrees cleaned).
- [ ] M2.9 `swarm-cli task submit|list|watch|cancel`.
- [ ] M2.10 E2E test: fake agent edits a temp repo → checks → merged.

## M3 — Parallel
- [ ] M3.1 `locks`: glob intersection (`globset`) for `owns`, case-insensitive on Windows.
- [ ] M3.2 `locks`: named resources (e.g. `studio`).
- [ ] M3.3 Lock acquire/release recorded in the event log.
- [ ] M3.4 Scheduler: deps merged + Idle agent + no lock conflict.
- [ ] M3.5 Agent state machine transitions + persistence.
- [ ] M3.6 E2E: several simple tasks on several fake agents in parallel; overlapping ones wait.

## M4 — Orchestrator
- [ ] M4.1 Plan JSON types + `schemars` schema.
- [ ] M4.2 Prompt templates in `crates/engine/prompts/` + `insta` snapshots.
- [ ] M4.3 Triage: simple vs multi; invalid JSON → re-ask once → visible failure.
- [ ] M4.4 Plan validation: unknown deps, cycles, contract files first.
- [ ] M4.5 Review step: orchestrator checks diff vs acceptance (typed verdict).
- [ ] M4.6 Retry loop to same worker with feedback; max retries; escalate to user.
- [ ] M4.7 Orchestrator takes work itself when free.
- [ ] M4.8 Orchestrator selection (any logged-in agent; default Claude).
- [ ] M4.9 E2E with fake orchestrator + fake workers (multi-part plan, one failed review).

## M5 — egui app
- [ ] M5.1 App shell; engine on its own runtime thread; command/event channels.
- [ ] M5.2 Agents panel (add, log in, mark orchestrator, state).
- [ ] M5.3 Task inbox (never blocks typing) + board by state.
- [ ] M5.4 Per-agent live output.
- [ ] M5.5 Diff viewer.
- [ ] M5.6 Decision/event log view.
- [ ] M5.7 `tracing` to file + in-app panel.

## M6 — Roblox profile and polish
- [ ] M6.1 `profiles/roblox.toml`: selene, `stylua --check`, `rojo build`.
- [ ] M6.2 Studio resource lock.
- [ ] M6.3 Rate-limit detection per provider → `RateLimited(until)` → re-queue on another agent.
- [ ] M6.4 Settings (retries, timeouts, output caps).
- [ ] M6.5 Windows packaging; Mac/Linux build check.
