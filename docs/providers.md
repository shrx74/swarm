# Provider CLIs — verified flags

Recorded 2026-12-04 on Windows 11 from each CLI's own `--help`. "Verified" = seen in `--help` or
tested by running a login-status command against an empty profile folder (no tokens were read).
"Unverified" = not shown in `--help`; must be checked before M1 code relies on it.

> **2026-12-04 update — Google provider is now Antigravity CLI (`agy`).** Gemini CLI stopped serving
> Google AI Pro/Ultra and free accounts on 2026-06-18 (API keys only, a non-goal). The Gemini column
> below is kept for reference only. `agy` was installed and verified later the same day: see the
> Antigravity section further down for the recorded flags, login check and headless behaviour.

| | Claude Code | Codex CLI | Gemini CLI (superseded) | Cursor Agent |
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
  **Two real logins side by side (M1.15, 2.1.336, 2026-12-04):** two Swarm agents
  (`swarm-cli agent add` + `agent login`) signed in to two different Claude Pro accounts.
  `claude auth status --json` per profile reported different `email` and `orgId`, each
  `configDirectory` its own profile folder, and the machine's own `~/.claude` login unchanged.
  Both profiles then ran `claude -p` at the same time: both succeeded, and each session file
  landed only in its own profile's `projects/`. On Windows the Claude login is not shared
  through Credential Manager (unlike `agy`), so one Windows user can hold several Claude accounts.
