//! Orchestrator plan types, JSON Schema generation, and strict semantic validation.
//!
//! Orchestrator output is untrusted input: [`parse_plan`] parses JSON with unknown fields
//! rejected, then runs [`Plan::validate`] to collect every semantic problem at once so the
//! orchestrator can be re-asked in a single round-trip.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

/// Most subtasks a plan may have. Keeps validation cheap and bounded on untrusted output.
pub const MAX_SUBTASKS: usize = 64;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Whether a plan is a single simple task or a multi-subtask breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PlanKind {
    /// One subtask; runs checks without an AI review step.
    Simple,
    /// Structured breakdown with explicit ownership, dependencies, and acceptance checks.
    Multi,
}

/// One unit of work inside a [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Subtask {
    /// Short identifier unique within the plan (`^[a-z0-9][a-z0-9_-]{0,31}$`).
    pub id: String,
    /// Short human-readable summary of the subtask.
    pub title: String,
    /// Full standalone instructions for the worker agent.
    pub prompt: String,
    /// Repo-relative paths or globs the subtask is allowed to modify.
    pub owns: Vec<String>,
    /// Repo-relative paths or globs the subtask reads for context.
    #[serde(default)]
    pub reads: Vec<String>,
    /// Named exclusive resources (for example `"studio"`).
    #[serde(default)]
    pub resources: Vec<String>,
    /// Ids of subtasks in this plan that must merge before this one starts.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Preferred agent name, or `None` when any agent may run it (`"any"` or omitted).
    #[serde(default, deserialize_with = "deserialize_preferred_agent")]
    pub preferred_agent: Option<String>,
    /// Verifiable acceptance criteria checked during review.
    pub acceptance: Vec<String>,
}

/// Structured output returned by the orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Whether the task is simple or multi-part.
    pub kind: PlanKind,
    /// Ordered list of subtasks to execute.
    pub subtasks: Vec<Subtask>,
}

/// One semantic problem found by [`Plan::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanProblem {
    /// `subtasks` is empty.
    EmptySubtasks,
    /// More than [`MAX_SUBTASKS`] subtasks; nothing else was checked.
    TooManySubtasks {
        /// Number of subtasks present.
        count: usize,
    },
    /// `kind` is `simple` but `subtasks` has more than one entry.
    SimpleWithMultipleSubtasks {
        /// Number of subtasks present.
        count: usize,
    },
    /// A subtask id appears more than once.
    DuplicateSubtaskId {
        /// The duplicated id.
        id: String,
    },
    /// A subtask id does not match `^[a-z0-9][a-z0-9_-]{0,31}$`.
    InvalidSubtaskId {
        /// The rejected id.
        id: String,
    },
    /// A subtask has an empty or whitespace-only title.
    EmptyTitle {
        /// Id of the offending subtask.
        id: String,
    },
    /// A subtask has an empty or whitespace-only prompt.
    EmptyPrompt {
        /// Id of the offending subtask.
        id: String,
    },
    /// A subtask lists itself in `depends_on`.
    SelfDependency {
        /// Id of the offending subtask.
        id: String,
    },
    /// A subtask depends on an id that does not exist in the plan.
    UnknownDependency {
        /// Id of the offending subtask.
        id: String,
        /// The missing dependency id.
        depends_on: String,
    },
    /// Subtasks form a dependency cycle.
    DependencyCycle {
        /// Subtask ids participating in the cycle, in traversal order.
        ids: Vec<String>,
    },
    /// A multi-plan subtask has an empty `owns` list.
    EmptyOwns {
        /// Id of the offending subtask.
        id: String,
    },
    /// An `owns` or `reads` entry breaks the repo-relative path rules.
    InvalidPath {
        /// Id of the offending subtask.
        id: String,
        /// Field name (`"owns"` or `"reads"`).
        field: &'static str,
        /// The rejected path or glob.
        path: String,
        /// Short explanation of the violated rule.
        reason: &'static str,
    },
    /// A multi-plan subtask has an empty `acceptance` list.
    EmptyAcceptance {
        /// Id of the offending subtask.
        id: String,
    },
    /// Two independent subtasks claim the exact same `owns` entry.
    OverlappingOwns {
        /// First subtask id.
        first_id: String,
        /// Second subtask id.
        second_id: String,
        /// The duplicated `owns` string.
        path: String,
    },
}

