//! Prompts too large or too awkward for a command line go in a file the CLI reads.
//!
//! The file is created with `create_new` (never overwrites), lives in a folder the caller picks
//! (an agent's profile or run folder, never the worktree), and is deleted when dropped.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A prompt written to disk, deleted on drop.
#[derive(Debug)]
pub struct PromptFile {
    path: PathBuf,
}

impl PromptFile {
    /// Write `text` to a new, uniquely named `.md` file in `dir` (created if missing).
    pub fn create(dir: &Path, text: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        for _ in 0..16 {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let path = dir.join(format!("prompt-{}-{n}-{nanos}.md", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let guard = Self { path };
                    file.write_all(text.as_bytes())?;
                    file.sync_all()?;
                    return Ok(guard);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not find a free prompt file name",
        ))
    }

    /// Where the prompt is.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PromptFile {
    fn drop(&mut self) {
        // Best effort: a failure here must not crash anything.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_then_deletes_on_drop() {
        let dir = std::env::temp_dir().join(format!("swarm prompt files {}", std::process::id()));
        let text = "line 1\n\"quoted\" — ü\n";
        let a = PromptFile::create(&dir, text).unwrap();
        let b = PromptFile::create(&dir, "other").unwrap();
        assert_ne!(a.path(), b.path());
        assert_eq!(std::fs::read_to_string(a.path()).unwrap(), text);
        let path = a.path().to_path_buf();
        drop(a);
        assert!(!path.exists());
        assert!(b.path().exists());
        drop(b);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