- **Codex — `CODEX_HOME`.** Named in `--help` (`$CODEX_HOME/config.toml`, "auth still uses
  `CODEX_HOME`"). Tested: empty folder → `codex login status` says "Not logged in". Codex prints a
  warning when `CODEX_HOME` is under the temp dir (it refuses to create helper binaries there), so
  profile folders must not live in `%TEMP%`. Note `-p/--profile` is a *config* layer, not an
  account — don't confuse it with our profile folder.
- **Cursor Agent — `USERPROFILE` + `HOME` + `APPDATA` override (verified 2026-12-04).** No
  dedicated variable. With the machine logged in, overriding only `HOME`/`USERPROFILE` **still
  reports the machine's login**: the credentials live under `%APPDATA%`. Overriding `APPDATA` as
  well (Swarm uses `<profile>\AppData\Roaming`) gives "Not logged in"; confirmed through Swarm's
  own driver by `tests/cursor_live.rs`. The CLI writes `.cursor/` into the profile folder.
- **Gemini CLI — superseded by `agy` (see note at top); kept for reference, unverified.** No variable in `--help` and no status command. Plan per CLAUDE.md:
  per-profile `HOME`/`USERPROFILE` override; check the docs for a `GEMINI_CLI_HOME`-style variable
  in M1. Login check must be designed (e.g. look for the CLI's own "not authenticated" error from a
  cheap headless call) — do not read its credential files.

## Other notes

- Cursor's `--help` mentions `CURSOR_API_KEY`; Codex has `login --with-api-key`. Swarm does not use
  API keys (non-goal); subscription logins only.
- Claude `--bare` disables OAuth (API key only) — never pass it for subscription agents.
- Codex and Gemini on Windows are npm `.ps1`/`.cmd` shims around `node`; `platform::process`
  must resolve the `.cmd` shim (or `node` + script) — `CreateProcess` will not run `.ps1`.

## Required run flags (from CLAUDE.md 2026-12-04; flag names confirmed present in `--help` above)

- **Claude:** `--permission-mode acceptEdits --permission-prompts none --verbose --allowedTools "<list>"`.
  Since v2.1.302 `-p` starts in Manual mode, so without these, edits are silently denied (behaviour
  not yet tested here).
- **Codex:** `exec --json --sandbox workspace-write -C <worktree> -` (prompt on stdin).
- **Cursor:** `-p --force --trust --output-format stream-json --workspace <worktree>`. On Windows the
  launcher runs PowerShell 5.1, which strips `"` from arguments: send prompts on stdin or by file.
- **All:** prompts via stdin or temp file, never as a large argv string.

## Orchestrator permissions (2026-12-04)

- **Claude:** `--permission-mode dontAsk --permission-prompts none --allowedTools "Read Glob Grep"`.
  The restricted tool list replaces the worker allowlist. Verified live (2.1.336, 2026-12-04):
  asked to read a file, write a file and run a shell command, it read the file and both the
  `Write` and `Bash` calls came back in `permission_denials`; exit 0, `is_error: false`, no file
  changed.
- **Codex:** `--sandbox read-only` for a new question and `-c sandbox_mode=read-only` on resume.
  Verified live for a new question (0.174.0, 2026-12-04): it read the file with a read-only shell
  command and refused the write and the `echo > file`; no file changed. Resume verified live too:
  `codex exec resume -c sandbox_mode=read-only` refused a write and a shell write, while the same
  session resumed with `sandbox_mode=workspace-write` did write (so the flag, not the session,
  decides).
- **Codex strict schema:** `--output-schema` rejects a `$ref` with sibling keywords (400
  `invalid_json_schema`: "$ref cannot have sibling keyword description in strict schemas"; seen
  live with 0.174.0, 2026-12-04). `strict_schema` now drops a `$ref`'s siblings; after that fix
  the plan and review schemas both returned valid JSON live.
- **Cursor:** Swarm passes no read-only flag. The existing headless flags run in the disposable
  checkout. A possible read-only mode is not yet verified live.
- **Antigravity (`agy`):** Swarm passes no read-only flag. `--mode accept-edits` runs in the
  disposable checkout. A mode that permits reads without edits is not yet verified live.

## Claude Code — recorded behaviour (2.1.336, 2026-12-04)

Captured with three tiny headless runs on the user's account (approved); scrubbed fixtures in
`crates/providers/tests/fixtures/claude/`.

- `auth status --json` → `{"loggedIn": bool, "authMethod", "apiProvider", "email", "orgId", ...}`;
  exit 0 logged in, 1 logged out. Swarm reads only `loggedIn` and never stores the rest.
- stream-json lines: `system/init` (has `session_id`), `assistant` (`message.content[]` of `text` /
  `tool_use{name,input}`), `user` (tool results), `rate_limit_event`
  (`rate_limit_info.status` = `allowed` normally; `resetsAt` unix seconds; `unifiedWindows` with
  5h/7d `utilization`), `system/post_turn_summary`, `system/task_summary`, `result`.
- `result` may be followed by more lines (`task_summary`). Fields used: `is_error`, `subtype`,
  `result`, `session_id`, `total_cost_usd`, `usage{input_tokens, output_tokens,
  cache_read_input_tokens}`, `structured_output`, `permission_denials[]`, `api_error_status`.
- `--json-schema` result carries `structured_output` (and the same JSON as text in `result`).
- Not observed live (handled from documentation / shapes): a rejected `rate_limit_event`,
  `system/api_retry` with `error: "rate_limit"`, 429 results.
- `CLAUDE_CONFIG_DIR` isolation re-confirmed: a fresh profile reports logged out and the CLI writes
  `.claude.json` inside it.

## Codex CLI — recorded behaviour (0.174.0, 2026-12-04)

Captured with four tiny runs on the user's account (approved) plus one with an empty `CODEX_HOME`;
scrubbed fixtures in `crates/providers/tests/fixtures/codex/`.

- `codex login status`: "Logged in using ChatGPT" exit 0; "Not logged in" exit 1. Swarm reads the
  text ("not logged in" checked first), on either stream.
- `exec` JSONL: `thread.started{thread_id}` (= session id for resume), `turn.started`,
  `item.started`/`item.completed{item{id,type,...}}` with types `agent_message{text}`,
  `command_execution{command,aggregated_output,exit_code,status}`, `file_change{changes[{path,kind}]}`,
  `error{message}` (non-fatal: ignored config, WebSocket→HTTPS fallback), then
  `turn.completed{usage{input_tokens,cached_input_tokens,cache_write_input_tokens,output_tokens,
  reasoning_output_tokens}}` or `turn.failed{error{message}}`. Top-level `error{message}` lines:
  `Reconnecting... n/5 (...)` while retrying, then the final error. No cost is reported.
- `--output-schema <file>`: the answer is the final `agent_message` text (a JSON string); there is
  no separate field. Swarm writes the schema to `<profile>/run-files/` for the run, deletes it after.
- `exec resume [OPTIONS] <id> -`: no `--sandbox`/`-C`; use `-c sandbox_mode=workspace-write` and
  run with the worktree as cwd. `--json`/`--output-schema`/`-m` go after `resume`. Keeps the thread id.
- A profile whose config asks a human for approval makes `exec` reject every request (stderr
  warning); Swarm passes `-c approval_policy=never` (the sandbox still applies). `-c` values that
  are not valid TOML are taken as raw strings, so no quotes are needed.
- `-s workspace-write` in a git worktree cannot `git add`/`commit`: the worktree's index lives
  under the main repo's `.git/worktrees/`, outside the writable roots, so `index.lock` is denied.
  Fine for Swarm (Swarm makes the commit), but worker prompts must not ask the agent to commit.
  Tests that inspect processes (`tasklist`) can also fail inside the sandbox.
- Empty `CODEX_HOME`: `exec` retries 5× per transport with 401, then `turn.failed`, exit 1
  (~25 s). Swarm reports "not logged in: ...".
- Not observed live: a usage-limit message (handled by text: "usage limit" / "rate limit" / 429 /
  "too many requests"; reset time unknown → M1.16).
- Not yet run live through `driver::run` (unquoted `-c approval_policy=never` and the run-file
  schema path were checked by `--help` and unit tests only) → M1.17.

## Cursor Agent — recorded behaviour (2026.12.02-8b70b6c, 2026-12-04)

Captured with four tiny runs on the user's account (approved; machine's default profile) plus a
logged-out run; scrubbed fixtures in `crates/providers/tests/fixtures/cursor/`. The public docs
(`cursor.com/docs/cli/...`) redirect to `docs.grok.com` as of this date, so these recordings are
the source of truth.

