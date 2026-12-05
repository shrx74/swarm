use super::*;
use crate::{best_of, prompts};
use swarm_store::{BestCandidate, TaskRun};

impl Runner {
    pub(super) async fn advance_best_groups(
        &mut self,
        store: &mut Store,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        for id in store.open_best_groups()? {
            let group = store.task(id)?.ok_or(StoreError::TaskNotFound(id))?;
            let candidates = store.best_candidates(id)?;
            if !self.held.contains_key(&group.id) {
                let spec = store.subtask_spec(group.id)?;
                let owns = spec
                    .as_ref()
                    .map_or_else(|| vec!["**".into()], |spec| spec.owns.clone());
                let mut resources = self.cfg.profile.resources().to_vec();
                if let Some(spec) = spec {
                    resources.extend(spec.resources);
                }
                match self
                    .locks
                    .try_acquire(group.id.to_string(), &owns, &resources)
                {
                    Ok(lock) => {
                        self.held.insert(group.id, lock);
                        store.add_event(
                            "best_of",
                            Some(group.id),
                            None,
                            "restored candidate group locks",
                        )?;
                    }
                    Err(err) => {
                        tracing_skip(store, group.id, &err.to_string())?;
                        continue;
                    }
                }
            }
            if candidates
                .iter()
                .any(|candidate| self.active.contains(&candidate.task))
            {
                continue;
            }
            if let Some(winner) = candidates.iter().find(|candidate| candidate.selected) {
                self.finish_best_selection(store, &group, &candidates, winner, report)
                    .await?;
                continue;
            }
            if group.state() != &TaskState::Running {
                continue;
            }
            let mut passing = Vec::new();
            let mut failures = Vec::new();
            let cancelled = store.cancel_requested(group.id)?;
            let mut verifying = false;
            for candidate in &candidates {
                let id = candidate.task;
                let task = store.task(id)?.ok_or(StoreError::TaskNotFound(id))?;
                match task.state() {
                    TaskState::Reviewing if !cancelled => {
                        if let Some(checks) = &candidate.checks {
                            passing.push((candidate, checks));
                        } else if let Some(run) = store.task_run(id)? {
                            self.verify_candidate(run, overrides_of(&task.prompt).bug);
                            verifying = true;
                        } else {
                            self.fail_candidate(
                                store,
                                id,
                                RunOutcome::RunFailed,
                                "candidate has no worktree",
                            )?;
                            failures.push(format!("{id}: candidate has no worktree"));
                        }
                    }
                    state => {
                        let reason = if cancelled {
                            "cancelled by you"
                        } else {
                            state.reason().unwrap_or("candidate run was interrupted")
                        };
                        let reason = if !cancelled
                            && state == &TaskState::Queued
                            && store.worker_outcome(id)? == Some(RunOutcome::RateLimited)
                        {
                            "worker was rate limited"
                        } else {
                            reason
                        };
                        self.fail_candidate(
                            store,
                            id,
                            if cancelled {
                                RunOutcome::Cancelled
                            } else {
                                RunOutcome::RunFailed
                            },
                            reason,
                        )?;
                        failures.push(format!("{id}: {}", clip(reason)));
                    }
                }
            }
            if verifying {
                continue;
            }
            if passing.is_empty() {
                let reason = format!("no best-of candidate passed:\n{}", failures.join("\n"));
                let mut output = Vec::new();
                let budget = swarm_store::MAX_TASK_OUTPUT_CHARS / candidates.len().max(1);
                for (candidate, failure) in candidates.iter().zip(&failures) {
                    let detail = store.task_output(candidate.task)?.unwrap_or_default();
                    let detail: String = detail
                        .chars()
                        .take(budget.saturating_sub(failure.chars().count() + 3))
                        .collect();
                    output.push(format!("{failure}\n{detail}"));
                    self.cleanup_candidate(store, group.id, candidate.task)
                        .await?;
                }
                store.set_task_output(group.id, &output.join("\n\n"))?;
                store.add_event("best_of", Some(group.id), None, &reason)?;
                store.transition_task(group.id, TaskState::Failed { reason })?;
                report.closed.push(group.id);
                continue;
            }
            if !self.cfg.profile.cross_model_review("best_of") {
                hold_for_pick(
                    store,
                    group.id,
                    &passing,
                    "the profile requests a manual pick",
                )?;
            } else if let Some(agent) = self.orchestrator_agent().cloned() {
                if !self.has_capacity(&agent)
                    || store.rate_limit(&agent.id, Timestamp::now())?.is_some()
                {
                    tracing_skip(
                        store,
                        group.id,
                        "best-of selection waits for the orchestrator",
                    )?;
                    continue;
                }
                self.ask_best_selection(store, &group, &passing, &agent)
                    .await?;
            } else {
                hold_for_pick(store, group.id, &passing, "no orchestrator is available")?;
            }
            report.finished.push(group.id);
        }
        Ok(())
    }

