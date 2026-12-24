use std::{
    collections::HashSet,
    io::{ErrorKind, Read},
};

use serde::{Deserialize, Serialize};

use super::*;

const MAX_MODELS: usize = 256;
const MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationMode {
    #[default]
    Manual,
    Platform,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedModel {
    pub model_id: String,
    pub model_variant_id: String,
    pub display_name: String,
    pub plan: String,
    pub os: String,
    pub architecture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_revision: Option<u64>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
}

fn enabled_by_default() -> bool {
    true
}

impl PublishedModel {
    fn valid(&self) -> bool {
        valid_name(&self.model_id)
            && valid_name(&self.model_variant_id)
            && valid_name(&self.plan)
            && self.display_name.trim() == self.display_name
            && !self.display_name.is_empty()
            && self.display_name.len() <= 128
            && !self.display_name.chars().any(char::is_control)
            && !self.display_name.contains("://")
            && self.os == "linux"
            && self.architecture == "x86_64"
            && self.release_ref.as_deref().is_none_or(valid_name)
            && self
                .publication_revision
                .is_none_or(|revision| revision > 0)
    }

    pub(super) fn prepared_source(&self) -> Result<Option<sources::ApprovedSource>, String> {
        self.source
            .as_ref()
            .map(|raw| {
                let source = sources::ApprovedSource::parse(raw.to_string())
                    .ok_or("模型登记中的下载清单、文件摘要或运行配置无效。")?;
                if source.model != self.model_id || source.variant != self.model_variant_id {
                    return Err("登记模型、变体与清单内容不一致。".into());
                }
                Ok(source)
            })
            .transpose()
    }

    fn key(&self) -> (&str, &str) {
        (&self.model_id, &self.model_variant_id)
    }
}

fn pinned_source(source: &Value) -> Value {
    let mut source = source.clone();
    if let Some(model) = source.get_mut("model").and_then(Value::as_object_mut) {
        model.remove("url");
    }
    for name in ["runtime_files", "archives"] {
        if let Some(entries) = source.get_mut(name).and_then(Value::as_object_mut) {
            for asset in entries.values_mut().filter_map(Value::as_object_mut) {
                asset.remove("url");
            }
        }
    }
    source
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCatalog {
    schema_version: u32,
    pub(super) models: Vec<PublishedModel>,
}

#[derive(Default)]
pub(super) struct Registry {
    path: Option<PathBuf>,
    active: bool,
    pub(super) models: Vec<PublishedModel>,
}

impl Registry {
    pub(super) fn open(dir: &Path) -> Result<Self, String> {
        let path = dir.join("published-models.json");
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    path: Some(path),
                    ..Self::default()
                })
            }
            Err(err) => return Err(format!("无法打开 Linux 发布登记文件：{err}")),
        };
        let meta = file.metadata().map_err(|err| err.to_string())?;
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
            || meta.len() > MAX_BYTES
        {
            return Err("Linux 发布登记文件的类型、权限或大小不符合要求。".into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| err.to_string())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("Linux 发布登记文件过大。".into());
        }
        let stored: StoredCatalog = serde_json::from_slice(&bytes)
            .map_err(|_| "Linux 发布登记文件 JSON 无效。".to_owned())?;
        if stored.schema_version != 1 || stored.models.len() > MAX_MODELS {
            return Err("Linux 发布登记版本或条目数无效。".into());
        }
        let mut keys = HashSet::new();
        let mut plans = HashSet::new();
        for model in &stored.models {
            if !model.valid() || !keys.insert(model.key()) || !plans.insert(model.plan.as_str()) {
                return Err("Linux 发布登记字段无效或绑定重复。".into());
            }
        }
        for model in &stored.models {
            model.prepared_source()?;
        }
        Ok(Self {
            path: Some(path),
            active: true,
            models: stored.models,
        })
    }

    fn replace(&mut self, models: Vec<PublishedModel>) -> Result<(), String> {
        if self.active && models == self.models {
            return Ok(());
        }
        if let Some(path) = &self.path {
            let directory = path.parent().expect("catalog path within state directory");
            let stored = StoredCatalog {
                schema_version: 1,
                models,
            };
            let bytes = serde_json::to_vec(&stored).map_err(|_| "发布记录无法编码。")?;
            if bytes.len() as u64 + 1 > MAX_BYTES {
                return Err("发布登记总清单超过大小限制。".into());
            }
            let temp = directory.join(format!("published-models-{}.tmp", Uuid::new_v4()));
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp)
                .map_err(|err| err.to_string())?;
            let written = (|| -> std::io::Result<()> {
                file.write_all(&bytes)?;
                file.write_all(b"\n")?;
                file.sync_all()?;
                fs::rename(&temp, path)
            })();
            if let Err(err) = written {
                let _ = fs::remove_file(&temp);
                return Err(format!("保存 Linux 发布登记失败：{err}"));
            }
            self.models = stored.models;
            self.active = true;
            File::open(directory)
                .and_then(|dir| dir.sync_all())
                .map_err(|err| format!("发布登记已写入，状态目录同步失败：{err}"))?;
        } else {
            self.models = models;
            self.active = true;
        }
        Ok(())
    }
}