- `status --format json`: pretty-printed `{"status", "isAuthenticated", "hasAccessToken",
  "hasRefreshToken", "userInfo"{email,...} | "message"}`; exit 0 either way. Swarm reads only
  `isAuthenticated`.
- Prompt on stdin works only through the `node` entry (`versions\<v>\node.exe index.js`); the
  PowerShell launcher `cursor-agent.ps1` does not forward stdin → "Error: No prompt provided for
  print mode". `platform::program` already bypasses the launcher.
- stream-json lines: `system/init{apiKeySource,cwd,session_id,model,permissionMode}`,
  `user` (prompt echo), `thinking{subtype: delta|completed}`, `assistant{message.content[{type:text}]}`,
  `tool_call{subtype: started|completed, call_id, tool_call{<name>ToolCall{args, result{success|...}}}}`
  (seen: `globToolCall{globPattern}`, `grepToolCall{pattern,path}`, `editToolCall{path}`),
  `result{subtype,is_error,result,session_id,request_id,duration_ms,usage{inputTokens,outputTokens,
  cacheReadTokens,cacheWriteTokens,reasoningTokens}}`. No cost. `result` is all assistant text
  concatenated.
- `call_id` values contain a newline; ids are matched, never shown.
- `--resume <session_id>` with the prompt on stdin continues the chat; same session id.
- No JSON-schema flag. `--output-format json` prints only the `result` object. Swarm adds the
  schema to the prompt and parses `result` (whole text, or one code fence).
- `permissionMode` reports `default` even with `--force`; the edit ran without prompts.
- Logged out: no stdout, stderr `Error: Authentication required. Please run 'agent login' ...`,
  exit 1. The login check happens before the prompt is read.
- Not observed live: usage limits, admin-disabled headless, rejected tool calls (handled by shape:
  stderr `Error:` lines, `is_error` results, non-`success` tool results → warnings).

## Antigravity CLI (`agy`) — recorded behaviour (1.5.24, 2026-12-04)

Installed at `%LOCALAPPDATA%\agy\bin\agy.exe` (native binary, no shim). Captured with tiny runs
on the user's signed-in account (approved); scrubbed fixtures in
`crates/providers/tests/fixtures/antigravity/`.

