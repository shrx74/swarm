# Claude Code output fixtures

Recorded from Claude Code 2.1.336 on 2026-12-04 with
`claude -p --output-format stream-json --verbose --permission-mode acceptEdits --permission-prompts none`
(`schema_result.jsonl`: `--output-format json --json-schema ...`). Scrubbed: session ids and
UUIDs replaced, local paths replaced with `C:\work`, startup/timing/plugin details removed.

- `reply.jsonl`: reply-only turn.
- `edit.jsonl`: Read + Edit tool calls on `notes.txt`.
- `schema_result.jsonl`: result with `structured_output`.
- `synthetic_rate_limited.jsonl`: **hand-written** from the real line shapes (a rejected
  `rate_limit_event` and a 429 error result); not captured from a real limit.
