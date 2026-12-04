//! Effort tiers for scaling model capacity and reasoning effort per run.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// How much reasoning and model capacity to spend on a run.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum EffortTier {
    /// Fast, low-cost settings for small, low-risk tasks.
    Light,
    /// Balanced default for normal tasks.
    #[default]
    Standard,
    /// Strongest settings for planning, review, retries and risky tasks.
    Heavy,
}

/// Returned when parsing an [`EffortTier`] from a string fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown effort tier {0:?} (expected light, standard or heavy)")]
pub struct ParseEffortTierError(pub String);

impl EffortTier {
    /// Every tier, from lightest to heaviest.
    pub const ALL: [EffortTier; 3] = [Self::Light, Self::Standard, Self::Heavy];

    /// Stable lowercase name, used in config, the database and the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Standard => "standard",
            Self::Heavy => "heavy",
        }
    }

    /// The next stronger tier for retry escalation, or `None` if already [`Heavy`](Self::Heavy).
    pub fn escalate(self) -> Option<EffortTier> {
        match self {
            Self::Light => Some(Self::Standard),
            Self::Standard => Some(Self::Heavy),
            Self::Heavy => None,
        }
    }
}

impl std::fmt::Display for EffortTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EffortTier {
    type Err = ParseEffortTierError;

    /// Case-insensitive; ignores surrounding whitespace.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "light" => Ok(Self::Light),
            "standard" => Ok(Self::Standard),
            "heavy" => Ok(Self::Heavy),
            _ => Err(ParseEffortTierError(s.to_owned())),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn default_is_standard() {
        assert_eq!(EffortTier::default(), EffortTier::Standard);
    }

    #[test]
    fn round_trips_through_str_and_json() {
        for tier in EffortTier::ALL {
            assert_eq!(tier.to_string(), tier.as_str());
            assert_eq!(tier.as_str().parse::<EffortTier>().unwrap(), tier);
            let json = serde_json::to_string(&tier).unwrap();
            assert_eq!(json, format!("\"{}\"", tier.as_str()));
            assert_eq!(serde_json::from_str::<EffortTier>(&json).unwrap(), tier);
        }
    }

    #[test]
    fn from_str_is_case_insensitive_and_rejects_unknown() {
        assert_eq!("LIGHT".parse::<EffortTier>().unwrap(), EffortTier::Light);
        assert_eq!(
            " Standard \n".parse::<EffortTier>().unwrap(),
            EffortTier::Standard
        );
        assert_eq!("HeAvY".parse::<EffortTier>().unwrap(), EffortTier::Heavy);
        assert!(matches!(
            "medium".parse::<EffortTier>(),
            Err(ParseEffortTierError(ref s)) if s == "medium"
        ));
        assert!("".parse::<EffortTier>().is_err());
    }

    #[test]
    fn escalates_light_to_standard_to_heavy_to_none() {
        assert_eq!(EffortTier::Light.escalate(), Some(EffortTier::Standard));
        assert_eq!(EffortTier::Standard.escalate(), Some(EffortTier::Heavy));
        assert_eq!(EffortTier::Heavy.escalate(), None);
    }
}
