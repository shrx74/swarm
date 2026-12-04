# Status

_Last updated: 2026-12-04_

## Done
- **M0 — workspace skeleton (M0.1–M0.9 all done).** Cargo workspace (edition 2024, resolver 3) with crates `core`,
  `platform`, `git`, `providers`, `locks`, `store`, `engine`, `ui`, `testkit` and apps `swarm`,
  `swarm-cli`. All empty but compiling; `unsafe_code` forbidden; clippy denies
  `unwrap`/`expect`/`panic`/`todo`/indexing outside tests. `fake-agent` binary in `testkit` with
  end-to-end tests. Provider flags recorded in `docs/providers.md`.

## In progress
- M1 in progress. Done: **M1.1–M1.6** (core types, process runner, launch resolution, profile folders, atomic writes, provider trait + driver) **M1.7** Claude, **M1.8** Codex, **M1.9** Cursor and **M1.10** Antigravity adapters, **M1.11** interactive login in a pseudo-terminal, **M1.12** SQLite store with migrations and the agents table, and **M1.13** `swarm-cli agent add|list|login|status|remove` (also blocks a second agy agent) (M1.13 branch not pushed). Next: M1.14 login-status check for every provider through its own CLI.
- Antigravity allows only one login per Windows user (Credential Manager); Swarm can run one agy agent per machine user.

## Known gaps
- Inter-crate dependency edges are not declared yet (only the engine's layering test uses them as
  dev-dependencies); each crate adds its real dependencies when it gets code.
- CI has not run on GitHub yet; branches M0.7 → M0.8 → M0.9 are stacked and unmerged.
- Gemini profile isolation and login check unverified (see `providers.md`).
