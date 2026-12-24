//! Platform service contract for a prepared Linux runtime archive.
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Utc};
use reqwest::{
    header::{HeaderValue, ACCEPT, AUTHORIZATION, RETRY_AFTER},
    Client, StatusCode, Url,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const ENDPOINT_TEMPLATE: &str = "/api/v1/service/runtime-artifacts/{artifact_id}/download-ticket";
const SCOPE: &str = "runtime-artifacts:download";
const MAX_CREDENTIAL_BYTES: u64 = 8192;
const MAX_RESPONSE_BYTES: usize = 8192;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(8);
const TRANSIENT_BACKOFF: Duration = Duration::from_secs(3);
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationPolicy {
    #[default]
    PinnedVariants,
    PublishedLinuxExperience,
}

#[derive(Clone)]
struct IssuerIdentity {
    api_origin: String,
    service_id: String,
}

impl IssuerIdentity {
    // Pin both values in administrator-controlled configuration. A manifest
    // or a rotated credential cannot redirect the bearer token elsewhere.
    fn new(api_origin: String, service_id: String) -> Result<Self, String> {
        if !crate::queue::valid_name(&service_id)
            || !Url::parse(&api_origin).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.has_host()
                    && url.port_or_known_default() == Some(443)
                    && url.origin().ascii_serialization() == api_origin
            })
        {
            return Err("runtime_ticket_origin 必须是规范的 HTTPS 源地址（443，无路径），runtime_ticket_service_id 必须是有效的服务 ID。".into());
        }
        Ok(Self {
            api_origin,
            service_id,
        })
    }
}

#[derive(Clone)]
pub struct Issuer {
    identity: IssuerIdentity,
    credential_path: PathBuf,
    authorization_policy: AuthorizationPolicy,
    client: Client,
}

#[derive(Clone)]
pub struct RuntimeBinding {
    pub model_id: String,
    pub model_variant_id: String,
    pub environment_version_id: String,
    pub target_key: String,
    pub artifact_id: Uuid,
    pub sha256: String,
    pub size_bytes: u64,
    pub storage_origin: String,
    pub filename: Option<String>,
}

// Never derive Debug for structures carrying credentials or signed URLs.
pub struct IssuedTicket {
    pub download_url: String,
    pub expires_at: DateTime<Utc>,
    pub request_id: Uuid,
}

#[derive(Debug)]
pub struct IssueError {
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
    pub request_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    service_id: String,
    scope: String,
    access_token: String,
    expires_at: DateTime<Utc>,
    api_origin: String,
    endpoint_template: String,
    model_variant_ids: Vec<String>,
}

impl Credential {
    fn authorization(
        &self,
        identity: &IssuerIdentity,
        variant: &str,
        policy: AuthorizationPolicy,
        now: DateTime<Utc>,
    ) -> Option<HeaderValue> {
        // In delegated mode the same fixed service validates the exact published
        // Linux model/environment/artifact binding. This only permits the HTTP
        // request; a successful, fully bound platform reply is still required.
        let variant_permitted = crate::queue::valid_name(variant)
            && match policy {
                AuthorizationPolicy::PinnedVariants => self
                    .model_variant_ids
                    .iter()
                    .any(|allowed| allowed == variant),
                AuthorizationPolicy::PublishedLinuxExperience => true,
            };
        if self.service_id != identity.service_id
            || self.scope != SCOPE
            || self.api_origin != identity.api_origin
            || self.endpoint_template != ENDPOINT_TEMPLATE
            || self.expires_at <= now
            || !variant_permitted
            || !(1..=4096).contains(&self.access_token.len())
            || !self
                .access_token
                .bytes()
                .all(|byte| (0x21..=0x7e).contains(&byte))
        {
            return None;
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.access_token)).ok()?;
        value.set_sensitive(true);
        Some(value)
    }
}

fn read_credential(path: &Path) -> Option<Credential> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
        || metadata.len() > MAX_CREDENTIAL_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

#[derive(Serialize)]
struct Request<'a> {
    schema_version: u32,
    model_id: &'a str,
    model_variant_id: &'a str,
    environment_version_id: &'a str,
    target_key: &'a str,
    expected_sha256: &'a str,
}

