# Roblox (Rojo) Profile Guide

Project Swarm stays project-agnostic in its engine and enables Roblox/Rojo verification through
[`profiles/roblox.toml`](../profiles/roblox.toml).

## Check order

Swarm runs checks in three stages and stops at the first failure:

1. **`[[checks]]`** (in profile order) — fast static checks and builds:
   - **`selene src`** (enabled by default) — Luau linter for undefined globals, unused locals, and
     Roblox API misuse.
   - **`stylua --check src`** (enabled by default) — formatting check without editing files.
   - **`rojo build default.project.json --output .swarm-check.rbxl`** (enabled by default) —
     proves the Rojo project tree assembles into a valid place file.
   - **`luau-lsp analyze`** (optional, commented out) — Luau type checking, using a `prepare` step
     that generates `.swarm-sourcemap.json` via `rojo sourcemap` first.
2. **`[[lune_tests]]`** (optional, commented out) — pure-logic Luau tests run outside Studio via
   Lune (`lune run <file>`).
3. **`[[jest_tests]]`** (optional, commented out) — Jest Lua tests run inside Roblox Studio via
   `run-in-roblox` (with a `prepare` step that builds `.swarm-check.rbxl` first).

## Optional: per-task verify pipeline

Profiles may override the verify order with `[verify]`:

```toml
[verify]
default = ["checks", "lune", "jest", "review"]
[verify.by_type]
"src/server/**" = ["checks", "lune", "review"]
```

- Supported step names are fixed: `checks`, `lune`, `jest`, `review`.
- `verify.by_type` keys are task-type globs (derived from owned paths, for example `src/server`).
- Unknown step names fail profile loading with a clear parse error.
- If `[verify]` is omitted, Swarm keeps the legacy behavior.

## Tools to install

