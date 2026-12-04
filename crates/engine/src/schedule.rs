//! Pure scheduling: which ready task starts, on which agent, under which locks.
//!
//! No IO, no async, no store, and no processes. A task starts only when an agent is
//! assignable and [`LockManager::try_acquire`] accepts its `owns` globs and resources.
//! This module does not decide overlap itself; the lock manager is the authority.
//! Tasks are considered in queue order. One that cannot start is skipped, and later
//! tasks are still considered.

use std::collections::HashMap;

use swarm_core::{AgentId, AgentState, TaskId, Timestamp};
use swarm_locks::{Conflict, LockError, LockGuard, LockManager};

/// A task that may start: its dependencies are already merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyTask {
    /// Task to assign.
    pub task: TaskId,
    /// Path globs this task may change. Passed through to the lock manager.
    pub owns: Vec<String>,
    /// Named resources this task needs (for example `"studio"`).
    pub resources: Vec<String>,
    /// When set, only this agent may take the task.
    pub preferred_agent: Option<AgentId>,
}

/// One agent as the scheduler sees it for this call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSlot {
    /// Agent id.
    pub id: AgentId,
    /// Current state. `Idle`, `Busy` (still under its cap), or a rate limit that has expired
    /// can take work. `LoggedOut`, `Error` and a live rate limit cannot.
    pub state: AgentState,
    /// Tasks this agent is already running, before this call.
    pub running_count: u8,
    /// Most tasks this agent may run at once, including `running_count`.
    pub concurrency_cap: u8,
    /// Remaining share of this agent's usage limit in permille (`0` = used up,
    /// `1000` = untouched), or `None` when unknown.
    ///
    /// Used as a tie-breaker after `running_count`; known values (including `Some(0)`) beat
    /// `None`. Headroom never makes an agent unassignable on its own — a live rate limit in
    /// `state` handles exhaustion.
    pub headroom: Option<u16>,
}

/// A task that started: the agent that took it, and the locks held for it.
#[derive(Debug)]
pub struct Assignment {
    /// Task that started.
    pub task: TaskId,
    /// Agent it was given to.
    pub agent: AgentId,
    /// Locks for `owns` and `resources`. Held until this guard is dropped.
    ///
    /// The lock owner string is the task id's display form (`t1`).
    pub lock: LockGuard,
}

/// A ready task that did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// Task left in the queue.
    pub task: TaskId,
    /// Why it did not start.
    pub reason: SkipReason,
}

/// Why a ready task was not assigned.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkipReason {
    /// No agent is assignable: none are idle (or past their rate limit) under the cap.
    #[error("no idle agent")]
    NoIdleAgent,
    /// `owns` or `resources` overlap a lock the manager already holds.
    #[error(transparent)]
    LockConflict(Conflict),
    /// `preferred_agent` is missing or not assignable, and no agent was picked.
    #[error("preferred agent is not assignable")]
    PreferredAgentBusy,
    /// The lock manager rejected the request (invalid glob, empty resource, or empty owner).
    #[error(transparent)]
    LockRejected(LockError),
}

/// What [`pick`] decided, in queue order.
///
/// Dropping this drops every [`Assignment::lock`] and releases those locks.
#[derive(Debug)]
#[must_use = "dropping the result releases the assigned locks"]
pub struct Pick {
    /// Tasks that acquired an agent and a lock.
    pub assigned: Vec<Assignment>,
    /// Tasks that stayed queued.
    pub skipped: Vec<Skipped>,
}