impl fmt::Display for PlanProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySubtasks => f.write_str("subtasks must not be empty"),
            Self::TooManySubtasks { count } => write!(
                f,
                "too many subtasks ({count}); at most {MAX_SUBTASKS} are allowed"
            ),
            Self::SimpleWithMultipleSubtasks { count } => write!(
                f,
                "kind \"simple\" must have exactly 1 subtask (got {count})"
            ),
            Self::DuplicateSubtaskId { id } => write!(f, "duplicate subtask id {id:?}"),
            Self::InvalidSubtaskId { id } => write!(
                f,
                "invalid subtask id {id:?}: must match ^[a-z0-9][a-z0-9_-]{{0,31}}$"
            ),
            Self::EmptyTitle { id } => write!(f, "subtask {id:?}: title must not be empty"),
            Self::EmptyPrompt { id } => write!(f, "subtask {id:?}: prompt must not be empty"),
            Self::SelfDependency { id } => {
                write!(f, "subtask {id:?}: depends_on must not include itself")
            }
            Self::UnknownDependency { id, depends_on } => write!(
                f,
                "subtask {id:?}: depends_on references unknown subtask {depends_on:?}"
            ),
            Self::DependencyCycle { ids } => {
                f.write_str("dependency cycle: ")?;
                for (i, id) in ids.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" -> ")?;
                    }
                    f.write_str(id)?;
                }
                if let Some(first) = ids.first() {
                    f.write_str(" -> ")?;
                    f.write_str(first)?;
                }
                Ok(())
            }
            Self::EmptyOwns { id } => {
                write!(f, "subtask {id:?}: owns must not be empty for a multi plan")
            }
            Self::InvalidPath {
                id,
                field,
                path,
                reason,
            } => write!(f, "subtask {id:?}: {field} entry {path:?} {reason}"),
            Self::EmptyAcceptance { id } => write!(
                f,
                "subtask {id:?}: acceptance must not be empty for a multi plan"
            ),
            Self::OverlappingOwns {
                first_id,
                second_id,
                path,
            } => write!(
                f,
                "subtasks {first_id:?} and {second_id:?} both own {path:?} with no dependency between them"
            ),
        }
    }
}

/// Error returned by [`parse_plan`] and [`Plan::validate`].
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    /// Input was not valid JSON or did not match the plan structure.
    #[error("invalid plan JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Plan JSON parsed, but one or more validation rules failed.
    #[error("{}", format_problems(.0))]
    Invalid(Vec<PlanProblem>),
}

fn format_problems(problems: &[PlanProblem]) -> String {
    let mut out = String::new();
    for (i, problem) in problems.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let _ = fmt::write(&mut out, format_args!("{problem}"));
    }
    out
}

/// JSON Schema for [`Plan`], suitable for provider `--json-schema` / `--output-schema` flags.
pub fn plan_json_schema() -> serde_json::Value {
    schemars::schema_for!(Plan).to_value()
}

/// Parse JSON into a [`Plan`] and run [`Plan::validate`].
pub fn parse_plan(json: &str) -> Result<Plan, PlanError> {
    let plan: Plan = serde_json::from_str(json)?;
    plan.validate()?;
    Ok(plan)
}

