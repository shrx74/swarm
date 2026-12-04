//! Validated identifiers.
//!
//! Ids reach us from users and from agent output, so constructing one always validates it, and
//! deserializing goes through the same checks.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// Windows device names that cannot be used as a file or folder name (any extension).
const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Identifies an agent, e.g. `claude-2`. Also used as the agent's profile folder name, so it is
/// restricted to a portable, Windows-safe subset: 1–32 chars of `a-z`, `0-9` and `-`, starting
/// with a letter, not ending with `-`, and not a Windows device name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId(String);

impl AgentId {
    /// Longest allowed agent id.
    pub const MAX_LEN: usize = 32;

    /// Validate and wrap `value`.
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let value = value.into();
        let err = |reason| CoreError::InvalidId {
            kind: "agent",
            value: value.clone(),
            reason,
        };
        if value.is_empty() || value.len() > Self::MAX_LEN {
            return Err(err("must be 1 to 32 characters"));
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(err("only lowercase letters, digits and '-' are allowed"));
        }
        if !value.starts_with(|c: char| c.is_ascii_lowercase()) {
            return Err(err("must start with a letter"));
        }
        if value.ends_with('-') {
            return Err(err("must not end with '-'"));
        }
        if WINDOWS_RESERVED.contains(&value.as_str()) {
            return Err(err("is a reserved Windows device name"));
        }
        Ok(Self(value))
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Identifies a subtask inside one task's plan, e.g. `s1`. Comes from orchestrator output, so it
/// is validated: 1–64 chars of ASCII letters, digits, `-` and `_`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SubtaskId(String);

impl SubtaskId {
    /// Longest allowed subtask id.
    pub const MAX_LEN: usize = 64;

    /// Validate and wrap `value`.
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let value = value.into();
        if value.is_empty() || value.len() > Self::MAX_LEN {
            return Err(CoreError::InvalidId {
                kind: "subtask",
                value,
                reason: "must be 1 to 64 characters",
            });
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(CoreError::InvalidId {
                kind: "subtask",
                value,
                reason: "only ASCII letters, digits, '-' and '_' are allowed",
            });
        }
        Ok(Self(value))
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A provider CLI's conversation id, used to resume a run (e.g. `claude --resume <id>`). It comes
/// from agent output and goes back on a command line, so it is validated: 1–128 chars of ASCII
/// letters, digits, `-`, `_`, `.` and `:`, not starting with `-` (so it can't look like a flag).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    /// Longest allowed session id.
    pub const MAX_LEN: usize = 128;

    /// Validate and wrap `value`.
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let value = value.into();
        let reason = if value.is_empty() || value.len() > Self::MAX_LEN {
            Some("must be 1 to 128 characters")
        } else if value.starts_with('-') {
            Some("must not start with '-'")
        } else if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        {
            Some("only ASCII letters, digits, '-', '_', '.' and ':' are allowed")
        } else {
            None
        };
        match reason {
            Some(reason) => Err(CoreError::InvalidId {
                kind: "session",
                value,
                reason,
            }),
            None => Ok(Self(value)),
        }
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Identifies a user task. Assigned by the store (row id), never parsed from agent output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(pub u64);

macro_rules! string_id_impls {
    ($ty:ident) => {
        impl TryFrom<String> for $ty {
            type Error = CoreError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$ty> for String {
            fn from(id: $ty) -> String {
                id.0
            }
        }

        impl FromStr for $ty {
            type Err = CoreError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::new(s)
            }
        }

        impl AsRef<str> for $ty {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id_impls!(AgentId);
string_id_impls!(SubtaskId);
string_id_impls!(SessionId);

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "t{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_id_accepts_simple_names() {
        for ok in [
            "claude",
            "claude-2",
            "a",
            "codex-work-1",
            "a234567890123456789012345678901b",
        ] {
            assert_eq!(AgentId::new(ok).unwrap().as_str(), ok);
        }
    }

    #[test]
    fn agent_id_rejects_unsafe_names() {
        for bad in [
            "",
            "Claude",
            "2claude",
            "-claude",
            "claude-",
            "claude 2",
            "claude_2",
            "..",
            "a/b",
            "a\\b",
            "con",
            "nul",
            "lpt9",
            "é",
            "a2345678901234567890123456789012x",
        ] {
            assert!(AgentId::new(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn agent_id_deserialize_validates() {
        assert_eq!(
            serde_json::from_str::<AgentId>("\"claude-2\"").unwrap(),
            AgentId::new("claude-2").unwrap()
        );
        assert!(serde_json::from_str::<AgentId>("\"../evil\"").is_err());
        assert_eq!(
            serde_json::to_string(&AgentId::new("codex").unwrap()).unwrap(),
            "\"codex\""
        );
    }

    #[test]
    fn subtask_id_rules() {
        for ok in ["s1", "S_1", "shop-server"] {
            assert!(SubtaskId::new(ok).is_ok(), "{ok:?}");
        }
        for bad in ["", "s 1", "s/1", "s.1", &"x".repeat(65)] {
            assert!(SubtaskId::new(bad).is_err(), "{bad:?}");
        }
        assert!(serde_json::from_str::<SubtaskId>("\"bad id\"").is_err());
    }

    #[test]
    fn session_id_rules() {
        for ok in ["0198a7c2-1b2c-7d3e-8f00-123456789abc", "thread_1", "a.b:c"] {
            assert!(SessionId::new(ok).is_ok(), "{ok:?}");
        }
        for bad in ["", "--resume", "-x", "a b", "a;b", "a\"b", &"x".repeat(129)] {
            assert!(SessionId::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn task_id_displays_with_prefix() {
        assert_eq!(TaskId(7).to_string(), "t7");
        assert_eq!(serde_json::to_string(&TaskId(7)).unwrap(), "7");
    }
}
