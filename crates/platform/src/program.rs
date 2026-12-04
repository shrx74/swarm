//! Find how to start a CLI by name, without going through a shell.
//!
//! On Windows, npm installs a CLI as a `.cmd` batch file that runs `node <script>`, and Cursor
//! installs a `.cmd` that runs PowerShell 5.1, which runs `node index.js`. Starting those through
//! `cmd.exe` or PowerShell re-parses every argument (`"`, `%`, `^`, `&` get mangled), so instead
//! [`resolve`] reads the launcher and returns the real `node` + script to run. Unknown batch files
//! are refused rather than run through `cmd.exe`.
//!
//! On Unix, npm installs a symlink to a script with a shebang, which the OS runs directly.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Batch launchers larger than this are not npm or Cursor shims; don't read them.
const MAX_SHIM_BYTES: u64 = 64 * 1024;

/// How to start a program: run `program` with `prefix_args` before the caller's own arguments,
/// with `env` added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Executable to start.
    pub program: PathBuf,
    /// Arguments that come before the caller's (e.g. the script path for `node`).
    pub prefix_args: Vec<OsString>,
    /// Environment variables the original launcher would have set.
    pub env: Vec<(OsString, OsString)>,
    /// What was found on `PATH` (the shim itself, or the program when it is not a shim).
    pub found: PathBuf,
}

impl Launch {
    fn direct(path: PathBuf) -> Self {
        Self {
            program: path.clone(),
            prefix_args: Vec::new(),
            env: Vec::new(),
            found: path,
        }
    }
}

/// Why a program could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// Nothing with that name on `PATH`.
    #[error("{name:?} was not found on PATH")]
    NotFound {
        /// Name that was looked up.
        name: String,
    },
    /// Found a batch file we don't know how to bypass.
    #[error(
        "{path:?} is a batch launcher Swarm does not recognise; it will not run it through cmd.exe"
    )]
    UnsupportedShim {
        /// The launcher.
        path: PathBuf,
    },
    /// Recognised the launcher, but what it points to is missing.
    #[error("launcher {shim:?} points to {missing:?}, which does not exist")]
    BrokenShim {
        /// The launcher.
        shim: PathBuf,
        /// The missing script, interpreter or version folder.
        missing: PathBuf,
    },
    /// Reading the launcher failed.
    #[error("could not read launcher {path:?}: {source}")]
    Io {
        /// The launcher.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// Resolve `name` using the current `PATH`.
pub fn resolve(name: &str) -> Result<Launch, ResolveError> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    resolve_in(name, &path)
}

/// Resolve `name` using the given `PATH` value. `name` may also be a path to a file.
pub fn resolve_in(name: &str, path_var: &OsStr) -> Result<Launch, ResolveError> {
    let found = find_on_path(name, path_var).ok_or_else(|| ResolveError::NotFound {
        name: name.to_owned(),
    })?;
    if is_batch(&found) {
        resolve_batch(&found, path_var)
    } else {
        Ok(Launch::direct(found))
    }
}

/// Extensions tried, in order, for a bare name on Windows. `.ps1` and extension-less npm files
/// are deliberately skipped: `CreateProcess` cannot start them.
#[cfg(windows)]
const EXTENSIONS: &[&str] = &["exe", "cmd", "bat"];

fn find_on_path(name: &str, path_var: &OsStr) -> Option<PathBuf> {
    let as_path = Path::new(name);
    if as_path.components().count() > 1 || as_path.is_absolute() {
        return candidates(as_path).into_iter().find(|p| is_runnable(p));
    }
    std::env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| candidates(&dir.join(name)))
        .find(|p| is_runnable(p))
}

#[cfg(windows)]
fn candidates(base: &Path) -> Vec<PathBuf> {
    let has_known_ext = base
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)));
    if has_known_ext {
        return vec![base.to_path_buf()];
    }
    EXTENSIONS
        .iter()
        .map(|ext| {
            let mut s = base.as_os_str().to_owned();
            s.push(".");
            s.push(ext);
            PathBuf::from(s)
        })
        .collect()
}