impl Scheduler {
    pub fn with_registration_mode(mut self, mode: RegistrationMode) -> Self {
        self.registration_mode = mode;
        self
    }

    pub fn registration_mode(&self) -> RegistrationMode {
        self.registration_mode
    }

    pub fn catalog_active(&self) -> bool {
        self.catalog.active
    }

    pub fn catalog_entry(&self, model: &str, variant: &str) -> Option<&PublishedModel> {
        self.catalog
            .models
            .iter()
            .find(|row| row.key() == (model, variant))
    }

    pub fn catalog_register(&mut self, mut model: PublishedModel) -> Result<(), String> {
        model.plan = platform_node_link::canonical_plan_name(&model.plan).to_owned();
        if !model.valid() {
            return Err(
                "发布登记需要有效的模型、变体、名称和计划，且平台须为 linux x86_64。".into(),
            );
        }
        if let Some(previous) = self.catalog_entry(&model.model_id, &model.model_variant_id) {
            if model.publication_revision.is_none() {
                model.publication_revision = previous.publication_revision;
            }
            if model.source.is_none() {
                model.source = previous.source.clone();
            }
            if let (Some(old), Some(new)) = (&previous.source, &model.source) {
                if pinned_source(old) != pinned_source(new) {
                    return Err("此模型发布版本已有清单，内容变更须登记新的模型变体版本。".into());
                }
            }
        }
        if model.source.is_none()
            && self
                .catalog_entry(&model.model_id, &model.model_variant_id)
                .is_none()
        {
            return Err("新模型登记需要同时提供完整的 source 下载和运行清单。".into());
        }
        let source = model.prepared_source()?;
        if source
            .as_ref()
            .is_some_and(|source| source.runtime_ticket.is_some())
            && !self.ticketing
        {
            return Err("此清单需要先配置调度器运行环境票据服务。".into());
        }
        if source.is_none()
            && !self.source_matches_route(
                self.configured_plan(&model.plan),
                &model.model_id,
                &model.model_variant_id,
            )
        {
            return Err("发布记录的模型和变体与该计划的下载来源不一致。".into());
        }
        let plan = model.plan.clone();
        let mut models = self.catalog.models.clone();
        if models
            .iter()
            .any(|row| row.plan == model.plan && row.key() != model.key())
        {
            return Err("此计划已登记给其他模型或变体。".into());
        }
        if let Some(row) = models.iter_mut().find(|row| row.key() == model.key()) {
            if row.plan != model.plan {
                return Err("此模型和变体已绑定其他计划。".into());
            }
            *row = model;
        } else {
            if models.len() >= MAX_MODELS {
                return Err("Linux 发布登记已满。".into());
            }
            models.push(model);
            models.sort_by(|a, b| a.key().cmp(&b.key()));
        }
        self.catalog.replace(models)?;
        if let Some(source) = source {
            self.sources.insert(plan, source);
        }
        self.refresh_published_sources();
        Ok(())
    }

