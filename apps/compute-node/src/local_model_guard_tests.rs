//! Loopback runner tests. All prompts, usage and SSE frames are synthetic.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::generation_policy::{self, OutputLimit, Policy};
use platform_node_link::web::{EventKind, Mode};

#[derive(Default)]
struct Observed {
    generation: Mutex<Option<Value>>,
    stream_closed: AtomicBool,
    erased_slot: Mutex<Option<u8>>,
}

struct Engine {
    url: String,
    observed: Arc<Observed>,
    job: tokio::task::JoinHandle<()>,
}

async fn request(socket: &mut tokio::net::TcpStream) -> (String, Value) {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0; 2048];
        let count = timeout(Duration::from_secs(3), socket.read(&mut chunk))
            .await
            .expect("test request arrived")
            .unwrap();
        assert!(count > 0, "HTTP request ended before headers");
        bytes.extend_from_slice(&chunk[..count]);
        assert!(bytes.len() < 65_536, "bounded test request");
        if let Some(index) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let header = std::str::from_utf8(&bytes[..header_end]).unwrap();
    let target = header
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let length = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < header_end + length {
        let mut chunk = [0; 2048];
        let count = timeout(Duration::from_secs(3), socket.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&chunk[..count]);
    }
    let body = if length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap()
    };
    (target, body)
}

async fn response(socket: &mut tokio::net::TcpStream, status: u16, body: &str) {
    let header = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(header.as_bytes()).await.unwrap();
    socket.write_all(body.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

async fn engine(body: String, hold_open: bool, bad_erase: bool) -> Engine {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let observed = Arc::new(Observed::default());
    let shared = Arc::clone(&observed);
    let job = tokio::spawn(async move {
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (mut socket, _) = timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("generation and erase requests")
                .unwrap();
            let shared = Arc::clone(&shared);
            let body = body.clone();
            handlers.push(tokio::spawn(async move {
                let (target, received) = request(&mut socket).await;
                if target == "/v1/chat/completions" {
                    *shared.generation.lock().unwrap() = Some(received);
                    if hold_open {
                        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
                        socket.write_all(format!("{:x}\r\n", body.len()).as_bytes()).await.unwrap();
                        socket.write_all(body.as_bytes()).await.unwrap();
                        socket.write_all(b"\r\n").await.unwrap();
                        socket.flush().await.unwrap();
                        // No final HTTP chunk is sent. The client must drop its
                        // response to stop this deliberately unfinished stream.
                        let mut byte = [0];
                        let closed = timeout(Duration::from_secs(3), socket.read(&mut byte))
                            .await
                            .expect("loop detection must close the HTTP stream");
                        assert!(
                            matches!(closed, Ok(0))
                                || closed.is_err_and(|error| matches!(error.kind(),
                                    io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof)),
                            "unexpected data after generation request"
                        );
                        shared.stream_closed.store(true, Ordering::SeqCst);
                    } else {
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        socket.write_all(header.as_bytes()).await.unwrap();
                        socket.write_all(body.as_bytes()).await.unwrap();
                        socket.shutdown().await.unwrap();
                    }
                } else {
                    let id = target.strip_prefix("/slots/").and_then(|value| value.strip_suffix("?action=erase")).unwrap().parse::<u8>().unwrap();
                    *shared.erased_slot.lock().unwrap() = Some(id);
                    if hold_open {
                        timeout(Duration::from_secs(3), async {
                            while !shared.stream_closed.load(Ordering::SeqCst) {
                                sleep(Duration::from_millis(5)).await;
                            }
                        }).await.expect("erase must follow stream disconnect");
                    }
                    let reported = if bad_erase { id.saturating_add(1) } else { id };
                    response(&mut socket, 200, &json!({"id_slot":reported,"n_erased":7}).to_string()).await;
                }
            }));
        }
        for handler in handlers {
            handler.await.unwrap();
        }
    });
    Engine {
        url: format!("http://{address}"),
        observed,
        job,
    }
}

fn connection(url: String, spec: &ModelSpec) -> RunnerConnection {
    RunnerConnection {
        online_experience: spec.online_experience.clone(),
        url,
        key: "synthetic-test-only".into(),
        client: runner_client_builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .build()
            .unwrap(),
    }
}

fn spec(slots: u8) -> ModelSpec {
    let result: ModelSpec = serde_json::from_value(json!({
        "schema_version":1,"model_id":"test-model","variant_id":"test-variant",
        "runtime_id":"test-runtime","model_file":"test.gguf","model_sha256":"a".repeat(64),
        "runtime_files":{"llama-server":"b".repeat(64)},"context_tokens":2048,
        "parallel_slots":slots,"output_tokens":800,"gpu_layers":1,"cpu_threads":1,
        "vram_mib":512,"memory_mib":1024,
        "online_experience":{"revision":1,"execution_config_sha256":"c".repeat(64),
            "environment_version_id":"test-environment","request_profiles":{"normal":{},"thinking":{}}}
    })).unwrap();
    result.validate_template().unwrap();
    result
}

fn unlimited_policy() -> (tempfile::TempDir, Policy) {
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
        socket: runtime.join("node.sock"),
        runtime,
    };
    generation_policy::set(&paths, OutputLimit::Unlimited).unwrap();
    (root, generation_policy::load(&paths).unwrap())
}

