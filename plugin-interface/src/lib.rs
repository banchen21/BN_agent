//! plugin-interface — shared contract between the main application and plugins.
//!
//! ## Architecture
//!
//! ```text
//! PluginManager (Actor) ──owns──▶ LoadedPlugin (Box<dyn Plugin>)
//!        │                              │
//!        └── holds Addr ──▶ EventBus (Actor) ◀── subscribe/publish
//!        │                     │                      │
//!        │             PipelineActor            plugin actors
//!        │           (LLM + tool loop)         (internal actors)
//!        │
//!        └── holds ToolRegistry ──▶ shared tool executors
//! ```
//!
//! Every plugin is a `cdylib` that exports two `extern "C"` symbols:
//! - `plugin_create() -> Box<dyn Plugin>`
//! - `plugin_destroy(plugin: Box<dyn Plugin>)`

pub use actix::prelude::*;
pub use log;
use serde::{Deserialize, Serialize};
pub use serde_json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub mod config;
pub use config::{ConfigField, ConfigFieldType, PluginConfigSchema, SECRET_MASK};
// 跨 cdylib 共享的锁统一使用 parking_lot::Mutex（panic 时不会中毒，避免级联崩溃）。
// re-export 给插件，保证 FFI 边界两侧的锁类型完全一致。
pub use parking_lot::{self, Mutex, RwLock};

// ── Event ────────────────────────────────────────────────────────────────────

/// The core message that flows through the entire system.
#[derive(Message, Clone, Serialize, Deserialize)]
#[rtype(result = "()")]
pub struct Event {
    /// Topic string — subscribers match on this (e.g. `"greeting"`, `"user.message"`).
    pub topic: String,
    /// Arbitrary JSON payload.
    pub data: serde_json::Value,
    /// Name of the plugin that published this event.
    pub source: String,
    /// Millisecond timestamp (filled by EventBus on dispatch).
    pub timestamp: u64,
}

impl Event {
    pub fn new(
        topic: impl Into<String>,
        data: serde_json::Value,
        source: impl Into<String>,
    ) -> Self {
        Self {
            topic: topic.into(),
            data,
            source: source.into(),
            timestamp: 0,
        }
    }
}

// ── EventBus messages ────────────────────────────────────────────────────────

#[derive(Message)]
#[rtype(result = "()")]
pub struct Subscribe {
    pub topic: String,
    pub recipient: Recipient<Event>,
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct Unsubscribe {
    pub topic: String,
    pub recipient: Recipient<Event>,
}

// ── EventBus actor ───────────────────────────────────────────────────────────

pub struct EventBus {
    subscribers: HashMap<String, Vec<Recipient<Event>>>,
}

// ── Streaming text helpers ──────────────────────────────────────────────────

const TEXT_STREAM_MAX_BUFFER_CHARS: usize = 160;
const TEXT_STREAM_MAX_TRACKED_REQUESTS: usize = 256;

/// Small reusable state machine for forwarding streamed LLM text to IM plugins.
/// It buffers tiny chunks until a sentence boundary (or a size cap), and remembers
/// which request IDs already produced visible streamed output so plugins can skip
/// the later full `assistant.message` for the same request.
#[derive(Debug, Default)]
pub struct TextStreamState {
    buffers: HashMap<String, String>,
    streamed_requests: HashSet<String>,
}

impl TextStreamState {
    pub fn push_chunk(&mut self, request_id: &str, content: &str) -> Vec<String> {
        if request_id.trim().is_empty() || content.is_empty() {
            return Vec::new();
        }
        let buffer = self.buffers.entry(request_id.to_string()).or_default();
        buffer.push_str(content);

        let mut ready = Vec::new();
        while let Some(cut) = find_text_stream_boundary(buffer) {
            let segment = buffer[..cut].trim().to_string();
            buffer.drain(..cut);
            if visible_stream_segment(&segment) {
                ready.push(segment);
            }
        }

        if buffer.chars().count() >= TEXT_STREAM_MAX_BUFFER_CHARS {
            let segment = buffer.trim().to_string();
            buffer.clear();
            if visible_stream_segment(&segment) {
                ready.push(segment);
            }
        }

        if !ready.is_empty() {
            self.mark_streamed(request_id);
        }
        ready
    }