impl Plan {
    /// Validate every rule on this plan, returning all problems at once on failure.
    pub fn validate(&self) -> Result<(), PlanError> {
        let mut problems = Vec::new();

        if self.subtasks.is_empty() {
            problems.push(PlanProblem::EmptySubtasks);
            return Err(PlanError::Invalid(problems));
        }
        if self.subtasks.len() > MAX_SUBTASKS {
            problems.push(PlanProblem::TooManySubtasks {
                count: self.subtasks.len(),
            });
            return Err(PlanError::Invalid(problems));
        }

        if self.kind == PlanKind::Simple && self.subtasks.len() > 1 {
            problems.push(PlanProblem::SimpleWithMultipleSubtasks {
                count: self.subtasks.len(),
            });
        }

        let mut known_ids: HashSet<&str> = HashSet::with_capacity(self.subtasks.len());
        let mut reported_dups: HashSet<&str> = HashSet::new();
        for subtask in &self.subtasks {
            if !is_valid_subtask_id(&subtask.id) {
                problems.push(PlanProblem::InvalidSubtaskId {
                    id: subtask.id.clone(),
                });
            }
            if !known_ids.insert(subtask.id.as_str()) && reported_dups.insert(subtask.id.as_str()) {
                problems.push(PlanProblem::DuplicateSubtaskId {
                    id: subtask.id.clone(),
                });
            }
        }

        for subtask in &self.subtasks {
            if subtask.title.trim().is_empty() {
                problems.push(PlanProblem::EmptyTitle {
                    id: subtask.id.clone(),
                });
            }
            if subtask.prompt.trim().is_empty() {
                problems.push(PlanProblem::EmptyPrompt {
                    id: subtask.id.clone(),
                });
            }
            if self.kind == PlanKind::Multi && subtask.owns.is_empty() {
                problems.push(PlanProblem::EmptyOwns {
                    id: subtask.id.clone(),
                });
            }
            for path in &subtask.owns {
                if let Some(reason) = invalid_path_reason(path) {
                    problems.push(PlanProblem::InvalidPath {
                        id: subtask.id.clone(),
                        field: "owns",
                        path: path.clone(),
                        reason,
                    });
                }
            }
            for path in &subtask.reads {
                if let Some(reason) = invalid_path_reason(path) {
                    problems.push(PlanProblem::InvalidPath {
                        id: subtask.id.clone(),
                        field: "reads",
                        path: path.clone(),
                        reason,
                    });
                }
            }
            if self.kind == PlanKind::Multi
                && (subtask.acceptance.is_empty()
                    || subtask.acceptance.iter().all(|item| item.trim().is_empty()))
            {
                problems.push(PlanProblem::EmptyAcceptance {
                    id: subtask.id.clone(),
                });
            }
            for dep in &subtask.depends_on {
                if dep == &subtask.id {
                    problems.push(PlanProblem::SelfDependency {
                        id: subtask.id.clone(),
                    });
                } else if !known_ids.contains(dep.as_str()) {
                    problems.push(PlanProblem::UnknownDependency {
                        id: subtask.id.clone(),
                        depends_on: dep.clone(),
                    });
                }
            }
        }

        // Build adjacency list of valid, non-self dependencies for cycle and reachability checks.
        let mut deps: HashMap<&str, Vec<&str>> = HashMap::with_capacity(self.subtasks.len());
        for subtask in &self.subtasks {
            let entry = deps.entry(subtask.id.as_str()).or_default();
            for dep in &subtask.depends_on {
                if dep != &subtask.id && known_ids.contains(dep.as_str()) {
                    entry.push(dep.as_str());
                }
            }
        }

        detect_cycles(&self.subtasks, &deps, &mut problems);
        detect_overlapping_owns(&self.subtasks, &deps, &mut problems);

        if problems.is_empty() {
            Ok(())
        } else {
            Err(PlanError::Invalid(problems))
        }
    }
}

fn deserialize_preferred_agent<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("any") {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }))
}

/// Checks `^[a-z0-9][a-z0-9_-]{0,31}$`.
fn is_valid_subtask_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    rest.iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn invalid_path_reason(path: &str) -> Option<&'static str> {
    if path.trim().is_empty() {
        return Some("must not be empty");
    }
    if path.contains('\\') {
        return Some("must use forward slashes, not backslashes");
    }
    if is_absolute_path(path) {
        return Some("must be repo-relative, not an absolute path");
    }
    let segments = || path.split('/').filter(|seg| !seg.is_empty() && *seg != ".");
    if segments().any(|seg| seg == "..") {
        return Some("must not contain \"..\"");
    }
    // `.git` as a folder is never a valid edit; `.github/` and `.gitignore` are fine.
    if segments().any(|seg| seg == ".git") {
        return Some("must not be inside \".git\"");
    }
    None
}

fn is_absolute_path(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    if let (Some(&first), Some(&second)) = (bytes.first(), bytes.get(1))
        && first.is_ascii_alphabetic()
        && second == b':'
    {
        return true;
    }
    std::path::Path::new(path).is_absolute()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Visiting,
    Visited,
}

