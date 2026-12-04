//! Crash-safe file writes.
//!
//! [`write_atomic`] writes to a uniquely named temporary file in the same folder, flushes it to
//! disk, then renames it over the target. Readers see either the old contents or the new ones,
//! never a mix, and a crash mid-write leaves the old file intact (plus, at worst, a stray
//! `.*.swarm-tmp` file that [`write_atomic`] never reuses).
//!
//! These are blocking calls; async code should run them with `tokio::task::spawn_blocking`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Suffix of temporary files, so leftovers are easy to recognise.
pub const TEMP_SUFFIX: &str = ".swarm-tmp";

/// How many times to retry a rename that Windows refuses because another process briefly has
/// the target open (antivirus, indexer, a reader).
const RENAME_ATTEMPTS: u32 = 10;

/// Replace `path` with `contents` atomically. The parent folder must exist.
pub fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if path.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("{} is a directory", path.display()),
        ));
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} has no file name", path.display()),
            )
        })?
        .to_string_lossy()
        .into_owned();

    let (tmp_path, mut file) = create_temp(&parent, &name)?;
    let result = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        rename_with_retry(&tmp_path, path)?;
        sync_dir(&parent);
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

fn create_temp(dir: &Path, name: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    for _ in 0..16 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{name}.{}.{n}{TEMP_SUFFIX}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not find a free temporary file name",
    ))
}

fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if is_transient(&e) && attempt + 1 < RENAME_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(5 * u64::from(attempt)));
            }
            Err(e) => return Err(e),
        }
    }
}

/// On Windows a rename over a file that someone has open without delete-sharing fails with
/// "access denied"/"sharing violation" until they close it.
fn is_transient(e: &std::io::Error) -> bool {
    cfg!(windows)
        && (e.kind() == std::io::ErrorKind::PermissionDenied
            // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
            || matches!(e.raw_os_error(), Some(32 | 33)))
}

/// Make the rename itself durable. Windows has no portable way to sync a folder; NTFS journals
/// the rename.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_folder(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("swarm atomic {tag} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(TEMP_SUFFIX))
            .collect()
    }

    #[test]
    fn creates_and_replaces() {
        let dir = temp_folder("replace");
        let path = dir.join("state file.json");
        write_atomic(&path, b"one").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        write_atomic(&path, b"two, longer than one").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two, longer than one");
        write_atomic(&path, b"").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        assert!(leftovers(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_folder_fails_cleanly() {
        let dir = temp_folder("missing");
        let err = write_atomic(&dir.join("nope").join("x.json"), b"x").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(leftovers(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_to_replace_a_directory() {
        let dir = temp_folder("dir target");
        let target = dir.join("folder");
        std::fs::create_dir(&target).unwrap();
        assert!(write_atomic(&target, b"x").is_err());
        assert!(target.is_dir());
        assert!(leftovers(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn readers_never_see_a_partial_file() {
        let dir = temp_folder("readers");
        let path = dir.join("big.bin");
        let a = vec![b'a'; 256 * 1024];
        let b = vec![b'b'; 300 * 1024];
        write_atomic(&path, &a).unwrap();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (path, a, b, stop) = (path.clone(), a.clone(), b.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut reads = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    // A read may fail while Windows swaps the file; it must never be partial.
                    if let Ok(got) = std::fs::read(&path) {
                        assert!(got == a || got == b, "partial read of {} bytes", got.len());
                        reads += 1;
                    }
                }
                reads
            })
        };
        let writers: Vec<_> = (0..4)
            .map(|i| {
                let (path, a, b) = (path.clone(), a.clone(), b.clone());
                std::thread::spawn(move || {
                    for j in 0..25 {
                        let data = if (i + j) % 2 == 0 { &a } else { &b };
                        write_atomic(&path, data).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let reads = reader.join().unwrap();
        assert!(reads > 0, "reader never got a successful read");
        let last = std::fs::read(&path).unwrap();
        assert!(last == a || last == b);
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
