use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use platform_node_link::{tls, web};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    signal::unix::{signal, SignalKind},
    task::JoinSet,
    time::timeout,
};
use uuid::Uuid;

use crate::{
    local::{self, Request as LocalRequest},
    queue::{
        valid_name, DiskState, PublishedModel, RegistrationMode, Scheduler, TaskError, WebIdentity,
    },
};

const BODY_LIMIT: usize = 16 * 1024;
const PUBLICATION_BODY_LIMIT: usize = 480 * 1024;
const MAX_PUBLISHER_CERTIFICATES: usize = 16;
const CONNECTION_LIMIT: usize = 32;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    listen: SocketAddr,
    state_dir: PathBuf,
    ca_certificate: PathBuf,
    certificate: PathBuf,
    private_key: PathBuf,
    backend_certificate: PathBuf,
    #[serde(default)]
    additional_backend_certificates: Vec<PathBuf>,
    #[serde(default)]
    publisher_certificates: Vec<PathBuf>,
    #[serde(default)]
    models: Vec<ModelRoute>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelRoute {
    model_id: String,
    model_variant_id: String,
    plan: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    task_id: Uuid,
    model_id: String,
    model_variant_id: String,
    prompt: String,
    browser_endpoint_id: String,
    #[serde(default)]
    mode: web::Mode,
    #[serde(default)]
    streaming: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Health,
    Catalog,
    Publish {
        model: PublishedModel,
    },
    DiskPreparation {
        plan: String,
        model_id: String,
        model_variant_id: String,
        start: bool,
    },
    Capabilities {
        plan: String,
        model_id: String,
        model_variant_id: String,
    },
    Submit {
        id: Uuid,
        plan: String,
        model_id: String,
        model_variant_id: String,
        prompt: String,
        browser_endpoint_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_mode: Option<web::Mode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_mode: Option<web::Mode>,
    },
    Task {
        id: Uuid,
    },
    Cancel {
        id: Uuid,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Reply {
    status: u16,
    body: Value,
}

impl Reply {
    fn error(status: u16, code: &str, message: &str) -> Self {
        Self {
            status,
            body: json!({"error":{"code":code,"message":message}}),
        }
    }

    fn task_error(error: TaskError) -> Self {
        if matches!(error, TaskError::Full) {
            let mut reply = Self::error(429, "queue_full", &error.to_string());
            reply.body["error"]["details"] = json!({
                "accepted":false, "retryable":true, "retry_after_seconds":1
            });
            return reply;
        }
        let (status, code) = match error {
            TaskError::Invalid(_) => (400, "invalid_request"),
            TaskError::Conflict => (409, "idempotency_conflict"),
            TaskError::Model => (409, "model_not_available"),
            TaskError::Mode => (422, "mode_not_supported"),
            TaskError::Streaming => (422, "streaming_not_supported"),
            TaskError::Full => (429, "queue_full"),
            TaskError::NotFound => (404, "task_not_found"),
            TaskError::Unavailable => (503, "scheduler_unavailable"),
        };
        Self::error(status, code, &error.to_string())
    }

    fn response(self) -> Response<Full<Bytes>> {
        Response::builder()
            .status(StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Full::new(Bytes::from(
                serde_json::to_vec(&self.body).expect("JSON value"),
            )))
            .expect("valid HTTP response")
    }
}

// Registration and request admission run under the same scheduler lock. An old gateway
// may still send a configured route; only use it until the persisted catalog takes over.
enum Route {
    Enabled(String),
    Disabled,
    Unknown,
}

fn model_route(scheduler: &Scheduler, model: &str, variant: &str, legacy_plan: String) -> Route {
    if scheduler.catalog_active() {
        return match scheduler.catalog_entry(model, variant) {
            Some(entry) if entry.enabled => Route::Enabled(entry.plan.clone()),
            Some(_) => Route::Disabled,
            None => Route::Unknown,
        };
    }
    if legacy_plan.is_empty() {
        Route::Unknown
    } else {
        Route::Enabled(scheduler.configured_plan(&legacy_plan).to_owned())
    }
}

pub fn execute(scheduler: &mut Scheduler, operation: Operation, now: Instant) -> Reply {
    let result = match operation {
        Operation::Health => {
            return Reply {
                status: 200,
                body: json!({"status":"up", "model_registration":scheduler.registration_mode(),
                    "admission":Scheduler::admission_policy()}),
            }
        }
        Operation::Catalog => {
            return Reply {
                status: 200,
                body: scheduler.catalog_list(now),
            };
        }
        Operation::Publish { model } => {
            if scheduler.registration_mode() == RegistrationMode::Manual {
                return Reply::error(
                    410,
                    "manual_registration_required",
                    "在线体验模型由管理员在调度器手动登记；请停止平台发布同步及重试。",
                );
            }
            let key = (model.model_id.clone(), model.model_variant_id.clone());
            if scheduler.catalog_publish(model).is_err() {
                return Reply::error(
                    422,
                    "publication_rejected",
                    "发布清单、版本顺序或模型绑定不符合登记要求，请核对已登记版本。",
                );
            }
            let model = scheduler.catalog_list(now)["models"]
                .as_array()
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| row["model_id"] == key.0 && row["model_variant_id"] == key.1)
                })
                .cloned()
                .expect("successful publication remains registered");
            return Reply {
                status: 200,
                body: json!({"schema_version":1, "model":model}),
            };
        }
        Operation::DiskPreparation {
            plan,
            model_id,
            model_variant_id,
            start,
        } => {
            let state = match model_route(scheduler, &model_id, &model_variant_id, plan) {
                Route::Unknown => {
                    return Reply::error(404, "model_not_available", "未登记该模型版本。")
                }
                Route::Enabled(plan)
                    if scheduler.source_matches_route(&plan, &model_id, &model_variant_id) =>
                {
                    if start {
                        scheduler.prepare_disk(&plan, false, now)
                    } else {
                        scheduler.disk_status(&plan, now)
                    }
                }
                _ => DiskState::Unavailable,
            };
            let status = match (start, state) {
                (true, DiskState::Preparing) => 202,
                (true, DiskState::Failed | DiskState::TimedOut | DiskState::Unavailable) => 409,
                _ => 200,
            };
            return Reply {
                status,
                body: json!({"schema_version":1, "model_id":model_id, "model_variant_id":model_variant_id, "state":state}),
            };
        }
        Operation::Capabilities {
            plan,
            model_id,
            model_variant_id,
        } => {
            let route = model_route(scheduler, &model_id, &model_variant_id, plan);
            let mode_capabilities = match &route {
                Route::Enabled(plan) => scheduler.mode_capabilities(plan, now),
                _ => json!({}),
            };
            let capabilities = match route {
                Route::Unknown => {
                    return Reply::error(404, "model_not_available", "未登记该模型版本。")
                }
                Route::Enabled(plan)
                    if scheduler.source_matches_route(&plan, &model_id, &model_variant_id) =>
                {
                    scheduler.available_capabilities(&plan, now)
                }
                _ => web::ModelCapabilities {
                    streaming: false,
                    supported_modes: Vec::new(),
                },
            };
            return Reply {
                status: 200,
                body: json!({
                    "schema_version": 1,
                    "model_id": model_id,
                    "model_variant_id": model_variant_id,
                    "streaming": capabilities.streaming,
                    "supported_modes": capabilities.supported_modes,
                    "mode_capabilities": mode_capabilities,
                }),
            };
        }
        Operation::Submit {
            id,
            plan,
            model_id,
            model_variant_id,
            prompt,
            browser_endpoint_id,
            stream_mode,
            request_mode,
        } => {
            let effective_plan = match model_route(scheduler, &model_id, &model_variant_id, plan) {
                Route::Enabled(plan) => plan,
                // submit_web_mode verifies the original request fingerprint on retries.
                // An empty route rejects fresh admissions while preserving that lookup.
                _ => String::new(),
            };
            scheduler.submit_web_request(
                id,
                effective_plan,
                prompt,
                WebIdentity {
                    endpoint_id: browser_endpoint_id,
                    platform_model: Some((model_id, model_variant_id)),
                },
                stream_mode
                    .or(request_mode)
                    .map(|mode| (mode, stream_mode.is_some())),
                now,
            )
        }
        Operation::Task { id } => {
            return match scheduler.web_snapshot(id, now) {
                Ok(body) => Reply { status: 200, body },
                Err(error) => Reply::task_error(error),
            }
        }
        Operation::Cancel { id } => scheduler.cancel_web(id, now),
    };
    match result {
        Ok(body) => Reply {
            status: if body["replay_required"] == true {
                200
            } else if matches!(
                body["state"].as_str(),
                Some("queued" | "dispatched" | "cancelling")
            ) {
                202
            } else {
                200
            },
            body,
        },
        Err(error) => Reply::task_error(error),
    }
}

