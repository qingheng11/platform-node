use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::admission::{request_digest, Admission, AdmissionPhase, Journal};
use platform_node_link::{
    local_node::{Failure, Inventory, Output, Run},
    web,
};

mod catalog;
mod prepare;
mod sources;
mod waiting;
pub use catalog::{PublishedModel, RegistrationMode};
pub use prepare::DiskState;
pub use prepare::RuntimeTicketJob;
use prepare::{Preparation, PreparationWait};

const INVENTORY_TTL: Duration = Duration::from_secs(12);
const QUEUE_TTL: Duration = Duration::from_secs(120);
const RESULT_TTL: Duration = Duration::from_secs(600);
const RETRY_DELAY: Duration = Duration::from_secs(3);
const MAX_QUEUED: usize = 64;
const MAX_TASKS: usize = 256;

pub struct Scheduler {
    registration_mode: RegistrationMode,
    catalog: catalog::Registry,
    nodes: Vec<Node>,
    tasks: HashMap<Uuid, Task>,
    queued: VecDeque<Uuid>,
    admissions: Option<Journal>,
    drain_dir: Option<PathBuf>,
    min_ready_replicas: BTreeMap<String, usize>,
    prewarm: BTreeMap<usize, String>,
    preparations: HashMap<String, Preparation>,
    sources: HashMap<String, sources::ApprovedSource>,
    ticketing: bool,
}

pub struct Node {
    config: NodeConfig,
    snapshot: Option<(Instant, Inventory)>,
    endpoint: Option<web::Target>,
    last_remote_run: Option<Run>,
    last_error: Option<String>,
    retry_after: HashMap<String, Instant>,
    prewarm_retry_after: HashMap<String, Instant>,
    draining: bool,
    prepare_plans: Vec<String>,
    source_plans: BTreeMap<String, bool>,
    prepare_status: Option<platform_node_link::PrepareStatus>,
    accept_published_models: bool,
    runtime_ticket_supported: bool,
}

pub struct NodeConfig {
    pub id: String,
    pub plans: Vec<String>,
    pub max_dispatched: usize,
}

struct Task {
    plan: String,
    prompt: String,
    queued_at: Instant,
    prepare_wait: PreparationWait,
    retry_detail: Option<String>,
    finished: Option<Instant>,
    state: State,
    web: Option<WebTask>,
    cancel_requested: bool,
}

struct WebTask {
    platform_route: bool,
    browser_endpoint_id: String,
    request_sha256: String,
    route: Option<WebRoute>,
    streaming: Option<web::Mode>,
    mode: Option<web::Mode>,
    stream_grant: Option<web::StreamGrant>,
    stream_started: bool,
    stream_node: Option<usize>,
}

pub struct WebIdentity {
    pub endpoint_id: String,
    pub platform_model: Option<(String, String)>,
}

#[derive(Serialize)]
struct WebRoute {
    target: web::Target,
    runtime_id: Uuid,
    generation: u64,
    attempt_id: Uuid,
    ticket: Uuid,
    alpn: &'static str,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum State {
    Queued,
    Dispatched { node: usize, cold: bool },
    Succeeded { node: usize, output: Output },
    Failed { error: String },
    Cancelled { execution_started: bool },
    OutcomeUnknown { node: usize, error: String },
}

#[derive(Debug)]
pub enum TaskError {
    Invalid(&'static str),
    Conflict,
    Model,
    Mode,
    Streaming,
    Full,
    NotFound,
    Unavailable,
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid(message) => message,
            Self::Conflict => "任务编号已绑定到不同的请求。",
            Self::Model => "调度器没有为该模型计划配置节点。",
            Self::Mode => "该模型版本尚未启用思考模式。",
            Self::Streaming => "该模型版本尚未启用流式输出。",
            Self::Full => "调度队列或结果缓存已满，请稍后提交。",
            Self::NotFound => "未找到该网页任务。",
            Self::Unavailable => "任务记录暂不可用。",
        })
    }
}

pub struct Dispatch {
    pub id: Uuid,
    pub node: usize,
    pub plan: String,
    pub prompt: String,
    pub attempt: Uuid,
    pub web: Option<web::Grant>,
    pub streaming: Option<web::StreamGrant>,
    pub mode: Option<web::Mode>,
}

pub fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub fn valid_prompt(prompt: &str) -> bool {
    !prompt.trim().is_empty() && prompt.len() <= 2048
}

impl Scheduler {
    pub fn new(configs: impl IntoIterator<Item = NodeConfig>) -> Self {
        Self {
            registration_mode: RegistrationMode::default(),
            catalog: catalog::Registry::default(),
            nodes: configs
                .into_iter()
                .map(|config| Node {
                    config,
                    snapshot: None,
                    endpoint: None,
                    last_remote_run: None,
                    last_error: None,
                    retry_after: HashMap::new(),
                    prewarm_retry_after: HashMap::new(),
                    draining: false,
                    prepare_plans: Vec::new(),
                    source_plans: BTreeMap::new(),
                    prepare_status: None,
                    accept_published_models: false,
                    runtime_ticket_supported: false,
                })
                .collect(),
            tasks: HashMap::new(),
            queued: VecDeque::new(),
            admissions: None,
            drain_dir: None,
            min_ready_replicas: BTreeMap::new(),
            prewarm: BTreeMap::new(),
            preparations: HashMap::new(),
            sources: HashMap::new(),
            ticketing: false,
        }
    }

    pub fn with_admissions(mut self, journal: Journal) -> Self {
        self.admissions = Some(journal);
        self
    }

