//! ASR-TTS Plugin — actor-free port of BN_agent's asr-tts-plugin.
//!
//! Uses MiMo Chat Completions API for:
//! - ASR: input_audio → text
//! - TTS: text → audio via audio modality
//!
//! Registers tools: `asr_transcribe`, `tts_synthesize`, `send_voice`

use plugin_interface::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_ASR_TIMEOUT_SECS: u64 = 60;

pub struct AsrTtsPlugin {
    info: PluginInfo,
    asr_api_key: String,
    asr_base_url: String,
    asr_model: String,
    asr_timeout: Option<Duration>,
    tts_api_key: String,
    tts_base_url: String,
    tts_model: String,
    tts_voice: String,
    tts_voice_desc: String,
    client: reqwest::Client,
    event_bus: Option<Addr<EventBus>>,
    logger: Option<PluginLogger>,
}

impl AsrTtsPlugin {
    pub fn new() -> Self {
        let asr_api_key = std::env::var("ASR_API_KEY").unwrap_or_default();
        let asr_base_url = std::env::var("ASR_BASE_URL")
            .or_else(|_| std::env::var("LLM_BASE_URL"))
            .unwrap_or_else(|_| "https://api.openai.com/v1".into());
        let asr_model = std::env::var("ASR_MODEL").unwrap_or_else(|_| "whisper-1".into());
        let asr_timeout = asr_timeout_from_env();
        let tts_api_key = std::env::var("TTS_API_KEY")
            .or_else(|_| std::env::var("LLM_API_KEY"))
            .unwrap_or_default();
        let tts_base_url = std::env::var("TTS_BASE_URL")
            .or_else(|_| std::env::var("LLM_BASE_URL"))
            .unwrap_or_else(|_| "https://api.deepseek.com/v1".into());
        let tts_model = std::env::var("TTS_MODEL").unwrap_or_else(|_| "tts-1".into());
        let tts_voice = std::env::var("TTS_VOICE").unwrap_or_else(|_| "mimo_default".into());
        let tts_voice_desc = std::env::var("TTS_VOICE_DESC")
            .unwrap_or_else(|_| "你是小月，一个元气满满的 AI 助手。声音干净明亮。".into());

        Self {
            info: PluginInfo {
                name: "asr-tts-plugin".into(),
                version: "0.1.0".into(),
                description: "语音识别(ASR)与语音合成(TTS)".into(),
                author: "BN Team".into(),
                min_host_version: "0.1.0".into(),
            },
            asr_api_key,
            asr_base_url,
            asr_model,
            asr_timeout,
            tts_api_key,
            tts_base_url,
            tts_model,
            tts_voice,
            tts_voice_desc,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            event_bus: None,
            logger: None,
        }
    }
}

impl Plugin for AsrTtsPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        self.event_bus = Some(ctx.event_bus.clone());
        self.logger = Some(ctx.logger.clone());

        if let Some(ref reg) = ctx.tool_registry {
            let mut r = reg.lock();

            r.register(Arc::new(TtsTool {
                client: self.client.clone(),
                tts_base_url: self.tts_base_url.clone(),
                tts_model: self.tts_model.clone(),
                tts_api_key: self.tts_api_key.clone(),
                tts_voice: self.tts_voice.clone(),
                tts_voice_desc: self.tts_voice_desc.clone(),
            }));
            ctx.logger.info("registered tool: tts_synthesize");

            r.register(Arc::new(SendVoiceTool {
                client: self.client.clone(),
                tts_url: local_tts_url(),
            }));
            ctx.logger.info("registered tool: send_voice");

            r.register(Arc::new(AsrTool {
                client: self.client.clone(),
                asr_base_url: self.asr_base_url.clone(),
                asr_model: self.asr_model.clone(),
                asr_api_key: self.asr_api_key.clone(),
                asr_timeout: self.asr_timeout,
                asr_language: std::env::var("ASR_LANGUAGE").unwrap_or_else(|_| "zh".into()),
                logger: ctx.logger.clone(),
            }));
            ctx.logger.info("registered tool: asr_transcribe");
        }

        ctx.logger.info("started");
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(ref l) = self.logger {
            l.info("stopped");
        }
    }

    fn on_event(&self, event: &Event) -> bool {
        match event.topic.as_str() {
            "webrtc_audio_received" | "audio_captured" => {
                let source = if event.topic == "webrtc_audio_received" {
                    "webrtc"
                } else {
                    "local"
                };
                self.handle_audio_received(event, source);
            }
            "assistant.message" => {
                let source = event
                    .data
                    .get("source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if source == "webrtc" || source == "local" {
                    self.handle_assistant_for_tts(event, source);
                }
            }
            _ => {}
        }
        true
    }
}

