# Roblox (Rojo) Profile Guide

Project Swarm stays project-agnostic in its engine and enables Roblox/Rojo verification through
[`profiles/roblox.toml`](../profiles/roblox.toml).

## Tools to install

The profile runs three checks in order before any task can merge:

1. **`selene src`** — Luau linter (catches undefined globals, unused locals, and Roblox API issues).
2. **`stylua --check src`** — Luau formatter check (verifies formatting without editing files).
3. **`rojo build default.project.json --output .swarm-check.rbxl`** — builds the place file to prove the Rojo project tree is valid.

Install all three with [Rokit](https://github.com/rojo-rbx/rokit) (recommended) or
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
  src/                   # Luau source tree checked by `selene` and `stylua`
  selene.toml            # (optional) Selene configuration, e.g. std = "roblox"
  stylua.toml            # (optional) StyLua formatting rules
  .gitignore
```

If your game uses a different project file name or source directory, copy `profiles/roblox.toml`
and adjust the check arguments to match.

## `.gitignore` requirement

Add the check build output to your game repository's `.gitignore`:

```gitignore
.swarm-check.rbxl
.swarm-sourcemap.json
```

Swarm runs checks inside each task's git worktree and verifies ownership against the git diff.
Ignoring `.swarm-check.rbxl` (and `.swarm-sourcemap.json` if you enable `luau-lsp`) keeps
temporary check artifacts out of diffs and commits.

## Optional: Luau type checking with `luau-lsp`

`profiles/roblox.toml` includes a commented-out `luau-lsp analyze` check that first generates a
Rojo sourcemap into `.swarm-sourcemap.json` via a `prepare` step.

To turn it on:

1. Install `luau-lsp` with Rokit: `rokit add JohnnyMorganz/luau-lsp`.
2. Download Roblox's `globalTypes.d.luau` from the
   [JohnnyMorganz/luau-lsp](https://github.com/JohnnyMorganz/luau-lsp) releases / repository into
   the root of your game repo.
3. Uncomment the `luau-lsp` `[[checks]]` block in your copy of `profiles/roblox.toml`.

Swarm excludes `.swarm-sourcemap.json` as a scratch file so it never counts as an agent edit and
is never committed. Note that the `luau-lsp` flags in `profiles/roblox.toml` come from
`luau-lsp`'s documentation and have not yet been verified live here.

## Optional: Pure-logic tests with Lune

`profiles/roblox.toml` includes a commented-out `[[lune_tests]]` section for running standalone
Luau unit tests outside Roblox Studio.

To turn it on:

1. Install Lune with Rokit: `rokit add lune-org/lune`.
2. Put your test files under `tests/` (matching `*.spec.luau` by default; nested folders are
   supported).
3. Uncomment the `[[lune_tests]]` block in your copy of `profiles/roblox.toml` (adjust `dir`,
   `pattern`, `program`, or `timeout_seconds` as needed).

At check time, Swarm discovers matching files recursively under `dir` in sorted order (skipping
`.git`) and runs `lune run <file>` for each. Any non-zero exit fails the gate; a missing `dir` or
zero matching files passes with a note.

## Working with Roblox Studio

- **Serve the main checkout into your primary Studio session.** Keep Studio connected to
  `rojo serve` in your main game checkout so it picks up each agent's work as soon as Swarm
  merges it to `main`.
- **Studio is the lockable `"studio"` resource.** `profiles/roblox.toml` declares
  `resources = ["studio"]`. Any subtask that needs to drive Roblox Studio (for example via MCP)
  lists `"studio"` in its `resources`, and Swarm's lock manager ensures at most one running subtask
  holds it at a time.

## Preview a task before it merges

With Rojo installed and the task's worktree still on disk, run `swarm-cli task preview t7`.
Open a separate place in Studio and connect the Rojo plugin to the printed `localhost` port.
Press Ctrl+C to stop the preview and remove the generated `.swarm-preview.project.json`.

Swarm chooses a free port from 34873–34899. Use `--port <n>` to request a specific free port,
`--rojo <program>` to choose a Rojo executable, or `--project <file>` to use a project other than
`default.project.json`. Pass the project path relative to the task worktree.