#[cfg(not(windows))]
fn candidates(base: &Path) -> Vec<PathBuf> {
    vec![base.to_path_buf()]
}

#[cfg(windows)]
fn is_runnable(p: &Path) -> bool {
    p.is_file()
}

#[cfg(unix)]
fn is_runnable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(any(windows, unix)))]
fn is_runnable(p: &Path) -> bool {
    p.is_file()
}

fn is_batch(p: &Path) -> bool {
    p.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

fn resolve_batch(shim: &Path, path_var: &OsStr) -> Result<Launch, ResolveError> {
    let io = |source| ResolveError::Io {
        path: shim.to_path_buf(),
        source,
    };
    let len = std::fs::metadata(shim).map_err(io)?.len();
    if len > MAX_SHIM_BYTES {
        return Err(ResolveError::UnsupportedShim {
            path: shim.to_path_buf(),
        });
    }
    let text = String::from_utf8_lossy(&std::fs::read(shim).map_err(io)?).into_owned();
    let dir = shim.parent().unwrap_or(Path::new("."));

    if let Some(rel) = npm_script(&text) {
        return npm_launch(shim, dir, &rel, path_var);
    }
    if is_cursor_launcher(&text) {
        return cursor_launch(shim, dir);
    }
    Err(ResolveError::UnsupportedShim {
        path: shim.to_path_buf(),
    })
}

/// From an npm `.cmd` shim, the script path relative to the shim folder, e.g.
/// `node_modules\@openai\codex\bin\codex.js`. npm writes it as `"%dp0%\<rel>"` (older versions:
/// `"%~dp0\<rel>"`).
pub(crate) fn npm_script(text: &str) -> Option<String> {
    for marker in ["\"%dp0%\\", "\"%~dp0\\"] {
        for (start, _) in text.match_indices(marker) {
            let rest = text.get(start.saturating_add(marker.len())..)?;
            let end = rest.find('"')?;
            let rel = rest.get(..end)?;
            let lower = rel.to_ascii_lowercase();
            let is_script = [".js", ".cjs", ".mjs"].iter().any(|e| lower.ends_with(e));
            if is_script && !rel.contains('%') && !rel.split(['\\', '/']).any(|c| c == "..") {
                return Some(rel.to_owned());
            }
        }
    }
    None
}

fn npm_launch(
    shim: &Path,
    dir: &Path,
    rel: &str,
    path_var: &OsStr,
) -> Result<Launch, ResolveError> {
    let script = rel
        .split(['\\', '/'])
        .filter(|c| !c.is_empty())
        .fold(dir.to_path_buf(), |p, c| p.join(c));
    if !script.is_file() {
        return Err(ResolveError::BrokenShim {
            shim: shim.to_path_buf(),
            missing: script,
        });
    }
    // Same rule as the shim: a node.exe next to it wins, else `node` on PATH.
    let local_node = dir.join(node_exe_name());
    let node = if local_node.is_file() {
        local_node
    } else {
        find_on_path(node_exe_name(), path_var)
            .filter(|p| !is_batch(p))
            .ok_or_else(|| ResolveError::BrokenShim {
                shim: shim.to_path_buf(),
                missing: PathBuf::from(node_exe_name()),
            })?
    };
    Ok(Launch {
        program: node,
        prefix_args: vec![script.into_os_string()],
        env: Vec::new(),
        found: shim.to_path_buf(),
    })
}

fn node_exe_name() -> &'static str {
    if cfg!(windows) { "node.exe" } else { "node" }
}

fn is_cursor_launcher(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("cursor_invoked_as") && lower.contains(".ps1")
}

