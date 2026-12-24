use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use platform_node_link::{local_node::LocalNode, receive, send};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    net::{UnixListener, UnixStream},
    signal::unix::{signal, SignalKind},
    task::JoinSet,
    time::{interval, timeout, MissedTickBehavior},
};
use uuid::Uuid;

use crate::{
    admission::Journal,
    gateway,
    node::{Hub, RemoteConfig},
    output::{self, View},
    queue::{
        valid_name, NodeConfig, PublishedModel, RegistrationMode, RuntimeTicketJob, Scheduler,
        WebIdentity,
    },
    ticket::{AuthorizationPolicy, Issuer},
};

const REQUEST_LIMIT: usize = 512 * 1024;
const RESPONSE_LIMIT: usize = 1024 * 1024;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TICKET_REQUESTS: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    state_dir: PathBuf,
    #[serde(default)]
    model_registration: RegistrationMode,
    node: Option<LocalNode>,
    remote: Option<RemoteConfig>,
    runtime_ticket_credential_file: Option<PathBuf>,
    runtime_ticket_origin: Option<String>,
    runtime_ticket_service_id: Option<String>,
    #[serde(default)]
    runtime_ticket_authorization: AuthorizationPolicy,
    #[serde(default)]
    min_ready_replicas: BTreeMap<String, usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    Status,
    Tasks,
    CatalogList,
    CatalogShow {
        selector: Vec<String>,
    },
    CatalogRegister {
        model: PublishedModel,
    },
    CatalogExport {
        selector: Vec<String>,
    },
    CatalogSetEnabled {
        selector: Vec<String>,
        enabled: bool,
    },
    CatalogDisable {
        model_id: String,
        model_variant_id: String,
    },
    Plans {
        plan: Option<String>,
    },
    Drain {
        node: String,
        draining: bool,
    },
    Cancel {
        id: Uuid,
    },
    Submit {
        id: Uuid,
        plan: String,
        prompt: String,
    },
    SubmitWeb {
        id: Uuid,
        plan: String,
        prompt: String,
        browser_endpoint_id: String,
    },
    Task {
        id: Uuid,
    },
    Gateway {
        operation: gateway::Operation,
    },
}