- **Login is machine-wide on Windows.** Stored in Windows Credential Manager under the fixed
  target `gemini:antigravity`. Overriding `HOME`, `USERPROFILE`, `APPDATA` and `LOCALAPPDATA`
  together still shows the account; no variable or flag for the credential store was found. So:
  one Antigravity account per OS user. `HOME`/`USERPROFILE` do move state
  (`.gemini\antigravity-cli\` conversations, logs, `.gemini\config\`).
- No `login`/`status` subcommands. Sign in by running `agy` interactively. Login check:
  `agy usage --json` → `{"status":"SUCCESS","response":"<table>","command":{"data":{"groups":[{name,
  buckets:[{id,window:"weekly"|"5h",remaining_fraction,reset_time}]}]}}}` (also the quota
  source for headroom). Logged-out shape not observed (cannot log out one profile).
- Headroom is the smallest `remaining_fraction` across all groups and buckets, in permille.
- `-p`/`--print` takes the prompt as its **value** (`-p -` is the literal prompt "-"; `-p` last
  errors "flag needs an argument"). For stdin use `--input-format stream-json` (with
  `--output-format stream-json`, no `-p`): one NDJSON line per turn,
  `{"event":"user","message":{"role":"user","content":"..."}}`. A UTF-8 BOM is rejected
  ("invalid character '\ufeff'") — PowerShell 5.1 pipes add one, so test from bash.
- Output: `init{conversation_id, init{cwd, tools[], permission_mode:"request-review"}}`,
  `step_update{conversation_id, step_index, state: ACTIVE|DONE|ERROR, step_type:
  user_input|agent_response|tool|system_message|finish, text_delta, usage, tool_name,
  tool_info{name, parameters{Path|CommandLine...}, output, error{type,message}}}`,
  `result{conversation_id, status: SUCCESS|ERROR, response, error, finished_reason,
  structured_output, json_schema, num_turns, usage{input_tokens,output_tokens,thinking_tokens,
  cache_read_tokens,total_tokens}, denied_actions[{action,display_name}]}`. No cost.
- `--json-schema <inline or file>` → `result.structured_output`; `response` holds the raw text.
- `--conversation <id>` resumes; same id; `num_turns` counts the whole conversation.
- **Headless denies shell commands** even with `--mode accept-edits`: the step goes `ERROR`
  ("user denied permission to run command"), the result is still `SUCCESS` with empty
  `response`, `denied_actions:[{"action":"command","display_name":"Bash"}]`, exit 0, and stderr
  says `jetski: no output produced — ... Add an allow-rule under permissions.allow in
  settings.json ... or --dangerously-skip-permissions`. Swarm reports this as a failure.
- **Modes (seen driving agy as a worker):** `--mode auto` errors "not available for this
  account"; the default mode denies even `read_file`; `--mode accept-edits` allows reads and
  edits, but the first denied `run_command` ends the turn. Worker prompts for agy must say
  "do not run commands" up front; Swarm runs the checks itself.
- Stdin errors: `result.status:"ERROR"` with `error`, exit 1, `error: ...` on stderr.
- Not observed: usage-limit errors (handled by text: quota / RESOURCE_EXHAUSTED / 429 / rate
  limit), the non-TTY stdout hangs reported for some versions (none seen with 1.5.24; the
  driver deadline covers it).

## Effort tiers (2026-12-04)

Flags below were checked from each CLI's `--help` on 2026-12-04 and have **not yet been verified
in a live run**.

| Provider (CLI version) | Model & effort flags (`--help`) | Light | Standard | Heavy |
|---|---|---|---|---|
| Claude Code (`2.1.336`) | `--model <alias or full name>` (aliases `fable`, `opus`, `sonnet`), `--effort <low\|medium\|high\|xhigh\|max>` | `--model sonnet --effort low` | `--effort medium` | `--model opus --effort high` |
| Codex CLI (`0.174.0`) | `-m` / `--model`, `-c model_reasoning_effort=<low\|medium\|high\|xhigh>` | `-c model_reasoning_effort=low` | `-c model_reasoning_effort=medium` | `-c model_reasoning_effort=high` |
| Antigravity CLI (`agy` `1.5.24`) | `--model <id>`, `--effort <low\|medium\|high\|xhigh\|max>` | `--effort low` | `--effort medium` | `--effort high` |
| Cursor Agent (`2026.12.02`) | `--model <id>` (no separate effort flag; effort is part of the model id, default `auto`) | `--model gpt-5.3-codex-low` | *(none; keep user/auto model)* | `--model gpt-5.3-codex-high` |

- When an agent has an explicit model configured, Swarm drops the tier table's model flags
  (`--model` / `-m` pairs) and keeps only the effort flags (`tier_args_for` in
  `crates/providers/src/tiers.rs`).