fn asr_timeout_from_env() -> Option<Duration> {
    parse_optional_timeout_secs(
        std::env::var("ASR_TIMEOUT_SECS").ok().as_deref(),
        DEFAULT_ASR_TIMEOUT_SECS,
    )
}

fn parse_optional_timeout_secs(value: Option<&str>, default_secs: u64) -> Option<Duration> {
    let secs = value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_secs);
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(secs))
    }
}

fn describe_duration(duration: Duration) -> String {
    if duration.as_secs() > 0 && duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

fn asr_timeout_error(timeout: Duration) -> String {
    format!("ASR timed out after {}", describe_duration(timeout))
}

fn remaining_asr_timeout(
    started_at: Instant,
    timeout: Option<Duration>,
) -> Result<Option<Duration>, String> {
    let Some(total) = timeout else {
        return Ok(None);
    };
    let elapsed = started_at.elapsed();
    if elapsed >= total {
        Err(asr_timeout_error(total))
    } else {
        Ok(Some(total - elapsed))
    }
}

// ─── ASR/TTS 处理 ─────────────────────────────────────────────────

impl AsrTtsPlugin {
    fn handle_audio_received(&self, event: &Event, source: &str) {
        let peer_id = event
            .data
            .get("peer_id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let audio_b64 = match event.data.get("data").and_then(|v| v.as_str()) {
            Some(d) => d.to_string(),
            None => return,
        };

        let audio_data = match base64_decode(&audio_b64) {
            Ok(d) => d,
            Err(_) => return,
        };

        let client = self.client.clone();
        let api_key = self.asr_api_key.clone();
        let base_url = self.asr_base_url.clone();
        let model = self.asr_model.clone();
        let asr_timeout = self.asr_timeout;
        let lang = std::env::var("ASR_LANGUAGE").unwrap_or_else(|_| "zh".into());
        let source_owned = source.to_string();
        let peer = peer_id.to_string();
        let eb = self.event_bus.clone().unwrap();
        let logger = self.logger.clone().unwrap();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio");
            rt.block_on(async {
                match do_asr(
                    &client,
                    &base_url,
                    &model,
                    &api_key,
                    asr_timeout,
                    &audio_data,
                    "audio/opus",
                    &lang,
                    &logger,
                )
                .await
                {
                    Ok(text) => {
                        if text.trim().is_empty() {
                            return;
                        }
                        logger.info(format!("ASR [{}]: {}", peer, text));
                        eb.do_send(Event::new(
                            "user.message",
                            serde_json::json!({
                                "user_name": format!("{}:{}", source_owned, peer),
                                "text": text, "source": source_owned,
                            }),
                            "asr-tts-plugin",
                        ));
                    }
                    Err(e) => logger.warn(format!("ASR failed: {}", e)),
                }
            });
        });
    }

    fn handle_assistant_for_tts(&self, event: &Event, source: &str) {
        // 单会话模式：使用 source 作为 peer 标识
        let peer_id = source.to_string();
        let text = match event.data.get("text").and_then(|v| v.as_str()) {
            Some(t) => t.to_string(),
            None => return,
        };
        if text.is_empty() {
            return;
        }
        let logger = self.logger.clone().unwrap();
        logger.info(format!(
            "TTS [{}]: {}...",
            peer_id,
            &text[..text.len().min(60)]
        ));

        let client = self.client.clone();
        let base_url = self.tts_base_url.clone();
        let model = self.tts_model.clone();
        let api_key = self.tts_api_key.clone();
        let voice = self.tts_voice.clone();
        let voice_desc = self.tts_voice_desc.clone();
        let peer = peer_id.clone();
        let source_owned = source.to_string();
        let eb = self.event_bus.clone().unwrap();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio");
            rt.block_on(async {
                match do_tts(
                    &client,
                    &base_url,
                    &model,
                    &api_key,
                    &text,
                    &voice,
                    Some(&voice_desc),
                )
                .await
                {
                    Ok(audio_data) => {
                        logger.info(format!("TTS done [{}]: {} bytes", peer, audio_data.len()));
                        let topic = match source_owned.as_str() {
                            "webrtc" => "webrtc_audio_send",
                            "local" => "local_audio_play",
                            _ => return,
                        };
                        eb.do_send(Event::new(
                            topic,
                            serde_json::json!({
                                "peer_id": peer, "data": base64_encode(&audio_data),
                            }),
                            "asr-tts-plugin",
                        ));
                    }
                    Err(e) => logger.warn(format!("TTS failed: {}", e)),
                }
            });
        });
    }
}

