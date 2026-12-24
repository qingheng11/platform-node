use super::*;

impl Scheduler {
    pub fn admission_policy() -> Value {
        json!({"queued_replay_supported":true, "web_queue_timeout_seconds":null,
            "queue_window":MAX_QUEUED, "task_window":MAX_TASKS})
    }

    // The marker is durable before Dispatch is exposed to a node. A record
    // already marked dispatching may only be retried here while this process
    // still knows the task is queued (for example directory fsync failed).
    pub(super) fn mark_before_dispatch(&self, id: Uuid) -> Result<(), TaskError> {
        let task = self.tasks.get(&id).ok_or(TaskError::NotFound)?;
        let Some(web) = &task.web else {
            return Ok(());
        };
        let Some(journal) = &self.admissions else {
            return Ok(());
        };
        let mut record = journal
            .read(id)
            .map_err(|_| TaskError::Unavailable)?
            .ok_or(TaskError::Unavailable)?;
        if !matches!(task.state, State::Queued)
            || record.request_sha256 != web.request_sha256
            || record.terminal.is_some()
            || record.phase.is_none()
        {
            return Err(TaskError::Unavailable);
        }
        record.phase = Some(AdmissionPhase::Dispatching);
        journal
            .write(id, &record)
            .map_err(|_| TaskError::Unavailable)
    }

    pub(super) fn cancel_archived_wait(&self, id: Uuid) -> Result<bool, TaskError> {
        if self.tasks.contains_key(&id) {
            return Ok(false);
        }
        let Some(mut record) = self.admission(id)? else {
            return Ok(false);
        };
        if record.terminal.is_some() || record.phase != Some(AdmissionPhase::Queued) {
            return Ok(false);
        }
        record.phase = None;
        record.terminal = Some(json!({"task_id":id, "state":"cancelled",
            "execution_state":"not_executed", "execution_started":false}));
        self.admissions
            .as_ref()
            .ok_or(TaskError::Unavailable)?
            .write(id, &record)
            .map_err(|_| TaskError::Unavailable)?;
        Ok(true)
    }

    // A recoverable queued record must become a durable terminal before the
    // in-memory task can acknowledge cancellation or preparation failure.
    pub(super) fn finish_waiting(
        &mut self,
        id: Uuid,
        state: State,
        now: Instant,
    ) -> Result<(), TaskError> {
        let task = self.tasks.get(&id).ok_or(TaskError::NotFound)?;
        if !matches!(task.state, State::Queued)
            || !matches!(
                state,
                State::Failed { .. }
                    | State::Cancelled {
                        execution_started: false
                    }
            )
        {
            return Err(TaskError::Unavailable);
        }
        if let (Some(journal), Some(web)) = (&self.admissions, &task.web) {
            let mut record = journal
                .read(id)
                .map_err(|_| TaskError::Unavailable)?
                .ok_or(TaskError::Unavailable)?;
            let mut terminal = self.task(id).map_err(|_| TaskError::Unavailable)?;
            let fields = serde_json::to_value(&state).map_err(|_| TaskError::Unavailable)?;
            terminal
                .as_object_mut()
                .ok_or(TaskError::Unavailable)?
                .extend(fields.as_object().ok_or(TaskError::Unavailable)?.clone());
            terminal
                .as_object_mut()
                .ok_or(TaskError::Unavailable)?
                .remove("last_retry");
            if record.request_sha256 != web.request_sha256
                || (record.phase.is_none() && record.terminal.is_none())
                || record
                    .terminal
                    .as_ref()
                    .is_some_and(|previous| previous != &terminal)
            {
                return Err(TaskError::Unavailable);
            }
            record.phase = None;
            record.terminal = Some(terminal);
            journal
                .write(id, &record)
                .map_err(|_| TaskError::Unavailable)?;
        }
        let task = self.tasks.get_mut(&id).ok_or(TaskError::NotFound)?;
        task.state = state;
        task.finished = Some(now);
        task.retry_detail = None;
        self.queued.retain(|queued| *queued != id);
        Ok(())
    }

