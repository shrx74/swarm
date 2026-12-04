# Status

_Last updated: 2026-12-04_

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
  `agent status` and after login. The M1 stack is not merged to `main`.
- **M2.1** Tasks table and task states (`queued` / `running` / `reviewing` / `merged` / `failed` /
  `held`). Transitions go through the state machine; a refused change is not written.

## In progress
- **M1.15** still open: prove two real Claude logins side by side and record it in `providers.md`.
  Needs two signed-in accounts, so it was not done here.
- M2 in progress. Next: **M2.2** `swarm-cli task submit` — returns instantly; an inbox you can spam.
- Antigravity allows only one login per Windows user (Credential Manager); Swarm can run one agy agent per machine user.

## Known gaps
- Inter-crate dependency edges are not declared yet (only the engine's layering test uses them as
  dev-dependencies); each crate adds its real dependencies when it gets code.
- CI has not run on GitHub yet; branches M0.7 → M0.8 → M0.9 are stacked and unmerged.
- Gemini profile isolation and login check unverified (see `providers.md`).
