# Antigravity CLI (`agy`) output fixtures

Recorded from agy 1.5.24 on 2026-12-04 with
`agy --input-format stream-json --output-format stream-json --mode accept-edits --print-timeout <n>s`
and one `{"event":"user","message":{"role":"user","content":"..."}}` line on stdin, in a scratch
git repo. Scrubbed: conversation ids replaced with fake UUIDs (consistently, so `resume.jsonl`
shares `reply.jsonl`'s id), workspace paths replaced with `C:\work`, the `init` tool list emptied.

- `reply.jsonl`: reply-only turn.
- `edit.jsonl`: `read_file` + `edit_file` steps on `notes.txt`.
- `schema.jsonl`: `--json-schema` run; answer in `result.structured_output`.
- `resume.jsonl`: `--conversation <id>` of the reply run.
- `schema_denied.jsonl` + `schema_denied.stderr`: the agent tried a shell command, headless mode
  denied it; the result still says `SUCCESS` (exit 0) with an empty response.
- `error_result.jsonl`: stdin message sent with a UTF-8 BOM → `status: ERROR`, exit 1.
