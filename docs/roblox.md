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

- **Only the main checkout runs `rojo serve`.** Keep Studio connected to `rojo serve` in your main
  game checkout; Studio picks up each agent's work automatically as soon as Swarm merges it to
  `main`. Agents work in isolated git worktrees and never run `rojo serve` against your main
  Studio session.
- **Studio is the lockable `"studio"` resource.** `profiles/roblox.toml` declares
  `resources = ["studio"]`. Any subtask that needs to drive Roblox Studio (for example via MCP)
  lists `"studio"` in its `resources`, and Swarm's lock manager ensures at most one running subtask
  holds it at a time.
