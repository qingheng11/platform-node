use serde::{Deserialize, Serialize};

use super::Mode;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineExperience {
    pub revision: u32,
    pub execution_config_sha256: String,
    pub environment_version_id: String,
    #[serde(default = "enabled")]
    pub streaming: bool,
    pub request_profiles: RequestProfiles,
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestProfiles {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal: Option<Sampling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Sampling>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sampling {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_penalty: Option<f64>,
}

impl Sampling {
    fn valid(&self) -> bool {
        self.temperature
            .is_none_or(|v| v.is_finite() && (0.0..=2.0).contains(&v))
            && self
                .top_p
                .is_none_or(|v| v.is_finite() && (0.0..=1.0).contains(&v))
            && self
                .min_p
                .is_none_or(|v| v.is_finite() && (0.0..=1.0).contains(&v))
            && self.top_k.is_none_or(|v| v <= 1000)
            && self
                .repeat_penalty
                .is_none_or(|v| v.is_finite() && (0.0..=3.0).contains(&v))
    }
}

impl OnlineExperience {
    pub fn validate(&self) -> Result<(), String> {
        let valid_id = |value: &str| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        };
        if self.revision == 0
            || !valid_id(&self.environment_version_id)
            || self.execution_config_sha256.len() != 64
            || !self
                .execution_config_sha256
                .bytes()
                .all(|c| c.is_ascii_hexdigit())
            || (self.request_profiles.normal.is_none() && self.request_profiles.thinking.is_none())
            || self
                .request_profiles
                .normal
                .iter()
                .chain(self.request_profiles.thinking.iter())
                .any(|p| !p.valid())
        {
            return Err("在线体验配置的版本、环境、摘要、模式或采样参数无效。".into());
        }
        Ok(())
    }

    pub fn capabilities(&self) -> ModelCapabilities {
        let mut supported_modes = Vec::new();
        if self.request_profiles.normal.is_some() {
            supported_modes.push(Mode::Normal);
        }
        if self.request_profiles.thinking.is_some() {
            supported_modes.push(Mode::Thinking);
        }
        ModelCapabilities {
            streaming: self.streaming,
            supported_modes,
        }
    }

    pub fn sampling(&self, mode: Mode) -> Option<&Sampling> {
        match mode {
            Mode::Normal => self.request_profiles.normal.as_ref(),
            Mode::Thinking => self.request_profiles.thinking.as_ref(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCapabilities {
    pub streaming: bool,
    pub supported_modes: Vec<Mode>,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            streaming: false,
            supported_modes: vec![Mode::Normal],
        }
    }
}

impl ModelCapabilities {
    pub fn supports(&self, mode: Mode) -> bool {
        self.supported_modes.contains(&mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbitrary_release_declares_modes_without_identity_allowlist() {
        let raw = serde_json::json!({"revision":2,"execution_config_sha256":"ab".repeat(32),"environment_version_id":"linux-runtime-2026","streaming":false,"request_profiles":{"thinking":{"temperature":0.6,"top_p":0.95}}});
        let profile: OnlineExperience = serde_json::from_value(raw).unwrap();
        profile.validate().unwrap();
        assert!(!profile.capabilities().streaming);
        assert_eq!(profile.capabilities().supported_modes, [Mode::Thinking]);
        let mut invalid = profile;
        invalid.request_profiles.thinking.as_mut().unwrap().top_p = Some(2.0);
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn legacy_profile_keeps_both_modes_and_streaming() {
        let profile: OnlineExperience = serde_json::from_value(serde_json::json!({"revision":1,"execution_config_sha256":"12".repeat(32),"environment_version_id":"env-old","request_profiles":{"normal":{},"thinking":{}}})).unwrap();
        profile.validate().unwrap();
        assert_eq!(
            profile.capabilities(),
            ModelCapabilities {
                streaming: true,
                supported_modes: vec![Mode::Normal, Mode::Thinking]
            }
        );
    }
}
