//! Disk-only preparation from a private operator-installed recipe. A pull never
//! samples hardware or starts a runner. Archive extraction uses an isolated local reader.
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use reqwest::{Certificate, Client, Identity, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
mod archive;

use crate::{
    local_model::{self, ModelSpec},
    private_fs,
    resource_plan::ResourceMode,
    state::Paths,
};

const MAX_RECIPE: u64 = 256 * 1024;
const MAX_PLANS: usize = 256;
const MAX_BYTES: u64 = 1 << 40;
const DISK_RESERVE: u64 = 32 << 20;
const MODELSCOPE_MAX_REDIRECTS: usize = 3;
const MODELSCOPE_USER_AGENT: &str = concat!("PlatformNode/", env!("CARGO_PKG_VERSION"));

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    size_bytes: u64,
    sha256: String,
    url: Option<String>,
    archive: Option<String>,
    member: Option<String>,
    format: Option<ArchiveFormat>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Default)]
enum ArchiveFormat {
    #[default]
    #[serde(rename = "zip")]
    Zip,
    #[serde(rename = "tar.gz")]
    TarGz,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    schema_version: u32,
    plan: ModelSpec,
    model: Source,
    runtime_files: BTreeMap<String, Source>,
    mtls_origin: Option<String>,
    #[serde(default)]
    archives: BTreeMap<String, Source>,
    ticketed_archive: Option<String>,
}

#[derive(Debug)]
pub(super) enum InstallError {
    Error(String),
    Http(reqwest::StatusCode),
    RuntimeTicketRequired,
}

impl From<String> for InstallError {
    fn from(message: String) -> Self {
        Self::Error(message)
    }
}

impl From<&str> for InstallError {
    fn from(message: &str) -> Self {
        Self::Error(message.to_owned())
    }
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error(message) => f.write_str(message),
            Self::Http(status) => write!(f, "制品来源响应不符（HTTP {}）。", status.as_u16()),
            Self::RuntimeTicketRequired => f.write_str("运行环境需要新的下载票据。"),
        }
    }
}

#[derive(Serialize)]
pub(super) struct Report {
    pub plan: String,
    status: &'static str,
    pub downloaded_bytes: u64,
    pub reused_bytes: u64,
}

fn io_error(error: io::Error) -> String {
    format!("节点制品文件操作失败：{error}")
}

fn https_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "制品 HTTPS 地址格式无效。")?;
    let location = raw.split(['?', '#']).next().unwrap_or_default();
    let path = location
        .split_once("://")
        .and_then(|(_, tail)| tail.split_once('/'))
        .map_or("", |(_, path)| path);
    let lower_path = path.to_ascii_lowercase();
    if raw.len() > 4096
        || raw.chars().any(char::is_control)
        || raw.trim() != raw
        || !raw.starts_with("https://")
        || location.contains('\\')
        || location
            .trim_start_matches("https://")
            .split('/')
            .next()
            .is_some_and(|part| part.is_empty() || part.contains('@'))
        || path.split('/').any(|part| part == "." || part == "..")
        || ["%2f", "%5c", "%2e", "%25", "%00"]
            .iter()
            .any(|escape| lower_path.contains(escape))
        || url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("制品来源必须为 HTTPS 地址。".into());
    }
    Ok(url)
}

impl Source {
    fn check_pin(&self, expected: &str) -> Result<(), String> {
        if self.size_bytes == 0
            || self.size_bytes > MAX_BYTES
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || !self.sha256.eq_ignore_ascii_case(expected)
        {
            return Err("制品的大小、摘要或 mTLS 来源与计划不一致。".into());
        }
        Ok(())
    }

    fn direct_url(&self) -> Result<&str, String> {
        self.url
            .as_deref()
            .ok_or_else(|| "制品来源缺少 HTTPS 地址。".into())
    }

    fn check_direct(&self, mtls: Option<&Url>) -> Result<(), String> {
        let url = https_url(self.direct_url()?)?;
        if self.archive.is_some()
            || self.member.is_some()
            || mtls.is_some_and(|origin| origin.origin() != url.origin())
        {
            return Err("制品直接来源或 mTLS 源站不符。".into());
        }
        Ok(())
    }
}