// ─── OGG→WAV 转换（使用 ffmpeg） ──────────────────────────────────

#[derive(Debug)]
enum FfmpegConvertError {
    Failed(String),
    Timeout(Duration),
}

impl std::fmt::Display for FfmpegConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(message) => write!(f, "{}", message),
            Self::Timeout(timeout) => write!(
                f,
                "ASR timed out after {} while converting audio with ffmpeg",
                describe_duration(*timeout)
            ),
        }
    }
}

/// 通过 ffmpeg 将 OGG/Opus 转为 WAV。需要系统安装 ffmpeg。
fn ogg_to_wav(
    ogg_data: &[u8],
    logger: &PluginLogger,
    timeout: Option<Duration>,
) -> Result<Vec<u8>, FfmpegConvertError> {
    use std::io::{Read, Write};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::thread;

    logger.info(format!("ffmpeg: spawning..."));
    let mut child = Command::new("ffmpeg")
        .args(["-y", "-f", "ogg", "-i", "pipe:0", "-f", "wav", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| FfmpegConvertError::Failed(format!("ffmpeg spawn: {}", e)))?;

    logger.info(format!(
        "ffmpeg: writing {} bytes to stdin...",
        ogg_data.len()
    ));
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| FfmpegConvertError::Failed("ffmpeg stdin unavailable".into()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| FfmpegConvertError::Failed("ffmpeg stdout unavailable".into()))?;
    let input = ogg_data.to_vec();
    let writer = thread::spawn(move || {
        stdin
            .write_all(&input)
            .map_err(|e| format!("write stdin: {}", e))
    });
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        stdout
            .read_to_end(&mut output)
            .map_err(|e| format!("read stdout: {}", e))?;
        Ok::<Vec<u8>, String>(output)
    });
    logger.info("ffmpeg: stdin closed, waiting for output...");

    fn wait_with_deadline(
        child: &mut Child,
        timeout: Option<Duration>,
    ) -> Result<ExitStatus, FfmpegConvertError> {
        let started_at = Instant::now();
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| FfmpegConvertError::Failed(format!("ffmpeg wait: {}", e)))?
            {
                return Ok(status);
            }

            if let Some(limit) = timeout {
                let elapsed = started_at.elapsed();
                if elapsed >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(FfmpegConvertError::Timeout(limit));
                }
                let remaining = limit.saturating_sub(elapsed);
                thread::sleep(remaining.min(Duration::from_millis(10)));
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    let wait_result = wait_with_deadline(&mut child, timeout);
    let write_result = writer
        .join()
        .map_err(|_| FfmpegConvertError::Failed("ffmpeg stdin writer panic".into()))?;
    let output = reader
        .join()
        .map_err(|_| FfmpegConvertError::Failed("ffmpeg stdout reader panic".into()))?;
    let status = wait_result?;
    write_result.map_err(FfmpegConvertError::Failed)?;
    let output = output.map_err(FfmpegConvertError::Failed)?;

    logger.info(format!("ffmpeg: done, output {} bytes", output.len()));
    if !status.success() {
        return Err(FfmpegConvertError::Failed(format!(
            "ffmpeg exit: {}",
            status
        )));
    }
    Ok(output)
}