#[derive(Deserialize)]
struct Response {
    schema_version: u32,
    model_id: String,
    model_variant_id: String,
    environment_version_id: String,
    target_key: String,
    artifact_id: Uuid,
    operating_system: String,
    download_url: String,
    expires_at: DateTime<Utc>,
    filename: String,
    size_bytes: u64,
    sha256: String,
}

impl Response {
    fn validate(
        self,
        binding: &RuntimeBinding,
        now: DateTime<Utc>,
        request_id: Uuid,
    ) -> Option<IssuedTicket> {
        let ttl = self.expires_at.signed_duration_since(now).to_std().ok()?;
        // Give the node time to receive the reply and open the download.
        // Allow minor clock skew beyond the advertised 15-minute TTL.
        if self.schema_version != 1
            || self.model_id != binding.model_id
            || self.model_variant_id != binding.model_variant_id
            || self.environment_version_id != binding.environment_version_id
            || self.target_key != binding.target_key
            || self.artifact_id != binding.artifact_id
            || self.operating_system != "LINUX"
            || self.size_bytes != binding.size_bytes
            || self.sha256 != binding.sha256
            || binding
                .filename
                .as_ref()
                .is_some_and(|name| *name != self.filename)
            || self.filename.is_empty()
            || self.filename.len() > 255
            || matches!(self.filename.as_str(), "." | "..")
            || self.filename.contains(['/', '\\'])
            || self.filename.chars().any(char::is_control)
            || !(Duration::from_secs(60)..=Duration::from_secs(16 * 60)).contains(&ttl)
            || !storage_url_allowed(&self.download_url, &binding.storage_origin)
        {
            return None;
        }
        Some(IssuedTicket {
            download_url: self.download_url,
            expires_at: self.expires_at,
            request_id,
        })
    }
}

fn storage_url_allowed(address: &str, origin: &str) -> bool {
    let Some(location) = address.split('?').next() else {
        return false;
    };
    // Keep the same path sanitation rules as the scheduler and node recipe readers.
    let raw_path = location
        .split_once("://")
        .and_then(|(_, after)| after.split_once('/'))
        .map_or("", |(_, path)| path);
    let lower = raw_path.to_ascii_lowercase();
    address.len() <= 4096
        && address.starts_with("https://")
        && !address.contains(['\\', '#'])
        && !address.chars().any(char::is_whitespace)
        && !raw_path.is_empty()
        && !raw_path.split('/').any(|part| matches!(part, "." | ".."))
        && !["%2f", "%5c", "%2e", "%25", "%00"]
            .iter()
            .any(|escape| lower.contains(escape))
        && Url::parse(address).is_ok_and(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port_or_known_default() == Some(443)
                && url.origin().ascii_serialization() == origin
        })
}

fn retry_after(
    status: StatusCode,
    value: Option<&HeaderValue>,
    now: DateTime<Utc>,
) -> Option<Duration> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        let delay = value
            .and_then(|raw| raw.to_str().ok())
            .and_then(|value| {
                value
                    .parse::<u64>()
                    .ok()
                    .map(Duration::from_secs)
                    .or_else(|| {
                        let until = DateTime::parse_from_rfc2822(value).ok()?;
                        Some(
                            until
                                .with_timezone(&Utc)
                                .signed_duration_since(now)
                                .to_std()
                                .unwrap_or_default(),
                        )
                    })
            })
            .unwrap_or(RATE_LIMIT_BACKOFF);
        return (delay <= MAX_RETRY_AFTER).then_some(delay.max(Duration::from_secs(1)));
    }
    status.is_server_error().then_some(TRANSIENT_BACKOFF)
}

fn utc_now() -> DateTime<Utc> {
    DateTime::from(SystemTime::now())
}