fn recipe(paths: &Paths, plan: &str, received: bool) -> Result<Recipe, String> {
    if !local_model::valid_component(plan) {
        return Err("模型计划名无效。".into());
    }
    let path = paths
        .state
        .join(if received {
            "received-model-sources"
        } else {
            "model-sources"
        })
        .join(format!("{plan}.json"));
    let recipe = private_fs::read_json_bounded::<Recipe>(&path, MAX_RECIPE)?
        .ok_or("节点没有该计划的制品来源。")?;
    if !received && recipe.ticketed_archive.is_some() {
        return Err("票据环境配置仅用于调度器下发。".into());
    }
    validate_recipe(&recipe)?;
    Ok(recipe)
}

fn validate_recipe(recipe: &Recipe) -> Result<(), String> {
    recipe.plan.validate_template()?;
    let plan_bytes = serde_json::to_vec(&recipe.plan).map_err(|_| "模型计划序列化失败。")?;
    if plan_bytes.len() as u64 > private_fs::STATE_JSON_LIMIT {
        return Err("计划超过本机读取大小限制。".into());
    }
    if recipe.schema_version != 1
        || recipe
            .plan
            .runtime_files
            .keys()
            .ne(recipe.runtime_files.keys())
        || (recipe.plan.resource_mode == ResourceMode::Auto
            && !recipe.runtime_files.contains_key("llama-fit-params"))
    {
        return Err("制品来源版本或运行环境清单无效。".into());
    }
    let origin = recipe.mtls_origin.as_deref().map(https_url).transpose()?;
    if let Some(archive) = recipe.ticketed_archive.as_deref() {
        if archive != "runtime"
            || origin.is_some()
            || !recipe.archives.get(archive).is_some_and(|entry| {
                matches!(entry.format, Some(ArchiveFormat::Zip))
                    && entry.archive.is_none()
                    && entry.member.is_none()
            })
        {
            return Err("票据环境包的标识或发布配置无效。".into());
        }
    }
    if origin
        .as_ref()
        .is_some_and(|url| url.path() != "/" || url.query().is_some())
    {
        return Err("mTLS 来源只接受独立的 HTTPS 源站。".into());
    }
    recipe.model.check_pin(&recipe.plan.model_sha256)?;
    recipe.model.check_direct(origin.as_ref())?;
    if recipe.model.format.is_some() || recipe.archives.len() > 16 {
        return Err("模型必须是普通 GGUF 文件且制品包不能超过 16 个。".into());
    }
    let mut total = recipe.model.size_bytes;
    let mut members = BTreeSet::new();
    let mut used_archives = BTreeSet::new();
    for (name, source) in &recipe.archives {
        if !local_model::valid_component(name) {
            return Err("制品包标识无效。".into());
        }
        source.check_pin(&source.sha256)?;
        if recipe.ticketed_archive.as_ref() != Some(name) || source.url.is_some() {
            source.check_direct(origin.as_ref())?;
        }
        total += source.size_bytes;
    }
    for (name, source) in &recipe.runtime_files {
        if !local_model::valid_component(name) {
            return Err("环境文件名无效。".into());
        }
        if source.format.is_some() {
            return Err("运行文件不能指定制品包格式。".into());
        }
        source.check_pin(&recipe.plan.runtime_files[name])?;
        if let (Some(archive), Some(member), None) = (&source.archive, &source.member, &source.url)
        {
            if !recipe.archives.contains_key(archive)
                || member.len() > 512
                || !member.split('/').all(local_model::valid_component)
                || !members.insert((archive, member))
            {
                return Err("归档成员的包、路径或映射无效。".into());
            }
            used_archives.insert(archive);
        } else {
            source.check_direct(origin.as_ref())?;
        }
        total += source.size_bytes;
    }
    if total > MAX_BYTES || used_archives.len() != recipe.archives.len() {
        return Err("制品总大小超过限制。".into());
    }
    Ok(())
}