// ─── ASR API ──────────────────────────────────────────────────────

async fn do_asr(
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
    api_key: &str,
    timeout: Option<Duration>,
    audio_data: &[u8],
    mime_type: &str,
    language: &str,
    logger: &PluginLogger,
) -> Result<String, String> {
    let started_at = Instant::now();
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));

    // OGG/Opus → 先用 ffmpeg 转 WAV（API 只支持 wav/mp3）
    let (audio_bytes, final_mime) = if mime_type == "audio/ogg" || mime_type == "audio/opus" {
        let conversion_timeout = remaining_asr_timeout(started_at, timeout)?;
        match ogg_to_wav(audio_data, logger, conversion_timeout) {
            Ok(wav) => (wav, "audio/wav".into()),
            Err(FfmpegConvertError::Timeout(t)) => {
                return Err(FfmpegConvertError::Timeout(t).to_string())
            }
            Err(e) => {
                logger.warn(format!("ffmpeg not available ({}), sending raw ogg", e));
                (audio_data.to_vec(), mime_type.to_string())
            }
        }
    } else {
        (audio_data.to_vec(), mime_type.to_string())
    };

    logger.info(format!(
        "sending to ASR ({}, {} bytes)...",
        final_mime,
        audio_bytes.len()
    ));
    let audio_b64 = base64_encode(&audio_bytes);
    let data_url = format!("data:{};base64,{}", final_mime, audio_b64);

    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": [{"type": "input_audio", "input_audio": {"data": data_url}}]}],
        "asr_options": { "language": language },
    });

    let request = client.post(&url).header("api-key", api_key).json(&body);
    let request_timeout = remaining_asr_timeout(started_at, timeout)?;
    let resp = match request_timeout {
        Some(remaining) => tokio::time::timeout(remaining, request.send())
            .await
            .map_err(|_| asr_timeout_error(timeout.unwrap_or(remaining)))?
            .map_err(|e| format!("ASR request failed: {}", e))?,
        None => request
            .send()
            .await
            .map_err(|e| format!("ASR request failed: {}", e))?,
    };
    let response_timeout = remaining_asr_timeout(started_at, timeout)?;
    let status = resp.status();
    let body_text = match response_timeout {
        Some(remaining) => tokio::time::timeout(remaining, resp.text())
            .await
            .map_err(|_| asr_timeout_error(timeout.unwrap_or(remaining)))?
            .map_err(|e| format!("read: {}", e))?,
        None => resp.text().await.map_err(|e| format!("read: {}", e))?,
    };
    logger.info(format!(
        "ASR status={} body_len={}",
        status,
        body_text.len()
    ));
    if !status.is_success() {
        return Err(format!("ASR {}: {}", status, body_text));
    }

    serde_json::from_str::<serde_json::Value>(&body_text)
        .map_err(|e| format!("parse: {}", e))?
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c["message"]["content"].as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("bad ASR response: {}", body_text))
}

// ─── TTS API ──────────────────────────────────────────────────────

async fn do_tts(
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
    api_key: &str,
    text: &str,
    voice: &str,
    voice_desc: Option<&str>,
) -> Result<Vec<u8>, String> {
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let is_voicedesign = model.contains("voicedesign");

    let mut messages = Vec::new();
    if is_voicedesign {
        if let Some(desc) = voice_desc {
            messages.push(serde_json::json!({"role": "user", "content": desc}));
        }
    }
    messages.push(serde_json::json!({"role": "assistant", "content": text}));

    let mut audio = serde_json::json!({"format": "wav"});
    if !is_voicedesign {
        audio["voice"] = serde_json::json!(voice);
    }

    let body = serde_json::json!({
        "model": model,
        "messages": messages,
        "audio": audio,
    });

    let resp = client
        .post(&url)
        .header("api-key", api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("TTS request: {}", e))?;
    let status = resp.status();
    let resp_text = resp.text().await.map_err(|e| format!("read: {}", e))?;
    if !status.is_success() {
        return Err(format!(
            "TTS {}: {}",
            status,
            &resp_text[..resp_text.len().min(500)]
        ));
    }

    let audio_b64 = serde_json::from_str::<serde_json::Value>(&resp_text)
        .map_err(|e| format!("parse: {}", e))?
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c["message"]["audio"]["data"].as_str())
        .ok_or_else(|| {
            format!(
                "bad TTS response: {}",
                &resp_text[..resp_text.len().min(300)]
            )
        })?
        .to_string();

    base64_decode(&audio_b64)
}

