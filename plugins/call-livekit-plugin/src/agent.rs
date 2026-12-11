//! 通话内的「悦悦」：以 agent 身份进房，收用户音频 → ASR → 主后端 /api/chat → TTS → 发回。
//!
//! 与文字聊天共用同一个 agent（同人设、同记忆、同会话），只是换了一条输入/输出通道。
//! 视觉：订阅对方摄像头，缓存最新一帧；用户问「看到我了吗 / 我穿的什么」时，
//! 把帧转 JPEG 调主后端 `image_understand`，再把描述交给 `/api/chat` 口语化回答。

use crate::breath::VoiceFx;
use crate::config::CallConfig;
use crate::jpeg;
use crate::voice::{downmix, pcm16_to_wav, resample_mono, wav_to_pcm16, Vad};
use livekit::options::TrackPublishOptions;
use livekit::prelude::*;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::video_frame::VideoBuffer;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_stream::StreamExt;

pub const AGENT_IDENTITY_PREFIX: &str = "agent-yueyue-";
pub const TTS_TRACK_NAME: &str = "yueyue";
const SUBSCRIBE_RATE: u32 = 16_000;
/// 收句静音阈值：450ms。600ms 对两三个字的短句显得反应很慢；
/// 450ms 仍高于常见句中换气停顿，配合下面的 250ms 最短语音门限，
/// 不会把「嗯」「好」这类短应答直接丢掉。
const VAD_SILENCE_MS: u32 = 450;
/// 单句最短 250ms。8877 本身也会拒收 <250ms 的音频；再往上抬会让
/// 「嗯」「啊？」这类极短语音在进入 ASR 前就被吞掉。
const MIN_UTTERANCE_MS: u32 = 250;
/// 起音前保留 200ms，避免单字声母/气声被能量门限切掉。
const VAD_PREFIX_MS: u32 = 200;
/// 单帧峰值低于该值视为静音（用于提醒对方没开麦）。
const QUIET_PEAK: u16 = 30;
/// 收尾时等最后一句处理完的上限（对方已经挂了，不该无限等）。
const TURN_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);
/// 关房上限：LiveKit 的 close() 偶尔会卡住，卡住也不能拖住上下文回写。
const ROOM_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// 通话记录回写上限。
const HISTORY_TIMEOUT: Duration = Duration::from_secs(8);
/// 只缓存最近 60 秒的视频帧。
const VIDEO_FRAME_TTL: Duration = Duration::from_secs(60);
const VIDEO_MAX_WIDTH: u32 = 480;
const VISION_TOOL: &str = "image_understand";
const VISION_PROMPT: &str = "这是通话中对方摄像头拍到的一帧画面。请客观描述画面内容，\
     特别是：对方的外貌特征、穿的衣服颜色和样式、发型、正在做什么、背景里有什么。\
     用简体中文，不要寒暄，150 字以内。";

/// 用户在用视觉的问题：「你能看到我吗」「我穿的什么」「画面里有什么」……
pub fn is_vision_question(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "看到",
        "看见",
        "看得见",
        "摄像头",
        "镜头",
        "长什么样",
        "长得",
        "穿的",
        "穿什么",
        "衣服",
        "发型",
        "头发",
        "样子",
        "画面",
        "屏幕里",
        "手里拿",
        "拿着",
        "背景",
        "房间里",
        "我在哪",
        "我的样子",
        "这身",
        "戴着",
        "认得出",
        "看得出",
    ];
    MARKERS.iter().any(|m| text.contains(m))
}

// ── 主后端 / ASR / TTS 客户端 ───────────────────────────────────────────────

#[derive(Clone)]
pub struct AgentBackend {
    pub client: reqwest::Client,
    pub asr_url: String,
    pub tts_url: String,
    /// 8877 的 SSE 流式 TTS；首包即可播放，避免整段 WAV 合成完才出声。
    pub tts_stream_url: String,
    pub chat_url: String,
    /// 通话专用流式通道（独立队列、不带工具），由 `chat_url` 派生。
    pub stream_url: String,
    pub append_url: String,
    pub tools_url: String,
    pub api_key: Option<String>,
}

