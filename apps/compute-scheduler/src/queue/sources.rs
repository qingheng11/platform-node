use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use hyper::Uri;
use platform_node_link::{web, PrepareSource, FRAME_LIMIT, MAX_PREPARE_RECIPE_BYTES};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::valid_name;
use crate::ticket::RuntimeBinding;

pub(super) struct ApprovedSource {
    pub(super) wire: PrepareSource,
    pub(super) model: String,
    pub(super) variant: String,
    pub(super) streaming: bool,
    pub(super) capabilities: web::ModelCapabilities,
    pub(super) runtime_ticket: Option<RuntimeBinding>,
}

// Read only files named by the operator's configured node routes, once at startup.
// Missing or invalid files disable central pulls for that plan only.
pub(super) fn load<'a>(
    state: &Path,
    plans: impl Iterator<Item = &'a String>,
    ticketing: bool,
) -> HashMap<String, ApprovedSource> {
    let dir = state.join("model-sources");
    let mut result = HashMap::new();
    let uid = unsafe { libc::geteuid() };
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0 => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return result,
        _ => {
            eprintln!("调度制品来源目录不可用，已跳过中央制品来源。");
            return result;
        }
    }
    let plans: BTreeSet<_> = plans.filter(|name| valid_name(name)).collect();
    for plan in plans {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(dir.join(format!("{plan}.json")))
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                eprintln!("计划 {plan} 的中央制品来源不可读取。");
                continue;
            }
        };
        let source = (|| {
            let m = file.metadata().ok()?;
            if !m.is_file()
                || m.uid() != uid
                || m.mode() & 0o077 != 0
                || m.nlink() != 1
                || m.len() > MAX_PREPARE_RECIPE_BYTES as u64
            {
                return None;
            }
            let mut text = String::new();
            file.take(MAX_PREPARE_RECIPE_BYTES as u64 + 1)
                .read_to_string(&mut text)
                .ok()?;
            ApprovedSource::parse(text)
        })();
        if let Some(source) = source {
            if source.runtime_ticket.is_some() && !ticketing {
                eprintln!("计划 {plan} 需要配置运行环境票据服务。");
                continue;
            }
            result.insert(plan.clone(), source);
        } else {
            eprintln!("计划 {plan} 的中央制品来源权限、大小或发布内容无效。");
        }
    }
    result
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    schema_version: u32,
    plan: Value,
    model: Asset,
    runtime_files: BTreeMap<String, Asset>,
    #[serde(default)]
    archives: BTreeMap<String, Asset>,
    mtls_origin: Option<String>,
    runtime_ticket: Option<ApprovedRuntimeTicket>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovedRuntimeTicket {
    artifact_id: Uuid,
    origin: String,
    environment_version_id: String,
    target_key: String,
    filename: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    sha256: String,
    size_bytes: u64,
    url: Option<String>,
    archive: Option<String>,
    member: Option<String>,
    format: Option<String>,
}

fn https(raw: &str) -> Option<Uri> {
    let uri: Uri = raw.parse().ok()?;
    let authority = uri.authority()?;
    let path = uri.path().to_ascii_lowercase();
    (raw.len() <= 4096
        && raw.starts_with("https://")
        && !raw.contains(['#', '\\'])
        && !authority.host().is_empty()
        && !authority.as_str().contains('@')
        && !path.split('/').any(|part| matches!(part, "." | ".."))
        && !["%2f", "%5c", "%2e", "%25", "%00"]
            .iter()
            .any(|e| path.contains(e)))
    .then_some(uri)
}

impl Asset {
    fn pin(&self, expected: &str) -> bool {
        (1..=1 << 40).contains(&self.size_bytes)
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && self.sha256.eq_ignore_ascii_case(expected)
    }

    fn direct(&self, origin: Option<&Uri>) -> bool {
        self.archive.is_none()
            && self.member.is_none()
            && self.url.as_deref().and_then(https).is_some_and(|u| {
                origin.is_none_or(|o| {
                    o.host()
                        .zip(u.host())
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
                        && o.port_u16().unwrap_or(443) == u.port_u16().unwrap_or(443)
                })
            })
    }
}