// ─── 工具 ─────────────────────────────────────────────────────────

struct AsrTool {
    client: reqwest::Client,
    asr_base_url: String,
    asr_model: String,
    asr_api_key: String,
    asr_timeout: Option<Duration>,
    asr_language: String,
    logger: PluginLogger,
}

impl ToolExecutor for AsrTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "asr_transcribe".into(),
            description: "Transcribe audio to text. Input: base64 audio + MIME type. Output: recognized text.".into(),
            internal: true,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "audio_base64": {"type": "string", "description": "Base64 audio data"},
                    "mime_type": {"type": "string", "description": "MIME type, e.g. audio/wav"}
                },
                "required": ["audio_base64"]
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.logger.info("ASR execute called");
        let audio_b64 = match args.get("audio_base64").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => return ToolResult::err("missing: audio_base64"),
        };
        let mime = args
            .get("mime_type")
            .and_then(|v| v.as_str())
            .unwrap_or("audio/ogg");
        self.logger
            .info(format!("mime={} audio_b64_len={}", mime, audio_b64.len()));
        let audio = match base64_decode(audio_b64) {
            Ok(d) => d,
            Err(e) => {
                self.logger.error(format!("base64 decode failed: {}", e));
                return ToolResult::err(&format!("base64: {}", e));
            }
        };
        self.logger.info(format!("decoded {} bytes", audio.len()));

        let c = self.client.clone();
        let u = self.asr_base_url.clone();
        let m = self.asr_model.clone();
        let k = self.asr_api_key.clone();
        let timeout = self.asr_timeout;
        let lang = self.asr_language.clone();
        let mime_o = mime.to_string();
        let logger = self.logger.clone();

        match std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio");
            rt.block_on(async {
                do_asr(&c, &u, &m, &k, timeout, &audio, &mime_o, &lang, &logger).await
            })
        })
        .join()
        {
            Ok(Ok(t)) => ToolResult::ok(&t),
            Ok(Err(e)) => ToolResult::err(&e),
            Err(_) => ToolResult::err("thread panic"),
        }
    }
}

struct TtsTool {
    client: reqwest::Client,
    tts_base_url: String,
    tts_model: String,
    tts_api_key: String,
    tts_voice: String,
    tts_voice_desc: String,
}

impl ToolExecutor for TtsTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "tts_synthesize".into(),
            description: "Convert text to speech. Returns base64-encoded audio data.".into(),
            internal: true,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Text to synthesize"},
                    "voice_desc": {"type": "string", "description": "Optional voice description"}
                },
                "required": ["text"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let text = match args.get("text").and_then(|v| v.as_str()) {
            Some(t) => t.to_string(),
            None => return ToolResult::err("missing: text"),
        };
        let custom_desc = args
            .get("voice_desc")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());

        let c = self.client.clone();
        let u = self.tts_base_url.clone();
        let m = self.tts_model.clone();
        let k = self.tts_api_key.clone();
        let v = self.tts_voice.clone();
        let desc = custom_desc.unwrap_or(&self.tts_voice_desc).to_string();

        match std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio");
            rt.block_on(async { do_tts(&c, &u, &m, &k, &text, &v, Some(&desc)).await })
        })
        .join()
        {
            Ok(Ok(audio)) => ToolResult::ok(&base64_encode(&audio)),
            Ok(Err(e)) => ToolResult::err(&e),
            Err(_) => ToolResult::err("thread panic"),
        }
    }
}

// ─── 语音下行（send_voice）────────────────────────────────────────