pub(super) fn validate_source(
    raw: &[u8],
    allowed_origins: &[String],
    mtls_origins: &[String],
) -> Result<(String, String, bool), String> {
    if raw.len() as u64 > MAX_RECIPE {
        return Err("下发的制品来源超过大小限制。".into());
    }
    let recipe: Recipe = serde_json::from_slice(raw).map_err(|_| "下发的制品来源格式无效。")?;
    validate_recipe(&recipe)?;
    let accepted = if recipe.mtls_origin.is_some() {
        mtls_origins
    } else {
        allowed_origins
    };
    let origins: BTreeSet<_> = accepted
        .iter()
        .map(|value| {
            let url = https_url(value)?;
            if url.path() != "/" || url.query().is_some() {
                return Err("制品信任源站配置无效。".to_owned());
            }
            Ok(url.origin().ascii_serialization())
        })
        .collect::<Result<_, _>>()?;
    for source in std::iter::once(&recipe.model)
        .chain(recipe.archives.values())
        .chain(recipe.runtime_files.values())
    {
        if let Some(raw) = &source.url {
            if !origins.contains(&https_url(raw)?.origin().ascii_serialization()) {
                return Err("下发的制品源站未获本机授权。".into());
            }
        }
    }
    let streaming = recipe.plan.supports_web_streaming();
    Ok((recipe.plan.model_id, recipe.plan.variant_id, streaming))
}

/// A recipe delivered by the configured authenticated scheduler carries its sources.
pub(super) fn validate_published_source(raw: &[u8]) -> Result<(String, String, bool), String> {
    if raw.len() as u64 > MAX_RECIPE {
        return Err("下发的制品来源超过大小限制。".into());
    }
    let recipe: Recipe = serde_json::from_slice(raw).map_err(|_| "下发的制品来源格式无效。")?;
    validate_recipe(&recipe)?;
    Ok((
        recipe.plan.model_id.clone(),
        recipe.plan.variant_id.clone(),
        recipe.plan.supports_web_streaming(),
    ))
}

pub(super) fn has_runtime_ticket(raw: &str) -> bool {
    raw.len() as u64 <= MAX_RECIPE
        && serde_json::from_str::<Recipe>(raw).is_ok_and(|recipe| {
            recipe.ticketed_archive.as_deref() == Some("runtime")
                && recipe
                    .archives
                    .get("runtime")
                    .is_some_and(|source| source.url.is_some())
        })
}

fn plan_names(dir: &Path) -> Result<Vec<String>, String> {
    if fs::symlink_metadata(dir).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return Ok(Vec::new());
    }
    private_fs::check_directory(dir)?;
    let mut plans = Vec::new();
    for entry in fs::read_dir(dir).map_err(io_error)? {
        let name = entry.map_err(io_error)?.file_name();
        if let Some(plan) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".json"))
            .filter(|plan| local_model::valid_component(plan))
        {
            plans.push(plan.to_owned());
            if plans.len() > MAX_PLANS {
                return Err("节点计划数量超过 256。".into());
            }
        }
    }
    Ok(plans)
}

pub(super) fn available_plans(paths: &Paths) -> Result<BTreeMap<String, bool>, String> {
    let mut available = BTreeMap::new();
    for plan in plan_names(&paths.state.join("model-sources"))? {
        if let Ok(recipe) = recipe(paths, &plan, false) {
            available.insert(plan, recipe.plan.supports_web_streaming());
        }
    }
    Ok(available)
}

fn check_collisions(paths: &Paths, name: &str, spec: &ModelSpec) -> Result<bool, String> {
    let names = plan_names(&paths.state.join("model-plans"))?;
    let mut published = false;
    for existing in &names {
        let other = local_model::local_plan(paths, existing)?;
        if existing == name {
            if serde_json::to_value(&other).map_err(|e| e.to_string())?
                != serde_json::to_value(spec).map_err(|e| e.to_string())?
            {
                return Err("本机已有同名的不同版本计划。".into());
            }
            published = true;
        }
        if (other.model_file == spec.model_file
            && !other.model_sha256.eq_ignore_ascii_case(&spec.model_sha256))
            || (other.runtime_id == spec.runtime_id && other.runtime_files != spec.runtime_files)
        {
            return Err("模型文件名或环境版本与已发布计划冲突。".into());
        }
    }
    if !published && names.len() >= MAX_PLANS {
        return Err("节点已达到计划数量限制。".into());
    }
    Ok(published)
}