    pub fn flush(&mut self, request_id: &str) -> Vec<String> {
        let Some(buffer) = self.buffers.remove(request_id) else {
            return Vec::new();
        };
        let segment = buffer.trim().to_string();
        if visible_stream_segment(&segment) {
            self.mark_streamed(request_id);
            vec![segment]
        } else {
            Vec::new()
        }
    }

    pub fn take_streamed_request(&mut self, request_id: &str) -> bool {
        if request_id.trim().is_empty() {
            return false;
        }
        self.streamed_requests.remove(request_id)
    }

    fn mark_streamed(&mut self, request_id: &str) {
        self.streamed_requests.insert(request_id.to_string());
        if self.streamed_requests.len() > TEXT_STREAM_MAX_TRACKED_REQUESTS {
            if let Some(oldest) = self.streamed_requests.iter().next().cloned() {
                self.streamed_requests.remove(&oldest);
            }
        }
    }
}

fn find_text_stream_boundary(input: &str) -> Option<usize> {
    input
        .char_indices()
        .find(|(_, ch)| matches!(ch, '\n' | '\r' | '。' | '！' | '？' | '!' | '?'))
        .map(|(idx, ch)| idx + ch.len_utf8())
}

fn visible_stream_segment(input: &str) -> bool {
    input
        .trim()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .count()
        > 1
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            subscribers: HashMap::new(),
        }
    }
}

impl Actor for EventBus {
    type Context = Context<Self>;
}

impl Handler<Event> for EventBus {
    type Result = ();

    fn handle(&mut self, mut event: Event, _ctx: &mut Self::Context) {
        event.timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        log::debug!(
            "[EventBus] dispatching topic='{}' from='{}'",
            event.topic,
            event.source
        );

        let dispatch = |topic: &str| {
            if let Some(recipients) = self.subscribers.get(topic) {
                for r in recipients {
                    // do_send 使用无界邮箱，避免高频事件丢消息
                    r.do_send(event.clone());
                }
            }
        };
        dispatch(&event.topic);
        if event.topic != "*" {
            dispatch("*");
        }
    }
}

impl Handler<Subscribe> for EventBus {
    type Result = ();
    fn handle(&mut self, msg: Subscribe, _: &mut Self::Context) {
        log::info!("[EventBus] +subscribe topic='{}'", msg.topic);
        self.subscribers
            .entry(msg.topic)
            .or_default()
            .push(msg.recipient);
    }
}

impl Handler<Unsubscribe> for EventBus {
    type Result = ();
    fn handle(&mut self, msg: Unsubscribe, _: &mut Self::Context) {
        if let Some(recipients) = self.subscribers.get_mut(&msg.topic) {
            recipients.retain(|r| r.connected());
        }
        log::info!("[EventBus] -unsubscribe topic='{}'", msg.topic);
    }
}

// ── Tool system ──────────────────────────────────────────────────────────────

/// A tool definition exposed to the LLM for function calling.
#[derive(Clone, Debug, Serialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's parameters.
    pub parameters: serde_json::Value,
    /// Internal tools are hidden from the LLM, only callable by other plugins.
    pub internal: bool,
}

/// Result of executing a tool.
#[derive(Clone, Debug)]
pub struct ToolResult {
    pub success: bool,
    pub content: String,
    pub error: Option<String>,
    /// Structured data for host-side chaining (not sent to LLM).
    pub metadata: Option<serde_json::Value>,
}

impl ToolResult {
    pub fn ok(content: &str) -> Self {
        Self {
            success: true,
            content: content.to_string(),
            error: None,
            metadata: None,
        }
    }
    pub fn ok_with_metadata(content: &str, metadata: serde_json::Value) -> Self {
        Self {
            success: true,
            content: content.to_string(),
            error: None,
            metadata: Some(metadata),
        }
    }
    pub fn err(msg: &str) -> Self {
        Self {
            success: false,
            content: String::new(),
            error: Some(msg.to_string()),
            metadata: None,
        }
    }
}

/// Trait implemented by every tool.
/// 工具执行上下文：显式随调用传进去，不依赖 thread-local。
///
/// 插件是以 `cdylib` 单独加载的，`plugin-interface` 在宿主和每个插件里各有一份
/// 静态副本 —— 宿主 thread-local 里绑的 peer，插件那份是看不见的（同一进程、
/// 不同模块实例）。所以「谁在问」必须走参数，跨 DLL 边界才靠得住。
#[derive(Clone, Debug, Default)]
pub struct ToolContext {
    /// 当前对话的 peer；空表示未知。
    pub peer_id: String,
}