struct Gateway {
    state: PathBuf,
    tls: tls::TlsAcceptor,
    allowed_peers: Vec<Vec<u8>>,
    publisher_peers: Vec<Vec<u8>>,
    routes: HashMap<(String, String), String>,
}

#[derive(Clone, Copy)]
struct PeerRoles {
    backend: bool,
    publisher: bool,
}

impl PeerRoles {
    fn permits(self, path: &str) -> bool {
        if path.starts_with("/v1/model-releases/") {
            self.publisher
        } else {
            self.backend
        }
    }
}

fn peer_roles(peer: &[u8], backend: &[Vec<u8>], publishers: &[Vec<u8>]) -> PeerRoles {
    PeerRoles {
        backend: backend.iter().any(|allowed| peer == allowed.as_slice()),
        publisher: publishers.iter().any(|allowed| peer == allowed.as_slice()),
    }
}

pub async fn serve(config_file: &Path) -> Result<(), String> {
    let config: Config = local::read_json_input(config_file)?;
    if !config.listen.ip().is_loopback()
        || !config.state_dir.is_absolute()
        || config.models.len() > 32
        || config.publisher_certificates.len() > MAX_PUBLISHER_CERTIFICATES
    {
        return Err(
            "网关需要回环监听地址和绝对状态目录，旧版模型映射最多 32 项，发布证书最多 16 项。"
                .into(),
        );
    }
    let mut routes = HashMap::new();
    let mut plans = HashSet::new();
    for model in config.models {
        if !valid_name(&model.model_id)
            || !valid_name(&model.model_variant_id)
            || !valid_name(&model.plan)
            || !plans.insert(model.plan.clone())
            || routes
                .insert((model.model_id, model.model_variant_id), model.plan)
                .is_some()
        {
            return Err("网关模型映射无效或重复。".into());
        }
    }
    let mut allowed_peers = Vec::new();
    for path in
        std::iter::once(&config.backend_certificate).chain(&config.additional_backend_certificates)
    {
        let chain = tls::certificates(path)?;
        allowed_peers.push(chain[0].as_ref().to_vec());
    }
    let mut publisher_peers = Vec::new();
    for path in &config.publisher_certificates {
        let chain = tls::certificates(path)?;
        publisher_peers.push(chain[0].as_ref().to_vec());
    }
    let tls = tls::server_with_alpn(
        &config.ca_certificate,
        &config.certificate,
        &config.private_key,
        b"http/1.1",
    )?;
    let gateway = Arc::new(Gateway {
        state: config.state_dir,
        tls,
        allowed_peers,
        publisher_peers,
        routes,
    });
    let listener = TcpListener::bind(config.listen)
        .await
        .map_err(|error| format!("网关监听失败（{error}）"))?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    let mut workers = JoinSet::new();
    println!(
        "调度 HTTPS 网关监听 {}",
        listener.local_addr().map_err(|error| error.to_string())?
    );
    loop {
        tokio::select! {
            _ = interrupt.recv() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            accepted = listener.accept(), if workers.len() < CONNECTION_LIMIT => {
                let (stream, _) = accepted.map_err(|error| error.to_string())?;
                let gateway = Arc::clone(&gateway);
                workers.spawn(async move { let _ = timeout(CONNECTION_TIMEOUT, gateway.connection(stream)).await; });
            }
            _ = workers.join_next(), if !workers.is_empty() => (),
        }
    }
}

