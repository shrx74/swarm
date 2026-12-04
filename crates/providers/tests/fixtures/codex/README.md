# Codex CLI output fixtures

Recorded from codex-cli 0.174.0 on 2026-12-04 with
`codex --no-daemon exec --json --sandbox workspace-write -C <dir> -` (prompt on stdin) in a scratch
git repo. Scrubbed: thread ids replaced with fake UUIDs (consistently, so `resume.jsonl` shares
`reply.jsonl`'s id), user folder replaced with `C:\Users\someone`, cf-ray and request ids zeroed.

- `reply.jsonl`: reply-only turn (two ignored-config `error` items = warnings).
- `edit.jsonl`: two `command_execution` items (started + completed) editing `notes.txt`.
- `schema.jsonl`: `--output-schema` run; the JSON answer is the last `agent_message` text.
- `resume.jsonl`: `exec resume --json ... <id> -` of the reply run; same thread id.
- `not_logged_in.jsonl`: run with an empty `CODEX_HOME` (no plan usage): `Reconnecting...` errors,
  a transport-fallback item, final `error` and `turn.failed` with 401. Trimmed to the first and
  last reconnect of each transport.
