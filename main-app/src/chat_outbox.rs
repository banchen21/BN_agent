//! ChatOutbox — 给「只能轮询」的客户端（手机 App）准备的待投递队列。
//!
//! ## 为什么需要
//!
//! 手机端是请求-响应模式：它调 `POST /api/chat` 才有回复，服务端没有推送通道。
//! 而 `proactive-plugin` 的主动开口是服务端自发产生的，最终只变成一条
//! `assistant.message` 事件——TG/微信这类 IM 插件会订阅并真正发出去，手机没有订阅者，
//! 消息就这么消失了。
//!
//! 这里订阅 `assistant.message`，把回复按 peer 攒进短队列，客户端轮询
//! `GET /api/chat/pending?peer_id=...` 取走。
//!
//! ## 边界
//!
//! - **取走即删**（at-most-once）：客户端拿到就该负责显示，重复拉不会重复给。
//! - 每 peer 最多 [`MAX_PER_PEER`] 条，超了丢最旧的——防止某个客户端长期不拉把内存吃胖。
//! - 只对 `assistant.message` 生效；`POST /api/chat` 自己的回复是直接返回给 HTTP 的，
//!   不走事件总线，所以**不会**在队列里重复出现。
//! - 按 `peer_id` 严格隔离：TG 的回复进 `telegram:*` 的队列，手机拉 `android:*` 的，
//!   互不串台。

use actix::prelude::*;
use parking_lot::Mutex;
use plugin_interface::*;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// 每个 peer 队列的软上限。
const MAX_PER_PEER: usize = 20;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PendingMessage {
    pub id: u64,
    pub peer_id: String,
    /// 文本正文；纯图片消息时为空字符串。
    pub text: String,
    /// 图片（base64，不带 data: 前缀）。手机端拿到后落本地文件再显示。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// 语音（base64，WAV）。主动开口时 Agent 可以用自己的声音说话。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mime: Option<String>,
    /// 语音时长（秒），手机端用来画气泡。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u32>,
    pub created_at_ms: u64,
}

pub struct ChatOutbox {
    inner: Mutex<Inner>,
    /// 有路径时，队列在每次变化后落盘；重启进程不会丢还没被手机取走的图/话。
    path: Option<PathBuf>,
}

impl Default for ChatOutbox {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    queues: HashMap<String, VecDeque<PendingMessage>>,
}

