//! Project Swarm desktop app (egui).
#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use swarm_platform::profiles::AppDirs;

#[derive(Debug, Parser)]
#[command(name = "swarm", version, about = "Project Swarm desktop app")]
struct Args {
    /// Swarm's data folder (default: SWARM_HOME, else the per-user data folder).
    #[arg(long, value_name = "PATH")]
    data_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let app = match args.data_dir {
        Some(dir) => {
            let dir = std::path::absolute(&dir)
                .with_context(|| format!("invalid data folder {dir:?}"))?;
            AppDirs::new(dir, &std::env::temp_dir())?
        }
        None => AppDirs::from_env()?,
    };
    swarm_ui::run(app.root().to_path_buf()).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}
