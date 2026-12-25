#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

pub mod local_node;
pub mod tls;
pub mod web;

use std::{io, time::Duration};

use local_node::{Failure, Inventory, Output, Run};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

pub const VERSION: u32 = 1;
pub const MAX_IN_FLIGHT: usize = 4;
pub const FRAME_LIMIT: usize = 1024 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_secs(8);
pub const HEARTBEAT: Duration = Duration::from_secs(2);
pub const TASK_DEADLINE: Duration = Duration::from_secs(930);
pub const MAX_PREPARE_RECIPE_BYTES: usize = 256 * 1024;

/// The two original pilot routes were published under abbreviated plan names.
pub fn canonical_plan_name(name: &str) -> &str {
    match name {
        "qwen06-auto" => "Qwen3-0.6B-auto",
        "qwen17-auto" => "Qwen3-1.7B-auto",
        other => other,
    }
}

/// Stable input for hashes stored by the original local submit-web interface.
pub fn legacy_plan_name(name: &str) -> &str {
    match name {
        "Qwen3-0.6B-auto" => "qwen06-auto",
        "Qwen3-1.7B-auto" => "qwen17-auto",
        other => other,
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareSource {
    pub sha256: String,
    pub recipe: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrepareState {
    Running,
    Ready,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrepareStatus {
    pub model: String,
    pub state: PrepareState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareTicketRequest {
    pub plan: String,
    pub source_sha256: String,
}

#[derive(Serialize, Deserialize)]
pub struct Heartbeat {
    pub version: u32,
    pub inventory: Option<Inventory>,
    pub available_slots: usize,
    pub result: Option<Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<web::Registration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewarm_failed: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prepare_plans: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prepare_source_plans: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_published_models: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_status: Option<PrepareStatus>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runtime_ticket_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_ticket: Option<PrepareTicketRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streaming_attempts: Vec<Uuid>,
}

#[derive(Serialize, Deserialize)]
pub struct Assignment {
    pub id: Uuid,
    pub attempt: Uuid,
    pub run: Run,
    pub plan: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<web::Grant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<web::StreamGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<web::Mode>,
}

#[derive(Serialize, Deserialize)]
pub struct Report {
    pub attempt: Uuid,
    pub result: Result<Output, Failure>,
}

#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub version: u32,
    pub node_id: String,
    pub assignments: Vec<Assignment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancel_attempts: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewarm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_source: Option<PrepareSource>,
}

pub async fn receive<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    max: usize,
) -> io::Result<T> {
    let size = stream.read_u32().await? as usize;
    if size == 0 || size > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "控制消息大小无效",
        ));
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(Into::into)
}

pub async fn send<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &T,
    max: usize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "控制消息超过限制",
        ));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_nodes_neither_offer_nor_request_preparation() {
        let raw =
            serde_json::json!({"version":1,"inventory":null,"available_slots":4,"result":null});
        let heartbeat: Heartbeat = serde_json::from_value(raw.clone()).unwrap();
        assert!(heartbeat.prepare_plans.is_empty());
        assert!(heartbeat.prepare_status.is_none());
        assert_eq!(serde_json::to_value(heartbeat).unwrap(), raw);
        let raw = serde_json::json!({"version":1,"node_id":"old","assignments":[]});
        let mut reply: Reply = serde_json::from_value(raw.clone()).unwrap();
        assert!(reply.prepare.is_none());
        assert_eq!(serde_json::to_value(&reply).unwrap(), raw);
        reply.prepare = Some("small".into());
        assert_eq!(serde_json::to_value(reply).unwrap()["prepare"], "small");
        let status = PrepareStatus {
            model: "small".into(),
            state: PrepareState::Running,
        };
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({"model":"small","state":"running"})
        );
    }
}