fn valid_plan(plan: &Value) -> bool {
    const FIELDS: &[&str] = &[
        "schema_version",
        "model_id",
        "variant_id",
        "runtime_id",
        "model_file",
        "model_sha256",
        "runtime_files",
        "context_tokens",
        "parallel_slots",
        "idle_unload_seconds",
        "output_tokens",
        "gpu_layers",
        "cpu_threads",
        "vram_mib",
        "memory_mib",
        "resource_mode",
        "max_gpus",
        "gpu_uuid",
        "online_experience",
    ];
    let Some(fields) = plan.as_object() else {
        return false;
    };
    if fields.keys().any(|field| !FIELDS.contains(&field.as_str())) {
        return false;
    }
    let number = |key: &str, default: u64| fields.get(key).map_or(Some(default), Value::as_u64);
    let manual = match fields.get("resource_mode") {
        None => true,
        Some(Value::String(mode)) if mode == "manual" => true,
        Some(Value::String(mode)) if mode == "auto" => false,
        _ => return false,
    };
    let Some(output) = number("output_tokens", 64) else {
        return false;
    };
    let Some(context) = number("context_tokens", 0) else {
        return false;
    };
    let Some(slots) = number("parallel_slots", 1) else {
        return false;
    };
    let Some(max_gpus) = number("max_gpus", 8) else {
        return false;
    };
    let Some(vram) = number("vram_mib", 0) else {
        return false;
    };
    let Some(memory) = number("memory_mib", 0) else {
        return false;
    };
    let idle = fields
        .get("idle_unload_seconds")
        .is_none_or(|value| value.is_null() || value.as_u64() == Some(600));
    let gpu_uuid = fields
        .get("gpu_uuid")
        .is_none_or(|value| value.is_null() || value.is_string());
    matches!(slots, 1 | 4)
        && (1..=2048).contains(&output)
        && output < context
        && (1..=8).contains(&max_gpus)
        && vram <= u64::from(u32::MAX)
        && memory <= u64::from(u32::MAX)
        && (!manual || (vram > 0 && memory > 0))
        && idle
        && gpu_uuid
}