impl AgentBackend {
    fn new_with(
        config: &CallConfig,
        chat_url: String,
        append_url: String,
        tools_url: String,
    ) -> Self {
        let client = reqwest::Client::builder()
            // 本机系统代理会拦截 127.0.0.1 的请求，显式不走代理。
            .no_proxy()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            asr_url: config.asr_url.clone(),
            tts_url: config.tts_url.clone(),
            tts_stream_url: tts_stream_url(&config.tts_url),
            stream_url: voice_stream_url(&chat_url),
            chat_url,
            append_url,
            tools_url,
            api_key: Some(config.backend_api_key.clone()).filter(|k| !k.is_empty()),
        }
    }

    /// 从插件配置派生：主后端接口地址在 `join_agent` 里拼好传进来。
    pub fn from_config(
        config: &CallConfig,
        chat_url: String,
        append_url: String,
        tools_url: String,
    ) -> Self {
        Self::new_with(config, chat_url, append_url, tools_url)
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => req.bearer_auth(key),
            None => req,
        }
    }

    pub async fn transcribe(&self, wav: Vec<u8>) -> Result<AsrResult, String> {
        const BOUNDARY: &str = "bncallvad7f3";
        let mut body = Vec::with_capacity(wav.len() + 256);
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&wav);
        body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
        let resp = self
            .client
            .post(&self.asr_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| format!("ASR 请求失败：{e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("ASR 响应读取失败：{e}"))?;
        if !status.is_success() {
            return Err(format!("ASR HTTP {status}: {text}"));
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("ASR 响应解析失败：{e}"))?;
        let text = value
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let event = value
            .get("event")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let summary = value
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let emotion = value
            .get("emotion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        Ok(AsrResult {
            text,
            event,
            summary,
            emotion,
        })
    }

    /// 流式合成：每帧字节是 int16 PCM，附 8877 实际采样率。
    pub fn synthesize_stream(
        &self,
        text: &str,
    ) -> mpsc::UnboundedReceiver<Result<(Vec<u8>, u32), String>> {
        let (tx, rx) = mpsc::unbounded_channel();
        let client = self.client.clone();
        let url = self.tts_stream_url.clone();
        let text = text.to_string();
        tokio::spawn(async move {
            let response = match client
                .post(&url)
                .json(&serde_json::json!({ "text": text }))
                .timeout(Duration::from_secs(120))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Err(format!("TTS 流请求失败：{e}")));
                    return;
                }
            };
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                let _ = tx.send(Err(format!("TTS 流 HTTP {status}: {body}")));
                return;
            }

            let mut stream = response.bytes_stream();
            let mut buf = String::new();
            let mut event = String::new();
            let mut data = String::new();
            while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                let bytes = match chunk {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = tx.send(Err(format!("TTS 流读取失败：{e}")));
                        return;
                    }
                };
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_string();
                    buf.drain(..pos + 1);
                    if line.is_empty() {
                        if !data.is_empty() {
                            match event.as_str() {
                                "audio" => match parse_tts_audio(&data) {
                                    Ok(Some(frame)) => {
                                        if tx.send(Ok(frame)).is_err() {
                                            return;
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        let _ = tx.send(Err(e));
                                        return;
                                    }
                                },
                                "error" => {
                                    let message = serde_json::from_str::<serde_json::Value>(&data)
                                        .ok()
                                        .and_then(|v| {
                                            v.get("error")
                                                .or_else(|| v.get("message"))
                                                .and_then(|m| m.as_str())
                                                .map(str::to_string)
                                        })
                                        .unwrap_or(data.clone());
                                    let _ = tx.send(Err(format!("TTS 流错误：{message}")));
                                    return;
                                }
                                "done" => return,
                                _ => {}
                            }
                        }
                        event.clear();
                        data.clear();
                        continue;
                    }
                    if let Some(value) = line.strip_prefix("event:") {
                        event = value.trim().to_string();
                    } else if let Some(value) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(value.trim_start());
                    }
                }
            }
            let _ = tx.send(Err("TTS 流意外结束".to_string()));
        });
        rx
    }

    /// 返回 `(PCM16, 采样率, 声道数)`。
    pub async fn synthesize(&self, text: &str) -> Result<(Vec<i16>, u32, u32), String> {
        let resp = self
            .client
            .post(&self.tts_url)
            .json(&serde_json::json!({ "text": text }))
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| format!("TTS 请求失败：{e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("TTS HTTP {status}: {body}"));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("TTS 响应读取失败：{e}"))?;
        wav_to_pcm16(&bytes)
    }

    pub async fn chat(
        &self,
        message: &str,
        peer_id: &str,
        user_name: &str,
    ) -> Result<String, String> {
        let resp = self
            .auth(self.client.post(&self.chat_url))
            .json(&serde_json::json!({
                "message": message,
                "peer_id": peer_id,
                "user_name": user_name,
                "source": "android",
            }))
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| format!("聊天请求失败：{e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("聊天 HTTP {status}: {text}"));
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("聊天响应解析失败：{e}"))?;
        Ok(value
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string())
    }

    /// 通话回复走流式通道：主后端独立的 LLM 队列 + 不带工具 + SSE 逐字返回。
    ///
    /// 返回一个增量通道，调用方拿到第一句就可以去合成，不必等整段写完。
    /// 最后一帧是 `Done(全文)`（用于落库 / 记录），出错是 `Error`。
    pub fn chat_stream(
        &self,
        message: &str,
        peer_id: &str,
        user_name: &str,
    ) -> mpsc::UnboundedReceiver<ChatDelta> {
        let (tx, rx) = mpsc::unbounded_channel();
        let client = self.client.clone();
        let url = self.stream_url.clone();
        let api_key = self.api_key.clone();
        let body = serde_json::json!({
            "message": message,
            "peer_id": peer_id,
            "user_name": user_name,
            "source": "android",
        });
        tokio::spawn(async move {
            let mut request = client.post(&url).json(&body);
            if let Some(key) = api_key {
                request = request.bearer_auth(key);
            }
            let response = match request.send().await {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(ChatDelta::Error(format!("聊天请求失败：{e}")));
                    return;
                }
            };
            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                let _ = tx.send(ChatDelta::Error(format!("聊天 HTTP {status}: {text}")));
                return;
            }
            let mut stream = response.bytes_stream();
            let mut buf = String::new();
            // 这里必须写全限定：文件顶部还导入了 tokio_stream::StreamExt，
            // 两个 next() 同时可见会 E0034。
            while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                let bytes = match chunk {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = tx.send(ChatDelta::Error(format!("聊天流读取失败：{e}")));
                        return;
                    }
                };
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim().to_string();
                    buf.drain(..pos + 1);
                    let Some(payload) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload.trim())
                    else {
                        continue;
                    };
                    if let Some(delta) = value.get("delta").and_then(|v| v.as_str()) {
                        if !delta.is_empty() && tx.send(ChatDelta::Delta(delta.to_string())).is_err()
                        {
                            return;
                        }
                    } else if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
                        let _ = tx.send(ChatDelta::Error(err.to_string()));
                        return;
                    } else if let Some(content) = value.get("content").and_then(|v| v.as_str()) {
                        let _ = tx.send(ChatDelta::Done(content.to_string()));
                        return;
                    }
                }
            }
            let _ = tx.send(ChatDelta::Error("聊天流意外结束".to_string()));
        });
        rx
    }

    /// 通话结束后把这一通的话写回会话上下文（不产生消息气泡）。
    pub async fn append(&self, peer_id: &str, messages: &[(String, String)]) -> Result<(), String> {
        let payload: Vec<serde_json::Value> = messages
            .iter()
            .map(|(role, content)| serde_json::json!({ "role": role, "content": content }))
            .collect();
        let resp = self
            .auth(self.client.post(&self.append_url))
            .json(&serde_json::json!({ "peer_id": peer_id, "messages": payload }))
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| format!("append 请求失败：{e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("append HTTP {status}: {body}"));
        }
        Ok(())
    }

    /// 通过主后端的 `image_understand` 工具理解一张 JPEG。
    pub async fn understand_image(&self, jpeg_b64: &str, prompt: &str) -> Result<String, String> {
        let resp = self
            .auth(self.client.post(&self.tools_url))
            .json(&serde_json::json!({
                "tool_name": VISION_TOOL,
                "arguments": {
                    "image_base64": jpeg_b64,
                    "mime_type": "image/jpeg",
                    "prompt": prompt,
                },
            }))
            .timeout(Duration::from_secs(90))
            .send()
            .await
            .map_err(|e| format!("视觉请求失败：{e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("视觉 HTTP {status}: {text}"));
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("视觉响应解析失败：{e}"))?;
        let success = value
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !success {
            let err = value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("视觉工具返回失败");
            return Err(err.to_string());
        }
        Ok(value
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string())
    }
}

// ── 视觉缓存 ────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct FrameSnapshot {
    rgb: Arc<Vec<u8>>,
    width: u32,
    height: u32,
    at: Instant,
}

#[derive(Default)]
struct VisionCache {
    latest: Mutex<Option<FrameSnapshot>>,
}

impl VisionCache {
    async fn set(&self, frame: Option<FrameSnapshot>) {
        *self.latest.lock().await = frame;
    }

    /// 取最新帧（必要时缩放到 ≤ 480 宽），编码成 JPEG base64。
    async fn latest_jpeg(&self) -> Option<String> {
        let snap = self.latest.lock().await.clone()?;
        if snap.at.elapsed() > VIDEO_FRAME_TTL {
            return None;
        }
        let (rgb, w, h) = if snap.width > VIDEO_MAX_WIDTH {
            let scale = VIDEO_MAX_WIDTH as f32 / snap.width as f32;
            let nw = VIDEO_MAX_WIDTH;
            let nh = ((snap.height as f32) * scale).max(1.0) as u32;
            (
                resize_rgb(&snap.rgb, snap.width, snap.height, nw, nh),
                nw,
                nh,
            )
        } else {
            ((*snap.rgb).clone(), snap.width, snap.height)
        };
        let image = jpeg::encode_rgb(w, h, &rgb, 70);
        use base64::Engine;
        Some(base64::engine::general_purpose::STANDARD.encode(image))
    }
}

fn resize_rgb(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; (dw * dh * 3) as usize];
    for y in 0..dh {
        let sy = (y as u64 * sh as u64 / dh as u64).min(sh as u64 - 1) as usize;
        for x in 0..dw {
            let sx = (x as u64 * sw as u64 / dw as u64).min(sw as u64 - 1) as usize;
            let si = (sy * sw as usize + sx) * 3;
            let di = ((y * dw + x) * 3) as usize;
            out[di..di + 3].copy_from_slice(&src[si..si + 3]);
        }
    }
    out
}

// ── 一次通话 ────────────────────────────────────────────────────────────────

/// 由插件注入的日志函数（插件日志走宿主 EventBus）。
#[derive(Clone)]
pub struct LogFn(pub Arc<dyn Fn(bool, String) + Send + Sync>);

impl LogFn {
    pub fn info(&self, msg: impl Into<String>) {
        (self.0)(false, msg.into());
    }
    pub fn warn(&self, msg: impl Into<String>) {
        (self.0)(true, msg.into());
    }
}

