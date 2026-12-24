use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use platform_node_link::{PrepareSource, MAX_PREPARE_RECIPE_BYTES};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{local_model, private_fs, pull};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanBinding {
    model_id: String,
    variant_id: String,
}

// Upgrading a worker must not implicitly authorize remote runtime downloads.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    #[serde(default)]
    pub(super) accept_published_models: bool,
    #[serde(default)]
    plans: BTreeMap<String, PlanBinding>,
    #[serde(default)]
    allowed_origins: Vec<String>,
    #[serde(default)]
    mtls_origins: Vec<String>,
}

impl Policy {
    pub(super) fn validate(&self) -> Result<(), String> {
        if self.plans.len() > 256
            || self.plans.iter().any(|(plan, binding)| {
                plan.starts_with('-')
                    || !local_model::valid_component(plan)
                    || !local_model::valid_component(&binding.model_id)
                    || !local_model::valid_component(&binding.variant_id)
            })
        {
            return Err("远程制品接收计划名称、模型绑定或数量无效。".into());
        }
        let origins = self.allowed_origins.iter().chain(&self.mtls_origins);
        if self.allowed_origins.len() + self.mtls_origins.len() > 64
            || origins.clone().any(|raw| {
                reqwest::Url::parse(raw).map_or(true, |url| {
                    url.scheme() != "https" || url.origin().ascii_serialization() != *raw
                })
            })
            || (!self.plans.is_empty() && origins.count() == 0)
        {
            return Err("远程制品来源须明确配置为不含路径、查询或凭据的 HTTPS 源站。".into());
        }
        Ok(())
    }

    pub(super) fn plans(&self) -> impl Iterator<Item = &String> {
        self.plans.keys()
    }

    pub(super) fn admits(&self, plan: &str) -> bool {
        self.accept_published_models || self.plans.contains_key(plan)
    }

    pub(super) fn receive(
        &self,
        data_dir: &Path,
        plan: &str,
        source: &PrepareSource,
    ) -> Result<(), String> {
        if plan.starts_with('-') || !local_model::valid_component(plan) {
            return Err("模型计划名无效。".into());
        }
        let binding = self.plans.get(plan);
        if !self.accept_published_models && binding.is_none() {
            return Err("节点未授权接收该计划。".into());
        }
        let bytes = source.recipe.as_bytes();
        if bytes.is_empty()
            || bytes.len() > MAX_PREPARE_RECIPE_BYTES
            || source.sha256.len() != 64
            || format!("{:x}", Sha256::digest(bytes)) != source.sha256
        {
            return Err("远程制品清单长度或摘要无效。".into());
        }
        let (model, variant, _streaming) = if self.accept_published_models {
            pull::validate_published_source(bytes)?
        } else {
            pull::validate_source(bytes, &self.allowed_origins, &self.mtls_origins)?
        };
        if binding.is_some_and(|binding| model != binding.model_id || variant != binding.variant_id)
        {
            return Err("远程制品清单与节点授权的模型版本不符。".into());
        }
        private_fs::check_directory(data_dir)?;
        let directory = data_dir.join("received-model-sources");
        private_fs::ensure_directory(&directory)?;
        let target = directory.join(format!("{plan}.json"));
        let current = read_recipe(&target)?;
        if current.as_deref() == Some(bytes) {
            return Ok(());
        }
        // The child reads the recipe under this same lock. URL renewal cannot
        // race an active installer or change an already-pinned release.
        let renewal = if current.is_some() {
            let lock = private_fs::lock(&data_dir.join("run/model-pull.lock"), false)?;
            let current = read_recipe(&target)?.ok_or("待续签的本机清单已移除。")?;
            if pinned_content(&current)? != pinned_content(bytes)? {
                return Err("同名远程清单的发布内容与本机记录冲突。".into());
            }
            Some(lock)
        } else {
            None
        };
        if renewal.is_none()
            && fs::read_dir(&directory)
                .map_err(|error| error.to_string())?
                .take(256)
                .count()
                >= 256
        {
            return Err("远程制品清单目录已达到 256 项限制。".into());
        }
        let temporary = directory.join(format!(".receive-{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|error| format!("创建远程清单暂存文件失败（{error}）"))?;
        let result = (|| {
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|error| error.to_string())?;
            if renewal.is_some() {
                fs::rename(&temporary, &target)
                    .and_then(|()| File::open(&directory)?.sync_all())
                    .map_err(|error| error.to_string())
            } else {
                pull::publish_new_file(&temporary, &target)
            }
        })();
        let _ = fs::remove_file(&temporary);
        result
    }
}

fn read_recipe(target: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    let mut current = Vec::new();
    private_fs::open_file(target, false)?
        .take((MAX_PREPARE_RECIPE_BYTES + 1) as u64)
        .read_to_end(&mut current)
        .map_err(|error| error.to_string())?;
    if current.len() > MAX_PREPARE_RECIPE_BYTES {
        return Err("已接收的清单超过长度限制。".into());
    }
    Ok(Some(current))
}

fn pinned_content(bytes: &[u8]) -> Result<serde_json::Value, String> {
    let mut recipe: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| "制品清单 JSON 无效。")?;
    if let Some(model) = recipe.get_mut("model").and_then(|v| v.as_object_mut()) {
        model.remove("url");
    }
    for group in ["runtime_files", "archives"] {
        if let Some(entries) = recipe.get_mut(group).and_then(|v| v.as_object_mut()) {
            for entry in entries.values_mut().filter_map(|v| v.as_object_mut()) {
                entry.remove("url");
            }
        }
    }
    Ok(recipe)
}

#[cfg(test)]
mod tests;
