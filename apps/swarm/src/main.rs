//! Project Swarm desktop app (egui).
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use clap::Parser;
use swarm_core::ProviderKind;
use swarm_platform::profiles::{AppDirs, DataDirNotice};
use swarm_providers::{
    AntigravityProvider, ClaudeProvider, CodexProvider, CursorProvider, Provider,
};
use swarm_ui::ProviderFactory;

#[derive(Debug, Parser)]
#[command(name = "swarm", version, about = "Project Swarm desktop app")]
struct Args {
    /// Swarm's data folder (default: SWARM_HOME, else the per-user data folder).
    #[arg(long, value_name = "PATH")]
    data_dir: Option<PathBuf>,
}

/// Real provider adapters (same mapping as swarm-cli; this app does not depend on swarm-cli).
fn real_provider(kind: ProviderKind, model: Option<String>) -> Box<dyn Provider> {
    match kind {
        ProviderKind::Claude => Box::new(ClaudeProvider {
            model,
            ..ClaudeProvider::default()
        }),
        ProviderKind::Codex => Box::new(CodexProvider { model }),
        ProviderKind::Antigravity => Box::new(AntigravityProvider { model }),
        ProviderKind::Cursor => Box::new(CursorProvider { model }),
    }
}

fn real_providers() -> ProviderFactory {
    Arc::new(real_provider)
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let (app, notices) = match args.data_dir {
        Some(dir) => {
            let dir = std::path::absolute(&dir)
                .with_context(|| format!("invalid data folder {dir:?}"))?;
            (AppDirs::new(dir, &std::env::temp_dir())?, Vec::new())
        }
        None => AppDirs::from_env_with_notices()?,
    };
    let notice_text: Vec<String> = notices.into_iter().map(format_notice).collect();
    swarm_ui::run(app.root().to_path_buf(), real_providers(), notice_text)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

fn format_notice(notice: DataDirNotice) -> String {
    format!("swarm: {notice}")
}
