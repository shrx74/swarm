//! Which agent CLI an agent runs on.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// A supported provider CLI. Behaviour per provider lives in the `providers` crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// Claude Code (`claude`).
    Claude,
    /// OpenAI Codex CLI (`codex`).
    Codex,
    /// Google Antigravity CLI (`agy`); replaces Gemini CLI, which no longer serves subscriptions.
    Antigravity,
    /// Cursor Agent CLI (`cursor-agent`).
    Cursor,
}

impl ProviderKind {
    /// Every provider, in UI order.
    pub const ALL: [ProviderKind; 4] = [Self::Claude, Self::Codex, Self::Antigravity, Self::Cursor];

    /// Stable lowercase name, used in config, the database and the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Cursor => "cursor",
        }
    }

    /// Name shown to people.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::Antigravity => "Antigravity CLI",
            Self::Cursor => "Cursor Agent",
        }
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = CoreError;

    /// Case-insensitive; accepts the CLI binary names as aliases (`agy`, `cursor-agent`).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "cursor" | "cursor-agent" => Ok(Self::Cursor),
            _ => Err(CoreError::UnknownProvider(s.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_str_and_json() {
        for p in ProviderKind::ALL {
            assert_eq!(p.as_str().parse::<ProviderKind>().unwrap(), p);
            let json = serde_json::to_string(&p).unwrap();
            assert_eq!(json, format!("\"{}\"", p.as_str()));
            assert_eq!(serde_json::from_str::<ProviderKind>(&json).unwrap(), p);
        }
    }

    #[test]
    fn accepts_aliases_and_rejects_gemini() {
        assert_eq!(
            " AGY ".parse::<ProviderKind>().unwrap(),
            ProviderKind::Antigravity
        );
        assert_eq!(
            "cursor-agent".parse::<ProviderKind>().unwrap(),
            ProviderKind::Cursor
        );
        assert!(matches!(
            "gemini".parse::<ProviderKind>(),
            Err(CoreError::UnknownProvider(_))
        ));
    }
}
