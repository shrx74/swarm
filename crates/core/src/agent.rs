//! Agents and their state machine.
//!
//! `LoggedOut → Idle → Busy → Idle`, plus `RateLimited(until)` and `Error`. The scheduler
//! assigns work to `Idle` agents, and to `Busy` ones still under their concurrency cap. Every change goes through [`Agent::transition`], which refuses
//! moves the state machine does not allow.

use serde::{Deserialize, Serialize};

use crate::{AgentId, CoreError, ProviderKind, SubtaskId, TaskId, Timestamp};

/// What an agent is doing right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentState {
    /// The provider CLI reports no login for this agent's profile.
    LoggedOut,
    /// Logged in and free for work.
    Idle,
    /// Working on one subtask.
    Busy {
        /// Task the subtask belongs to.
        task: TaskId,
        /// Subtask being worked on.
        subtask: SubtaskId,
    },
    /// The provider refused work because of a usage limit; free again at `until`.
    RateLimited {
        /// When the agent may be tried again.
        until: Timestamp,
    },
    /// Something went wrong that needs a person (bad install, crashed CLI, ...).
    Error {
        /// Short description for the UI. Must not contain secrets.
        message: String,
    },
}

impl AgentState {
    /// Short name of the state, without its data. Used in logs and errors.
    pub fn name(&self) -> &'static str {
        match self {
            Self::LoggedOut => "logged_out",
            Self::Idle => "idle",
            Self::Busy { .. } => "busy",
            Self::RateLimited { .. } => "rate_limited",
            Self::Error { .. } => "error",
        }
    }

    /// Whether the state machine allows moving from `self` to `to`.
    pub fn can_transition_to(&self, to: &AgentState) -> bool {
        use AgentState::*;
        match (self, to) {
            // Losing the login or failing can happen from anywhere except where we already are.
            (LoggedOut, LoggedOut) => false,
            (_, LoggedOut) => true,
            (Error { .. }, Error { .. }) => false,
            (_, Error { .. }) => true,
            // Only an idle agent takes work.
            (Idle, Busy { .. }) => true,
            (_, Busy { .. }) => false,
            // Limits are found while working or when probing an idle agent; a second limit
            // report may move `until`.
            (Idle | Busy { .. } | RateLimited { .. }, RateLimited { .. }) => true,
            (_, RateLimited { .. }) => false,
            // Back to idle: after login, after work, after the limit resets, after a fix.
            (Idle, Idle) => false,
            (_, Idle) => true,
        }
    }

    /// Whether the scheduler may assign work.
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// For a rate-limited agent, whether its limit has reset by `now`.
    pub fn rate_limit_expired(&self, now: Timestamp) -> bool {
        matches!(self, Self::RateLimited { until } if *until <= now)
    }
}

impl std::fmt::Display for AgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// An agent the user added: one login of one provider CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// Unique id; also the profile folder name.
    pub id: AgentId,
    /// Name shown in the UI.
    pub display_name: String,
    /// Which CLI this agent runs.
    pub provider: ProviderKind,
    /// Whether this agent is the orchestrator (at most one; enforced by the engine).
    pub is_orchestrator: bool,
    state: AgentState,
}

impl Agent {
    /// A new agent. It starts `LoggedOut` until a login check says otherwise.
    pub fn new(id: AgentId, display_name: impl Into<String>, provider: ProviderKind) -> Self {
        Self {
            id,
            display_name: display_name.into(),
            provider,
            is_orchestrator: false,
            state: AgentState::LoggedOut,
        }
    }

    /// Current state.
    pub fn state(&self) -> &AgentState {
        &self.state
    }

    /// Move to `to` if allowed; on refusal the state is unchanged. Returns the previous state.
    pub fn transition(&mut self, to: AgentState) -> Result<AgentState, CoreError> {
        if !self.state.can_transition_to(&to) {
            return Err(CoreError::InvalidTransition {
                from: self.state.clone(),
                to,
            });
        }
        Ok(std::mem::replace(&mut self.state, to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busy() -> AgentState {
        AgentState::Busy {
            task: TaskId(1),
            subtask: SubtaskId::new("s1").unwrap(),
        }
    }
    fn limited(ms: u64) -> AgentState {
        AgentState::RateLimited {
            until: Timestamp(ms),
        }
    }
    fn error() -> AgentState {
        AgentState::Error {
            message: "boom".into(),
        }
    }
    fn agent() -> Agent {
        Agent::new(
            AgentId::new("claude-1").unwrap(),
            "Claude 1",
            ProviderKind::Claude,
        )
    }

    #[test]
    fn new_agent_starts_logged_out() {
        let a = agent();
        assert_eq!(a.state(), &AgentState::LoggedOut);
        assert!(!a.is_orchestrator);
        assert!(!a.state().is_available());
    }

    #[test]
    fn happy_path() {
        let mut a = agent();
        a.transition(AgentState::Idle).unwrap();
        assert!(a.state().is_available());
        a.transition(busy()).unwrap();
        assert!(!a.state().is_available());
        assert_eq!(a.transition(AgentState::Idle).unwrap(), busy());
    }

    #[test]
    fn rate_limit_round_trip() {
        let mut a = agent();
        a.transition(AgentState::Idle).unwrap();
        a.transition(busy()).unwrap();
        a.transition(limited(1_000)).unwrap();
        a.transition(limited(2_000)).unwrap(); // later report extends the limit
        assert!(!a.state().rate_limit_expired(Timestamp(1_999)));
        assert!(a.state().rate_limit_expired(Timestamp(2_000)));
        a.transition(AgentState::Idle).unwrap();
    }

    #[test]
    fn full_transition_table() {
        use AgentState::*;
        let states = [LoggedOut, Idle, busy(), limited(5), error()];
        // Rows: from; columns: to (same order as `states`).
        let allowed = [
            [false, true, false, false, true], // LoggedOut
            [true, false, true, true, true],   // Idle
            [true, true, false, true, true],   // Busy
            [true, true, false, true, true],   // RateLimited
            [true, true, false, false, false], // Error
        ];
        for (from, row) in states.iter().zip(allowed) {
            for (to, expect) in states.iter().zip(row) {
                assert_eq!(from.can_transition_to(to), expect, "{from} -> {to}");
            }
        }
    }

    #[test]
    fn refused_transition_keeps_state() {
        let mut a = agent();
        let err = a.transition(busy()).unwrap_err();
        assert_eq!(err.to_string(), "agent cannot go from logged_out to busy");
        assert_eq!(a.state(), &AgentState::LoggedOut);
    }

    #[test]
    fn state_json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&busy()).unwrap(),
            r#"{"state":"busy","task":1,"subtask":"s1"}"#
        );
        assert_eq!(
            serde_json::to_string(&limited(5)).unwrap(),
            r#"{"state":"rate_limited","until":5}"#
        );
        assert_eq!(
            serde_json::from_str::<AgentState>(r#"{"state":"idle"}"#).unwrap(),
            AgentState::Idle
        );
        assert!(
            serde_json::from_str::<AgentState>(r#"{"state":"busy","task":1,"subtask":"bad id"}"#)
                .is_err()
        );
    }

    #[test]
    fn agent_json_round_trip() {
        let mut a = agent();
        a.is_orchestrator = true;
        a.transition(AgentState::Idle).unwrap();
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<Agent>(&json).unwrap(), a);
    }
}