    fn verify_candidate(&mut self, run: TaskRun, bug_mode: bool) {
        self.active.insert(run.task);
        // Candidates run the profile's verify pipeline for a simple task, minus review: the
        // orchestrator compares the passing candidates afterwards instead.
        let task_type = task_type_of(&[]);
        let verify_steps: Vec<VerifyStep> = self
            .cfg
            .profile
            .verify_steps_for(&task_type)
            .into_iter()
            .filter(|step| *step != VerifyStep::Review)
            .collect();
        let job = VerifyJob {
            cfg: self.cfg.clone(),
            orchestrator_checkouts: Arc::clone(&self.orchestrator_checkouts),
            task: run.task,
            worktree: run.worktree,
            reviewer: None,
            acceptance: Vec::new(),
            safety: None,
            verify_configured: self.cfg.profile.has_verify_config(),
            verify_steps,
            task_type,
            bug_mode,
            cancel: self.cancel.clone(),
        };
        self.verifications.spawn(async move {
            let task = job.task;
            let result = verify(job).await;
            Done::Verify {
                task,
                reviewer: None,
                result,
            }
        });
    }

    pub(super) fn verified_candidate(
        &self,
        store: &mut Store,
        task: TaskId,
        result: Verified,
    ) -> Result<(), RunnerError> {
        match result {
            Verified::Approved { note, head } => {
                store.finish_worker_attempt(task, RunOutcome::Passed)?;
                store.pass_best_candidate(task, &note, head.as_deref())?;
                store.add_event(
                    "best_of",
                    Some(task),
                    None,
                    &format!("candidate verified: {note}"),
                )?;
            }
            Verified::Rejected {
                why,
                feedback,
                outcome,
            } => {
                store.set_task_output(task, &feedback)?;
                self.fail_candidate(store, task, outcome, &why)?;
            }
            Verified::Cancelled => {
                self.fail_candidate(store, task, RunOutcome::Cancelled, "verification cancelled")?
            }
            Verified::Hold(reason) | Verified::Error(reason) => {
                self.fail_candidate(store, task, RunOutcome::Held, &reason)?;
            }
            Verified::OrchestratorLimited { .. } => {
                self.fail_candidate(
                    store,
                    task,
                    RunOutcome::RateLimited,
                    "verification was rate limited",
                )?;
            }
        }
        Ok(())
    }

    fn fail_candidate(
        &self,
        store: &mut Store,
        task: TaskId,
        outcome: RunOutcome,
        reason: &str,
    ) -> Result<(), StoreError> {
        store.finish_worker_attempt(task, outcome)?;
        if store
            .task(task)?
            .is_some_and(|task| !task.state().is_finished())
        {
            store.transition_task(task, failed(reason))?;
            store.add_event(
                "best_of",
                Some(task),
                None,
                &format!("candidate failed: {reason}"),
            )?;
        }
        Ok(())
    }

    async fn ask_best_selection(
        &self,
        store: &mut Store,
        group: &TaskRecord,
        passing: &[(&BestCandidate, &String)],
        agent: &RunnerAgent,
    ) -> Result<(), RunnerError> {
        let mut evidence = String::new();
        let mut ids = Vec::with_capacity(passing.len());
        for (candidate, checks) in passing {
            let id = candidate.task;
            let run = store
                .task_run(id)?
                .ok_or_else(|| StoreError::Corrupt(format!("{id} has no worktree")))?;
            let diff = match branch_diff(&run.worktree, &self.cfg.target).await {
                Ok(diff) => diff,
                Err(err) => {
                    hold_for_pick(
                        store,
                        group.id,
                        passing,
                        &format!("diff for {id} is unavailable: {err}"),
                    )?;
                    return Ok(());
                }
            };
            let diff = prompts::truncate_diff(&diff, prompts::DEFAULT_DIFF_MAX_BYTES);
            let diff = prompts::neutralize_closing_tag(&diff, "diff");
            evidence.push_str(&format!(
                "Candidate {id}\nChecks: {checks}\n<diff>\n{diff}\n</diff>\n\n"
            ));
            ids.push(id);
        }
        let acceptance = store
            .subtask_spec(group.id)?
            .map_or_else(Vec::new, |spec| spec.acceptance);
        let prompt =
            prompts::render_best_of(overrides_of(&group.prompt).rest, &acceptance, &evidence)
                .map_err(|err| StoreError::InvalidValue(err.to_string()))?;
        store.add_event(
            "best_of",
            Some(group.id),
            Some(&agent.id),
            &format!("comparing {} verified candidates", ids.len()),
        )?;
        let orchestrator = cli(
            agent,
            &self.cfg,
            &self.orchestrator_checkouts,
            group.id,
            self.cancel.clone(),
        );
        let result = best_of::select(&orchestrator, prompt, &ids).await;
        if orchestrator.had_success() {
            store.reset_rate_limit_streak(&agent.id)?;
        }
        if self.cancel.is_cancelled() || store.cancel_requested(group.id)? {
            return Ok(());
        }
        match result {
            Ok(winner) => {
                store.select_best_candidate(group.id, winner, false)?;
                store.add_event(
                    "best_of",
                    Some(group.id),
                    Some(&agent.id),
                    &format!("selected {winner}"),
                )?;
            }
            Err(OrchestratorError::RateLimited { reset_at }) => {
                log_rate_limit(
                    store,
                    group.id,
                    &agent.id,
                    reset_at,
                    self.cfg.rate_limit_backoff,
                    "best-of selection",
                )?;
                hold_for_pick(
                    store,
                    group.id,
                    passing,
                    "the orchestrator was rate limited",
                )?;
            }
            Err(err) => hold_for_pick(store, group.id, passing, &err.to_string())?,
        }
        Ok(())
    }