/// Assign ready tasks to agents and lock what each one owns.
///
/// `ready` is in queue order and each task is considered once, in that order. A task
/// that cannot start is recorded in [`Pick::skipped`] and does not stop later tasks.
///
/// An agent is assignable when it is idle, busy, or past its rate limit
/// ([`AgentState::rate_limit_expired`]), and `running_count` plus tasks already given to it
/// in this call is below `concurrency_cap`. One agent may
/// take several tasks in one call, up to that cap. A task with [`ReadyTask::preferred_agent`]
/// set is offered only to that agent unless a rate limit is active, when other
/// assignable agents may take it.
///
/// When several agents are assignable, pick the fewest tasks already running, then the most
/// [`AgentSlot::headroom`] (any known value, including `Some(0)`, beats `None`), then the
/// lowest [`AgentId`]. Headroom never makes an agent unassignable on its own.
///
/// The lock is taken only after an agent is chosen. [`LockManager::try_acquire`] is the
/// overlap check. On success the guard stays in the [`Assignment`] until the caller
/// drops it. On overlap the task is skipped with [`SkipReason::LockConflict`] and that
/// agent is not charged a slot, so a later task can still use it.
pub fn pick(
    ready: &[ReadyTask],
    agents: &[AgentSlot],
    locks: &mut LockManager,
    now: Timestamp,
) -> Pick {
    let mut taken: HashMap<AgentId, u8> = HashMap::new();
    let mut assigned = Vec::new();
    let mut skipped = Vec::new();

    for candidate in ready {
        let Some(agent) = choose_agent(candidate, agents, &taken, now) else {
            let reason = if candidate.preferred_agent.is_some() {
                SkipReason::PreferredAgentBusy
            } else {
                SkipReason::NoIdleAgent
            };
            skipped.push(Skipped {
                task: candidate.task,
                reason,
            });
            continue;
        };

        let agent_id = agent.id.clone();
        match locks.try_acquire(
            candidate.task.to_string(),
            &candidate.owns,
            &candidate.resources,
        ) {
            Ok(lock) => {
                let count = taken.entry(agent_id.clone()).or_insert(0);
                *count = count.saturating_add(1);
                assigned.push(Assignment {
                    task: candidate.task,
                    agent: agent_id,
                    lock,
                });
            }
            Err(LockError::Conflict(conflict)) => {
                skipped.push(Skipped {
                    task: candidate.task,
                    reason: SkipReason::LockConflict(conflict),
                });
            }
            Err(error) => {
                skipped.push(Skipped {
                    task: candidate.task,
                    reason: SkipReason::LockRejected(error),
                });
            }
        }
    }

    Pick { assigned, skipped }
}

/// Assignable agent for `task`, if there is one.
///
/// Selection when several qualify: fewest running tasks (already running, plus tasks
/// assigned earlier in this call), then the most [`AgentSlot::headroom`] (`Some(0)` beats
/// `None`), then lowest [`AgentId`].
fn choose_agent<'a>(
    task: &ReadyTask,
    agents: &'a [AgentSlot],
    taken: &HashMap<AgentId, u8>,
    now: Timestamp,
) -> Option<&'a AgentSlot> {
    if let Some(preferred) = &task.preferred_agent {
        let agent = agents.iter().find(|agent| &agent.id == preferred)?;
        if !matches!(agent.state, AgentState::RateLimited { until } if until > now) {
            return assignable(agent, slots_taken(taken, &agent.id), now).then_some(agent);
        }
    }

    agents
        .iter()
        .filter(|agent| assignable(agent, slots_taken(taken, &agent.id), now))
        .min_by(|left, right| {
            load(left, slots_taken(taken, &left.id))
                .cmp(&load(right, slots_taken(taken, &right.id)))
                .then_with(|| right.headroom.cmp(&left.headroom))
                .then_with(|| left.id.cmp(&right.id))
        })
}

/// Logged in and not blocked (idle, busy, or past a rate limit), and under the concurrency cap.
///
/// Each agent has its own profile and so its own login: its cap is its account's cap. A
/// `Busy` agent with a cap above 1 can take more work until the cap is reached.
fn assignable(agent: &AgentSlot, extra: u8, now: Timestamp) -> bool {
    let free = match &agent.state {
        AgentState::Idle | AgentState::Busy { .. } => true,
        AgentState::RateLimited { .. } => agent.state.rate_limit_expired(now),
        AgentState::LoggedOut | AgentState::Error { .. } => false,
    };
    free && load(agent, extra) < u16::from(agent.concurrency_cap)
}

