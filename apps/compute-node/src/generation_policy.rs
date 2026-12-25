//! Explicit node-operator generation policy, separate from published model assets.
//! Published recipes and their hashes remain unchanged. Each task snapshots this
//! private policy before issuing a runner request; changes affect future tasks.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{private_fs, state::Paths};

const POLICY_FILE: &str = "generation-policy.json";
const POLICY_LIMIT: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OutputLimit {
    Plan,
    Unlimited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    schema_version: u32,
    output_limit: OutputLimit,
    dsh_guard: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self::for_limit(OutputLimit::Plan)
    }
}

impl Policy {
    fn for_limit(output_limit: OutputLimit) -> Self {
        Self {
            schema_version: 1,
            output_limit,
            dsh_guard: true,
        }
    }

    fn validate(self) -> Result<Self, String> {
        if self.schema_version != 1 || !self.dsh_guard {
            return Err("节点生成策略版本无效，或 DSH 循环检测未开启。".into());
        }
        Ok(self)
    }

    pub fn unlimited(&self) -> bool {
        self.output_limit == OutputLimit::Unlimited
    }

    /// `plan` is validated by ModelSpec before use. Saturation avoids an integer
    /// wrap if a caller accidentally passes an invalid legacy value.
    pub fn request_limit(&self, plan: u32) -> i32 {
        if self.unlimited() {
            -1
        } else {
            i32::try_from(plan).unwrap_or(i32::MAX)
        }
    }

    pub fn effective(&self, plan: u32) -> Value {
        json!({
            "source": if self.unlimited() { "node_operator" } else { "published_plan" },
            "output_limit": self.output_limit,
            "max_tokens": self.request_limit(plan),
            "plan_output_tokens": plan,
            "dsh_guard": true,
        })
    }
}

fn read(paths: &Paths) -> Result<Option<Policy>, String> {
    private_fs::check_directory(&paths.state)?;
    private_fs::read_json_bounded::<Policy>(&paths.state.join(POLICY_FILE), POLICY_LIMIT)?
        .map(Policy::validate)
        .transpose()
}

pub(super) fn load(paths: &Paths) -> Result<Policy, String> {
    Ok(read(paths)?.unwrap_or_default())
}

pub(super) fn set(paths: &Paths, limit: OutputLimit) -> Result<(), String> {
    private_fs::check_directory(&paths.state)?;
    let _lock = private_fs::lock(&paths.runtime.join("generation-policy.lock"), true)?;
    private_fs::write_json(&paths.state.join(POLICY_FILE), &Policy::for_limit(limit))
}

pub(super) fn view(paths: &Paths) -> Result<Value, String> {
    let stored = read(paths)?;
    let policy = stored.unwrap_or_default();
    Ok(json!({
        "schema_version": 1,
        "configured": stored.is_some(),
        "output_limit": policy.output_limit,
        "dsh_guard": true,
        "scope": "node",
        "takes_effect": "next_task",
        "published_model_plans_unchanged": true,
        "policy_file": paths.state.join(POLICY_FILE),
    }))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    fn paths() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = root.path().join("run");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = Paths {
            config: root.path().join("config"),
            state: root.path().to_owned(),
            models: root.path().join("models"),
            environments: root.path().join("environments"),
            logs: root.path().join("logs"),
            runtime: runtime.clone(),
            socket: runtime.join("node.sock"),
        };
        (root, paths)
    }

    #[test]
    fn absent_policy_preserves_legacy_budget_and_enables_guard() {
        let (_root, paths) = paths();
        let policy = load(&paths).unwrap();
        assert!(!policy.unlimited());
        assert_eq!(policy.request_limit(800), 800);
        assert_eq!(view(&paths).unwrap()["configured"], false);
        assert_eq!(policy.effective(800)["dsh_guard"], true);
    }

    #[test]
    fn unlimited_policy_overrides_request_without_rewriting_plan() {
        let (_root, paths) = paths();
        let published = paths.state.join("published-source.json");
        fs::write(&published, b"{\"output_tokens\":800}").unwrap();
        set(&paths, OutputLimit::Unlimited).unwrap();
        let snapshot = load(&paths).unwrap();
        assert!(snapshot.unlimited());
        assert_eq!(snapshot.request_limit(800), -1);
        assert_eq!(snapshot.effective(800)["plan_output_tokens"], 800);
        assert_eq!(view(&paths).unwrap()["takes_effect"], "next_task");
        assert_eq!(fs::read(&published).unwrap(), b"{\"output_tokens\":800}");
        set(&paths, OutputLimit::Plan).unwrap();
        assert_eq!(load(&paths).unwrap().request_limit(800), 800);
        // A running task keeps the policy captured before the operator changed it.
        assert_eq!(snapshot.request_limit(800), -1);
        assert_eq!(
            fs::metadata(paths.state.join(POLICY_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }

    #[test]
    fn malformed_or_disabled_guard_policy_fails_closed() {
        let (_root, paths) = paths();
        for value in [
            json!({"schema_version":2,"output_limit":"unlimited","dsh_guard":true}),
            json!({"schema_version":1,"output_limit":"unlimited","dsh_guard":false}),
            json!({"schema_version":1,"output_limit":"infinite","dsh_guard":true}),
            json!({"schema_version":1,"output_limit":"unlimited","dsh_guard":true,"unknown":1}),
        ] {
            private_fs::write_json(&paths.state.join(POLICY_FILE), &value).unwrap();
            assert!(load(&paths).is_err());
        }
    }

    #[test]
    fn unsafe_policy_file_is_not_silently_replaced() {
        let (_root, paths) = paths();
        set(&paths, OutputLimit::Unlimited).unwrap();
        let file = paths.state.join(POLICY_FILE);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&paths).is_err());
        assert!(set(&paths, OutputLimit::Plan).is_err());
        assert!(fs::read_to_string(file).unwrap().contains("unlimited"));
    }
}