/// 落盘格式（`data/chat_outbox.json`）。
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Persisted {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    queues: HashMap<String, VecDeque<PendingMessage>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ChatOutbox {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            path: None,
        }
    }

    /// 带落盘的队列：启动时恢复未投递的消息，之后每次入队/取走都写文件。
    pub fn with_persistence(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut inner = Inner::default();
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Persisted>(&text) {
                Ok(persisted) => {
                    inner.next_id = persisted.next_id;
                    inner.queues = persisted.queues;
                    let count: usize = inner.queues.values().map(|q| q.len()).sum();
                    if count > 0 {
                        log::info!(
                            "[Outbox] restored {count} pending message(s) from {:?}",
                            path
                        );
                    }
                }
                Err(e) => log::warn!("[Outbox] 解析 {:?} 失败，忽略旧队列：{e}", path),
            },
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                log::warn!("[Outbox] 读取 {:?} 失败：{e}", path);
            }
            Err(_) => {}
        }
        Self {
            inner: Mutex::new(inner),
            path: Some(path),
        }
    }

    /// 把当前队列原子写回磁盘（tmp + rename），失败只记日志，不影响投递。
    fn save(&self, inner: &Inner) {
        let Some(path) = &self.path else {
            return;
        };
        let persisted = Persisted {
            next_id: inner.next_id,
            queues: inner.queues.clone(),
        };
        let Ok(text) = serde_json::to_string(&persisted) else {
            return;
        };
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            if let Err(e) = std::fs::rename(&tmp, path) {
                log::warn!("[Outbox] 写回 {:?} 失败：{e}", path);
            }
        }
    }

    /// 入队一条待投递消息。空白文本直接忽略（模型有时只吐 tool_call）。
    pub fn push(&self, peer_id: &str, text: &str) -> Option<u64> {
        self.push_message(peer_id, text, None, None, None, None, None)
    }

    /// 入队一条带图片的消息（Agent 发来的照片 / 自拍）。
    ///
    /// 文本可以为空（纯图片），但图片 base64 不能空。
    pub fn push_image(
        &self,
        peer_id: &str,
        text: &str,
        image_base64: &str,
        mime_type: &str,
    ) -> Option<u64> {
        if image_base64.trim().is_empty() {
            return self.push(peer_id, text);
        }
        self.push_message(
            peer_id,
            text,
            Some(image_base64.to_string()),
            Some(mime_type.to_string()),
            None,
            None,
            None,
        )
    }

    /// 入队一条语音消息。`text` 是这句语音的原文（手机端做气泡转写用）。
    pub fn push_audio(
        &self,
        peer_id: &str,
        text: &str,
        audio_base64: &str,
        mime_type: &str,
        duration_secs: u32,
    ) -> Option<u64> {
        if audio_base64.trim().is_empty() {
            return self.push(peer_id, text);
        }
        self.push_message(
            peer_id,
            text,
            None,
            None,
            Some(audio_base64.to_string()),
            Some(mime_type.to_string()),
            Some(duration_secs.max(1)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn push_message(
        &self,
        peer_id: &str,
        text: &str,
        image_base64: Option<String>,
        mime_type: Option<String>,
        audio_base64: Option<String>,
        audio_mime: Option<String>,
        duration_secs: Option<u32>,
    ) -> Option<u64> {
        let peer_id = peer_id.trim();
        let text = text.trim();
        if peer_id.is_empty()
            || (text.is_empty() && image_base64.is_none() && audio_base64.is_none())
        {
            return None;
        }
        let mut inner = self.inner.lock();
        inner.next_id = inner.next_id.saturating_add(1);
        let id = inner.next_id;
        let queue = inner.queues.entry(peer_id.to_string()).or_default();
        queue.push_back(PendingMessage {
            id,
            peer_id: peer_id.to_string(),
            text: text.to_string(),
            image_base64,
            mime_type,
            audio_base64,
            audio_mime,
            duration_secs,
            created_at_ms: now_ms(),
        });
        while queue.len() > MAX_PER_PEER {
            queue.pop_front();
        }
        self.save(&inner);
        Some(id)
    }

    /// 取走并清空该 peer 的全部待投递消息。
    pub fn take(&self, peer_id: &str) -> Vec<PendingMessage> {
        let mut inner = self.inner.lock();
        let messages = match inner.queues.remove(peer_id) {
            Some(q) => q.into_iter().collect(),
            None => Vec::new(),
        };
        if !messages.is_empty() {
            self.save(&inner);
        }
        messages
    }

    /// 只看不取。
    pub fn peek(&self, peer_id: &str) -> Vec<PendingMessage> {
        let inner = self.inner.lock();
        inner
            .queues
            .get(peer_id)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn pending_count(&self, peer_id: &str) -> usize {
        self.inner
            .lock()
            .queues
            .get(peer_id)
            .map(|q| q.len())
            .unwrap_or(0)
    }

    /// 所有 peer 的积压总数（给 /api/metrics 之类的观测用）。
    pub fn total_pending(&self) -> usize {
        self.inner.lock().queues.values().map(|q| q.len()).sum()
    }
}

// ── Actor ────────────────────────────────────────────────────────────────────

/// 订阅 `assistant.message`，把回复收进队列。
pub struct OutboxActor {
    outbox: Arc<ChatOutbox>,
}

impl OutboxActor {
    pub fn new(outbox: Arc<ChatOutbox>) -> Self {
        Self { outbox }
    }
}

impl Actor for OutboxActor {
    type Context = Context<Self>;

    fn started(&mut self, _ctx: &mut Self::Context) {
        log::info!("[Outbox] actor started");
    }
}

/// 从 `assistant.message` 的载荷里取 peer_id。
///
/// 优先用显式的 `peer_id`；没有就按 `source` + `chat_id` 拼——和
/// `message_router` 的通道约定保持一致。
fn peer_from_payload(data: &serde_json::Value) -> Option<String> {
    if let Some(p) = data
        .get("peer_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(p.to_string());
    }
    let source = data
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let chat_id = data.get("chat_id").and_then(|v| {
        v.as_str()
            .map(|s| s.to_string())
            .or_else(|| v.as_i64().map(|n| n.to_string()))
    });
    match (source, chat_id) {
        (Some(s), Some(c)) => Some(format!("{}:{}", s, c)),
        (None, Some(c)) => Some(c),
        _ => None,
    }
}

impl Handler<Event> for OutboxActor {
    type Result = ();

    fn handle(&mut self, event: Event, _ctx: &mut Self::Context) {
        // 图片下行：pipeline 在工具产出图片时发 `assistant.image`，
        // 手机没有自己的图片通道，只能从这里带过去。
        if event.topic == "assistant.image" {
            let Some(peer_id) = peer_from_payload(&event.data) else {
                return;
            };
            let Some(b64) = event
                .data
                .get("image_base64")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return;
            };
            let mime = event
                .data
                .get("mime_type")
                .and_then(|v| v.as_str())
                .unwrap_or("image/png");
            let text = event.data.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(id) = self.outbox.push_image(&peer_id, text, b64, mime) {
                log::info!(
                    "[Outbox] queued image #{} for {} ({} KB, 该 peer 待投递 {} 条)",
                    id,
                    peer_id,
                    b64.len() / 1024,
                    self.outbox.pending_count(&peer_id)
                );
            }
            return;
        }
        // 语音下行：主动开口时 Agent 可以直接用自己的声音说话（send_voice 工具）。
        if event.topic == "assistant.voice" {
            let Some(peer_id) = peer_from_payload(&event.data) else {
                return;
            };
            let Some(b64) = event
                .data
                .get("audio_base64")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return;
            };
            let mime = event
                .data
                .get("mime_type")
                .and_then(|v| v.as_str())
                .unwrap_or("audio/wav");
            let text = event.data.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let duration = event
                .data
                .get("duration_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .max(1) as u32;
            if let Some(id) = self.outbox.push_audio(&peer_id, text, b64, mime, duration) {
                log::info!(
                    "[Outbox] queued voice #{} for {} ({} KB, {}s, 该 peer 待投递 {} 条)",
                    id,
                    peer_id,
                    b64.len() / 1024,
                    duration,
                    self.outbox.pending_count(&peer_id)
                );
            }
            return;
        }
        if event.topic != "assistant.message" {
            return;
        }
        let Some(peer_id) = peer_from_payload(&event.data) else {
            return;
        };
        let Some(text) = event.data.get("text").and_then(|v| v.as_str()) else {
            return;
        };
        if let Some(id) = self.outbox.push(&peer_id, text) {
            log::info!(
                "[Outbox] queued #{} for {} ({} 字, 该 peer 待投递 {} 条)",
                id,
                peer_id,
                text.chars().count(),
                self.outbox.pending_count(&peer_id)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_and_take_roundtrip() {
        let ob = ChatOutbox::new();
        assert_eq!(ob.push("android:yueyue", "在干嘛"), Some(1));
        assert_eq!(ob.push("android:yueyue", "   "), None); // 空白不入队

        let taken = ob.take("android:yueyue");
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].text, "在干嘛");
        assert_eq!(ob.pending_count("android:yueyue"), 0);
    }

    #[test]
    fn take_is_destructive_but_peek_is_not() {
        let ob = ChatOutbox::new();
        ob.push("android:yueyue", "A");
        assert_eq!(ob.peek("android:yueyue").len(), 1);
        assert_eq!(ob.peek("android:yueyue").len(), 1);
        assert_eq!(ob.take("android:yueyue").len(), 1);
        assert!(ob.take("android:yueyue").is_empty());
    }

    #[test]
    fn peers_are_isolated() {
        let ob = ChatOutbox::new();
        ob.push("android:yueyue", "给手机的");
        ob.push("telegram:123", "给 TG 的");
        assert_eq!(ob.pending_count("android:yueyue"), 1);
        assert_eq!(ob.pending_count("telegram:123"), 1);

        let phone = ob.take("android:yueyue");
        assert_eq!(phone.len(), 1);
        assert_eq!(phone[0].text, "给手机的");
        // TG 的还在
        assert_eq!(ob.pending_count("telegram:123"), 1);
    }

    #[test]
    fn queue_drops_oldest_beyond_limit() {
        let ob = ChatOutbox::new();
        for i in 0..(MAX_PER_PEER + 5) {
            ob.push("android:yueyue", &format!("第 {} 条", i));
        }
        let taken = ob.take("android:yueyue");
        assert_eq!(taken.len(), MAX_PER_PEER);
        // 最旧 5 条被丢弃，队首是第 5 条
        assert_eq!(taken[0].text, "第 5 条");
    }

    #[test]
    fn outbox_survives_restart_with_pending_image() {
        let dir = std::env::temp_dir().join(format!("bn_outbox_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("outbox.json");

        let ob = ChatOutbox::with_persistence(&path);
        ob.push("android:yueyue", "喏，刚画的");
        ob.push_image("android:yueyue", "", "aGVsbG8=", "image/png");
        drop(ob);

        // 模拟进程重启：新实例从文件恢复。
        let restored = ChatOutbox::with_persistence(&path);
        assert_eq!(restored.pending_count("android:yueyue"), 2);
        let taken = restored.take("android:yueyue");
        assert_eq!(taken.len(), 2);
        assert_eq!(taken[1].image_base64.as_deref(), Some("aGVsbG8="));
        drop(restored);

        // 取走后落盘也应该是空的，重启不会再投一遍。
        let empty = ChatOutbox::with_persistence(&path);
        assert_eq!(empty.pending_count("android:yueyue"), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_audio_roundtrip_survives_restart() {
        let dir = std::env::temp_dir().join(format!("bn_outbox_audio_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("outbox.json");

        let ob = ChatOutbox::with_persistence(&path);
        assert_eq!(
            ob.push_audio("android:yueyue", "该吃药啦", "UklGRg==", "audio/wav", 3),
            Some(1)
        );
        drop(ob);

        let restored = ChatOutbox::with_persistence(&path);
        let taken = restored.take("android:yueyue");
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].text, "该吃药啦");
        assert_eq!(taken[0].audio_base64.as_deref(), Some("UklGRg=="));
        assert_eq!(taken[0].audio_mime.as_deref(), Some("audio/wav"));
        assert_eq!(taken[0].duration_secs, Some(3));
        assert!(taken[0].image_base64.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_from_payload_prefers_explicit_peer_id() {
        let v = serde_json::json!({"peer_id": "android:yueyue", "source": "telegram", "chat_id": 9});
        assert_eq!(peer_from_payload(&v).as_deref(), Some("android:yueyue"));
    }

    #[test]
    fn peer_from_payload_falls_back_to_source_and_chat_id() {
        let v = serde_json::json!({"source": "telegram", "chat_id": 7462018482i64});
        assert_eq!(
            peer_from_payload(&v).as_deref(),
            Some("telegram:7462018482")
        );
        let only_chat = serde_json::json!({"chat_id": "yueyue"});
        assert_eq!(peer_from_payload(&only_chat).as_deref(), Some("yueyue"));
        assert_eq!(peer_from_payload(&serde_json::json!({})), None);
    }
}
