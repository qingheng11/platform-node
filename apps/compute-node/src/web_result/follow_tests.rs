use super::*;

use iroh::endpoint::{Connection, RecvStream};
use platform_node_link::{send, Assignment};
use serde_json::{json, Value};
use std::{os::unix::fs::PermissionsExt, time::Duration};

// This executable only answers stream-cache queries. Any accidental inference
// command fails the test and is recorded; no runner, GPU, or remote Relay is used.
const FAKE_NODE: &str = r#"#!/usr/bin/env python3
import json
import pathlib
import sys
import time

root = pathlib.Path(__file__).parent
with (root / 'calls').open('a') as out:
    out.write(sys.argv[1] + '\n')
if sys.argv[1] != 'model-stream-events':
    raise SystemExit(71)
cfg = json.loads((root / 'fixture.json').read_text())
if sys.argv[sys.argv.index('--expected-run') + 1] != cfg['run']:
    raise SystemExit(72)
after = int(sys.argv[3])
if not 0 <= after <= cfg['total']:
    raise SystemExit(73)
barrier = cfg.get('barrier_after')
if barrier is not None and after >= barrier:
    (root / 'waiting').touch()
    deadline = time.monotonic() + 7
    while not (root / 'release').exists():
        if time.monotonic() >= deadline:
            raise SystemExit(74)
        time.sleep(0.005)
if cfg.get('empty_first') and not (root / 'empty-returned').exists():
    (root / 'empty-returned').touch()
    print(json.dumps({'events': [], 'finished': False}))
    raise SystemExit(0)
last = min(after + cfg['batch_size'], cfg['total'])
events = [{'sequence': i, 'kind': 'REASONING_DELTA' if i == 1 else 'TEXT_DELTA',
           'delta': 'part-' + str(i)} for i in range(after + 1, last + 1)]
print(json.dumps({'events': events, 'finished': last == cfg['total']}))
"#;

async fn endpoint() -> Endpoint {
    Endpoint::builder(Minimal)
        .clear_ip_transports()
        .clear_relay_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .alpns(vec![web::ALPN.as_bytes().to_vec()])
        .bind()
        .await
        .unwrap()
}

struct Fixture {
    directory: tempfile::TempDir,
    browser: Endpoint,
    service: Arc<Service>,
    listener: tokio::task::JoinHandle<()>,
    assignment: Assignment,
}

impl Fixture {
    async fn new(
        total: u64,
        batch_size: u64,
        barrier_after: Option<u64>,
        empty_first: bool,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("node-fixture.py");
        std::fs::write(&binary, FAKE_NODE).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let browser = endpoint().await;
        let node_endpoint = endpoint().await;
        let service = Arc::new(Service {
            target: web::Target {
                endpoint_id: node_endpoint.id().to_string(),
                relay_url: "https://unused.test/".into(),
            },
            endpoint: node_endpoint,
            relay: None,
            cache: Mutex::default(),
        });
        let run = Run {
            installation_id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            generation: 1,
        };
        std::fs::write(
            directory.path().join("fixture.json"),
            serde_json::to_vec(&json!({
                "run": run.run_id,
                "total": total,
                "batch_size": batch_size,
                "barrier_after": barrier_after,
                "empty_first": empty_first,
            }))
            .unwrap(),
        )
        .unwrap();
        let assignment = Assignment {
            mode: None,
            id: Uuid::new_v4(),
            attempt: Uuid::new_v4(),
            run,
            plan: "test-only".into(),
            prompt: String::new(),
            web: Some(web::Grant {
                browser_endpoint_id: browser.id().to_string(),
                ticket: Uuid::new_v4(),
            }),
            streaming: web::StreamGrant::new(web::Mode::Thinking),
        };
        let node = LocalNode {
            id: "test-only".into(),
            binary,
            config_home: directory.path().to_owned(),
            data_dir: directory.path().to_owned(),
            plans: Vec::new(),
        };
        service.state(Some(&assignment.run), true);
        service.start_stream(&assignment, &node);
        let listening = Arc::clone(&service);
        let listener = tokio::spawn(async move {
            let _ = listening.listen().await;
        });
        Self {
            directory,
            browser,
            service,
            listener,
            assignment,
        }
    }