/// 本机语音服务（yueyue，默认 8877/api/tts）：`POST {"text": "..."}` → WAV 字节。
///
/// 和 main-app 的 `voice_api` 指向同一服务，声音与通话里的一致。
/// 插件是独立 DLL，读不到 main-app 的环境封装，这里自己读。
fn local_tts_url() -> String {
    std::env::var("AGENT_VOICE_TTS_URL")
        .or_else(|_| std::env::var("VOICE_TTS_URL"))
        .unwrap_or_else(|_| "http://127.0.0.1:8877/api/tts".into())
}

/// 从 WAV 头算时长（秒）。解析失败返回 None，由调用方兜底。
fn wav_duration_secs(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut byte_rate = 0u32;
    let mut data_len = 0u32;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body_start = pos + 8;
        if id == b"fmt " && size >= 12 && body_start + 12 <= bytes.len() {
            byte_rate =
                u32::from_le_bytes(bytes[body_start + 8..body_start + 12].try_into().ok()?);
        } else if id == b"data" {
            data_len = size.min(bytes.len().saturating_sub(body_start)) as u32;
            break;
        }
        pos = body_start + size + (size & 1);
    }
    if byte_rate == 0 {
        return None;
    }
    Some(data_len as f64 / byte_rate as f64)
}

/// 让 Agent 用自己的声音发一条语音（手机端）。
///
/// 工具只负责合成并把 WAV 放进 metadata；真正投递由 pipeline 发
/// `assistant.voice` 事件、ChatOutbox 入队、手机轮询取走。
/// 非 `android:` 会话没有这条下行通道，直接报错，免得模型以为发了。
struct SendVoiceTool {
    client: reqwest::Client,
    tts_url: String,
}

impl SendVoiceTool {
    fn synthesize(&self, text: &str) -> Result<Vec<u8>, String> {
        let url = self.tts_url.clone();
        let c = self.client.clone();
        let body = serde_json::json!({ "text": text });
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio");
            rt.block_on(async {
                let resp = c
                    .post(&url)
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| format!("语音服务请求失败: {e}"))?;
                let status = resp.status();
                let bytes = resp
                    .bytes()
                    .await
                    .map_err(|e| format!("读取语音响应失败: {e}"))?
                    .to_vec();
                if !status.is_success() {
                    return Err(format!(
                        "语音服务 {}: {}",
                        status,
                        String::from_utf8_lossy(&bytes[..bytes.len().min(300)])
                    ));
                }
                Ok(bytes)
            })
        })
        .join()
        .map_err(|_| "语音合成线程崩溃".to_string())?
    }
}

impl ToolExecutor for SendVoiceTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "send_voice".into(),
            description: "用你自己的声音给对方发一条语音消息（手机端专用）。\
                          text 就是你要说的那句话，口语、短，一到两句。\
                          发完就不要再把同样的话用文字重复一遍。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "要说的话（口语，一到两句）"}
                },
                "required": ["text"]
            }),
        });
        &DEF
    }

    fn execute(&self, _args: &serde_json::Value) -> ToolResult {
        // 没有对话上下文就不知道发给谁；pipeline 始终走 execute_with_ctx。
        ToolResult::err("send_voice 需要对话上下文")
    }

    fn execute_with_ctx(&self, args: &serde_json::Value, ctx: &ToolContext) -> ToolResult {
        let Some(peer) = ctx.peer() else {
            return ToolResult::err("send_voice 需要对话上下文");
        };
        if !peer.starts_with("android:") {
            return ToolResult::err("send_voice 只支持手机端（android:）会话");
        }
        let text = match args.get("text").and_then(|v| v.as_str()).map(str::trim) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => return ToolResult::err("missing: text"),
        };

        let audio = match self.synthesize(&text) {
            Ok(a) => a,
            Err(e) => return ToolResult::err(&e),
        };
        if audio.len() < 12 || &audio[0..4] != b"RIFF" {
            return ToolResult::err("语音服务返回的不是 WAV");
        }
        let duration = wav_duration_secs(&audio)
            .map(|s| s.ceil() as u32)
            .unwrap_or(1)
            .max(1);
        ToolResult::ok_with_metadata(
            &format!("语音已发出（{duration} 秒）。不要再把这句话用文字重复一遍。"),
            serde_json::json!({
                "audio_base64": base64_encode(&audio),
                "mime_type": "audio/wav",
                "duration_secs": duration,
                "transcript": text,
            }),
        )
    }
}