fn tls_file(dir: &Path, name: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    private_fs::open_file(&dir.join(name), false)?
        .take(65_537)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.is_empty() || bytes.len() > 65_536 {
        return Err("制品 TLS 文件大小无效。".into());
    }
    Ok(bytes)
}

fn download_client_builder() -> reqwest::ClientBuilder {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    Client::builder()
        .https_only(true)
        .no_proxy()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(45))
        .timeout(Duration::from_secs(3600))
}

fn client(paths: &Paths, recipe: &Recipe) -> Result<Client, String> {
    let mut client = download_client_builder().redirect(reqwest::redirect::Policy::none());
    if recipe.mtls_origin.is_some() {
        let dir = paths.state.join("artifact-tls");
        private_fs::check_directory(&dir)?;
        let ca = Certificate::from_pem(&tls_file(&dir, "ca.pem")?).map_err(|_| "制品 CA 无效。")?;
        let mut pem = tls_file(&dir, "client-cert.pem")?;
        pem.push(b'\n');
        pem.extend(tls_file(&dir, "client-key.pem")?);
        let id = Identity::from_pem(&pem).map_err(|_| "制品客户端凭据无效。")?;
        client = client.tls_certs_only([ca]).identity(id);
    }
    client
        .build()
        .map_err(|_| "制品 HTTPS 客户端初始化失败。".into())
}

fn is_public_modelscope_model(url: &Url) -> bool {
    matches!(url.host_str(), Some("modelscope.cn" | "www.modelscope.cn"))
        && url.port_or_known_default() == Some(443)
        && url.path().starts_with("/models/")
        && url.path().contains("/resolve/")
        && url.path().ends_with(".gguf")
        && matches!(url.query(), None | Some("download=true"))
}

fn model_redirect_allowed(url: &Url, visited: usize) -> bool {
    visited <= MODELSCOPE_MAX_REDIRECTS
        && https_url(url.as_str()).is_ok()
        && url.port_or_known_default() == Some(443)
        && matches!(
            url.host_str(),
            Some("modelscope.cn" | "www.modelscope.cn" | "cdn-lfs-cn-1.modelscope.cn")
        )
}

fn modelscope_client(recipe: &Recipe) -> Result<Option<Client>, String> {
    if recipe.mtls_origin.is_some()
        || !is_public_modelscope_model(&https_url(recipe.model.direct_url()?)?)
    {
        return Ok(None);
    }
    // Use a separate, unauthenticated connection for ModelScope's public CDN.
    // A CDN URL can have a signed query. Do not forward it via Referer.
    let client = download_client_builder()
        .user_agent(MODELSCOPE_USER_AGENT)
        .referer(false)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if model_redirect_allowed(attempt.url(), attempt.previous().len()) {
                attempt.follow()
            } else {
                attempt.error("unexpected ModelScope redirect")
            }
        }))
        .build()
        .map_err(|_| "ModelScope HTTPS 客户端初始化失败。")?;
    Ok(Some(client))
}

fn space(parent: &Path, needed: u64) -> Result<(), String> {
    let path = CString::new(parent.as_os_str().as_bytes()).map_err(|_| "制品路径无效。")?;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: NUL-terminated path and writable storage for a statvfs structure.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    // SAFETY: statvfs initialized the structure on success.
    let stat = unsafe { stat.assume_init() };
    if stat.f_bavail.saturating_mul(stat.f_frsize) < needed + DISK_RESERVE {
        return Err("制品磁盘可用空间不足。".into());
    }
    Ok(())
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

struct Asset<'a> {
    target: PathBuf,
    staging_parent: &'a Path,
    source: &'a Source,
    magic: Option<&'static [u8]>,
    executable: bool,
}