impl ToolContext {
    pub fn new(peer_id: impl Into<String>) -> Self {
        Self {
            peer_id: peer_id.into(),
        }
    }

    pub fn peer(&self) -> Option<&str> {
        let p = self.peer_id.trim();
        if p.is_empty() {
            None
        } else {
            Some(p)
        }
    }
}

pub trait ToolExecutor: Send + Sync {
    fn def(&self) -> &ToolDef;
    fn execute(&self, args: &serde_json::Value) -> ToolResult;

    /// 带上下文的执行入口。默认实现忽略上下文，直接走 `execute`，
    /// 老插件不需要改动；需要知道「谁在问」的插件（记忆检索）覆盖它。
    fn execute_with_ctx(&self, args: &serde_json::Value, _ctx: &ToolContext) -> ToolResult {
        self.execute(args)
    }
}

/// Thread-safe registry of tools.
pub struct ToolRegistry {
    executors: HashMap<String, Arc<dyn ToolExecutor>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            executors: HashMap::new(),
        }
    }

    pub fn register(&mut self, executor: Arc<dyn ToolExecutor>) {
        let name = executor.def().name.clone();
        self.executors.insert(name, executor);
    }

    pub fn all_defs(&self) -> Vec<ToolDef> {
        self.executors.values().map(|e| e.def().clone()).collect()
    }

    pub fn execute(&self, name: &str, args: &serde_json::Value) -> Option<ToolResult> {
        self.executors.get(name).map(|e| e.execute(args))
    }

    /// Clone the Arc so the caller can execute without holding the lock.
    pub fn get_executor(&self, name: &str) -> Option<Arc<dyn ToolExecutor>> {
        self.executors.get(name).cloned()
    }

    pub fn unregister(&mut self, name: &str) {
        self.executors.remove(name);
    }
    pub fn clear(&mut self) {
        self.executors.clear();
    }
    pub fn is_empty(&self) -> bool {
        self.executors.is_empty()
    }
}

// ── Tool call context ────────────────────────────────────────────────────────

/// 工具执行期的对话上下文。
///
/// `ToolExecutor::execute(args)` 只拿得到参数，但很多工具需要知道「谁在问」——
/// 例如记忆检索必须限定在当前 peer 内，否则访客能翻主人的记忆。
/// 宿主在调用工具前用 [`with_peer`] 绑定 peer，工具内用 [`current_peer`] 读取；
/// 走 `spawn_blocking` 也无所谓，因为绑定发生在执行闭包内部。
pub mod tool_context {
    use std::cell::RefCell;

    thread_local! {
        static CURRENT_PEER: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    /// 在工具执行期间绑定当前对话的 peer（空串视为未知）。
    pub fn with_peer<R>(peer: &str, f: impl FnOnce() -> R) -> R {
        let previous = CURRENT_PEER.with(|cell| {
            cell.replace(if peer.trim().is_empty() {
                None
            } else {
                Some(peer.trim().to_string())
            })
        });
        let result = f();
        CURRENT_PEER.with(|cell| *cell.borrow_mut() = previous);
        result
    }

    /// 当前工具执行所属的 peer；未绑定时为 `None`。
    pub fn current_peer() -> Option<String> {
        CURRENT_PEER.with(|cell| cell.borrow().clone())
    }
}

// ── LLM types ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
        }
    }
}

/// Simple LLM request (used by plugins directly).
#[derive(Message)]
#[rtype(result = "Result<LlmResponse, String>")]
pub struct LlmRequest {
    pub messages: Vec<ChatMessage>,
    pub model: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
}

/// Append a single record to the chat history database.
/// Plugins use this to persist messages (e.g. proactive plugin messages)
/// so they appear in the LLM context on subsequent requests.
#[derive(Message)]
#[rtype(result = "()")]
pub struct AppendChatRecord {
    pub role: String,
    pub content: String,
    /// Peer identity, format: "{source}:{platform_unique_id}".
    /// None means legacy/global scope.
    pub peer_id: Option<String>,
}