fn frame(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn completed(text: &str, stop: &str, usage: Value) -> String {
    frame(json!({"choices":[{"delta":{"content":text}}]}))
        + &frame(
            json!({"choices":[{"delta":{},"finish_reason":stop}],"usage":usage,
            "timings":{"predicted_ms":1000.0,"predicted_per_second":123.0}}),
        )
        + "data: [DONE]\n\n"
}

#[test]
fn unlimited_cli_still_streams_internally_and_preserves_more_than_800_authoritative_tokens() {
    lifecycle::runtime().unwrap().block_on(async {
        let spec = spec(1);
        let (_root, policy) = unlimited_policy();
        let text: String = (0..180)
            .map(|index| format!("第{index}条说明内容与序号一一对应。\n"))
            .collect();
        let fixture = engine(
            completed(
                &text,
                "stop",
                json!({"prompt_tokens":9,"completion_tokens":1205}),
            ),
            false,
            false,
        )
        .await;
        let (_cancel, mut receiver) = watch::channel(false);
        let result = connection(fixture.url.clone(), &spec)
            .run_task(&spec, 0, "synthetic prompt", &mut receiver, None, &policy)
            .await
            .unwrap();
        let answer = result.into_answer().unwrap();
        assert_eq!(answer.text, text);
        assert_eq!(answer.output_tokens, Some(1205));
        assert_eq!(answer.input_tokens, Some(9));
        assert_eq!(answer.stop_reason.as_deref(), Some("stop"));
        assert_eq!(answer.usage_status, "known");
        assert_eq!(spec.output_tokens, 800);
        let sent = fixture.observed.generation.lock().unwrap().clone().unwrap();
        assert_eq!(sent["max_tokens"], -1);
        assert_eq!(sent["stream"], true);
        assert_eq!(sent["stream_options"]["include_usage"], true);
        assert_eq!(sent["id_slot"], 0);
        assert_eq!(*fixture.observed.erased_slot.lock().unwrap(), Some(0));
        fixture.job.await.unwrap();
    });
}

#[test]
fn normal_stream_preserves_length_reason_and_distinguishes_real_zero_from_missing_usage() {
    lifecycle::runtime().unwrap().block_on(async {
        for usage in [json!({"prompt_tokens":0,"completion_tokens":0}), Value::Null] {
            let fixture = engine(completed("终态示例", "length", usage.clone()), false, false).await;
            let response = connection(fixture.url.clone(), &spec(1)).submit_mode("test", Some(0), -1, Duration::from_secs(3), None, true).await.unwrap();
            let answer = parse_stream(response, None).await.unwrap();
            assert_eq!(answer.stop_reason.as_deref(), Some("length"));
            if usage.is_null() {
                assert_eq!(answer.input_tokens, None);
                assert_eq!(answer.output_tokens, None);
                assert_eq!(answer.usage_status, "unknown");
            } else {
                assert_eq!(answer.input_tokens, Some(0));
                assert_eq!(answer.output_tokens, Some(0));
                assert_eq!(answer.usage_status, "known");
            }
            // parse_stream does not own slot cleanup. Exercise its separate
            // fixture endpoint so every mock connection is explicitly joined.
            let mut socket = tokio::net::TcpStream::connect(fixture.url.strip_prefix("http://").unwrap()).await.unwrap();
            socket.write_all(b"POST /slots/0?action=erase HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut discarded = Vec::new();
            socket.read_to_end(&mut discarded).await.unwrap();
            fixture.job.await.unwrap();
        }
    });
}

#[test]
fn chinese_text_loop_closes_http_and_cleans_single_slot_without_trusting_partial_usage() {
    lifecycle::runtime().unwrap().block_on(async {
        let repeated = "这是模型持续重复输出的同一段测试内容。".repeat(160);
        let body = frame(json!({"choices":[{"delta":{"content":repeated}}],"usage":{"prompt_tokens":7,"completion_tokens":123}}))
            + &frame(json!({"choices":[{"delta":{"content":"FUTURE_AFTER_LOOP"}}]}));
        let fixture = engine(body, true, false).await;
        let spec = spec(1);
        let (_root, policy) = unlimited_policy();
        let (_cancel, mut receiver) = watch::channel(false);
        let answer = connection(fixture.url.clone(), &spec).run_task(&spec, 0, "test", &mut receiver, None, &policy).await.unwrap().into_answer().unwrap();
        assert_eq!(answer.stop_reason.as_deref(), Some("repetition"));
        assert!(!answer.text.is_empty() && answer.text.len() < repeated.len());
        assert!(!answer.text.contains("FUTURE_AFTER_LOOP"));
        assert_eq!(answer.input_tokens, None);
        assert_eq!(answer.output_tokens, None);
        assert_eq!(answer.generation_duration_ms, None);
        assert_eq!(answer.tokens_per_second, None);
        assert_eq!(answer.usage_status, "unknown");
        assert!(fixture.observed.stream_closed.load(Ordering::SeqCst));
        assert_eq!(*fixture.observed.erased_slot.lock().unwrap(), Some(0));
        fixture.job.await.unwrap();
    });
}

#[test]
fn reasoning_loop_does_not_accept_same_frame_body_or_later_frames_and_erases_exact_parallel_slot() {
    lifecycle::runtime().unwrap().block_on(async {
        let repeated = "接下来我们继续分析这个相同的问题。".repeat(100);
        let body = frame(json!({"choices":[{"delta":{"reasoning_content":repeated,"content":"BODY_IN_SAME_FRAME"}}]}))
            + &frame(json!({"choices":[{"delta":{"content":"LATER_FRAME_BODY"}}]}));
        let fixture = engine(body, true, false).await;
        let spec = spec(4);
        let (_root, policy) = unlimited_policy();
        let (_cancel, mut receiver) = watch::channel(false);
        let streams = crate::model_stream::Streams::default();
        let stream = streams.insert(uuid::Uuid::new_v4()).unwrap();
        let answer = connection(fixture.url.clone(), &spec).run_task(&spec, 2, "test", &mut receiver, Some((&stream, Mode::Thinking)), &policy).await.unwrap().into_answer().unwrap();
        assert!(answer.text.is_empty());
        let reasoning = answer.reasoning_text.as_ref().unwrap();
        assert!(!reasoning.is_empty() && reasoning.len() < repeated.len());
        assert_eq!(answer.stop_reason.as_deref(), Some("repetition"));
        assert_eq!(answer.usage_status, "unknown");
        let events = stream.events(0).await.unwrap();
        assert!(events.iter().all(|event| matches!(event.kind, EventKind::ReasoningDelta)));
        assert_eq!(events.iter().map(|event| event.delta.as_str()).collect::<String>(), *reasoning);
        assert_eq!(*fixture.observed.erased_slot.lock().unwrap(), Some(2));
        let sent = fixture.observed.generation.lock().unwrap().clone().unwrap();
        assert_eq!(sent["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(sent["id_slot"], 2);
        fixture.job.await.unwrap();
    });
}

#[test]
fn body_and_reasoning_reuse_of_a_short_passage_is_not_cross_channel_repetition() {
    let common = "这一段说明可以同时出现在分析和最终回答中。".repeat(3);
    let mut answer = StreamAnswer::default();
    assert_eq!(
        answer
            .delta(EventKind::ReasoningDelta, &common, None)
            .unwrap(),
        None
    );
    assert_eq!(
        answer.delta(EventKind::TextDelta, &common, None).unwrap(),
        None
    );
    let answer = answer.finish().unwrap();
    assert_eq!(answer.text, common);
    assert_eq!(answer.reasoning_text.as_deref(), Some(common.as_str()));
    assert_ne!(answer.stop_reason.as_deref(), Some("repetition"));
}

#[test]
fn invalid_cleanup_confirmation_fails_instead_of_returning_a_reusable_success() {
    lifecycle::runtime().unwrap().block_on(async {
        let fixture = engine(
            completed(
                "完整回答",
                "stop",
                json!({"prompt_tokens":3,"completion_tokens":4}),
            ),
            false,
            true,
        )
        .await;
        let spec = spec(4);
        let (_root, policy) = unlimited_policy();
        let (_cancel, mut receiver) = watch::channel(false);
        let result = connection(fixture.url.clone(), &spec)
            .run_task(&spec, 3, "test", &mut receiver, None, &policy)
            .await;
        assert!(result.is_err());
        assert!(result.err().unwrap().contains("未确认指定槽位已清理"));
        assert_eq!(*fixture.observed.erased_slot.lock().unwrap(), Some(3));
        fixture.job.await.unwrap();
    });
}
