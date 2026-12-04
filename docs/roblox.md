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
```

Swarm runs checks inside each task's git worktree and verifies ownership against the git diff.
Ignoring `.swarm-check.rbxl` keeps the temporary build artifact out of diffs and commits.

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