Install the three default tools with [Rokit](https://github.com/rojo-rbx/rokit) (recommended) or
[Aftman](https://github.com/LPGhatguy/aftman) and make sure their shims are on `PATH`:

```text
rokit add Kampfkarren/selene
rokit add JohnnyMorganz/StyLua
rokit add rojo-rbx/rojo
```

## Expected game repository layout

The bundled profile assumes a standard Rojo repository layout at the repo root:

```text
my-game/
  default.project.json   # Rojo project file built by `rojo build`
  src/                   # Luau source tree checked by `selene`, `stylua`, and `luau-lsp`
  tests/                 # (optional) Lune `*.spec.luau` and/or Jest runner scripts
  selene.toml            # (optional) Selene configuration, e.g. std = "roblox"
  stylua.toml            # (optional) StyLua formatting rules
  .gitignore
```

If your game uses a different project file name or source directory, copy `profiles/roblox.toml`
and adjust the check arguments to match.

## `.gitignore` requirement

Add Swarm's scratch files to your game repository's `.gitignore`:

```gitignore
.swarm-check.rbxl
.swarm-sourcemap.json
.swarm-preview.project.json
```

- `.swarm-check.rbxl` — temporary place file from `rojo build` (and `[[jest_tests]]` prepare).
- `.swarm-sourcemap.json` — temporary sourcemap from `rojo sourcemap` for `luau-lsp`.
- `.swarm-preview.project.json` — temporary Rojo project file created by `swarm-cli task preview`.

Swarm runs checks inside each task's git worktree and verifies ownership against the git diff;
ignoring these scratch files keeps them out of diffs and commits.

## Optional: Luau type checking with `luau-lsp`

`profiles/roblox.toml` includes a commented-out `luau-lsp analyze` check with a `prepare` step
that runs `rojo sourcemap default.project.json --output .swarm-sourcemap.json` first.

To turn it on:

1. Install `luau-lsp`: `rokit add JohnnyMorganz/luau-lsp`.
2. Download Roblox's `globalTypes.d.luau` from the
   [JohnnyMorganz/luau-lsp](https://github.com/JohnnyMorganz/luau-lsp) releases / repository into
   the root of your game repo.
3. Uncomment the `luau-lsp` `[[checks]]` block in your copy of `profiles/roblox.toml`.

If the `prepare` step fails, `luau-lsp` is skipped and the gate fails. Note that the `luau-lsp`
flags come from its documentation and have not yet been verified live here.

## Optional: Pure-logic tests with Lune

`profiles/roblox.toml` includes a commented-out `[[lune_tests]]` section for running standalone
Luau unit tests outside Roblox Studio.

To turn it on:

1. Install Lune: `rokit add lune-org/lune`.
2. Put spec files under `tests/` (matching `*.spec.luau` by default; nested folders are supported).
3. Uncomment `[[lune_tests]]` in your copy of `profiles/roblox.toml`.

At check time, Swarm discovers matching files recursively under `dir` in sorted order (skipping
`.git`) and runs `lune run <file>` for each. A missing `dir` or zero matching files passes with a
note.

## Optional: Jest Lua tests (Studio backend)

`profiles/roblox.toml` includes a commented-out `[[jest_tests]]` section for running Jest Lua
tests inside Roblox Studio via `run-in-roblox` (default timeout: 300s).

To turn it on:

1. Install `run-in-roblox`: `rokit add rojo-rbx/run-in-roblox`.
2. Add Jest Lua to your game repo through Wally (`jsdotlua/jest`) and add a runner script (default
   path: `tests/jest.server.luau`).
3. Uncomment `[[jest_tests]]` in your copy of `profiles/roblox.toml`.

How it runs:

- Runs its `prepare` steps first (in the example, `rojo build` into `.swarm-check.rbxl`); a failed
  prepare step skips the runner.
- `dir` + `pattern` mark which changed files count as Jest tests for `!bug` test-first proof.
- Parses Jest summary lines (`Test Suites:` and `Tests:`) from stdout and stderr. Any reported
  failure fails the gate even if the runner exits 0. Exit 0 with no summary line passes with a
  `"no Jest summary found"` note.
- **`needs_studio = true` (default):** adds `"studio"` to the profile's lockable resources so
  Swarm's scheduler runs at most one Studio-using task at a time.
- Note: the `run-in-roblox` flags come from the tools' documentation and have not yet been
  verified live here. Open Cloud execution comes later (M13).

## Working with Roblox Studio

- **Serve the main checkout into your primary Studio session.** Keep Studio connected to
  `rojo serve` in your main game checkout so it picks up each agent's work as soon as Swarm
  merges it to `main`.
- **Studio is the lockable `"studio"` resource.** `profiles/roblox.toml` declares
  `resources = ["studio"]` (and any `[[jest_tests]]` with `needs_studio = true` adds it
  automatically). Swarm's lock manager ensures at most one running task holds `"studio"` at a time.

## Preview a task before it merges

With Rojo installed and the task's worktree still on disk, run `swarm-cli task preview t7`.
Open a separate place in Studio and connect the Rojo plugin to the printed `localhost` port.
Press Ctrl+C to stop the preview and remove the generated `.swarm-preview.project.json`.

Swarm chooses a free port from 34873–34899. Use `--port <n>` to request a specific free port,
`--rojo <program>` to choose a Rojo executable, or `--project <file>` to use a project other than
`default.project.json`. Pass the project path relative to the task worktree.

## Studio MCP

Swarm includes a stdio MCP client (`swarm-studio`) for talking to Roblox Studio's local MCP proxy
(`%LOCALAPPDATA%\Roblox\mcp.bat` on Windows). Open Roblox Studio at least once with its MCP plugin
enabled so the launcher is installed.

Run `swarm-cli studio list` (or `swarm-cli studio list --json`) to see connected Studio instances:

- **ID** — Studio instance identifier passed as `studio_id` to Studio MCP tools
- **NAME** — open place / window name
- **MODE** — current mode (for example `Edit` or `Play`)
- **STATE** — current Studio state

Use `--command <program> [args...]` to connect to a custom MCP server binary instead of the default
Windows launcher. Exact tool result shapes from `StudioMCP.exe` are currently unverified, so Swarm
parses `list_roblox_studios` defensively (accepting a JSON array or a wrapper object containing a
list, and skipping malformed entries).