    /// Apply a versioned publication delivered by the platform. Replayed and
    /// delayed delivery must not overwrite a newer published state. A plan
    /// remains bound to its variant while node inventory is keyed by plan name.
    pub fn catalog_publish(&mut self, mut model: PublishedModel) -> Result<(), String> {
        if self.registration_mode == RegistrationMode::Manual {
            return Err(
                "当前由管理员手动登记，请使用本机 model register；平台自动同步已停用。".into(),
            );
        }
        model.plan = platform_node_link::canonical_plan_name(&model.plan).to_owned();
        let revision = model
            .publication_revision
            .filter(|revision| *revision > 0)
            .ok_or("平台发布需要大于零的 publication_revision。")?;
        if model.enabled && model.source.is_none() {
            return Err("平台开放模型时需要提供完整的 source 下载和运行清单。".into());
        }
        let previous_key = self.catalog_entry(&model.model_id, &model.model_variant_id);
        let previous_plan = self
            .catalog
            .models
            .iter()
            .find(|row| row.plan == model.plan);
        if let Some(previous) = previous_plan {
            if previous.model_id != model.model_id {
                return Err("此计划已登记给其他模型或变体。".into());
            }
            if previous.model_variant_id != model.model_variant_id {
                return Err("此计划已绑定其他模型变体，新变体需要使用独立的版本计划名。".into());
            }
        }
        if let Some(previous) = previous_key {
            if !model.enabled && model.source.is_none() {
                model.source = previous.source.clone();
            }
        }
        for previous in previous_key.into_iter().chain(previous_plan) {
            if let Some(previous_revision) = previous.publication_revision {
                if revision < previous_revision {
                    return Err("平台发布版本已过期，不能覆盖较新的登记。".into());
                }
                if revision == previous_revision {
                    return if model == *previous {
                        Ok(())
                    } else {
                        Err("同一平台发布版本的内容不一致，请提高 publication_revision。".into())
                    };
                }
            }
        }
        self.catalog_register(model)
    }

    pub fn catalog_disable(&mut self, model: &str, variant: &str) -> Result<(), String> {
        let mut models = self.catalog.models.clone();
        let row = models
            .iter_mut()
            .find(|row| row.key() == (model, variant))
            .ok_or_else(|| "未找到已登记的 Linux 模型变体。".to_owned())?;
        row.enabled = false;
        self.catalog.replace(models)?;
        self.refresh_published_sources();
        Ok(())
    }

    /// Exact registration data is exposed only over the owner's local IPC.
    /// Unlike manifest/show this may contain signed URLs and must never be printed.
    pub fn catalog_export(&self, selector: &[String]) -> Result<PublishedModel, String> {
        let matches: Vec<_> = self
            .catalog
            .models
            .iter()
            .filter(|entry| match selector {
                [plan] => entry.plan == *plan || entry.model_id == *plan,
                [model, variant] => entry.model_id == *model && entry.model_variant_id == *variant,
                _ => false,
            })
            .collect();
        match matches.as_slice() {
            [entry] => Ok((**entry).clone()),
            [] => Err("未找到登记模型，请使用 model list 查看计划名称。".into()),
            _ => Err("该模型有多个变体，请使用模型 ID 和变体 ID 精确定位。".into()),
        }
    }

    pub fn catalog_set_enabled(
        &mut self,
        selector: &[String],
        enabled: bool,
    ) -> Result<(), String> {
        let mut model = self.catalog_export(selector)?;
        if enabled {
            if model.source.is_none() {
                return Err(
                    "启用模型前请先通过 model register 补齐完整 source 下载和运行清单。".into(),
                );
            }
            model.enabled = true;
            self.catalog_register(model)
        } else {
            self.catalog_disable(&model.model_id, &model.model_variant_id)
        }
    }

