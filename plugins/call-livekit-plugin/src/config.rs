//! 插件配置：优先读 WebUI 注入的 `ctx.config`，缺省回退环境变量，最后使用内置默认值。
//!
//! 字段名与 `config_schema.json` 严格一致，WebUI 保存后宿主会重载插件，
//! `start()` 重新读取即生效。

use serde_json::Value;

pub const PLUGIN_NAME: &str = "call-livekit-plugin";

pub const DEFAULT_LIVEKIT_URL: &str = "wss://192.168.0.101:7443";
pub const DEFAULT_LIVEKIT_URL_LOCAL: &str = "wss://127.0.0.1:7443";
pub const DEFAULT_API_URL: &str = "http://127.0.0.1:7880";
pub const DEFAULT_AGENT_NAME: &str = "yueyue";
pub const DEFAULT_ROOM_PREFIX: &str = "ai-call-";
pub const DEFAULT_MEDIA_TYPE: &str = "audio";
pub const DEFAULT_SIGNALING_URL: &str = "ws://127.0.0.1:7880";
pub const DEFAULT_ASR_URL: &str = "http://127.0.0.1:8877/api/asr";
pub const DEFAULT_TTS_URL: &str = "http://127.0.0.1:8877/api/tts";
pub const DEFAULT_BACKEND_URL: &str = "http://127.0.0.1:18080";
/// 免打扰默认不设：用户没在 WebUI 里明确填时段，就不该替他拒接。
pub const DEFAULT_QUIET_HOURS: &str = "";

/// 接听策略：谁来决定这通电话接不接。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AnswerPolicy {
    /// 永远接（老行为，规则也不生效）。
    Auto,
    /// 只按硬规则（通话中 / 免打扰），不问模型。
    Rules,
    /// 只问模型。
    Llm,
    /// 先规则、再模型（默认）。
    Hybrid,
}

