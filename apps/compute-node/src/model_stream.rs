use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use platform_node_link::{
    local_node::StreamBatch,
    web::{Event, EventKind, MAX_EVENTS_PER_BATCH, RESULT_TTL, STREAM_WAIT},
};
use tokio::sync::watch;
use uuid::Uuid;

const MAX_STREAMS: usize = 128;
const MAX_BYTES: usize = 40 * 1024;

#[derive(Default)]
pub(super) struct Streams(Mutex<HashMap<Uuid, Arc<Stream>>>);

pub(super) struct Stream {
    data: Mutex<Data>,
    update: watch::Sender<usize>,
}

#[derive(Default)]
struct Data {
    events: Vec<Event>,
    bytes: usize,
    finished: Option<Instant>,
}

impl Streams {
    pub fn insert(&self, attempt: Uuid) -> Result<Arc<Stream>, String> {
        let mut streams = self.0.lock().unwrap();
        streams.retain(|_, stream| {
            stream
                .data
                .lock()
                .unwrap()
                .finished
                .is_none_or(|finished| finished.elapsed() < RESULT_TTL)
        });
        if streams.len() >= MAX_STREAMS || streams.contains_key(&attempt) {
            return Err("流式缓存已满或该流式尝试已登记。".into());
        }
        let stream = Arc::new(Stream {
            data: Mutex::default(),
            update: watch::channel(0).0,
        });
        streams.insert(attempt, Arc::clone(&stream));
        Ok(stream)
    }

    pub fn get(&self, attempt: Uuid) -> Option<Arc<Stream>> {
        self.0.lock().unwrap().get(&attempt).cloned()
    }
}

impl Stream {
    pub fn push(&self, kind: EventKind, delta: &str) -> Result<(), String> {
        if delta.is_empty() {
            return Ok(());
        }
        let mut data = self.data.lock().unwrap();
        if data.finished.is_some() {
            return Err("流式任务已结束。".into());
        }
        if data.bytes.saturating_add(delta.len()) > MAX_BYTES || data.events.len() >= 8192 {
            return Err("模型增量输出超出大小限制。".into());
        }
        data.bytes += delta.len();
        // Split on UTF-8 boundaries so even a single unusually large runner
        // delta always fits an iroh result frame.
        let mut rest = delta;
        while !rest.is_empty() {
            let boundary = rest.floor_char_boundary(rest.len().min(2048));
            let (chunk, remaining) = rest.split_at(boundary);
            let sequence = data.events.len() as u64 + 1;
            data.events.push(Event {
                sequence,
                kind: kind.clone(),
                delta: chunk.to_owned(),
            });
            rest = remaining;
        }
        self.update.send_replace(data.events.len());
        Ok(())
    }

    pub fn finish(&self) {
        let mut data = self.data.lock().unwrap();
        data.finished.get_or_insert_with(Instant::now);
        self.update.send_replace(data.events.len());
    }

    #[cfg(test)]
    pub async fn events(&self, after: u64) -> Result<Vec<Event>, String> {
        self.batch(after).await.map(|batch| batch.events)
    }

    pub async fn batch(&self, after: u64) -> Result<StreamBatch, String> {
        let mut changes = self.update.subscribe();
        let deadline = tokio::time::Instant::now() + STREAM_WAIT;
        loop {
            {
                let data = self.data.lock().unwrap();
                if data.finished.is_some_and(|at| at.elapsed() >= RESULT_TTL) {
                    return Err("流式结果已清理。".into());
                }
                let index = usize::try_from(after)
                    .ok()
                    .filter(|&i| i <= data.events.len())
                    .ok_or("流式游标超出已生成范围。")?;
                let mut events = Vec::new();
                let mut size = 256;
                for event in data.events[index..].iter().take(MAX_EVENTS_PER_BATCH) {
                    size += serde_json::to_vec(event)
                        .map_err(|error| error.to_string())?
                        .len()
                        + 1;
                    if size > platform_node_link::web::FRAME_MAX {
                        break;
                    }
                    events.push(event.clone());
                }
                if !events.is_empty() || data.finished.is_some() {
                    let finished =
                        data.finished.is_some() && index + events.len() == data.events.len();
                    return Ok(StreamBatch { events, finished });
                }
            }
            if tokio::time::timeout_at(deadline, changes.changed())
                .await
                .is_err()
            {
                return Ok(StreamBatch {
                    events: Vec::new(),
                    finished: false,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn completed_backlog_drains_before_finished_and_cannot_be_extended() {
        let streams = Streams::default();
        let stream = streams.insert(Uuid::new_v4()).unwrap();
        for _ in 0..300 {
            stream.push(EventKind::TextDelta, "正文").unwrap();
        }
        stream.finish();
        let finished = stream.data.lock().unwrap().finished;
        stream.finish();
        assert_eq!(stream.data.lock().unwrap().finished, finished);
        assert!(stream.push(EventKind::TextDelta, "late").is_err());
        let first = stream.batch(0).await.unwrap();
        assert_eq!(first.events.len(), 128);
        assert!(!first.finished);
        let second = stream.batch(128).await.unwrap();
        assert_eq!(second.events[0].sequence, 129);
        assert!(!second.finished);
        let last = stream.batch(256).await.unwrap();
        assert_eq!(last.events.len(), 44);
        assert!(last.finished);
        assert!(stream.batch(300).await.unwrap().finished);
        assert!(stream.batch(301).await.is_err());
        stream.data.lock().unwrap().finished = Some(Instant::now() - RESULT_TTL);
        assert!(stream.batch(0).await.is_err());
    }

    #[tokio::test]
    async fn empty_batch_keeps_cursor_and_events_can_be_reread() {
        let streams = Streams::default();
        let attempt = Uuid::new_v4();
        let stream = streams.insert(attempt).unwrap();
        assert!(stream.events(0).await.unwrap().is_empty());
        stream.push(EventKind::ReasoningDelta, "first").unwrap();
        stream.push(EventKind::TextDelta, "second").unwrap();
        let first = stream.events(0).await.unwrap();
        assert_eq!(
            first.iter().map(|event| event.sequence).collect::<Vec<_>>(),
            [1, 2]
        );
        let resumed = stream.events(1).await.unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(
            (resumed[0].sequence, resumed[0].delta.as_str()),
            (2, "second")
        );
        stream.finish();
        assert!(stream.events(2).await.unwrap().is_empty());
    }
}