    // A terminal rename can have happened even if directory fsync returned
    // an error. Reconfirm that same terminal before preparation conditions
    // change, rather than leave its in-memory queued twin waiting forever.
    pub(super) fn reconcile_waiting_terminal(&mut self, id: Uuid) -> Result<bool, TaskError> {
        let task = self.tasks.get(&id).ok_or(TaskError::NotFound)?;
        let Some(web) = &task.web else {
            return Ok(false);
        };
        let Some(journal) = &self.admissions else {
            return Ok(false);
        };
        let record = journal
            .read(id)
            .map_err(|_| TaskError::Unavailable)?
            .ok_or(TaskError::Unavailable)?;
        let Some(terminal) = &record.terminal else {
            return Ok(false);
        };
        let Some(fields) = terminal.as_object() else {
            return Err(TaskError::Unavailable);
        };
        let allowed = [
            "task_id",
            "state",
            "execution_state",
            "plan",
            "error",
            "execution_started",
            "last_retry",
        ];
        let valid_outcome = match terminal["state"].as_str() {
            Some("failed") => {
                terminal["error"].is_string() && terminal.get("execution_started").is_none()
            }
            Some("cancelled") => {
                terminal["execution_started"] == false && terminal.get("error").is_none()
            }
            _ => false,
        };
        if !matches!(task.state, State::Queued)
            || record.phase.is_some()
            || record.request_sha256 != web.request_sha256
            || terminal["task_id"] != json!(id)
            || terminal["execution_state"] != "not_executed"
            || terminal
                .get("plan")
                .is_some_and(|plan| plan.as_str() != Some(task.plan.as_str()))
            || terminal
                .get("last_retry")
                .is_some_and(|retry| !retry.is_string())
            || fields.keys().any(|key| !allowed.contains(&key.as_str()))
            || !valid_outcome
        {
            return Err(TaskError::Unavailable);
        }
        journal
            .write(id, &record)
            .map_err(|_| TaskError::Unavailable)?;
        self.tasks.remove(&id);
        Ok(true)
    }

