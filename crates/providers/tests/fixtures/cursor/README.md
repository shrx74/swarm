# Cursor Agent output fixtures

Recorded from Cursor Agent 2026.12.02-8b70b6c on 2026-12-04 with
`node.exe index.js -p --force --trust --output-format stream-json --workspace <dir>` (prompt on
stdin) in a scratch git repo. Scrubbed: session, request and call ids replaced with fake UUIDs
(consistently, so `resume.jsonl` shares `reply.jsonl`'s id), workspace paths replaced with
`C:\work` (in values and object keys), user folder with `C:\Users\someone`; thinking deltas
trimmed to two per run.

- `reply.jsonl`: reply-only turn.
- `edit.jsonl`: glob, grep and edit tool calls (started + completed) on `notes.txt`.
- `resume.jsonl`: `--resume <id>` of the reply run.
- `json_result.json`: `--output-format json` run asked for a JSON answer; `result` is the JSON text.
