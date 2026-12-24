use super::*;
use platform_node_link::{PrepareState, PrepareStatus};

fn advertise(
    scheduler: &mut Scheduler,
    index: usize,
    data: &Inventory,
    plans: &[&str],
    status: Option<PrepareState>,
    now: Instant,
) {
    scheduler.update_remote(
        index,
        data.clone(),
        Some(web::Target {
            endpoint_id: "a".repeat(64),
            relay_url: "https://relay.invalid/".into(),
        }),
        now,
    );
    scheduler.update_prepare_report(
        index,
        plans.iter().map(|s| s.to_string()).collect(),
        Vec::new(),
        status.map(|state| PrepareStatus {
            model: "qwen".into(),
            state,
        }),
        false,
    );
}

fn disk_inventory(cached: bool) -> Inventory {
    let mut data = inventory(1024, vec![]);
    data.plan_assets = Some(BTreeMap::from([("qwen".into(), cached)]));
    data.streaming_plans = vec!["qwen".into()];
    data
}

#[test]
fn prepare_coalesces_and_never_creates_an_inference_task() {
    let now = Instant::now();
    let mut scheduler = Scheduler::new([node("one"), node("two")]);
    let data = disk_inventory(false);
    advertise(&mut scheduler, 0, &data, &["qwen", "other"], None, now);
    advertise(
        &mut scheduler,
        1,
        &disk_inventory(false),
        &["qwen"],
        None,
        now,
    );
    assert_eq!(
        scheduler.disk_status("qwen", now),
        DiskState::AvailableToPrepare
    );
    assert!(scheduler.preparations.is_empty());
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Preparing
    );
    let first = scheduler.preparations["qwen"].id;
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Preparing
    );
    assert_eq!(scheduler.preparations["qwen"].id, first);
    assert_eq!(scheduler.prepare_for(0, now).as_deref(), Some("qwen"));
    assert!(scheduler.prepare_for(1, now).is_none());
    assert_eq!(
        scheduler.prepare_disk("other", false, now),
        DiskState::Unavailable
    );
    assert!(scheduler.dispatch(now).is_empty());
    assert!(scheduler.prewarm_for(0).is_none());
    assert!(scheduler.tasks.is_empty());
}

#[test]
fn ready_resident_then_disk_cache_bypass_network_pulls() {
    let now = Instant::now();
    let mut scheduler = Scheduler::new([node("missing"), node("cache"), node("resident")]);
    let data = disk_inventory(false);
    advertise(&mut scheduler, 0, &data, &["qwen"], None, now);
    advertise(&mut scheduler, 1, &disk_inventory(true), &[], None, now);
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Cached
    );
    let mut warm = disk_inventory(true);
    warm.models.push(model(0, vec![]));
    advertise(&mut scheduler, 2, &warm, &[], None, now);
    assert_eq!(scheduler.prepare_disk("qwen", false, now), DiskState::Warm);
    assert!(scheduler.preparations.is_empty());
    assert!(scheduler.dispatch(now).is_empty());
}