    // A completed web task can leave the bounded in-memory window only after
    // its node read window elapsed and its precise metadata is durable.
    // CLI results and unfinished/unarchived web tasks are never evicted here.
    pub(super) fn trim_web_terminal_cache(&mut self, now: Instant) {
        if self.tasks.len() < MAX_TASKS || self.admissions.is_none() {
            return;
        }
        let mut candidates: Vec<_> = self
            .tasks
            .iter()
            .filter_map(|(id, task)| {
                if task.web.is_none()
                    || matches!(task.state, State::Queued | State::Dispatched { .. })
                {
                    return None;
                }
                task.finished
                    .filter(|finished| now.saturating_duration_since(*finished) >= web::RESULT_TTL)
                    .map(|finished| (*id, finished))
            })
            .collect();
        candidates.sort_by_key(|(_, finished)| *finished);
        for (id, _) in candidates {
            if self.tasks.len() < MAX_TASKS {
                break;
            }
            let Some(web) = self.tasks.get(&id).and_then(|task| task.web.as_ref()) else {
                continue;
            };
            let Ok(Some(record)) = self.admission(id) else {
                continue;
            };
            if record.phase.is_some() || record.request_sha256 != web.request_sha256 {
                continue;
            }
            let Ok(mut current) = self.task(id) else {
                continue;
            };
            if current.get("result_route").is_some() {
                current["result_route"] = Value::Null;
            }
            if record.terminal.as_ref() == Some(&current) {
                self.tasks.remove(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_node_link::local_node::{Answer, Gpu};
    use std::os::unix::fs::PermissionsExt;

    fn node() -> NodeConfig {
        NodeConfig {
            id: "test-node".into(),
            plans: vec!["qwen".into()],
            max_dispatched: 4,
        }
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("compute-waiting-{}", Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn scheduler(&self) -> Scheduler {
            Scheduler::new([node()]).with_admissions(Journal::open(&self.0).unwrap())
        }
        fn record_path(&self, id: Uuid) -> PathBuf {
            self.0.join("web-admissions").join(format!("{id}.json"))
        }
        fn deny_journal_writes(&self) -> ReadOnlyJournal {
            assert_ne!(
                unsafe { libc::geteuid() },
                0,
                "fault test requires ordinary Linux user"
            );
            let path = self.0.join("web-admissions");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
            ReadOnlyJournal(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    struct ReadOnlyJournal(PathBuf);
    impl Drop for ReadOnlyJournal {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn enqueue(
        scheduler: &mut Scheduler,
        id: Uuid,
        prompt: &str,
        now: Instant,
    ) -> Result<Value, TaskError> {
        scheduler.submit_web(
            id,
            "qwen".into(),
            prompt.into(),
            WebIdentity {
                endpoint_id: "c".repeat(64),
                platform_model: None,
            },
            now,
        )
    }

    fn ready(scheduler: &mut Scheduler, now: Instant) {
        scheduler.update_remote(
            0,
            Inventory {
                run: Run {
                    installation_id: Uuid::new_v4(),
                    generation: 1,
                    run_id: Uuid::new_v4(),
                },
                models: vec![],
                plan_assets: None,
                streaming_plans: vec![],
                plan_capabilities: BTreeMap::new(),
                stream_follow: false,
                gpus: vec![Gpu {
                    index: 0,
                    name: "test".into(),
                    uuid: None,
                    free_bytes: Some(16_000),
                    total_bytes: None,
                }],
            },
            Some(web::Target {
                endpoint_id: "a".repeat(64),
                relay_url: "https://relay.example.invalid/".into(),
            }),
            now,
        );
    }

    fn success(id: Uuid) -> Output {
        Output {
            task_id: id,
            instance_id: Uuid::new_v4(),
            answer: Answer {
                text: "private-body".into(),
                reasoning_text: Some("private-reasoning".into()),
                input_tokens: Some(3),
                output_tokens: Some(4),
                generation_duration_ms: None,
                tokens_per_second: None,
                stop_reason: Some("stop".into()),
                usage_status: Some("known".into()),
            },
        }
    }

    #[test]
    fn web_wait_has_no_capacity_timeout_but_cli_still_expires() {
        let fixture = Fixture::new();
        let mut scheduler = fixture.scheduler();
        let now = Instant::now();
        let web = Uuid::new_v4();
        let cli = Uuid::new_v4();
        enqueue(&mut scheduler, web, "hello", now).unwrap();
        scheduler
            .submit(cli, "qwen".into(), "hello".into(), now)
            .unwrap();
        assert!(scheduler
            .dispatch(now + Duration::from_secs(3600))
            .is_empty());
        assert_eq!(scheduler.web_task(web).unwrap()["state"], "queued");
        assert_eq!(scheduler.task(cli).unwrap()["state"], "failed");
        let later = now + Duration::from_secs(3601);
        ready(&mut scheduler, later);
        assert_eq!(scheduler.dispatch(later)[0].id, web);
    }

    #[test]
    fn accepted_retry_requeues_after_long_run_even_with_full_new_admission_window() {
        let fixture = Fixture::new();
        let mut scheduler = fixture.scheduler();
        let now = Instant::now();
        let id = Uuid::new_v4();
        ready(&mut scheduler, now);
        enqueue(&mut scheduler, id, "hello", now).unwrap();
        assert_eq!(scheduler.dispatch(now)[0].id, id);
        for _ in 0..MAX_QUEUED {
            enqueue(&mut scheduler, Uuid::new_v4(), "wait", now).unwrap();
        }
        assert!(matches!(
            enqueue(&mut scheduler, Uuid::new_v4(), "new", now),
            Err(TaskError::Full)
        ));
        scheduler.complete(
            id,
            Err(Failure::Retry("capacity changed; never started".into())),
            now + Duration::from_secs(3600),
        );
        assert_eq!(scheduler.web_task(id).unwrap()["state"], "queued");
        assert_eq!(scheduler.queued.len(), MAX_QUEUED + 1);
        let record = scheduler.admission(id).unwrap().unwrap();
        assert!(record.phase == Some(AdmissionPhase::Queued) && record.terminal.is_none());
    }

    #[test]
    fn restart_pending_get_requires_exact_replay_and_restores_only_one_task() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut scheduler = fixture.scheduler();
        enqueue(&mut scheduler, id, "hello", now).unwrap();
        drop(scheduler);
        let mut restarted = fixture.scheduler();
        let status = restarted.web_snapshot(id, now).unwrap();
        assert_eq!(
            status,
            json!({"task_id":id,"state":"queued","execution_state":"not_executed","replay_required":true})
        );
        assert!(matches!(
            enqueue(&mut restarted, id, "changed", now),
            Err(TaskError::Conflict)
        ));
        let replay = enqueue(&mut restarted, id, "hello", now).unwrap();
        assert_eq!(replay["state"], "queued");
        assert!(replay.get("replay_required").is_none());
        enqueue(&mut restarted, id, "hello", now).unwrap();
        assert_eq!(restarted.tasks.len(), 1);
        ready(&mut restarted, now);
        let jobs = restarted.dispatch(now);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, id);
        assert!(
            restarted.admission(id).unwrap().unwrap().phase == Some(AdmissionPhase::Dispatching)
        );
    }

    #[test]
    fn replay_to_full_window_remains_accepted_and_can_be_replayed_after_capacity_returns() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut original = fixture.scheduler();
        enqueue(&mut original, id, "hello", now).unwrap();
        drop(original);
        let mut restarted = fixture.scheduler();
        for _ in 0..MAX_QUEUED {
            enqueue(&mut restarted, Uuid::new_v4(), "wait", now).unwrap();
        }
        let held = enqueue(&mut restarted, id, "hello", now).unwrap();
        assert_eq!(held["state"], "queued");
        assert_eq!(held["replay_required"], true);
        assert!(!restarted.tasks.contains_key(&id));
        let cancel = *restarted.queued.front().unwrap();
        restarted.cancel_web(cancel, now).unwrap();
        let restored = enqueue(&mut restarted, id, "hello", now).unwrap();
        assert!(restored.get("replay_required").is_none());
        assert!(restarted.tasks.contains_key(&id));
    }

    #[test]
    fn archived_pending_cancel_is_durable_and_late_replay_never_executes() {
        for via_cli in [false, true] {
            let fixture = Fixture::new();
            let now = Instant::now();
            let id = Uuid::new_v4();
            let mut original = fixture.scheduler();
            enqueue(&mut original, id, "hello", now).unwrap();
            drop(original);
            let mut restarted = fixture.scheduler();
            let cancelled = if via_cli {
                restarted.cancel(id, now).unwrap()
            } else {
                restarted.cancel_web(id, now).unwrap()
            };
            assert_eq!(cancelled["state"], "cancelled");
            assert_eq!(cancelled["execution_state"], "not_executed");
            drop(restarted);
            let mut again = fixture.scheduler();
            assert_eq!(
                enqueue(&mut again, id, "hello", now).unwrap()["state"],
                "cancelled"
            );
            ready(&mut again, now);
            assert!(again.dispatch(now).is_empty());
            assert!(again.admission(id).unwrap().unwrap().phase.is_none());
        }
    }

    #[test]
    fn dispatch_marker_failure_prevents_exposure_and_can_retry_without_duplication() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut scheduler = fixture.scheduler();
        enqueue(&mut scheduler, id, "hello", now).unwrap();
        ready(&mut scheduler, now);
        let fault = fixture.deny_journal_writes();
        assert!(scheduler.dispatch(now).is_empty());
        assert_eq!(scheduler.web_task(id).unwrap()["state"], "queued");
        assert!(scheduler.admission(id).unwrap().unwrap().phase == Some(AdmissionPhase::Queued));
        drop(fault);
        assert_eq!(scheduler.dispatch(now).len(), 1);
        assert!(scheduler.dispatch(now).is_empty());
    }

    #[test]
    fn cancellation_write_failure_never_confirms_cancel_or_revives_a_confirmed_cancellation() {
        for restart_before_cancel in [false, true] {
            let fixture = Fixture::new();
            let now = Instant::now();
            let id = Uuid::new_v4();
            let mut scheduler = fixture.scheduler();
            enqueue(&mut scheduler, id, "hello", now).unwrap();
            if restart_before_cancel {
                drop(scheduler);
                scheduler = fixture.scheduler();
            }
            let fault = fixture.deny_journal_writes();
            assert!(matches!(
                scheduler.cancel_web(id, now),
                Err(TaskError::Unavailable)
            ));
            assert_eq!(scheduler.web_task(id).unwrap()["state"], "queued");
            assert!(
                scheduler.admission(id).unwrap().unwrap().phase == Some(AdmissionPhase::Queued)
            );
            drop(fault);
            assert_eq!(scheduler.cancel_web(id, now).unwrap()["state"], "cancelled");
            drop(scheduler);
            let mut restarted = fixture.scheduler();
            assert_eq!(
                enqueue(&mut restarted, id, "hello", now).unwrap()["state"],
                "cancelled"
            );
            ready(&mut restarted, now);
            assert!(restarted.dispatch(now).is_empty());
        }
    }

    #[test]
    fn preparation_failure_is_not_acknowledged_until_terminal_is_durable() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut scheduler = fixture.scheduler();
        enqueue(&mut scheduler, id, "hello", now).unwrap();
        scheduler.tasks.get_mut(&id).unwrap().prepare_wait = PreparationWait::Pull(Uuid::new_v4());
        let fault = fixture.deny_journal_writes();
        assert!(scheduler.dispatch(now).is_empty());
        assert_eq!(scheduler.web_task(id).unwrap()["state"], "queued");
        assert!(scheduler.admission(id).unwrap().unwrap().phase == Some(AdmissionPhase::Queued));
        drop(fault);
        assert!(scheduler.dispatch(now).is_empty());
        assert_eq!(scheduler.web_task(id).unwrap()["state"], "failed");
        drop(scheduler);
        let mut restarted = fixture.scheduler();
        assert_eq!(
            enqueue(&mut restarted, id, "hello", now).unwrap()["state"],
            "failed"
        );
        ready(&mut restarted, now);
        assert!(restarted.dispatch(now).is_empty());
    }

    #[test]
    fn renamed_terminal_with_new_diagnostic_can_finish_idempotently_but_not_change_outcome() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut scheduler = fixture.scheduler();
        enqueue(&mut scheduler, id, "hello", now).unwrap();
        scheduler.tasks.get_mut(&id).unwrap().retry_detail = Some("earlier retry".into());
        scheduler
            .finish_waiting(
                id,
                State::Failed {
                    error: "same preparation failure".into(),
                },
                now,
            )
            .unwrap();
        assert!(scheduler
            .admission(id)
            .unwrap()
            .unwrap()
            .terminal
            .unwrap()
            .get("last_retry")
            .is_none());
        // Simulate rename having succeeded while its caller did not complete
        // the in-memory transition (for example directory fsync returned Err).
        let task = scheduler.tasks.get_mut(&id).unwrap();
        task.state = State::Queued;
        task.finished = None;
        task.retry_detail = Some("new save failure diagnostic".into());
        scheduler.queued.push_back(id);
        assert!(matches!(
            scheduler.finish_waiting(
                id,
                State::Failed {
                    error: "different outcome".into()
                },
                now
            ),
            Err(TaskError::Unavailable)
        ));
        scheduler
            .finish_waiting(
                id,
                State::Failed {
                    error: "same preparation failure".into(),
                },
                now,
            )
            .unwrap();
        let done = scheduler.web_task(id).unwrap();
        assert_eq!(done["state"], "failed");
        assert_eq!(done["error"], "same preparation failure");
        assert!(done.get("last_retry").is_none());
        drop(scheduler);
        let mut restarted = fixture.scheduler();
        assert_eq!(
            enqueue(&mut restarted, id, "hello", now).unwrap()["state"],
            "failed"
        );
        ready(&mut restarted, now);
        assert!(restarted.dispatch(now).is_empty());
    }

    #[test]
    fn renamed_queued_terminal_is_reconfirmed_before_newly_available_resources_can_dispatch_it() {
        for cancelled in [false, true] {
            let fixture = Fixture::new();
            let now = Instant::now();
            let id = Uuid::new_v4();
            let mut scheduler = fixture.scheduler();
            enqueue(&mut scheduler, id, "hello", now).unwrap();
            let outcome = if cancelled {
                State::Cancelled {
                    execution_started: false,
                }
            } else {
                State::Failed {
                    error: "stored preparation failure".into(),
                }
            };
            scheduler.finish_waiting(id, outcome, now).unwrap();
            // Same post-rename state as a reported fsync failure: disk has the
            // intended terminal, while the caller retained its queued task.
            let task = scheduler.tasks.get_mut(&id).unwrap();
            task.state = State::Queued;
            task.finished = None;
            task.retry_detail = Some("new save failure diagnostic".into());
            task.prepare_wait = PreparationWait::None;
            scheduler.queued.push_back(id);
            ready(&mut scheduler, now);
            let before = fs::read(fixture.record_path(id)).unwrap();
            let fault = fixture.deny_journal_writes();
            assert!(scheduler.dispatch(now).is_empty());
            assert!(scheduler.tasks.contains_key(&id));
            assert!(scheduler.queued.contains(&id));
            assert_eq!(scheduler.web_task(id).unwrap()["state"], "queued");
            assert_eq!(fs::read(fixture.record_path(id)).unwrap(), before);
            drop(fault);
            assert!(scheduler.dispatch(now).is_empty());
            assert!(!scheduler.tasks.contains_key(&id));
            assert!(!scheduler.queued.contains(&id));
            let expected = if cancelled { "cancelled" } else { "failed" };
            let archived = scheduler.web_task(id).unwrap();
            assert_eq!(archived["state"], expected);
            assert_eq!(archived["execution_state"], "not_executed");
            assert!(archived.get("last_retry").is_none());
            assert_eq!(fs::read(fixture.record_path(id)).unwrap(), before);
            assert_eq!(
                enqueue(&mut scheduler, id, "hello", now).unwrap()["state"],
                expected
            );
            assert!(scheduler.dispatch(now).is_empty());
        }
    }

    #[test]
    fn queued_terminal_reconciliation_rejects_wrong_binding_or_executed_outcome_without_overwrite()
    {
        for mutation in ["task_id", "digest", "executed", "route"] {
            let fixture = Fixture::new();
            let now = Instant::now();
            let id = Uuid::new_v4();
            let mut scheduler = fixture.scheduler();
            enqueue(&mut scheduler, id, "hello", now).unwrap();
            let mut record = scheduler.admission(id).unwrap().unwrap();
            record.phase = None;
            let mut terminal = json!({"task_id":id,"state":"failed","execution_state":"not_executed","error":"failure"});
            match mutation {
                "task_id" => terminal["task_id"] = json!(Uuid::new_v4()),
                "digest" => record.request_sha256 = "f".repeat(64),
                "executed" => terminal["execution_state"] = json!("executed"),
                "route" => terminal["result_route"] = json!({"ticket":"must-not-be-exposed"}),
                _ => unreachable!(),
            }
            record.terminal = Some(terminal);
            scheduler
                .admissions
                .as_ref()
                .unwrap()
                .write(id, &record)
                .unwrap();
            let before = fs::read(fixture.record_path(id)).unwrap();
            ready(&mut scheduler, now);
            assert!(scheduler.dispatch(now).is_empty());
            assert!(scheduler.tasks.contains_key(&id));
            assert_eq!(fs::read(fixture.record_path(id)).unwrap(), before);
            assert!(!scheduler
                .web_task(id)
                .unwrap()
                .to_string()
                .contains("must-not-be-exposed"));
        }
    }

    #[test]
    fn legacy_and_dispatched_records_stay_unknown_and_do_not_replay() {
        for phase in [None, Some(AdmissionPhase::Dispatching)] {
            let fixture = Fixture::new();
            let now = Instant::now();
            let id = Uuid::new_v4();
            let mut scheduler = fixture.scheduler();
            enqueue(&mut scheduler, id, "hello", now).unwrap();
            let mut record = scheduler.admission(id).unwrap().unwrap();
            record.phase = phase;
            scheduler
                .admissions
                .as_ref()
                .unwrap()
                .write(id, &record)
                .unwrap();
            drop(scheduler);
            let mut restarted = fixture.scheduler();
            assert_eq!(
                restarted.web_snapshot(id, now).unwrap()["state"],
                "outcome_unknown"
            );
            assert_eq!(
                enqueue(&mut restarted, id, "hello", now).unwrap()["state"],
                "outcome_unknown"
            );
            ready(&mut restarted, now);
            assert!(restarted.dispatch(now).is_empty());
        }
    }

    #[test]
    fn corrupt_phase_fails_closed_and_pending_records_contain_no_prompt_or_routes() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut scheduler = fixture.scheduler();
        enqueue(&mut scheduler, id, "private-prompt", now).unwrap();
        let record = fs::read_to_string(fixture.record_path(id)).unwrap();
        for forbidden in ["private-prompt", "ticket", "endpoint", "route", "plan"] {
            assert!(!record.contains(forbidden));
        }
        fs::write(
            fixture.record_path(id),
            record.replace("queued", "impossible"),
        )
        .unwrap();
        drop(scheduler);
        let mut restarted = fixture.scheduler();
        assert!(matches!(
            restarted.web_task(id),
            Err(TaskError::Unavailable)
        ));
        assert!(matches!(
            enqueue(&mut restarted, id, "private-prompt", now),
            Err(TaskError::Unavailable)
        ));
    }

    #[test]
    fn capacity_pressure_evicts_only_expired_durable_web_metadata_not_results_or_cli() {
        let fixture = Fixture::new();
        let now = Instant::now();
        let mut scheduler = fixture.scheduler();
        let completed = Uuid::new_v4();
        ready(&mut scheduler, now);
        enqueue(&mut scheduler, completed, "hello", now).unwrap();
        scheduler.dispatch(now);
        scheduler.complete(completed, Ok(success(completed)), now);
        let unarchived = Uuid::new_v4();
        enqueue(&mut scheduler, unarchived, "hello", now).unwrap();
        let task = scheduler.tasks.get_mut(&unarchived).unwrap();
        task.state = State::Failed {
            error: "not durable".into(),
        };
        task.finished = Some(now);
        scheduler.queued.retain(|id| *id != unarchived);
        let cli = Uuid::new_v4();
        scheduler
            .submit(cli, "qwen".into(), "cli".into(), now)
            .unwrap();
        let task = scheduler.tasks.get_mut(&cli).unwrap();
        task.state = State::Failed {
            error: "cli result".into(),
        };
        task.finished = Some(now);
        scheduler.queued.retain(|id| *id != cli);
        // Build terminal CLI cache pressure without starting any process.
        while scheduler.tasks.len() < MAX_TASKS {
            let id = Uuid::new_v4();
            scheduler
                .submit(id, "qwen".into(), "cli".into(), now)
                .unwrap();
            let task = scheduler.tasks.get_mut(&id).unwrap();
            task.state = State::Failed {
                error: "cached".into(),
            };
            task.finished = Some(now);
            scheduler.queued.retain(|queued| *queued != id);
        }
        assert!(matches!(
            enqueue(
                &mut scheduler,
                Uuid::new_v4(),
                "new",
                now + Duration::from_secs(119)
            ),
            Err(TaskError::Full)
        ));
        let next = Uuid::new_v4();
        enqueue(&mut scheduler, next, "new", now + web::RESULT_TTL).unwrap();
        assert!(!scheduler.tasks.contains_key(&completed));
        assert!(scheduler.tasks.contains_key(&unarchived));
        assert!(scheduler.tasks.contains_key(&cli));
        let archive = scheduler.web_task(completed).unwrap();
        assert_eq!(archive["state"], "succeeded");
        assert_eq!(archive["output"]["answer"]["output_tokens"], 4);
        let text = archive.to_string();
        assert!(!text.contains("private-body") && !text.contains("private-reasoning"));
        assert!(archive["result_route"].is_null());
    }
}
