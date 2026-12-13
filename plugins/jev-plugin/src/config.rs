//! jev-plugin 配置。
//!
//! 优先级：宿主下发的 schema 合并值（`PluginContext.config`）→
//! `TYPESAFE_API_KEY` / `JEV_BASE_URL` 环境变量（仅当对应配置为空或仍为默认值时）
//! → 内置默认值。

use serde_json::Value;

pub const PLUGIN_NAME: &str = "jev-plugin";
pub const DEFAULT_BASE_URL: &str = "https://api.typesafe.ai/v1";
pub const DEFAULT_MODEL: &str = "jev-latest";
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JevConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub timeout_ms: u64,
}

impl Default for JevConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: DEFAULT_BASE_URL.to_string(),
            model: DEFAULT_MODEL.to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

impl JevConfig {
    pub fn from_json(value: &Value) -> Self {
        let mut cfg = Self::default();
        if let Some(map) = value.as_object() {
            if let Some(v) = map.get("api_key").and_then(Value::as_str) {
                cfg.api_key = v.trim().to_string();
            }
            if let Some(v) = map.get("base_url").and_then(Value::as_str) {
                cfg.base_url = v.trim().to_string();
            }
            if let Some(v) = map.get("model").and_then(Value::as_str) {
                cfg.model = v.trim().to_string();
            }
            if let Some(v) = map.get("timeout_ms").and_then(Value::as_u64) {
                cfg.timeout_ms = v.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
            }
        }
        if cfg.base_url.is_empty() {
            cfg.base_url = DEFAULT_BASE_URL.to_string();
        }
        if cfg.model.is_empty() {
            cfg.model = DEFAULT_MODEL.to_string();
        }
        cfg
    }

    pub fn load(host: &Value) -> Self {
        let mut cfg = Self::from_json(host);
        if cfg.api_key.is_empty() {
            cfg.api_key = env_non_empty("TYPESAFE_API_KEY").unwrap_or_default();
        }
        // 只有配置仍停留在默认地址时才让环境变量接管，避免覆盖 WebUI 里显式保存的地址。
        if cfg.base_url == DEFAULT_BASE_URL {
            if let Some(v) = env_non_empty("JEV_BASE_URL") {
                cfg.base_url = v;
            }
        }
        cfg
    }

    /// System One 端点。用户把 base_url 直接填成 `.../systemone` 时不再重复追加。
    pub fn systemone_url(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.ends_with("/systemone") {
            base.to_string()
        } else {
            format!("{base}/systemone")
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_are_official_endpoint_and_latest_model() {
        let cfg = JevConfig::default();
        assert_eq!(cfg.base_url, "https://api.typesafe.ai/v1");
        assert_eq!(cfg.model, "jev-latest");
        assert_eq!(cfg.timeout_ms, 10_000);
        assert!(cfg.api_key.is_empty());
        assert_eq!(cfg.systemone_url(), "https://api.typesafe.ai/v1/systemone");
    }

    #[test]
    fn from_json_trims_and_clamps() {
        let cfg = JevConfig::from_json(&json!({
            "api_key": "  key-1  ",
            "base_url": " https://example.test/v1/ ",
            "model": " jev-1.13.0 ",
            "timeout_ms": 999_999
        }));
        assert_eq!(cfg.api_key, "key-1");
        assert_eq!(cfg.base_url, "https://example.test/v1/");
        assert_eq!(cfg.model, "jev-1.13.0");
        assert_eq!(cfg.timeout_ms, 60_000);
        assert_eq!(cfg.systemone_url(), "https://example.test/v1/systemone");
    }

    #[test]
    fn empty_values_fall_back_and_timeout_clamps_low() {
        let cfg = JevConfig::from_json(&json!({
            "base_url": "   ",
            "model": "",
            "timeout_ms": 1
        }));
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert_eq!(cfg.timeout_ms, 1_000);
    }

    #[test]
    fn systemone_url_does_not_duplicate_suffix() {
        let cfg = JevConfig::from_json(&json!({
            "base_url": "https://example.test/v1/systemone/"
        }));
        assert_eq!(cfg.systemone_url(), "https://example.test/v1/systemone");
    }

    #[test]
    fn wrong_types_are_ignored() {
        let cfg = JevConfig::from_json(&json!({
            "api_key": 1,
            "base_url": false,
            "model": 2,
            "timeout_ms": "10s"
        }));
        assert_eq!(cfg, JevConfig::default());
    }
}