/// Fetch recent chat history records from the database.
/// Used by plugins (e.g. proactive-plugin) to restore context on startup.
#[derive(Message)]
#[rtype(result = "Vec<ChatHistoryRecord>")]
pub struct FetchChatHistory {
    /// Maximum number of records to fetch (most recent first, returned oldest-first).
    pub limit: usize,
    /// Optional peer scope. None means legacy/global scope.
    pub peer_id: Option<String>,
}

/// 追加一条「带图」的聊天记录（图片单独一列，不进 message_json）。
///
/// 图片只写文件名，读的时候再拼成 `/api/chat/image/<name>`：
/// 客户端重进会话会用服务端历史回填，没有这条记录的话图片气泡会退化成
/// 一句「（对方给你发来一张图片）」，或者干脆整条消失。
#[derive(Message)]
#[rtype(result = "()")]
pub struct AppendChatImage {
    pub role: String,
    pub content: String,
    pub peer_id: Option<String>,
    /// 服务端图片缓存里的文件名（不含路径）。
    pub image: String,
}

/// A single chat history record returned from the database.
#[derive(Debug, Clone, Serialize)]
pub struct ChatHistoryRecord {
    pub role: String,
    pub content: String,
    pub peer_id: Option<String>,
    /// 这条记录附带的图片地址（`/api/chat/image/<file>`）。
    ///
    /// 聊天里发过的图不能只活在客户端内存里：手机重进会话时会用服务端历史整体
    /// 覆盖本地消息，没有这个字段的话图片气泡会退化成一句「（对方给你发来一张图片）」。
    /// 老记录 / 纯文字消息为 None，序列化时省略，不影响既有调用方。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    /// 这条记录附带的文件下载地址（`/api/chat/file/<file>`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_url: Option<String>,
    /// 原始文件名（气泡上显示）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// 文件字节数。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
    /// MIME 类型（打开文件时决定用哪个系统应用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_mime: Option<String>,
}

/// 追加一条「带文件」的聊天记录。
///
/// 文件本体落在服务端 `data/chat_files/`，库里只存文件名与元信息，
/// 读的时候拼成 `/api/chat/file/<stored>`：手机重进会话时才能还原成文件气泡，
/// 而不是一句「用户发了个文件」。
#[derive(Message)]
#[rtype(result = "()")]
pub struct AppendChatFile {
    pub role: String,
    pub content: String,
    pub peer_id: Option<String>,
    /// 原始文件名（显示用）。
    pub file_name: String,
    pub file_size: i64,
    pub file_mime: String,
    /// 服务端缓存目录里的文件名（不含路径）。
    pub stored: String,
    /// 是否对手机端隐藏（默认可见）。
    pub hidden: bool,
}

/// Unified chat store message — combines read and write operations
/// so plugins only need a single `Recipient<ChatStoreMsg>`.
#[derive(Message)]
#[rtype(result = "ChatStoreResponse")]
pub enum ChatStoreMsg {
    /// Append a message to the chat history.
    Append {
        role: String,
        content: String,
        peer_id: Option<String>,
        /// `true` = 只进 LLM 上下文，不在客户端聊天历史里显示（例如通话转写）。
        ///
        /// 隐藏行仍会被 `FetchRecent` 取到并喂给模型，但 `/api/chat/history`
        /// 只返回 `visible = 1` 的行，手机端不会把它当聊天消息渲染。
        hidden: bool,
    },
    /// Fetch recent N records (oldest-first).
    FetchRecent {
        limit: usize,
        peer_id: Option<String>,
    },
}

/// Response from ChatStoreMsg.
#[derive(Debug, MessageResponse)]
pub enum ChatStoreResponse {
    AppendOk,
    FetchRecent(Vec<ChatHistoryRecord>),
}