    fn ticket(&self, expires: u64) -> String {
        web::StreamBinding {
            task: self.assignment.id,
            attempt: self.assignment.attempt,
            run: &self.assignment.run,
            target: self.service.target(),
            browser: &self.browser.id().to_string(),
        }
        .issue_until(&self.assignment.streaming.as_ref().unwrap().key, expires)
        .0
    }

    fn fresh_ticket(&self) -> String {
        self.ticket(web::unix_seconds().unwrap() + web::STREAM_TICKET_TTL)
    }

    async fn open(
        &self,
        browser: &Endpoint,
        ticket: String,
        after: u64,
    ) -> (Connection, RecvStream) {
        timeout(Duration::from_secs(5), async {
            let connection = browser
                .connect(self.service.endpoint.addr(), web::ALPN.as_bytes())
                .await
                .unwrap();
            let (mut send_stream, receive_stream) = connection.open_bi().await.unwrap();
            send(
                &mut send_stream,
                &web::StreamRead::StreamFollow {
                    task_id: self.assignment.id,
                    attempt_id: self.assignment.attempt,
                    ticket,
                    after,
                },
                web::FRAME_MAX,
            )
            .await
            .unwrap();
            send_stream.finish().unwrap();
            (connection, receive_stream)
        })
        .await
        .expect("loopback attachment did not open")
    }

