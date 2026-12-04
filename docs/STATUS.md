# Status

_Last updated: 2026-12-04_

## Done
- **M0 — workspace skeleton.** Cargo workspace (edition 2024, resolver 3) with crates `core`,
  `platform`, `git`, `providers`, `locks`, `store`, `engine`, `ui`, `testkit` and apps `swarm`,
  `swarm-cli`. All empty but compiling; `unsafe_code` forbidden; clippy denies
  `unwrap`/`expect`/`panic`/`todo`/indexing outside tests. `fake-agent` binary in `testkit` with
  end-to-end tests. Provider flags recorded in `docs/providers.md`.

## In progress
- Nothing. Next: M1 (see `ROADMAP.md`).

## Known gaps
- Inter-crate dependency edges are not declared yet (only the engine's layering test uses them as
  dev-dependencies); each crate adds its real dependencies when it gets code.
- No git repository / CI config yet (ROADMAP M0.7, M0.8).
- Gemini profile isolation and login check unverified (see `providers.md`).