/// Full-featured chat request sent by PipelineActor.
#[derive(Message, Clone)]
#[rtype(result = "Result<LlmResponse, String>")]
pub struct ChatRequest {
    pub message: String,
    /// Peer identity, format: "{source}:{platform_unique_id}".
    pub peer_id: String,
    pub tools: Vec<serde_json::Value>,
    /// OpenAI-compatible `tool_choice`. `None` = "auto" when tools exist.
    /// Some Android intents (看照片 / 换装 / 改图) must actually run a tool,
    /// so the host pins the required function instead of relying on the model.
    pub tool_choice: Option<serde_json::Value>,
    pub skip_store: bool,
    /// Plugin passive contexts (snapshots) injected into messages.
    pub contexts: Vec<String>,
    /// Index into the jailbreak prompt list, None = no injection.
    pub jailbreak_index: Option<usize>,
    /// Base64-encoded image to include as multimodal input.
    pub image_base64: Option<String>,
    /// Base64-encoded video to include as multimodal input.
    pub video_base64: Option<String>,
    /// MIME type for the video (e.g. video/mp4).
    pub video_mime: Option<String>,
    /// Base64-encoded file data (generic documents).
    pub file_base64: Option<String>,
    /// Original file name.
    pub file_name: Option<String>,
    /// If true, stream the response via EventBus chunks (topic `llm.chunk`).
    pub stream: bool,
    /// Unique request ID for cancellation tracking.
    /// Generated by PipelineActor before sending.
    pub request_id: String,
    /// Message source channel (e.g. "telegram", "feishu", "web").
    /// Passed to LLM so it knows where the user is chatting from.
    pub source: String,
    /// Display name of the user.
    pub user_name: String,
    /// Max tokens for the response (None = use default from config).
    pub max_tokens: Option<u32>,
    /// Original user message for history storage (instead of the request `message`).
    /// Used by follow-up calls so the stored user_msg matches the real user input.
    pub original_user_msg: Option<String>,
    /// Tool calls returned by the assistant in the previous round (used to reconstruct
    /// assistant message for the follow-up per DeepSeek API spec).
    pub assistant_tool_calls: Vec<ToolCall>,
    /// Tool execution results, one per tool call, in the same order.
    /// Used to build `role: "tool"` messages with proper tool_call_id.
    pub tool_results: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LlmResponse {
    pub content: String,
    pub model: String,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// DeepSeek 上下文硬盘缓存命中 tokens 数。
    #[serde(default)]
    pub prompt_cache_hit_tokens: u32,
    /// DeepSeek 上下文硬盘缓存未命中 tokens 数。
    #[serde(default)]
    pub prompt_cache_miss_tokens: u32,
    /// Tool calls extracted from the LLM response.
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

// ── PluginError ──────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum PluginError {
    LoadError(String),
    InitError(String),
    NotFound(String),
    AlreadyLoaded(String),
    VersionMismatch(String),
    Io(std::io::Error),
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LoadError(s) => write!(f, "load failed: {}", s),
            Self::InitError(s) => write!(f, "init failed: {}", s),
            Self::NotFound(s) => write!(f, "not found: {}", s),
            Self::AlreadyLoaded(s) => write!(f, "already loaded: {}", s),
            Self::VersionMismatch(s) => write!(f, "version mismatch: {}", s),
            Self::Io(e) => write!(f, "IO error: {}", e),
        }
    }
}

impl std::error::Error for PluginError {}

impl From<std::io::Error> for PluginError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

// ── Plugin trait ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    /// Minimum host version required.
    pub min_host_version: String,
}

/// Plugin HTTP API handler trait.
pub trait PluginApi: Send + Sync {
    /// Handle an HTTP request. Returns `(status_code, body)` or `None`.
    fn handle_api(&self, method: &str, path: &str, body: Option<&str>) -> Option<(u16, String)> {
        let _ = (method, path, body);
        None
    }
}

/// LLM backend provided by a plugin.
/// Contains optional recipients for different message types.
#[derive(Clone)]
pub struct LlmBackend {
    /// Handles simple stateless LLM requests.
    pub llm: Recipient<LlmRequest>,
    /// Handles full chat requests with history, tools, and context.
    pub chat: Recipient<ChatRequest>,
}

impl LlmBackend {
    pub fn new(llm: Recipient<LlmRequest>, chat: Recipient<ChatRequest>) -> Self {
        Self { llm, chat }
    }
}

/// Centralized logger for plugins. Sends log events via EventBus
/// so the host can output them with proper timestamps and formatting.
/// This avoids the cdylib issue where `log::info!` is silently swallowed.
#[derive(Clone)]
pub struct PluginLogger {
    event_bus: Addr<EventBus>,
    plugin_name: String,
}

impl PluginLogger {
    pub fn new(event_bus: Addr<EventBus>, plugin_name: String) -> Self {
        Self {
            event_bus,
            plugin_name,
        }
    }

    pub fn info(&self, msg: impl std::fmt::Display) {
        self.emit("info", &msg.to_string());
    }

