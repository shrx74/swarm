//! What a provider run reports, normalised across CLIs.

use serde::{Deserialize, Serialize};
use swarm_core::{SessionId, Timestamp};

/// Token and cost figures from one run, as far as the provider reports them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt tokens.
    pub input_tokens: Option<u64>,
    /// Completion tokens.
    pub output_tokens: Option<u64>,
    /// Prompt tokens served from cache.
    pub cache_read_tokens: Option<u64>,
    /// The CLI's own cost estimate in millionths of a US dollar (integer so it stores exactly).
    /// For subscription plans this is an estimate, not a bill.
    pub cost_usd_micros: Option<u64>,
}

impl Usage {
    /// Whether the provider reported anything at all.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One quota window from a provider's status command (today: Antigravity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaBucket {
    /// Provider bucket id when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Window label (`weekly`, `5h`, ...).
    pub window: String,
    /// Remaining quota as a whole percent (0–100).
    pub remaining_percent: u8,
    /// When this bucket resets, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<Timestamp>,
}

/// Parsed remaining-quota snapshot from a provider status check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    /// Tightest remaining fraction across buckets, in permille (0–1000).
    pub headroom_permille: u16,
    /// Per-window buckets.
    pub buckets: Vec<QuotaBucket>,
}

/// How a run ended, from the provider's point of view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunStatus {
    /// The agent finished its turn.
    Success,
    /// The provider refused work because of a usage limit.
    RateLimited {
        /// When it may be tried again, if the provider said.
        reset_at: Option<Timestamp>,
    },
    /// The run ran past its deadline and was killed.
    TimedOut,
    /// Swarm cancelled the run.
    Cancelled,
    /// Anything else: a CLI error, a crash, a non-zero exit, missing output.
    Failed {
        /// Short reason for the event log. Never contains secrets.
        reason: String,
    },
}

/// One thing that happened during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// The CLI reported its conversation id (needed to resume).
    SessionStarted {
        /// Conversation id.
        session_id: SessionId,
    },
    /// Text the agent wrote.
    Text {
        /// The text.
        text: String,
    },
    /// The agent used a tool (edit, shell, read, ...).
    ToolUse {
        /// Tool name as the CLI reports it.
        name: String,
        /// One-line summary for the live view.
        summary: String,
    },
    /// The provider hit a usage limit. The run may still be retrying on its own.
    RateLimited {
        /// When it may be tried again, if the provider said.
        reset_at: Option<Timestamp>,
    },
    /// The provider reported an error.
    Error {
        /// Message for the event log.
        message: String,
    },
    /// Something the CLI flagged that does not by itself fail the run (a config warning, a
    /// transport reconnect).
    Warning {
        /// Message for the event log.
        message: String,
    },
    /// A stdout line that is not the CLI's JSON (kept for the log, never interpreted).
    Unparsed {
        /// The raw line.
        text: String,
    },
    /// A line on stderr.
    Stderr {
        /// The raw line.
        text: String,
    },
    /// The run is over. The driver guarantees exactly one per run, and it is always last.
    Finished {
        /// How it ended.
        status: RunStatus,
        /// Conversation id, if known.
        session_id: Option<SessionId>,
        /// Usage, if the provider reported it.
        usage: Option<Usage>,
        /// The agent's final message, if any.
        final_text: Option<String>,
        /// Structured output requested with a JSON schema, if any.
        structured: Option<serde_json::Value>,
    },
}

impl AgentEvent {
    /// Whether this is the final event of a run.
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Finished { .. })
    }
}