// ─── base64 ───────────────────────────────────────────────────────

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| format!("base64: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parse_optional_timeout_secs_defaults_and_disables() {
        assert_eq!(
            parse_optional_timeout_secs(None, 60),
            Some(Duration::from_secs(60))
        );
        assert_eq!(parse_optional_timeout_secs(Some("0"), 60), None);
        assert_eq!(
            parse_optional_timeout_secs(Some(" 5 "), 60),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            parse_optional_timeout_secs(Some("invalid"), 60),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn remaining_asr_timeout_reports_expired_deadline() {
        let started_at = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now);
        let err = remaining_asr_timeout(started_at, Some(Duration::from_secs(1))).unwrap_err();
        assert_eq!(err, "ASR timed out after 1s");
    }

    #[test]
    fn do_asr_applies_overall_http_timeout() {
        let system = System::new();
        system.block_on(async {
            let base_url = start_slow_asr_server(Duration::from_millis(200));
            let client = reqwest::Client::builder().build().unwrap();
            let logger = PluginLogger::new(EventBus::new().start(), "asr-test".into());

            let err = do_asr(
                &client,
                &base_url,
                "asr-test-model",
                "test-key",
                Some(Duration::from_millis(50)),
                b"wav-data",
                "audio/wav",
                "zh",
                &logger,
            )
            .await
            .unwrap_err();

            assert!(err.contains("ASR timed out"), "unexpected error: {err}");
        });
    }

    fn start_slow_asr_server(delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer);
            thread::sleep(delay);
            let response_body = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{}", addr)
    }

    fn pcm_wav(byte_rate: u32, data_len: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data_len).to_le_bytes());
        b.extend_from_slice(b"WAVE");
        b.extend_from_slice(b"fmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&1u16.to_le_bytes()); // mono
        b.extend_from_slice(&16000u32.to_le_bytes()); // sample rate
        b.extend_from_slice(&byte_rate.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data_len.to_le_bytes());
        b.extend(std::iter::repeat(0u8).take(data_len as usize));
        b
    }

    #[test]
    fn wav_duration_secs_reads_pcm_header() {
        // 16000 Hz * 2 bytes = 32000 B/s；32000 字节 = 1 秒
        let wav = pcm_wav(32000, 32000);
        assert_eq!(wav_duration_secs(&wav), Some(1.0));
        assert_eq!(wav_duration_secs(b"not a wav"), None);
    }

    #[test]
    fn send_voice_rejects_non_android_peer_before_network() {
        let tool = SendVoiceTool {
            client: reqwest::Client::new(),
            tts_url: "http://127.0.0.1:1/api/tts".into(), // 不该被访问
        };
        let r = tool.execute_with_ctx(
            &serde_json::json!({"text": "在干嘛"}),
            &ToolContext::new("telegram:42"),
        );
        assert!(!r.success);
        assert!(r.error.unwrap_or_default().contains("android"));
    }

    #[test]
    fn send_voice_returns_wav_metadata_for_android_peer() {
        let wav = pcm_wav(32000, 64000); // 2 秒
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0_u8; 8192];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\n\r\n",
                wav.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(&wav);
        });

        let tool = SendVoiceTool {
            client: reqwest::Client::new(),
            tts_url: format!("http://{}/api/tts", addr),
        };
        let r = tool.execute_with_ctx(
            &serde_json::json!({"text": "该吃药啦"}),
            &ToolContext::new("android:yueyue"),
        );
        assert!(r.success, "{:?}", r.error);
        let meta = r.metadata.unwrap();
        assert_eq!(meta["mime_type"], "audio/wav");
        assert_eq!(meta["duration_secs"], 2);
        assert_eq!(meta["transcript"], "该吃药啦");
        assert!(meta["audio_base64"].as_str().unwrap().len() > 100);
    }
}

// ─── FFI ─────────────────────────────────────────────────────────

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(AsrTtsPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_p: Box<dyn Plugin>) {}
