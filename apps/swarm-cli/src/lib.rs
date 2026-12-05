//! Project Swarm headless CLI, as a library so tests can drive it with fake providers.
//!
//! `main.rs` parses arguments and owns the terminal; the commands here take a [`Cli`] and a
//! writer, so everything except the keyboard is testable.
#![forbid(unsafe_code)]

pub mod agent;
pub mod data;
pub mod doctor;
pub mod entry;
pub mod keys;
pub mod login;
pub mod preview;
pub mod recover;
pub mod run;
pub mod studio;
pub mod task;
pub mod usage;
pub mod watch;

use std::sync::Arc;

use anyhow::Context as _;
use swarm_core::ProviderKind;
use swarm_platform::profiles::AppDirs;
use swarm_providers::{
    AntigravityProvider, ClaudeProvider, CodexProvider, CursorProvider, Provider,
};
use swarm_store::{DB_FILE, Store};

/// Builds the adapter for an agent: its provider kind and model override.
pub type ProviderFactory =
    Arc<dyn Fn(ProviderKind, Option<&str>) -> Box<dyn Provider> + Send + Sync>;

/// The real adapters.
pub fn real_provider(kind: ProviderKind, model: Option<&str>) -> Box<dyn Provider> {
    let model = model.map(str::to_owned);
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

/// [`real_provider`] as a [`ProviderFactory`].
pub fn real_providers() -> ProviderFactory {
    Arc::new(real_provider)
}

/// What every command works on: the data folder, the database and the adapters.
pub struct Cli {
    /// Swarm's data folder (profiles live inside it).
    pub app: AppDirs,
    /// The database.
    pub store: Store,
    /// Adapter factory.
    pub providers: ProviderFactory,
}

impl std::fmt::Debug for Cli {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cli")
            .field("app", &self.app)
            .finish_non_exhaustive()
    }
}

impl Cli {
    /// Open the database in `app`'s data folder, creating the folder if needed.
    pub fn open(app: AppDirs, providers: ProviderFactory) -> anyhow::Result<Self> {
        std::fs::create_dir_all(app.root())
            .with_context(|| format!("could not create the data folder {:?}", app.root()))?;
        let db = app.root().join(DB_FILE);
        let store =
            Store::open(&db).with_context(|| format!("could not open the database {db:?}"))?;
        Ok(Self {
            app,
            store,
            providers,
        })
    }

    /// The adapter for `kind` with this model override.
    pub fn provider(&self, kind: ProviderKind, model: Option<&str>) -> Box<dyn Provider> {
        (self.providers)(kind, model)
    }
}