    pub fn with_operations(
        mut self,
        state_dir: &Path,
        min_ready_replicas: BTreeMap<String, usize>,
        ticketing: bool,
    ) -> Result<Self, String> {
        self.catalog = catalog::Registry::open(state_dir)?;
        for (plan, target) in &min_ready_replicas {
            let registrations = self
                .nodes
                .iter()
                .filter(|node| node.config.plans.contains(plan))
                .count();
            let registrations = if self
                .catalog
                .models
                .iter()
                .any(|model| model.enabled && &model.plan == plan)
            {
                self.nodes.len()
            } else {
                registrations
            };
            if registrations == 0 || *target > registrations {
                return Err(format!(
                    "计划 {plan} 的预热目标超过登记节点数，或该计划未登记。"
                ));
            }
        }
        for node in &mut self.nodes {
            let path = state_dir.join(format!("drain-{}", node.config.id));
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.to_string()),
                Ok(meta) => {
                    if !meta.is_file()
                        || meta.uid() != unsafe { libc::geteuid() }
                        || meta.mode() & 0o077 != 0
                        || meta.nlink() != 1
                    {
                        return Err(format!("排空状态文件不安全：{path:?}"));
                    }
                    node.draining = true;
                }
            }
        }
        self.sources = sources::load(
            state_dir,
            self.nodes
                .iter()
                .flat_map(|n| n.config.plans.iter())
                .chain(self.catalog.models.iter().map(|row| &row.plan)),
            ticketing,
        );
        for model in &self.catalog.models {
            if let Some(source) = model.prepared_source()? {
                if source.runtime_ticket.is_some() && !ticketing {
                    return Err("登记清单需要配置运行环境票据服务。".into());
                }
                self.sources.insert(model.plan.clone(), source);
            }
        }
        self.ticketing = ticketing;
        self.drain_dir = Some(state_dir.to_owned());
        self.min_ready_replicas = min_ready_replicas;
        Ok(self)
    }

    fn active_count(&self, index: usize) -> usize {
        self.tasks
            .values()
            .filter(|task| matches!(task.state, State::Dispatched { node, .. } if node == index))
            .count()
    }

    pub fn set_draining(&mut self, id: &str, draining: bool) -> Result<Value, String> {
        let index = self
            .nodes
            .iter()
            .position(|node| node.config.id == id)
            .ok_or("未找到登记节点。")?;
        if self.nodes[index].draining != draining {
            if let Some(dir) = &self.drain_dir {
                let path = dir.join(format!("drain-{id}"));
                if draining {
                    OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&path)
                        .and_then(|mut file| {
                            file.write_all(b"draining\n").and_then(|()| file.sync_all())
                        })
                        .map_err(|error| format!("保存排空状态失败（{error}）。"))?;
                } else {
                    fs::remove_file(path)
                        .map_err(|error| format!("清除排空状态失败（{error}）。"))?;
                }
                self.nodes[index].draining = draining;
                if draining {
                    self.prewarm.remove(&index);
                }
                File::open(dir)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|error| format!("同步排空状态失败（{error}）。"))?;
            } else {
                self.nodes[index].draining = draining;
                if draining {
                    self.prewarm.remove(&index);
                }
            }
        }
        let active = self.active_count(index);
        Ok(
            json!({"node":id, "draining":draining, "active_tasks":active, "drained":draining && active == 0}),
        )
    }

    pub fn configured_plan<'a>(&self, name: &'a str) -> &'a str {
        let canonical = platform_node_link::canonical_plan_name(name);
        let legacy = platform_node_link::legacy_plan_name(name);
        if canonical == legacy {
            return name;
        }
        let configured = |candidate: &str| {
            self.nodes
                .iter()
                .any(|node| node.config.plans.iter().any(|plan| plan == candidate))
                || self
                    .catalog
                    .models
                    .iter()
                    .any(|model| model.plan == candidate)
        };
        if configured(canonical) {
            canonical
        } else if configured(legacy) {
            legacy
        } else {
            name
        }
    }

    pub fn plans(&self, only: Option<&str>, now: Instant) -> Result<Value, String> {
        let only = only.map(|plan| self.configured_plan(plan));
        let plans: std::collections::BTreeSet<_> = self
            .nodes
            .iter()
            .flat_map(|node| &node.config.plans)
            .chain(self.catalog.models.iter().map(|row| &row.plan))
            .filter(|plan| only.is_none_or(|name| *plan == name))
            .collect();
        if plans.is_empty() && only.is_some() {
            return Err("未找到登记计划。".into());
        }
        let rows: Vec<_> = plans.into_iter().map(|plan| {
            let mut ready = 0;
            let mut accepting = 0;
            let nodes: Vec<_> = self.nodes.iter().enumerate().filter(|(_, node)| node.allows_plan(plan)).map(|(index, node)| {
                let inventory = node.fresh(now);
                let model = inventory.and_then(|data| data.models.iter().find(|model| &model.plan == plan));
                let assets = inventory.and_then(|data| data.plan_assets.as_ref()).map(|assets| assets.get(plan) == Some(&true));
                let healthy = model.is_some_and(|model| model.instance.phase == "ready" && !model.unloading && model.calibration_error.is_none());
                let can_accept = inventory.is_some() && !node.draining && assets != Some(false);
                ready += usize::from(healthy && can_accept);
                accepting += usize::from(can_accept);
                let reason = if inventory.is_none() { Some("offline") }
                    else if node.draining { Some("draining") }
                    else if assets == Some(false) { Some("plan_or_assets_unavailable") }
                    else { None };
                json!({
                    "node": node.config.id, "online": inventory.is_some(), "draining": node.draining,
                    "accepting": can_accept, "reason": reason, "assets_present": assets, "ready": healthy,
                    "web_endpoint_ready": inventory.is_some() && node.endpoint.is_some(),
                    "prewarm_assigned": self.prewarm.get(&index) == Some(plan),
                    "load_duration_ms": model.and_then(|model| model.load_duration_ms),
                    "gpu_count": model.and_then(|model| model.gpu_count),
                    "slots_total": model.map(|model| model.slots_total),
                    "slots_used": model.map(|model| model.slots_used)
                })
            }).collect();
            let target = self.min_ready_replicas.get(plan).copied().unwrap_or(0);
            json!({"plan":plan, "accepting_nodes":accepting, "min_ready_replicas":target,
                "ready_replicas":ready, "ready_target_met":ready >= target, "nodes":nodes})
        }).collect();
        Ok(json!({"plans":rows}))
    }

    pub fn update_prewarm(&mut self, now: Instant) {
        if self.min_ready_replicas.is_empty() {
            return;
        }
        let mut requested = BTreeMap::new();
        for (plan, target) in &self.min_ready_replicas {
            let mut choices = Vec::new();
            for (index, node) in self.nodes.iter().enumerate() {
                if requested.contains_key(&index)
                    || node.draining
                    || !node.allows_plan(plan)
                    || node
                        .prewarm_retry_after
                        .get(plan)
                        .is_some_and(|retry| *retry > now)
                {
                    continue;
                }
                let Some(inventory) = node.fresh(now) else {
                    continue;
                };
                if inventory
                    .plan_assets
                    .as_ref()
                    .and_then(|assets| assets.get(plan))
                    != Some(&true)
                {
                    continue;
                }
                let existing = self.prewarm.get(&index) == Some(plan);
                let model = inventory.models.iter().find(|model| &model.plan == plan);
                let ready = model.is_some_and(|model| {
                    model.instance.phase == "ready"
                        && !model.unloading
                        && model.calibration_error.is_none()
                });
                let headroom = inventory
                    .gpus
                    .iter()
                    .filter_map(|gpu| gpu.free_bytes)
                    .max()
                    .unwrap_or(0);
                if !ready
                    && !existing
                    && (model.is_some() || headroom == 0 || self.active_count(index) != 0)
                {
                    continue;
                }
                choices.push((std::cmp::Reverse((ready, existing, headroom)), index));
            }
            choices.sort_unstable();
            for (_, index) in choices.into_iter().take(*target) {
                requested.insert(index, plan.clone());
            }
        }
        self.prewarm = requested;
    }

    pub fn prewarm_for(&self, node: usize) -> Option<&str> {
        self.prewarm.get(&node).map(String::as_str)
    }

    pub fn prewarm_failed(&mut self, node: usize, plan: &str, now: Instant) {
        if self.prewarm_for(node) == Some(plan) {
            self.prewarm.remove(&node);
            self.nodes[node]
                .prewarm_retry_after
                .insert(plan.to_owned(), now + Duration::from_secs(60));
        }
    }

    pub fn run(&self, node: usize, now: Instant) -> Option<&Run> {
        self.nodes[node].fresh(now).map(|inventory| &inventory.run)
    }

    pub fn node_id(&self, node: usize) -> &str {
        &self.nodes[node].config.id
    }

    pub fn web_plan_available(&self, plan: &str, now: Instant) -> bool {
        self.web_mode_available(plan, false, now)
    }

    fn node_capabilities(
        &self,
        node: &Node,
        plan: &str,
        now: Instant,
    ) -> Option<web::ModelCapabilities> {
        let data = node.web_inventory(plan, now)?;
        let mut capabilities = if node.has_assets(data, plan) {
            Node::capabilities(data, plan)
        } else if node.can_pull(data, plan) {
            self.sources
                .get(plan)
                .map(|s| s.capabilities.clone())
                .unwrap_or_else(|| Node::capabilities(data, plan))
        } else {
            return None;
        };
        if let Some(source) = self.sources.get(plan) {
            capabilities.streaming &= source.capabilities.streaming;
            capabilities
                .supported_modes
                .retain(|mode| source.capabilities.supports(*mode));
        }
        Some(capabilities)
    }

    pub fn supports_web_request(
        &self,
        plan: &str,
        mode: web::Mode,
        streaming: bool,
        now: Instant,
    ) -> bool {
        self.nodes
            .iter()
            .filter_map(|node| self.node_capabilities(node, plan, now))
            .any(|capabilities| {
                capabilities.supports(mode) && (!streaming || capabilities.streaming)
            })
    }

    pub fn available_capabilities(&self, plan: &str, now: Instant) -> web::ModelCapabilities {
        let mut supported_modes = Vec::new();
        for current in self
            .nodes
            .iter()
            .filter_map(|node| self.node_capabilities(node, plan, now))
        {
            for mode in current.supported_modes {
                if !supported_modes.contains(&mode) {
                    supported_modes.push(mode);
                }
            }
        }
        let streaming = !supported_modes.is_empty()
            && supported_modes
                .iter()
                .all(|mode| self.supports_web_request(plan, *mode, true, now));
        web::ModelCapabilities {
            streaming,
            supported_modes,
        }
    }

    pub fn mode_capabilities(&self, plan: &str, now: Instant) -> Value {
        let rows: serde_json::Map<_, _> = self
            .available_capabilities(plan, now)
            .supported_modes
            .into_iter()
            .map(|mode| {
                (
                    mode.as_str().to_owned(),
                    json!({"streaming":self.supports_web_request(plan, mode, true, now)}),
                )
            })
            .collect();
        Value::Object(rows)
    }

    pub fn task_list(&self) -> Result<Value, String> {
        let mut ids: Vec<_> = self.tasks.keys().copied().collect();
        ids.sort_unstable();
        let tasks: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let task = &self.tasks[&id];
                let mut row = serde_json::to_value(&task.state).expect("task state");
                row.as_object_mut().expect("state object").remove("output");
                if self.cancellation_pending(id) {
                    row["state"] = json!("cancelling");
                }
                row["task_id"] = json!(id);
                row["plan"] = json!(task.plan);
                if let Some(node) = row["node"].as_u64() {
                    row["node"] = json!(self.nodes[node as usize].config.id);
                }
                row
            })
            .collect();
        Ok(json!({"tasks": tasks}))
    }

    pub fn has_other_installation(&self, node: usize, installation: Uuid, now: Instant) -> bool {
        self.nodes.iter().enumerate().any(|(index, candidate)| {
            index != node
                && candidate
                    .fresh(now)
                    .is_some_and(|inventory| inventory.run.installation_id == installation)
        })
    }

    pub fn update(&mut self, node: usize, result: Result<Inventory, String>, sampled_at: Instant) {
        let node = &mut self.nodes[node];
        node.endpoint = None;
        node.prepare_plans.clear();
        node.source_plans.clear();
        node.prepare_status = None;
        match result {
            Ok(inventory) => {
                node.snapshot = Some((sampled_at, inventory));
                node.last_error = None;
            }
            Err(error) => {
                node.snapshot = None;
                node.last_error = Some(error);
            }
        }
    }

    pub fn check_remote_run(&self, node: usize, run: &Run, now: Instant) -> Result<(), String> {
        if run.run_id.is_nil()
            || run.installation_id.is_nil()
            || run.generation == 0
            || self.has_other_installation(node, run.installation_id, now)
            || self.nodes[node]
                .last_remote_run
                .as_ref()
                .is_some_and(|last| {
                    last.installation_id != run.installation_id
                        || run.generation < last.generation
                        || (run.generation == last.generation && run.run_id != last.run_id)
                })
        {
            return Err("节点安装身份冲突，或启动代次已过期。".into());
        }
        Ok(())
    }

    pub fn update_remote(
        &mut self,
        node: usize,
        inventory: Inventory,
        endpoint: Option<web::Target>,
        now: Instant,
    ) {
        self.nodes[node].last_remote_run = Some(inventory.run.clone());
        self.update(node, Ok(inventory), now);
        self.nodes[node].endpoint = endpoint;
    }

    pub fn submit(
        &mut self,
        id: Uuid,
        plan: String,
        prompt: String,
        now: Instant,
    ) -> Result<Value, String> {
        let plan = self.configured_plan(&plan).to_owned();
        self.submit_task(id, plan, prompt, None, now)
            .map_err(|error| error.to_string())
    }

    pub fn submit_web(
        &mut self,
        id: Uuid,
        plan: String,
        prompt: String,
        identity: WebIdentity,
        now: Instant,
    ) -> Result<Value, TaskError> {
        self.submit_web_mode(id, plan, prompt, identity, None, now)
    }

    pub fn submit_web_mode(
        &mut self,
        id: Uuid,
        plan: String,
        prompt: String,
        identity: WebIdentity,
        mode: Option<web::Mode>,
        now: Instant,
    ) -> Result<Value, TaskError> {
        self.submit_web_request(
            id,
            plan,
            prompt,
            identity,
            mode.map(|mode| (mode, true)),
            now,
        )
    }

    pub fn submit_web_request(
        &mut self,
        id: Uuid,
        plan: String,
        prompt: String,
        identity: WebIdentity,
        request: Option<(web::Mode, bool)>,
        now: Instant,
    ) -> Result<Value, TaskError> {
        let mode = request.map(|(mode, _)| mode);
        let streaming = request.is_some_and(|(_, streaming)| streaming);
        if web::endpoint_bytes(&identity.endpoint_id).is_none() {
            return Err(TaskError::Invalid(
                "浏览器 iroh 端点 ID 必须为 64 位小写十六进制。",
            ));
        }
        let plan = self.configured_plan(&plan).to_owned();
        let browser = &identity.endpoint_id;
        let request_sha256 = match (&identity.platform_model, mode) {
            (Some((model, variant)), Some(mode)) => request_digest(&[
                if streaming {
                    "gateway-stream-v1"
                } else {
                    "gateway-mode-v1"
                },
                model,
                variant,
                &prompt,
                browser,
                mode.as_str(),
            ]),
            (Some((model, variant)), None) => {
                request_digest(&["gateway", model, variant, &prompt, browser])
            }
            (None, _) => request_digest(&[
                "local",
                platform_node_link::legacy_plan_name(&plan),
                &prompt,
                browser,
            ]),
        };
        if identity
            .platform_model
            .as_ref()
            .is_some_and(|(model, variant)| {
                plan.is_empty() || !self.source_matches_route(&plan, model, variant)
            })
            && !self.tasks.contains_key(&id)
            && self.admission(id)?.is_none()
        {
            return Err(TaskError::Model);
        }
        if !self.tasks.contains_key(&id) && self.admission(id)?.is_none() {
            if let Some(mode) = mode {
                let capabilities = self.available_capabilities(&plan, now);
                if !capabilities.supports(mode) {
                    return Err(TaskError::Mode);
                }
                if streaming && !self.supports_web_request(&plan, mode, true, now) {
                    return Err(TaskError::Streaming);
                }
            } else if self
                .sources
                .get(&plan)
                .is_some_and(|source| !source.capabilities.supports(web::Mode::Normal))
                || {
                    let capabilities = self.available_capabilities(&plan, now);
                    !capabilities.supported_modes.is_empty()
                        && !capabilities.supports(web::Mode::Normal)
                }
            {
                return Err(TaskError::Mode);
            }
        }
        self.submit_task(
            id,
            plan,
            prompt,
            Some(WebTask {
                platform_route: identity.platform_model.is_some(),
                browser_endpoint_id: identity.endpoint_id,
                request_sha256,
                route: None,
                streaming: mode.filter(|_| streaming),
                mode,
                stream_grant: None,
                stream_started: false,
                stream_node: None,
            }),
            now,
        )
    }

    fn submit_task(
        &mut self,
        id: Uuid,
        plan: String,
        prompt: String,
        web: Option<WebTask>,
        now: Instant,
    ) -> Result<Value, TaskError> {
        if id.is_nil() || !valid_prompt(&prompt) {
            return Err(TaskError::Invalid(
                "任务 UUID 必须有效，提示必须非空且不超过 2048 字节。",
            ));
        }
        if let Some(existing) = self.tasks.get(&id) {
            let same_request = match (&existing.web, &web) {
                (Some(previous), Some(request)) => {
                    previous.request_sha256 == request.request_sha256
                }
                (None, None) => existing.plan == plan && existing.prompt == prompt,
                _ => false,
            };
            if !same_request {
                return Err(TaskError::Conflict);
            }
            return self.task(id).map_err(|_| TaskError::Unavailable);
        }
        let previous = self.admission(id)?;
        let digest = web.as_ref().map(|request| &request.request_sha256);
        if let Some(previous) = &previous {
            if digest != Some(&previous.request_sha256) {
                return Err(TaskError::Conflict);
            }
            if previous.terminal.is_some() || previous.phase != Some(AdmissionPhase::Queued) {
                return Ok(Self::archived_task(id, previous));
            }
        }
        if !self
            .nodes
            .iter()
            .any(|node| node.config.plans.contains(&plan))
            && !self
                .catalog
                .models
                .iter()
                .any(|model| model.enabled && model.plan == plan)
        {
            return previous.as_ref().map_or(Err(TaskError::Model), |record| {
                Ok(Self::archived_task(id, record))
            });
        }
        self.trim_web_terminal_cache(now);
        if self.queued.len() >= MAX_QUEUED || self.tasks.len() >= MAX_TASKS {
            return previous.as_ref().map_or(Err(TaskError::Full), |record| {
                Ok(Self::archived_task(id, record))
            });
        }
        if let (Some(journal), Some(request_sha256)) = (&self.admissions, digest) {
            journal
                .write(
                    id,
                    &Admission {
                        request_sha256: request_sha256.clone(),
                        terminal: None,
                        phase: Some(AdmissionPhase::Queued),
                    },
                )
                .map_err(|_| TaskError::Unavailable)?;
        }
        let prepare_wait = self.wait_for_preparation(&plan, web.as_ref(), now);
        self.tasks.insert(
            id,
            Task {
                plan,
                prompt,
                queued_at: now,
                prepare_wait,
                retry_detail: None,
                finished: None,
                state: State::Queued,
                cancel_requested: false,
                web,
            },
        );
        self.queued.push_back(id);
        self.task(id).map_err(|_| TaskError::Unavailable)
    }

    fn admission(&self, id: Uuid) -> Result<Option<Admission>, TaskError> {
        self.admissions
            .as_ref()
            .map(|journal| journal.read(id))
            .transpose()
            .map(Option::flatten)
            .map_err(|_| TaskError::Unavailable)
    }

    fn archived_task(id: Uuid, record: &Admission) -> Value {
        record.terminal.clone().unwrap_or_else(|| {
            if record.phase == Some(AdmissionPhase::Queued) {
                json!({"task_id":id, "state":"queued", "execution_state":"not_executed", "replay_required":true})
            } else {
                json!({"task_id":id, "state":"outcome_unknown", "execution_state":"unknown"})
            }
        })
    }

    pub fn web_task(&self, id: Uuid) -> Result<Value, TaskError> {
        match self.tasks.get(&id) {
            Some(task) if task.web.is_some() => self.task(id).map_err(|_| TaskError::Unavailable),
            Some(_) => Err(TaskError::NotFound),
            None => self
                .admission(id)?
                .map(|entry| Self::archived_task(id, &entry))
                .ok_or(TaskError::NotFound),
        }
    }

    pub fn stream_started(&mut self, task: Uuid, attempt: Uuid) {
        if let Some(web) = self.tasks.get_mut(&task).and_then(|task| task.web.as_mut()) {
            if web.stream_grant.is_some()
                && web
                    .route
                    .as_ref()
                    .is_some_and(|route| route.attempt_id == attempt)
            {
                web.stream_started = true;
            }
        }
    }

    pub fn web_snapshot(&self, id: Uuid, now: Instant) -> Result<Value, TaskError> {
        let mut value = self.web_task(id)?;
        let Some(task) = self.tasks.get(&id) else {
            return Ok(value);
        };
        let Some(web_task) = task.web.as_ref().filter(|web| web.stream_started) else {
            return Ok(value);
        };
        let Some(node) = web_task.stream_node else {
            return Ok(value);
        };
        let remaining = match task.state {
            State::Dispatched { .. } if !task.cancel_requested => None,
            State::Succeeded { .. } | State::Failed { .. } | State::Cancelled { .. } => {
                let Some(remaining) = task.finished.and_then(|finished| {
                    web::RESULT_TTL.checked_sub(now.saturating_duration_since(finished))
                }) else {
                    return Ok(value);
                };
                if remaining.as_secs() == 0 {
                    return Ok(value);
                }
                Some(remaining)
            }
            _ => return Ok(value),
        };
        let Some((route, grant)) = web_task.route.as_ref().zip(web_task.stream_grant.as_ref())
        else {
            return Ok(value);
        };
        let Some(inventory) = self.nodes[node].fresh(now).filter(|inventory| {
            inventory.run.run_id == route.runtime_id && inventory.run.generation == route.generation
        }) else {
            return Ok(value);
        };
        // Legacy nodes remove their stream as soon as they return a terminal
        // receipt, so only upgraded nodes may advertise a post-terminal read.
        if self.nodes[node].endpoint.as_ref() != Some(&route.target)
            || (remaining.is_some() && !inventory.stream_follow)
        {
            return Ok(value);
        }
        let seconds = web::unix_seconds().ok_or(TaskError::Unavailable)?;
        let binding = web::StreamBinding {
            task: id,
            attempt: route.attempt_id,
            run: &inventory.run,
            target: &route.target,
            browser: &web_task.browser_endpoint_id,
        };
        let ttl = remaining.map_or(web::STREAM_TICKET_TTL, |remaining| {
            remaining.as_secs().min(web::STREAM_TICKET_TTL)
        });
        let (ticket, expires) = binding.issue_until(&grant.key, seconds + ttl);
        let format = |time| {
            chrono::DateTime::from_timestamp(time as i64, 0)
                .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                .ok_or(TaskError::Unavailable)
        };
        if remaining.is_none() {
            value["state"] = json!("running");
        }
        let read_modes: &[&str] = if inventory.stream_follow {
            &["stream", "stream_follow"]
        } else {
            &["stream"]
        };
        value["stream_route"] = json!({"attempt_id":route.attempt_id, "runtime_id":inventory.run.run_id,
            "generation":inventory.run.generation, "alpn":route.alpn, "target":route.target, "ticket":ticket,
            "read_modes":read_modes,
            "server_time":format(seconds)?, "expires_at":format(expires)?});
        Ok(value)
    }

    pub fn cancel_web(&mut self, id: Uuid, now: Instant) -> Result<Value, TaskError> {
        self.web_task(id)?;
        if !self.cancel_archived_wait(id)? {
            self.request_cancel(id, now)?;
        }
        self.web_task(id)
    }

    pub fn cancel(&mut self, id: Uuid, now: Instant) -> Result<Value, String> {
        self.task_with_archive(id)?;
        if !self
            .cancel_archived_wait(id)
            .map_err(|error| error.to_string())?
        {
            self.request_cancel(id, now)
                .map_err(|error| error.to_string())?;
        }
        self.task_with_archive(id)
    }

    fn request_cancel(&mut self, id: Uuid, now: Instant) -> Result<(), TaskError> {
        if self
            .tasks
            .get(&id)
            .is_some_and(|task| matches!(task.state, State::Queued))
        {
            return self.finish_waiting(
                id,
                State::Cancelled {
                    execution_started: false,
                },
                now,
            );
        }
        if let Some(task) = self.tasks.get_mut(&id) {
            if let State::Dispatched { .. } = task.state {
                task.cancel_requested = true;
            }
        }
        Ok(())
    }

    pub fn cancellation_pending(&self, id: Uuid) -> bool {
        self.tasks.get(&id).is_some_and(|task| {
            task.cancel_requested && matches!(task.state, State::Dispatched { .. })
        })
    }

    fn record_terminal(&self, id: Uuid) {
        let Some(journal) = &self.admissions else {
            return;
        };
        if self.tasks.get(&id).is_none_or(|task| task.web.is_none()) {
            return;
        }
        let stored = (|| {
            let mut entry = journal
                .read(id)?
                .ok_or_else(|| std::io::Error::other("missing admission"))?;
            let mut value = self.task(id).map_err(std::io::Error::other)?;
            if value.get("result_route").is_some() {
                value["result_route"] = Value::Null;
            }
            entry.terminal = Some(value);
            entry.phase = None;
            journal.write(id, &entry)
        })();
        if stored.is_err() {
            eprintln!("无法保存网页任务终态，保留待对账记录。task_id={id}");
        }
    }

    pub fn task_with_archive(&self, id: Uuid) -> Result<Value, String> {
        if self.tasks.contains_key(&id) {
            return self.task(id);
        }
        self.web_task(id).map_err(|error| error.to_string())
    }

    pub fn task(&self, id: Uuid) -> Result<Value, String> {
        let task = self.tasks.get(&id).ok_or("未找到该任务。")?;
        let mut value = serde_json::to_value(&task.state).map_err(|error| error.to_string())?;
        if let Some(node) = value["node"].as_u64() {
            value["node"] = json!(self.nodes[node as usize].config.id);
        }
        value["task_id"] = json!(id);
        value["plan"] = json!(task.plan);
        if self.cancellation_pending(id) {
            value["state"] = json!("cancelling");
        }
        value["execution_state"] = json!(match task.state {
            State::Succeeded { .. }
            | State::Cancelled {
                execution_started: true,
            } => "executed",
            State::Queued
            | State::Failed { .. }
            | State::Cancelled {
                execution_started: false,
            } => "not_executed",
            State::Dispatched { .. } | State::OutcomeUnknown { .. } => "unknown",
        });
        if let Some(error) = &task.retry_detail {
            value["last_retry"] = json!(error);
        }
        if let (Some(web_task), State::Succeeded { node, .. }) = (&task.web, &task.state) {
            let now = Instant::now();
            let route = web_task.route.as_ref().filter(|route| {
                task.finished.is_some_and(|finished| {
                    now.saturating_duration_since(finished) < web::RESULT_TTL
                }) && self.run(*node, now).is_some_and(|run| {
                    run.run_id == route.runtime_id && run.generation == route.generation
                }) && self.nodes[*node].endpoint.as_ref() == Some(&route.target)
            });
            value["output"]["answer"]
                .as_object_mut()
                .ok_or("节点回答用量格式无效。")?
                .remove("text");
            value["output"]["answer"]
                .as_object_mut()
                .expect("answer object")
                .remove("reasoning_text");
            value["result_route"] = json!(route);
        }
        Ok(value)
    }

    pub fn status(&self, now: Instant) -> Value {
        let nodes: Vec<_> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let active = self.active_count(index);
                json!({
                    "id": node.config.id,
                    "draining": node.draining,
                    "active_tasks": active,
                    "drained": node.draining && active == 0,
                    "prewarm_plan": self.prewarm_for(index),
                    "plans": node.config.plans.iter().cloned().chain(self.catalog.models.iter().filter(|model| model.enabled && node.accept_published_models).map(|model| model.plan.clone())).collect::<std::collections::BTreeSet<_>>(),
                    "accepts_published_models": node.accept_published_models,
                    "inventory": node.fresh(now),
                    "iroh_endpoint": node.fresh(now).and(node.endpoint.as_ref()),
                    "last_error": node.last_error,
                })
            })
            .collect();
        json!({
            "model_registration": self.registration_mode,
            "nodes": nodes,
            "published_models": self.catalog_rows(now),
            "queued": self.queued.len(),
            "dispatched": self.tasks.values().filter(|task| matches!(task.state, State::Dispatched { .. })).count(),
        })
    }

    pub fn dispatch(&mut self, now: Instant) -> Vec<Dispatch> {
        self.tasks.retain(|_, task| {
            task.finished
                .is_none_or(|finished| now.duration_since(finished) < RESULT_TTL)
        });
        self.refresh_preparations(now);
        let mut dispatches = Vec::new();
        for _ in 0..self.queued.len() {
            let id = self.queued.pop_front().expect("queued task");
            match self.reconcile_waiting_terminal(id) {
                Ok(true) => continue,
                Ok(false) => (),
                Err(_) => {
                    self.tasks.get_mut(&id).expect("queued task").retry_detail =
                        Some("正在核对并安全保存原任务状态，任务尚未发送。".into());
                    self.queued.push_back(id);
                    continue;
                }
            }
            if !self.poll_prepare_wait(id, now) {
                continue;
            }
            let task = &self.tasks[&id];
            if task.web.is_none() && now.duration_since(task.queued_at) >= QUEUE_TTL {
                let task = self.tasks.get_mut(&id).unwrap();
                task.state = State::Failed {
                    error: "等待可用节点或容量超时。".into(),
                };
                task.finished = Some(now);
                self.record_terminal(id);
            } else if let Some((node, cold)) =
                self.choose_node(&task.plan, now, task.web.is_some(), |_, inventory| {
                    (task.prepare_wait != PreparationWait::Verified
                        || Node::confirmed_disk(inventory, &task.plan).is_some())
                        && task.web.as_ref().is_none_or(|web| {
                            let capabilities = Node::capabilities(inventory, &task.plan);
                            web.mode.is_none_or(|mode| capabilities.supports(mode))
                                && (web.streaming.is_none() || capabilities.streaming)
                        })
                })
            {
                let stream_mode = task.web.as_ref().and_then(|web| web.streaming);
                let streaming = stream_mode.and_then(web::StreamGrant::new);
                if stream_mode.is_some() && streaming.is_none() {
                    self.queued.push_back(id);
                    continue;
                }
                let attempt = Uuid::new_v4();
                if self.mark_before_dispatch(id).is_err() {
                    self.tasks.get_mut(&id).expect("queued task").retry_detail =
                        Some("正在等待安全保存派发状态，任务尚未发送。".into());
                    self.queued.push_back(id);
                    continue;
                }
                let target = self.nodes[node].endpoint.clone();
                let run = self
                    .run(node, now)
                    .expect("selected node has fresh inventory")
                    .clone();
                let task = self.tasks.get_mut(&id).unwrap();
                let web = task.web.as_mut().map(|task| {
                    task.stream_grant = streaming.clone();
                    task.stream_started = false;
                    task.stream_node = Some(node);
                    let ticket = Uuid::new_v4();
                    task.route = Some(WebRoute {
                        target: target.expect("selected web node has an endpoint"),
                        runtime_id: run.run_id,
                        generation: run.generation,
                        attempt_id: attempt,
                        ticket,
                        alpn: web::ALPN,
                    });
                    web::Grant {
                        browser_endpoint_id: task.browser_endpoint_id.clone(),
                        ticket,
                    }
                });
                task.state = State::Dispatched { node, cold };
                task.retry_detail = None;
                dispatches.push(Dispatch {
                    id,
                    node,
                    plan: task.plan.clone(),
                    prompt: task.prompt.clone(),
                    attempt,
                    web,
                    streaming,
                    mode: task.web.as_ref().and_then(|web| web.mode),
                });
            } else {
                self.queued.push_back(id);
            }
        }
        dispatches
    }

    fn choose_node(
        &self,
        plan: &str,
        now: Instant,
        require_web: bool,
        eligible: impl Fn(&str, &Inventory) -> bool,
    ) -> Option<(usize, bool)> {
        let mut warm = None;
        let mut cold = None;
        for (index, node) in self.nodes.iter().enumerate() {
            if node.draining
                || (require_web && node.endpoint.is_none())
                || !node.allows_plan(plan)
                || node
                    .retry_after
                    .get(plan)
                    .is_some_and(|retry_at| *retry_at > now)
            {
                continue;
            }
            let Some(snapshot) = node.fresh(now) else {
                continue;
            };
            if !node.has_assets(snapshot, plan) || !eligible(&node.config.id, snapshot) {
                continue;
            }
            let dispatched = self
                .tasks
                .values()
                .filter(
                    |task| matches!(task.state, State::Dispatched { node, .. } if node == index),
                )
                .count();
            if dispatched >= node.config.max_dispatched {
                continue;
            }
            if let Some(model) = snapshot.models.iter().find(|model| model.plan == plan) {
                if model.instance.phase != "ready"
                    || model.unloading
                    || model.calibration_error.is_some()
                {
                    continue;
                }
                let unobserved = self
                    .tasks
                    .iter()
                    .filter(|(id, active)| {
                        matches!(active.state, State::Dispatched { node, .. } if node == index)
                            && active.plan == plan
                            && !model.active_task_ids.contains(id)
                    })
                    .count();
                let free = model
                    .slots_total
                    .saturating_sub(model.slots_used.saturating_add(unobserved));
                if free > 0 && warm.is_none_or(|(_, best)| free > best) {
                    warm = Some((index, free));
                }
                continue;
            }
            let cold_in_progress = self.tasks.values().any(|active| {
                matches!(active.state, State::Dispatched { node, cold: true } if node == index)
                    && !snapshot
                        .models
                        .iter()
                        .any(|model| model.plan == active.plan && model.instance.phase == "ready")
            });
            if cold_in_progress {
                continue;
            }
            // Raw headroom only ranks candidates. The node performs admission,
            // including its per-GPU reservation ledger and model estimate.
            let headroom = snapshot.gpus.iter().filter_map(|gpu| gpu.free_bytes).max();
            if let Some(headroom) = headroom.filter(|bytes| *bytes > 0) {
                if cold.is_none_or(|(_, best)| headroom > best) {
                    cold = Some((index, headroom));
                }
            }
        }
        warm.map(|(index, _)| (index, false))
            .or_else(|| cold.map(|(index, _)| (index, true)))
    }

    pub fn complete(&mut self, id: Uuid, result: Result<Output, Failure>, now: Instant) {
        let Some(task) = self.tasks.get_mut(&id) else {
            return;
        };
        let State::Dispatched { node, .. } = task.state else {
            return;
        };
        task.state = match result {
            Ok(output) => State::Succeeded { node, output },
            Err(Failure::Cancelled { execution_started }) => State::Cancelled { execution_started },
            Err(Failure::Retry(_) | Failure::Rejected(_)) if task.cancel_requested => {
                State::Cancelled {
                    execution_started: false,
                }
            }
            Err(Failure::Retry(error))
                if task.web.is_some()
                    || (now.duration_since(task.queued_at) < QUEUE_TTL
                        && self.queued.len() < MAX_QUEUED) =>
            {
                self.nodes[node]
                    .retry_after
                    .insert(task.plan.clone(), now + RETRY_DELAY);
                task.retry_detail = Some(error);
                if let Some(web) = &mut task.web {
                    web.route = None;
                }
                if let (Some(journal), Some(web)) = (&self.admissions, &task.web) {
                    if journal
                        .write(
                            id,
                            &Admission {
                                request_sha256: web.request_sha256.clone(),
                                terminal: None,
                                phase: Some(AdmissionPhase::Queued),
                            },
                        )
                        .is_err()
                    {
                        task.retry_detail =
                            Some("任务确认未执行，正在等待安全保存排队状态。".into());
                    }
                }
                self.queued.push_back(id);
                State::Queued
            }
            Err(Failure::Retry(error) | Failure::Rejected(error)) => State::Failed { error },
            Err(Failure::Unknown(error)) => State::OutcomeUnknown { node, error },
        };
        if !matches!(task.state, State::Queued) {
            task.finished = Some(now);
            self.record_terminal(id);
        }
    }
}