impl Asset<'_> {
    fn reused(&self) -> Result<bool, String> {
        let Some(meta) = metadata(&self.target)? else {
            return Ok(false);
        };
        if meta.len() != self.source.size_bytes || (self.executable && meta.mode() & 0o100 == 0) {
            return Err("本机同名制品的大小或执行权限与来源冲突。".into());
        }
        local_model::verify_file(&self.target, &self.source.sha256, self.magic, true)?;
        Ok(true)
    }
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn stage_file(parent: &Path, part: &str) -> Result<(Temporary, File), String> {
    // Deterministic private scratch per destination slot, under the global pull
    // lock. A terminated process cannot strand a second multi-GB allocation.
    let path = parent.join(format!(".compute-pull-v1-{part}.part"));
    if metadata(&path)?.is_some() {
        private_fs::open_file(&path, false)?;
        fs::remove_file(&path).map_err(io_error)?;
    }
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(io_error)?;
    Ok((Temporary(path), file))
}

pub(super) fn publish_new_file(temp_path: &Path, target: &Path) -> Result<(), String> {
    let old = CString::new(temp_path.as_os_str().as_bytes()).map_err(|_| "制品路径无效。")?;
    let new = CString::new(target.as_os_str().as_bytes()).map_err(|_| "制品路径无效。")?;
    // SAFETY: both paths are NUL-terminated and refer to private directories.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            old.as_ptr(),
            libc::AT_FDCWD,
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(io_error(io::Error::last_os_error()));
    }
    File::open(target.parent().ok_or("制品目录无效。")?)
        .and_then(|dir| dir.sync_all())
        .map_err(io_error)
}

fn publish(temp: &Temporary, target: &Path) -> Result<(), String> {
    publish_new_file(&temp.0, target)
}

async fn fetch(
    client: &Client,
    asset: &Asset<'_>,
    part: &str,
    progress: bool,
) -> Result<Temporary, InstallError> {
    let (temp, mut file) = stage_file(asset.staging_parent, part)?;
    space(asset.staging_parent, asset.source.size_bytes)?;
    let mut response = client
        .get(asset.source.direct_url()?)
        .send()
        .await
        .map_err(|_| "连接制品来源失败。")?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(InstallError::Http(response.status()));
    }
    if response
        .content_length()
        .is_some_and(|len| len != asset.source.size_bytes)
    {
        return Err("制品来源响应长度不符。".into());
    }
    let mut received = 0;
    let mut sha = Sha256::new();
    let mut last_update = Instant::now();
    let filename = asset
        .target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("制品文件名无效。")?;
    if progress {
        eprintln!("正在下载 {filename}，共 {} 字节。", asset.source.size_bytes);
    }
    while let Some(chunk) = response.chunk().await.map_err(|_| "制品传输中断。")? {
        received += chunk.len() as u64;
        if received > asset.source.size_bytes {
            return Err("制品响应超出声明大小。".into());
        }
        file.write_all(&chunk).map_err(io_error)?;
        sha.update(chunk);
        if progress && last_update.elapsed() >= Duration::from_secs(5) {
            eprintln!(
                "{filename}：已下载 {received} / {} 字节。",
                asset.source.size_bytes
            );
            last_update = Instant::now();
        }
    }
    if received != asset.source.size_bytes || format!("{:x}", sha.finalize()) != asset.source.sha256
    {
        return Err("下载制品的长度或 SHA256 与来源不符。".into());
    }
    if asset.executable {
        file.set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(io_error)?;
    }
    file.sync_all().map_err(io_error)?;
    local_model::verify_file(&temp.0, &asset.source.sha256, asset.magic, false)?;
    Ok(temp)
}