impl Issuer {
    pub fn configured(
        credential_path: Option<PathBuf>,
        api_origin: Option<String>,
        service_id: Option<String>,
        authorization_policy: AuthorizationPolicy,
    ) -> Result<Option<Self>, String> {
        let (credential_path, identity) = match (credential_path, api_origin, service_id) {
            (None, None, None) => return Ok(None),
            (Some(path), Some(origin), Some(id)) => (path, IssuerIdentity::new(origin, id)?),
            _ => return Err("请同时配置 runtime_ticket_credential_file、runtime_ticket_origin 和 runtime_ticket_service_id。".into()),
        };
        if !credential_path.is_absolute() {
            return Err("制品签发凭据必须使用绝对文件路径。".into());
        }
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(CLIENT_TIMEOUT)
            .build()
            .map_err(|_| "制品签发 HTTPS 客户端初始化失败。")?;
        Ok(Some(Self {
            identity,
            credential_path,
            authorization_policy,
            client,
        }))
    }

    pub async fn issue(&self, binding: &RuntimeBinding) -> Result<IssuedTicket, IssueError> {
        let request_id = Uuid::new_v4();
        let permanent = |status| IssueError {
            status,
            retry_after: None,
            request_id,
        };
        let transient = || IssueError {
            status: None,
            retry_after: Some(TRANSIENT_BACKOFF),
            request_id,
        };
        let path = self.credential_path.clone();
        let credential = tokio::task::spawn_blocking(move || read_credential(&path))
            .await
            .ok()
            .flatten()
            .ok_or_else(|| permanent(None))?;
        let authorization = credential
            .authorization(
                &self.identity,
                &binding.model_variant_id,
                self.authorization_policy,
                utc_now(),
            )
            .ok_or_else(|| permanent(None))?;
        let endpoint = format!(
            "{}/api/v1/service/runtime-artifacts/{}/download-ticket",
            self.identity.api_origin, binding.artifact_id
        );
        let mut response = self
            .client
            .post(endpoint)
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, authorization)
            .header("X-Request-Id", request_id.to_string())
            .json(&Request {
                schema_version: 1,
                model_id: &binding.model_id,
                model_variant_id: &binding.model_variant_id,
                environment_version_id: &binding.environment_version_id,
                target_key: &binding.target_key,
                expected_sha256: &binding.sha256,
            })
            .send()
            .await
            .map_err(|_| transient())?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(IssueError {
                status: Some(status.as_u16()),
                retry_after: retry_after(status, response.headers().get(RETRY_AFTER), utc_now()),
                request_id,
            });
        }
        let invalid = || permanent(Some(status.as_u16()));
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| transient())? {
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(invalid());
            }
            body.extend_from_slice(&chunk);
        }
        let ticket: Response = serde_json::from_slice(&body).map_err(|_| invalid())?;
        ticket
            .validate(binding, utc_now(), request_id)
            .ok_or_else(invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        os::unix::fs::{symlink, PermissionsExt},
    };

    const API_ORIGIN: &str = "https://api.example.test";
    const SERVICE_ID: &str = "compute-scheduler-test";

    fn test_identity() -> IssuerIdentity {
        IssuerIdentity::new(API_ORIGIN.into(), SERVICE_ID.into()).unwrap()
    }

    #[test]
    fn ticket_service_is_optional_but_must_be_fully_pinned() {
        let policy = AuthorizationPolicy::PinnedVariants;
        let file = Some(PathBuf::from("/tmp/example-credential.json"));
        assert!(Issuer::configured(None, None, None, policy)
            .unwrap()
            .is_none());
        assert!(Issuer::configured(file.clone(), None, None, policy).is_err());
        assert!(Issuer::configured(file.clone(), Some(API_ORIGIN.into()), None, policy).is_err());
        assert!(Issuer::configured(
            None,
            Some(API_ORIGIN.into()),
            Some(SERVICE_ID.into()),
            policy
        )
        .is_err());
        assert!(Issuer::configured(
            file,
            Some(API_ORIGIN.into()),
            Some(SERVICE_ID.into()),
            policy
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn reject_untrusted_or_ambiguous_ticket_origins() {
        for origin in [
            "",
            "http://api.example.test",
            "https://api.example.test/path",
            "https://api.example.test/",
            "https://a@api.example.test",
            "https://api.example.test?query",
            "https://api.example.test#fragment",
            "https://api.example.test:8443",
        ] {
            assert!(IssuerIdentity::new(origin.into(), SERVICE_ID.into()).is_err());
        }
        assert!(IssuerIdentity::new(API_ORIGIN.into(), "bad/id".into()).is_err());
    }

    fn now() -> DateTime<Utc> {
        "2026-11-20T12:00:00Z".parse().unwrap()
    }

    fn binding() -> RuntimeBinding {
        RuntimeBinding {
            model_id: "model_1".to_owned(),
            model_variant_id: "mv_1".to_owned(),
            environment_version_id: "environment_version_1".to_owned(),
            target_key: "ubuntu|x86_64|cuda|nvidia".to_owned(),
            artifact_id: Uuid::new_v4(),
            sha256: "1".repeat(64),
            size_bytes: 844414002,
            storage_origin: "https://repository.example.test".to_owned(),
            filename: Some("runtime.zip".to_owned()),
        }
    }

    #[test]
    fn response_must_match_the_frozen_runtime_and_short_lived_origin() {
        let expected = binding();
        let example = serde_json::json!({
            "schema_version": 1,
            "model_id": expected.model_id,
            "model_variant_id": expected.model_variant_id,
            "environment_version_id": expected.environment_version_id,
            "target_key": expected.target_key,
            "artifact_id": expected.artifact_id,
            "operating_system": "LINUX",
            "download_url": "https://repository.example.test/runtime.zip?signature=fixture",
            "expires_at": "2026-11-20T12:15:00Z",
            "filename": "runtime.zip",
            "size_bytes": expected.size_bytes,
            "sha256": expected.sha256
        });
        let request_id = Uuid::new_v4();
        let take = |value| {
            serde_json::from_value::<Response>(value).unwrap().validate(
                &expected,
                now(),
                request_id,
            )
        };
        let ticket = take(example.clone()).unwrap();
        assert_eq!(ticket.request_id, request_id);
        let expiry: DateTime<Utc> = "2026-11-20T12:15:00Z".parse().unwrap();
        assert_eq!(ticket.expires_at, expiry);
        assert!(ticket.download_url.starts_with(&expected.storage_origin));
        for (key, bad) in [
            ("schema_version", serde_json::json!(2)),
            ("model_id", serde_json::json!("model_2")),
            ("model_variant_id", serde_json::json!("mv_2")),
            (
                "environment_version_id",
                serde_json::json!("environment_version_2"),
            ),
            ("target_key", serde_json::json!("linux|other")),
            ("artifact_id", serde_json::json!(Uuid::new_v4())),
            ("operating_system", serde_json::json!("WINDOWS")),
            (
                "download_url",
                serde_json::json!("http://repository.example.test/path"),
            ),
            (
                "download_url",
                serde_json::json!("https://repository.example.test.other.test/path"),
            ),
            (
                "download_url",
                serde_json::json!("https://account@repository.example.test/path"),
            ),
            (
                "download_url",
                serde_json::json!("https://repository.example.test/path/../package"),
            ),
            ("expires_at", serde_json::json!("2026-11-20T12:00:59Z")),
            ("expires_at", serde_json::json!("2026-11-21T12:00:00Z")),
            ("filename", serde_json::json!("other.zip")),
            ("size_bytes", serde_json::json!(123)),
            ("sha256", serde_json::json!("0".repeat(64))),
        ] {
            let mut reply = example.clone();
            reply[key] = bad;
            assert!(take(reply).is_none(), "accepted invalid {key}");
        }
    }

    #[test]
    fn credential_file_permissions_binding_and_rotation_are_enforced() {
        let directory = std::env::temp_dir().join(format!("compute-ticket-{}", Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("service.json");
        let record = serde_json::json!({
            "service_id": SERVICE_ID,
            "scope": SCOPE,
            "api_origin": API_ORIGIN,
            "endpoint_template": ENDPOINT_TEMPLATE,
            "expires_at": "2026-12-20T12:00:00Z",
            "model_variant_ids": ["mv_1"],
            "access_token": "fixture-first"
        });
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(record.to_string().as_bytes()).unwrap();
        let credential = read_credential(&path).unwrap();
        assert!(credential
            .authorization(
                &test_identity(),
                "mv_2",
                AuthorizationPolicy::PinnedVariants,
                now()
            )
            .is_none());
        let authorization = credential
            .authorization(
                &test_identity(),
                "mv_1",
                AuthorizationPolicy::PinnedVariants,
                now(),
            )
            .unwrap();
        assert!(authorization.is_sensitive());
        assert_eq!(authorization, "Bearer fixture-first");
        assert!(credential
            .authorization(
                &test_identity(),
                "mv_1",
                AuthorizationPolicy::PinnedVariants,
                credential.expires_at,
            )
            .is_none());

        fs::write(
            &path,
            record
                .to_string()
                .replace("fixture-first", "fixture-second"),
        )
        .unwrap();
        let credential = read_credential(&path).unwrap();
        assert_eq!(
            credential
                .authorization(
                    &test_identity(),
                    "mv_1",
                    AuthorizationPolicy::PinnedVariants,
                    now()
                )
                .unwrap(),
            "Bearer fixture-second"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_credential(&path).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = directory.join("alias");
        symlink(&path, &alias).unwrap();
        assert!(read_credential(&alias).is_none());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn published_linux_policy_delegates_new_variants_without_weakening_service_identity() {
        let record = serde_json::json!({
            "service_id": SERVICE_ID,
            "scope": SCOPE,
            "api_origin": API_ORIGIN,
            "endpoint_template": ENDPOINT_TEMPLATE,
            "expires_at": "2026-12-20T12:00:00Z",
            "model_variant_ids": ["mv_legacy"],
            "access_token": "fixture-service"
        });
        let credential: Credential = serde_json::from_value(record.clone()).unwrap();
        assert!(credential
            .authorization(
                &test_identity(),
                "mv_new",
                AuthorizationPolicy::PinnedVariants,
                now()
            )
            .is_none());
        let delegated = AuthorizationPolicy::PublishedLinuxExperience;
        let header = credential
            .authorization(&test_identity(), "mv_new", delegated, now())
            .unwrap();
        assert!(header.is_sensitive());
        assert_eq!(header, "Bearer fixture-service");
        assert!(credential
            .authorization(&test_identity(), "mv_new", delegated, credential.expires_at)
            .is_none());
        for variant in ["", "../mv_new", "mv_new?scope=all", "mv_new\n"] {
            assert!(credential
                .authorization(&test_identity(), variant, delegated, now())
                .is_none());
        }
        for (key, value) in [
            ("service_id", "other-service"),
            ("scope", "all-artifacts"),
            ("api_origin", "https://other.example.test"),
            ("endpoint_template", "/other/{artifact_id}"),
            ("access_token", "invalid\ntoken"),
        ] {
            let mut changed = record.clone();
            changed[key] = serde_json::json!(value);
            let changed: Credential = serde_json::from_value(changed).unwrap();
            assert!(changed
                .authorization(&test_identity(), "mv_new", delegated, now())
                .is_none());
        }
    }

    #[test]
    fn only_transient_http_errors_are_retried() {
        for denied in [400, 401, 403, 404, 409, 413, 415, 302] {
            assert_eq!(
                retry_after(StatusCode::from_u16(denied).unwrap(), None, now()),
                None
            );
        }
        assert_eq!(
            retry_after(StatusCode::SERVICE_UNAVAILABLE, None, now()),
            Some(TRANSIENT_BACKOFF)
        );
        assert_eq!(
            retry_after(StatusCode::TOO_MANY_REQUESTS, None, now()),
            Some(RATE_LIMIT_BACKOFF)
        );
        for delay in ["12", "Fri, 20 Nov 2026 12:00:12 GMT"] {
            assert_eq!(
                retry_after(
                    StatusCode::TOO_MANY_REQUESTS,
                    Some(&HeaderValue::from_static(delay)),
                    now()
                ),
                Some(Duration::from_secs(12)),
            );
        }
    }
}