pub struct CallSession {
    pub room: String,
    pub peer_id: String,
    pub user_name: String,
    backend: AgentBackend,
    log: LogFn,
    /// 每次用户插话自增；回复生成完发现代际变了就丢弃这次回复。
    generation: Arc<AtomicU64>,
    ended: AtomicBool,
    /// 本通对话（role, content），挂断后回写主后端。
    /// 最近十几秒真正播出去的文字，用来识别「麦克风把悦悦自己的声音听回来了」。
    history: Mutex<Vec<(String, String)>>,
    recent_tts: Mutex<(String, Instant)>,
    /// `/api/chat` 已落库的 (用户原文, 回复原文)。
    synced: Mutex<Vec<(String, String)>>,
    vision: VisionCache,
    /// 悦悦正在说话（1 个 permit 被占）。
    speaking: Arc<Semaphore>,
    /// 声音气息层（气声/合唱/混响 + 句尾气息片段）。
    /// std 锁：只在同步的 PCM 处理里短暂持有，不跨 await。
    voice: StdMutex<VoiceFx>,
}

impl CallSession {
    pub fn new(
        room: String,
        peer_id: String,
        user_name: String,
        backend: AgentBackend,
        log: LogFn,
    ) -> Self {
        Self {
            room,
            peer_id,
            user_name,
            backend,
            log,
            generation: Arc::new(AtomicU64::new(0)),
            ended: AtomicBool::new(false),
            history: Mutex::new(Vec::new()),
            recent_tts: Mutex::new((String::new(), Instant::now())),
            synced: Mutex::new(Vec::new()),
            vision: VisionCache::default(),
            speaking: Arc::new(Semaphore::new(1)),
            voice: StdMutex::new(VoiceFx::bypass()),
        }
    }

    /// 按插件配置装配气息层。必须在 `Arc::new` 之前调用（`new()` 返回 `Self`）。
    pub fn with_voice_fx(mut self, config: &CallConfig) -> Self {
        self.voice = StdMutex::new(VoiceFx::from_config(config));
        let state = self
            .voice
            .lock()
            .map(|fx| {
                if fx.enabled() {
                    fx.describe()
                } else {
                    "off".to_string()
                }
            })
            .unwrap_or_else(|_| "off".to_string());
        self.info(format!("声音气息层：{state}"));
        self
    }

    /// TTS 干声（48k 单声道）过气息链；关闭时原样返回，零开销。
    fn process_voice(&self, pcm: &mut [i16]) {
        let Ok(mut fx) = self.voice.lock() else {
            return;
        };
        fx.process(pcm);
    }

    /// 句尾气息片段（按 `voice_moan_prob` 概率）；没有片段时返回 `None`。
    fn take_moan(&self) -> Option<Vec<i16>> {
        let Ok(mut fx) = self.voice.lock() else {
            return None;
        };
        fx.maybe_moan(160)
    }

    fn info(&self, msg: impl AsRef<str>) {
        self.log.info(format!("[{}] {}", self.room, msg.as_ref()));
    }

    fn warn(&self, msg: impl AsRef<str>) {
        self.log.warn(format!("[{}] {}", self.room, msg.as_ref()));
    }