pub fn run(args: &[String]) -> Result<(), String> {
    let (args, json) = split_json_flag(args);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        match args {
            [command, config] if command == "gateway" => gateway::serve(Path::new(config)).await,
            [command, config] if command == "serve" => {
                let mut input = Vec::new();
                File::open(config)
                    .and_then(|file| file.take(65_537).read_to_end(&mut input))
                    .map_err(|error| format!("读取调度配置失败（{error}）"))?;
                if input.len() > 65_536 {
                    return Err("调度配置超过大小限制。".into());
                }
                let config = serde_json::from_slice(&input)
                    .map_err(|error| format!("调度配置无效（{error}）"))?;
                serve(config).await
            }
            [command, state_dir, action, plan, path]
                if matches!(command.as_str(), "model" | "catalog") && action == "export" =>
            {
                let value = request_local(
                    Path::new(state_dir),
                    Request::CatalogExport {
                        selector: vec![plan.clone()],
                    },
                )
                .await?;
                let model: PublishedModel = serde_json::from_value(value)
                    .map_err(|_| "本地登记回执格式无效，未导出。".to_owned())?;
                export_registration(Path::new(path), &model)?;
                if json {
                    print_value(&serde_json::json!({"exported":true,"plan":model.plan}))
                } else {
                    println!(
                        "已导出 {} 的原始登记；文件权限 0600，请勿公开其中的下载地址。",
                        model.plan
                    );
                    Ok(())
                }
            }
            [command, state_dir, args @ ..] => {
                let parse_id =
                    |value: &str| Uuid::parse_str(value).map_err(|_| "任务 UUID 无效。".to_owned());
                let (request, view) = match (command.as_str(), args) {
                    ("status", []) => (Request::Status, View::Status),
                    ("node", [action]) if action == "list" => (Request::Status, View::Nodes),
                    ("node", [action, node]) if action == "show" => {
                        (Request::Status, View::Node(node.clone()))
                    }
                    ("catalog" | "model", [action]) if action == "list" => {
                        (Request::CatalogList, View::Models)
                    }
                    ("catalog" | "model", [action, selector @ ..])
                        if action == "show" && matches!(selector.len(), 1 | 2) =>
                    {
                        (Request::CatalogList, View::Model(selector.to_vec()))
                    }
                    ("catalog" | "model", [action, selector @ ..])
                        if action == "manifest" && matches!(selector.len(), 1 | 2) =>
                    {
                        (
                            Request::CatalogShow {
                                selector: selector.to_vec(),
                            },
                            View::Manifest(selector.to_vec()),
                        )
                    }
                    ("catalog" | "model", [action, path]) if action == "register" => (
                        Request::CatalogRegister {
                            model: read_json_input(path)?,
                        },
                        View::Models,
                    ),
                    ("catalog" | "model", [action, model, variant]) if action == "disable" => (
                        Request::CatalogDisable {
                            model_id: model.clone(),
                            model_variant_id: variant.clone(),
                        },
                        View::Models,
                    ),
                    ("catalog" | "model", [action, selector @ ..])
                        if matches!(action.as_str(), "enable" | "disable")
                            && matches!(selector.len(), 1 | 2) =>
                    {
                        (
                            Request::CatalogSetEnabled {
                                selector: selector.to_vec(),
                                enabled: action == "enable",
                            },
                            View::Models,
                        )
                    }
                    ("plan", [action]) if action == "list" => {
                        (Request::Plans { plan: None }, View::Plans)
                    }
                    ("plan", [action, plan]) if action == "validate" || action == "show" => (
                        Request::Plans {
                            plan: Some(plan.clone()),
                        },
                        View::Plan,
                    ),
                    ("node", [action, node]) if action == "drain" || action == "resume" => (
                        Request::Drain {
                            node: node.clone(),
                            draining: action == "drain",
                        },
                        View::NodeAction,
                    ),
                    ("task", [action]) if action == "list" => (Request::Tasks, View::Tasks),
                    ("task", [action, id]) if action == "cancel" => {
                        (Request::Cancel { id: parse_id(id)? }, View::Task)
                    }
                    ("task", [action, id]) if action == "show" => {
                        (Request::Task { id: parse_id(id)? }, View::Task)
                    }
                    ("task", [id]) => (Request::Task { id: parse_id(id)? }, View::Task),
                    ("submit" | "submit-web", [plan, rest @ ..]) => {
                        let (browser, id) = if command == "submit-web" {
                            let (endpoint, id) =
                                rest.split_first().ok_or("缺少浏览器 Endpoint ID。")?;
                            (Some(endpoint.clone()), id)
                        } else {
                            (None, rest)
                        };
                        if id.len() > 1 {
                            return Err("提交任务参数过多。".into());
                        }
                        let mut prompt = String::new();
                        io::stdin()
                            .take(2049)
                            .read_to_string(&mut prompt)
                            .map_err(|_| "提示输入无效，请提供 UTF-8 文本。".to_owned())?;
                        let id = id
                            .first()
                            .map(|id| parse_id(id))
                            .transpose()?
                            .unwrap_or_else(Uuid::new_v4);
                        if let Some(browser_endpoint_id) = browser {
                            (
                                Request::SubmitWeb {
                                    id,
                                    plan: plan.clone(),
                                    prompt,
                                    browser_endpoint_id,
                                },
                                View::Json,
                            )
                        } else {
                            (
                                Request::Submit {
                                    id,
                                    plan: plan.clone(),
                                    prompt,
                                },
                                View::Json,
                            )
                        }
                    }
                    _ => return Err("命令参数无效，请执行 compute-scheduler --help。".into()),
                };
                let value = request_local(Path::new(state_dir), request).await?;
                output::print(view, &value, json)
            }
            _ => Err("命令参数无效，请执行 compute-scheduler --help。".into()),
        }
    })
}