#[test]
fn original_stream_task_waits_past_queue_expiry_and_dispatches_only_after_cache_verified() {
    let start = Instant::now();
    let mut scheduler = Scheduler::new([node("v100")]);
    let mut data = disk_inventory(false);
    advertise(&mut scheduler, 0, &data, &["qwen"], None, start);
    assert!(scheduler.available_capabilities("qwen", start).streaming);
    let id = Uuid::new_v4();
    let submit = |s: &mut Scheduler, now| {
        s.submit_web_mode(
            id,
            "qwen".into(),
            "original".into(),
            streaming_identity(),
            Some(web::Mode::Thinking),
            now,
        )
        .unwrap()
    };
    assert_eq!(submit(&mut scheduler, start)["state"], "queued");
    let later = start + QUEUE_TTL + Duration::from_secs(20);
    // Worker exit alone is insufficient; wait for the independent asset manifest.
    advertise(
        &mut scheduler,
        0,
        &data,
        &["qwen"],
        Some(PrepareState::Ready),
        later,
    );
    assert!(scheduler.dispatch(later).is_empty());
    assert_eq!(
        submit(&mut scheduler, later)["execution_state"],
        "not_executed"
    );
    data.plan_assets
        .as_mut()
        .unwrap()
        .insert("qwen".into(), true);
    advertise(
        &mut scheduler,
        0,
        &data,
        &["qwen"],
        Some(PrepareState::Ready),
        later,
    );
    let dispatch = scheduler.dispatch(later).pop().unwrap();
    assert_eq!(dispatch.id, id);
    assert_eq!(dispatch.prompt, "original");
    assert!(matches!(
        dispatch.streaming.unwrap().mode,
        web::Mode::Thinking
    ));
    assert!(scheduler.dispatch(later).is_empty());
    assert_eq!(submit(&mut scheduler, later)["state"], "dispatched");
}

#[test]
fn preparation_failure_cancel_and_timeout_leave_waiting_tasks_unexecuted() {
    let now = Instant::now();
    for expected in [
        DiskState::Failed,
        DiskState::TimedOut,
        DiskState::Unavailable,
    ] {
        let mut scheduler = Scheduler::new([node("v100")]);
        let mut data = disk_inventory(false);
        advertise(&mut scheduler, 0, &data, &["qwen"], None, now);
        let submit = |s: &mut Scheduler| {
            let id = Uuid::new_v4();
            s.submit_web(id, "qwen".into(), "hello".into(), streaming_identity(), now)
                .unwrap();
            id
        };
        let cancelled = submit(&mut scheduler);
        let id = submit(&mut scheduler);
        assert_eq!(
            scheduler.cancel_web(cancelled, now).unwrap()["execution_state"],
            "not_executed"
        );
        let later = if expected == DiskState::TimedOut {
            now + Duration::from_secs(7 * 3600)
        } else {
            now
        };
        if expected == DiskState::Unavailable {
            data.run.generation += 1;
            data.run.run_id = Uuid::new_v4();
            advertise(&mut scheduler, 0, &data, &[], None, later);
        } else if expected == DiskState::Failed {
            advertise(
                &mut scheduler,
                0,
                &data,
                &[],
                Some(PrepareState::Failed),
                later,
            );
        } else {
            advertise(
                &mut scheduler,
                0,
                &data,
                &["qwen"],
                Some(PrepareState::Running),
                later,
            );
        }
        assert!(scheduler.prepare_for(0, later).is_none());
        assert!(scheduler.dispatch(later).is_empty());
        assert_eq!(scheduler.disk_status("qwen", later), expected);
        assert_eq!(scheduler.task(id).unwrap()["state"], "failed");
        assert_eq!(
            scheduler.task(id).unwrap()["execution_state"],
            "not_executed"
        );
    }
}

#[test]
fn unknown_manifest_stale_or_unenrolled_nodes_cannot_receive_a_pull() {
    let now = Instant::now();
    let mut scheduler = Scheduler::new([node("one")]);
    let mut data = disk_inventory(false);
    advertise(&mut scheduler, 0, &data, &["not-enrolled"], None, now);
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Unavailable
    );
    advertise(&mut scheduler, 0, &data, &["qwen"], None, now);
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now + INVENTORY_TTL),
        DiskState::Unavailable
    );
    data.plan_assets = None;
    advertise(&mut scheduler, 0, &data, &["qwen"], None, now);
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Unavailable
    );
    assert!(scheduler
        .choose_node("qwen", now, true, |_, _| true)
        .is_none());
    data.plan_assets = Some(BTreeMap::new());
    advertise(&mut scheduler, 0, &data, &["qwen"], None, now);
    scheduler.set_draining("one", true).unwrap();
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Unavailable
    );
}