    pub fn warn(&self, msg: impl std::fmt::Display) {
        self.emit("warn", &msg.to_string());
    }

    pub fn error(&self, msg: impl std::fmt::Display) {
        self.emit("error", &msg.to_string());
    }

    fn emit(&self, level: &str, message: &str) {
        self.event_bus.do_send(Event::new(
            "plugin.log",
            serde_json::json!({
                "level": level,
                "plugin": self.plugin_name,
                "message": message,
            }),
            &self.plugin_name,
        ));
    }
}

/// Context handed to a plugin when `start()` is called.
pub struct PluginContext {
    pub event_bus: Addr<EventBus>,
    pub plugin_name: String,
    pub llm: Option<Recipient<LlmRequest>>,
    /// Tool registry shared across all plugins and the host.
    pub tool_registry: Option<Arc<Mutex<ToolRegistry>>>,
    /// Centralized logger — use this instead of `eprintln!` or `log::info!`.
    pub logger: PluginLogger,
    /// Chat history store — unified read/write access (Append + FetchRecent).
    pub chat_store: Option<Recipient<ChatStoreMsg>>,
    /// 已合并默认值的插件配置（来自 `data/plugin_configs/<plugin>.json`）。
    /// 无 schema 的插件拿到的是原样透传的已存储对象（可能为空）。
    pub config: serde_json::Value,
}

impl PluginContext {
    /// 构造一个用于单元测试的最小 `PluginContext`：内部启动一个 `EventBus`，
    /// 提供空的 `ToolRegistry`，`llm` 与 `chat_store` 为 `None`。
    ///
    /// 必须在 actix System 上下文中调用（如 `#[actix_rt::test]`），因为会启动 `EventBus` actor。
    pub fn for_test(plugin_name: &str) -> Self {
        let event_bus = EventBus::new().start();
        Self {
            event_bus: event_bus.clone(),
            plugin_name: plugin_name.to_string(),
            llm: None,
            tool_registry: Some(Arc::new(Mutex::new(ToolRegistry::new()))),
            logger: PluginLogger::new(event_bus, plugin_name.to_string()),
            chat_store: None,
            config: serde_json::json!({}),
        }
    }
}

/// The **object-safe** trait every plugin must implement.
///
/// # Lifecycle
///
/// 1. `PluginManager` loads the `.so` / `.dll`, calls `plugin_create()` →
///    gets a `Box<dyn Plugin>`.
/// 2. `info()` is called to obtain metadata.
/// 3. `start(ctx)` is called — the plugin creates its internal actix actors,
///    subscribes to events, and registers tools.
/// 4. At runtime, `on_event()` is called for every broadcast event, and
///    `snapshot()` is polled before each LLM request.
/// 5. `stop()` is called → plugin stops all its actors, then the `Box` is
///    dropped and the library is unloaded.
pub trait Plugin: Send {
    /// Return static metadata.
    fn info(&self) -> PluginInfo;

    /// Called once after loading.
    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>>;

    /// If this plugin provides an LLM backend (e.g. Claude CLI),
    /// return the backend recipients.
    /// Only one plugin should provide this at a time.
    fn llm_backend(&self) -> Option<LlmBackend> {
        None
    }

    /// Called before the plugin is unloaded.
    fn stop(&mut self);

    /// Receive a broadcast event. Return `true` to continue propagation,
    /// `false` to intercept (no further plugins receive this event).
    fn on_event(&self, _event: &Event) -> bool {
        true
    }

    /// Passive context injected into LLM messages before each request.
    /// Format: `【plugin_name】details`. Not persisted to chat history.
    fn snapshot(&self) -> Option<String> {
        None
    }

    /// Peer-scoped passive context. Plugins that do not need peer scoping can
    /// rely on the default fallback to `snapshot()`.
    fn snapshot_for_peer(&self, peer_id: &str) -> Option<String> {
        let _ = peer_id;
        self.snapshot()
    }

    /// Query-aware peer snapshot — used for retrieval-style memory plugins.
    ///
    /// `query` is the user's current message (possibly truncated), so a plugin
    /// can recall only what is relevant instead of dumping everything.
    /// Default implementation ignores the query and falls back to
    /// [`Plugin::snapshot_for_peer`], so existing plugins need no change.
    fn snapshot_for_query(&self, peer_id: &str, query: &str) -> Option<String> {
        let _ = query;
        self.snapshot_for_peer(peer_id)
    }