/// Cursor's launcher runs `<dir>\node.exe <dir>\index.js` if present, otherwise the newest
/// `<dir>\versions\<version>\node.exe index.js`. It also sets `CURSOR_INVOKED_AS`.
fn cursor_launch(shim: &Path, dir: &Path) -> Result<Launch, ResolveError> {
    let invoked_as = shim
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_default();
    let env = vec![(OsString::from("CURSOR_INVOKED_AS"), invoked_as)];

    let pick = |root: &Path| -> Option<Launch> {
        let node = root.join(node_exe_name());
        let index = root.join("index.js");
        (node.is_file() && index.is_file()).then(|| Launch {
            program: node,
            prefix_args: vec![index.into_os_string()],
            env: env.clone(),
            found: shim.to_path_buf(),
        })
    };
    if let Some(launch) = pick(dir) {
        return Ok(launch);
    }
    let versions = dir.join("versions");
    let newest = newest_cursor_version(&versions).ok_or_else(|| ResolveError::BrokenShim {
        shim: shim.to_path_buf(),
        missing: versions.clone(),
    })?;
    let root = versions.join(&newest);
    pick(&root).ok_or_else(|| ResolveError::BrokenShim {
        shim: shim.to_path_buf(),
        missing: root.join("index.js"),
    })
}

fn newest_cursor_version(versions: &Path) -> Option<String> {
    let entries = std::fs::read_dir(versions).ok()?;
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|name| cursor_version_key(&name).map(|key| (key, name)))
        .max()
        .map(|(_, name)| name)
}

/// Sort key for Cursor version folders: `YYYY.MM.DD-<hex>` or `YYYY.MM.DD-HH-MM-SS-<hex>`.
pub(crate) fn cursor_version_key(name: &str) -> Option<[u32; 6]> {
    let (date, rest) = name.split_once('-')?;
    let mut d = date.split('.');
    let (y, m, day) = (d.next()?, d.next()?, d.next()?);
    if d.next().is_some() || y.len() != 4 {
        return None;
    }
    let parts: Vec<&str> = rest.split('-').collect();
    let (time, commit) = match parts.as_slice() {
        [commit] => ([0, 0, 0], *commit),
        [h, mi, s, commit] if [h, mi, s].iter().all(|p| p.len() == 2) => (
            [h.parse().ok()?, mi.parse().ok()?, s.parse().ok()?],
            *commit,
        ),
        _ => return None,
    };
    if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [hh, mm, ss] = time;
    Some([
        y.parse().ok()?,
        m.parse().ok()?,
        day.parse().ok()?,
        hh,
        mm,
        ss,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const NPM_SHIM: &str = r#"@ECHO off
GOTO start
:find_dp0
SET dp0=%~dp0
EXIT /b
:start
SETLOCAL
CALL :find_dp0

IF EXIST "%dp0%\node.exe" (
  SET "_prog=%dp0%\node.exe"
) ELSE (
  SET "_prog=node"
  SET PATHEXT=%PATHEXT:;.JS;=;%
)

endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%"  "%dp0%\node_modules\@openai\codex\bin\codex.js" %*
"#;

    #[test]
    fn finds_npm_script_in_real_shim() {
        assert_eq!(
            npm_script(NPM_SHIM).as_deref(),
            Some(r"node_modules\@openai\codex\bin\codex.js")
        );
        // The `node.exe` reference in the same file is not mistaken for the script.
        assert_eq!(
            npm_script(r#""%~dp0\node_modules\x\cli.mjs" %*"#).as_deref(),
            Some(r"node_modules\x\cli.mjs")
        );
    }

    #[test]
    fn rejects_npm_scripts_that_escape_or_use_variables() {
        assert_eq!(npm_script(r#""%dp0%\..\evil.js" %*"#), None);
        assert_eq!(npm_script(r#""%dp0%\%OTHER%\a.js" %*"#), None);
        assert_eq!(npm_script("@echo off\r\nfoo.exe %*"), None);
    }

    #[test]
    fn cursor_version_keys_order_correctly() {
        let old = cursor_version_key("2026.11.30-abc123").unwrap();
        let new_date = cursor_version_key("2026.12.2-8b70b6c").unwrap();
        let same_day_later = cursor_version_key("2026.12.02-10-00-00-ffff").unwrap();
        assert!(old < new_date && new_date < same_day_later);
        for bad in [
            "junk",
            "2026.12-abc",
            "2026.12.02-",
            "2026.12.02-xyz",
            "26.12.02-abc",
        ] {
            assert!(cursor_version_key(bad).is_none(), "{bad}");
        }
    }
}