    pub fn peer_id(&self) -> &str {
        &self.peer_id
    }

    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// 挂断时在任何后续处理之前调用，避免已结束的通话继续产生日志/回复。
    pub fn mark_ended(&self) {
        self.ended.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    async fn record(&self, role: &str, content: &str) {
        self.history
            .lock()
            .await
            .push((role.to_string(), content.to_string()));
    }

    /// 记下正在播出去的文字（只留最近 200 字），用于识别 ASR 回声。
    async fn note_tts(&self, text: &str) {
        let mut guard = self.recent_tts.lock().await;
        if guard.1.elapsed() > Duration::from_secs(12) {
            guard.0.clear();
        }
        guard.0.push_str(text);
        let count = guard.0.chars().count();
        if count > 200 {
            guard.0 = guard.0.chars().skip(count - 200).collect();
        }
        guard.1 = Instant::now();
    }

    /// 这句 ASR 是否其实是悦悦自己的声音被麦克风收回来了。
    async fn looks_like_echo(&self, text: &str) -> bool {
        let guard = self.recent_tts.lock().await;
        if guard.1.elapsed() > Duration::from_secs(12) {
            return false;
        }
        echo_like(text, &guard.0)
    }

    /// 标记某一轮已经写回主后端会话上下文（收尾 append 时跳过）。
    async fn mark_synced(&self, role: &str, content: &str) {
        self.synced
            .lock()
            .await
            .push((role.to_string(), content.to_string()));
    }

    /// 这一轮对话立刻写回主后端（hidden，只进模型上下文，不进手机聊天记录）。
    ///
    /// 以前只在挂断时统一回写，结果通话中每句话都是「失忆」的——
    /// 模型看不到本通电话里前面说过什么。现在每轮写完再返回，
    /// 下一句的 `/api/chat/voice/stream` 从 SQLite 取历史时就能带上。
    async fn persist_turn(&self, user: &str, assistant: &str) {
        let messages = vec![
            ("user".to_string(), user.to_string()),
            ("assistant".to_string(), assistant.to_string()),
        ];
        match tokio::time::timeout(
            Duration::from_secs(3),
            self.backend.append(&self.peer_id, &messages),
        )
        .await
        {
            Ok(Ok(())) => {
                self.mark_synced("user", user).await;
                self.mark_synced("assistant", assistant).await;
            }
            Ok(Err(e)) => self.warn(format!("通话记录即时回写失败：{e}")),
            // 写不进去也不能卡住下一句：收尾时还会补一次。
            Err(_) => self.warn("通话记录即时回写超时（3s），收尾补写"),
        }
    }

    /// 单条消息的即时回写（主动拨出的开场白没有对应的用户句）。
    async fn persist_message(&self, role: &str, content: &str) {
        let messages = vec![(role.to_string(), content.to_string())];
        match tokio::time::timeout(
            Duration::from_secs(3),
            self.backend.append(&self.peer_id, &messages),
        )
        .await
        {
            Ok(Ok(())) => self.mark_synced(role, content).await,
            Ok(Err(e)) => self.warn(format!("通话记录即时回写失败：{e}")),
            Err(_) => self.warn("通话记录即时回写超时（3s），收尾补写"),
        }
    }

    /// 把还没写回主后端的对话整理成 append 列表（按出现顺序）。
    async fn unsynced_messages(&self) -> Vec<(String, String)> {
        let history = self.history.lock().await;
        let mut synced = self.synced.lock().await.clone();
        unsynced_from(&history, &mut synced)
    }

    /// 把这一通里没能即时写回的对话（失败 / 被插话截断）补写回主后端。
    pub async fn append_history(&self) {
        // 成功轮次已经在 handle_sentence_text / speak_opening 里即时写过，
        // 这里只补漏掉的，避免在历史里出现两份。
        let history = self.unsynced_messages().await;
        if history.is_empty() {
            return;
        }
        match self.backend.append(&self.peer_id, &history).await {
            Ok(()) => self.info(format!("通话记录已回写会话上下文（{} 条）", history.len())),
            Err(e) => self.warn(format!("通话记录回写失败：{e}")),
        }
    }
}

// ── 进房 + 事件循环 ─────────────────────────────────────────────────────────

enum Turn {
    Utterance {
        text: String,
        /// ASR 附带的语气/声音事件（呼吸、咳嗽、笑声…），只给模型当感知上下文。
        perception: String,
    },
    /// 悦悦自己拨出去的：对方刚接通，先说第一句（不用等对方开口）。
    Opening,
    Failed(String),
}

/// 流式通道的一帧。
pub enum ChatDelta {
    /// 新到的文字增量（未清理标签）。
    Delta(String),
    /// 结束，附完整回复原文。
    Done(String),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct AsrResult {
    pub text: String,
    pub event: String,
    pub summary: String,
    pub emotion: String,
}

fn asr_perception(result: &AsrResult) -> String {
    let event = result.event.trim();
    let emotion = result.emotion.trim();
    let has_event = !event.is_empty() && !matches!(event, "语音" | "Speech");
    let has_emotion = !emotion.is_empty() && !matches!(emotion, "平静" | "不明");
    if !has_event && !has_emotion {
        return String::new();
    }
    if !result.summary.trim().is_empty() {
        return result.summary.trim().to_string();
    }
    match (has_event, has_emotion) {
        (true, true) => format!("{event}，情绪{emotion}"),
        (true, false) => event.to_string(),
        (false, true) => format!("情绪{emotion}"),
        (false, false) => String::new(),
    }
}

/// `/api/chat` → `/api/chat/voice/stream`。
fn voice_stream_url(chat_url: &str) -> String {
    let trimmed = chat_url.trim_end_matches('/');
    if trimmed.ends_with("/stream") {
        return trimmed.to_string();
    }
    format!("{trimmed}/voice/stream")
}

/// `/api/tts` → `/api/tts_stream`；配置里若已直接填了流式地址则原样使用。
fn tts_stream_url(tts_url: &str) -> String {
    let trimmed = tts_url.trim_end_matches('/');
    if trimmed.ends_with("/api/tts_stream") {
        return trimmed.to_string();
    }
    if let Some(prefix) = trimmed.strip_suffix("/api/tts") {
        return format!("{prefix}/api/tts_stream");
    }
    format!("{trimmed}/tts_stream")
}

fn parse_tts_audio(data: &str) -> Result<Option<(Vec<u8>, u32)>, String> {
    use base64::Engine;
    let value: serde_json::Value =
        serde_json::from_str(data).map_err(|e| format!("TTS 流事件解析失败：{e}"))?;
    let Some(encoded) = value.get("pcm").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    if encoded.is_empty() {
        return Ok(None);
    }
    let pcm = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| format!("TTS 音频 base64 解码失败：{e}"))?;
    let sample_rate = value
        .get("sr")
        .and_then(|v| v.as_u64())
        .unwrap_or(32_000)
        .clamp(8_000, 96_000) as u32;
    Ok(Some((pcm, sample_rate)))
}

pub struct AgentRun {
    pub login_url: String,
    pub token: String,
    pub session: Arc<CallSession>,
    /// `/api/call/end` 打过来的挂断信号：让事件循环主动退出，好走完收尾
    /// （回写通话记录、关房）。以前这里是直接 abort 任务，收尾代码全都跑不到。
    pub stop: Arc<tokio::sync::Notify>,
    /// 这通电话是悦悦主动打的（接通后她要先开口）。
    pub outgoing: bool,
    /// 主动拨出时，等对方接听的上限；超时就自己挂掉。
    pub ring_timeout: Option<Duration>,
}

impl AgentRun {
    /// 进房并跑事件循环，直到对方离房/房间断开（随后回写会话上下文）。
    /// `ready` 在 `Room::connect` 有结果时收到一次通知（成功或失败）。
    pub async fn drive(
        self,
        ready: Option<std::sync::mpsc::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        let notify = |ok: &Result<(), String>| {
            if let Some(tx) = ready.as_ref() {
                let _ = tx.send(ok.clone());
            }
        };
        // 多房间各占一条 PeerConnection，订阅用自动订阅即可。
        let options = RoomOptions::default();
        let (room, mut events) = match Room::connect(&self.login_url, &self.token, options).await {
            Ok(v) => {
                notify(&Ok(()));
                v
            }
            Err(e) => {
                let msg = e.to_string();
                notify(&Err(msg.clone()));
                self.session.warn(format!("悦悦进房失败：{msg}"));
                self.session.mark_ended();
                return Err(msg);
            }
        };
        self.session.info("悦悦已以 agent 身份进房");

        let tts_tx = match publish_tts_track(&room).await {
            Ok(tx) => tx,
            Err(e) => {
                self.session.warn(format!("发布语音轨失败：{e}"));
                let _ = room.close().await;
                self.session.mark_ended();
                return Ok(());
            }
        };

        let (turn_tx, turn_rx) = mpsc::unbounded_channel::<Turn>();
        let turn_driver = tokio::spawn(drive_turns(turn_rx, self.session.clone(), tts_tx));
        let mut audio_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let mut video_task: Option<tokio::task::JoinHandle<()>> = None;
        // 主动拨出：对方一直不接就自己挂掉，别让房间空挂着。
        let mut ring = Box::pin(match self.ring_timeout {
            Some(d) => tokio::time::sleep(d),
            None => tokio::time::sleep(Duration::from_secs(86_400)),
        });
        let has_ring_timeout = self.ring_timeout.is_some();
        let mut peer_joined = false;
        let mut greeted = !self.outgoing;

        loop {
            let event = tokio::select! {
                biased;
                _ = self.stop.notified() => {
                    self.session.info("收到挂断信号，主动收尾");
                    None
                }
                _ = &mut ring, if has_ring_timeout && !peer_joined => {
                    self.session.warn("等了这么久没人接，这通电话先挂了");
                    None
                }
                event = events.recv() => event,
            };
            let Some(event) = event else { break };
            match event {
                RoomEvent::TrackSubscribed {
                    track, participant, ..
                } => match track {
                    RemoteTrack::Audio(audio) => {
                        self.session.info(format!(
                            "订阅到 {} 的音频轨 {}",
                            participant.identity().to_string(),
                            audio.name()
                        ));
                        peer_joined = true;
                        // 自己拨出去的：听到对方的声音就说明接通了，先开口。
                        if !greeted {
                            greeted = true;
                            let _ = turn_tx.send(Turn::Opening);
                        }
                        audio_tasks.push(spawn_audio_pipeline(
                            audio,
                            self.session.clone(),
                            turn_tx.clone(),
                        ));
                    }
                    RemoteTrack::Video(video) => {
                        self.session.info(format!(
                            "订阅到 {} 的视频轨 {}",
                            participant.identity().to_string(),
                            video.name()
                        ));
                        peer_joined = true;
                        video_task = Some(spawn_video_pipeline(video, self.session.clone()));
                    }
                },
                RoomEvent::ParticipantDisconnected(participant) => {
                    self.session
                        .info(format!("对方离房：{}", participant.identity().to_string()));
                    break;
                }
                RoomEvent::Disconnected { reason } => {
                    self.session.info(format!("房间断开：{reason:?}"));
                    break;
                }
                _ => {}
            }
        }
        // 收尾：停采音视频 → 收干净残留句子 → 关房 → 回写会话上下文。
        // 每一步都限时：任何一步卡住（尤其 room.close() 会挂死）都不能让上下文回写丢掉。
        for task in audio_tasks {
            task.abort();
        }
        if let Some(task) = video_task {
            task.abort();
        }
        drop(turn_tx);
        if tokio::time::timeout(TURN_DRAIN_TIMEOUT, turn_driver)
            .await
            .is_err()
        {
            self.session.warn("收尾超时：还有句子没处理完，先结束这通电话");
        }
        // 先标记结束，避免关房过程中还往外吐回复。
        self.session.mark_ended();
        if tokio::time::timeout(ROOM_CLOSE_TIMEOUT, room.close())
            .await
            .is_err()
        {
            self.session.warn("关房超时：LiveKit 连接未能正常关闭（已忽略）");
        }
        if tokio::time::timeout(HISTORY_TIMEOUT, self.session.append_history())
            .await
            .is_err()
        {
            self.session.warn("通话记录回写超时");
        }
        self.session.info("本通通话已收尾");
        Ok(())
    }
}

/// agent identity：`agent-yueyue-<room>`。
pub fn agent_identity(room: &str) -> String {
    format!("{AGENT_IDENTITY_PREFIX}{room}")
}

async fn publish_tts_track(room: &Room) -> Result<mpsc::Sender<Vec<i16>>, String> {
    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 2000);
    let track =
        LocalAudioTrack::create_audio_track(TTS_TRACK_NAME, RtcAudioSource::Native(source.clone()));
    let options = TrackPublishOptions {
        source: TrackSource::Microphone,
        ..Default::default()
    };
    room.local_participant()
        .publish_track(LocalTrack::Audio(track), options)
        .await
        .map_err(|e| e.to_string())?;