/// Tasks already running plus tasks assigned earlier in this call. A `Busy` agent runs at
/// least one task even if the caller's count says 0.
fn load(agent: &AgentSlot, extra: u8) -> u16 {
    let running = match agent.state {
        AgentState::Busy { .. } => agent.running_count.max(1),
        _ => agent.running_count,
    };
    u16::from(running) + u16::from(extra)
}

fn slots_taken(taken: &HashMap<AgentId, u8>, id: &AgentId) -> u8 {
    taken.get(id).copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use swarm_core::SubtaskId;
    use swarm_locks::LockManager;

    use super::*;

    fn agent(id: &str, state: AgentState, running: u8, cap: u8) -> AgentSlot {
        AgentSlot {
            id: AgentId::new(id).unwrap(),
            state,
            running_count: running,
            concurrency_cap: cap,
            headroom: None,
        }
    }

    fn idle(id: &str, running: u8, cap: u8) -> AgentSlot {
        agent(id, AgentState::Idle, running, cap)
    }

    fn idle_with_headroom(id: &str, running: u8, cap: u8, headroom: Option<u16>) -> AgentSlot {
        AgentSlot {
            headroom,
            ..idle(id, running, cap)
        }
    }

    fn task(id: u64, owns: &[&str], resources: &[&str], preferred: Option<&str>) -> ReadyTask {
        ReadyTask {
            task: TaskId(id),
            owns: owns.iter().map(|glob| (*glob).to_owned()).collect(),
            resources: resources.iter().map(|name| (*name).to_owned()).collect(),
            preferred_agent: preferred.map(|id| AgentId::new(id).unwrap()),
        }
    }

    fn busy() -> AgentState {
        AgentState::Busy {
            task: TaskId(99),
            subtask: SubtaskId::new("s1").unwrap(),
        }
    }

    #[test]
    fn overlapping_globs_skip_the_second_task() {
        let agents = [idle("b", 0, 1), idle("a", 0, 1)];
        let ready = [
            task(1, &["src/server/**"], &[], None),
            task(2, &["src/server/Shop.luau"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert_eq!(outcome.assigned.len(), 1);
        assert_eq!(outcome.assigned[0].task, TaskId(1));
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");
        assert_eq!(outcome.assigned[0].lock.owner(), "t1");
        assert_eq!(
            outcome.assigned[0].lock.owns(),
            &["src/server/**".to_owned()]
        );
        assert_eq!(
            outcome.skipped,
            vec![Skipped {
                task: TaskId(2),
                reason: SkipReason::LockConflict(Conflict::Path {
                    owner: "t1".to_owned(),
                    held: "src/server/**".to_owned(),
                    requested: "src/server/Shop.luau".to_owned(),
                }),
            }]
        );
        assert_eq!(locks.active_count(), 1);
    }

    #[test]
    fn disjoint_tasks_go_to_two_agents() {
        let agents = [idle("b", 0, 1), idle("a", 0, 1)];
        let ready = [
            task(1, &["src/server/**"], &[], None),
            task(2, &["src/client/**"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned.len(), 2);
        assert_eq!(outcome.assigned[0].task, TaskId(1));
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");
        assert_eq!(outcome.assigned[1].task, TaskId(2));
        assert_eq!(outcome.assigned[1].agent.as_str(), "b");
        assert_eq!(locks.active_count(), 2);
    }

    #[test]
    fn studio_resource_conflicts_even_when_paths_do_not() {
        let agents = [idle("a", 0, 1), idle("b", 0, 1)];
        let ready = [
            task(1, &["src/server/**"], &["studio"], None),
            task(2, &["src/client/**"], &["studio"], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert_eq!(outcome.assigned.len(), 1);
        assert_eq!(outcome.assigned[0].lock.resources(), &["studio".to_owned()]);
        assert_eq!(
            outcome.skipped,
            vec![Skipped {
                task: TaskId(2),
                reason: SkipReason::LockConflict(Conflict::Resource {
                    owner: "t1".to_owned(),
                    resource: "studio".to_owned(),
                }),
            }]
        );
    }

    #[test]
    fn cap_two_lets_one_agent_take_two_tasks() {
        let agents = [idle("a", 0, 2)];
        let ready = [
            task(1, &["src/server/**"], &[], None),
            task(2, &["src/client/**"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned.len(), 2);
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");
        assert_eq!(outcome.assigned[1].agent.as_str(), "a");
        assert_eq!(locks.active_count(), 2);
    }

    #[test]
    fn running_count_and_earlier_assignments_share_the_cap() {
        let agents = [idle("a", 1, 2)];
        let ready = [
            task(1, &["src/server/**"], &[], None),
            task(2, &["src/client/**"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert_eq!(outcome.assigned.len(), 1);
        assert_eq!(outcome.assigned[0].task, TaskId(1));
        assert_eq!(
            outcome.skipped,
            vec![Skipped {
                task: TaskId(2),
                reason: SkipReason::NoIdleAgent,
            }]
        );
        assert_eq!(locks.active_count(), 1);
    }

    #[test]
    fn expired_rate_limit_counts_as_idle_and_a_future_one_does_not() {
        let now = Timestamp(1_000);
        let expired = agent(
            "a",
            AgentState::RateLimited {
                until: Timestamp(1_000),
            },
            0,
            1,
        );
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[expired],
            &mut locks,
            now,
        );
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned.len(), 1);
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");

        let limited = agent(
            "a",
            AgentState::RateLimited {
                until: Timestamp(1_001),
            },
            0,
            1,
        );
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[limited],
            &mut locks,
            now,
        );
        assert!(outcome.assigned.is_empty());
        assert_eq!(
            outcome.skipped,
            vec![Skipped {
                task: TaskId(1),
                reason: SkipReason::NoIdleAgent,
            }]
        );
        assert_eq!(locks.active_count(), 0);
    }

    #[test]
    fn preferred_agent_busy_does_not_lock_or_block_a_later_task() {
        let agents = [agent("a", busy(), 1, 1), idle("b", 0, 1)];
        let ready = [
            task(1, &["src/**"], &[], Some("a")),
            task(2, &["src/file.luau"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert_eq!(
            outcome.skipped,
            vec![Skipped {
                task: TaskId(1),
                reason: SkipReason::PreferredAgentBusy,
            }]
        );
        assert_eq!(outcome.assigned.len(), 1);
        assert_eq!(outcome.assigned[0].task, TaskId(2));
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");
        assert_eq!(locks.active_count(), 1);
    }

    #[test]
    fn preferred_agent_is_used_only_when_assignable() {
        let agents = [idle("a", 3, 4), idle("b", 0, 1)];
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], Some("a"))],
            &agents,
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");

        let agents = [idle("a", 1, 1), idle("b", 0, 1)];
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(2, &["src/b.luau"], &[], Some("a"))],
            &agents,
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.assigned.is_empty());
        assert_eq!(outcome.skipped[0].reason, SkipReason::PreferredAgentBusy);
        assert_eq!(locks.active_count(), 0);

        let agents = [idle("b", 0, 1)];
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(3, &["src/c.luau"], &[], Some("a"))],
            &agents,
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.skipped[0].reason, SkipReason::PreferredAgentBusy);
        assert_eq!(locks.active_count(), 0);
    }

    #[test]
    fn a_blocked_task_does_not_block_a_later_independent_task() {
        let agents = [idle("b", 0, 1), idle("a", 0, 1)];
        let ready = [
            task(1, &["src/server/**"], &[], None),
            task(2, &["src/server/Shop.luau"], &[], None),
            task(3, &["src/client/**"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert_eq!(outcome.assigned.len(), 2);
        assert_eq!(outcome.assigned[0].task, TaskId(1));
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");
        assert_eq!(outcome.assigned[1].task, TaskId(3));
        assert_eq!(outcome.assigned[1].agent.as_str(), "b");
        assert_eq!(
            outcome.skipped,
            vec![Skipped {
                task: TaskId(2),
                reason: SkipReason::LockConflict(Conflict::Path {
                    owner: "t1".to_owned(),
                    held: "src/server/**".to_owned(),
                    requested: "src/server/Shop.luau".to_owned(),
                }),
            }]
        );
        assert_eq!(locks.active_count(), 2);
    }

    #[test]
    fn empty_inputs_assign_nothing() {
        let mut locks = LockManager::new();
        let outcome = pick(&[], &[], &mut locks, Timestamp(0));
        assert!(outcome.assigned.is_empty());
        assert!(outcome.skipped.is_empty());
        assert_eq!(locks.active_count(), 0);

        let outcome = pick(&[], &[idle("a", 0, 1)], &mut locks, Timestamp(0));
        assert!(outcome.assigned.is_empty());
        assert!(outcome.skipped.is_empty());

        let outcome = pick(
            &[task(1, &["src/**"], &[], None)],
            &[],
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.assigned.is_empty());
        assert_eq!(
            outcome.skipped,
            vec![Skipped {
                task: TaskId(1),
                reason: SkipReason::NoIdleAgent,
            }]
        );
        assert_eq!(locks.active_count(), 0);
    }

    #[test]
    fn fewest_running_then_lowest_agent_id() {
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[idle("a", 2, 4), idle("b", 1, 4)],
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");

        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[idle("b", 1, 4), idle("a", 1, 4)],
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");
    }

    #[test]
    fn logged_out_full_busy_and_error_are_not_assignable() {
        let states = [
            AgentState::LoggedOut,
            busy(),
            AgentState::Error {
                message: "cli missing".to_owned(),
            },
        ];
        for state in states {
            let mut locks = LockManager::new();
            let outcome = pick(
                &[task(1, &["src/a.luau"], &[], None)],
                &[agent("a", state, 0, 1)],
                &mut locks,
                Timestamp(0),
            );
            assert!(outcome.assigned.is_empty());
            assert_eq!(outcome.skipped[0].reason, SkipReason::NoIdleAgent);
            assert_eq!(locks.active_count(), 0);
        }
    }

    #[test]
    fn a_busy_agent_under_its_cap_takes_more_work() {
        let agents = [agent("a", busy(), 1, 3)];
        let ready = [
            task(1, &["src/a.luau"], &[], None),
            task(2, &["src/b.luau"], &[], None),
            task(3, &["src/c.luau"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));
        let got: Vec<_> = outcome.assigned.iter().map(|a| a.task).collect();
        assert_eq!(got, [TaskId(1), TaskId(2)], "1 running + 2 new = cap 3");
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].reason, SkipReason::NoIdleAgent);
    }

    #[test]
    fn a_busy_agent_reporting_zero_running_still_counts_one() {
        let mut locks = LockManager::new();
        let outcome = pick(
            &[
                task(1, &["src/a.luau"], &[], None),
                task(2, &["src/b.luau"], &[], None),
            ],
            &[agent("a", busy(), 0, 2)],
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.assigned.len(), 1);
    }

    #[test]
    fn prefers_the_less_loaded_agent_even_if_busy() {
        // b is busy with 1 of 4; a is idle but already at 2 of 4.
        let agents = [idle("a", 2, 4), agent("b", busy(), 1, 4)];
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &agents,
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");
    }

    #[test]
    fn invalid_lock_skips_without_taking_a_slot_or_blocking_the_next() {
        let agents = [idle("a", 0, 1)];
        let ready = [
            task(1, &["../outside/**"], &[], None),
            task(2, &["src/ok.luau"], &[], None),
        ];
        let mut locks = LockManager::new();
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert_eq!(outcome.assigned.len(), 1);
        assert_eq!(outcome.assigned[0].task, TaskId(2));
        assert!(matches!(
            outcome.skipped[0].reason,
            SkipReason::LockRejected(LockError::InvalidGlob { .. })
        ));
        assert_eq!(locks.active_count(), 1);
    }

    #[test]
    fn locks_already_held_are_respected() {
        let mut locks = LockManager::new();
        let held = locks
            .try_acquire("t9", ["src/server/**"], ["studio"])
            .unwrap();
        let agents = [idle("a", 0, 1), idle("b", 0, 1)];
        let ready = [
            task(1, &["src/server/Shop.luau"], &[], None),
            task(2, &["src/client/**"], &["studio"], None),
            task(3, &["src/shared/**"], &[], None),
        ];
        let outcome = pick(&ready, &agents, &mut locks, Timestamp(0));

        assert_eq!(outcome.assigned.len(), 1);
        assert_eq!(outcome.assigned[0].task, TaskId(3));
        assert_eq!(outcome.skipped.len(), 2);
        assert_eq!(
            outcome.skipped[0].reason,
            SkipReason::LockConflict(Conflict::Path {
                owner: "t9".to_owned(),
                held: "src/server/**".to_owned(),
                requested: "src/server/Shop.luau".to_owned(),
            })
        );
        assert_eq!(
            outcome.skipped[1].reason,
            SkipReason::LockConflict(Conflict::Resource {
                owner: "t9".to_owned(),
                resource: "studio".to_owned(),
            })
        );
        assert_eq!(locks.active_count(), 2);
        drop(held);
        drop(outcome);
        assert_eq!(locks.active_count(), 0);
    }

    #[test]
    fn more_headroom_wins_between_idle_agents() {
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[
                idle_with_headroom("a", 0, 1, Some(200)),
                idle_with_headroom("b", 0, 1, Some(800)),
            ],
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");

        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[
                idle_with_headroom("b", 0, 1, Some(800)),
                idle_with_headroom("a", 0, 1, Some(200)),
            ],
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");
    }

    #[test]
    fn known_zero_headroom_beats_unknown_and_remains_assignable() {
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[
                idle_with_headroom("a", 0, 1, None),
                idle_with_headroom("b", 0, 1, Some(0)),
            ],
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");

        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[idle_with_headroom("a", 0, 1, Some(0))],
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");
    }

    #[test]
    fn fewer_running_beats_more_headroom() {
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[
                idle_with_headroom("a", 1, 2, Some(1000)),
                idle_with_headroom("b", 0, 2, Some(100)),
            ],
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");
    }

    #[test]
    fn equal_headroom_falls_back_to_lowest_agent_id() {
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[
                idle_with_headroom("b", 0, 1, Some(500)),
                idle_with_headroom("a", 0, 1, Some(500)),
            ],
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");

        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], None)],
            &[
                idle_with_headroom("b", 0, 1, None),
                idle_with_headroom("a", 0, 1, None),
            ],
            &mut locks,
            Timestamp(0),
        );
        assert_eq!(outcome.assigned[0].agent.as_str(), "a");
    }

    #[test]
    fn preferred_agent_overrides_headroom() {
        let mut locks = LockManager::new();
        let outcome = pick(
            &[task(1, &["src/a.luau"], &[], Some("b"))],
            &[
                idle_with_headroom("a", 0, 1, Some(1000)),
                idle_with_headroom("b", 0, 1, Some(0)),
            ],
            &mut locks,
            Timestamp(0),
        );
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.assigned[0].agent.as_str(), "b");
    }
}