    /// Return an HTTP API handler, if this plugin exposes endpoints.
    fn api_handler(&self) -> Option<&dyn PluginApi> {
        None
    }

    /// 声明插件配置 schema（`None` 表示不可通过 WebUI 配置）。
    ///
    /// 宿主在 `start()` 之前读取 `data/plugin_configs/<plugin-name>.json`，
    /// 按 schema 补齐默认值后通过 [`PluginContext::config`] 注入。
    /// 保存配置后宿主会自动重载插件，因此 `start()` 中重新读取即可生效。
    fn config_schema(&self) -> Option<PluginConfigSchema> {
        None
    }
}

// ── FFI helpers ──────────────────────────────────────────────────────────────

#[allow(improper_ctypes_definitions)]
pub type PluginCreateFn = unsafe extern "C" fn() -> Box<dyn Plugin>;

#[allow(improper_ctypes_definitions)]
pub type PluginDestroyFn = unsafe extern "C" fn(plugin: Box<dyn Plugin>);

// ── PluginManager messages ───────────────────────────────────────────────────

#[derive(Message)]
#[rtype(result = "Result<PluginInfo, String>")]
pub struct LoadPlugin {
    pub path: String,
}

#[derive(Message)]
#[rtype(result = "Result<(), String>")]
pub struct UnloadPlugin {
    pub name: String,
}

#[derive(Message)]
#[rtype(result = "Result<PluginInfo, String>")]
pub struct ReloadPlugin {
    pub name: String,
}

#[derive(Message)]
#[rtype(result = "Vec<PluginInfo>")]
pub struct ListPlugins;

/// Scan a directory and load all `.dll` / `.so` / `.dylib` files.
#[derive(Message)]
#[rtype(result = "Result<usize, String>")]
pub struct ScanAndLoad {
    pub plugin_dir: String,
    pub host_context: PluginContext,
}

/// Broadcast an event to all loaded plugins (calls `on_event` on each).
#[derive(Message)]
#[rtype(result = "()")]
pub struct BroadcastEvent(pub Event);

/// Refresh passive context snapshots from all plugins.
#[derive(Message)]
#[rtype(result = "()")]
pub struct RefreshSnapshots;

/// Refresh passive context snapshots for a specific peer.
#[derive(Message)]
#[rtype(result = "()")]
pub struct RefreshSnapshotsForPeer {
    pub peer_id: String,
}

/// Refresh peer-scoped snapshots **with the current user query**, enabling
/// retrieval-based plugins (e.g. memory-sea) to recall relevant history only.
#[derive(Message)]
#[rtype(result = "()")]
pub struct RefreshSnapshotsForQuery {
    pub peer_id: String,
    pub query: String,
}

/// Proxy an HTTP request to a plugin's API handler.
#[derive(Message)]
#[rtype(result = "Option<(u16, String)>")]
pub struct ApiRequest {
    pub plugin: String,
    pub method: String,
    pub path: String,
    pub body: Option<String>,
}

