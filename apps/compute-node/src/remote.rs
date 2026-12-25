use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::File,
    io::Read,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{local_model, private_fs, pull, state::Paths, web_result};
use nvml_wrapper::Nvml;
use platform_node_link::{
    local_node::{Answer, Failure, Gpu, Inventory, LocalNode, Output, PullOutcome},
    receive, send, tls, web, Heartbeat, PrepareSource, PrepareState, PrepareStatus,
    PrepareTicketRequest, Reply, Report, FRAME_LIMIT, HEARTBEAT, IO_TIMEOUT, MAX_IN_FLIGHT,
    VERSION,
};
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    signal::unix::{signal, SignalKind},
    sync::{watch, Notify},
    task::JoinSet,
    time::{sleep, timeout},
};

const MAX_INVENTORY_AGE: Duration = Duration::from_secs(18);
const MAX_RUNTIME_TICKETS: u8 = 3;
const RUNTIME_TICKET_WAIT: Duration = Duration::from_secs(120);
const RUNTIME_TICKET_RETRY_COOLDOWN: Duration = Duration::from_secs(10);
type InventorySample = Option<(Instant, Inventory)>;
type SourcePlans = BTreeMap<String, bool>;

mod receive_recipe;
use receive_recipe::Policy;

struct Samples {
    inventory: watch::Receiver<InventorySample>,
    sources: watch::Receiver<Option<SourcePlans>>,
    refresh_inventory: Arc<Notify>,
    policy: Arc<Policy>,
}

// Keep the child and its receipt across scheduler reconnects. Repeated commands
// can only start a new pull after the previous cache was observed on disk and
// removed, or after the operator withdraws the source or restarts connect.
#[derive(Default)]
struct Preparation {
    job: JoinSet<Result<PullOutcome, String>>,
    attempts: HashMap<String, PrepareState>,
    last: Option<PrepareStatus>,
    central: Option<CentralAttempt>,
    ticket_cooldowns: HashMap<String, Instant>,
}

struct CentralAttempt {
    request: PrepareTicketRequest,
    tickets: u8,
    waiting_since: Option<Instant>,
}

impl Preparation {
    fn refresh(
        &mut self,
        sources: Option<&SourcePlans>,
        inventory: Option<&Inventory>,
        policy: &Policy,
    ) {
        if let Some(outcome) = self.job.try_join_next() {
            let last = self.last.as_mut().expect("pull has a plan");
            last.state = match outcome {
                Ok(Ok(PullOutcome::Ready)) => PrepareState::Ready,
                Ok(Ok(PullOutcome::RuntimeTicketRequired)) => match self.central.as_mut() {
                    Some(central) if central.tickets < MAX_RUNTIME_TICKETS => {
                        central.waiting_since = Some(Instant::now());
                        PrepareState::Running
                    }
                    _ => {
                        eprintln!("计划 {} 无法取得可用的环境下载票据。", last.model);
                        self.ticket_cooldowns
                            .insert(last.model.clone(), Instant::now());
                        PrepareState::Failed
                    }
                },
                other => {
                    eprintln!("计划 {} 制品准备失败：{other:?}", last.model);
                    PrepareState::Failed
                }
            };
            self.attempts.insert(last.model.clone(), last.state);
            if last.state != PrepareState::Running {
                self.central = None;
            }
        }
        if self
            .central
            .as_ref()
            .and_then(|central| central.waiting_since)
            .is_some_and(|started| started.elapsed() >= RUNTIME_TICKET_WAIT)
        {
            let last = self.last.as_mut().expect("ticket wait has a plan");
            last.state = PrepareState::Failed;
            self.attempts
                .insert(last.model.clone(), PrepareState::Failed);
            self.ticket_cooldowns
                .insert(last.model.clone(), Instant::now());
            self.central = None;
        }
        self.ticket_cooldowns.retain(|plan, failed| {
            if failed.elapsed() < RUNTIME_TICKET_RETRY_COOLDOWN {
                return true;
            }
            if self.attempts.get(plan) == Some(&PrepareState::Failed) {
                self.attempts.remove(plan);
            }
            if self
                .last
                .as_ref()
                .is_some_and(|status| &status.model == plan && status.state == PrepareState::Failed)
            {
                self.last = None;
            }
            false
        });
        if let Some(sources) = sources {
            let assets = inventory.and_then(|inventory| inventory.plan_assets.as_ref());
            self.attempts.retain(|plan, state| {
                *state == PrepareState::Running
                    || ((sources.contains_key(plan) || policy.admits(plan))
                        && assets.and_then(|assets| assets.get(plan)) != Some(&true))
            });
            if self.last.as_ref().is_some_and(|last| {
                !self.attempts.contains_key(&last.model)
                    && (last.state != PrepareState::Ready
                        || assets.and_then(|assets| assets.get(&last.model)) != Some(&true))
            }) {
                self.last = None;
            }
        }
    }

    fn ticket_request(&self) -> Option<PrepareTicketRequest> {
        self.central
            .as_ref()
            .filter(|central| central.waiting_since.is_some())
            .map(|central| central.request.clone())
    }