impl AnswerPolicy {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => AnswerPolicy::Auto,
            "rules" => AnswerPolicy::Rules,
            "llm" => AnswerPolicy::Llm,
            _ => AnswerPolicy::Hybrid,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            AnswerPolicy::Auto => "auto",
            AnswerPolicy::Rules => "rules",
            AnswerPolicy::Llm => "llm",
            AnswerPolicy::Hybrid => "hybrid",
        }
    }

    /// 是否需要问模型。
    pub fn uses_llm(&self) -> bool {
        matches!(self, AnswerPolicy::Llm | AnswerPolicy::Hybrid)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallConfig {
    /// 浏览器/手机使用的 WS 地址（局域网 IP）。
    pub livekit_url: String,
    /// 本机浏览器使用的 WS 地址。
    pub livekit_url_local: String,
    /// 服务端 Twirp API 地址（http/https）。
    pub api_url: String,
    pub api_key: String,
    pub api_secret: String,
    /// 服务端 Twirp 走 https 时用于校验的 CA 证书路径（空 = 使用系统根证书）。
    pub api_ca_cert: String,
    pub agent_name: String,
    pub room_prefix: String,
    pub default_media_type: String,
    pub ice_servers: Vec<String>,
    pub turn_username: String,
    pub turn_password: String,
    pub empty_timeout_secs: u64,
    pub token_ttl_secs: u64,
    /// 插件是否以 agent 身份进房接话（默认开）。
    pub backend_agent_enabled: bool,
    /// agent 进房用的信令地址（本机直连，不走代理）。
    pub signaling_url: String,
    /// yueyue ASR / TTS 地址。
    pub asr_url: String,
    pub tts_url: String,
    /// 主后端地址（派生 /api/chat、/api/chat/append、/api/tools/call）。
    pub backend_url: String,
    /// 主后端的 API_KEY（为空则不带鉴权头）。
    pub backend_api_key: String,
    /// 接听策略（谁决定接不接）。
    pub answer_policy: AnswerPolicy,
    /// 免打扰时段 `HH:MM-HH:MM`（支持跨零点；空字符串表示不设）。
    pub quiet_hours: String,
    /// 免打扰时段是否仍接语音（默认接，只拒视频）。
    pub quiet_audio_allowed: bool,
    /// 免打扰时段是否接视频（默认不接）。
    pub quiet_video_allowed: bool,
    /// 被拒接后的冷却窗（秒）：同一个人在这个窗内用同一种方式再拨，就当手机静音了，
    /// 只响不接、也不再回话；0 = 每次照常问她。
    pub redial_cooldown_secs: u64,
    /// 等模型决策的超时毫秒数；超时按接听处理。
    pub answer_timeout_ms: u64,
    /// 决策用哪个模型（空 = 跟主后端同一个 LLM_MODEL）。
    /// 决策要求「快」，主模型是推理模型时最好单独指定一个 flash/小模型。
    pub answer_model: String,
    /// 「响铃」最小时长（模拟她拿起手机），毫秒。
    pub ring_min_ms: u64,
    /// 「响铃」最大时长，毫秒。
    pub ring_max_ms: u64,
    /// 折算免打扰时段用的 UTC 偏移（默认东八区）。
    pub utc_offset_hours: i32,
    /// 悦悦主动打过去时，等对方接听的秒数；超时就自己挂掉，免得房间一直挂着。
    pub outgoing_ring_secs: u64,
    /// 声音气息层总开关（TTS 干声 → 带喘的贴耳质感，见 `breath.rs`）。
    pub voice_fx_enabled: bool,
    /// 气声混入比 0..1（0.25~0.35 有呼吸感，0.5+ 开始糊字）。
    pub voice_air: f32,
    /// 微合唱湿声比 0..0.8（削 TTS 硬边）。
    pub voice_chorus: f32,
    /// 小房间混响湿声比 0..0.8。
    pub voice_reverb: f32,
    /// 呼吸起伏频率 Hz。
    pub voice_flutter_hz: f32,
    /// 呼吸起伏深度 0..0.9。
    pub voice_flutter_depth: f32,
    /// 气息层输出增益 dB。
    pub voice_gain_db: f32,
    /// 句尾气息片段 wav 路径（48k 单声道最佳，其它采样率自动重采样；留空=不插）。
    pub voice_moan_clip: String,
    /// 气息片段音量（1.0 原样）。
    pub voice_moan_gain: f32,
    /// 每句话尾巴插片的概率 0..1（0=不插，1=每句都插）。
    pub voice_moan_prob: f32,
}

impl Default for CallConfig {
    fn default() -> Self {
        Self {
            livekit_url: DEFAULT_LIVEKIT_URL.to_string(),
            livekit_url_local: DEFAULT_LIVEKIT_URL_LOCAL.to_string(),
            api_url: DEFAULT_API_URL.to_string(),
            api_key: String::new(),
            api_secret: String::new(),
            api_ca_cert: String::new(),
            agent_name: DEFAULT_AGENT_NAME.to_string(),
            room_prefix: DEFAULT_ROOM_PREFIX.to_string(),
            default_media_type: DEFAULT_MEDIA_TYPE.to_string(),
            ice_servers: Vec::new(),
            turn_username: String::new(),
            turn_password: String::new(),
            empty_timeout_secs: 300,
            token_ttl_secs: 3600,
            backend_agent_enabled: true,
            signaling_url: DEFAULT_SIGNALING_URL.to_string(),
            asr_url: DEFAULT_ASR_URL.to_string(),
            tts_url: DEFAULT_TTS_URL.to_string(),
            backend_url: DEFAULT_BACKEND_URL.to_string(),
            backend_api_key: String::new(),
            answer_policy: AnswerPolicy::Hybrid,
            quiet_hours: DEFAULT_QUIET_HOURS.to_string(),
            quiet_audio_allowed: true,
            quiet_video_allowed: false,
            redial_cooldown_secs: 180,
            answer_timeout_ms: 2500,
            answer_model: String::new(),
            ring_min_ms: 300,
            ring_max_ms: 1200,
            utc_offset_hours: 8,
            outgoing_ring_secs: 45,
            voice_fx_enabled: true,
            voice_air: 0.30,
            voice_chorus: 0.22,
            voice_reverb: 0.10,
            voice_flutter_hz: 0.85,
            voice_flutter_depth: 0.14,
            voice_gain_db: -1.0,
            voice_moan_clip: String::new(),
            voice_moan_gain: 1.0,
            voice_moan_prob: 0.35,
        }
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn string_field(value: &Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn f32_field(value: &Value, name: &str) -> Option<f32> {
    value.get(name).and_then(Value::as_f64).map(|v| v as f32)
}

fn read_f32(value: &Value, name: &str, env: &str, default: f32) -> f32 {
    env_nonempty(env)
        .and_then(|v| v.parse::<f32>().ok())
        .or_else(|| f32_field(value, name))
        .unwrap_or(default)
}

fn u64_field(value: &Value, name: &str) -> Option<u64> {
    value.get(name).and_then(Value::as_u64)
}

fn bool_field(value: &Value, name: &str) -> Option<bool> {
    value.get(name).and_then(Value::as_bool)
}

/// 布尔配置：WebUI 值 > 环境变量（1/true/0/false）> 默认值。
fn bool_or(value: &Value, name: &str, env: &str, default: bool) -> bool {
    if let Some(v) = bool_field(value, name) {
        return v;
    }
    match env_nonempty(env).map(|v| v.to_ascii_lowercase()) {
        Some(v) if matches!(v.as_str(), "1" | "true" | "yes" | "on") => true,
        Some(v) if matches!(v.as_str(), "0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

fn trim_url(url: String) -> String {
    url.trim_end_matches('/').to_string()
}

fn read_or(value: &Value, name: &str, env: &str, default: &str) -> String {
    string_field(value, name)
        .or_else(|| env_nonempty(env))
        .unwrap_or_else(|| default.to_string())
}

/// 把 ws:// / wss:// 地址转成 http:// / https://，用于服务端 Twirp 调用。
pub fn derive_api_url(livekit_url: &str) -> String {
    let url = livekit_url.trim();
    if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else {
        format!("http://{url}")
    }
}

impl CallConfig {
    pub fn from_json(value: &Value) -> Self {
        let mut config = Self::default();

        config.livekit_url = read_or(value, "livekit_url", "LIVEKIT_URL", DEFAULT_LIVEKIT_URL);
        config.livekit_url_local = read_or(
            value,
            "livekit_url_local",
            "LIVEKIT_URL_LOCAL",
            DEFAULT_LIVEKIT_URL_LOCAL,
        );
        config.api_url = string_field(value, "api_url")
            .or_else(|| env_nonempty("LIVEKIT_API_URL"))
            .unwrap_or_else(|| derive_api_url(&config.livekit_url));

        config.api_key = string_field(value, "api_key")
            .or_else(|| env_nonempty("LIVEKIT_API_KEY"))
            .unwrap_or_default();
        config.api_secret = string_field(value, "api_secret")
            .or_else(|| env_nonempty("LIVEKIT_API_SECRET"))
            .unwrap_or_default();
        config.api_ca_cert = string_field(value, "api_ca_cert")
            .or_else(|| env_nonempty("LIVEKIT_API_CA_CERT"))
            .unwrap_or_default();

        config.agent_name = read_or(
            value,
            "agent_name",
            "LIVEKIT_AGENT_NAME",
            DEFAULT_AGENT_NAME,
        );
        config.room_prefix = read_or(
            value,
            "room_prefix",
            "LIVEKIT_ROOM_PREFIX",
            DEFAULT_ROOM_PREFIX,
        );
        config.default_media_type = normalize_media_type(&read_or(
            value,
            "default_media_type",
            "LIVEKIT_DEFAULT_MEDIA_TYPE",
            DEFAULT_MEDIA_TYPE,
        ))
        .unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_string());

        config.ice_servers = value
            .get("ice_servers")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        config.turn_username = string_field(value, "turn_username").unwrap_or_default();
        config.turn_password = string_field(value, "turn_password").unwrap_or_default();

        config.empty_timeout_secs = u64_field(value, "empty_timeout_secs")
            .unwrap_or(300)
            .clamp(10, 86400);
        config.token_ttl_secs = u64_field(value, "token_ttl_secs")
            .unwrap_or(3600)
            .clamp(60, 86400);

        config.backend_agent_enabled = bool_or(
            value,
            "backend_agent_enabled",
            "LIVEKIT_BACKEND_AGENT_ENABLED",
            true,
        );
        config.signaling_url = trim_url(read_or(
            value,
            "signaling_url",
            "LIVEKIT_SIGNALING_URL",
            DEFAULT_SIGNALING_URL,
        ));
        config.asr_url = read_or(value, "asr_url", "VOICE_ASR_URL", DEFAULT_ASR_URL);
        config.tts_url = read_or(value, "tts_url", "VOICE_TTS_URL", DEFAULT_TTS_URL);
        config.backend_url = trim_url(read_or(
            value,
            "backend_url",
            "BN_BACKEND_URL",
            DEFAULT_BACKEND_URL,
        ));
        config.backend_api_key = string_field(value, "backend_api_key")
            .or_else(|| env_nonempty("BN_BACKEND_API_KEY"))
            .unwrap_or_default();

        config.answer_policy = AnswerPolicy::parse(
            &string_field(value, "answer_policy")
                .or_else(|| env_nonempty("CALL_ANSWER_POLICY"))
                .unwrap_or_else(|| "hybrid".to_string()),
        );
        config.quiet_hours = string_field(value, "quiet_hours")
            .or_else(|| env_nonempty("CALL_QUIET_HOURS"))
            .unwrap_or_else(|| DEFAULT_QUIET_HOURS.to_string());
        config.quiet_audio_allowed = bool_or(
            value,
            "quiet_audio_allowed",
            "CALL_QUIET_AUDIO_ALLOWED",
            true,
        );
        config.quiet_video_allowed = bool_or(
            value,
            "quiet_video_allowed",
            "CALL_QUIET_VIDEO_ALLOWED",
            false,
        );
        config.redial_cooldown_secs = u64_field(value, "redial_cooldown_secs")
            .unwrap_or(180)
            .clamp(0, 3600);
        config.answer_timeout_ms = u64_field(value, "answer_timeout_ms")
            .unwrap_or(2500)
            .clamp(200, 15_000);
        config.answer_model = string_field(value, "answer_model")
            .or_else(|| env_nonempty("CALL_ANSWER_MODEL"))
            .unwrap_or_default();
        config.ring_min_ms = u64_field(value, "ring_min_ms")
            .unwrap_or(300)
            .clamp(0, 10_000);
        config.ring_max_ms = u64_field(value, "ring_max_ms")
            .unwrap_or(1200)
            .clamp(config.ring_min_ms, 10_000);
        config.utc_offset_hours = value
            .get("utc_offset_hours")
            .and_then(Value::as_i64)
            .map(|v| v.clamp(-12, 14) as i32)
            .unwrap_or(8);
        config.outgoing_ring_secs = u64_field(value, "outgoing_ring_secs")
            .unwrap_or(45)
            .clamp(5, 180);
        config.voice_fx_enabled = bool_or(value, "voice_fx_enabled", "CALL_VOICE_FX", true);
        config.voice_air = read_f32(value, "voice_air", "CALL_VOICE_AIR", 0.30).clamp(0.0, 1.0);
        config.voice_chorus =
            read_f32(value, "voice_chorus", "CALL_VOICE_CHORUS", 0.22).clamp(0.0, 0.8);
        config.voice_reverb =
            read_f32(value, "voice_reverb", "CALL_VOICE_REVERB", 0.10).clamp(0.0, 0.8);
        config.voice_flutter_hz =
            read_f32(value, "voice_flutter_hz", "CALL_VOICE_FLUTTER_HZ", 0.85).clamp(0.1, 8.0);
        config.voice_flutter_depth =
            read_f32(value, "voice_flutter_depth", "CALL_VOICE_FLUTTER_DEPTH", 0.14).clamp(0.0, 0.9);
        config.voice_gain_db =
            read_f32(value, "voice_gain_db", "CALL_VOICE_GAIN_DB", -1.0).clamp(-24.0, 12.0);
        config.voice_moan_clip = read_or(value, "voice_moan_clip", "CALL_VOICE_MOAN_CLIP", "");
        config.voice_moan_gain =
            read_f32(value, "voice_moan_gain", "CALL_VOICE_MOAN_GAIN", 1.0).clamp(0.0, 3.0);
        config.voice_moan_prob =
            read_f32(value, "voice_moan_prob", "CALL_VOICE_MOAN_PROB", 0.35).clamp(0.0, 1.0);

        config
    }

    /// key/secret 是否已配置。
    pub fn credentials_ok(&self) -> bool {
        !self.api_key.is_empty() && !self.api_secret.is_empty()
    }

    /// 浏览器端 RTCIceServer 数组。
    pub fn ice_server_objects(&self) -> Vec<Value> {
        self.ice_servers
            .iter()
            .map(|url| {
                let is_turn = url.starts_with("turn:") || url.starts_with("turns:");
                if is_turn && (!self.turn_username.is_empty() || !self.turn_password.is_empty()) {
                    serde_json::json!({
                        "urls": [url],
                        "username": self.turn_username,
                        "credential": self.turn_password,
                    })
                } else {
                    serde_json::json!({ "urls": [url] })
                }
            })
            .collect()
    }
}

/// 只接受 audio / video（大小写与常见别名兼容）。
pub fn normalize_media_type(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "audio" | "voice" | "mic" => Some("audio".into()),
        "video" | "camera" => Some("video".into()),
        _ => None,
    }
}

/// 把 userID 清洗成可安全用于房间名/identity 的片段。
/// 保留 ASCII 字母数字、`-`、`_`、`.`；其他字符（含中文、空格）替换为 `_`。
pub fn sanitize_component(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "user".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_match_schema_defaults() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../config_schema.json")).unwrap();
        let config = CallConfig::from_json(&json!({}));
        assert_eq!(
            config.livekit_url,
            schema["fields"]["livekit_url"]["default"]
        );
        assert_eq!(config.agent_name, schema["fields"]["agent_name"]["default"]);
        assert_eq!(
            config.room_prefix,
            schema["fields"]["room_prefix"]["default"]
        );
        assert_eq!(config.default_media_type, "audio");
        assert_eq!(
            config.quiet_hours,
            schema["fields"]["quiet_hours"]["default"]
        );
        assert_eq!(config.quiet_hours, "", "默认不该开免打扰");
        assert_eq!(config.empty_timeout_secs, 300);
        assert_eq!(config.token_ttl_secs, 3600);
        assert!(!config.credentials_ok());
    }

    #[test]
    fn config_reads_fields_and_derives_api_url() {
        let config = CallConfig::from_json(&json!({
            "livekit_url": "wss://lk.example.com",
            "api_key": "key",
            "api_secret": "secret",
            "agent_name": "yueyue",
            "room_prefix": "test-",
            "ice_servers": ["stun:stun.example.com:3478"],
            "turn_username": "u",
            "turn_password": "p",
            "empty_timeout_secs": 60,
            "token_ttl_secs": 120
        }));
        assert_eq!(config.api_url, "https://lk.example.com");
        assert!(config.credentials_ok());
        assert_eq!(config.empty_timeout_secs, 60);
        assert_eq!(config.token_ttl_secs, 120);
        let ice = config.ice_server_objects();
        assert_eq!(ice[0]["urls"][0], "stun:stun.example.com:3478");
    }

    #[test]
    fn turn_urls_carry_credentials() {
        let config = CallConfig::from_json(&json!({
            "ice_servers": ["turn:turn.example.com:3478?transport=udp"],
            "turn_username": "user",
            "turn_password": "pass"
        }));
        let ice = config.ice_server_objects();
        assert_eq!(ice[0]["username"], "user");
        assert_eq!(ice[0]["credential"], "pass");
    }

    #[test]
    fn media_type_aliases_and_invalid() {
        assert_eq!(normalize_media_type("AUDIO").as_deref(), Some("audio"));
        assert_eq!(normalize_media_type("video").as_deref(), Some("video"));
        assert_eq!(normalize_media_type("camera").as_deref(), Some("video"));
        assert_eq!(normalize_media_type("screen"), None);
    }

    #[test]
    fn sanitize_component_handles_unicode_and_empty() {
        assert_eq!(sanitize_component("alice-01"), "alice-01");
        assert_eq!(sanitize_component("小悦"), "user");
        assert_eq!(sanitize_component(" hello world "), "hello_world");
        assert_eq!(sanitize_component(""), "user");
    }

    #[test]
    fn derive_api_url_from_various_schemes() {
        assert_eq!(
            derive_api_url("ws://127.0.0.1:7880"),
            "http://127.0.0.1:7880"
        );
        assert_eq!(
            derive_api_url("wss://lk.example.com"),
            "https://lk.example.com"
        );
        assert_eq!(derive_api_url("http://x:1"), "http://x:1");
        assert_eq!(derive_api_url("127.0.0.1:7880"), "http://127.0.0.1:7880");
    }
}