impl ApprovedSource {
    pub(super) fn parse(recipe_text: String) -> Option<Self> {
        if recipe_text.len() > MAX_PREPARE_RECIPE_BYTES {
            return None;
        }
        let r: Recipe = serde_json::from_str(&recipe_text).ok()?;
        let plan = &r.plan;
        let model = plan["model_id"].as_str()?;
        let variant = plan["variant_id"].as_str()?;
        let pins = plan["runtime_files"].as_object()?;
        let model_sha = plan["model_sha256"].as_str()?;
        let gguf = plan["model_file"].as_str()?;
        if !valid_plan(plan)
            || r.schema_version != 1
            || plan["schema_version"] != 1
            || !valid_name(model)
            || !valid_name(variant)
            || !valid_name(gguf)
            || !gguf.ends_with(".gguf")
            || !valid_name(plan["runtime_id"].as_str()?)
            || !(512..=32768).contains(&plan["context_tokens"].as_u64()?)
            || !(1..=128).contains(&plan["cpu_threads"].as_u64()?)
            || !(1..=999).contains(&plan["gpu_layers"].as_u64()?)
            || !r.model.pin(model_sha)
            || r.model.format.is_some()
            || pins.len() > 128
            || pins.len() != r.runtime_files.len()
            || !pins.contains_key("llama-server")
            || r.archives.len() > 16
            || (plan["resource_mode"] == "auto" && !pins.contains_key("llama-fit-params"))
        {
            return None;
        }
        let origin = match r.mtls_origin.as_deref() {
            Some(raw) => Some(https(raw).filter(|url| url.path() == "/" && url.query().is_none())?),
            None => None,
        };
        if !r.model.direct(origin.as_ref()) {
            return None;
        }
        let runtime_ticket = if let Some(ticket) = &r.runtime_ticket {
            let runtime = r.archives.get("runtime")?;
            let storage = https(&ticket.origin)?;
            if origin.is_some()
                || ticket.artifact_id.is_nil()
                || storage.path() != "/"
                || storage.query().is_some()
                || ticket.origin != format!("https://{}", storage.authority()?)
                || !valid_name(&ticket.environment_version_id)
                || ticket.target_key != "ubuntu|x86_64|cuda|nvidia"
                || ticket
                    .filename
                    .as_ref()
                    .is_some_and(|name| !valid_name(name))
                || plan["online_experience"]["environment_version_id"]
                    .as_str()
                    .is_some_and(|version| version != ticket.environment_version_id)
                || runtime.url.is_some()
                || runtime.archive.is_some()
                || runtime.member.is_some()
                || runtime.format.as_deref() != Some("zip")
            {
                return None;
            }
            Some(RuntimeBinding {
                model_id: model.into(),
                model_variant_id: variant.into(),
                environment_version_id: ticket.environment_version_id.clone(),
                target_key: ticket.target_key.clone(),
                artifact_id: ticket.artifact_id,
                sha256: runtime.sha256.clone(),
                size_bytes: runtime.size_bytes,
                storage_origin: ticket.origin.clone(),
                filename: ticket.filename.clone(),
            })
        } else {
            None
        };
        let mut total = r.model.size_bytes;
        let mut members = BTreeSet::new();
        let mut used = BTreeSet::new();
        for (name, archive) in &r.archives {
            let awaiting_ticket = name == "runtime" && runtime_ticket.is_some();
            if !valid_name(name)
                || !archive.pin(&archive.sha256)
                || (!awaiting_ticket && !archive.direct(origin.as_ref()))
                || !matches!(archive.format.as_deref(), None | Some("zip" | "tar.gz"))
            {
                return None;
            }
            total += archive.size_bytes;
        }
        for (name, asset) in &r.runtime_files {
            if !valid_name(name) || asset.format.is_some() || !asset.pin(pins.get(name)?.as_str()?)
            {
                return None;
            }
            if let (Some(archive), Some(member), None) = (&asset.archive, &asset.member, &asset.url)
            {
                if !r.archives.contains_key(archive)
                    || member.len() > 512
                    || !member.split('/').all(valid_name)
                    || !members.insert((archive, member))
                {
                    return None;
                }
                used.insert(archive);
            } else if !asset.direct(origin.as_ref()) {
                return None;
            }
            total += asset.size_bytes;
        }
        if total > 1 << 40 || used.len() != r.archives.len() {
            return None;
        }

        let capabilities = match plan.get("online_experience") {
            Some(profile) if !profile.is_null() => {
                let profile: web::OnlineExperience =
                    serde_json::from_value(profile.clone()).ok()?;
                profile.validate().ok()?;
                profile.capabilities()
            }
            _ => web::ModelCapabilities::default(),
        };
        let streaming = capabilities.streaming;
        let recipe_text = if runtime_ticket.is_some() {
            let mut wire: Value = serde_json::from_str(&recipe_text).ok()?;
            let object = wire.as_object_mut()?;
            object.remove("runtime_ticket");
            object.insert("ticketed_archive".into(), Value::String("runtime".into()));
            serde_json::to_string(&wire).ok()?
        } else {
            recipe_text
        };
        let wire = make_wire(recipe_text)?;
        Some(Self {
            wire,
            model: model.into(),
            variant: variant.into(),
            streaming,
            capabilities,
            runtime_ticket,
        })
    }

    pub(super) fn with_ticket(&self, download_url: String) -> Option<PrepareSource> {
        let binding = self.runtime_ticket.as_ref()?;
        let origin = https(&binding.storage_origin)?;
        let url = https(&download_url)?;
        if url.authority()? != origin.authority()? {
            return None;
        }
        let mut recipe: Value = serde_json::from_str(&self.wire.recipe).ok()?;
        recipe["archives"]["runtime"]
            .as_object_mut()?
            .insert("url".into(), Value::String(download_url));
        make_wire(serde_json::to_string(&recipe).ok()?)
    }
}

fn make_wire(recipe: String) -> Option<PrepareSource> {
    if recipe.len() > MAX_PREPARE_RECIPE_BYTES {
        return None;
    }
    let wire = PrepareSource {
        sha256: format!("{:x}", Sha256::digest(recipe.as_bytes())),
        recipe,
    };
    // Allow for JSON string escaping and the bounded assignment payload.
    (serde_json::to_vec(&wire).ok()?.len() <= FRAME_LIMIT / 2).then_some(wire)
}