fn detect_cycles(
    subtasks: &[Subtask],
    deps: &HashMap<&str, Vec<&str>>,
    problems: &mut Vec<PlanProblem>,
) {
    let mut state: HashMap<&str, VisitState> = HashMap::with_capacity(subtasks.len());
    let mut stack: Vec<&str> = Vec::new();
    let mut reported_cycles: HashSet<Vec<String>> = HashSet::new();

    for subtask in subtasks {
        let id = subtask.id.as_str();
        if !state.contains_key(id) {
            dfs_cycle(
                id,
                deps,
                &mut state,
                &mut stack,
                &mut reported_cycles,
                problems,
            );
        }
    }
}

fn dfs_cycle<'a>(
    node: &'a str,
    deps: &HashMap<&'a str, Vec<&'a str>>,
    state: &mut HashMap<&'a str, VisitState>,
    stack: &mut Vec<&'a str>,
    reported_cycles: &mut HashSet<Vec<String>>,
    problems: &mut Vec<PlanProblem>,
) {
    state.insert(node, VisitState::Visiting);
    stack.push(node);

    if let Some(neighbors) = deps.get(node) {
        for &next in neighbors {
            match state.get(next).copied() {
                None => dfs_cycle(next, deps, state, stack, reported_cycles, problems),
                Some(VisitState::Visiting) => {
                    if let Some(pos) = stack.iter().position(|&id| id == next)
                        && let Some(slice) = stack.get(pos..)
                    {
                        let ids: Vec<String> = slice.iter().map(|s| (*s).to_owned()).collect();
                        let key = canonical_cycle_key(&ids);
                        if reported_cycles.insert(key) {
                            problems.push(PlanProblem::DependencyCycle { ids });
                        }
                    }
                }
                Some(VisitState::Visited) => {}
            }
        }
    }

    stack.pop();
    state.insert(node, VisitState::Visited);
}

fn canonical_cycle_key(ids: &[String]) -> Vec<String> {
    let Some((min_idx, _)) = ids.iter().enumerate().min_by(|(_, a), (_, b)| a.cmp(b)) else {
        return Vec::new();
    };
    let mut rotated = Vec::with_capacity(ids.len());
    if let Some(tail) = ids.get(min_idx..) {
        rotated.extend(tail.iter().cloned());
    }
    if let Some(head) = ids.get(..min_idx) {
        rotated.extend(head.iter().cloned());
    }
    rotated
}

fn detect_overlapping_owns(
    subtasks: &[Subtask],
    deps: &HashMap<&str, Vec<&str>>,
    problems: &mut Vec<PlanProblem>,
) {
    for (i, first) in subtasks.iter().enumerate() {
        let Some(rest) = subtasks.get(i.saturating_add(1)..) else {
            continue;
        };
        for second in rest {
            if first.id == second.id {
                continue;
            }
            if has_dependency_path(first.id.as_str(), second.id.as_str(), deps)
                || has_dependency_path(second.id.as_str(), first.id.as_str(), deps)
            {
                continue;
            }
            let second_owns: HashSet<&str> = second.owns.iter().map(String::as_str).collect();
            let mut reported_paths: HashSet<&str> = HashSet::new();
            for path in &first.owns {
                if second_owns.contains(path.as_str()) && reported_paths.insert(path.as_str()) {
                    problems.push(PlanProblem::OverlappingOwns {
                        first_id: first.id.clone(),
                        second_id: second.id.clone(),
                        path: path.clone(),
                    });
                }
            }
        }
    }
}

