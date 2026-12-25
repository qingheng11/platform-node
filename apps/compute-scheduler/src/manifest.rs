use serde_json::Value;

const REDACTED: &str = "[已隐藏]";

/// Return a display copy. Never change the source used for node preparation.
pub fn redact_manifest(source: &Value) -> Value {
    match source {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| {
                    let value = if sensitive_key(key) {
                        Value::String(REDACTED.into())
                    } else {
                        redact_manifest(value)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(redact_manifest).collect()),
        Value::String(value) => Value::String(redact_url(value)),
        _ => source.clone(),
    }
}

fn sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        normalized.as_str(),
        "auth" | "authentication" | "bearer" | "token"
    ) || normalized.contains("authorization")
        || normalized.contains("password")
        || normalized.contains("secret")
        || normalized.contains("credential")
        || normalized.contains("privatekey")
        || normalized.contains("apikey")
        || normalized.ends_with("token")
}

fn redact_url(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return value.into();
    }
    if let Ok(mut url) = reqwest::Url::parse(value) {
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        return url.into();
    }
    // Malformed URLs must not bypass display redaction either.
    let base = value.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = base.split_once("://") else {
        return REDACTED.into();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = rest[..authority_end].rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{authority}{}", &rest[authority_end..])
}

pub fn render_manifest(source: &Value) -> String {
    if source.is_null() {
        return "\n下载与运行清单\n未登记完整发布清单。已有缓存仍可能提供服务，但无法从缓存状态还原下载来源、环境及完整运行参数。请补充 source 发布清单。".into();
    }
    let source = redact_manifest(source);
    let mut lines = vec!["\n下载与运行清单".into()];
    if let Some(schema) = source.get("schema_version") {
        lines.push(format!("清单格式 {schema}"));
    }
    lines.push("地址保留来源和路径，已隐藏用户凭据、查询参数及片段。".into());

    if let Some(asset) = source.get("model") {
        let name = source["plan"]["model_file"].as_str().unwrap_or("模型文件");
        render_asset(&mut lines, &format!("模型文件 {name}"), asset);
    }
    if let Some(archives) = source["archives"].as_object() {
        for (name, asset) in archives {
            render_asset(&mut lines, &format!("环境归档 {name}"), asset);
        }
    }
    if let Some(ticket) = source.get("runtime_ticket") {
        lines.push("\n环境自动取票配置".into());
        append_json(&mut lines, ticket);
    }
    if let Some(archive) = source.get("ticketed_archive") {
        lines.push(format!("\n自动取票归档 {archive}"));
        lines.push("本清单由兼容下载来源转换，自动取票服务配置以调度器私有配置为准。".into());
    }
    if let Some(files) = source["runtime_files"].as_object() {
        lines.push(format!("\n运行文件 共 {} 个", files.len()));
        for (name, asset) in files {
            render_asset(&mut lines, name, asset);
        }
    }
    if let Some(plan) = source.get("plan") {
        let mut plan = plan.clone();
        let removed_hashes = plan
            .as_object_mut()
            .and_then(|fields| fields.remove("runtime_files"))
            .is_some();
        lines.push("\n执行配置".into());
        if removed_hashes {
            lines.push("运行文件摘要已逐项列于上方，不再重复。".into());
        }
        append_json(&mut lines, &plan);
    }
    // Keep additional manifest metadata visible without repeating asset tables.
    if let Some(fields) = source.as_object() {
        let mut extra = fields.clone();
        for key in [
            "schema_version",
            "model",
            "archives",
            "runtime_ticket",
            "ticketed_archive",
            "runtime_files",
            "plan",
        ] {
            extra.remove(key);
        }
        if !extra.is_empty() {
            lines.push("\n其他清单字段".into());
            append_json(&mut lines, &Value::Object(extra));
        }
    }
    lines.join("\n")
}

fn render_asset(lines: &mut Vec<String>, label: &str, asset: &Value) {
    lines.push(format!("\n{label}"));
    let Some(fields) = asset.as_object() else {
        append_json(lines, asset);
        return;
    };
    for (key, label) in [
        ("size_bytes", "大小（字节）"),
        ("sha256", "SHA-256"),
        ("url", "HTTPS 来源"),
        ("archive", "所属归档"),
        ("member", "归档内路径"),
        ("format", "归档格式"),
    ] {
        if let Some(value) = fields.get(key).filter(|value| !value.is_null()) {
            lines.push(format!("  {label} {}", scalar(value)));
        }
    }
    let mut extra = fields.clone();
    for key in ["size_bytes", "sha256", "url", "archive", "member", "format"] {
        extra.remove(key);
    }
    if !extra.is_empty() {
        append_json(lines, &Value::Object(extra));
    }
}

