//! `swarm-cli data remove`: wipe the data folder and agent profiles (non-MSI installs).

use std::io::Write;
use std::path::Path;

use swarm_platform::profiles::{self, DataRemovalPlan, ProfileError};

/// Print what would be deleted. With `yes`, delete it; without, delete nothing.
pub fn remove(root: &Path, yes: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    let plan = profiles::prepare_data_removal(root).map_err(format_prepare_error)?;
    write_plan(&plan, out)?;
    if !yes {
        writeln!(
            out,
            "Nothing deleted. Pass --yes to delete the data folder and agent logins."
        )?;
        return Ok(());
    }
    match profiles::remove_data_folder(root) {
        Ok(done) => {
            writeln!(
                out,
                "Deleted data folder {} ({} agent profile{}).",
                done.root.display(),
                done.profile_count,
                if done.profile_count == 1 { "" } else { "s" }
            )?;
            Ok(())
        }
        Err(ProfileError::DataRemoveFailed {
            path,
            failures,
            summary: _,
        }) => {
            for (failed, err) in &failures {
                writeln!(out, "failed: {}: {err}", failed.display())?;
            }
            anyhow::bail!(
                "could not fully delete the data folder {} ({} failure{})",
                path.display(),
                failures.len(),
                if failures.len() == 1 { "" } else { "s" }
            );
        }
        Err(err) => Err(format_prepare_error(err)),
    }
}

fn write_plan(plan: &DataRemovalPlan, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(out, "Will delete:")?;
    writeln!(out, "  data folder: {}", plan.root.display())?;
    writeln!(out, "  agent profiles: {}", plan.profile_count)?;
    Ok(())
}

fn format_prepare_error(err: ProfileError) -> anyhow::Error {
    anyhow::Error::new(err)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use swarm_platform::profiles::{DATA_DB_FILE, MARKER_FILE};

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir()
            .join("swarm-cli-data-tests")
            .join(format!(
                "{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn without_yes_prints_plan_and_keeps_folder() {
        let root = temp_root("preview");
        std::fs::write(root.join(DATA_DB_FILE), b"db").unwrap();
        let profile = root.join("profiles").join("claude-1");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join(MARKER_FILE),
            br#"{"version":1,"agent":"claude-1","provider":"claude"}"#,
        )
        .unwrap();

        let mut out = Vec::new();
        remove(&root, false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Will delete:"), "{text}");
        // CI temp dirs may be 8.3 short paths (RUNNER~1) while the output is the long form.
        let leaf = root.file_name().unwrap().to_string_lossy().into_owned();
        assert!(text.contains(&leaf), "{text}");
        assert!(text.contains("agent profiles: 1"), "{text}");
        assert!(text.contains("Nothing deleted"), "{text}");
        assert!(root.join(DATA_DB_FILE).is_file());
    }

    #[test]
    fn with_yes_deletes_folder() {
        let root = temp_root("wipe");
        std::fs::write(root.join(DATA_DB_FILE), b"db").unwrap();
        let mut out = Vec::new();
        remove(&root, true, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Deleted data folder"), "{text}");
        assert!(!root.exists());
    }

    #[test]
    fn refuses_non_swarm_folder() {
        let root = temp_root("junk");
        std::fs::write(root.join("notes.txt"), b"hi").unwrap();
        let mut out = Vec::new();
        let err = remove(&root, true, &mut out).unwrap_err();
        assert!(
            err.to_string()
                .contains("does not look like a Swarm data folder"),
            "{err}"
        );
        assert!(root.join("notes.txt").is_file());
    }
}