fn split_json_flag(args: &[String]) -> (&[String], bool) {
    if args.last().is_some_and(|argument| argument == "--json") {
        (&args[..args.len() - 1], true)
    } else {
        (args, false)
    }
}

pub fn read_json_input<T: DeserializeOwned>(path: impl AsRef<Path>) -> Result<T, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(REQUEST_LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("读取 JSON 输入失败（{error}）"))?;
    if bytes.len() > REQUEST_LIMIT {
        return Err("JSON 输入超过大小限制。".into());
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("JSON 输入无效（{error}）"))
}

fn print_value(value: &Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).map_err(|error| error.to_string())?
    );
    Ok(())
}

fn export_registration(path: &Path, model: &PublishedModel) -> Result<(), String> {
    let mut bytes =
        serde_json::to_vec_pretty(model).map_err(|_| "无法编码原始登记，未导出。".to_owned())?;
    bytes.push(b'\n');
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| "无法创建导出文件；请选择尚不存在的路径，不覆盖现有文件或链接。".to_owned())?;
    let result = file
        .set_permissions(fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(&bytes))
        .and_then(|()| file.sync_all());
    result.map_err(|_| "导出文件写入未完成，请勿导入该文件，改用新的路径重试。".into())
}

async fn serve(config: Config) -> Result<(), String> {
    let mut routes = Vec::new();
    if let Some(node) = &config.node {
        if !valid_name(&node.id)
            || node.plans.is_empty()
            || node.plans.iter().any(|plan| !valid_name(plan))
            || !node.binary.is_absolute()
            || !node.config_home.is_absolute()
            || !node.data_dir.is_absolute()
            || config.state_dir == node.data_dir
        {
            return Err("请配置独立调度状态目录、节点名称、绝对路径和模型计划。".into());
        }
        routes.push(NodeConfig {
            id: node.id.clone(),
            plans: node.plans.clone(),
            max_dispatched: usize::MAX,
        });
    }
    let remote = config
        .remote
        .map(|remote| remote.prepare(&mut routes))
        .transpose()?;
    if routes.is_empty() {
        return Err("请至少配置一个本机或远程节点。".into());
    }
    let tickets = Issuer::configured(
        config.runtime_ticket_credential_file,
        config.runtime_ticket_origin,
        config.runtime_ticket_service_id,
        config.runtime_ticket_authorization,
    )?
    .map(Arc::new);
    let path = socket_path(&config.state_dir)?;
    let _lock =
        lock(&config.state_dir.join("scheduler.lock")).map_err(|error| error.to_string())?;
    match socket_metadata(&path) {
        Ok(_) => fs::remove_file(&path).map_err(|error| error.to_string())?,
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Err(error) => return Err(error.to_string()),
    }
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    let listener = UnixListener::bind(&path).map_err(|error| error.to_string())?;
    let _socket = SocketGuard::new(path)?;
    fs::set_permissions(&_socket.path, fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())?;

    let node = config.node.map(Arc::new);
    let admissions = Journal::open(&config.state_dir)
        .map_err(|error| format!("打开网页任务准入记录失败（{error}）"))?;
    let scheduler = Arc::new(Mutex::new(
        Scheduler::new(routes)
            .with_registration_mode(config.model_registration)
            .with_admissions(admissions)
            .with_operations(
                &config.state_dir,
                config.min_ready_replicas,
                tickets.is_some(),
            )?,
    ));
    let hub = Arc::new(Mutex::new(Hub::new(Arc::clone(&scheduler))));
    let mut jobs = JoinSet::new();
    if let Some(endpoint) = remote {
        let listener = endpoint.bind().await?;
        jobs.spawn(endpoint.serve(listener, Arc::clone(&hub)));
    }
    if let Some(inventory_node) = node.clone() {
        let inventory_state = Arc::clone(&scheduler);
        let warming_node = Arc::clone(&inventory_node);
        let warming_scheduler = Arc::clone(&scheduler);
        jobs.spawn(async move {
            loop {
                let assigned = {
                    let scheduler = warming_scheduler.lock().unwrap();
                    scheduler
                        .prewarm_for(0)
                        .zip(scheduler.run(0, Instant::now()))
                        .map(|(plan, run)| (plan.to_owned(), run.run_id))
                };
                if let Some((plan, run)) = assigned {
                    if let Err(error) = warming_node.prewarm(&plan, run).await {
                        eprintln!("本机计划 {plan} 预热失败：{error}");
                        warming_scheduler
                            .lock()
                            .unwrap()
                            .prewarm_failed(0, &plan, Instant::now());
                    }
                }
                tokio::time::sleep(platform_node_link::HEARTBEAT).await;
            }
        });
        jobs.spawn(async move {
            loop {
                let sampled_at = Instant::now();
                let result = inventory_node.inventory().await;
                inventory_state
                    .lock()
                    .unwrap()
                    .update(0, result, sampled_at);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }
    let mut clients = JoinSet::new();
    let mut ticket_jobs = JoinSet::new();
    let mut tick = interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    println!("调度器已启动。");
    loop {
        tokio::select! {
            _ = interrupt.recv() => break,
            _ = terminate.recv() => break,
            _ = tick.tick() => {
                let now = Instant::now();
                hub.lock().unwrap().expire(now);
                let jobs_to_start = {
                    let mut scheduler = scheduler.lock().unwrap();
                    let jobs = scheduler.dispatch(now);
                    scheduler.update_prewarm(now);
                    jobs
                };
                for job in jobs_to_start {
                    if let Some(node) = node.as_ref().filter(|_| job.node == 0) {
                        let node = Arc::clone(node);
                        let scheduler = Arc::clone(&scheduler);
                        jobs.spawn(async move {
                            let run = scheduler.lock().unwrap().run(job.node, now).map(|run| run.run_id);
                            let result = if let Some(run) = run {
                                let (cancel, listen) = tokio::sync::watch::channel(false);
                                let forward_cancel = async {
                                    while !scheduler.lock().unwrap().cancellation_pending(job.id) {
                                        tokio::time::sleep(Duration::from_millis(100)).await;
                                    }
                                    cancel.send_replace(true);
                                    std::future::pending::<()>().await;
                                };
                                tokio::select! {
                                    result = node.generate_cancellable(&job.plan, job.id, &job.prompt, run, listen, None) => result,
                                    _ = forward_cancel => unreachable!(),
                                }
                            } else {
                                Err(platform_node_link::local_node::Failure::Retry("本机运行代次已失效。".into()))
                            };
                            scheduler.lock().unwrap().complete(job.id, result, Instant::now());
                            Ok(())
                        });
                    } else {
                        hub.lock().unwrap().assign(job, now);
                    }
                }
                if let Some(issuer) = &tickets {
                    let sign = scheduler.lock().unwrap().claim_runtime_tickets(
                        now,
                        MAX_TICKET_REQUESTS.saturating_sub(ticket_jobs.len()),
                    );
                    for job in sign {
                        let issuer = Arc::clone(issuer);
                        let scheduler = Arc::clone(&scheduler);
                        ticket_jobs.spawn(async move {
                            issue_runtime_ticket(issuer, scheduler, job).await;
                        });
                    }
                }
            },
            accepted = listener.accept(), if clients.len() < 16 => {
                let (stream, _) = accepted.map_err(|error| error.to_string())?;
                clients.spawn(handle(stream, Arc::clone(&scheduler)));
            }
            Some(_) = clients.join_next() => (),
            Some(result) = ticket_jobs.join_next() => {
                if result.is_err() {
                    eprintln!("运行环境票据后台任务异常。");
                }
            },
            Some(result) = jobs.join_next() => result.map_err(|error| format!("调度后台任务异常（{error}）"))??,
        }
    }
    Ok(())
}

async fn issue_runtime_ticket(
    issuer: Arc<Issuer>,
    scheduler: Arc<Mutex<Scheduler>>,
    job: RuntimeTicketJob,
) {
    let result = issuer.issue(&job.binding).await;
    scheduler
        .lock()
        .unwrap()
        .finish_runtime_ticket(job, result, Instant::now());
}

async fn handle(mut stream: UnixStream, scheduler: Arc<Mutex<Scheduler>>) {
    let _ = timeout(EXCHANGE_TIMEOUT, async {
        check_peer(&stream)?;
        let request = receive(&mut stream, REQUEST_LIMIT).await?;
        let now = Instant::now();
        let result = {
            let mut scheduler = scheduler.lock().unwrap();
            match request {
                Request::Status => Ok(scheduler.status(now)),
                Request::Tasks => scheduler.task_list(),
                Request::CatalogList => Ok(scheduler.catalog_list(now)),
                Request::CatalogShow { selector } => scheduler.catalog_show(&selector, now),
                Request::CatalogRegister { model } => scheduler
                    .catalog_register(model)
                    .map(|()| scheduler.catalog_list(now)),
                Request::CatalogExport { selector } => {
                    scheduler.catalog_export(&selector).and_then(|model| {
                        serde_json::to_value(model).map_err(|_| "无法编码原始登记。".into())
                    })
                }
                Request::CatalogSetEnabled { selector, enabled } => scheduler
                    .catalog_set_enabled(&selector, enabled)
                    .map(|()| scheduler.catalog_list(now)),
                Request::CatalogDisable {
                    model_id,
                    model_variant_id,
                } => scheduler
                    .catalog_disable(&model_id, &model_variant_id)
                    .map(|()| scheduler.catalog_list(now)),
                Request::Task { id } => scheduler.task_with_archive(id),
                Request::Plans { plan } => scheduler.plans(plan.as_deref(), now),
                Request::Drain { node, draining } => scheduler.set_draining(&node, draining),
                Request::Cancel { id } => scheduler.cancel(id, now),
                Request::Submit { id, plan, prompt } => scheduler.submit(id, plan, prompt, now),
                Request::SubmitWeb {
                    id,
                    plan,
                    prompt,
                    browser_endpoint_id,
                } => scheduler
                    .submit_web(
                        id,
                        plan,
                        prompt,
                        WebIdentity {
                            endpoint_id: browser_endpoint_id,
                            platform_model: None,
                        },
                        now,
                    )
                    .map_err(|error| error.to_string()),
                Request::Gateway { operation } => {
                    serde_json::to_value(gateway::execute(&mut scheduler, operation, now))
                        .map_err(|_| "无法编码网关回执。".into())
                }
            }
        };
        send(&mut stream, &result, RESPONSE_LIMIT).await
    })
    .await;
}

pub async fn request_local(state_dir: &Path, request: Request) -> Result<Value, String> {
    let path = socket_path(state_dir)?;
    socket_metadata(&path).map_err(|error| format!("无法访问调度服务（{error}）"))?;
    timeout(EXCHANGE_TIMEOUT, async {
        let mut stream = UnixStream::connect(&path).await?;
        check_peer(&stream)?;
        send(&mut stream, &request, REQUEST_LIMIT).await?;
        receive(&mut stream, RESPONSE_LIMIT).await
    })
    .await
    .map_err(|_| "调度服务响应超时。".to_owned())?
    .map_err(|error| format!("调度服务通信失败（{error}）"))?
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn check_peer(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() != uid() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "调度进程身份不匹配",
        ));
    }
    Ok(())
}

fn socket_path(dir: &Path) -> Result<PathBuf, String> {
    if !dir.is_absolute() || dir.canonicalize().ok().as_deref() != Some(dir) {
        return Err("调度状态目录必须是已创建、无符号链接的绝对路径。".into());
    }
    for ancestor in dir.ancestors() {
        let meta = fs::symlink_metadata(ancestor).map_err(|error| error.to_string())?;
        let root_sticky = meta.uid() == 0 && meta.mode() & 0o1000 != 0;
        if !meta.is_dir()
            || ![uid(), 0].contains(&meta.uid())
            || (meta.mode() & 0o022 != 0 && !root_sticky)
            || (ancestor == dir && (meta.uid() != uid() || meta.mode() & 0o077 != 0))
        {
            return Err("调度状态目录必须由当前用户所有且权限为 0700，父目录不得公开写入。".into());
        }
    }
    Ok(dir.join("control.sock"))
}

fn lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid() || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "调度锁文件不安全",
        ));
    }
    // SAFETY: the open file owns this descriptor until the service exits.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(
            ErrorKind::AddrInUse,
            "该目录已有调度服务持有运行锁",
        ));
    }
    Ok(file)
}