    async fn finish_best_selection(
        &mut self,
        store: &mut Store,
        group: &TaskRecord,
        candidates: &[BestCandidate],
        winner: &BestCandidate,
        report: &mut StepReport,
    ) -> Result<(), RunnerError> {
        for loser in candidates.iter().filter(|candidate| !candidate.selected) {
            self.fail_candidate(
                store,
                loser.task,
                RunOutcome::Held,
                &format!(
                    "candidate {loser_id} was not selected; {winner_id} won",
                    loser_id = loser.task,
                    winner_id = winner.task
                ),
            )?;
            self.cleanup_candidate(store, group.id, loser.task).await?;
        }
        let state = store
            .task(winner.task)?
            .ok_or(StoreError::TaskNotFound(winner.task))?;
        match state.state() {
            TaskState::Reviewing => {
                if matches!(group.state(), TaskState::Held { .. }) {
                    store.transition_task(group.id, TaskState::Reviewing)?;
                    crate::recover::reopen_parent(store, group.id)?;
                }
                self.approved
                    .insert(winner.task, winner.checked_head.clone());
            }
            state @ (TaskState::Held { .. } | TaskState::Failed { .. } | TaskState::Merged)
                if state != group.state() =>
            {
                if state == &TaskState::Merged && matches!(group.state(), TaskState::Held { .. }) {
                    store.transition_task(group.id, TaskState::Reviewing)?;
                }
                if let Some(output) = store.task_output(winner.task)? {
                    store.set_task_output(group.id, &output)?;
                }
                store.transition_task(group.id, state.clone())?;
                store.add_event(
                    "best_of",
                    Some(group.id),
                    None,
                    &format!("winner {} is {}", winner.task, state.name()),
                )?;
                report.closed.push(group.id);
            }
            _ => {}
        }
        Ok(())
    }

    async fn cleanup_candidate(
        &self,
        store: &mut Store,
        group: TaskId,
        candidate: TaskId,
    ) -> Result<(), StoreError> {
        if store.task_run(candidate)?.is_none()
            || store
                .events_for_task(candidate)?
                .iter()
                .any(|event| event.kind == "best_of_cleanup_failed")
        {
            return Ok(());
        }
        match crate::recover::remove_attempt(store, &self.worktrees, &self.cfg.repo, candidate)
            .await
        {
            Ok(true) => {
                store.add_event(
                    "best_of",
                    Some(group),
                    None,
                    &format!("removed candidate {candidate}'s worktree and branch"),
                )?;
            }
            result => {
                let reason = match result {
                    Err(err) => err.to_string(),
                    _ => "the worktree was missing, so the branch could not be verified".into(),
                };
                let message = format!("candidate {candidate} cleanup failed: {reason}");
                store.add_event("best_of_cleanup_failed", Some(candidate), None, &message)?;
                store.add_event("error", Some(group), None, &message)?;
            }
        }
        Ok(())
    }
}

fn hold_for_pick(
    store: &mut Store,
    group: TaskId,
    passing: &[(&BestCandidate, &String)],
    why: &str,
) -> Result<(), StoreError> {
    let ids: Vec<_> = passing
        .iter()
        .map(|(candidate, _)| candidate.task.to_string())
        .collect();
    let reason = format!(
        "Verified candidates: {}. Run swarm-cli task pick {group} <candidate>. {why}",
        ids.join(", ")
    );
    store.add_event("best_of", Some(group), None, &reason)?;
    store.transition_task(group, held(&reason))?;
    Ok(())
}
