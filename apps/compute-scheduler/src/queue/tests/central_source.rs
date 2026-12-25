use super::*;
use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};

fn recipe() -> Value {
    let hash = "a".repeat(64);
    let source = json!({"size_bytes":32,"sha256":hash,"url":"https://artifacts.invalid/file?signed=private"});
    json!({
        "schema_version":1, "model":source,
        "runtime_files":{"llama-server":{"size_bytes":32,"sha256":hash,"archive":"runtime","member":"bin/llama-server"}},
        "archives":{"runtime":{"size_bytes":64,"sha256":hash,"url":"https://artifacts.invalid/env.tgz","format":"tar.gz"}},
        "plan":{"schema_version":1,"model_id":"m","variant_id":"v","runtime_id":"runtime","model_file":"m.gguf",
            "model_sha256":hash,"runtime_files":{"llama-server":hash},"context_tokens":512,"cpu_threads":4,"gpu_layers":2,"vram_mib":512,"memory_mib":1024}
    })
}

#[test]
fn registry_loads_only_enrolled_private_regular_files_and_checks_archive_pins() {
    let state = std::env::temp_dir().join(format!("compute-source-{}", Uuid::new_v4()));
    let dir = state.join("model-sources");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let store = |name: &str, value: Value| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(format!("{name}.json")))
            .unwrap();
        file.write_all(value.to_string().as_bytes()).unwrap();
    };
    store("good", recipe());
    store("unlisted", recipe());
    store("world", recipe());
    fs::set_permissions(dir.join("world.json"), fs::Permissions::from_mode(0o644)).unwrap();
    symlink(dir.join("good.json"), dir.join("link.json")).unwrap();
    let mut invalid = recipe();
    invalid["archives"]["runtime"]["url"] = json!("http://insecure.invalid/release.zip");
    store("http", invalid);
    let mut invalid = recipe();
    invalid["runtime_files"]["llama-server"]["sha256"] = json!("b".repeat(64));
    store("badpin", invalid);
    let mut invalid = recipe();
    invalid["runtime_files"]["llama-server"]["member"] = json!("../outside");
    store("badmember", invalid);
    let names = ["good", "world", "link", "http", "badpin", "badmember"].map(str::to_owned);
    let loaded = sources::load(&state, names.iter(), false);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded["good"].model, "m");
    assert_eq!(loaded["good"].variant, "v");
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn central_recipe_sent_only_to_selected_opted_in_node_with_the_matching_plan() {
    use platform_node_link::PrepareStatus;
    let now = Instant::now();
    let mut scheduler = Scheduler::new([node("old"), node("new")]);
    scheduler.sources.insert(
        "qwen".into(),
        sources::ApprovedSource::parse(recipe().to_string()).unwrap(),
    );
    let mut data = inventory(1024, vec![]);
    data.plan_assets = Some(BTreeMap::new());
    for i in 0..2 {
        let target = web::Target {
            endpoint_id: "a".repeat(64),
            relay_url: "https://relay.invalid".into(),
        };
        scheduler.update_remote(i, data.clone(), Some(target), now);
    }
    assert_eq!(scheduler.disk_status("qwen", now), DiskState::Unavailable);
    scheduler.update_prepare_report(
        1,
        vec![],
        vec!["qwen".into(), "stranger".into()],
        None,
        false,
    );
    assert_eq!(
        scheduler.disk_status("qwen", now),
        DiskState::AvailableToPrepare
    );
    assert!(scheduler.prepare_source_for(1, "qwen", now).is_none());
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Preparing
    );
    assert!(scheduler.prepare_source_for(0, "qwen", now).is_none());
    assert!(scheduler.prepare_source_for(1, "other", now).is_none());
    let payload = scheduler.prepare_source_for(1, "qwen", now).unwrap();
    assert_eq!(payload.recipe, recipe().to_string());
    assert_eq!(payload.sha256.len(), 64);
    assert!(scheduler.source_matches_route("qwen", "m", "v"));
    assert!(!scheduler.source_matches_route("qwen", "m", "another"));
    assert!(!scheduler.status(now).to_string().contains("signed=private"));
    scheduler.update_prepare_report(
        1,
        vec![],
        vec!["qwen".into()],
        Some(PrepareStatus {
            model: "qwen".into(),
            state: platform_node_link::PrepareState::Running,
        }),
        false,
    );
    assert!(scheduler.prepare_source_for(1, "qwen", now).is_none());
    assert!(scheduler
        .prepare_source_for(1, "qwen", now + INVENTORY_TTL)
        .is_none());
    assert!(scheduler.tasks.is_empty());
}