impl Node {
    fn allows_plan(&self, plan: &str) -> bool {
        self.config.plans.iter().any(|entry| entry == plan) || self.accept_published_models
    }

    fn capabilities(inventory: &Inventory, plan: &str) -> web::ModelCapabilities {
        inventory
            .plan_capabilities
            .get(plan)
            .cloned()
            .unwrap_or_else(|| {
                if inventory.streaming_plans.iter().any(|entry| entry == plan) {
                    web::ModelCapabilities {
                        streaming: true,
                        supported_modes: vec![web::Mode::Normal, web::Mode::Thinking],
                    }
                } else {
                    web::ModelCapabilities::default()
                }
            })
    }

    fn has_assets(&self, inventory: &Inventory, plan: &str) -> bool {
        inventory.plan_assets.as_ref().map_or_else(
            || {
                !self.prepare_plans.iter().any(|entry| entry == plan)
                    && !self.source_plans.contains_key(plan)
            },
            |assets| assets.get(plan) == Some(&true),
        )
    }

    fn fresh(&self, now: Instant) -> Option<&Inventory> {
        self.snapshot
            .as_ref()
            .filter(|(sampled_at, _)| now.duration_since(*sampled_at) < INVENTORY_TTL)
            .map(|(_, snapshot)| snapshot)
    }
}