fn has_dependency_path(from: &str, to: &str, deps: &HashMap<&str, Vec<&str>>) -> bool {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    visited.insert(from);
    queue.push_back(from);

    while let Some(curr) = queue.pop_front() {
        if let Some(neighbors) = deps.get(curr) {
            for &next in neighbors {
                if next == to {
                    return true;
                }
                if visited.insert(next) {
                    queue.push_back(next);
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_subtask(id: &str, owns: &[&str]) -> Subtask {
        Subtask {
            id: id.into(),
            title: format!("Task {id}"),
            prompt: format!("Implement {id}"),
            owns: owns.iter().map(|s| (*s).into()).collect(),
            reads: vec![],
            resources: vec![],
            depends_on: vec![],
            preferred_agent: None,
            acceptance: vec!["passes checks".into()],
        }
    }

    fn expect_problems(plan: &Plan) -> Vec<PlanProblem> {
        match plan.validate() {
            Err(PlanError::Invalid(problems)) => problems,
            other => panic!("expected PlanError::Invalid, got {other:?}"),
        }
    }

    #[test]
    fn claude_md_example_parses() {
        let json = r#"{
            "kind": "multi",
            "subtasks": [{
                "id": "s1",
                "title": "Shop server validation",
                "prompt": "Full standalone instructions for the worker...",
                "owns": ["src/server/Shop/**"],
                "reads": ["src/shared/Types.luau"],
                "resources": ["studio"],
                "depends_on": [],
                "preferred_agent": "claude-2",
                "acceptance": ["Purchases validated server-side", "selene passes"]
            }]
        }"#;

        let plan = parse_plan(json).unwrap();
        assert_eq!(plan.kind, PlanKind::Multi);
        assert_eq!(plan.subtasks.len(), 1);
        assert_eq!(plan.subtasks[0].id, "s1");
        assert_eq!(
            plan.subtasks[0].preferred_agent.as_deref(),
            Some("claude-2")
        );
    }

    #[test]
    fn optional_fields_default_and_preferred_agent_any_is_none() {
        let json = r#"{
            "kind": "simple",
            "subtasks": [{
                "id": "fix-btn",
                "title": "Fix button",
                "prompt": "Fix the button click handler",
                "owns": [],
                "preferred_agent": "any",
                "acceptance": []
            }]
        }"#;
        let plan = parse_plan(json).unwrap();
        assert_eq!(plan.kind, PlanKind::Simple);
        assert!(plan.subtasks[0].reads.is_empty());
        assert!(plan.subtasks[0].resources.is_empty());
        assert!(plan.subtasks[0].depends_on.is_empty());
        assert_eq!(plan.subtasks[0].preferred_agent, None);

        // Omitting preferred_agent also yields None.
        let json_omitted = r#"{
            "kind": "simple",
            "subtasks": [{
                "id": "s1",
                "title": "Fix button",
                "prompt": "Fix it",
                "owns": [],
                "acceptance": []
            }]
        }"#;
        let plan2 = parse_plan(json_omitted).unwrap();
        assert_eq!(plan2.subtasks[0].preferred_agent, None);
    }

    #[test]
    fn unknown_field_is_rejected() {
        let json = r#"{
            "kind": "simple",
            "extra": true,
            "subtasks": [{
                "id": "s1",
                "title": "T",
                "prompt": "P",
                "owns": [],
                "acceptance": []
            }]
        }"#;
        assert!(matches!(parse_plan(json), Err(PlanError::Json(_))));

        let json_subtask_extra = r#"{
            "kind": "simple",
            "subtasks": [{
                "id": "s1",
                "title": "T",
                "prompt": "P",
                "owns": [],
                "acceptance": [],
                "bogus": 123
            }]
        }"#;
        assert!(matches!(
            parse_plan(json_subtask_extra),
            Err(PlanError::Json(_))
        ));
    }

    #[test]
    fn garbage_and_truncated_json_return_json_error() {
        for bad in ["", "not json", "{", r#"{"kind":"multi","subtasks":["#] {
            let err = parse_plan(bad).unwrap_err();
            assert!(
                matches!(err, PlanError::Json(_)),
                "for input {bad:?}: {err}"
            );
        }
    }

    #[test]
    fn empty_subtasks_is_rejected() {
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![],
        };
        assert_eq!(expect_problems(&plan), vec![PlanProblem::EmptySubtasks]);
    }

    #[test]
    fn simple_with_multiple_subtasks_is_rejected() {
        let plan = Plan {
            kind: PlanKind::Simple,
            subtasks: vec![
                valid_subtask("s1", &["src/a.luau"]),
                valid_subtask("s2", &["src/b.luau"]),
            ],
        };
        assert_eq!(
            expect_problems(&plan),
            vec![PlanProblem::SimpleWithMultipleSubtasks { count: 2 }]
        );
    }

    #[test]
    fn duplicate_and_invalid_ids_are_rejected() {
        let mut s_dup1 = valid_subtask("s1", &["src/a.luau"]);
        let s_dup2 = valid_subtask("s1", &["src/b.luau"]);
        s_dup1.depends_on = vec![];
        let plan_dup = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s_dup1, s_dup2],
        };
        assert!(
            expect_problems(&plan_dup)
                .contains(&PlanProblem::DuplicateSubtaskId { id: "s1".into() })
        );

        let too_long = "a".repeat(33);
        let max_len = "a".repeat(32);
        assert!(is_valid_subtask_id(&max_len));
        for bad in ["", "S1", "-s1", "_s1", "s 1", "s.1", too_long.as_str()] {
            let plan = Plan {
                kind: PlanKind::Multi,
                subtasks: vec![valid_subtask(bad, &["src/a.luau"])],
            };
            assert!(
                expect_problems(&plan).contains(&PlanProblem::InvalidSubtaskId { id: bad.into() }),
                "expected invalid id for {bad:?}"
            );
        }
    }

    #[test]
    fn empty_title_and_prompt_are_rejected() {
        let mut s = valid_subtask("s1", &["src/a.luau"]);
        s.title = "   ".into();
        s.prompt = String::new();
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s],
        };
        let problems = expect_problems(&plan);
        assert!(problems.contains(&PlanProblem::EmptyTitle { id: "s1".into() }));
        assert!(problems.contains(&PlanProblem::EmptyPrompt { id: "s1".into() }));
    }

    #[test]
    fn self_and_unknown_dependencies_are_rejected() {
        let mut s = valid_subtask("s1", &["src/a.luau"]);
        s.depends_on = vec!["s1".into(), "missing".into()];
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s],
        };
        let problems = expect_problems(&plan);
        assert!(problems.contains(&PlanProblem::SelfDependency { id: "s1".into() }));
        assert!(problems.contains(&PlanProblem::UnknownDependency {
            id: "s1".into(),
            depends_on: "missing".into(),
        }));
    }

    #[test]
    fn dependency_cycle_reports_cycle_ids() {
        let mut s1 = valid_subtask("s1", &["src/a.luau"]);
        let mut s2 = valid_subtask("s2", &["src/b.luau"]);
        let mut s3 = valid_subtask("s3", &["src/c.luau"]);
        s1.depends_on = vec!["s2".into()];
        s2.depends_on = vec!["s3".into()];
        s3.depends_on = vec!["s1".into()];

        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s1, s2, s3],
        };
        let problems = expect_problems(&plan);
        assert_eq!(
            problems,
            vec![PlanProblem::DependencyCycle {
                ids: vec!["s1".into(), "s2".into(), "s3".into()],
            }]
        );
        let msg = problems[0].to_string();
        assert!(msg.contains("s1 -> s2 -> s3 -> s1"), "{msg}");
    }

    #[test]
    fn multi_empty_owns_and_acceptance_are_rejected() {
        let mut s = valid_subtask("s1", &[]);
        s.acceptance.clear();
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s],
        };
        let problems = expect_problems(&plan);
        assert!(problems.contains(&PlanProblem::EmptyOwns { id: "s1".into() }));
        assert!(problems.contains(&PlanProblem::EmptyAcceptance { id: "s1".into() }));
    }

    #[test]
    fn invalid_paths_in_owns_and_reads_are_rejected() {
        let mut s = valid_subtask(
            "s1",
            &[
                "/abs/path.luau",
                "C:/win/abs.luau",
                "src/../secret.luau",
                ".git/config",
                r"src\win\slash.luau",
            ],
        );
        s.reads = vec!["../outside.luau".into(), ".git".into()];
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s],
        };
        let problems = expect_problems(&plan);
        let invalid_paths: Vec<(&str, &str)> = problems
            .iter()
            .filter_map(|p| match p {
                PlanProblem::InvalidPath { field, path, .. } => Some((*field, path.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            invalid_paths,
            vec![
                ("owns", "/abs/path.luau"),
                ("owns", "C:/win/abs.luau"),
                ("owns", "src/../secret.luau"),
                ("owns", ".git/config"),
                ("owns", r"src\win\slash.luau"),
                ("reads", "../outside.luau"),
                ("reads", ".git"),
            ]
        );
    }

    #[test]
    fn git_lookalikes_and_double_dots_in_names_are_allowed() {
        let mut s = valid_subtask(
            "s1",
            &[".github/workflows/ci.yml", ".gitignore", "src/v1..v2.luau"],
        );
        s.reads = vec!["./src/shared/Types.luau".into()];
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s],
        };
        assert!(plan.validate().is_ok(), "{:?}", plan.validate());
        let nested = valid_subtask("s2", &["pkg/.git/config"]);
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![nested],
        };
        assert!(plan.validate().is_err());
    }

    #[test]
    fn too_many_subtasks_are_rejected_before_graph_checks() {
        let subtasks: Vec<_> = (0..=MAX_SUBTASKS)
            .map(|n| {
                let mut s = valid_subtask(&format!("s{n}"), &["src/**"]);
                // A long chain would recurse deeply if graph checks ran.
                if n > 0 {
                    s.depends_on = vec![format!("s{}", n - 1)];
                }
                s
            })
            .collect();
        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks,
        };
        let Err(PlanError::Invalid(problems)) = plan.validate() else {
            panic!("expected invalid");
        };
        assert_eq!(
            problems,
            vec![PlanProblem::TooManySubtasks {
                count: MAX_SUBTASKS + 1
            }]
        );
    }

    #[test]
    fn overlapping_owns_without_dependency_is_rejected_but_allowed_with_path() {
        let s1 = valid_subtask("s1", &["src/shared/Types.luau"]);
        let s2 = valid_subtask("s2", &["src/shared/Types.luau"]);
        let plan_conflict = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s1.clone(), s2.clone()],
        };
        assert_eq!(
            expect_problems(&plan_conflict),
            vec![PlanProblem::OverlappingOwns {
                first_id: "s1".into(),
                second_id: "s2".into(),
                path: "src/shared/Types.luau".into(),
            }]
        );

        // Transitive dependency s3 -> s2 -> s1 allows s1 and s3 to own the same path.
        let mut s2_dep = valid_subtask("s2", &["src/other.luau"]);
        s2_dep.depends_on = vec!["s1".into()];
        let mut s3_dep = valid_subtask("s3", &["src/shared/Types.luau"]);
        s3_dep.depends_on = vec!["s2".into()];
        let plan_ordered = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s1, s2_dep, s3_dep],
        };
        plan_ordered.validate().unwrap();
    }

    #[test]
    fn multiple_problems_reported_together_one_per_line() {
        let mut s1 = valid_subtask("BadId", &[]);
        s1.title = String::new();
        s1.prompt = String::new();
        s1.acceptance = vec![];
        s1.depends_on = vec!["ghost".into()];

        let plan = Plan {
            kind: PlanKind::Multi,
            subtasks: vec![s1],
        };
        let err = plan.validate().unwrap_err();
        let PlanError::Invalid(problems) = &err else {
            panic!("expected Invalid");
        };
        assert!(problems.len() >= 6, "got {problems:?}");
        let rendered = err.to_string();
        assert_eq!(rendered.lines().count(), problems.len(), "{rendered}");
    }

    #[test]
    fn schema_contains_subtasks_owns_and_required_fields() {
        let schema = plan_json_schema();
        let text = schema.to_string();
        assert!(text.contains("\"subtasks\""), "{text}");
        assert!(text.contains("\"owns\""), "{text}");

        let root_required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(root_required.contains(&"kind"));
        assert!(root_required.contains(&"subtasks"));

        let subtask_schema = &schema["$defs"]["Subtask"];
        let subtask_required: Vec<&str> = subtask_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for req in ["id", "title", "prompt", "owns", "acceptance"] {
            assert!(
                subtask_required.contains(&req),
                "expected {req} in {subtask_required:?}"
            );
        }
        for opt in ["reads", "resources", "depends_on", "preferred_agent"] {
            assert!(
                !subtask_required.contains(&opt),
                "did not expect {opt} in {subtask_required:?}"
            );
        }
    }
}