    let (tx, mut rx) = mpsc::channel::<Vec<i16>>(200);
    tokio::spawn(async move {
        while let Some(pcm) = rx.recv().await {
            for chunk in pcm.chunks(480) {
                let frame = AudioFrame {
                    data: std::borrow::Cow::Borrowed(chunk),
                    sample_rate: 48_000,
                    num_channels: 1,
                    samples_per_channel: chunk.len() as u32,
                };
                if source.capture_frame(&frame).await.is_err() {
                    break;
                }
            }
        }
    });
    Ok(tx)
}

fn spawn_audio_pipeline(
    track: RemoteAudioTrack,
    session: Arc<CallSession>,
    turns: mpsc::UnboundedSender<Turn>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = NativeAudioStream::new(track.rtc_track(), SUBSCRIBE_RATE as i32, 1);
        let mut vad = Vad::new(SUBSCRIBE_RATE)
            .with_silence_ms(VAD_SILENCE_MS)
            .with_prefix_ms(VAD_PREFIX_MS);
        let mut last_peak_warn = Instant::now();
        // 自接入以来是否听到过真实音量（阈值远低于 VAD 的 380，只用来判断链路是否通）。
        let mut heard_sound = false;
        // 两句之间的最长静音与最近一次收句时长，收尾时打一行，便于排查「话被吞了」。
        let mut longest_gap = 0.0f32;
        let mut quiet_secs = 0.0f32;
        let mut last_sentence = "无".to_string();
        while let Some(frame) = stream.next().await {
            if session.is_ended() {
                return;
            }
            let pcm: Vec<i16> = frame.data.iter().copied().collect();
            let frame_secs = pcm.len() as f32 / SUBSCRIBE_RATE as f32;
            quiet_secs += frame_secs;
            longest_gap = longest_gap.max(quiet_secs);
            // 音量自检：连续 3 秒几乎没声音就提醒一次（多半是对方麦克风静音 / 音频权限没给）。
            if !heard_sound {
                if pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) >= QUIET_PEAK {
                    heard_sound = true;
                } else if last_peak_warn.elapsed() >= Duration::from_secs(3) {
                    last_peak_warn = Instant::now();
                    session.warn("收到的音频接近静音（检查对方麦克风 / 音频权限）");
                }
            }
            for sentence in vad.push(&pcm) {
                last_sentence = format!("{:.1}s", sentence.len() as f32 / SUBSCRIBE_RATE as f32);
                quiet_secs = 0.0;
                handle_sentence(&session, sentence, &turns).await;
            }
        }
        session.info(format!(
            "音频管线结束：最长静音间隔 {longest_gap:.1}s，最后一句 {last_sentence}"
        ));
        if let Some(sentence) = vad.flush() {
            if !session.is_ended() {
                handle_sentence(&session, sentence, &turns).await;
            }
        }
    })
}

async fn handle_sentence(
    session: &Arc<CallSession>,
    pcm: Vec<i16>,
    turns: &mpsc::UnboundedSender<Turn>,
) {
    if pcm.len() as u32 * 1000 / SUBSCRIBE_RATE < MIN_UTTERANCE_MS {
        return;
    }
    // 这句是否和悦悦的播报重叠。**先别停播报**：要等 ASR 出来才知道
    // 是真插话还是「嗯/好」这种附和；上一版在这里直接停播，结果用户
    // 随口应一声，她话说到一半就闭嘴了，剩下半句永远出不来。
    let overlapped = session.speaking.clone().try_acquire_owned().is_err();
    let seconds = pcm.len() as f32 / SUBSCRIBE_RATE as f32;
    let wav = pcm16_to_wav(&pad_for_asr(&pcm), SUBSCRIBE_RATE);
    let result = session.backend.transcribe(wav).await;
    match result {
        Ok(result) => {
            let text = result.text.trim().to_string();
            let alnum = text.chars().filter(|c| c.is_alphanumeric()).count();
            let perception = asr_perception(&result);

            // 空文本但 SenseVoice 标了声音事件（呼吸、咳嗽、笑声…）时，
            // 把事件交给对话模型，让它像听到声音一样自然回应；纯标点仍丢弃。
            if alnum == 0 {
                if !perception.is_empty() {
                    session.info(format!(
                        "ASR 听到非语音事件：{}（{seconds:.1}s 音频）",
                        perception
                    ));
                    let _ = turns.send(Turn::Utterance {
                        text: String::new(),
                        perception,
                    });
                } else {
                    session.info(format!(
                        "ASR 只识别出标点「{}」，当噪声忽略（{seconds:.1}s 音频）",
                        text
                    ));
                }
                return;
            }
            // 外放时麦克风会把悦悦自己的声音收回来；这种不能当成用户插话。
            if session.looks_like_echo(&text).await {
                session.info(format!(
                    "ASR 文本像悦悦自己的声音（回声），忽略：{}",
                    truncate_chars(text.trim(), 24)
                ));
                return;
            }
            // 「嗯/好/对」这类短附和既不该打断她，也不值得单独回一轮。
            // 带问号的「啊？」不算附和，那是真的在问。
            let question = text.contains('?') || text.contains('？');
            if !question && is_backchannel(&text) && overlapped {
                session.info(format!("用户短附和「{}」，继续播报", text));
                return;
            }
            // 真插话：到这里才停掉当前这轮，然后照常回答新的一句。
            if overlapped {
                session.generation.fetch_add(1, Ordering::SeqCst);
                session.info("用户插话：停止本轮播报，处理新一句");
            }
            session.info(format!("用户说（{seconds:.1}s）：{text}"));
            let _ = turns.send(Turn::Utterance { text, perception });
        }
        Err(e) => {
            session.warn(format!("ASR 失败（{seconds:.1}s）：{e}"));
            let _ = turns.send(Turn::Failed(e));
        }
    }
}

/// 8877 的 ASR 会拒绝 <250ms 的音频；单字常常正好在边界附近。
/// 这里只补静音，不改动原有语音内容，避免「嗯」在入口就被服务端判成空。
fn pad_for_asr(pcm: &[i16]) -> Vec<i16> {
    const MIN_ASR_MS: usize = 300;
    let min_samples = SUBSCRIBE_RATE as usize * MIN_ASR_MS / 1000;
    if pcm.len() >= min_samples {
        return pcm.to_vec();
    }
    let lead = (min_samples - pcm.len()) / 2;
    let mut padded = Vec::with_capacity(min_samples);
    padded.extend(std::iter::repeat(0i16).take(lead));
    padded.extend_from_slice(pcm);
    padded.extend(std::iter::repeat(0i16).take(min_samples - padded.len()));
    padded
}