impl Gateway {
    async fn connection(self: Arc<Self>, stream: TcpStream) {
        let Ok(stream) = self.tls.accept(stream).await else {
            return;
        };
        let Some(peer) = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
        else {
            return;
        };
        let roles = peer_roles(peer.as_ref(), &self.allowed_peers, &self.publisher_peers);
        if !roles.backend && !roles.publisher {
            return;
        }
        let service = service_fn(|request| async {
            Ok::<_, Infallible>(self.route(request, roles).await.response())
        });
        let _ = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(3))
            .max_headers(32)
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .await;
    }

    async fn route(&self, request: Request<Incoming>, roles: PeerRoles) -> Reply {
        let path = request.uri().path().to_owned();
        // Decide the certificate role before reading a potentially large publication.
        if !roles.permits(&path) {
            return Reply::error(403, "forbidden", "此客户端证书没有该接口的权限。");
        }
        if request.uri().query().is_some() {
            return Reply::error(400, "invalid_request", "此接口不接收 URL 查询参数。");
        }
        let operation = match (request.method(), path.as_str()) {
            (method, path) if path.starts_with("/v1/model-releases/") => {
                if publication_resource(path).is_none() {
                    return Reply::error(404, "route_not_found", "未找到该接口。");
                }
                if method != Method::PUT {
                    return Reply::error(405, "method_not_allowed", "发布登记只接受 PUT。");
                }
                if !json_content_type(request.headers()) {
                    return Reply::error(
                        415,
                        "unsupported_media_type",
                        "请求正文需要 application/json。",
                    );
                }
                let Ok(bytes) = Limited::new(request.into_body(), PUBLICATION_BODY_LIMIT)
                    .collect()
                    .await
                else {
                    return Reply::error(413, "request_too_large", "发布清单超限或读取未完成。");
                };
                match publication_operation(path, &bytes.to_bytes()) {
                    Ok(operation) => operation,
                    Err(reply) => return reply,
                }
            }
            (&Method::GET, "/healthz") => Operation::Health,
            (&Method::GET, "/v1/models") => Operation::Catalog,
            (_, "/v1/models") => {
                return Reply::error(405, "method_not_allowed", "模型目录只接受 GET。")
            }
            (&Method::POST, "/v1/tasks") => {
                if !json_content_type(request.headers()) {
                    return Reply::error(
                        415,
                        "unsupported_media_type",
                        "请求正文需要 application/json。",
                    );
                }
                let Ok(bytes) = Limited::new(request.into_body(), BODY_LIMIT)
                    .collect()
                    .await
                else {
                    return Reply::error(413, "request_too_large", "提交正文超限或读取未完成。");
                };
                let Ok(body) = serde_json::from_slice::<Submit>(&bytes.to_bytes()) else {
                    return Reply::error(400, "invalid_request", "提交字段或 JSON 格式无效。");
                };
                let model = (body.model_id, body.model_variant_id);
                let plan = self.routes.get(&model).cloned().unwrap_or_default();
                Operation::Submit {
                    id: body.task_id,
                    plan,
                    model_id: model.0,
                    model_variant_id: model.1,
                    prompt: body.prompt,
                    browser_endpoint_id: body.browser_endpoint_id,
                    stream_mode: body.streaming.then_some(body.mode),
                    request_mode: (!body.streaming && body.mode == web::Mode::Thinking)
                        .then_some(body.mode),
                }
            }
            (method, path) if path.starts_with("/v1/models/") => {
                let Some((model, resource)) = model_resource(path) else {
                    return Reply::error(404, "route_not_found", "未找到该接口。");
                };
                let plan = self.routes.get(&model).cloned().unwrap_or_default();
                match (method, resource) {
                    (&Method::GET, "capabilities") => Operation::Capabilities {
                        plan,
                        model_id: model.0,
                        model_variant_id: model.1,
                    },
                    (&Method::GET | &Method::POST, "prepare") => {
                        let start = method == Method::POST;
                        if Limited::new(request.into_body(), 0)
                            .collect()
                            .await
                            .is_err()
                        {
                            return Reply::error(
                                400,
                                "invalid_request",
                                "模型准备接口仅接收空正文。",
                            );
                        }
                        Operation::DiskPreparation {
                            plan,
                            model_id: model.0,
                            model_variant_id: model.1,
                            start,
                        }
                    }
                    _ => return Reply::error(405, "method_not_allowed", "请求方法不匹配。"),
                }
            }
            (method, path) => {
                let Some(suffix) = path.strip_prefix("/v1/tasks/") else {
                    return Reply::error(404, "route_not_found", "未找到该接口。");
                };
                let (id, cancel) = suffix
                    .strip_suffix("/cancel")
                    .map_or((suffix, false), |id| (id, true));
                let Ok(id) = Uuid::parse_str(id) else {
                    return Reply::error(400, "invalid_request", "任务 UUID 无效。");
                };
                match (method, cancel) {
                    (&Method::GET, false) => Operation::Task { id },
                    (&Method::POST, true) => Operation::Cancel { id },
                    _ => return Reply::error(405, "method_not_allowed", "请求方法不匹配。"),
                }
            }
        };
        match local::request_local(&self.state, LocalRequest::Gateway { operation })
            .await
            .ok()
            .and_then(|value| serde_json::from_value(value).ok())
        {
            Some(reply) => reply,
            None => Reply::task_error(TaskError::Unavailable),
        }
    }
}