#[cfg(test)]
pub(crate) fn test_source(model: &str, variant: &str) -> Value {
    let hash = "a".repeat(64);
    json!({"schema_version":1,"model":{"size_bytes":32,"sha256":hash,"url":"https://artifacts.invalid/m.gguf"},
        "runtime_files":{"llama-server":{"size_bytes":32,"sha256":hash,"url":"https://artifacts.invalid/llama-server"}},
        "plan":{"schema_version":1,"model_id":model,"variant_id":variant,"runtime_id":"runtime","model_file":"m.gguf", "model_sha256":hash,"runtime_files":{"llama-server":hash},"context_tokens":512,"cpu_threads":4,"gpu_layers":2,"vram_mib":512,"memory_mib":1024}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_node_link::local_node::{Gpu, Instance, Model};

    fn node(id: &str) -> NodeConfig {
        NodeConfig {
            id: id.into(),
            plans: vec!["qwen".into(), "other".into()],
            max_dispatched: usize::MAX,
        }
    }

    fn inventory(free: u64, models: Vec<Model>) -> Inventory {
        Inventory {
            run: Run {
                installation_id: Uuid::new_v4(),
                generation: 1,
                run_id: Uuid::new_v4(),
            },
            models,
            plan_assets: None,
            streaming_plans: vec![],
            plan_capabilities: BTreeMap::new(),
            stream_follow: false,
            gpus: vec![Gpu {
                index: 0,
                name: "test".into(),
                uuid: None,
                free_bytes: Some(free),
                total_bytes: None,
            }],
        }
    }

    fn model(slots_used: usize, active_task_ids: Vec<Uuid>) -> Model {
        Model {
            plan: "qwen".into(),
            instance: Instance {
                instance_id: Uuid::new_v4(),
                phase: "ready".into(),
            },
            active_task_ids,
            slots_used,
            slots_total: 4,
            unloading: false,
            calibration_error: None,
            load_duration_ms: None,
            gpu_count: None,
        }
    }

    fn enqueue(scheduler: &mut Scheduler, plan: &str, now: Instant) -> Uuid {
        let id = Uuid::new_v4();
        scheduler
            .submit(id, plan.into(), "hello".into(), now)
            .unwrap();
        id
    }

    #[test]
    fn warm_beats_cold_and_ready_slots_are_claimed_without_double_counting() {
        let mut scheduler = Scheduler::new([node("cold"), node("warm")]);
        let now = Instant::now();
        scheduler.update(0, Ok(inventory(100, vec![])), now);
        scheduler.update(1, Ok(inventory(2, vec![model(2, vec![])])), now);
        let first = enqueue(&mut scheduler, "qwen", now);
        let second = enqueue(&mut scheduler, "qwen", now);
        let third = enqueue(&mut scheduler, "qwen", now);
        let dispatched = scheduler.dispatch(now);
        assert_eq!(
            dispatched
                .iter()
                .map(|job| (job.id, job.node))
                .collect::<Vec<_>>(),
            [(first, 1), (second, 1), (third, 0)]
        );

        scheduler.update(0, Err("offline".into()), now);
        scheduler.update(
            1,
            Ok(inventory(1, vec![model(3, vec![first, second])])),
            now,
        );
        let fourth = enqueue(&mut scheduler, "qwen", now);
        let fifth = enqueue(&mut scheduler, "qwen", now);
        let dispatched = scheduler.dispatch(now);
        assert_eq!(dispatched.len(), 1);
        assert_eq!((dispatched[0].id, dispatched[0].node), (fourth, 1));
        assert_eq!(scheduler.task(fifth).unwrap()["state"], "queued");
    }

    #[test]
    fn cold_admission_is_serialized_and_stale_inventory_expires() {
        let mut scheduler = Scheduler::new([node("test")]);
        let now = Instant::now();
        scheduler.update(0, Ok(inventory(10, vec![])), now);
        let first = enqueue(&mut scheduler, "qwen", now);
        let second = enqueue(&mut scheduler, "other", now);
        assert_eq!(scheduler.dispatch(now)[0].id, first);
        assert!(scheduler.dispatch(now).is_empty());
        scheduler.complete(first, Err(Failure::Rejected("missing".into())), now);
        assert!(scheduler.dispatch(now + INVENTORY_TTL).is_empty());
        assert_eq!(scheduler.task(second).unwrap()["state"], "queued");
        assert!(scheduler.dispatch(now + QUEUE_TTL).is_empty());
        assert_eq!(scheduler.task(second).unwrap()["state"], "failed");
    }

    #[test]
    fn capacity_refusal_can_move_to_another_node_but_unknown_result_is_not_replayed() {
        let mut scheduler = Scheduler::new([node("largest"), node("alternate")]);
        let now = Instant::now();
        scheduler.update(0, Ok(inventory(100, vec![])), now);
        scheduler.update(1, Ok(inventory(20, vec![])), now);
        let id = enqueue(&mut scheduler, "qwen", now);
        assert_eq!(scheduler.dispatch(now)[0].node, 0);
        scheduler.complete(id, Err(Failure::Retry("capacity".into())), now);
        let next = scheduler.dispatch(now);
        assert_eq!(next.len(), 1);
        assert_eq!((next[0].id, next[0].node), (id, 1));
        scheduler.complete(id, Err(Failure::Unknown("lost".into())), now);
        assert!(scheduler.dispatch(now + RETRY_DELAY).is_empty());
        assert_eq!(scheduler.task(id).unwrap()["state"], "outcome_unknown");
        assert_eq!(
            scheduler
                .submit(id, "qwen".into(), "hello".into(), now)
                .unwrap()["state"],
            "outcome_unknown"
        );
        assert!(scheduler
            .submit(id, "qwen".into(), "other prompt".into(), now)
            .is_err());
    }

    #[test]
    fn web_route_follows_selected_runtime_and_requires_a_live_endpoint() {
        use platform_node_link::local_node::Answer;
        let now = Instant::now();
        let mut scheduler = Scheduler::new([node("gpu-1"), node("gpu-2")]);
        let target = |digit: &str| web::Target {
            endpoint_id: digit.repeat(64),
            relay_url: "https://relay.example.invalid/".into(),
        };
        let warm = inventory(20, vec![model(0, vec![])]);
        scheduler.update_remote(0, warm.clone(), None, now);
        assert!(!scheduler.web_plan_available("qwen", now));
        let cold = inventory(100, vec![]);
        scheduler.update_remote(1, cold.clone(), Some(target("b")), now);
        assert!(scheduler.web_plan_available("qwen", now));
        assert!(!scheduler.web_plan_available("unmapped", now));
        assert!(!scheduler.web_plan_available("qwen", now + INVENTORY_TTL));
        let submit = |scheduler: &mut Scheduler| {
            let id = Uuid::new_v4();
            scheduler
                .submit_web(id, "qwen".into(), "hello".into(), web_identity("c"), now)
                .unwrap();
            id
        };
        let first = submit(&mut scheduler);
        assert_eq!(scheduler.dispatch(now)[0].node, 1);
        scheduler.complete(first, Err(Failure::Retry("capacity".into())), now);
        assert!(scheduler.dispatch(now).is_empty());

        scheduler.update_remote(0, warm.clone(), Some(target("a")), now);
        let dispatch = scheduler.dispatch(now).pop().unwrap();
        assert_eq!((dispatch.id, dispatch.node), (first, 0));
        assert!(scheduler.task(first).unwrap().get("result_route").is_none());
        scheduler.complete(
            first,
            Ok(Output {
                task_id: first,
                instance_id: Uuid::new_v4(),
                answer: Answer {
                    text: String::new(),
                    reasoning_text: None,
                    input_tokens: Some(3),
                    output_tokens: Some(1),
                    generation_duration_ms: Some(125),
                    tokens_per_second: Some(8.0),
                    stop_reason: None,
                    usage_status: None,
                },
            }),
            now,
        );
        let completed = scheduler.task(first).unwrap();
        assert_eq!(completed["output"]["answer"]["generation_duration_ms"], 125);
        assert_eq!(completed["output"]["answer"]["tokens_per_second"], 8.0);
        assert_eq!(
            completed["result_route"]["attempt_id"],
            json!(dispatch.attempt)
        );
        assert_eq!(
            completed["result_route"]["target"]["endpoint_id"],
            "a".repeat(64)
        );
        assert_eq!(
            completed["result_route"]["runtime_id"],
            json!(warm.run.run_id)
        );
        assert!(completed["output"]["answer"].get("text").is_none());
        assert!(scheduler
            .submit_web(first, "qwen".into(), "hello".into(), web_identity("d"), now)
            .is_err());

        let mut restarted = warm.clone();
        restarted.run.generation += 1;
        restarted.run.run_id = Uuid::new_v4();
        scheduler.update_remote(0, restarted, Some(target("d")), now);
        assert!(scheduler.check_remote_run(0, &warm.run, now).is_err());
        assert!(scheduler.task(first).unwrap()["result_route"].is_null());
        scheduler.update(0, Err("offline".into()), now);
        let later = now + RETRY_DELAY;
        scheduler.update_remote(1, cold, Some(target("b")), later);
        let second = submit(&mut scheduler);
        let next = scheduler.dispatch(later).pop().unwrap();
        assert_eq!((next.id, next.node), (second, 1));
    }

    mod central_source;
    mod preparation;

    fn web_identity(digit: &str) -> WebIdentity {
        WebIdentity {
            endpoint_id: digit.repeat(64),
            platform_model: None,
        }
    }

    fn streaming_identity() -> WebIdentity {
        WebIdentity {
            endpoint_id: "c".repeat(64),
            platform_model: Some((
                web::STREAM_PILOT_MODEL.into(),
                web::STREAM_PILOT_VARIANT.into(),
            )),
        }
    }

    fn streaming_task(
        follow: bool,
        now: Instant,
    ) -> (Scheduler, Uuid, Dispatch, Inventory, web::Target) {
        let mut scheduler = Scheduler::new([node("gpu-2")]);
        let mut inventory = inventory(20, vec![model(0, vec![])]);
        inventory.streaming_plans = vec!["qwen".into()];
        inventory.stream_follow = follow;
        let target = web::Target {
            endpoint_id: "a".repeat(64),
            relay_url: "https://relay.example.invalid/".into(),
        };
        scheduler.update_remote(0, inventory.clone(), Some(target.clone()), now);
        let id = Uuid::new_v4();
        scheduler
            .submit_web_mode(
                id,
                "qwen".into(),
                "hello".into(),
                streaming_identity(),
                Some(web::Mode::Normal),
                now,
            )
            .unwrap();
        let dispatch = scheduler.dispatch(now).pop().unwrap();
        assert!(scheduler
            .web_snapshot(id, now)
            .unwrap()
            .get("stream_route")
            .is_none());
        scheduler.stream_started(id, dispatch.attempt);
        (scheduler, id, dispatch, inventory, target)
    }

    fn successful_output(id: Uuid) -> Output {
        Output {
            task_id: id,
            instance_id: Uuid::new_v4(),
            answer: platform_node_link::local_node::Answer {
                text: String::new(),
                reasoning_text: None,
                input_tokens: Some(3),
                output_tokens: Some(8),
                generation_duration_ms: Some(100),
                tokens_per_second: Some(80.0),
                stop_reason: None,
                usage_status: None,
            },
        }
    }

    #[test]
    fn guarded_completion_keeps_unknown_usage_and_does_not_retry_the_task() {
        let now = Instant::now();
        let (mut scheduler, id, dispatch, _, _) = streaming_task(true, now);
        let mut output = successful_output(id);
        output.answer.text = "accepted partial answer".into();
        output.answer.reasoning_text = Some("accepted partial reasoning".into());
        output.answer.input_tokens = None;
        output.answer.output_tokens = None;
        output.answer.generation_duration_ms = None;
        output.answer.tokens_per_second = None;
        output.answer.stop_reason = Some("repetition".into());
        output.answer.usage_status = Some("unknown".into());
        scheduler.complete(id, Ok(output), now);
        let terminal = scheduler.web_snapshot(id, now).unwrap();
        assert_eq!(terminal["state"], "succeeded");
        assert_eq!(terminal["execution_state"], "executed");
        let answer = &terminal["output"]["answer"];
        assert_eq!(answer["stop_reason"], "repetition");
        assert_eq!(answer["usage_status"], "unknown");
        assert!(answer["input_tokens"].is_null());
        assert!(answer["output_tokens"].is_null());
        assert!(answer.get("text").is_none());
        assert!(answer.get("reasoning_text").is_none());
        assert_eq!(
            terminal["result_route"]["attempt_id"],
            json!(dispatch.attempt)
        );
        assert!(scheduler.dispatch(now + RETRY_DELAY).is_empty());
        let repeated = scheduler
            .submit_web_mode(
                id,
                "qwen".into(),
                "hello".into(),
                streaming_identity(),
                Some(web::Mode::Normal),
                now,
            )
            .unwrap();
        assert_eq!(repeated["state"], "succeeded");
        assert_eq!(repeated["output"]["answer"]["stop_reason"], "repetition");
    }

    #[test]
    fn stream_read_modes_follow_the_selected_node_and_legacy_completion_stays_legacy() {
        let now = Instant::now();
        for follow in [false, true] {
            let (mut scheduler, id, dispatch, _, _) = streaming_task(follow, now);
            let live = scheduler.web_snapshot(id, now).unwrap();
            assert_eq!(live["state"], "running");
            assert_eq!(live["stream_route"]["attempt_id"], json!(dispatch.attempt));
            assert_eq!(
                live["stream_route"]["read_modes"],
                if follow {
                    json!(["stream", "stream_follow"])
                } else {
                    json!(["stream"])
                }
            );
            scheduler.complete(id, Ok(successful_output(id)), now);
            let done = scheduler.web_snapshot(id, now).unwrap();
            assert_eq!(done["state"], "succeeded");
            assert_eq!(done["execution_state"], "executed");
            assert_eq!(done.get("stream_route").is_some(), follow);
            assert!(done["result_route"].is_object());
        }
    }

    #[test]
    fn terminal_stream_resume_is_bounded_and_preserves_task_attempt_and_idempotency() {
        let now = Instant::now();
        let (mut scheduler, id, dispatch, inventory, target) = streaming_task(true, now);
        scheduler.complete(id, Ok(successful_output(id)), now);
        let later = now + Duration::from_secs(119);
        scheduler.update_remote(0, inventory.clone(), Some(target.clone()), later);
        let first = scheduler.web_snapshot(id, later).unwrap();
        let second = scheduler.web_snapshot(id, later).unwrap();
        assert_eq!(first["state"], "succeeded");
        assert_eq!(first["stream_route"]["attempt_id"], json!(dispatch.attempt));
        assert_ne!(
            first["stream_route"]["ticket"],
            second["stream_route"]["ticket"]
        );
        let ticket = first["stream_route"]["ticket"].as_str().unwrap();
        let expires: u64 = ticket.split('.').nth(1).unwrap().parse().unwrap();
        let server_time = chrono::DateTime::parse_from_rfc3339(
            first["stream_route"]["server_time"].as_str().unwrap(),
        )
        .unwrap()
        .timestamp() as u64;
        assert_eq!(expires - server_time, 1);
        let retried = scheduler
            .submit_web_mode(
                id,
                "qwen".into(),
                "hello".into(),
                streaming_identity(),
                Some(web::Mode::Normal),
                later,
            )
            .unwrap();
        assert_eq!(retried["state"], "succeeded");
        assert_eq!(
            retried["result_route"]["attempt_id"],
            json!(dispatch.attempt)
        );
        assert!(scheduler.dispatch(later).is_empty());
        assert!(matches!(
            scheduler.submit_web_mode(
                id,
                "qwen".into(),
                "changed".into(),
                streaming_identity(),
                Some(web::Mode::Normal),
                later
            ),
            Err(TaskError::Conflict)
        ));
        let expired = now + web::RESULT_TTL;
        scheduler.update_remote(0, inventory, Some(target), expired);
        let done = scheduler.web_snapshot(id, expired).unwrap();
        assert_eq!(done["state"], "succeeded");
        assert!(done.get("stream_route").is_none());
    }

    #[test]
    fn stream_resume_rejects_offline_endpoints_and_old_runtime_generations() {
        let now = Instant::now();
        let (mut scheduler, id, _, inventory, target) = streaming_task(true, now);
        scheduler.complete(id, Ok(successful_output(id)), now);
        assert!(scheduler
            .web_snapshot(id, now + INVENTORY_TTL)
            .unwrap()
            .get("stream_route")
            .is_none());
        scheduler.update(0, Err("offline".into()), now);
        assert!(scheduler
            .web_snapshot(id, now)
            .unwrap()
            .get("stream_route")
            .is_none());
        let mut changed_target = target.clone();
        changed_target.endpoint_id = "b".repeat(64);
        scheduler.update_remote(0, inventory.clone(), Some(changed_target), now);
        assert!(scheduler
            .web_snapshot(id, now)
            .unwrap()
            .get("stream_route")
            .is_none());
        let mut new_run = inventory.clone();
        new_run.run.run_id = Uuid::new_v4();
        scheduler.update_remote(0, new_run, Some(target.clone()), now);
        assert!(scheduler
            .web_snapshot(id, now)
            .unwrap()
            .get("stream_route")
            .is_none());
        let mut new_generation = inventory;
        new_generation.run.generation += 1;
        scheduler.update_remote(0, new_generation, Some(target), now);
        assert!(scheduler
            .web_snapshot(id, now)
            .unwrap()
            .get("stream_route")
            .is_none());
    }

    #[test]
    fn cancellation_confirmation_allows_reading_existing_deltas_without_restarting_execution() {
        let now = Instant::now();
        let (mut scheduler, id, dispatch, _, _) = streaming_task(true, now);
        scheduler.cancel_web(id, now).unwrap();
        let cancelling = scheduler.web_snapshot(id, now).unwrap();
        assert_eq!(cancelling["state"], "cancelling");
        assert!(cancelling.get("stream_route").is_none());
        scheduler.complete(
            id,
            Err(Failure::Cancelled {
                execution_started: true,
            }),
            now,
        );
        let cancelled = scheduler.web_snapshot(id, now).unwrap();
        assert_eq!(cancelled["state"], "cancelled");
        assert_eq!(cancelled["execution_state"], "executed");
        assert_eq!(
            cancelled["stream_route"]["attempt_id"],
            json!(dispatch.attempt)
        );
        assert!(cancelled.get("result_route").is_none());
        assert!(scheduler.dispatch(now).is_empty());
    }

    #[test]
    fn failed_reads_stay_failed_and_unconfirmed_outcomes_do_not_claim_finished_streams() {
        let now = Instant::now();
        let (mut scheduler, id, _, _, _) = streaming_task(true, now);
        scheduler.complete(id, Err(Failure::Rejected("rejected".into())), now);
        let failed = scheduler.web_snapshot(id, now).unwrap();
        assert_eq!(failed["state"], "failed");
        assert!(failed.get("stream_route").is_some());
        let (mut scheduler, id, _, _, _) = streaming_task(true, now);
        scheduler.complete(id, Err(Failure::Unknown("disconnected".into())), now);
        let unknown = scheduler.web_snapshot(id, now).unwrap();
        assert_eq!(unknown["state"], "outcome_unknown");
        assert!(unknown.get("stream_route").is_none());
    }

    #[test]
    fn scheduler_restart_preserves_receipt_without_inventing_read_grants() {
        let now = Instant::now();
        let root = std::env::temp_dir().join(format!("compute-stream-receipt-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let (mut scheduler, id, _, _, _) = streaming_task(true, now);
        let journal = Journal::open(&root).unwrap();
        journal
            .write(
                id,
                &Admission {
                    request_sha256: scheduler.tasks[&id]
                        .web
                        .as_ref()
                        .unwrap()
                        .request_sha256
                        .clone(),
                    terminal: None,
                    phase: None,
                },
            )
            .unwrap();
        scheduler.admissions = Some(journal);
        scheduler.complete(id, Ok(successful_output(id)), now);
        let mut restarted =
            Scheduler::new([node("gpu-2")]).with_admissions(Journal::open(&root).unwrap());
        let archived = restarted.web_snapshot(id, now).unwrap();
        assert_eq!(archived["state"], "succeeded");
        assert!(archived.get("stream_route").is_none());
        assert!(archived["result_route"].is_null());
        let retry = restarted
            .submit_web_mode(
                id,
                "qwen".into(),
                "hello".into(),
                streaming_identity(),
                Some(web::Mode::Normal),
                now,
            )
            .unwrap();
        assert_eq!(retry["state"], "succeeded");
        assert!(restarted.dispatch(now).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dispatched_cancel_waits_for_execution_evidence() {
        let now = Instant::now();
        for (outcome, state, execution) in [
            (
                Failure::Cancelled {
                    execution_started: false,
                },
                "cancelled",
                "not_executed",
            ),
            (
                Failure::Cancelled {
                    execution_started: true,
                },
                "cancelled",
                "executed",
            ),
            (
                Failure::Unknown("node disconnected".into()),
                "outcome_unknown",
                "unknown",
            ),
        ] {
            let mut scheduler = Scheduler::new([node("gpu-2")]);
            scheduler.update_remote(
                0,
                inventory(100, vec![]),
                Some(web::Target {
                    endpoint_id: "a".repeat(64),
                    relay_url: "https://relay.example.invalid/".into(),
                }),
                now,
            );
            let id = Uuid::new_v4();
            scheduler
                .submit_web(id, "qwen".into(), "hello".into(), web_identity("c"), now)
                .unwrap();
            assert_eq!(scheduler.dispatch(now)[0].id, id);
            let pending = scheduler.cancel_web(id, now).unwrap();
            assert_eq!(pending["state"], "cancelling");
            assert_eq!(pending["execution_state"], "unknown");
            scheduler.complete(id, Err(outcome), now);
            let terminal = scheduler.cancel_web(id, now).unwrap();
            assert_eq!(terminal["state"], state);
            assert_eq!(terminal["execution_state"], execution);
            assert!(scheduler.dispatch(now).is_empty());
        }
    }
}