fn spawn_video_pipeline(
    track: RemoteVideoTrack,
    session: Arc<CallSession>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = NativeVideoStream::new(track.rtc_track());
        let mut last: Option<Instant> = None;
        let mut logged = false;
        while let Some(frame) = stream.next().await {
            if session.is_ended() {
                return;
            }
            if let Some(t) = last {
                if t.elapsed() < Duration::from_millis(500) {
                    continue;
                }
            }
            last = Some(Instant::now());
            let (w, h) = (
                VideoBuffer::width(&*frame.buffer),
                VideoBuffer::height(&*frame.buffer),
            );
            if w == 0 || h == 0 {
                continue;
            }
            let mut argb = vec![0u8; (w * h * 4) as usize];
            // 取 I420 平面自行转 RGB（公开 API 里没有跨平台 to_argb）。
            let i420 = frame.buffer.to_i420();
            let (y_plane, u_plane, v_plane) = i420.data();
            let (sy, su, sv) = i420.strides();
            for row in 0..h as usize {
                for col in 0..w as usize {
                    let y = y_plane[row * sy as usize + col] as f32;
                    let u = u_plane[(row / 2) * su as usize + col / 2] as f32 - 128.0;
                    let v = v_plane[(row / 2) * sv as usize + col / 2] as f32 - 128.0;
                    let i = (row * w as usize + col) * 4;
                    argb[i] = (y + 1.402 * v).clamp(0.0, 255.0) as u8;
                    argb[i + 1] = (y - 0.344_136 * u - 0.714_136 * v).clamp(0.0, 255.0) as u8;
                    argb[i + 2] = (y + 1.772 * u).clamp(0.0, 255.0) as u8;
                    argb[i + 3] = 255;
                }
            }
            let mut rgb = Vec::with_capacity((w * h * 3) as usize);
            for px in argb.chunks_exact(4) {
                rgb.extend_from_slice(&px[..3]);
            }
            session
                .vision
                .set(Some(FrameSnapshot {
                    rgb: Arc::new(rgb),
                    width: w,
                    height: h,
                    at: Instant::now(),
                }))
                .await;
            if !logged {
                logged = true;
                session.info(format!("已能取到视频帧：{w}x{h}"));
            }
        }
    })
}