pub(super) async fn install(
    paths: &Paths,
    plan: &str,
    received: bool,
    progress: bool,
) -> Result<Report, InstallError> {
    // Different plans may share either an environment or a GGUF file.
    let _writer = private_fs::lock_for(
        &paths.runtime.join("model-pull.lock"),
        Duration::from_secs(7200),
    )?;
    let recipe = recipe(paths, plan, received)?;
    let spec = &recipe.plan;
    let plans = paths.state.join("model-plans");
    private_fs::ensure_directory(&plans)?;
    let published = check_collisions(paths, plan, spec)?;
    let runtime = paths.environments.join(&spec.runtime_id);
    if runtime.as_os_str().as_bytes().contains(&b':') {
        return Err("运行环境路径含无效分隔符。".into());
    }
    if metadata(&runtime)?.is_some() {
        private_fs::check_directory(&runtime)?;
        for entry in fs::read_dir(&runtime).map_err(io_error)? {
            let name = entry.map_err(io_error)?.file_name();
            if !name
                .to_str()
                .is_some_and(|name| spec.runtime_files.contains_key(name))
            {
                return Err("本机同名环境包含其他版本文件。".into());
            }
        }
    }
    let mut assets = vec![Asset {
        target: paths.models.join(&spec.model_file),
        staging_parent: &paths.models,
        source: &recipe.model,
        magic: Some(b"GGUF"),
        executable: false,
    }];
    for (name, source) in &recipe.runtime_files {
        let executable = matches!(name.as_str(), "llama-server" | "llama-fit-params");
        assets.push(Asset {
            target: runtime.join(name),
            staging_parent: &paths.environments,
            source,
            magic: executable.then_some(&b"\x7fELF"[..]),
            executable,
        });
    }
    let mut report = Report {
        plan: plan.to_owned(),
        status: "ready",
        downloaded_bytes: 0,
        reused_bytes: 0,
    };
    let mut missing = Vec::new();
    for (index, asset) in assets.iter().enumerate() {
        if asset.reused()? {
            report.reused_bytes += asset.source.size_bytes;
        } else {
            missing.push((index, asset));
        }
    }
    if !missing.is_empty() {
        let staged = archive::stage_missing(paths, &recipe, missing, &mut report, progress).await?;
        private_fs::ensure_directory(&runtime)?;
        File::open(&paths.environments)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
        for (temp, target) in staged {
            publish(&temp, &target)?;
        }
    }
    spec.check_assets(paths, false)?;
    if !published {
        let (temp, mut file) = stage_file(&plans, "plan")?;
        serde_json::to_writer(&mut file, spec).map_err(|_| "写入模型计划失败。")?;
        file.sync_all().map_err(io_error)?;
        publish(&temp, &plans.join(format!("{plan}.json")))?;
        File::open(&paths.state)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modelscope_policy_applies_only_to_public_repository_file_urls() {
        let resolve = "/models/Qwen/Qwen3-1.7B-GGUF/resolve/cdd105fb/Qwen3-1.7B-Q8_0.gguf";
        for host in ["www.modelscope.cn", "modelscope.cn"] {
            for query in ["", "?download=true"] {
                let url = https_url(&format!("https://{host}{resolve}{query}")).unwrap();
                assert!(is_public_modelscope_model(&url));
            }
        }
        for suffix in [
            format!("example.test{resolve}"),
            format!("cdn-lfs-cn-1.modelscope.cn{resolve}"),
            format!("www.modelscope.cn:8443{resolve}"),
            format!("www.modelscope.cn{resolve}?signature=private"),
            "www.modelscope.cn/files/runtime.zip".into(),
        ] {
            let url = https_url(&format!("https://{suffix}")).unwrap();
            assert!(!is_public_modelscope_model(&url));
        }
    }

    #[test]
    fn modelscope_redirects_are_bounded_to_known_https_origins() {
        for accepted in [
            "https://www.modelscope.cn/models/a/b/resolve/rev/file.gguf",
            "https://cdn-lfs-cn-1.modelscope.cn/lfs/file.gguf?signature=pinned",
        ] {
            let url = Url::parse(accepted).unwrap();
            assert!(model_redirect_allowed(&url, MODELSCOPE_MAX_REDIRECTS));
            assert!(!model_redirect_allowed(&url, MODELSCOPE_MAX_REDIRECTS + 1));
        }
        for denied in [
            "http://cdn-lfs-cn-1.modelscope.cn/file.gguf",
            "https://cdn-lfs-cn-1.modelscope.cn:8443/file.gguf",
            "https://cdn-lfs-cn-1.modelscope.cn.example.test/file.gguf",
            "https://cdn-lfs-cn-2.modelscope.cn/file.gguf",
            "https://127.0.0.1/file.gguf",
            "https://user:password@cdn-lfs-cn-1.modelscope.cn/file.gguf",
            "https://cdn-lfs-cn-1.modelscope.cn/file.gguf#fragment",
        ] {
            assert!(!model_redirect_allowed(&Url::parse(denied).unwrap(), 1));
        }
    }
}