fn scalar(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn append_json(lines: &mut Vec<String>, value: &Value) {
    // Value serialization cannot fail for a parsed manifest.
    if let Ok(json) = serde_json::to_string_pretty(value) {
        lines.extend(json.lines().map(|line| format!("  {line}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recursively_redacts_credentials_and_url_secrets_preserving_configuration() {
        let source = json!({
            "runtime_ticket":{"target_key":"linux-x86_64","origin":"https://user:pass@example.org/api?ticket=url-secret#fragment-secret"},
            "nested":[{"AuthOrization":"bearer-secret","TOKEN":"token-secret","PaSsWoRd":"password-secret",
                "clientSecret":"client-secret","private_key":"key-secret","API-Key":"api-secret"}],
            "plan":{"context_tokens":2048,"output_tokens":800,"online_experience":{"streaming":true,
                "request_profiles":{"normal":{},"thinking":{"temperature":0.6}}}},
            "model":{"url":"HTTPS://download.example.org/model.gguf?X-Amz-Signature=signed-secret#download-fragment"}
        });
        let original = source.clone();
        let redacted = redact_manifest(&source);
        let serialized = redacted.to_string();
        for secret in [
            "url-secret",
            "fragment-secret",
            "bearer-secret",
            "token-secret",
            "password-secret",
            "client-secret",
            "key-secret",
            "api-secret",
            "signed-secret",
            "download-fragment",
            "user:pass",
        ] {
            assert!(!serialized.contains(secret), "leaked {secret}");
        }
        assert_eq!(
            redacted["runtime_ticket"]["origin"],
            "https://example.org/api"
        );
        assert_eq!(redacted["runtime_ticket"]["target_key"], "linux-x86_64");
        assert_eq!(redacted["plan"]["output_tokens"], 800);
        assert_eq!(redacted["plan"]["online_experience"]["streaming"], true);
        assert!(redacted["plan"]["online_experience"]["request_profiles"]["thinking"].is_object());
        assert_eq!(
            source, original,
            "display must not mutate the preparation source"
        );
    }

    #[test]
    fn malformed_urls_still_hide_userinfo_query_and_fragment() {
        let value = json!({"url":"https://user:password@[bad]/file?ticket=private#secret"});
        assert_eq!(redact_manifest(&value)["url"], "https://[bad]/file");
    }

    #[test]
    fn renders_every_runtime_file_and_full_hash_without_duplicate_plan_hash_map() {
        let hash = "a".repeat(64);
        let mut files = serde_json::Map::new();
        let mut hashes = serde_json::Map::new();
        for index in 0..37 {
            let filename = format!("bin/runtime-{index}.so");
            files.insert(
                filename.clone(),
                json!({"sha256":hash,"size_bytes":index + 1,
                "archive":"runtime","member":filename}),
            );
            hashes.insert(filename, json!(hash));
        }
        let source = json!({"schema_version":1,"model":{"sha256":"b".repeat(64),"size_bytes":1834426016,
            "url":"https://models.example/model.gguf?ticket=secret"},"archives":{"runtime":{"sha256":"c".repeat(64),
            "size_bytes":844414002,"format":"zip"}},"runtime_files":files,
            "runtime_ticket":{"artifact_id":"artifact","environment_version_id":"env","target_key":"linux"},
            "plan":{"model_file":"qwen17-q8.gguf","runtime_files":hashes,"output_tokens":800,
                "online_experience":{"streaming":true,"request_profiles":{"normal":{},"thinking":{}}}}});
        let output = render_manifest(&source);
        assert!(output.contains("运行文件 共 37 个"));
        for index in 0..37 {
            assert!(output.contains(&format!("bin/runtime-{index}.so")));
        }
        assert_eq!(output.matches(&hash).count(), 37);
        assert!(output.contains("1834426016"));
        assert!(output.contains("844414002"));
        assert!(output.contains(&"b".repeat(64)));
        assert!(output.contains(&"c".repeat(64)));
        assert!(output.contains("https://models.example/model.gguf"));
        assert!(!output.contains("ticket=secret"));
        assert!(output.contains("\"thinking\""));
        assert!(output.contains("\"output_tokens\": 800"));
    }

    #[test]
    fn missing_source_explains_legacy_cached_state_and_wire_fallback_is_visible() {
        let absent = render_manifest(&Value::Null);
        assert!(absent.contains("未登记完整发布清单"));
        assert!(absent.contains("已有缓存仍可能提供服务"));
        let fallback = render_manifest(&json!({"schema_version":1,"ticketed_archive":"runtime",
            "model":{"sha256":"a".repeat(64),"size_bytes":1},"plan":{"model_file":"model.gguf"}}));
        assert!(fallback.contains("自动取票归档"));
        assert!(fallback.contains("兼容下载来源转换"));
        assert!(fallback.contains("model.gguf"));
    }
}