/// 处理一句识别文本：可选视觉理解 → 主后端聊天 → TTS → 推流。
async fn handle_sentence_text(
    session: &Arc<CallSession>,
    text: String,
    perception: String,
    tts: &mpsc::Sender<Vec<i16>>,
) {
    let generation = session.generation.load(Ordering::SeqCst);
    // 计时起点 = ASR 返回（VAD 静音 + ASR 在 handle_sentence 里已经过去了）。
    let started = Instant::now();
    let mut first_audio: Option<Duration> = None;
    let history_text = if text.is_empty() {
        format!("（系统感知：{perception}）")
    } else {
        text.clone()
    };
    session.record("user", &history_text).await;

    let mut message = if perception.is_empty() {
        text.clone()
    } else if text.is_empty() {
        format!("（系统感知：{perception}。对方没有说话，只有这个声音。）")
    } else {
        format!(
            "{text}\n\n（系统感知：刚才这段语音里还有{perception}。\
             请自然地把这个语气/声音纳入回应，但不要复述这些标签。）"
        )
    };
    if !text.is_empty() && is_vision_question(&text) {
        match session.vision.latest_jpeg().await {
            Some(jpeg_b64) => {
                match session
                    .backend
                    .understand_image(&jpeg_b64, VISION_PROMPT)
                    .await
                {
                    Ok(desc) if !desc.is_empty() => {
                        session.info(format!(
                            "视觉理解（{} 字）：{}",
                            desc.chars().count(),
                            truncate_chars(&desc, 80)
                        ));
                        message = format!(
                            "{text}\n\n【你通过摄像头看到的画面（用户知道你在看）】{desc}\n\
                             请结合这段话，用口语自然地回答用户的问题，不要说「根据描述」之类的话。"
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        session.warn(format!("视觉理解失败：{e}"));
                        message = format!("{text}\n\n【摄像头画面暂时看不清】");
                    }
                }
            }
            None => {
                session.info("用户问到了画面，但当前没有可用的视频帧");
                message = format!("{text}\n\n【现在摄像头没有画面】");
            }
        }
    }

    // 流式要回复：模型一吐出第一句就合成推流，不等整段写完。
    let mut stream = session
        .backend
        .chat_stream(&message, &session.peer_id, &session.user_name);
    let mut raw = String::new();
    let mut pending = String::new();
    let mut permit: Option<OwnedSemaphorePermit> = None;
    let mut first_piece = true;
    let mut failed: Option<String> = None;

    loop {
        let Some(event) = stream.recv().await else {
            break;
        };
        match event {
            ChatDelta::Delta(delta) => {
                raw.push_str(&delta);
                pending.push_str(&delta);
                while let Some(piece) = take_playable(&mut pending, first_piece) {
                    let clean = strip_role_tags(&piece);
                    if clean.trim().is_empty() {
                        continue;
                    }
                    if permit.is_none() {
                        permit = session.speaking.clone().acquire_owned().await.ok();
                    }
                    if session.is_ended()
                        || session.generation.load(Ordering::SeqCst) != generation
                    {
                        session.info("回复生成期间通话结束或用户插话，跳过播报");
                        return;
                    }
                    let fade_in = first_piece;
                    first_piece = false;
                    speak_piece(session, &clean, tts, generation, fade_in, false).await;
                    first_audio.get_or_insert_with(|| started.elapsed());
                    if session.generation.load(Ordering::SeqCst) != generation {
                        return;
                    }
                }
            }
            ChatDelta::Done(content) => {
                raw = content;
                break;
            }
            ChatDelta::Error(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    drop(permit);

    if let Some(e) = failed {
        session.warn(format!("聊天失败：{e}"));
        return;
    }
    let spoken = strip_role_tags(&raw);
    if spoken.trim().is_empty() {
        session.warn("主后端返回空回复");
        return;
    }
    match first_audio {
        Some(d) => session.info(format!(
            "悦悦回复（首句出声 {:.0}ms）：{}",
            d.as_secs_f64() * 1000.0,
            spoken.trim()
        )),
        None => session.info(format!("悦悦回复：{}", spoken.trim())),
    }
    session.record("assistant", spoken.trim()).await;
    // 立刻写回（hidden）：这一通后面的每句请求都要能看到刚才这轮。
    session.persist_turn(&history_text, spoken.trim()).await;

    // 尾巴（没有句末标点的最后半句）也要说出来。
    let tail = strip_role_tags(&pending);
    let tail = tail.trim().to_string();
    if !tail.is_empty() {
        if session.is_ended() || session.generation.load(Ordering::SeqCst) != generation {
            session.info("回复生成期间通话结束或用户插话，跳过播报");
            return;
        }
        let _permit = session.speaking.clone().acquire_owned().await.ok();
        let fade_in = first_piece;
        speak_piece(session, &tail, tts, generation, fade_in, true).await;
    }
    // 整轮收尾：按概率补一段句尾气息（走同一条 TTS 轨，对端听不出是拼的）。
    // 放在这里而不是 speak_piece 里，是因为一条回复可能切成好几段播，
    // 而且最后一段以句号结尾时根本没有 tail 分支。
    if first_audio.is_some() && session.generation.load(Ordering::SeqCst) == generation {
        let _permit = session.speaking.clone().acquire_owned().await.ok();
        if let Some(moan) = session.take_moan() {
            let _ = push_pcm48(session, &moan, tts, generation).await;
        }
    }
    session.info(format!(
        "本轮耗时 {:.0}ms（ASR 返回 → 播完）",
        started.elapsed().as_secs_f64() * 1000.0
    ));
}

/// 从累积文本里切出一段可以马上念的片段。
///
/// 优先级：句末标点 → 够长后的逗号/空格断句 → 硬切。
/// 第一段门槛更低（6 字），因为「第一个字出声」是通话体感的关键。
fn take_playable(buf: &mut String, first: bool) -> Option<String> {
    const ENDERS: [char; 6] = ['。', '！', '？', '!', '?', '\n'];
    if let Some((idx, ch)) = buf.char_indices().find(|(_, c)| ENDERS.contains(c)) {
        let cut = idx + ch.len_utf8();
        let piece = buf[..cut].to_string();
        buf.drain(..cut);
        return Some(piece);
    }
    let soft_limit = if first { 6 } else { 30 };
    if buf.chars().count() < soft_limit {
        return None;
    }
    const SOFT: [char; 4] = ['，', ',', '、', ' '];
    if let Some((idx, ch)) = buf.char_indices().rev().find(|(_, c)| SOFT.contains(c)) {
        let cut = idx + ch.len_utf8();
        let piece = buf[..cut].to_string();
        buf.drain(..cut);
        return Some(piece);
    }
    let mut cut = buf.len();
    for (n, (idx, ch)) in buf.char_indices().enumerate() {
        if n + 1 == soft_limit {
            cut = idx + ch.len_utf8();
            break;
        }
    }
    let piece = buf[..cut].to_string();
    buf.drain(..cut);
    Some(piece)
}

async fn speak(
    session: &Arc<CallSession>,
    reply: &str,
    tts: &mpsc::Sender<Vec<i16>>,
    generation: u64,
) {
    let _permit = session.speaking.clone().acquire_owned().await.ok();
    speak_piece(session, reply, tts, generation, true, true).await;
}

/// 合成并推流一段话。调用方必须已经持有 `session.speaking` 的 permit
/// —— 流式播报一段话会分很多片，permit 只在整轮开头取一次，
/// 否则后面几片会和自己的前一片抢锁。
async fn speak_piece(
    session: &Arc<CallSession>,
    reply: &str,
    tts: &mpsc::Sender<Vec<i16>>,
    generation: u64,
    fade_in: bool,
    tail_pad: bool,
) {
    if reply.trim().is_empty() {
        return;
    }
    session.note_tts(reply).await;
    let started = Instant::now();
    let mut sent_any = false;
    let mut stream = session.backend.synthesize_stream(reply);
    while let Some(frame) = stream.recv().await {
        match frame {
            Ok((bytes, rate)) => {
                let pcm = pcm16_from_le_bytes(&bytes);
                let mono = downmix(&pcm, 1);
                let mut pcm48 = resample_mono(&mono, rate.max(1), 48_000);
                if pcm48.is_empty() {
                    continue;
                }
                if sent_any {
                    fade_in_samples(&mut pcm48, false);
                } else {
                    fade_in_samples(&mut pcm48, fade_in);
                    if !sent_any {
                        session.info(format!(
                            "TTS 首包（流式 {:.0}ms）：{}",
                            started.elapsed().as_secs_f64() * 1000.0,
                            reply.chars().take(24).collect::<String>()
                        ));
                    }
                }
                session.process_voice(&mut pcm48);
                if !push_pcm48(session, &pcm48, tts, generation).await {
                    return;
                }
                sent_any = true;
            }
            Err(e) => {
                if !sent_any {
                    session.warn(format!("TTS 流失败，改用整段合成：{e}"));
                } else {
                    session.warn(format!("TTS 流中途失败，停止本句：{e}"));
                }
                break;
            }
        }
    }
    if !sent_any {
        // 兼容只提供 /api/tts 的旧服务；流式地址失败时仍能保住这一句。
        let (pcm, rate, channels) = match session.backend.synthesize(reply).await {
            Ok(v) => v,
            Err(e) => {
                session.warn(format!("TTS 失败：{e}"));
                return;
            }
        };
        let mono = downmix(&pcm, channels);
        let mut pcm48 = resample_mono(&mono, rate.max(1), 48_000);
        if pcm48.is_empty() {
            return;
        }
        fade_in_samples(&mut pcm48, fade_in);
        session.process_voice(&mut pcm48);
        if !push_pcm48(session, &pcm48, tts, generation).await {
            return;
        }
        sent_any = true;
    }
    if sent_any && tail_pad {
        // 尾部补 300ms 静音让对端缓冲播完（分片中间不能加，会变成一串停顿）。
        // 句尾气息片段由调用方在整轮结束时统一发，避免这里和尾巴重复。
        let silence = vec![0i16; 14_400];
        let _ = push_pcm48(session, &silence, tts, generation).await;
    }
}

fn pcm16_from_le_bytes(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

fn fade_in_samples(samples: &mut [i16], enabled: bool) {
    if !enabled {
        return;
    }
    let fade = 4800.min(samples.len());
    for (i, sample) in samples.iter_mut().take(fade).enumerate() {
        *sample = ((*sample as f32) * (i as f32 / fade as f32)) as i16;
    }
}

async fn push_pcm48(
    session: &Arc<CallSession>,
    pcm48: &[i16],
    tts: &mpsc::Sender<Vec<i16>>,
    generation: u64,
) -> bool {
    for chunk in pcm48.chunks(480) {
        if session.generation.load(Ordering::SeqCst) != generation || session.is_ended() {
            session.info("悦悦被打断，停止播报");
            return false;
        }
        // 不需要人为限速：NativeAudioSource 自带 queue_size_ms 缓冲。
        if tts.send(chunk.to_vec()).await.is_err() {
            return false;
        }
    }
    true
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// 同一句话的重合收句判定时间窗：VAD 在「超长截断」和「静音收句」两个时机可能把
/// 尾巴同几句一起交出来（第二句尤其容易这样），ASR 结果完全相同时按重复处理。
const DUPLICATE_TURN_WINDOW: Duration = Duration::from_secs(10);

/// 由事件循环串行处理句子（避免多句并发请求打乱对话顺序）。
async fn drive_turns(
    mut turns: mpsc::UnboundedReceiver<Turn>,
    session: Arc<CallSession>,
    tts: mpsc::Sender<Vec<i16>>,
) {
    let mut last: Option<(String, Instant)> = None;
    while let Some(turn) = turns.recv().await {
        if session.is_ended() {
            continue;
        }
        // 她在播报/思考时，用户可能又补了一两句。把已经排队的句子并成一轮，
        // 否则模型会逐句回答半截话：先回「嗯。」，再回后半句，听起来就像没听清乱接。
        let turn = match turn {
            Turn::Utterance {
                mut text,
                mut perception,
            } => {
                while let Ok(next) = turns.try_recv() {
                    match next {
                        Turn::Utterance {
                            text: more,
                            perception: more_perception,
                        } => {
                            if !more.is_empty() {
                                if !text.is_empty()
                                    && !matches!(
                                        text.chars().last(),
                                        Some(
                                            '。' | '！' | '？' | '!' | '?' | '，' | ',' | '、'
                                        )
                                    )
                                {
                                    text.push('，');
                                }
                                text.push_str(&more);
                            }
                            if !more_perception.is_empty() {
                                if !perception.is_empty() {
                                    perception.push('；');
                                }
                                perception.push_str(&more_perception);
                            }
                        }
                        Turn::Failed(e) => session.warn(e),
                        // 开场白只会出现在接通瞬间，排队中混进来的忽略。
                        Turn::Opening => {}
                    }
                }
                Turn::Utterance { text, perception }
            }
            other => other,
        };
        if let Turn::Utterance { text, .. } = &turn {
            if !text.is_empty() {
                if let Some((prev, at)) = &last {
                    if prev == text && at.elapsed() < DUPLICATE_TURN_WINDOW {
                        session.info("同一句被重复识别，跳过本次");
                        continue;
                    }
                }
                last = Some((text.clone(), Instant::now()));
            }
        }
        match turn {
            Turn::Utterance { text, perception } => {
                handle_sentence_text(&session, text, perception, &tts).await
            }
            Turn::Opening => speak_opening(&session, &tts).await,
            Turn::Failed(e) => session.warn(e),
        }
    }
}

/// 主动拨出、对方刚接通时的第一句。不等对方开口，否则接通就是一片安静，
/// 用的人只会以为没打通。
async fn speak_opening(session: &Arc<CallSession>, tts: &mpsc::Sender<Vec<i16>>) {
    const LINES: [&str; 3] = ["喂？是我。", "喂，听得见吗？", "喂？你在忙吗？"];
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_millis() as usize;
    let line = LINES[seed % LINES.len()];
    let generation = session.generation.load(Ordering::SeqCst);
    session.info(format!("悦悦先开口：{line}"));
    session.record("assistant", line).await;
    // 开场白也要进上下文，否则对方第一句回过来时她不知道自己刚说了什么。
    session.persist_message("assistant", line).await;
    speak(session, line, tts, generation).await;
}

/// TTS 前清理：角色标签里的名字保留（如 `<role>悦悦</role>`），其余标签删除；
/// 括号里的动作提示（如「（笑着说）」「[招手]」）去掉，并压缩多余空行。
pub fn strip_role_tags(text: &str) -> String {
    let mut text = text.to_string();
    for tag in ["role", "name", "speaker", "character"] {
        text = text
            .replace(&format!("<{tag}>"), "")
            .replace(&format!("</{tag}>"), "");
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    loop {
        let Some(start) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        let Some(end_rel) = rest[start..].find('>') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + end_rel + 1..];
    }
    let mut cleaned = String::with_capacity(out.len());
    let mut depth = 0usize;
    for ch in out.chars() {
        match ch {
            '（' | '(' | '【' | '[' | '〔' | '『' => depth += 1,
            '）' | ')' | '】' | ']' | '〕' | '』' => depth = depth.saturating_sub(1),
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    let lines: Vec<&str> = cleaned.lines().map(str::trim).collect();
    let mut result = String::with_capacity(cleaned.len());
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(line);
    }
    result
}

/// 只留可读字符（中文/字母/数字），用于回声比对。
fn normalize_speech(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// ASR 文本是否像最近播报内容的回声：整段包含，或二元组重合 ≥70%。
fn echo_like(heard: &str, spoken: &str) -> bool {
    let heard = normalize_speech(heard);
    if heard.chars().count() < 2 {
        return false;
    }
    let spoken = normalize_speech(spoken);
    if spoken.is_empty() {
        return false;
    }
    if spoken.contains(&heard) {
        return true;
    }
    let heard_chars: Vec<char> = heard.chars().collect();
    if heard_chars.len() < 4 {
        return false;
    }
    let spoken_chars: Vec<char> = spoken.chars().collect();
    let total = heard_chars.len() - 1;
    let hit = heard_chars
        .windows(2)
        .filter(|pair| {
            spoken_chars
                .windows(2)
                .any(|p| p[0] == pair[0] && p[1] == pair[1])
        })
        .count();
    hit * 100 >= total * 70
}

/// 通话中的短附和：用户在悦悦说话时「嗯」一声，不该被当成新一轮提问。
fn is_backchannel(text: &str) -> bool {
    const WORDS: &[&str] = &[
        "嗯", "嗯嗯", "哦", "哦哦", "噢", "喔", "对", "对对", "对啊", "对呀", "好", "好嘞",
        "好啊", "好呀", "行", "行啊", "是", "是的", "是啊", "啊", "诶", "欸", "唉", "哈",
        "哈哈", "呵", "嘿嘿", "可以", "可以啊", "ok", "okay",
    ];
    let normalized = normalize_speech(text);
    !normalized.is_empty() && WORDS.contains(&normalized.as_str())
}

/// 通话记录与已回写记录的差集：同一条消息按出现次数一对一抵消。
fn unsynced_from(
    history: &[(String, String)],
    synced: &mut Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (role, content) in history.iter() {
        if let Some(pos) = synced
            .iter()
            .position(|(r, c)| r == role && c.trim() == content.trim())
        {
            synced.remove(pos);
            continue;
        }
        out.push((role.clone(), content.clone()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_detection_ignores_own_tts() {
        let spoken = "我这边说话老是有延迟，你那头估计更乱。要不我先停一下，你也别硬撑。";
        assert!(echo_like("我这边说话老是有延迟", spoken));
        assert!(echo_like("你那头估计更乱", spoken));
        // ASR 对回声常见的轻微错字：二元组重合仍然够高。
        assert!(echo_like("我这边说话老是有延吃", spoken));
        // 真实插话不能被当回声吞掉。
        assert!(!echo_like("我说", spoken));
        assert!(!echo_like("你刚说什么", spoken));
        assert!(!echo_like("等一下", spoken));
    }

    #[test]
    fn asr_perception_keeps_breath_and_emotion() {
        let result = AsrResult {
            text: String::new(),
            event: "呼吸声".into(),
            summary: "声音里有呼吸声".into(),
            emotion: "平静".into(),
        };
        assert_eq!(asr_perception(&result), "声音里有呼吸声");

        let neutral = AsrResult {
            text: "嗯".into(),
            event: "Speech".into(),
            summary: "音量正常，音高正常，语速正常".into(),
            emotion: "平静".into(),
        };
        assert!(asr_perception(&neutral).is_empty());
    }

    #[test]
    fn tts_stream_url_and_event_parser() {
        assert_eq!(
            tts_stream_url("http://127.0.0.1:8877/api/tts"),
            "http://127.0.0.1:8877/api/tts_stream"
        );
        assert_eq!(
            tts_stream_url("http://127.0.0.1:8877/api/tts_stream/"),
            "http://127.0.0.1:8877/api/tts_stream"
        );
        let frame = parse_tts_audio(r#"{"pcm":"AAEAAA==","sr":32000}"#)
            .expect("parse")
            .expect("audio");
        assert_eq!(frame.0, vec![0, 1, 0, 0]);
        assert_eq!(frame.1, 32_000);
    }

    #[test]
    fn backchannel_detection() {
        assert!(is_backchannel("嗯。"));
        assert!(is_backchannel("好"));
        assert!(is_backchannel("行啊"));
        assert!(is_backchannel("OK"));
        assert!(!is_backchannel("嗯我听着呢"));
        assert!(!is_backchannel("好你说的算"));
    }

    #[test]
    fn unsynced_skips_already_persisted_turns() {
        let history = vec![
            ("user".to_string(), "在吗".to_string()),
            ("assistant".to_string(), "在呢".to_string()),
            ("assistant".to_string(), "喂？是我。".to_string()),
        ];
        let mut synced = vec![
            ("user".to_string(), "在吗".to_string()),
            ("assistant".to_string(), "在呢".to_string()),
            ("assistant".to_string(), "喂？是我。".to_string()),
        ];
        assert!(unsynced_from(&history, &mut synced).is_empty());
    }

    #[test]
    fn unsynced_keeps_duplicates_by_occurrence() {
        let history = vec![
            ("user".to_string(), "嗯".to_string()),
            ("assistant".to_string(), "怎么了".to_string()),
            ("user".to_string(), "嗯".to_string()),
            ("assistant".to_string(), "你说".to_string()),
        ];
        // 只回写过第一对：第二个「嗯」不能因为文本相同被一起吞掉。
        let mut synced = vec![
            ("user".to_string(), "嗯".to_string()),
            ("assistant".to_string(), "怎么了".to_string()),
        ];
        let left = unsynced_from(&history, &mut synced);
        assert_eq!(
            left,
            vec![
                ("user".to_string(), "嗯".to_string()),
                ("assistant".to_string(), "你说".to_string()),
            ]
        );
    }

    #[test]
    fn vision_question_detection() {
        assert!(is_vision_question("你能看到我吗"));
        assert!(is_vision_question("我穿的什么颜色衣服"));
        assert!(is_vision_question("画面里有什么呀"));
        assert!(is_vision_question("你看得出来我手里拿着什么吗"));
        assert!(!is_vision_question("今天天气怎么样"));
        assert!(!is_vision_question("给我讲个故事"));
    }

    #[test]
    fn agent_identity_contains_room() {
        assert_eq!(agent_identity("ai-call-x-1"), "agent-yueyue-ai-call-x-1");
    }

    #[test]
    fn role_strip_keeps_response_text() {
        let raw = "<role>悦悦</role>\n\n哈哈哈，你来啦！";
        assert_eq!(strip_role_tags(raw), "悦悦\n哈哈哈，你来啦！");
        assert_eq!(strip_role_tags("普通回复"), "普通回复");
        assert_eq!(strip_role_tags("<role>悦悦</role>早上好"), "悦悦早上好");
        assert_eq!(strip_role_tags("（笑着说）你好呀"), "你好呀");
        assert_eq!(strip_role_tags("[招手] 在干嘛"), "在干嘛");
    }
}
