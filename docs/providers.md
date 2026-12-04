# Provider CLIs — verified flags

Recorded 2026-12-04 on Windows 11 from each CLI's own `--help`. "Verified" = seen in `--help` or
tested by running a login-status command against an empty profile folder (no tokens were read).
"Unverified" = not shown in `--help`; must be checked before M1 code relies on it.

| | Claude Code | Codex CLI | Gemini CLI | Cursor Agent |
|---|---|---|---|---|
| Version seen | 2.1.335 | codex-cli 0.174.0 | 0.72.0 | 2026.12.02-8b70b6c |
| Executable | `claude` | `codex` (npm shim) | `gemini` (npm shim) | `cursor-agent` (alias `agent`) |
| Headless | `-p` / `--print` | `codex exec [PROMPT]` (`-` or no arg = stdin) | `-p` / `--prompt <PROMPT>` | `-p` / `--print` |
| JSON stream | `--output-format stream-json` (needs `-p`; also `json`, `text`) | `--json` (JSONL events) | `-o` / `--output-format stream-json` (also `json`, `text`) | `--output-format stream-json` (needs `-p`; also `json`, `text`) |
| Structured final answer | `--json-schema <schema>` | `--output-schema <FILE>`, `-o <FILE>` last message | — | — |
| Working dir | process cwd (`--add-dir` for extra) | `-C` / `--cd <DIR>` | process cwd (`--include-directories`) | `--workspace <path>` |
| Non-interactive approvals | `--permission-mode <acceptEdits\|auto\|bypassPermissions\|dontAsk\|...>`, `--permission-prompts none` | `-s workspace-write`, `--approve-for-me`; `-a never` (top-level) | `--approval-mode auto_edit\|yolo`, `-y` | `-f` / `--force`, `--trust` |
| Login (interactive) | `claude auth login` (`--claudeai` default) | `codex login` (`--device-auth` for headless) | no subcommand: run `gemini` interactively and pick sign-in | `cursor-agent login` (`NO_OPEN_BROWSER` to skip browser) |
| Login check | `claude auth status --json` (or `--text`) | `codex login status` | **none found in `--help`** | `cursor-agent status --format json` |
| Logout | `claude auth logout` | `codex logout` | — | `cursor-agent logout` |
| Profile isolation | `CLAUDE_CONFIG_DIR` | `CODEX_HOME` | **no dedicated var in `--help`** | **no dedicated var in `--help`** |

## Profile isolation details

- **Claude Code — `CLAUDE_CONFIG_DIR`.** Not listed in `--help`. Tested: with it pointed at an
  empty folder, `claude auth status --text` reports "Not logged in" while the default profile is
  logged in. The CLI created `.claude.json` and `backups/` inside that folder.
- **Codex — `CODEX_HOME`.** Named in `--help` (`$CODEX_HOME/config.toml`, "auth still uses
  `CODEX_HOME`"). Tested: empty folder → `codex login status` says "Not logged in". Codex prints a
  warning when `CODEX_HOME` is under the temp dir (it refuses to create helper binaries there), so
  profile folders must not live in `%TEMP%`. Note `-p/--profile` is a *config* layer, not an
  account — don't confuse it with our profile folder.
- **Cursor Agent — `USERPROFILE` + `HOME` override.** No dedicated variable in `--help`. Tested:
  with both pointed at an empty folder, `cursor-agent status` says "Not logged in" and the CLI
  wrote `.cursor/cli-config.json` there. Unverified: whether all state (and Windows credential
  storage, if any) follows; confirm in M1 with two real logins.
- **Gemini CLI — unverified.** No variable in `--help` and no status command. Plan per CLAUDE.md:
  per-profile `HOME`/`USERPROFILE` override; check the docs for a `GEMINI_CLI_HOME`-style variable
  in M1. Login check must be designed (e.g. look for the CLI's own "not authenticated" error from a
  cheap headless call) — do not read its credential files.

## Other notes

- Cursor's `--help` mentions `CURSOR_API_KEY`; Codex has `login --with-api-key`. Swarm does not use
  API keys (non-goal); subscription logins only.
- Claude `--bare` disables OAuth (API key only) — never pass it for subscription agents.
- Codex and Gemini on Windows are npm `.ps1`/`.cmd` shims around `node`; `platform::process`
  must resolve the `.cmd` shim (or `node` + script) — `CreateProcess` will not run `.ps1`.
