# Pitfalls

- **Windows PowerShell 5.1 `Set-Content -Encoding utf8` writes a UTF-8 BOM.** Cargo tolerates it in
  `Cargo.toml`, other tools may not. Edit files with the editor tools or `[IO.File]::WriteAllText`.
- **Git Bash mangles paths for npm shims** (`codex`, `gemini` fail with "Cannot find module
  C:\Program Files\Git\Users\..."). Run provider CLIs from PowerShell/cmd; Swarm must resolve the
  `.cmd` shim itself.
- **Checking out `main` overwrites local-only `docs/`** while `main` still tracks it (ignored files
  are not protected). Branch from the latest feature branch until the stack is merged.
- **A run lasts until the whole process tree exits** (job object / process group wait). A CLI that
  leaves a background daemon (Codex's shared server) keeps the run alive until its deadline:
  disable daemons with flags such as `codex --no-daemon`.
- **Tests run `fake-agent` from `crates/testkit/tests/`**, because `CARGO_BIN_EXE_*` only exists in
  the binary's own package. Put process/engine end-to-end tests there.
- **Atomic `fetch_update` is deprecated on current stable** (renamed `try_update`); `-D warnings`
  turns that into a build error.
- **Never start a provider CLI through `cmd.exe` or PowerShell.** npm `.cmd` shims and Cursor's
  `.cmd` → PowerShell 5.1 launcher re-parse arguments (`"`, `%`, `^`, `&`). Use
  `platform::program::resolve`, which runs `node <script>` directly.
- **Cursor keeps several versions** under `%LOCALAPPDATA%\cursor-agent\versions`; its launcher
  picks the newest. Version folder names come in two formats (with and without `-HH-MM-SS`).
- **Don't set env vars in tests** (`std::env::set_var` is `unsafe` in edition 2024 and races
  between test threads). Pass values in instead, e.g. `AppDirs::new(root, temp)`.
- **Profile deletion must not follow links.** `symlink_metadata` + the Windows reparse-point
  attribute catch symlinks and junctions; a junction needs no admin rights to create.
- **Windows `rename` over an open file fails** with access denied / sharing violation while any
  reader has it open. `write_atomic` retries ~10 times with backoff; don't hold Swarm's own files
  open longer than needed.
- **Cursor: `HOME`/`USERPROFILE` do not isolate the login on Windows** — it lives under
  `%APPDATA%`. Override `APPDATA` too, and always prove isolation with the machine logged in.
- **Cursor's PowerShell launcher drops stdin.** Run the `node` entry directly (Swarm does).
- **Scrub JSON object keys too**, not only values: Cursor's grep results use the workspace path
  as a key. Grep fixtures for the user name before committing.
- **Python inline in bash heredocs still mangles `\U`** in string literals; write scrub scripts to
  a file and use raw strings.
- **agy keeps its login in Windows Credential Manager** (`gemini:antigravity`): no folder
  override isolates it. One Antigravity account per OS user.
- **agy `-p -` is not stdin**; it sends the prompt "-". Use `--input-format stream-json`.
- **PowerShell 5.1 pipes a BOM into native programs' stdin** even with `$OutputEncoding` set;
  agy rejects it. Swarm writes raw bytes, so only manual tests are affected — use bash.
- **agy exits 0 with `SUCCESS` when a headless tool denial left it with no answer.** Check
  `denied_actions` and `response`, never the exit code alone.
- **ConPTY shows nothing until the cursor-position query is answered.** Every new pseudo-console
  starts by sending `ESC[6n`; without a reply (`ESC[row;colR`) no child output arrives.
  `platform::pty` answers it by default (`answer_cursor_queries`); turn that off only behind a
  real terminal emulator that answers itself.
- **ConPTY never sends EOF when the child exits** — the reader blocks until the pseudo-console is
  closed. `platform::pty` closes it from the waiter thread after the child exits.
- **Bash heredocs turn `\x1b` in Python strings into a raw ESC byte** in generated Rust; write
  such edits from a script file and grep for `$'\x1b'` afterwards.
- **Never edit a shipped migration**; add a new numbered one. `user_version` is the schema
  version, and `Store::open` backs the file up before upgrading it.
- **`PRAGMA` statements take no bound parameters** — the migration runner formats the version
  number (a `u32` from our own list) into the SQL; never format user input into SQL.
- **Tests in another package can't see `CARGO_BIN_EXE_fake-agent`.** Use
  `swarm_testkit::fake_agent_exe()`, which searches upward from the test executable: Cargo
  1.100 puts test binaries in `target/debug/build/<pkg>/<hash>/out/`, not `deps/`.
- **Windows reports key releases** to raw-mode readers; ignore `KeyEventKind::Release` or every
  key is typed twice.

- **GitHub's Windows runners set TEMP to a short 8.3 path** (`C:\Users\RUNNER~1\...`). Paths that
  went through `dunce::canonicalize` come back long, so compare canonical against canonical. To
  reproduce locally: `subst S: <folder>` and run the tests with `TEMP=S:\`.
- **Code behind `#[cfg(windows)]` is not linted on Linux.** A function whose Windows-only block
  sits between `return true` and `false` trips `clippy::needless_bool` on Linux only; split the
  platform part into its own `#[cfg]` function.
- **Lint the Linux build from Windows before pushing:** `rustup target add
  x86_64-unknown-linux-gnu`, then `CC_x86_64_unknown_linux_gnu=gcc
  AR_x86_64_unknown_linux_gnu=ar cargo clippy --workspace --all-targets --target
  x86_64-unknown-linux-gnu -- -D warnings` (MinGW gcc is enough to build bundled SQLite for a
  check; it does not link or run tests).