fn ticketed_recipe() -> Value {
    let mut value = recipe();
    value["archives"]["runtime"] = json!({
        "size_bytes":64, "sha256":"a".repeat(64), "format":"zip"
    });
    value["runtime_ticket"] = json!({
        "artifact_id":Uuid::from_u128(101),
        "origin":"https://artifacts.invalid",
        "environment_version_id":"env-1",
        "target_key":"ubuntu|x86_64|cuda|nvidia",
        "filename":"env.zip"
    });
    value
}

#[test]
fn ticketed_recipe_waits_for_the_selected_node_and_renews_rejected_urls_once() {
    use crate::ticket::IssuedTicket;
    use chrono::{DateTime, TimeDelta, Utc};
    use platform_node_link::{PrepareState, PrepareStatus, PrepareTicketRequest};

    let now = Instant::now();
    let target = || web::Target {
        endpoint_id: "a".repeat(64),
        relay_url: "https://relay.invalid".into(),
    };
    let mut scheduler = Scheduler::new([node("old"), node("new")]);
    scheduler.sources.insert(
        "qwen".into(),
        sources::ApprovedSource::parse(ticketed_recipe().to_string()).unwrap(),
    );
    let mut data = inventory(1024, vec![]);
    data.plan_assets = Some(BTreeMap::new());
    for i in 0..2 {
        scheduler.update_remote(i, data.clone(), Some(target()), now);
        scheduler.update_prepare_report(i, vec![], vec!["qwen".into()], None, false);
    }
    assert_eq!(scheduler.disk_status("qwen", now), DiskState::Unavailable);
    scheduler.update_prepare_report(1, vec![], vec!["qwen".into()], None, true);
    assert!(scheduler.claim_runtime_tickets(now, 1).is_empty());
    assert_eq!(
        scheduler.disk_status("qwen", now),
        DiskState::AvailableToPrepare
    );
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Preparing
    );
    assert!(scheduler
        .prepare_reply_source(0, "qwen", None, now)
        .is_none());
    assert!(scheduler.claim_runtime_tickets(now, 1).is_empty());

    let bootstrap = scheduler
        .prepare_reply_source(1, "qwen", None, now)
        .unwrap();
    let sent: Value = serde_json::from_str(&bootstrap.recipe).unwrap();
    assert_eq!(sent["ticketed_archive"], "runtime");
    assert!(sent.get("runtime_ticket").is_none());
    assert!(sent["archives"]["runtime"].get("url").is_none());
    scheduler.update_prepare_report(
        1,
        vec![],
        vec!["qwen".into()],
        Some(PrepareStatus {
            model: "qwen".into(),
            state: PrepareState::Running,
        }),
        true,
    );
    let mut wait = PrepareTicketRequest {
        plan: "qwen".into(),
        source_sha256: "f".repeat(64),
    };
    assert!(scheduler
        .prepare_reply_source(1, "qwen", Some(&wait), now)
        .is_none());
    assert!(scheduler.claim_runtime_tickets(now, 1).is_empty());
    wait.source_sha256 = bootstrap.sha256;
    assert!(scheduler
        .prepare_reply_source(1, "qwen", Some(&wait), now)
        .is_none());
    let job = scheduler.claim_runtime_tickets(now, 1).pop().unwrap();
    assert_eq!(job.binding.artifact_id, Uuid::from_u128(101));
    assert!(scheduler.claim_runtime_tickets(now, 1).is_empty());
    let issue = |signature: &str| IssuedTicket {
        download_url: format!("https://artifacts.invalid/env.zip?signature={signature}"),
        expires_at: DateTime::<Utc>::from(std::time::SystemTime::now()) + TimeDelta::minutes(15),
        request_id: Uuid::new_v4(),
    };
    scheduler.finish_runtime_ticket(job, Ok(issue("first")), now);
    let first = scheduler
        .prepare_reply_source(1, "qwen", Some(&wait), now)
        .unwrap();
    assert!(first.recipe.contains("signature=first"));
    assert!(scheduler.claim_runtime_tickets(now, 1).is_empty());

    wait.source_sha256 = first.sha256;
    assert!(scheduler
        .prepare_reply_source(1, "qwen", Some(&wait), now)
        .is_none());
    let job = scheduler.claim_runtime_tickets(now, 1).pop().unwrap();
    scheduler.finish_runtime_ticket(job, Ok(issue("second")), now);
    let renewed = scheduler
        .prepare_reply_source(1, "qwen", Some(&wait), now)
        .unwrap();
    assert!(renewed.recipe.contains("signature=second"));
    assert!(scheduler.tasks.is_empty());
    assert!(!scheduler.status(now).to_string().contains("signature"));

    data.plan_assets = Some(BTreeMap::from([("qwen".into(), true)]));
    scheduler.update_remote(1, data, Some(target()), now);
    assert_eq!(
        scheduler.prepare_disk("qwen", false, now),
        DiskState::Cached
    );
    assert!(scheduler.claim_runtime_tickets(now, 1).is_empty());
}

