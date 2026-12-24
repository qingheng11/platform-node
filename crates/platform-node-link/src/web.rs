use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
    signature::{UnparsedPublicKey, ED25519},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::local_node::{Output, Run};

pub const ALPN: &str = "/compute/scheduled-experience/1";
pub const FRAME_MAX: usize = 64 * 1024;
pub const RESULT_TTL: Duration = Duration::from_secs(120);
pub const STREAM_WAIT: Duration = Duration::from_secs(4);
pub const STREAM_FOLLOW_MAX: Duration = Duration::from_secs(30);
pub const STREAM_TICKET_TTL: u64 = 60;
pub const MAX_EVENTS_PER_BATCH: usize = 128;

// Synthetic identifiers shared by the integration fixtures.
pub const STREAM_PILOT_MODEL: &str = "model_fixture_small";
pub const STREAM_PILOT_VARIANT: &str = "mv_fixture_small";
mod profile;
pub use profile::{ModelCapabilities, OnlineExperience, RequestProfiles, Sampling};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Mode {
    #[default]
    Normal,
    Thinking,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Thinking => "THINKING",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamGrant {
    pub mode: Mode,
    pub key: [u8; 32],
}

impl StreamGrant {
    pub fn new(mode: Mode) -> Option<Self> {
        let mut key = [0; 32];
        SystemRandom::new().fill(&mut key).ok()?;
        Some(Self { mode, key })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EventKind {
    TextDelta,
    ReasoningDelta,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub sequence: u64,
    pub kind: EventKind,
    pub delta: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Read {
    Stream(StreamRead),
    Result(Attach),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StreamRead {
    Stream {
        task_id: Uuid,
        attempt_id: Uuid,
        ticket: String,
        after: u64,
    },
    StreamFollow {
        task_id: Uuid,
        attempt_id: Uuid,
        ticket: String,
        after: u64,
    },
}

pub struct StreamBinding<'a> {
    pub task: Uuid,
    pub attempt: Uuid,
    pub run: &'a Run,
    pub target: &'a Target,
    pub browser: &'a str,
}

pub fn unix_seconds() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn unhex<const N: usize>(input: &str) -> Option<[u8; N]> {
    if input.len() != N * 2
        || !input
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&input[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

impl StreamBinding<'_> {
    fn payload(&self, nonce: Uuid, expires: u64) -> Vec<u8> {
        let mut data = b"compute:scheduled-experience:stream-read:v1\0".to_vec();
        data.extend(self.task.as_bytes());
        data.extend(self.attempt.as_bytes());
        data.extend(nonce.as_bytes());
        data.extend(expires.to_be_bytes());
        let target = self.target.signing_bytes(self.run);
        data.extend((target.len() as u64).to_be_bytes());
        data.extend(target);
        data.extend(self.browser.as_bytes());
        data
    }

    pub fn issue(&self, key: &[u8; 32], now: u64) -> (String, u64) {
        self.issue_until(key, now + STREAM_TICKET_TTL)
    }

    pub fn issue_until(&self, key: &[u8; 32], expires: u64) -> (String, u64) {
        let nonce = Uuid::new_v4();
        let signature = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, key),
            &self.payload(nonce, expires),
        );
        let tag: String = signature
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (format!("{nonce}.{expires}.{tag}"), expires)
    }

    pub fn verify(
        &self,
        key: &[u8; 32],
        token: &str,
        now: u64,
    ) -> Result<(Uuid, u64), &'static str> {
        if token.len() > 125 {
            return Err("ticket_invalid");
        }
        let mut parts = token.split('.');
        let nonce = parts
            .next()
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or("ticket_invalid")?;
        let expires = parts
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or("ticket_invalid")?;
        let tag = parts.next().and_then(unhex::<32>).ok_or("ticket_invalid")?;
        if parts.next().is_some() || token.split('.').next() != Some(nonce.to_string().as_str()) {
            return Err("ticket_invalid");
        }
        hmac::verify(
            &hmac::Key::new(hmac::HMAC_SHA256, key),
            &self.payload(nonce, expires),
            &tag,
        )
        .map_err(|_| "ticket_invalid")?;
        if expires <= now {
            return Err("ticket_expired");
        }
        Ok((nonce, expires))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub endpoint_id: String,
    pub relay_url: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub target: Target,
    pub signature: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub browser_endpoint_id: String,
    pub ticket: Uuid,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attach {
    pub task_id: Uuid,
    pub attempt_id: Uuid,
    pub ticket: Uuid,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Result {
        attempt_id: Uuid,
        output: Output,
    },
    StreamEvents {
        task_id: Uuid,
        attempt_id: Uuid,
        events: Vec<Event>,
    },
    StreamEnd {
        task_id: Uuid,
        attempt_id: Uuid,
        after: u64,
        reason: String,
    },
    Error {
        code: String,
    },
}

pub fn endpoint_bytes(id: &str) -> Option<[u8; 32]> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

pub fn valid_relay(url: &str) -> bool {
    url.len() <= 256
        && url.starts_with("https://")
        && url.len() > 8
        && !url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b"@?#\\".contains(&b))
}

impl Target {
    pub fn signing_bytes(&self, run: &Run) -> Vec<u8> {
        let mut bytes = b"compute:scheduled-experience:endpoint:v1\0".to_vec();
        bytes.extend(run.installation_id.as_bytes());
        bytes.extend(run.run_id.as_bytes());
        bytes.extend(run.generation.to_be_bytes());
        bytes.extend(self.endpoint_id.as_bytes());
        bytes.extend(self.relay_url.as_bytes());
        bytes
    }
}

impl Registration {
    pub fn verify(&self, run: &Run, relay: &str) -> bool {
        self.target.relay_url == relay
            && self.signature.len() == 64
            && endpoint_bytes(&self.target.endpoint_id).is_some_and(|key| {
                UnparsedPublicKey::new(&ED25519, key)
                    .verify(&self.target.signing_bytes(run), &self.signature)
                    .is_ok()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn continuous_reads_are_opt_in_and_keep_existing_frame_shapes() {
        let task = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        for mode in ["stream", "stream_follow"] {
            let value = serde_json::json!({"type":mode, "task_id":task,
                "attempt_id":attempt, "ticket":"opaque", "after":17});
            let request: StreamRead = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), value);
        }
        let events = serde_json::json!({"type":"stream_events", "task_id":task,
            "attempt_id":attempt, "events":[]});
        let response: Response = serde_json::from_value(events.clone()).unwrap();
        assert_eq!(serde_json::to_value(response).unwrap(), events);
        let end = serde_json::json!({"type":"stream_end", "task_id":task,
            "attempt_id":attempt, "after":17, "reason":"finished"});
        let response: Response = serde_json::from_value(end.clone()).unwrap();
        assert_eq!(serde_json::to_value(response).unwrap(), end);
    }

    #[test]
    fn streaming_tickets_are_unique_and_bound_to_attempt_and_peer() {
        let run = Run {
            installation_id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            generation: 1,
        };
        let target = Target {
            endpoint_id: "c".repeat(64),
            relay_url: "https://relay.example.invalid/".into(),
        };
        let binding = StreamBinding {
            task: Uuid::new_v4(),
            attempt: Uuid::new_v4(),
            run: &run,
            target: &target,
            browser: &"d".repeat(64),
        };
        let grant = StreamGrant::new(Mode::Thinking).unwrap();
        let (ticket, expires) = binding.issue(&grant.key, 100);
        let (reissue, _) = binding.issue(&grant.key, 100);
        assert_ne!(ticket, reissue);
        assert_eq!(expires, 160);
        assert!(binding.verify(&grant.key, &ticket, 159).is_ok());
        assert_eq!(
            binding.verify(&grant.key, &ticket, 160),
            Err("ticket_expired")
        );
        let (near_expiry, expires) = binding.issue_until(&grant.key, 151);
        assert_eq!(expires, 151);
        assert!(binding.verify(&grant.key, &near_expiry, 150).is_ok());
        assert_eq!(
            binding.verify(&grant.key, &near_expiry, 151),
            Err("ticket_expired")
        );
        let changed = StreamBinding {
            browser: &"a".repeat(64),
            ..binding
        };
        assert_eq!(
            changed.verify(&grant.key, &ticket, 150),
            Err("ticket_invalid")
        );
    }

    #[test]
    fn registration_signature_binds_installation_generation_endpoint_and_relay() {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let mut run = Run {
            installation_id: Uuid::from_u128(1),
            run_id: Uuid::from_u128(2),
            generation: 3,
        };
        let target = Target {
            endpoint_id: pair
                .public_key()
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            relay_url: "https://relay.example.invalid/".into(),
        };
        let signature = pair.sign(&target.signing_bytes(&run)).as_ref().to_vec();
        let registration = Registration { target, signature };
        assert!(registration.verify(&run, &registration.target.relay_url));
        assert!(!registration.verify(&run, "https://another.example.invalid/"));
        run.generation += 1;
        assert!(!registration.verify(&run, &registration.target.relay_url));
    }
}
