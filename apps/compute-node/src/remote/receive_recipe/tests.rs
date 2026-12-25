use std::os::unix::fs::PermissionsExt;

use platform_node_link::web::Mode;
use serde_json::{json, Value};

use super::*;
use crate::{cli_output, state::Paths};

const PLAN: &str = "Example-2B-auto";
const MODEL: &[u8] = b"GGUFnode-fixture";
const RUNNER: &[u8] = b"\x7fELFnode-fixture";

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn manifest() -> Value {
    let file = |bytes: &[u8]| {
        json!({
            "url":"https://newly-published.invalid/file", "size_bytes":bytes.len(), "sha256":sha(bytes),
        })
    };
    json!({
        "schema_version":1,
        "plan":{
            "schema_version":1,"model_id":"new-model","variant_id":"new-variant",
            "runtime_id":"new-runtime","model_file":"new-model.gguf","model_sha256":sha(MODEL),
            "runtime_files":{"llama-server":sha(RUNNER)},
            "context_tokens":512,"gpu_layers":1,"cpu_threads":1,
            "resource_mode":"manual","vram_mib":1,"memory_mib":1,
            "online_experience":{
                "revision":2,"execution_config_sha256":"a1".repeat(32),
                "environment_version_id":"new-linux-environment","streaming":true,
                "request_profiles":{"normal":{"temperature":0.7},"thinking":{"temperature":0.6}},
            },
        },
        "model":file(MODEL),"runtime_files":{"llama-server":file(RUNNER)},
    })
}

fn source(value: &Value) -> PrepareSource {
    let recipe = value.to_string();
    PrepareSource {
        sha256: sha(recipe.as_bytes()),
        recipe,
    }
}

fn private_tree(root: &Path) -> Paths {
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let paths = Paths {
        config: root.join("config.json"),
        state: root.into(),
        models: root.join("models"),
        environments: root.join("environments"),
        logs: root.join("logs"),
        runtime: root.join("run"),
        socket: root.join("run/control.sock"),
    };
    for directory in [
        &paths.state,
        &paths.models,
        &paths.environments,
        &paths.logs,
        &paths.runtime,
    ] {
        private_fs::ensure_directory(directory).unwrap();
    }
    paths
}

fn cached_assets(paths: &Paths) {
    let runtime = paths.environments.join("new-runtime");
    private_fs::ensure_directory(&runtime).unwrap();
    for (file, bytes, mode) in [
        (paths.models.join("new-model.gguf"), MODEL, 0o600),
        (runtime.join("llama-server"), RUNNER, 0o700),
    ] {
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
    }
}

fn published_policy() -> Policy {
    serde_json::from_value(json!({"accept_published_models": true})).unwrap()
}

#[test]
fn missing_or_empty_source_policy_does_not_grant_install_permission() {
    let config: super::super::Config = serde_json::from_value(json!({
        "node_id":"gpu-1", "scheduler":"127.0.0.1:8743",
        "server_name":"compute-scheduler.test",
        "ca_certificate":"ca.pem", "certificate":"gpu-1.pem", "private_key":"gpu-1.key"
    }))
    .unwrap();
    for policy in [
        config.prepare_sources,
        serde_json::from_value(json!({})).unwrap(),
    ] {
        policy.validate().unwrap();
        assert!(!policy.admits(PLAN));
    }
}

#[test]
fn authenticated_scheduler_policy_accepts_an_unlisted_release_and_keeps_validation() {
    let root = tempfile::tempdir().unwrap();
    let paths = private_tree(root.path());
    let policy = published_policy();
    policy.validate().unwrap();
    assert!(policy.plans().next().is_none());
    assert!(policy.admits(PLAN));
    let release = source(&manifest());
    policy.receive(&paths.state, PLAN, &release).unwrap();
    assert_eq!(
        fs::read_to_string(
            paths
                .state
                .join("received-model-sources")
                .join(format!("{PLAN}.json"))
        )
        .unwrap(),
        release.recipe,
    );
    let mut bad_digest = release.clone();
    bad_digest.sha256 = "00".repeat(32);
    assert!(policy
        .receive(&paths.state, "bad-digest", &bad_digest)
        .is_err());
    assert!(policy.receive(&paths.state, "../escape", &release).is_err());
    assert!(policy.receive(&paths.state, "--option", &release).is_err());
    let mut bad = manifest();
    bad["model"]["sha256"] = "00".repeat(32).into();
    assert!(policy
        .receive(&paths.state, "bad-pin", &source(&bad))
        .is_err());
    bad = manifest();
    bad["model"]["url"] = "http://newly-published.invalid/file".into();
    assert!(policy
        .receive(&paths.state, "bad-http", &source(&bad))
        .is_err());
    bad = manifest();
    bad["plan"]["model_file"] = "../escape.gguf".into();
    assert!(policy
        .receive(&paths.state, "bad-path", &source(&bad))
        .is_err());
    assert!(!paths
        .state
        .join("received-model-sources/bad-pin.json")
        .exists());
    assert!(!paths
        .state
        .join("received-model-sources/bad-http.json")
        .exists());
}