/// Stop all loaded plugins.
#[derive(Message)]
#[rtype(result = "()")]
pub struct StopAll;

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyTool {
        def: ToolDef,
        reply: String,
    }

    impl ToolExecutor for DummyTool {
        fn def(&self) -> &ToolDef {
            &self.def
        }
        fn execute(&self, _args: &serde_json::Value) -> ToolResult {
            ToolResult::ok(&self.reply)
        }
    }

    fn make_tool(name: &str, internal: bool) -> Arc<dyn ToolExecutor> {
        Arc::new(DummyTool {
            def: ToolDef {
                name: name.into(),
                description: "test tool".into(),
                parameters: serde_json::json!({ "type": "object" }),
                internal,
            },
            reply: format!("reply-{name}"),
        })
    }

    #[test]
    fn new_registry_is_empty() {
        let reg = ToolRegistry::new();
        assert!(reg.is_empty());
        assert!(reg.all_defs().is_empty());
    }

    #[test]
    fn register_then_execute() {
        let mut reg = ToolRegistry::new();
        reg.register(make_tool("echo", false));
        assert!(!reg.is_empty());

        let res = reg
            .execute("echo", &serde_json::json!({}))
            .expect("tool exists");
        assert!(res.success);
        assert_eq!(res.content, "reply-echo");
    }

    #[test]
    fn execute_unknown_tool_returns_none() {
        let reg = ToolRegistry::new();
        assert!(reg.execute("nope", &serde_json::json!({})).is_none());
    }

    #[test]
    fn register_same_name_overwrites() {
        let mut reg = ToolRegistry::new();
        reg.register(make_tool("dup", false));
        reg.register(make_tool("dup", false));
        assert_eq!(reg.all_defs().len(), 1);
    }

    #[test]
    fn all_defs_includes_internal_and_preserves_flag() {
        let mut reg = ToolRegistry::new();
        reg.register(make_tool("public", false));
        reg.register(make_tool("hidden", true));
        let defs = reg.all_defs();
        assert_eq!(defs.len(), 2);
        let hidden = defs.iter().find(|d| d.name == "hidden").unwrap();
        assert!(hidden.internal);
    }

    #[test]
    fn get_executor_clones_arc() {
        let mut reg = ToolRegistry::new();
        reg.register(make_tool("echo", false));
        let exec = reg.get_executor("echo").expect("exists");
        let res = exec.execute(&serde_json::json!({}));
        assert_eq!(res.content, "reply-echo");
        assert!(reg.get_executor("missing").is_none());
    }

    #[test]
    fn unregister_removes_tool() {
        let mut reg = ToolRegistry::new();
        reg.register(make_tool("a", false));
        reg.register(make_tool("b", false));
        reg.unregister("a");
        assert!(reg.execute("a", &serde_json::json!({})).is_none());
        assert_eq!(reg.all_defs().len(), 1);
    }

    #[test]
    fn clear_empties_registry() {
        let mut reg = ToolRegistry::new();
        reg.register(make_tool("a", false));
        reg.register(make_tool("b", false));
        reg.clear();
        assert!(reg.is_empty());
    }

    #[test]
    fn tool_result_constructors() {
        let ok = ToolResult::ok("hi");
        assert!(ok.success);
        assert_eq!(ok.content, "hi");
        assert!(ok.error.is_none());

        let err = ToolResult::err("bad");
        assert!(!err.success);
        assert_eq!(err.error.as_deref(), Some("bad"));

        let meta = ToolResult::ok_with_metadata("c", serde_json::json!({ "k": "v" }));
        assert!(meta.success);
        assert_eq!(meta.metadata.unwrap()["k"], "v");
    }

    #[test]
    fn text_stream_buffers_until_sentence_boundary() {
        let mut state = TextStreamState::default();
        assert!(state.push_chunk("req", "你好").is_empty());
        assert_eq!(state.push_chunk("req", "呀！"), vec!["你好呀！"]);
        assert!(state.take_streamed_request("req"));
    }

    #[test]
    fn text_stream_flushes_remainder() {
        let mut state = TextStreamState::default();
        assert!(state.push_chunk("req", "未结束的一句").is_empty());
        assert_eq!(state.flush("req"), vec!["未结束的一句"]);
        assert!(state.take_streamed_request("req"));
        assert!(state.flush("req").is_empty());
    }

    #[test]
    fn text_stream_ignores_tiny_fragments() {
        let mut state = TextStreamState::default();
        assert!(state.push_chunk("req", "！").is_empty());
        assert!(!state.take_streamed_request("req"));
    }

    struct ToolRegPlugin;
    impl Plugin for ToolRegPlugin {
        fn info(&self) -> PluginInfo {
            PluginInfo {
                name: "tool-reg-plugin".into(),
                version: "0.1.0".into(),
                description: "registers a dummy tool".into(),
                author: "test".into(),
                min_host_version: "0.1.0".into(),
            }
        }
        fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
            if let Some(ref reg) = ctx.tool_registry {
                reg.lock().register(make_tool("dummy", false));
            }
            Ok(())
        }
        fn stop(&mut self) {}
    }

    #[actix_rt::test]
    async fn plugin_context_for_test_supports_tool_registration() {
        let ctx = PluginContext::for_test("tool-reg-plugin");
        let reg = ctx.tool_registry.clone().unwrap();
        let mut plugin = ToolRegPlugin;
        plugin.start(ctx).expect("start");
        let res = reg.lock().execute("dummy", &serde_json::json!({}));
        assert!(res.is_some());
        assert_eq!(res.unwrap().content, "reply-dummy");
    }
}
