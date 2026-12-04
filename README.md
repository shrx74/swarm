# Project Swarm

Project Swarm is a native Windows-first desktop app (also Mac/Linux) that turns several AI coding subscriptions into one team. You talk to one orchestrator agent; it plans, hands work to worker agents that run at the same time, guarantees they never touch the same files, and checks the result before it lands. Primary use is Roblox game development with Rojo; the engine stays project-agnostic and Roblox support is a profile.

## Build

From the repository root:

```powershell
cargo build --release --locked -p swarm -p swarm-cli
```

Binaries land in `target/release/` (`swarm` / `swarm.exe`, `swarm-cli` / `swarm-cli.exe`). If `CARGO_TARGET_DIR` is set, they are under that directory instead.

## Package

Windows (PowerShell 5.1+):

```powershell
.\scripts\package.ps1
```

Linux / macOS:

```bash
./scripts/package.sh
```

Each script builds release binaries with `cargo build --release --locked` and writes an archive under `dist/` (zip on Windows, tar.gz elsewhere). Archives include both binaries, `profiles/`, `docs/user-guide.md`, `README.md`, and `LICENSE` when present.

## Docs

See [docs/user-guide.md](docs/user-guide.md) for install, agents, tasks, and day-to-day use.