    async fn waiting(&self) {
        timeout(Duration::from_secs(3), async {
            while !self.directory.path().join("waiting").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cache reader did not reach its test barrier");
    }

    fn release(&self) {
        std::fs::write(self.directory.path().join("release"), b"").unwrap();
    }

    async fn close(self) {
        self.release();
        self.browser.close().await;
        self.service.close().await;
        self.listener.abort();
        let _ = self.listener.await;
        let calls =
            std::fs::read_to_string(self.directory.path().join("calls")).unwrap_or_default();
        assert!(calls.lines().all(|call| call == "model-stream-events"));
    }
}

async fn frame(stream: &mut RecvStream) -> Value {
    timeout(Duration::from_secs(6), receive(stream, web::FRAME_MAX))
        .await
        .expect("follow did not produce its next frame")
        .expect("follow frame was truncated or malformed")
}

fn assert_events(value: &Value, fixture: &Fixture, start: u64, end: u64) {
    assert_eq!(value["type"], "stream_events");
    assert_eq!(value["task_id"], fixture.assignment.id.to_string());
    assert_eq!(value["attempt_id"], fixture.assignment.attempt.to_string());
    let events = value["events"].as_array().unwrap();
    assert_eq!(events.len() as u64, end - start + 1);
    for (index, event) in events.iter().enumerate() {
        let sequence = start + index as u64;
        assert_eq!(event["sequence"], sequence);
        assert_eq!(event["delta"], format!("part-{sequence}"));
    }
}

fn assert_end(value: &Value, fixture: &Fixture, after: u64, reason: &str) {
    assert_eq!(value["type"], "stream_end");
    assert_eq!(value["task_id"], fixture.assignment.id.to_string());
    assert_eq!(value["attempt_id"], fixture.assignment.attempt.to_string());
    assert_eq!(value["after"], after);
    assert_eq!(value["reason"], reason);
    // Transport completion is deliberately not a successful-task assertion.
    assert!(value.get("state").is_none());
}

#[tokio::test]
async fn follow_first_batch_is_visible_before_finish_and_drains_more_than_128_events() {
    let fixture = Fixture::new(300, 128, Some(128), false).await;
    let (connection, mut receive_stream) = fixture
        .open(&fixture.browser, fixture.fresh_ticket(), 0)
        .await;
    assert_events(&frame(&mut receive_stream).await, &fixture, 1, 128);
    fixture.waiting().await;
    assert!(!fixture.directory.path().join("release").exists());
    fixture.release();
    assert_events(&frame(&mut receive_stream).await, &fixture, 129, 256);
    assert_events(&frame(&mut receive_stream).await, &fixture, 257, 300);
    assert_end(&frame(&mut receive_stream).await, &fixture, 300, "finished");
    connection.close(0u32.into(), b"test complete");
    fixture.close().await;
}

#[tokio::test]
async fn follow_finished_cache_resumes_with_fresh_ticket_without_replaying_or_inference() {
    let fixture = Fixture::new(4, 2, Some(2), false).await;
    let ticket = fixture.fresh_ticket();
    let (connection, mut receive_stream) = fixture.open(&fixture.browser, ticket.clone(), 0).await;
    assert_events(&frame(&mut receive_stream).await, &fixture, 1, 2);
    fixture.waiting().await;
    connection.close(0u32.into(), b"test interruption");
    fixture.service.finish_stream(fixture.assignment.attempt);
    assert!(!fixture.service.has_active_stream());
    assert!(fixture.service.stream_attempts().is_empty());
    fixture.release();

    let (replay, mut replay_stream) = fixture.open(&fixture.browser, ticket, 2).await;
    let rejected = frame(&mut replay_stream).await;
    assert_eq!(rejected["type"], "error");
    assert_eq!(rejected["code"], "ticket_used");
    replay.close(0u32.into(), b"replay rejected");

    let (resumed, mut resumed_stream) = fixture
        .open(&fixture.browser, fixture.fresh_ticket(), 2)
        .await;
    assert_events(&frame(&mut resumed_stream).await, &fixture, 3, 4);
    assert_end(&frame(&mut resumed_stream).await, &fixture, 4, "finished");
    resumed.close(0u32.into(), b"test complete");
    fixture.close().await;
}

#[tokio::test]
async fn follow_wrong_peer_and_old_runtime_are_rejected_before_cache_read() {
    let fixture = Fixture::new(2, 2, None, false).await;
    let wrong_peer = endpoint().await;
    let ticket = fixture.fresh_ticket();
    let (wrong, mut wrong_stream) = fixture.open(&wrong_peer, ticket.clone(), 0).await;
    assert_eq!(frame(&mut wrong_stream).await["type"], "error");
    assert!(!fixture.directory.path().join("calls").exists());
    wrong.close(0u32.into(), b"wrong peer rejected");
    wrong_peer.close().await;

    let new_run = Run {
        run_id: Uuid::new_v4(),
        generation: fixture.assignment.run.generation + 1,
        ..fixture.assignment.run.clone()
    };
    fixture.service.state(Some(&new_run), true);
    let (stale, mut stale_stream) = fixture.open(&fixture.browser, ticket, 0).await;
    assert_eq!(frame(&mut stale_stream).await["type"], "error");
    assert!(!fixture.directory.path().join("calls").exists());
    stale.close(0u32.into(), b"old runtime rejected");
    fixture.close().await;
}

#[tokio::test]
async fn follow_runtime_change_during_cache_wait_cannot_release_late_delta() {
    let fixture = Fixture::new(2, 1, Some(1), false).await;
    let (connection, mut receive_stream) = fixture
        .open(&fixture.browser, fixture.fresh_ticket(), 0)
        .await;
    assert_events(&frame(&mut receive_stream).await, &fixture, 1, 1);
    fixture.waiting().await;
    let new_run = Run {
        run_id: Uuid::new_v4(),
        generation: fixture.assignment.run.generation + 1,
        ..fixture.assignment.run.clone()
    };
    fixture.service.state(Some(&new_run), true);
    fixture.release();
    let rejected = frame(&mut receive_stream).await;
    assert_eq!(rejected["type"], "error");
    assert_eq!(rejected["code"], "result_unavailable");
    connection.close(0u32.into(), b"runtime changed");
    fixture.close().await;
}

#[tokio::test]
async fn follow_ticket_expiration_during_cache_wait_requests_renewal_without_late_delta() {
    let fixture = Fixture::new(2, 1, Some(1), false).await;
    let expires = web::unix_seconds().unwrap() + 3;
    let (connection, mut receive_stream) = fixture
        .open(&fixture.browser, fixture.ticket(expires), 0)
        .await;
    assert_events(&frame(&mut receive_stream).await, &fixture, 1, 1);
    fixture.waiting().await;
    timeout(Duration::from_secs(4), async {
        while web::unix_seconds().unwrap() < expires {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    fixture.release();
    assert_end(
        &frame(&mut receive_stream).await,
        &fixture,
        1,
        "renew_required",
    );
    connection.close(0u32.into(), b"ticket expired");
    fixture.close().await;
}

#[tokio::test]
async fn follow_retention_expiry_rejects_even_a_fresh_ticket() {
    let fixture = Fixture::new(1, 1, None, false).await;
    fixture.service.finish_stream(fixture.assignment.attempt);
    fixture
        .service
        .cache
        .lock()
        .unwrap()
        .streams
        .get_mut(&fixture.assignment.attempt)
        .unwrap()
        .finished = Some(Instant::now() - web::RESULT_TTL - Duration::from_secs(1));
    let (connection, mut receive_stream) = fixture
        .open(&fixture.browser, fixture.fresh_ticket(), 0)
        .await;
    let rejected = frame(&mut receive_stream).await;
    assert_eq!(rejected["type"], "error");
    assert_eq!(rejected["code"], "result_unavailable");
    assert!(!fixture.directory.path().join("calls").exists());
    connection.close(0u32.into(), b"retention expired");
    fixture.close().await;
}

#[tokio::test]
async fn follow_empty_batch_does_not_end_an_unfinished_stream() {
    let fixture = Fixture::new(1, 1, None, true).await;
    let (connection, mut receive_stream) = fixture
        .open(&fixture.browser, fixture.fresh_ticket(), 0)
        .await;
    let mut next = frame(&mut receive_stream).await;
    if next["type"] == "stream_events" && next["events"] == json!([]) {
        next = frame(&mut receive_stream).await;
    }
    assert_events(&next, &fixture, 1, 1);
    assert_end(&frame(&mut receive_stream).await, &fixture, 1, "finished");
    assert!(fixture.directory.path().join("empty-returned").exists());
    connection.close(0u32.into(), b"test complete");
    fixture.close().await;
}

#[tokio::test]
async fn legacy_single_batch_still_finishes_after_one_frame() {
    use tokio::io::AsyncReadExt;
    let fixture = Fixture::new(300, 128, None, false).await;
    let connection = fixture
        .browser
        .connect(fixture.service.endpoint.addr(), web::ALPN.as_bytes())
        .await
        .unwrap();
    let (mut tx, mut rx) = connection.open_bi().await.unwrap();
    send(
        &mut tx,
        &web::StreamRead::Stream {
            task_id: fixture.assignment.id,
            attempt_id: fixture.assignment.attempt,
            ticket: fixture.fresh_ticket(),
            after: 0,
        },
        web::FRAME_MAX,
    )
    .await
    .unwrap();
    tx.finish().unwrap();
    assert_events(&frame(&mut rx).await, &fixture, 1, 128);
    let mut byte = [0u8; 1];
    assert_eq!(
        timeout(
            Duration::from_secs(2),
            AsyncReadExt::read(&mut rx, &mut byte)
        )
        .await
        .unwrap()
        .unwrap(),
        0
    );
    connection.close(0u32.into(), b"legacy test complete");
    fixture.close().await;
}