#[tokio::test]
async fn received_release_reuses_verified_files_then_publishes_its_declared_modes() {
    let root = tempfile::tempdir().unwrap();
    let paths = private_tree(root.path());
    cached_assets(&paths);
    published_policy()
        .receive(&paths.state, PLAN, &source(&manifest()))
        .unwrap();
    let result = pull::install(&paths, PLAN, true, false).await.unwrap();
    assert_eq!(result.downloaded_bytes, 0);
    assert_eq!(result.reused_bytes, (MODEL.len() + RUNNER.len()) as u64);
    let plan = local_model::local_plan(&paths, PLAN).unwrap();
    plan.verify(&paths).unwrap();
    assert!(plan.capabilities().streaming);
    assert_eq!(
        plan.capabilities().supported_modes,
        [Mode::Normal, Mode::Thinking]
    );
    assert!(plan.supports_web_mode(Mode::Thinking));
    let view = cli_output::models(&paths, Some(&json!({"instances":[]}))).unwrap();
    let rendered = cli_output::format_models(&view);
    assert!(rendered.contains(PLAN));
    assert!(rendered.contains("已就绪"));
    assert!(rendered.contains("未加载"));
    assert!(rendered.contains("普通／思考"));
    let repeated = pull::install(&paths, PLAN, true, false).await.unwrap();
    assert_eq!(repeated.downloaded_bytes, 0);
}

#[tokio::test]
async fn corrupt_cached_bytes_cannot_publish_a_plan() {
    let root = tempfile::tempdir().unwrap();
    let paths = private_tree(root.path());
    cached_assets(&paths);
    // Keep the same header and size so that the full digest check is exercised.
    let mut damaged = MODEL.to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(paths.models.join("new-model.gguf"), damaged).unwrap();
    published_policy()
        .receive(&paths.state, PLAN, &source(&manifest()))
        .unwrap();
    let error = pull::install(&paths, PLAN, true, false)
        .await
        .err()
        .expect("corrupt cache must be rejected")
        .to_string();
    assert!(error.contains("SHA256"));
    assert!(!paths
        .state
        .join("model-plans")
        .join(format!("{PLAN}.json"))
        .exists());
}

#[tokio::test]
async fn legacy_plan_without_online_profile_still_has_a_clear_cli_view() {
    let root = tempfile::tempdir().unwrap();
    let paths = private_tree(root.path());
    cached_assets(&paths);
    let mut legacy = manifest();
    legacy["plan"]
        .as_object_mut()
        .unwrap()
        .remove("online_experience");
    published_policy()
        .receive(&paths.state, PLAN, &source(&legacy))
        .unwrap();
    pull::install(&paths, PLAN, true, false).await.unwrap();
    let view = cli_output::model(&paths, PLAN, None).unwrap();
    assert_eq!(view["capabilities"]["streaming"], false);
    assert_eq!(view["capabilities"]["supported_modes"], json!(["NORMAL"]));
    let rendered = cli_output::format_model(&view);
    assert!(rendered.contains("支持模式：普通"));
    assert!(rendered.contains("流式输出：关闭"));
    assert!(!rendered.contains("streaming_plans"));
}

#[test]
fn explicit_legacy_policy_keeps_model_binding_and_origin_checks() {
    let root = tempfile::tempdir().unwrap();
    let paths = private_tree(root.path());
    let policy: Policy = serde_json::from_value(json!({
        "plans":{"legacy":{"model_id":"new-model","variant_id":"new-variant"}},
        "allowed_origins":["https://legacy-origin.invalid"],
    }))
    .unwrap();
    assert!(!policy.accept_published_models);
    policy.validate().unwrap();
    assert!(!policy.admits(PLAN));
    assert!(policy
        .receive(&paths.state, PLAN, &source(&manifest()))
        .is_err());
    assert!(policy
        .receive(&paths.state, "legacy", &source(&manifest()))
        .is_err());
    let mut allowed = manifest();
    allowed["model"]["url"] = "https://legacy-origin.invalid/model.gguf".into();
    allowed["runtime_files"]["llama-server"]["url"] = "https://legacy-origin.invalid/runner".into();
    policy
        .receive(&paths.state, "legacy", &source(&allowed))
        .unwrap();
    allowed["plan"]["variant_id"] = "another-variant".into();
    assert!(policy
        .receive(&paths.state, "legacy", &source(&allowed))
        .is_err());
}