fn json_content_type(headers: &hyper::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|part| part.trim().eq_ignore_ascii_case("application/json"))
        })
}

fn publication_resource(path: &str) -> Option<(&str, &str)> {
    let mut parts = path.strip_prefix("/v1/model-releases/")?.split('/');
    let model = parts.next()?;
    if parts.next()? != "variants" {
        return None;
    }
    let variant = parts.next()?;
    (parts.next().is_none() && valid_name(model) && valid_name(variant)).then_some((model, variant))
}

fn publication_operation(path: &str, bytes: &[u8]) -> Result<Operation, Reply> {
    if bytes.len() > PUBLICATION_BODY_LIMIT {
        return Err(Reply::error(
            413,
            "request_too_large",
            "发布清单超过大小限制。",
        ));
    }
    let Some((model_id, variant_id)) = publication_resource(path) else {
        return Err(Reply::error(404, "route_not_found", "未找到该接口。"));
    };
    let model: PublishedModel = serde_json::from_slice(bytes)
        .map_err(|_| Reply::error(400, "invalid_request", "发布字段或 JSON 格式无效。"))?;
    if model.model_id != model_id || model.model_variant_id != variant_id {
        return Err(Reply::error(
            400,
            "invalid_request",
            "请求路径与发布清单的模型、变体不一致。",
        ));
    }
    Ok(Operation::Publish { model })
}