    fn advertise(
        &self,
        inventory: &mut Inventory,
        sources: Option<&SourcePlans>,
        policy: &Policy,
    ) -> (Vec<String>, Vec<String>) {
        let Some((sources, assets)) = sources.zip(inventory.plan_assets.as_ref()) else {
            return Default::default();
        };
        let mut plans = Vec::new();
        for (plan, streaming) in sources {
            if plan.starts_with('-') || self.attempts.get(plan) == Some(&PrepareState::Failed) {
                continue;
            }
            plans.push(plan.clone());
            if *streaming
                && assets.get(plan) != Some(&true)
                && !inventory.streaming_plans.contains(plan)
            {
                inventory.streaming_plans.push(plan.clone());
            }
        }
        let central = policy
            .plans()
            .filter(|plan| {
                !sources.contains_key(*plan)
                    && self.attempts.get(*plan) != Some(&PrepareState::Failed)
            })
            .cloned()
            .collect();
        (plans, central)
    }

    fn start(
        &mut self,
        node: &LocalNode,
        plan: String,
        source: Option<PrepareSource>,
        heartbeat: &Heartbeat,
        samples: &Samples,
    ) {
        let assets = heartbeat
            .inventory
            .as_ref()
            .and_then(|inventory| inventory.plan_assets.as_ref());
        let offered = if source.is_some() {
            &heartbeat.prepare_source_plans
        } else {
            &heartbeat.prepare_plans
        };
        if !self.job.is_empty()
            || !local_model::valid_component(&plan)
            || (!offered.contains(&plan)
                && !(source.is_some() && samples.policy.accept_published_models))
            || assets.is_none_or(|assets| assets.get(&plan) == Some(&true))
        {
            return;
        }
        let ticket = source
            .as_ref()
            .is_some_and(|source| pull::has_runtime_ticket(&source.recipe));
        let tickets = match self.ticket_request() {
            Some(waiting)
                if waiting.plan == plan
                    && ticket
                    && source
                        .as_ref()
                        .is_some_and(|source| source.sha256 != waiting.source_sha256) =>
            {
                self.central.as_ref().expect("active central pull").tickets + 1
            }
            Some(_) => return,
            None if self.attempts.contains_key(&plan) => return,
            None => u8::from(ticket),
        };
        self.central = source.as_ref().map(|source| CentralAttempt {
            request: PrepareTicketRequest {
                plan: plan.clone(),
                source_sha256: source.sha256.clone(),
            },
            tickets,
            waiting_since: None,
        });
        self.last = Some(PrepareStatus {
            model: plan.clone(),
            state: PrepareState::Running,
        });
        self.attempts.insert(plan.clone(), PrepareState::Running);
        let node = node.clone();
        let refresh = Arc::clone(&samples.refresh_inventory);
        let policy = Arc::clone(&samples.policy);
        self.job.spawn(async move {
            let received = source.is_some();
            if let Some(source) = source {
                let data_dir = node.data_dir.clone();
                let name = plan.clone();
                tokio::task::spawn_blocking(move || policy.receive(&data_dir, &name, &source))
                    .await
                    .map_err(|error| error.to_string())??;
            }
            let outcome = node.pull(&plan, received).await?;
            if outcome == PullOutcome::Ready {
                refresh.notify_one();
            }
            Ok(outcome)
        });
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    node_id: String,
    scheduler: SocketAddr,
    server_name: String,
    ca_certificate: PathBuf,
    certificate: PathBuf,
    private_key: PathBuf,
    experience_relay_url: Option<String>,
    experience_relay_token_file: Option<PathBuf>,
    #[serde(default)]
    prepare_sources: Policy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelayCredential {
    token: String,
}

pub(super) fn gpu_inventory() -> Result<Vec<Gpu>, String> {
    // Scheduling only needs NVML device identity and memory. The detailed
    // daemon diagnostic also scans system facts and per-process memory.
    let nvml = Nvml::init().map_err(|error| format!("GPU 库存无法初始化 NVML（{error}）。"))?;
    let count = nvml
        .device_count()
        .map_err(|error| format!("读取 GPU 数量失败（{error}）。"))?;
    let mut gpus = Vec::new();
    for index in 0..count {
        let Ok(device) = nvml.device_by_index(index) else {
            continue;
        };
        let memory = device.memory_info().ok().filter(|memory| memory.total > 0);
        gpus.push(Gpu {
            index,
            name: device
                .name()
                .unwrap_or_else(|_| format!("NVIDIA GPU {index}")),
            uuid: device.uuid().ok(),
            free_bytes: memory.as_ref().map(|memory| memory.free.min(memory.total)),
            total_bytes: memory.map(|memory| memory.total),
        });
    }
    if count != 0 && gpus.iter().all(|gpu| gpu.free_bytes.is_none()) {
        return Err("NVML 未返回可用的逐卡显存信息。".into());
    }
    Ok(gpus)
}

pub fn run(config_file: PathBuf, paths: Paths) -> Result<(), String> {
    let mut bytes = Vec::new();
    File::open(&config_file)
        .and_then(|file| file.take(65_537).read_to_end(&mut bytes))
        .map_err(|error| format!("读取节点联调配置失败（{error}）"))?;
    if bytes.len() > 65_536 {
        return Err("节点联调配置超过大小限制。".into());
    }
    let config: Config =
        serde_json::from_slice(&bytes).map_err(|error| format!("节点联调配置无效（{error}）"))?;
    // A network source allowlist grants authority to install executable runtimes.
    // Read that policy only from the same private filesystem boundary as local recipes.
    let config = if config.prepare_sources.accept_published_models
        || config.prepare_sources.plans().next().is_some()
    {
        let path = std::path::absolute(config_file).map_err(|error| error.to_string())?;
        private_fs::read_json::<Config>(&path)?.ok_or("无法读取节点私有制品授权配置。")?
    } else {
        config
    };
    config.prepare_sources.validate()?;
    if !local_model::valid_component(&config.node_id) {
        return Err("节点联调 ID 无效。".into());
    }
    let _lock = private_fs::lock(&paths.runtime.join("remote-link.lock"), false)?;
    let server_name = tls::ServerName::try_from(config.server_name.clone())
        .map_err(|_| "调度器证书名称无效。")?;
    let connector = tls::client(
        &config.ca_certificate,
        &config.certificate,
        &config.private_key,
    )?;
    let experience_key = config
        .experience_relay_url
        .as_ref()
        .map(|_| {
            let installation = crate::state::require_installation(&paths)?;
            web_result::identity(&paths.state, &installation.installation_id)
        })
        .transpose()?;
    let node = LocalNode {
        id: config.node_id,
        binary: std::env::current_exe().map_err(|error| error.to_string())?,
        config_home: dirs::config_dir().ok_or("无法确定节点配置根。")?,
        data_dir: paths.state.clone(),
        plans: Vec::new(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
        let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
        let (inventory, inventory_rx) = watch::channel(None);
        let (sources, sources_rx) = watch::channel(None);
        let samples = Samples { inventory: inventory_rx, sources: sources_rx, refresh_inventory: Arc::default(), policy: Arc::new(config.prepare_sources) };
        let relay_token = config.experience_relay_token_file.as_deref().map(|path| -> Result<String, String> {
            if !path.is_absolute() { return Err("Relay 准入凭据文件必须使用绝对路径。".into()); }
            private_fs::read_json::<RelayCredential>(path)?
                .map(|credential| credential.token).ok_or_else(|| "无法读取 Relay 准入凭据文件。".into())
        }).transpose()?;
        let experience = match config.experience_relay_url.zip(experience_key) {
            Some((url, key)) => {
                let service = web_result::Service::bind(&url, relay_token, key).await?;
                println!("{}", serde_json::json!({
                    "event": "scheduler_iroh_endpoint_created",
                    "node_id": node.id,
                    "endpoint_id": service.target().endpoint_id,
                    "relay_url": service.target().relay_url,
                }));
                Some(Arc::new(service))
            }
            None if relay_token.is_some() => return Err("Relay 准入凭据需要对应的 Relay 地址。".into()),
            None => None,
        };
        let result = tokio::select! {
            _ = interrupt.recv() => Ok(()),
            _ = terminate.recv() => Ok(()),
            result = maintain(config.scheduler, server_name, connector, &node, &samples, experience.as_deref()) => result,
            _ = sample_inventory(&node, inventory, &samples.refresh_inventory) => Err("节点库存采集意外结束。".into()),
            _ = sample_sources(&paths, sources) => Err("节点制品来源采集意外结束。".into()),
            result = async {
                match &experience {
                    Some(service) => service.listen().await,
                    None => std::future::pending().await,
                }
            } => result,
        };
        if let Some(service) = experience { service.close().await; }
        result
    })
}

async fn sample_sources(paths: &Paths, samples: watch::Sender<Option<SourcePlans>>) {
    let mut last_error = None;
    loop {
        let paths = paths.clone();
        let sources = tokio::task::spawn_blocking(move || crate::pull::available_plans(&paths))
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        let error = sources.as_ref().err();
        if error != last_error.as_ref() {
            if let Some(error) = error {
                eprintln!("节点制品来源采集失败：{error}");
            }
            last_error = error.cloned();
        }
        samples.send_replace(sources.ok());
        sleep(Duration::from_secs(30)).await;
    }
}

async fn sample_inventory(
    node: &LocalNode,
    samples: watch::Sender<InventorySample>,
    refresh: &Notify,
) {
    let mut last_error = None;
    loop {
        let sampled_at = Instant::now();
        let inventory = match node.scheduling_inventory().await {
            Ok(inventory) => {
                last_error = None;
                Some((sampled_at, inventory))
            }
            Err(error) => {
                if last_error.as_ref() != Some(&error) {
                    eprintln!("远程联调库存采集失败：{error}");
                    last_error = Some(error);
                }
                None
            }
        };
        samples.send_replace(inventory);
        tokio::select! {
            _ = sleep(HEARTBEAT) => {}
            _ = refresh.notified() => {}
        }
    }
}

async fn maintain(
    address: SocketAddr,
    name: tls::ServerName<'static>,
    connector: tls::TlsConnector,
    node: &LocalNode,
    samples: &Samples,
    experience: Option<&web_result::Service>,
) -> Result<(), String> {
    let mut last_error = None;
    let mut preparation = Preparation::default();
    loop {
        let mut jobs = JoinSet::new();
        let connection = timeout(IO_TIMEOUT, async {
            let stream = TcpStream::connect(address).await?;
            stream.set_nodelay(true)?;
            connector.connect(name.clone(), stream).await
        })
        .await;
        let error = match connection {
            Ok(Ok(mut stream)) => {
                exchange(
                    &mut stream,
                    node,
                    samples,
                    &mut jobs,
                    &mut last_error,
                    experience,
                    &mut preparation,
                )
                .await
            }
            Ok(Err(error)) => format!("连接调度器失败（{error}）"),
            Err(_) => "连接调度器超时。".into(),
        };
        if let Some(service) = experience {
            service.state(None, false);
        }
        if last_error.as_ref() != Some(&error) {
            eprintln!("{error}");
            last_error = Some(error);
        }
        // The previous connection cannot confirm these outcomes. Let local
        // work settle before accepting jobs on a new connection.
        while jobs.join_next().await.is_some() {}
        sleep(HEARTBEAT).await;
    }
}

async fn exchange(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    node: &LocalNode,
    samples: &Samples,
    jobs: &mut JoinSet<Report>,
    last_error: &mut Option<String>,
    experience: Option<&web_result::Service>,
    preparation: &mut Preparation,
) -> String {
    let mut accepted = HashMap::<uuid::Uuid, (uuid::Uuid, watch::Sender<bool>)>::new();
    let mut grants = HashMap::new();
    let mut finished = VecDeque::new();
    let mut registered = false;
    let mut warming = JoinSet::<(String, Result<(), String>)>::new();
    loop {
        while let Some(report) = jobs.try_join_next() {
            match report {
                Ok(report) => finished.push_back(report),
                Err(_) => return "本机任务进程异常，远程会话已结束。".into(),
            }
        }
        let mut inventory = samples
            .inventory
            .borrow()
            .as_ref()
            .filter(|(sampled_at, _)| sampled_at.elapsed() < MAX_INVENTORY_AGE)
            .map(|(_, inventory)| inventory.clone());
        let (prepare_plans, prepare_source_plans) = {
            let sources = samples.sources.borrow();
            preparation.refresh(sources.as_ref(), inventory.as_ref(), &samples.policy);
            inventory
                .as_mut()
                .map_or_else(Default::default, |inventory| {
                    preparation.advertise(inventory, sources.as_ref(), &samples.policy)
                })
        };
        let run = inventory.as_ref().map(|inventory| inventory.run.clone());
        let mut result = finished.pop_front();
        if let (Some(service), Some(report)) = (experience, result.as_mut()) {
            service.finish_stream(report.attempt);
            if let (Some((run, grant)), Ok(output)) =
                (grants.remove(&report.attempt), &mut report.result)
            {
                let direct = detach_web_content(output);
                // The scheduler reveals the grant only after recording success.
                // Storing first keeps the body available if its receipt is lost.
                service.save(&run, report.attempt, grant, direct);
            }
        }
        let settled = result.as_ref().map(|result| result.attempt);
        let endpoint =
            experience.and_then(|service| run.as_ref().and_then(|run| service.registration(run)));
        let advertised = endpoint.is_some();
        let prewarm_failed = match warming.try_join_next() {
            Some(Ok((plan, Err(error)))) => {
                eprintln!("计划 {plan} 预热失败：{error}");
                Some(plan)
            }
            _ => None,
        };
        let heartbeat = Heartbeat {
            prepare_source_plans,
            accept_published_models: samples.policy.accept_published_models,
            prepare_plans,
            prepare_status: preparation.last.clone(),
            runtime_ticket_supported: true,
            prepare_ticket: preparation.ticket_request(),
            streaming_attempts: experience
                .map_or_else(Vec::new, |service| service.stream_attempts()),
            prewarm_failed,
            version: VERSION,
            inventory,
            available_slots: MAX_IN_FLIGHT - accepted.len() + usize::from(settled.is_some()),
            result,
            endpoint,
        };
        let reply: Reply = match timeout(IO_TIMEOUT, async {
            send(stream, &heartbeat, FRAME_LIMIT).await?;
            receive(stream, FRAME_LIMIT).await
        })
        .await
        {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) => return format!("调度连接结束（{error}）"),
            Err(_) => return "调度心跳未收到回执。".into(),
        };
        if reply.version != VERSION
            || reply.node_id != node.id
            || reply.cancel_attempts.len() > MAX_IN_FLIGHT
            || accepted
                .len()
                .saturating_sub(usize::from(settled.is_some()))
                + reply.assignments.len()
                > MAX_IN_FLIGHT
        {
            return "调度回执的节点身份、版本或任务数无效。".into();
        }
        if let Some(settled) = settled {
            accepted.remove(&settled);
        }
        if let Some(plan) = reply.prepare {
            preparation.start(node, plan, reply.prepare_source, &heartbeat, samples);
        }
        for attempt in reply.cancel_attempts {
            if let Some((_, cancellation)) = accepted.get(&attempt) {
                cancellation.send_replace(true);
            }
        }
        if let Some(service) = experience {
            service.state(run.as_ref(), advertised);
        }
        if !registered {
            println!("远程调度已登记为 {}，正在上报心跳。", node.id);
            *last_error = None;
            registered = true;
        }
        if let Some((plan, run)) = reply.prewarm.zip(run.as_ref()) {
            if local_model::valid_component(&plan) && warming.is_empty() {
                let node = node.clone();
                let run = run.run_id;
                warming.spawn(async move {
                    let result = node.prewarm(&plan, run).await;
                    (plan, result)
                });
            }
        }
        let mut started_stream = false;
        for assignment in reply.assignments {
            let id = assignment.id;
            let attempt = assignment.attempt;
            if accepted.contains_key(&attempt) || accepted.values().any(|(task, _)| *task == id) {
                return "远程调度回执含重复的活动任务。".into();
            }
            let (cancel, cancellation) = watch::channel(false);
            accepted.insert(attempt, (id, cancel));
            if run.as_ref() != Some(&assignment.run)
                || !local_model::valid_component(&assignment.plan)
                || assignment.prompt.trim().is_empty()
                || assignment.prompt.len() > 2048
                || assignment.web.as_ref().is_some_and(|grant| {
                    !advertised
                        || grant.ticket.is_nil()
                        || web::endpoint_bytes(&grant.browser_endpoint_id).is_none()
                })
            {
                finished.push_back(Report {
                    attempt,
                    result: Err(Failure::Retry("节点库存已变化，任务未启动。".into())),
                });
                continue;
            }
            if let Some(service) = experience {
                service.start_stream(&assignment, node);
                started_stream |= assignment.streaming.is_some();
            }
            if let Some(grant) = assignment.web {
                grants.insert(attempt, (assignment.run.clone(), grant));
            }
            let node = node.clone();
            jobs.spawn(async move {
                let result = node
                    .generate_cancellable(
                        &assignment.plan,
                        id,
                        &assignment.prompt,
                        assignment.run.run_id,
                        cancellation,
                        assignment
                            .mode
                            .or_else(|| assignment.streaming.as_ref().map(|stream| stream.mode))
                            .map(|mode| (attempt, mode)),
                    )
                    .await;
                Report { attempt, result }
            });
        }
        let delay = if started_stream {
            Duration::from_millis(100)
        } else if experience.is_some_and(|service| service.has_active_stream()) {
            Duration::from_millis(250)
        } else {
            HEARTBEAT
        };
        sleep(delay).await;
    }
}

fn detach_web_content(output: &mut Output) -> Output {
    Output {
        task_id: output.task_id,
        instance_id: output.instance_id,
        answer: Answer {
            text: std::mem::take(&mut output.answer.text),
            reasoning_text: output.answer.reasoning_text.take(),
            input_tokens: output.answer.input_tokens,
            output_tokens: output.answer.output_tokens,
            generation_duration_ms: output.answer.generation_duration_ms,
            tokens_per_second: output.answer.tokens_per_second,
            // Unlike private text, metadata is also needed by the scheduler.
            stop_reason: output.answer.stop_reason.clone(),
            usage_status: output.answer.usage_status.clone(),
        },
    }
}

#[cfg(test)]
pub(super) async fn test_connect(
    config_file: PathBuf,
    node: &LocalNode,
    service: &web_result::Service,
) -> Result<(), String> {
    let config: Config = serde_json::from_slice(&std::fs::read(config_file).unwrap()).unwrap();
    config.prepare_sources.validate()?;
    let name = tls::ServerName::try_from(config.server_name).unwrap();
    let tls = tls::client(
        &config.ca_certificate,
        &config.certificate,
        &config.private_key,
    )?;
    let paths = crate::state::resolve(Some(node.data_dir.clone()))?;
    let (inventory, inventory_rx) = watch::channel(None);
    let (sources, sources_rx) = watch::channel(None);
    let samples = Samples {
        inventory: inventory_rx,
        sources: sources_rx,
        refresh_inventory: Arc::default(),
        policy: Arc::new(config.prepare_sources),
    };
    tokio::select! {
        result = maintain(config.scheduler, name, tls, node, &samples, Some(service)) => result,
        _ = sample_inventory(node, inventory, &samples.refresh_inventory) => Err("test inventory ended".into()),
        _ = sample_sources(&paths, sources) => Err("test source sampling ended".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn web_content_detach_retains_stop_metadata_and_unknown_usage_in_both_receipts() {
        let mut scheduled = Output {
            task_id: uuid::Uuid::new_v4(),
            instance_id: uuid::Uuid::new_v4(),
            answer: Answer {
                text: "private answer".into(),
                reasoning_text: Some("private reasoning".into()),
                input_tokens: None,
                output_tokens: None,
                generation_duration_ms: None,
                tokens_per_second: None,
                stop_reason: Some("repetition".into()),
                usage_status: Some("unknown".into()),
            },
        };
        let direct = detach_web_content(&mut scheduled);
        assert_eq!(direct.answer.text, "private answer");
        assert_eq!(
            direct.answer.reasoning_text.as_deref(),
            Some("private reasoning")
        );
        assert!(scheduled.answer.text.is_empty());
        assert!(scheduled.answer.reasoning_text.is_none());
        for answer in [&scheduled.answer, &direct.answer] {
            assert_eq!(answer.stop_reason.as_deref(), Some("repetition"));
            assert_eq!(answer.usage_status.as_deref(), Some("unknown"));
            assert!(answer.input_tokens.is_none());
            assert!(answer.output_tokens.is_none());
        }
    }

    async fn prepare_exchange(
        node: &LocalNode,
        samples: &Samples,
        preparation: &mut Preparation,
        plan: &str,
        prepare_source: Option<PrepareSource>,
        expected: PrepareState,
    ) -> (Heartbeat, Heartbeat) {
        let (mut agent, mut scheduler) = tokio::io::duplex(8192);
        let mut jobs = JoinSet::new();
        let mut last_error = None;
        let check = async {
            let before = receive(&mut scheduler, FRAME_LIMIT).await.unwrap();
            let mut reply = Reply {
                version: VERSION,
                node_id: node.id.clone(),
                assignments: vec![],
                cancel_attempts: vec![],
                prewarm: None,
                prepare: Some(plan.into()),
                prepare_source,
            };
            send(&mut scheduler, &reply, FRAME_LIMIT).await.unwrap();
            reply.prepare = None;
            reply.prepare_source = None;
            loop {
                let next: Heartbeat = receive(&mut scheduler, FRAME_LIMIT).await.unwrap();
                if next
                    .prepare_status
                    .as_ref()
                    .is_some_and(|status| status.state == expected)
                {
                    return (before, next);
                }
                send(&mut scheduler, &reply, FRAME_LIMIT).await.unwrap();
            }
        };
        tokio::select! {
            pair = timeout(Duration::from_secs(30), check) => pair.unwrap(),
            error = exchange(&mut agent, node, samples, &mut jobs, &mut last_error, None, preparation) => panic!("{error}"),
        }
    }

    #[tokio::test]
    async fn runtime_ticket_wait_requires_a_different_signed_source() {
        use sha2::{Digest, Sha256};

        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        private_fs::ensure_directory(&root.path().join("run")).unwrap();
        let binary = root.path().join("fixture");
        fs::write(
            &binary,
            r#"#!/bin/sh
[ "$1" = pull-received ] && [ "$2" = probe ] || exit 2
if /usr/bin/grep -q 'fresh-ticket' "$4/received-model-sources/probe.json"; then
    echo '{"plan":"probe","status":"ready"}'
else
    echo '{"plan":"probe","status":"runtime_ticket_required"}'
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let node = LocalNode {
            id: "test".into(),
            binary,
            data_dir: root.path().into(),
            config_home: root.path().into(),
            plans: vec![],
        };
        let heartbeat: Heartbeat = serde_json::from_value(serde_json::json!({
            "version":1, "available_slots":1, "result":null, "runtime_ticket_supported":true,
            "inventory": {
                "run":{"installation_id":uuid::Uuid::new_v4(),"generation":1,"run_id":uuid::Uuid::new_v4()},
                "models":[], "gpus":[], "plan_assets":{}
            },
            "prepare_source_plans":["probe"]
        }))
        .unwrap();
        let (_inventory, inventory) = watch::channel(None);
        let (_sources, sources) = watch::channel(None);
        let policy = serde_json::from_value(serde_json::json!({
            "plans":{"probe":{"model_id":"fixture","variant_id":"q8"}},
            "allowed_origins":["https://release.invalid"]
        }))
        .unwrap();
        let samples = Samples {
            inventory,
            sources,
            policy: Arc::new(policy),
            refresh_inventory: Arc::default(),
        };
        let hash = "a".repeat(64);
        let mut release = serde_json::json!({
            "schema_version":1, "ticketed_archive":"runtime",
            "plan":{
                "schema_version":1,"model_id":"fixture","variant_id":"q8",
                "runtime_id":"runtime","model_file":"tiny.gguf","model_sha256":hash,
                "runtime_files":{"llama-server":hash},"context_tokens":512,"gpu_layers":1,"cpu_threads":1,
                "resource_mode":"manual","vram_mib":1,"memory_mib":1
            },
            "model":{"size_bytes":8,"sha256":hash,"url":"https://release.invalid/model"},
            "archives":{"runtime":{"size_bytes":8,"sha256":hash,"format":"zip"}},
            "runtime_files":{"llama-server":{"size_bytes":8,"sha256":hash,"archive":"runtime","member":"llama-server"}}
        });
        let wire = |value: &serde_json::Value| {
            let recipe = value.to_string();
            PrepareSource {
                sha256: format!("{:x}", Sha256::digest(recipe.as_bytes())),
                recipe,
            }
        };
        let mut preparation = Preparation::default();
        let unsigned = wire(&release);
        preparation.start(
            &node,
            "probe".into(),
            Some(unsigned.clone()),
            &heartbeat,
            &samples,
        );
        assert!(!preparation.job.is_empty());
        timeout(Duration::from_secs(15), async {
            while !preparation.job.is_empty() {
                preparation.refresh(None, heartbeat.inventory.as_ref(), &samples.policy);
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let request = preparation.ticket_request().unwrap();
        assert_eq!(request.plan, "probe");
        assert_eq!(request.source_sha256, unsigned.sha256);
        assert_eq!(
            preparation.last.as_ref().unwrap().state,
            PrepareState::Running
        );
        preparation.start(&node, "probe".into(), Some(unsigned), &heartbeat, &samples);
        assert!(preparation.job.is_empty());
        assert_eq!(preparation.ticket_request().unwrap(), request);

        release["archives"]["runtime"]["url"] = "https://release.invalid/file?fresh-ticket".into();
        preparation.start(
            &node,
            "probe".into(),
            Some(wire(&release)),
            &heartbeat,
            &samples,
        );
        assert!(preparation.ticket_request().is_none());
        timeout(Duration::from_secs(15), async {
            while !preparation.job.is_empty() {
                preparation.refresh(None, heartbeat.inventory.as_ref(), &samples.policy);
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(preparation.last.unwrap().state, PrepareState::Ready);
        timeout(Duration::from_secs(1), samples.refresh_inventory.notified())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn slow_pull_survives_reconnect_and_failed_commands_are_suppressed() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("fixture");
        fs::write(
            &binary,
            r#"#!/bin/sh
[ "$1" = pull ] && [ "$3" = --data-dir ] && [ "$5" = --json ] && [ "$#" = 5 ] || exit 2
echo "$2" >> "$4/invocations"
case "$2" in
  small) while [ ! -e "$4/release" ]; do sleep .02; done; echo '{"plan":"small","status":"ready"}';;
  bad) exit 3;;
  *) exit 2;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let node = LocalNode {
            id: "test".into(),
            binary,
            data_dir: root.path().into(),
            config_home: root.path().into(),
            plans: vec![],
        };
        let inventory: Inventory = serde_json::from_value(serde_json::json!({
            "run":{"installation_id":uuid::Uuid::new_v4(),"generation":1,"run_id":uuid::Uuid::new_v4()},
            "models":[], "gpus":[], "plan_assets":{"cached":true}
        })).unwrap();
        let (_inventory, inventory_rx) = watch::channel(Some((Instant::now(), inventory)));
        let (_sources, sources_rx) = watch::channel(Some(BTreeMap::from([
            ("small".into(), true),
            ("bad".into(), false),
            ("cached".into(), true),
        ])));
        let samples = Samples {
            inventory: inventory_rx,
            sources: sources_rx,
            refresh_inventory: Arc::default(),
            policy: Arc::default(),
        };
        let mut preparation = Preparation::default();
        let (initial, running) = prepare_exchange(
            &node,
            &samples,
            &mut preparation,
            "small",
            None,
            PrepareState::Running,
        )
        .await;
        // A recipe's prospective stream mode must not override an installed spec.
        assert_eq!(initial.inventory.unwrap().streaming_plans, ["small"]);
        assert_eq!(running.prepare_status.unwrap().state, PrepareState::Running);
        let (_, repeated) = prepare_exchange(
            &node,
            &samples,
            &mut preparation,
            "bad",
            None,
            PrepareState::Running,
        )
        .await;
        assert_eq!(repeated.prepare_status.unwrap().model, "small");
        fs::write(root.path().join("release"), b"").unwrap();
        timeout(Duration::from_secs(3), samples.refresh_inventory.notified())
            .await
            .unwrap();
        let (_, finished) = prepare_exchange(
            &node,
            &samples,
            &mut preparation,
            "small",
            None,
            PrepareState::Ready,
        )
        .await;
        assert_eq!(finished.prepare_status.unwrap().state, PrepareState::Ready);
        let (_, failed) = prepare_exchange(
            &node,
            &samples,
            &mut preparation,
            "bad",
            None,
            PrepareState::Failed,
        )
        .await;
        assert_eq!(
            failed.prepare_status.as_ref().unwrap().state,
            PrepareState::Failed
        );
        assert!(!failed.prepare_plans.contains(&"bad".to_owned()));
        for plan in ["bad", "../other", "unknown", "cached", "small"] {
            preparation.start(&node, plan.into(), None, &failed, &samples);
        }
        assert!(preparation.job.is_empty());
        assert_eq!(
            fs::read_to_string(root.path().join("invocations")).unwrap(),
            "small\nbad\n"
        );
    }

    #[tokio::test]
    async fn receives_only_an_authorized_cold_release_and_keeps_heartbeats_after_failure() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let binary = root.path().join("fixture");
        fs::write(&binary, r#"#!/bin/sh
[ "$1" = pull-received ] && [ "$2" = approved ] && [ -f "$4/received-model-sources/approved.json" ] || exit 2
echo '{"plan":"approved","status":"ready"}'
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let node = LocalNode {
            id: "test".into(),
            binary,
            data_dir: root.path().into(),
            config_home: root.path().into(),
            plans: vec![],
        };
        let inventory = serde_json::from_value(serde_json::json!({
            "run":{"installation_id":uuid::Uuid::new_v4(),"generation":1,"run_id":uuid::Uuid::new_v4()},
            "models":[], "gpus":[], "plan_assets":{}
        })).unwrap();
        let (_inventory, inventory_rx) = watch::channel(Some((Instant::now(), inventory)));
        let (_sources, sources_rx) = watch::channel(Some(BTreeMap::new()));
        let binding = serde_json::json!({"model_id":"fixture","variant_id":"q8"});
        let policy: Policy = serde_json::from_value(serde_json::json!({
            "plans":{"approved":binding,"bad":binding}, "allowed_origins":["https://release.invalid"]
        })).unwrap();
        policy.validate().unwrap();
        let samples = Samples {
            inventory: inventory_rx,
            sources: sources_rx,
            policy: Arc::new(policy),
            refresh_inventory: Arc::default(),
        };
        let mut preparation = Preparation::default();
        let digest = "a".repeat(64);
        let file = serde_json::json!({"url":"https://release.invalid/file","size_bytes":8,"sha256":digest});
        let recipe = serde_json::json!({
            "schema_version":1, "plan":{"schema_version":1,"model_id":"fixture","variant_id":"q8",
            "runtime_id":"runtime","model_file":"tiny.gguf","model_sha256":digest,
            "runtime_files":{"llama-server":digest},"context_tokens":512,"gpu_layers":1,"cpu_threads":1,
            "resource_mode":"manual","vram_mib":1,"memory_mib":1},
            "model":file,"runtime_files":{"llama-server":file}
        });
        let wrap = |value: &serde_json::Value| {
            let recipe = value.to_string();
            PrepareSource {
                sha256: format!("{:x}", Sha256::digest(recipe.as_bytes())),
                recipe,
            }
        };
        let release = wrap(&recipe);
        let (before, after) = prepare_exchange(
            &node,
            &samples,
            &mut preparation,
            "approved",
            Some(release.clone()),
            PrepareState::Ready,
        )
        .await;
        assert!(before.prepare_plans.is_empty());
        assert_eq!(before.prepare_source_plans, ["approved", "bad"]);
        assert_eq!(after.prepare_status.unwrap().state, PrepareState::Ready);
        let installed = root.path().join("received-model-sources/approved.json");
        assert_eq!(fs::read_to_string(&installed).unwrap(), release.recipe);
        assert!(!root.path().join("model-sources").exists());
        samples
            .policy
            .receive(root.path(), "approved", &release)
            .unwrap();
        let mut changed = recipe.clone();
        changed["model"]["url"] = "https://release.invalid/new-file".into();
        private_fs::ensure_directory(&root.path().join("run")).unwrap();
        let competing = private_fs::lock(&root.path().join("run/model-pull.lock"), false).unwrap();
        assert!(samples
            .policy
            .receive(root.path(), "approved", &wrap(&changed))
            .is_err());
        assert_eq!(fs::read_to_string(&installed).unwrap(), release.recipe);
        drop(competing);
        let renewed = wrap(&changed);
        samples
            .policy
            .receive(root.path(), "approved", &renewed)
            .unwrap();
        assert_eq!(fs::read_to_string(&installed).unwrap(), renewed.recipe);
        changed["model"]["size_bytes"] = 12.into();
        assert!(samples
            .policy
            .receive(root.path(), "approved", &wrap(&changed))
            .is_err());
        assert_eq!(fs::read_to_string(&installed).unwrap(), renewed.recipe);
        assert!(samples
            .policy
            .receive(root.path(), "../other", &release)
            .is_err());
        let mut wrong = recipe.clone();
        wrong["plan"]["variant_id"] = "other".into();
        assert!(samples
            .policy
            .receive(root.path(), "bad", &wrap(&wrong))
            .is_err());
        wrong = recipe.clone();
        wrong["mtls_origin"] = "https://release.invalid".into();
        assert!(samples
            .policy
            .receive(root.path(), "bad", &wrap(&wrong))
            .is_err());
        let mut corrupt = release;
        corrupt.sha256 = "b".repeat(64);
        assert!(samples
            .policy
            .receive(root.path(), "bad", &corrupt)
            .is_err());
        wrong = recipe;
        wrong["model"]["url"] = "https://unapproved.invalid/file".into();
        let (_, after) = prepare_exchange(
            &node,
            &samples,
            &mut preparation,
            "bad",
            Some(wrap(&wrong)),
            PrepareState::Failed,
        )
        .await;
        assert_eq!(after.prepare_status.unwrap().state, PrepareState::Failed);
        assert!(!after.prepare_source_plans.iter().any(|plan| plan == "bad"));
        assert!(!root.path().join("received-model-sources/bad.json").exists());
    }

    #[tokio::test]
    async fn slow_gpu_query_keeps_heartbeats_alive_and_eventually_reports_inventory() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("test-node");
        fs::write(&binary, r#"#!/bin/sh
case "$1" in
  status) sleep 0.1; echo '{"local_status":"running","runtime":{"installation_id":"11111111-1111-4111-8111-111111111111","generation":1,"run_id":"22222222-2222-4222-8222-222222222222"}}';;
  model-list) echo '{"instances":[]}';;
  gpu) [ "$2" = inventory ] || exit 1; sleep 5.2; echo '{"gpus":[{"index":0,"name":"Tesla V100","vram_free_bytes":1024}]}';;
  *) exit 1;;
esac
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let node = LocalNode {
            id: "v100-test".into(),
            binary,
            config_home: root.path().into(),
            data_dir: root.path().into(),
            plans: Vec::new(),
        };
        let (inventory, inventory_rx) = watch::channel(None);
        let (_sources, sources_rx) = watch::channel(None);
        let samples = Samples {
            inventory: inventory_rx,
            sources: sources_rx,
            refresh_inventory: Arc::default(),
            policy: Arc::default(),
        };
        let (mut agent, mut scheduler) = tokio::io::duplex(8192);
        let mut jobs = JoinSet::new();
        let mut last_error = None;
        let mut preparation = Preparation::default();
        let check = async {
            for _ in 0..3 {
                let heartbeat: Heartbeat = receive(&mut scheduler, FRAME_LIMIT).await.unwrap();
                assert!(heartbeat.inventory.is_none());
                send(
                    &mut scheduler,
                    &Reply {
                        version: VERSION,
                        node_id: node.id.clone(),
                        assignments: Vec::new(),
                        cancel_attempts: Vec::new(),
                        prewarm: None,
                        prepare: None,
                        prepare_source: None,
                    },
                    FRAME_LIMIT,
                )
                .await
                .unwrap();
            }
            let heartbeat: Heartbeat = receive(&mut scheduler, FRAME_LIMIT).await.unwrap();
            assert_eq!(heartbeat.inventory.unwrap().gpus[0].name, "Tesla V100");
        };
        tokio::select! {
            result = timeout(Duration::from_secs(9), check) => result.unwrap(),
            error = exchange(&mut agent, &node, &samples, &mut jobs, &mut last_error, None, &mut preparation) => panic!("{error}"),
            _ = sample_inventory(&node, inventory, &samples.refresh_inventory) => panic!("采集任务提前结束"),
        }
    }
}