fn socket_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() || metadata.uid() != uid() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "调度 socket 类型或所有者不匹配",
        ));
    }
    Ok(metadata)
}

struct SocketGuard {
    path: PathBuf,
    identity: (u64, u64),
}

impl SocketGuard {
    fn new(path: PathBuf) -> Result<Self, String> {
        let meta = socket_metadata(&path).map_err(|error| error.to_string())?;
        Ok(Self {
            path,
            identity: (meta.dev(), meta.ino()),
        })
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if socket_metadata(&self.path).is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        export_registration, read_json_input, split_json_flag, AuthorizationPolicy, Config,
        PublishedModel, RegistrationMode,
    };

    #[test]
    fn model_registration_defaults_to_manual_and_platform_requires_explicit_configuration() {
        let mut value = serde_json::json!({"state_dir":"/tmp/scheduler"});
        let config: Config = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(config.model_registration, RegistrationMode::Manual);
        value["model_registration"] = serde_json::json!("platform");
        let config: Config = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(config.model_registration, RegistrationMode::Platform);
        value["model_registration"] = serde_json::json!("unknown");
        assert!(serde_json::from_value::<Config>(value).is_err());
    }

    #[test]
    fn raw_export_roundtrips_exactly_as_private_new_file_and_refuses_existing_links() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let root = std::env::temp_dir().join(format!("scheduler-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("export.json");
        let model: PublishedModel = serde_json::from_value(serde_json::json!({
            "model_id":"model", "model_variant_id":"variant", "display_name":"Fixture",
            "plan":"fixture-auto", "os":"linux", "architecture":"x86_64",
            "source":{"fixture":"exact-private-signed-value"}, "publication_revision":10
        }))
        .unwrap();
        export_registration(&path, &model).unwrap();
        let exported: PublishedModel = read_json_input(&path).unwrap();
        assert_eq!(model, exported);
        let meta = path.metadata().unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 1);
        let bytes = std::fs::read(&path).unwrap();
        assert!(export_registration(&path, &model).is_err());
        let soft = root.join("soft.json");
        let hard = root.join("hard.json");
        symlink(&path, &soft).unwrap();
        std::fs::hard_link(&path, &hard).unwrap();
        assert!(export_registration(&soft, &model).is_err());
        assert!(export_registration(&hard, &model).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn runtime_ticket_policy_defaults_to_pinned_variants_and_requires_explicit_known_opt_in() {
        let value = serde_json::json!({"state_dir":"/tmp/scheduler"});
        let config: Config = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(
            config.runtime_ticket_authorization,
            AuthorizationPolicy::PinnedVariants
        ));
        let mut delegated = value.clone();
        delegated["runtime_ticket_authorization"] = serde_json::json!("published_linux_experience");
        let config: Config = serde_json::from_value(delegated).unwrap();
        assert!(matches!(
            config.runtime_ticket_authorization,
            AuthorizationPolicy::PublishedLinuxExperience
        ));
        let mut unknown = value;
        unknown["runtime_ticket_authorization"] = serde_json::json!("all_artifacts");
        assert!(serde_json::from_value::<Config>(unknown).is_err());
    }

    #[test]
    fn json_option_preserves_command_and_explicit_state_directory() {
        let arguments = ["status", "/tmp/scheduler", "--json"].map(str::to_owned);
        let (command, json) = split_json_flag(&arguments);
        assert!(json);
        assert_eq!(command, ["status", "/tmp/scheduler"]);
        let arguments = ["task", "/tmp/scheduler", "show", "task-id"].map(str::to_owned);
        let (command, json) = split_json_flag(&arguments);
        assert!(!json);
        assert_eq!(command, arguments);
    }
}