fn model_resource(path: &str) -> Option<((String, String), &str)> {
    let mut parts = path.strip_prefix("/v1/models/")?.split('/');
    let model = parts.next()?;
    if parts.next()? != "variants" {
        return None;
    }
    let variant = parts.next()?;
    let resource = parts.next()?;
    if !matches!(resource, "capabilities" | "prepare") || parts.next().is_some() {
        return None;
    }
    (valid_name(model) && valid_name(variant))
        .then(|| ((model.to_owned(), variant.to_owned()), resource))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{admission::Journal, queue::NodeConfig};

    #[test]
    fn internal_capacity_backpressure_and_waiting_capability_are_explicit() {
        let reply = Reply::task_error(TaskError::Full);
        assert_eq!(reply.status, 429);
        assert_eq!(reply.body["error"]["code"], "queue_full");
        assert_eq!(
            reply.body["error"]["details"],
            json!({"accepted":false,"retryable":true,"retry_after_seconds":1})
        );
        let mut scheduler = Scheduler::new([]);
        let health = execute(&mut scheduler, Operation::Health, Instant::now());
        assert_eq!(health.body["admission"]["queued_replay_supported"], true);
        assert!(health.body["admission"]["web_queue_timeout_seconds"].is_null());
        assert_eq!(health.body["model_registration"], "manual");
    }

    fn test_node() -> NodeConfig {
        NodeConfig {
            id: "test-node".into(),
            plans: vec!["Example-1B-auto".into(), "Qwen3-0.6B-auto".into()],
            max_dispatched: 1,
        }
    }

    fn register_example(scheduler: &mut Scheduler) {
        scheduler
            .catalog_register(
                serde_json::from_value(json!({
                    "model_id": "example", "model_variant_id": "v1", "display_name": "Example-1B",
                    "plan": "Example-1B-auto", "os": "linux", "architecture": "x86_64", "source":crate::queue::test_source("example", "v1")
                }))
                .unwrap(),
            )
            .unwrap();
    }

    fn submit_example(id: Uuid, model: &str, legacy_plan: &str, prompt: &str) -> Operation {
        Operation::Submit {
            id,
            model_id: model.into(),
            model_variant_id: "v1".into(),
            plan: legacy_plan.into(),
            browser_endpoint_id: "ab".repeat(32),
            prompt: prompt.into(),
            stream_mode: None,
            request_mode: None,
        }
    }

    #[test]
    fn previously_accepted_replay_to_full_window_returns_200_but_fresh_request_is_backpressured() {
        let root = std::env::temp_dir().join(format!("gateway-wait-replay-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut original =
            Scheduler::new([test_node()]).with_admissions(Journal::open(&root).unwrap());
        register_example(&mut original);
        assert_eq!(
            execute(
                &mut original,
                submit_example(id, "example", "Example-1B-auto", "hello"),
                now
            )
            .status,
            202
        );
        drop(original);
        let mut restarted =
            Scheduler::new([test_node()]).with_admissions(Journal::open(&root).unwrap());
        register_example(&mut restarted);
        for _ in 0..64 {
            assert_eq!(
                execute(
                    &mut restarted,
                    submit_example(Uuid::new_v4(), "example", "Example-1B-auto", "wait"),
                    now
                )
                .status,
                202
            );
        }
        let recovered = execute(
            &mut restarted,
            submit_example(id, "example", "Example-1B-auto", "hello"),
            now,
        );
        assert_eq!(recovered.status, 200);
        assert_eq!(recovered.body["state"], "queued");
        assert_eq!(recovered.body["replay_required"], true);
        assert_eq!(
            execute(
                &mut restarted,
                submit_example(id, "example", "Example-1B-auto", "changed"),
                now
            )
            .status,
            409
        );
        let fresh = execute(
            &mut restarted,
            submit_example(Uuid::new_v4(), "example", "Example-1B-auto", "new"),
            now,
        );
        assert_eq!(fresh.status, 429);
        assert_eq!(fresh.body["error"]["details"]["accepted"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn publication(revision: u64) -> PublishedModel {
        serde_json::from_value(json!({
            "model_id":"example", "model_variant_id":"v1", "display_name":"Example-1B",
            "plan":"Example-1B-auto", "os":"linux", "architecture":"x86_64",
            "publication_revision":revision, "enabled":true,
            "source":crate::queue::test_source("example", "v1")
        }))
        .unwrap()
    }

    #[test]
    fn manual_mode_rejects_delayed_publish_with_actionable_non_retry_error() {
        let mut scheduler = Scheduler::new([]);
        let registered = publication(10);
        scheduler.catalog_register(registered.clone()).unwrap();
        let now = Instant::now();
        let before = scheduler.catalog_list(now);
        let mut late = publication(11);
        late.enabled = false;
        let reply = execute(&mut scheduler, Operation::Publish { model: late }, now);
        assert_eq!(reply.status, 410);
        assert_eq!(reply.body["error"]["code"], "manual_registration_required");
        assert_eq!(scheduler.catalog_list(now), before);
        assert_eq!(
            scheduler
                .catalog_export(std::slice::from_ref(&registered.plan))
                .unwrap(),
            registered
        );
        assert_eq!(execute(&mut scheduler, Operation::Health, now).status, 200);
    }

    #[test]
    fn publication_certificate_does_not_inherit_experience_permissions() {
        let backend = vec![vec![1, 2, 3]];
        let publishers = vec![vec![4, 5, 6]];
        let path = "/v1/model-releases/example/variants/v1";
        let legacy = peer_roles(&backend[0], &backend, &publishers);
        assert!(legacy.permits("/v1/tasks"));
        assert!(!legacy.permits(path));
        assert!(!peer_roles(&backend[0], &backend, &[]).permits(path));
        let publisher = peer_roles(&publishers[0], &backend, &publishers);
        assert!(publisher.permits(path));
        for private in ["/v1/tasks", "/v1/tasks/task", "/v1/models", "/healthz"] {
            assert!(!publisher.permits(private));
        }
        let unknown = peer_roles(&[7, 8], &backend, &publishers);
        assert!(!unknown.backend && !unknown.publisher);
        let both = peer_roles(&backend[0], &backend, &backend);
        assert!(both.permits(path) && both.permits("/v1/tasks"));
    }

    #[test]
    fn publication_requires_exact_resource_binding_and_bounded_json() {
        let path = "/v1/model-releases/example/variants/v1";
        let bytes = serde_json::to_vec(&publication(1)).unwrap();
        assert!(matches!(
            publication_operation(path, &bytes),
            Ok(Operation::Publish { .. })
        ));
        for invalid in [
            "/v1/model-releases/example/variants/v1/",
            "/v1/model-releases/example/variants/v1/prepare",
            "/v1/model-releases/example/variants/..",
            "/v1/model-releases/example/v1",
            "/v1/models/example/variants/v1",
        ] {
            assert!(publication_resource(invalid).is_none());
        }
        assert_eq!(
            publication_operation("/v1/model-releases/other/variants/v1", &bytes)
                .err()
                .unwrap()
                .status,
            400
        );
        let mut extra: Value = serde_json::from_slice(&bytes).unwrap();
        extra["unexpected"] = json!("secret-not-returned");
        let reply = publication_operation(path, &serde_json::to_vec(&extra).unwrap())
            .err()
            .unwrap();
        assert_eq!(reply.status, 400);
        assert!(!reply.body.to_string().contains("secret-not-returned"));
        assert_eq!(
            publication_operation(path, &vec![b' '; PUBLICATION_BODY_LIMIT + 1])
                .err()
                .unwrap()
                .status,
            413
        );
    }

    #[test]
    fn publication_updates_are_idempotent_durable_and_do_not_prepare_files() {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir().join(format!("gateway-publication-{}", Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let load = || {
            Scheduler::new([])
                .with_registration_mode(RegistrationMode::Platform)
                .with_operations(&root, Default::default(), false)
                .unwrap()
        };
        let now = Instant::now();
        let mut scheduler = load();
        for _ in 0..2 {
            let result = execute(
                &mut scheduler,
                Operation::Publish {
                    model: publication(1),
                },
                now,
            );
            assert_eq!(result.status, 200);
            assert_eq!(result.body["model"]["publication_revision"], 1);
            assert_eq!(result.body["model"]["manifest_present"], true);
            assert_eq!(result.body["model"]["service_available"], false);
            assert_eq!(result.body["model"]["prepare_state"], "unavailable");
            assert!(result.body["model"].get("source").is_none());
        }
        assert_eq!(scheduler.status(now)["queued"], 0);
        assert_eq!(scheduler.status(now)["dispatched"], 0);
        let mut disabled = publication(2);
        disabled.enabled = false;
        disabled.source = None;
        assert_eq!(
            execute(&mut scheduler, Operation::Publish { model: disabled }, now).status,
            200
        );
        drop(scheduler);
        let mut scheduler = load();
        let rejected = execute(
            &mut scheduler,
            Operation::Publish {
                model: publication(1),
            },
            now,
        );
        assert_eq!(rejected.status, 422);
        assert_eq!(rejected.body["error"]["code"], "publication_rejected");
        let current = scheduler.catalog_list(now);
        assert_eq!(current["models"][0]["enabled"], false);
        assert_eq!(current["models"][0]["publication_revision"], 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_publication_does_not_echo_artifact_secrets() {
        let mut scheduler = Scheduler::new([]).with_registration_mode(RegistrationMode::Platform);
        let mut model = publication(1);
        model.source.as_mut().unwrap()["model"]["url"] =
            json!("https://downloads.example/model.gguf?token=secret-not-returned");
        model.source.as_mut().unwrap()["model"]["size_bytes"] = json!(0);
        let reply = execute(&mut scheduler, Operation::Publish { model }, Instant::now());
        assert_eq!(reply.status, 422);
        assert!(!reply.body.to_string().contains("secret-not-returned"));
        assert_eq!(scheduler.catalog_list(Instant::now())["models"], json!([]));
    }

    #[test]
    fn catalog_takes_over_legacy_routes_and_supports_models_absent_from_gateway_config() {
        let now = Instant::now();
        let mut scheduler = Scheduler::new([test_node()]);
        assert_eq!(
            execute(&mut scheduler, Operation::Catalog, now).body["models"],
            json!([])
        );
        let legacy = Uuid::new_v4();
        assert_eq!(
            execute(
                &mut scheduler,
                submit_example(legacy, "old", "qwen06-auto", "old"),
                now
            )
            .status,
            202
        );
        register_example(&mut scheduler);
        let model = &execute(&mut scheduler, Operation::Catalog, now).body["models"][0];
        assert_eq!(model["plan"], "Example-1B-auto");
        assert_eq!(model["enabled"], true);
        assert_eq!(model["service_available"], false);
        assert_eq!(model["prepare_state"], "unavailable");
        assert_eq!(
            execute(
                &mut scheduler,
                submit_example(Uuid::new_v4(), "example", "", "hello"),
                now
            )
            .status,
            202
        );
        let unregistered = execute(
            &mut scheduler,
            submit_example(Uuid::new_v4(), "old", "qwen06-auto", "new"),
            now,
        );
        assert_eq!(unregistered.body["error"]["code"], "model_not_available");
        assert_eq!(
            execute(
                &mut scheduler,
                submit_example(legacy, "old", "qwen06-auto", "old"),
                now
            )
            .status,
            202
        );
        let unavailable = execute(
            &mut scheduler,
            Operation::DiskPreparation {
                model_id: "old".into(),
                model_variant_id: "v1".into(),
                plan: "qwen06-auto".into(),
                start: true,
            },
            now,
        );
        assert_eq!(unavailable.status, 404);
    }

    #[test]
    fn disable_blocks_new_work_preserving_query_cancel_and_original_receipt_across_restart() {
        let now = Instant::now();
        let root = std::env::temp_dir().join(format!("compute-catalog-receipt-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut scheduler =
            Scheduler::new([test_node()]).with_admissions(Journal::open(&root).unwrap());
        register_example(&mut scheduler);
        let id = Uuid::new_v4();
        let original = || submit_example(id, "example", "", "unchanged");
        assert_eq!(execute(&mut scheduler, original(), now).status, 202);
        scheduler.catalog_disable("example", "v1").unwrap();
        let prepare = Operation::DiskPreparation {
            model_id: "example".into(),
            model_variant_id: "v1".into(),
            plan: "Example-1B-auto".into(),
            start: true,
        };
        assert_eq!(execute(&mut scheduler, prepare, now).status, 409);
        let caps = Operation::Capabilities {
            model_id: "example".into(),
            model_variant_id: "v1".into(),
            plan: "Example-1B-auto".into(),
        };
        assert_eq!(
            execute(&mut scheduler, caps, now).body["supported_modes"],
            json!([])
        );
        let mut fresh = submit_example(Uuid::new_v4(), "example", "Example-1B-auto", "new");
        if let Operation::Submit { stream_mode, .. } = &mut fresh {
            *stream_mode = Some(web::Mode::Thinking);
        }
        assert_eq!(
            execute(&mut scheduler, fresh, now).body["error"]["code"],
            "model_not_available"
        );
        assert_eq!(execute(&mut scheduler, original(), now).status, 202);
        assert_eq!(
            execute(&mut scheduler, Operation::Task { id }, now).body["state"],
            "queued"
        );
        assert_eq!(
            execute(&mut scheduler, Operation::Cancel { id }, now).body["state"],
            "cancelled"
        );
        drop(scheduler);
        let mut reopened = Scheduler::new([]).with_admissions(Journal::open(&root).unwrap());
        assert_eq!(
            execute(&mut reopened, original(), now).body["state"],
            "cancelled"
        );
        let conflict = execute(
            &mut reopened,
            submit_example(id, "example", "", "changed"),
            now,
        );
        assert_eq!(conflict.body["error"]["code"], "idempotency_conflict");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_registered_resource_shapes_parse() {
        for resource in ["prepare", "capabilities"] {
            let path = format!("/v1/models/model/variants/variant/{resource}");
            let ((model, variant), parsed) = model_resource(&path).unwrap();
            assert_eq!(
                (model.as_str(), variant.as_str(), parsed),
                ("model", "variant", resource)
            );
        }
        for invalid in [
            "",
            "/v1/models/a/variants/../prepare",
            "/v1/models/a/variants/b/prepare/",
            "/v1/models/a/variants/b/pull",
        ] {
            assert!(model_resource(invalid).is_none());
        }
    }

    #[test]
    fn unavailable_route_status_is_readable_and_health_stays_independent() {
        let now = Instant::now();
        let mut scheduler = Scheduler::new([]);
        for (start, status) in [(false, 200), (true, 409)] {
            let reply = execute(
                &mut scheduler,
                Operation::DiskPreparation {
                    plan: "mapped".into(),
                    model_id: "model".into(),
                    model_variant_id: "variant".into(),
                    start,
                },
                now,
            );
            assert_eq!(reply.status, status);
            assert_eq!(
                reply.body,
                json!({"schema_version":1, "model_id":"model", "model_variant_id":"variant", "state":"unavailable"})
            );
        }
        assert_eq!(
            execute(&mut scheduler, Operation::Health, now).body,
            json!({"status":"up", "model_registration":"manual", "admission":{
                "queued_replay_supported":true, "web_queue_timeout_seconds":null,
                "queue_window":64, "task_window":256
            }})
        );
    }
}