fn published(plan: &str, recipe: Value) -> PublishedModel {
    serde_json::from_value(json!({
        "model_id": recipe["plan"]["model_id"], "model_variant_id": recipe["plan"]["variant_id"],
        "display_name":"New model", "plan":plan, "os":"linux", "architecture":"x86_64", "source":recipe
    })).unwrap()
}

fn with_profile(mut recipe: Value, streaming: bool, normal: bool, thinking: bool) -> Value {
    let mut profiles = json!({});
    if normal {
        profiles["normal"] = json!({});
    }
    if thinking {
        profiles["thinking"] = json!({"temperature":0.6});
    }
    recipe["plan"]["online_experience"] = json!({"revision":2,"execution_config_sha256":"b".repeat(64),"environment_version_id":"new-runtime","streaming":streaming,"request_profiles":profiles});
    recipe
}

#[test]
fn bundled_release_persists_atomically_and_routes_to_a_node_without_per_model_enrollment() {
    let dir = std::env::temp_dir().join(format!("scheduler-bundled-{}", Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let config = || NodeConfig {
        id: "new".into(),
        plans: vec![],
        max_dispatched: 4,
    };
    let load = || {
        Scheduler::new([config()])
            .with_operations(&dir, BTreeMap::new(), false)
            .unwrap()
    };
    let plan = "Another-Model-auto";
    let release = published(plan, with_profile(recipe(), true, true, true));
    let mut scheduler = load();
    scheduler.catalog_register(release.clone()).unwrap();
    let stored = fs::read(dir.join("published-models.json")).unwrap();
    let mut bad = release.clone();
    bad.source.as_mut().unwrap()["plan"]["model_id"] = json!("different");
    assert!(scheduler.catalog_register(bad).is_err());
    assert_eq!(fs::read(dir.join("published-models.json")).unwrap(), stored);
    let mut changed = release.clone();
    changed.source.as_mut().unwrap()["plan"]["online_experience"]["streaming"] = json!(false);
    assert!(scheduler.catalog_register(changed).is_err());
    assert_eq!(fs::read(dir.join("published-models.json")).unwrap(), stored);
    let mut refreshed = release;
    refreshed.source.as_mut().unwrap()["model"]["url"] =
        json!("https://artifacts.invalid/file?signed=renewed");
    scheduler.catalog_register(refreshed).unwrap();
    let mut scheduler = load();
    assert!(scheduler.sources[plan]
        .wire
        .recipe
        .contains("signed=renewed"));
    let now = Instant::now();
    let mut data = inventory(1024, vec![]);
    data.plan_assets = Some(BTreeMap::new());
    scheduler.update_remote(
        0,
        data.clone(),
        Some(web::Target {
            endpoint_id: "a".repeat(64),
            relay_url: "https://relay.invalid".into(),
        }),
        now,
    );
    scheduler.update_prepare_report(0, vec![], vec![], None, false);
    assert_eq!(scheduler.disk_status(plan, now), DiskState::Unavailable);
    scheduler.update_published_acceptance(0, true);
    scheduler.update_prepare_report(0, vec![], vec![], None, false);
    assert_eq!(
        scheduler.disk_status(plan, now),
        DiskState::AvailableToPrepare
    );
    assert_eq!(
        scheduler.available_capabilities(plan, now).supported_modes,
        [web::Mode::Normal, web::Mode::Thinking]
    );
    let rows = scheduler.catalog_list(now);
    assert_eq!(rows["models"][0]["manifest_present"], true);
    assert!(rows["models"][0].get("source").is_none());
    assert!(!scheduler.status(now).to_string().contains("signed="));
    assert_eq!(
        scheduler.prepare_disk(plan, true, now),
        DiskState::Preparing
    );
    assert!(scheduler
        .prepare_source_for(0, plan, now)
        .unwrap()
        .recipe
        .contains("signed=renewed"));
    data.plan_assets = Some(BTreeMap::from([(plan.into(), true)]));
    data.plan_capabilities.insert(
        plan.into(),
        web::ModelCapabilities {
            streaming: false,
            supported_modes: vec![web::Mode::Normal],
        },
    );
    scheduler.update_remote(
        0,
        data,
        Some(web::Target {
            endpoint_id: "a".repeat(64),
            relay_url: "https://relay.invalid".into(),
        }),
        now,
    );
    scheduler.update_prepare_report(0, vec![], vec![], None, false);
    assert!(!scheduler.available_capabilities(plan, now).streaming);
    assert!(!scheduler
        .available_capabilities(plan, now)
        .supports(web::Mode::Thinking));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn declared_thinking_mode_runs_without_a_stream_grant_and_rejects_unsupported_modes() {
    let now = Instant::now();
    let plan = "New-Model-auto";
    let mut scheduler = Scheduler::new([NodeConfig {
        id: "new".into(),
        plans: vec![],
        max_dispatched: 4,
    }]);
    scheduler
        .catalog_register(published(plan, with_profile(recipe(), false, false, true)))
        .unwrap();
    let mut data = inventory(1024, vec![]);
    data.plan_assets = Some(BTreeMap::from([(plan.into(), true)]));
    data.plan_capabilities.insert(
        plan.into(),
        web::ModelCapabilities {
            streaming: false,
            supported_modes: vec![web::Mode::Thinking],
        },
    );
    scheduler.update_remote(
        0,
        data,
        Some(web::Target {
            endpoint_id: "a".repeat(64),
            relay_url: "https://relay.invalid".into(),
        }),
        now,
    );
    scheduler.update_published_acceptance(0, true);
    scheduler.update_prepare_report(0, vec![], vec![], None, false);
    let identity = || WebIdentity {
        endpoint_id: "b".repeat(64),
        platform_model: Some(("m".into(), "v".into())),
    };
    let id = Uuid::new_v4();
    scheduler
        .submit_web_request(
            id,
            plan.into(),
            "test".into(),
            identity(),
            Some((web::Mode::Thinking, false)),
            now,
        )
        .unwrap();
    assert!(matches!(
        scheduler.submit_web_request(
            Uuid::new_v4(),
            plan.into(),
            "test".into(),
            identity(),
            Some((web::Mode::Thinking, true)),
            now
        ),
        Err(TaskError::Streaming)
    ));
    assert!(matches!(
        scheduler.submit_web(Uuid::new_v4(), plan.into(), "test".into(), identity(), now),
        Err(TaskError::Mode)
    ));
    let dispatched = scheduler.dispatch(now);
    assert_eq!(dispatched.len(), 1);
    assert!(dispatched[0].streaming.is_none());
    assert_eq!(dispatched[0].mode, Some(web::Mode::Thinking));
}

#[test]
fn mode_and_streaming_must_be_supported_by_the_same_node_and_prepare_selects_the_requested_mode() {
    let now = Instant::now();
    let plan = "Mixed-model-auto";
    let mut scheduler = Scheduler::new(["normal", "thinking"].map(|id| NodeConfig {
        id: id.into(),
        plans: vec![],
        max_dispatched: 4,
    }));
    scheduler
        .catalog_register(published(plan, with_profile(recipe(), true, true, true)))
        .unwrap();
    let target = || {
        Some(web::Target {
            endpoint_id: "a".repeat(64),
            relay_url: "https://relay.invalid".into(),
        })
    };
    for (index, (mode, streaming)) in [(web::Mode::Normal, true), (web::Mode::Thinking, false)]
        .into_iter()
        .enumerate()
    {
        let mut data = inventory(1024, vec![]);
        data.plan_assets = Some(BTreeMap::from([(plan.into(), true)]));
        data.plan_capabilities.insert(
            plan.into(),
            web::ModelCapabilities {
                streaming,
                supported_modes: vec![mode],
            },
        );
        scheduler.update_remote(index, data, target(), now);
        scheduler.update_published_acceptance(index, true);
        scheduler.update_prepare_report(index, vec![], vec![], None, false);
    }
    let capabilities = scheduler.available_capabilities(plan, now);
    assert_eq!(
        capabilities.supported_modes,
        [web::Mode::Normal, web::Mode::Thinking]
    );
    assert!(!capabilities.streaming);
    assert!(scheduler.supports_web_request(plan, web::Mode::Normal, true, now));
    assert!(!scheduler.supports_web_request(plan, web::Mode::Thinking, true, now));
    let identity = || WebIdentity {
        endpoint_id: "b".repeat(64),
        platform_model: Some(("m".into(), "v".into())),
    };
    assert!(matches!(
        scheduler.submit_web_request(
            Uuid::new_v4(),
            plan.into(),
            "test".into(),
            identity(),
            Some((web::Mode::Thinking, true)),
            now
        ),
        Err(TaskError::Streaming)
    ));
    let mut cold = inventory(1024, vec![]);
    cold.plan_assets = Some(BTreeMap::new());
    scheduler.update_remote(1, cold, target(), now);
    scheduler.update_prepare_report(1, vec![], vec![], None, false);
    let id = Uuid::new_v4();
    scheduler
        .submit_web_request(
            id,
            plan.into(),
            "test".into(),
            identity(),
            Some((web::Mode::Thinking, false)),
            now,
        )
        .unwrap();
    assert!(scheduler.dispatch(now).is_empty());
    assert!(scheduler.prepare_source_for(0, plan, now).is_none());
    assert!(scheduler.prepare_source_for(1, plan, now).is_some());
    let mut ready = inventory(1024, vec![]);
    ready.plan_assets = Some(BTreeMap::from([(plan.into(), true)]));
    ready.plan_capabilities.insert(
        plan.into(),
        web::ModelCapabilities {
            streaming: true,
            supported_modes: vec![web::Mode::Normal, web::Mode::Thinking],
        },
    );
    scheduler.update_remote(1, ready, target(), now);
    scheduler.update_prepare_report(1, vec![], vec![], None, false);
    let dispatched = scheduler.dispatch(now);
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].node, 1);
    assert_eq!(dispatched[0].mode, Some(web::Mode::Thinking));
}

#[test]
fn new_registration_requires_a_complete_template_before_any_metadata_is_saved() {
    let mut scheduler = Scheduler::new([]);
    let mut release = published("New-model-auto", recipe());
    let complete = release.source.take().unwrap();
    assert!(scheduler.catalog_register(release.clone()).is_err());
    assert!(scheduler.catalog.models.is_empty());
    for (key, value) in [
        ("parallel_slots", json!(3)),
        ("resource_mode", json!("guess")),
        ("output_tokens", json!(512)),
        ("unknown_option", json!(true)),
        ("max_gpus", json!(9)),
    ] {
        let mut source = complete.clone();
        source["plan"][key] = value;
        release.source = Some(source);
        assert!(scheduler.catalog_register(release.clone()).is_err());
        assert!(scheduler.catalog.models.is_empty());
        assert!(scheduler.sources.is_empty());
    }
    release.source = Some(complete);
    scheduler.catalog_register(release).unwrap();
}