    pub(super) fn catalog_rows(&self, now: Instant) -> Vec<Value> {
        self.catalog
            .models
            .iter()
            .map(|row| {
                let plan = self.configured_plan(&row.plan);
                let eligible = row.enabled
                    && self.source_matches_route(plan, &row.model_id, &row.model_variant_id);
                let mut out =
                    serde_json::to_value(row).expect("published model fields are serializable");
                out.as_object_mut().expect("model object").remove("source");
                out["manifest_present"] = json!(self.sources.contains_key(plan));
                out["capabilities"] = json!(self
                    .sources
                    .get(plan)
                    .map(|source| source.capabilities.clone())
                    .unwrap_or_else(|| self.available_capabilities(plan, now)));
                out["service_available"] = json!(eligible && self.web_plan_available(plan, now));
                out["prepare_state"] = json!(if eligible {
                    self.disk_status(plan, now)
                } else {
                    DiskState::Unavailable
                });
                out
            })
            .collect()
    }

    pub fn catalog_list(&self, now: Instant) -> Value {
        json!({"schema_version":1, "model_registration":self.registration_mode, "models":self.catalog_rows(now)})
    }

    /// Detailed manifests are only returned by the owner's local IPC command.
    /// Public catalog/status views continue to omit download sources.
    pub fn catalog_show(&self, selector: &[String], now: Instant) -> Result<Value, String> {
        let rows = self.catalog_rows(now);
        let matches: Vec<_> = rows
            .into_iter()
            .filter(|model| match selector {
                [plan] => {
                    model["plan"].as_str() == Some(plan) || model["model_id"].as_str() == Some(plan)
                }
                [model_id, variant] => {
                    model["model_id"].as_str() == Some(model_id)
                        && model["model_variant_id"].as_str() == Some(variant)
                }
                _ => false,
            })
            .collect();
        let mut row = match matches.as_slice() {
            [model] => model.clone(),
            [] => return Err("未找到登记模型，请使用 model list 查看计划名称。".into()),
            _ => return Err("该模型有多个变体，请使用 model manifest <模型ID> <变体ID>。".into()),
        };
        let entry = self
            .catalog_entry(
                row["model_id"].as_str().expect("catalog model ID"),
                row["model_variant_id"]
                    .as_str()
                    .expect("catalog variant ID"),
            )
            .expect("summary refers to registered model");
        let (source, origin) = if let Some(source) = &entry.source {
            (
                crate::manifest::redact_manifest(source),
                json!("registered"),
            )
        } else if let Some(source) = self.sources.get(self.configured_plan(&entry.plan)) {
            let recipe: Value = serde_json::from_str(&source.wire.recipe)
                .map_err(|_| "兼容下载来源无法解析，未返回清单。".to_owned())?;
            (crate::manifest::redact_manifest(&recipe), json!("legacy"))
        } else {
            (Value::Null, Value::Null)
        };
        row["source"] = source;
        row["manifest_origin"] = origin;
        Ok(json!({"schema_version":1,"models":[row]}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt};

    #[test]
    fn manual_catalog_preserves_imported_records_and_rejects_platform_mutation() {
        let mut scheduler = Scheduler::new([]);
        let model = release();
        scheduler.catalog_register(model.clone()).unwrap();
        let before = scheduler
            .catalog_export(std::slice::from_ref(&model.plan))
            .unwrap();
        assert_eq!(before, model);
        let mut delayed = model.clone();
        delayed.publication_revision = Some(99);
        delayed.enabled = false;
        assert!(scheduler
            .catalog_publish(delayed)
            .unwrap_err()
            .contains("手动登记"));
        assert_eq!(
            scheduler
                .catalog_export(std::slice::from_ref(&model.plan))
                .unwrap(),
            before
        );
        assert_eq!(
            scheduler.catalog_list(Instant::now())["model_registration"],
            "manual"
        );
        assert_eq!(
            scheduler.status(Instant::now())["model_registration"],
            "manual"
        );
        scheduler
            .catalog_set_enabled(std::slice::from_ref(&model.plan), false)
            .unwrap();
        assert!(
            !scheduler
                .catalog_export(std::slice::from_ref(&model.plan))
                .unwrap()
                .enabled
        );
        scheduler
            .catalog_set_enabled(
                &[model.model_id.clone(), model.model_variant_id.clone()],
                true,
            )
            .unwrap();
        assert_eq!(
            scheduler
                .catalog_export(std::slice::from_ref(&model.plan))
                .unwrap(),
            model
        );
        assert!(scheduler
            .catalog_set_enabled(&["missing".into()], true)
            .is_err());
    }

    #[test]
    fn manual_enable_does_not_bypass_manifest_validation() {
        let mut scheduler = Scheduler::new([]);
        let mut legacy = release();
        legacy.enabled = false;
        legacy.source = None;
        scheduler.catalog.models.push(legacy.clone());
        assert!(scheduler
            .catalog_set_enabled(&[legacy.plan.clone()], true)
            .is_err());
        assert!(!scheduler.catalog.models[0].enabled);
        // A previously saved entry still needs current source validation on enable.
        legacy.source = Some(serde_json::json!({"invalid":"not a source"}));
        scheduler.catalog.models[0] = legacy.clone();
        assert!(scheduler.catalog_set_enabled(&[legacy.plan], true).is_err());
        assert!(!scheduler.catalog.models[0].enabled);
    }

    fn release() -> PublishedModel {
        serde_json::from_value(json!({
            "model_id":"model_17", "model_variant_id":"variant_q8", "display_name":"Qwen3-1.7B",
            "plan":"Qwen3-1.7B-auto","os":"linux","architecture":"x86_64", "source":crate::queue::test_source("model_17", "variant_q8")
        }))
        .unwrap()
    }

    #[test]
    fn registration_is_durable_idempotent_and_independent_of_node_inventory() {
        let dir = std::env::temp_dir().join(format!("scheduler-catalog-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let load = || {
            Scheduler::new([])
                .with_operations(&dir, BTreeMap::new(), false)
                .unwrap()
        };
        let mut scheduler = load();
        assert!(!scheduler.catalog_active());
        let mut record = release();
        record.plan = "qwen17-auto".to_owned();
        scheduler.catalog_register(record).unwrap();
        let path = dir.join("published-models.json");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        scheduler.catalog_register(release()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), meta.ino());
        let mut restarted = load();
        assert!(restarted.catalog_active());
        let row = &restarted.status(Instant::now())["published_models"][0];
        assert_eq!(row["plan"], "Qwen3-1.7B-auto");
        assert_eq!(row["enabled"], true);
        assert_eq!(row["service_available"], false);
        assert_eq!(row["prepare_state"], "unavailable");
        restarted.catalog_disable("model_17", "variant_q8").unwrap();
        restarted.catalog_disable("model_17", "variant_q8").unwrap();
        assert!(
            !load()
                .catalog_entry("model_17", "variant_q8")
                .unwrap()
                .enabled
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn ambiguous_bindings_and_invalid_releases_cannot_replace_entries() {
        let mut scheduler = Scheduler::new([]);
        let a = release();
        scheduler.catalog_register(a.clone()).unwrap();
        for value in [
            PublishedModel {
                plan: "other-auto".into(),
                ..a.clone()
            },
            PublishedModel {
                model_variant_id: "other_variant".into(),
                ..a.clone()
            },
            PublishedModel {
                os: "windows".into(),
                ..a.clone()
            },
            PublishedModel {
                release_ref: Some("https://assets.invalid/download?key=foo".into()),
                ..a.clone()
            },
        ] {
            assert!(scheduler.catalog_register(value).is_err());
        }
        assert_eq!(scheduler.catalog.models, vec![a]);
    }

    #[test]
    fn corrupt_catalog_and_symlink_prevent_startup() {
        let dir = std::env::temp_dir().join(format!("scheduler-catalog-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("published-models.json");
        symlink("missing", &path).unwrap();
        assert!(Registry::open(&dir).is_err());
        fs::remove_file(&path).unwrap();
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(b"{}").unwrap();
        assert!(Registry::open(&dir).is_err());
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn private_details_redact_sources_without_changing_public_views_or_preparation() {
        let mut scheduler = Scheduler::new([]);
        let mut record = release();
        let source = record.source.as_mut().unwrap();
        source["model"]["url"] =
            json!("https://artifacts.invalid/m.gguf?download_token=private-model-ticket");
        source["runtime_files"]["llama-server"]["url"] =
            json!("https://artifacts.invalid/llama-server?signature=private-runtime-ticket");
        let original = record.source.clone().unwrap();
        scheduler.catalog_register(record).unwrap();

        let now = Instant::now();
        let detail = scheduler
            .catalog_show(&["Qwen3-1.7B-auto".into()], now)
            .unwrap();
        let row = &detail["models"][0];
        assert_eq!(row["manifest_origin"], "registered");
        assert_eq!(row["source"]["model"]["size_bytes"], 32);
        assert_eq!(row["source"]["model"]["sha256"], "a".repeat(64));
        assert_eq!(
            row["source"]["model"]["url"],
            "https://artifacts.invalid/m.gguf"
        );
        assert!(!detail.to_string().contains("private-"));
        assert_eq!(
            scheduler
                .catalog_entry("model_17", "variant_q8")
                .unwrap()
                .source,
            Some(original)
        );
        assert!(scheduler.sources["Qwen3-1.7B-auto"]
            .wire
            .recipe
            .contains("private-model-ticket"));
        for public in [scheduler.catalog_list(now), scheduler.status(now)] {
            assert!(!public.to_string().contains("private-"));
            assert!(!public.to_string().contains("artifacts.invalid"));
            assert!(!public.to_string().contains("\"source\""));
        }
    }

    #[test]
    fn details_use_legacy_source_when_present_and_explicit_null_when_absent() {
        let mut scheduler = Scheduler::new([]);
        let mut legacy = release();
        legacy.source = None;
        scheduler.catalog.models.push(legacy.clone());
        let now = Instant::now();
        let selector = ["model_17".into(), "variant_q8".into()];
        let missing = scheduler.catalog_show(&selector, now).unwrap();
        assert_eq!(missing["models"][0]["manifest_present"], false);
        assert!(missing["models"][0]["source"].is_null());
        assert!(missing["models"][0]["manifest_origin"].is_null());

        scheduler.sources.insert(
            legacy.plan,
            sources::ApprovedSource::parse(
                crate::queue::test_source("model_17", "variant_q8").to_string(),
            )
            .unwrap(),
        );
        let detail = scheduler.catalog_show(&selector, now).unwrap();
        assert_eq!(detail["models"][0]["manifest_present"], true);
        assert_eq!(detail["models"][0]["manifest_origin"], "legacy");
        assert_eq!(
            detail["models"][0]["source"]["plan"]["model_id"],
            "model_17"
        );
        assert!(scheduler.catalog.models[0].source.is_none());
    }

    #[test]
    fn details_require_variant_when_model_id_is_ambiguous() {
        let mut scheduler = Scheduler::new([]);
        scheduler.catalog_register(release()).unwrap();
        let mut second = release();
        second.model_variant_id = "variant_q4".into();
        second.plan = "Qwen3-1.7B-q4-auto".into();
        second.source = Some(crate::queue::test_source("model_17", "variant_q4"));
        scheduler.catalog_register(second).unwrap();
        let now = Instant::now();
        assert!(scheduler
            .catalog_show(&["model_17".into()], now)
            .unwrap_err()
            .contains("多个变体"));
        assert_eq!(
            scheduler
                .catalog_show(&["model_17".into(), "variant_q4".into()], now)
                .unwrap()["models"][0]["plan"],
            "Qwen3-1.7B-q4-auto"
        );
        assert!(scheduler
            .catalog_show(&["missing-auto".into()], now)
            .unwrap_err()
            .contains("未找到"));
        assert!(scheduler.catalog_show(&[], now).is_err());
        assert!(scheduler
            .catalog_show(
                &["model_17".into(), "variant_q8".into(), "extra".into()],
                now
            )
            .is_err());
    }

    #[test]
    fn platform_publications_persist_revisions_and_reject_delayed_or_conflicting_delivery() {
        let dir = std::env::temp_dir().join(format!("scheduler-publication-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let load = || {
            Scheduler::new([])
                .with_registration_mode(RegistrationMode::Platform)
                .with_operations(&dir, BTreeMap::new(), false)
                .unwrap()
        };
        let mut scheduler = load();
        let mut publication = release();
        assert!(scheduler.catalog_publish(publication.clone()).is_err());
        publication.publication_revision = Some(0);
        assert!(scheduler.catalog_publish(publication.clone()).is_err());
        publication.publication_revision = Some(1);
        publication.plan = "qwen17-auto".into();
        scheduler.catalog_publish(publication.clone()).unwrap();
        let catalog = dir.join("published-models.json");
        let inode = fs::metadata(&catalog).unwrap().ino();
        scheduler.catalog_publish(publication.clone()).unwrap();
        assert_eq!(fs::metadata(&catalog).unwrap().ino(), inode);

        let mut restarted = load();
        let original = restarted.catalog_entry("model_17", "variant_q8").unwrap();
        assert_eq!(original.publication_revision, Some(1));
        assert_eq!(original.plan, "Qwen3-1.7B-auto");
        let mut conflict = publication.clone();
        conflict.display_name = "Different model name".into();
        assert!(restarted.catalog_publish(conflict).is_err());
        let mut disabled = publication.clone();
        disabled.enabled = false;
        disabled.source = None;
        disabled.publication_revision = Some(2);
        restarted.catalog_publish(disabled.clone()).unwrap();
        restarted.catalog_publish(disabled).unwrap();
        assert!(restarted.catalog_publish(publication).is_err());
        let current = restarted.catalog_entry("model_17", "variant_q8").unwrap();
        assert!(!current.enabled);
        assert!(current.source.is_some());
        assert_eq!(current.publication_revision, Some(2));
        assert_eq!(
            load()
                .catalog_entry("model_17", "variant_q8")
                .unwrap()
                .publication_revision,
            Some(2)
        );
        fs::remove_file(catalog).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn platform_publication_fills_legacy_manifest_and_local_updates_preserve_revision() {
        let mut scheduler = Scheduler::new([]).with_registration_mode(RegistrationMode::Platform);
        let mut publication = release();
        publication.model_id = "model_06".into();
        publication.plan = "Qwen3-0.6B-auto".into();
        publication.display_name = "Qwen3-0.6B".into();
        publication.source = Some(crate::queue::test_source("model_06", "variant_q8"));
        publication.publication_revision = Some(7);
        let mut legacy = publication.clone();
        legacy.source = None;
        legacy.publication_revision = None;
        scheduler.catalog.models.push(legacy.clone());
        let mut missing_source = publication.clone();
        missing_source.source = None;
        assert!(scheduler.catalog_publish(missing_source).is_err());
        assert!(scheduler.catalog.models[0].source.is_none());
        scheduler.catalog_publish(publication).unwrap();
        let now = Instant::now();
        let detail = scheduler
            .catalog_show(&["Qwen3-0.6B-auto".into()], now)
            .unwrap();
        assert_eq!(detail["models"][0]["manifest_present"], true);
        assert_eq!(
            detail["models"][0]["source"]["plan"]["model_id"],
            "model_06"
        );

        legacy.enabled = false;
        scheduler.catalog_register(legacy).unwrap();
        let record = scheduler.catalog_entry("model_06", "variant_q8").unwrap();
        assert_eq!(record.publication_revision, Some(7));
        assert!(record.source.is_some());
        assert!(!record.enabled);
    }

    #[test]
    fn platform_variant_updates_require_a_new_plan_and_preserve_existing_cache_bindings() {
        let dir = std::env::temp_dir().join(format!("scheduler-rollover-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let load = || {
            Scheduler::new([])
                .with_registration_mode(RegistrationMode::Platform)
                .with_operations(&dir, BTreeMap::new(), false)
                .unwrap()
        };
        let mut scheduler = load();
        let mut old = release();
        old.publication_revision = Some(10);
        scheduler.catalog_publish(old.clone()).unwrap();
        let catalog = dir.join("published-models.json");
        let original_bytes = fs::read(&catalog).unwrap();
        let original_recipe = scheduler.sources[&old.plan].wire.recipe.clone();

        let mut next = old.clone();
        next.model_variant_id = "variant_next".into();
        next.source = Some(crate::queue::test_source("model_17", "variant_next"));
        next.publication_revision = Some(11);
        assert!(scheduler.catalog_register(next.clone()).is_err());
        let mut same_revision = next.clone();
        same_revision.publication_revision = Some(10);
        assert!(scheduler.catalog_publish(same_revision).is_err());
        let mut stale = next.clone();
        stale.publication_revision = Some(9);
        assert!(scheduler.catalog_publish(stale).is_err());
        let mut invalid = next.clone();
        invalid.plan = "Qwen3-1.7B-v2-auto".into();
        invalid.source.as_mut().unwrap()["model"]["sha256"] = json!("invalid");
        assert!(scheduler.catalog_publish(invalid).is_err());
        let mut other_model = next.clone();
        other_model.model_id = "different_model".into();
        other_model.source = Some(crate::queue::test_source("different_model", "variant_next"));
        assert!(scheduler.catalog_publish(other_model).is_err());
        assert_eq!(fs::read(&catalog).unwrap(), original_bytes);
        assert_eq!(scheduler.catalog.models, vec![old.clone()]);
        assert_eq!(scheduler.sources[&old.plan].wire.recipe, original_recipe);

        assert!(scheduler
            .catalog_publish(next.clone())
            .unwrap_err()
            .contains("独立的版本计划名"));
        assert_eq!(fs::read(&catalog).unwrap(), original_bytes);
        next.plan = "Qwen3-1.7B-v2-auto".into();
        scheduler.catalog_publish(next.clone()).unwrap();
        let mut expected = vec![old.clone(), next.clone()];
        expected.sort_by(|a, b| a.key().cmp(&b.key()));
        assert_eq!(scheduler.catalog.models, expected);
        assert_eq!(load().catalog.models, expected);
        assert_eq!(scheduler.sources[&old.plan].wire.recipe, original_recipe);
        assert_eq!(scheduler.sources[&old.plan].variant, "variant_q8");
        assert_eq!(scheduler.sources[&next.plan].variant, "variant_next");
        let updated_bytes = fs::read(&catalog).unwrap();
        let mut delayed = old;
        delayed.publication_revision = Some(9);
        assert!(scheduler.catalog_publish(delayed).is_err());
        assert_eq!(fs::read(&catalog).unwrap(), updated_bytes);
        let inode = fs::metadata(&catalog).unwrap().ino();
        scheduler.catalog_publish(next.clone()).unwrap();
        assert_eq!(fs::metadata(&catalog).unwrap().ino(), inode);

        let mut mutation = next;
        mutation.publication_revision = Some(12);
        mutation.source.as_mut().unwrap()["plan"]["context_tokens"] = json!(1024);
        assert!(scheduler.catalog_publish(mutation).is_err());
        assert_eq!(fs::read(&catalog).unwrap(), updated_bytes);
        fs::remove_file(catalog).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn first_formal_publication_cannot_rebind_an_unversioned_legacy_variant() {
        let mut scheduler = Scheduler::new([]).with_registration_mode(RegistrationMode::Platform);
        scheduler.catalog_register(release()).unwrap();
        let mut publication = release();
        publication.model_variant_id = "formal_variant".into();
        publication.publication_revision = Some(1);
        publication.source = Some(crate::queue::test_source("model_17", "formal_variant"));
        assert!(scheduler.catalog_publish(publication).is_err());
        assert_eq!(scheduler.catalog.models, vec![release()]);
        assert_eq!(scheduler.sources["Qwen3-1.7B-auto"].variant, "variant_q8");
    }
}
