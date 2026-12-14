//! main-app — entry point for the actix-actor plugin system.
//!
//! ## Endpoints
//!
//! | Method | Path                         | Description                      |
//! |--------|------------------------------|----------------------------------|
//! | GET    | `/api/health`                | Health check                     |
//! | GET    | `/api/plugins`               | List loaded plugins              |
//! | POST   | `/api/plugins/load`          | Load a plugin from a path        |
//! | POST   | `/api/plugins/unload/{name}` | Unload a plugin by name          |
//! | POST   | `/api/plugins/reload/{name}` | Reload a plugin by name          |
//! | POST   | `/api/plugins/scan`          | Scan dir and auto-load plugins   |
//! | POST   | `/api/events`                | Publish an event to the bus      |
//! | GET    | `/api/agents`                | Agent list (with real presence)  |
//! | GET    | `/api/agents/presence`       | Lightweight online status        |
//! | POST   | `/api/llm/chat`              | Simple LLM chat                  |
//! | POST   | `/api/chat`                  | Full chat with tools + history   |
//! | GET    | `/api/chat/history`          | Per-peer chat history            |
//! | GET    | `/api/chat/sessions`         | List per-peer chat sessions      |
//! | POST   | `/api/chat/sessions/refresh` | Refresh one session summary      |
//! | GET    | `/api/tools`                 | List registered tools            |
//! | POST   | `/api/tools/call`            | Call a tool directly             |
//! | POST   | `/api/agent-loop/start`      | Start a goal-driven agent loop   |
//! | GET    | `/api/agent-loop/list`       | List agent loops                 |
//! | GET    | `/api/agent-loop/status/{id}` | Get one agent loop status       |
//! | POST   | `/api/agent-loop/stop/{id}`  | Stop a running agent loop        |
//! | POST   | `/api/agent-loop/pause/{id}` | Pause a running agent loop       |
//! | POST   | `/api/agent-loop/resume/{id}`| Resume a paused agent loop       |
//! | GET    | `/api/metrics`               | Prometheus-format metrics        |
//! | GET    | `/api/metrics/json`          | JSON-format metrics              |
//! | GET    | `/api/token-usage`           | Global token usage summary       |
//! | GET    | `/api/token-usage/budget`    | Token budget status              |
//! | POST   | `/api/cancel`                | Cancel in-flight request         |
//! | GET    | `/api/retry/state`           | Circuit breaker state            |
//! | GET    | `/api/plugin-config`         | List plugin config schemas       |
//! | GET    | `/api/plugin-config/{name}`  | Read one plugin config (masked)  |
//! | PUT    | `/api/plugin-config/{name}`  | Save config + reload plugin      |
//! | POST   | `/api/plugin-config/{name}/reload` | Reload plugin with config  |
//! | GET    | `/ui/config`                 | Static config WebUI (no auth)    |
//! | ANY    | `/api/plugin/{name}/{path:.*}` | Proxy to plugin API handler    |
//! | POST   | `/api/shutdown`              | Graceful shutdown                |

mod agent_loop_actor;
mod call_api;
mod cancellation_actor;
mod chat_outbox;
mod chat_store;
mod claude_backend;
mod file_attach;
mod image_prep;
mod llm_actor;

mod message_router;
mod metrics_actor;
mod pipeline;
mod plugin_config;
mod plugin_manager;
mod plugin_tools;
mod rate_limit_actor;
mod reply_segments;
mod retry_actor;
mod token_usage_actor;
mod tool_exec;
mod voice_api;
mod voice_stream;

use actix::prelude::*;
use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::error::ErrorUnauthorized;
use actix_web::middleware::Next;
use actix_web::{web, HttpRequest, HttpResponse, HttpServer, Responder};
use agent_loop_actor::{
    AgentLoopActor, GetAgentLoop, ListAgentLoops, PauseAgentLoop, ResumeAgentLoop, StartAgentLoop,
    StopAgentLoop,
};
use cancellation_actor::CancellationActor;
use chat_store::{
    ChatStoreActor, ClearAll, ClearPeer, FetchRecentUserImages, ListChatSessions,
    RefreshChatSession,
};
use llm_actor::{LlmActor, LlmConfig};

use message_router::MessageRouter;
use metrics_actor::MetricsActor;
use parking_lot::Mutex;
use plugin_interface::*;
use plugin_manager::{
    GetPluginConfigSchema, ListPluginConfigSchemas, PluginManager, ReloadPluginVerified,
};
use plugin_config::SaveError;
use rate_limit_actor::RateLimitActor;
use retry_actor::RetryActor;
use serde::Deserialize;
use std::sync::Arc;
use token_usage_actor::TokenUsageActor;

// ── App state ────────────────────────────────────────────────────────────────

struct AppState {
    started_at: std::time::Instant,
    plugin_manager: Addr<PluginManager>,
    event_bus: Addr<EventBus>,
    llm: Option<Recipient<LlmRequest>>,
    tool_registry: Arc<Mutex<ToolRegistry>>,
    snapshots: Arc<Mutex<Vec<String>>>,
    metrics_addr: Option<Addr<MetricsActor>>,
    token_usage_addr: Option<Addr<TokenUsageActor>>,
    retry_addr: Option<Addr<RetryActor>>,
    /// 通话专用通道：独立的 LlmActor + RetryActor，电话回复不排在文字聊天/工具循环后面。
    voice_retry_addr: Option<Addr<RetryActor>>,
    cancellation_addr: Option<Addr<CancellationActor>>,
    chat_store_addr: Option<Addr<ChatStoreActor>>,
    chat_store: Option<Recipient<ChatStoreMsg>>,
    agent_loop_addr: Option<Addr<AgentLoopActor>>,
    /// 待投递队列：手机端没有推送通道，主动消息靠它轮询取走。
    outbox: Arc<chat_outbox::ChatOutbox>,
    /// Agent 在线状态（真实链路信号，`/api/agents` 与 `/api/agents/presence` 都读它）。
    presence: Arc<AgentPresence>,
    /// 每个 peer 最近一张用户图（base64, mime, 收到时间）。
    /// 手机常把「图片」和「穿这个」拆成两个请求发；换装/改图工具执行时补上这张图，
    /// 不依赖插件缓存是否收到（AstrBot 的 user_image 缓存语义，有效期 15 分钟）。
    recent_user_images: Arc<Mutex<std::collections::HashMap<String, (String, String, std::time::Instant)>>>,
}
// ── API key auth ─────────────────────────────────────────────────────

/// 校验请求提供的鉴权值是否匹配期望 API key。`expected` 为空表示不鉴权（放行）。
/// 支持 `Bearer <key>` 与裸 key 两种形式。
fn check_api_key(provided: Option<&str>, expected: &str) -> bool {
    if expected.is_empty() {
        return true;
    }
    let Some(provided) = provided else {
        return false;
    };
    let token = provided.strip_prefix("Bearer ").unwrap_or(provided).trim();
    token == expected
}

/// 免鉴权路径：健康检查（探活）与静态配置/通话页（页面本身不含任何 secret，
/// 页面内的 API 调用仍需携带 API_KEY）。
const AUTH_EXEMPT_PATHS: [&str; 4] = ["/api/health", "/api/call/health", "/ui/config", "/config"];
fn is_auth_exempt_path(path: &str) -> bool {
    AUTH_EXEMPT_PATHS.contains(&path)
        || path == "/call"
        || path == "/call/"
        || path.starts_with("/call/assets/")
        // 聊天图片/文件名是不可猜的 UUID，直接给 Coil / 下载器加载；带不上自定义头。
        || path.starts_with("/api/chat/image/")
        || path.starts_with("/api/chat/file/")
}

/// Android 客户端只做纯聊天界面，执行不了工具；但这些工具的效果全在服务端，
/// 客户端不需要参与，可以放心下发给模型。
///
/// - `call_user`：服务端建房 + 签 token，手机下次轮询 `/api/call/incoming` 就响铃。
/// - `memory_search` / `memory_timeline` / `memory_threads`：纯读记忆海，无副作用。手机端没有本地
///   历史窗口以外的兜底，不给它这几个工具的话，「问旧事」就只能靠被动召回，
///   一段话说法不同就召不回来。
/// - `proactive_schedule_once`：人设要求「聊完安排一次主动开口」，而定时器完全跑在
///   proactive-plugin 里，手机什么都不用做。不给它的话，模型会在手机上试图安排、
///   拿到空正文，用户只看到一个空气泡。
const ANDROID_SERVER_SIDE_TOOLS: [&str; 31] = [
    "call_user",
    "memory_search",
    "memory_timeline",
    "memory_threads",
    "proactive_schedule_once",
    // 她的独立相册：翻清单 → 亲眼看原图 → 挑一张发；新画的图可收进相册或一次性发走。
    "album_browse",
    "album_view",
    "album_save",
    "send_photo",
    "send_generated",
    // 异步生图：工具立刻返回任务号，画完由图本身触发一轮「自检」，模型看完再决定归属。
    // 用 Qwen 工作流（本机 ComfyUI 有 qwen gguf/clip/vae）；SD1.5 的
    // `generate_image` 缺 checkpoint，暂时不下发给安卓端，留给 TG/Web。
    // 生成与编辑是两条并列路径，缺一条就会出现「只会画新的、改不了旧图」：
    // generate 靠 scene 自动挂定妆/房间参考，edit 处理用户发来的图与二次修改。
    "comfyui_generate_image",
    "comfyui_edit_image",
    // Agent 设备（问题六）：手机端不可能自己执行这些，必须由服务端用 adb 打给模拟器。
    "device_status",
    "device_screenshot",
    "device_tap",
    "device_swipe",
    "device_input_text",
    "device_key",
    "device_open_app",
    "device_list_apps",
    "device_shell",
    // 通用工作区工具：文件/网页/任务清单/受控命令全部在服务端执行。
    "read_file",
    "write_file",
    "edit_file",
    "list_files",
    "grep",
    "web_fetch",
    "web_search",
    "todo_write",
    "todo_read",
    "run_command",
];

/// 可选 API key 鉴权中间件。未设 `API_KEY` 时放行；免鉴权路径直接放行。
async fn api_key_middleware(
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, actix_web::Error> {
    let expected = std::env::var("API_KEY").unwrap_or_default();
    let cors_preflight = req.method() == actix_web::http::Method::OPTIONS
        && req.path().starts_with("/api/call/");
    if expected.is_empty() || is_auth_exempt_path(req.path()) || cors_preflight {
        return next.call(req).await;
    }
    let provided = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.headers().get("X-API-Key").and_then(|v| v.to_str().ok()));
    if check_api_key(provided, &expected) {
        next.call(req).await
    } else {
        Err(ErrorUnauthorized("missing or invalid API key"))
    }
}
// ── Health ───────────────────────────────────────────────────────────────────

/// 构建健康检查响应体（纯函数，便于测试）。
fn build_health_json(
    version: &str,
    uptime_secs: u64,
    plugins_loaded: usize,
    agent_loops_total: usize,
) -> serde_json::Value {
    serde_json::json!({
        "status": "ok",
        "version": version,
        "uptime_secs": uptime_secs,
        "plugins_loaded": plugins_loaded,
        "agent_loops_total": agent_loops_total,
    })
}

async fn health(state: web::Data<AppState>) -> impl Responder {
    let uptime_secs = state.started_at.elapsed().as_secs();
    let plugins_loaded = state
        .plugin_manager
        .send(ListPlugins)
        .await
        .map(|p| p.len())
        .unwrap_or(0);
    let agent_loops_total = match &state.agent_loop_addr {
        Some(addr) => addr
            .send(ListAgentLoops)
            .await
            .map(|v| v.len())
            .unwrap_or(0),
        None => 0,
    };
    let mut body = build_health_json(
        env!("CARGO_PKG_VERSION"),
        uptime_secs,
        plugins_loaded,
        agent_loops_total,
    );
    // 主动消息积压数：一直涨说明手机那头没在轮询 /api/chat/pending。
    body["outbox_pending"] = serde_json::json!(state.outbox.total_pending());
    HttpResponse::Ok().json(body)
}

// ── Agents ───────────────────────────────────────────────────────────────────

/// 连续失败多少次判定为「离线」。
///
/// 单次失败可能只是网络抖一下，立刻变灰会让绿点闪；连续 3 轮都失败，
/// 基本可以确定模型链路已经不通了 —— 这时客户端提前把点变灰，
/// 用户就不会在明知发不出去的时候还一直按发送。
const PRESENCE_FAILURE_LIMIT: usize = 3;

/// Agent 在线状态的运行时信号（真实链路推导，不是写死的 true）。
///
/// 三个来源：
/// - `model_ready`（调用方传入：LlmActor 是否装配成功）→ 模型通道在不在；
/// - `consecutive_failures` / `last_error` → 最近对话是否真的在失败；
/// - `inflight` → 此刻是否正在生成回复（busy）。
#[derive(Default)]
struct AgentPresence {
    /// 最近一次成功回复的毫秒时间戳（0 = 本次进程还没成功过）。
    last_ok_ms: std::sync::atomic::AtomicI64,
    /// 最近一次失败的毫秒时间戳。
    last_error_ms: std::sync::atomic::AtomicI64,
    /// 连续失败次数（成功一次即清零）。
    consecutive_failures: std::sync::atomic::AtomicUsize,
    /// 正在处理的轮数。
    inflight: std::sync::atomic::AtomicUsize,
    /// 最近一次失败原因（截断，给客户端展示）。
    last_error: Mutex<String>,
}

/// 某一时刻的在线快照（`status` 已是客户端可直接展示的枚举）。
struct PresenceSnapshot {
    online: bool,
    busy: bool,
    status: &'static str,
    last_seen_secs: Option<u64>,
    detail: String,
}

impl AgentPresence {
    fn new() -> Self {
        Self::default()
    }

    /// 一轮对话开始：busy 期间客户端可以显示「正在回复」。
    fn begin_turn(&self) {
        self.inflight
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// 一轮对话成功：清零失败计数，记下在线时间。
    fn finish_ok(&self) {
        self.dec_inflight();
        self.consecutive_failures
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.last_ok_ms
            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
        self.last_error.lock().clear();
    }

    /// 一轮对话失败：累计失败次数，记下原因。
    fn finish_err(&self, detail: &str) {
        self.dec_inflight();
        self.consecutive_failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.last_error_ms
            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
        let mut slot = self.last_error.lock();
        *slot = truncate_chars(detail, 120);
    }

    fn dec_inflight(&self) {
        let _ = self.inflight.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |v| Some(v.saturating_sub(1)),
        );
    }

    fn snapshot(&self, model_ready: bool) -> PresenceSnapshot {
        let failures = self
            .consecutive_failures
            .load(std::sync::atomic::Ordering::Relaxed);
        let inflight = self.inflight.load(std::sync::atomic::Ordering::Relaxed);
        let online = model_ready && failures < PRESENCE_FAILURE_LIMIT;
        let last_ok = self.last_ok_ms.load(std::sync::atomic::Ordering::Relaxed);
        let last_seen_secs = if last_ok > 0 {
            Some(((now_ms() - last_ok).max(0) / 1000) as u64)
        } else {
            None
        };
        let detail = if !model_ready {
            "模型通道未就绪".to_string()
        } else if failures >= PRESENCE_FAILURE_LIMIT {
            let err = self.last_error.lock().clone();
            if err.is_empty() {
                "最近请求连续失败".to_string()
            } else {
                format!("最近请求失败：{err}")
            }
        } else {
            String::new()
        };
        let status = if !online {
            "offline"
        } else if inflight > 0 {
            "busy"
        } else {
            "online"
        };
        PresenceSnapshot {
            online,
            busy: online && inflight > 0,
            status,
            last_seen_secs,
            detail,
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 按**字符**截断（`detail` 里可能有中文，按字节切会 panic）。
fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// 可对话的 Agent 列表（Android 通讯录 / 会话列表的真实数据源）。
///
/// 目前只有本地 LiveKit 通话 Agent「悦悦」；后续多 Agent/多人时在这里扩展。
/// `online` 由 [AgentPresence] 实时推导：模型通道就绪且最近没有连续失败才算在线。
async fn list_agents(state: web::Data<AppState>) -> impl Responder {
    let presence = state.presence.snapshot(state.llm.is_some());
    HttpResponse::Ok().json(serde_json::json!({
        "agents": [{
            "id": "yueyue",
            "name": "齐悦",
            "handle": "yueyue",
            "role": "AI Agent · 语音 / 视频",
            "sign": "叫我悦悦就行。",
            "avatar": "agent_yueyue",
            "online": presence.online,
            "status": presence.status,
            "busy": presence.busy,
            "last_seen_secs": presence.last_seen_secs,
            "detail": presence.detail,
            "kind": "agent",
            // 「在线」的判定口径，客户端设置页可直接展示，省得猜。
            "presence_basis": "model_ready && consecutive_failures < 3"
        }]
    }))
}

/// `GET /api/agents/presence` —— 只回在线状态，Android 前台每 10s 轮询一次。
///
/// 与会话列表（`/api/agents`）分开：轮询只要几字节，不用每 10s 重传资料字段。
async fn agents_presence(state: web::Data<AppState>) -> impl Responder {
    let presence = state.presence.snapshot(state.llm.is_some());
    HttpResponse::Ok().json(serde_json::json!({
        "agents": [{
            "id": "yueyue",
            "online": presence.online,
            "status": presence.status,
            "busy": presence.busy,
            "last_seen_secs": presence.last_seen_secs,
            "detail": presence.detail,
        }]
    }))
}

// ── Plugin handlers ──────────────────────────────────────────────────────────

async fn list_plugins(state: web::Data<AppState>) -> impl Responder {
    match state.plugin_manager.send(ListPlugins).await {
        Ok(plugins) => HttpResponse::Ok().json(plugins),
        Err(e) => HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("{}", e)
        })),
    }
}

#[derive(Deserialize)]
struct LoadRequest {
    path: String,
}

async fn load_plugin(state: web::Data<AppState>, body: web::Json<LoadRequest>) -> impl Responder {
    match state
        .plugin_manager
        .send(LoadPlugin {
            path: body.path.clone(),
        })
        .await
    {
        Ok(Ok(info)) => HttpResponse::Ok().json(info),
        Ok(Err(e)) => HttpResponse::BadRequest().json(serde_json::json!({ "error": e })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

async fn unload_plugin(state: web::Data<AppState>, path: web::Path<String>) -> impl Responder {
    let name = path.into_inner();
    match state
        .plugin_manager
        .send(UnloadPlugin { name: name.clone() })
        .await
    {
        Ok(Ok(())) => {
            HttpResponse::Ok().json(serde_json::json!({ "status": "unloaded", "name": name }))
        }
        Ok(Err(e)) => HttpResponse::NotFound().json(serde_json::json!({ "error": e })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

async fn reload_plugin(state: web::Data<AppState>, path: web::Path<String>) -> impl Responder {
    let name = path.into_inner();
    match state
        .plugin_manager
        .send(ReloadPlugin { name: name.clone() })
        .await
    {
        Ok(Ok(info)) => HttpResponse::Ok().json(info),
        Ok(Err(e)) => HttpResponse::NotFound().json(serde_json::json!({ "error": e })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

#[derive(Deserialize)]
struct ScanRequest {
    plugin_dir: String,
}

async fn scan_plugins(state: web::Data<AppState>, body: web::Json<ScanRequest>) -> impl Responder {
    let ctx = PluginContext {
        event_bus: state.event_bus.clone(),
        plugin_name: "host".into(),
        llm: state.llm.clone(),
        tool_registry: Some(state.tool_registry.clone()),
        logger: PluginLogger::new(state.event_bus.clone(), "host".into()),
        chat_store: state.chat_store.clone(),
        config: serde_json::json!({}),
    };
    match state
        .plugin_manager
        .send(ScanAndLoad {
            plugin_dir: body.plugin_dir.clone(),
            host_context: ctx,
        })
        .await
    {
        Ok(Ok(n)) => HttpResponse::Ok().json(serde_json::json!({ "loaded": n })),
        Ok(Err(e)) => HttpResponse::BadRequest().json(serde_json::json!({ "error": e })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

// ── Plugin config ────────────────────────────────────────────────────────────

/// 静态配置管理页（无前端构建，单文件 HTML）。
const CONFIG_UI_HTML: &str = include_str!("../static/config.html");

async fn config_ui() -> impl Responder {
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(CONFIG_UI_HTML)
}

async fn list_plugin_configs(state: web::Data<AppState>) -> impl Responder {
    match state.plugin_manager.send(ListPluginConfigSchemas).await {
        Ok(entries) => {
            let dir = plugin_interface::config::config_dir();
            HttpResponse::Ok().json(plugin_config::list_response(&entries, &dir))
        }
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

async fn get_plugin_config(state: web::Data<AppState>, path: web::Path<String>) -> impl Responder {
    let name = path.into_inner();
    match state
        .plugin_manager
        .send(GetPluginConfigSchema { name: name.clone() })
        .await
    {
        Ok(Some(entry)) => {
            let dir = plugin_interface::config::config_dir();
            match plugin_config::detail_response(&entry, &dir) {
                Ok(body) => HttpResponse::Ok().json(body),
                Err(e) => HttpResponse::BadRequest().json(serde_json::json!({ "error": e })),
            }
        }
        Ok(None) => HttpResponse::NotFound()
            .json(serde_json::json!({ "error": format!("plugin '{}' is not loaded", name) })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

#[derive(Deserialize)]
struct UpdatePluginConfigPayload {
    values: serde_json::Map<String, serde_json::Value>,
}

/// 保存配置 → 触发插件 reload。
///
/// reload 失败时把配置文件回滚到保存前内容，并用旧配置再次尝试加载；
/// 响应明确告知 `config_rolled_back` / `plugin_restored`，不会静默留下半加载状态。
async fn put_plugin_config(
    state: web::Data<AppState>,
    path: web::Path<String>,
    body: web::Json<UpdatePluginConfigPayload>,
) -> impl Responder {
    let name = path.into_inner();

    let entry = match state
        .plugin_manager
        .send(GetPluginConfigSchema { name: name.clone() })
        .await
    {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            return HttpResponse::NotFound()
                .json(serde_json::json!({ "error": format!("plugin '{}' is not loaded", name) }))
        }
        Err(e) => {
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({ "error": format!("{}", e) }))
        }
    };

    let dir = plugin_interface::config::config_dir();
    let prepared = match plugin_config::prepare_save(&entry, &dir, &body.values) {
        Ok(prepared) => prepared,
        Err(SaveError::BadRequest(error)) => {
            return HttpResponse::BadRequest().json(serde_json::json!({ "error": error }))
        }
        Err(SaveError::Validation(details)) => return HttpResponse::BadRequest().json(
            serde_json::json!({ "error": "validation failed", "details": details }),
        ),
        Err(SaveError::Io(error)) => {
            return HttpResponse::InternalServerError().json(serde_json::json!({ "error": error }))
        }
    };

    // 使用带校验的 reload：插件必须真正运行且其工具仍注册，否则视为失败。
    let reload_result = state
        .plugin_manager
        .send(ReloadPluginVerified { name: name.clone() })
        .await;

    match reload_result {
        Ok(Ok(info)) => HttpResponse::Ok().json(serde_json::json!({
            "status": "saved",
            "reloaded": true,
            "verified": true,
            "plugin": info,
            "values": prepared.masked,
            "path": prepared.path.to_string_lossy(),
        })),
        Ok(Err(reload_error)) => {
            log::warn!(
                "[plugin-config] reload failed for '{}', rolling back config: {} (restore attempt: {:?})",
                name,
                reload_error.error,
                reload_error.restore_attempt_error
            );
            let rolled_back = match plugin_config::rollback_save(&prepared) {
                Ok(()) => true,
                Err(e) => {
                    log::error!(
                        "[plugin-config] rollback failed for '{}': {}",
                        name,
                        e
                    );
                    false
                }
            };
            log::warn!(
                "[plugin-config] config rollback for '{}' done (rolled_back={}), retrying reload",
                name,
                rolled_back
            );
            // 用回滚后的旧配置再尝试加载一次（同样要求工具校验通过）。
            let plugin_restored = matches!(
                state
                    .plugin_manager
                    .send(ReloadPluginVerified { name: name.clone() })
                    .await,
                Ok(Ok(_))
            );
            log::warn!(
                "[plugin-config] retry reload for '{}' => restored={}",
                name,
                plugin_restored
            );
            HttpResponse::InternalServerError().json(serde_json::json!({
                "status": "reload_failed",
                "reloaded": false,
                "config_rolled_back": rolled_back,
                "plugin_restored": plugin_restored,
                "plugin_unloaded_before_retry": reload_error.plugin_unloaded,
                "error": reload_error.error,
                "restore_attempt_error": reload_error.restore_attempt_error,
                "note": "reload 失败：配置文件已回滚到保存前内容，并按旧配置尝试重新加载",
            }))
        }
        Err(e) => {
            let rolled_back = plugin_config::rollback_save(&prepared).is_ok();
            HttpResponse::InternalServerError().json(serde_json::json!({
                "status": "reload_failed",
                "reloaded": false,
                "config_rolled_back": rolled_back,
                "plugin_restored": false,
                "error": format!("{}", e),
            }))
        }
    }
}

/// 手动重载插件（应用已落盘的配置，带工具校验）。
async fn reload_plugin_config(
    state: web::Data<AppState>,
    path: web::Path<String>,
) -> impl Responder {
    let name = path.into_inner();
    match state
        .plugin_manager
        .send(ReloadPluginVerified { name: name.clone() })
        .await
    {
        Ok(Ok(info)) => HttpResponse::Ok()
            .json(serde_json::json!({ "status": "reloaded", "plugin": info })),
        Ok(Err(e)) => {
            let status = if e.error.contains("is not loaded") {
                actix_web::http::StatusCode::NOT_FOUND
            } else {
                actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
            };
            HttpResponse::build(status).json(serde_json::json!({
                "error": e.error,
                "restore_attempt_error": e.restore_attempt_error,
                "plugin_unloaded": e.plugin_unloaded,
            }))
        }
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

// ── Event handler ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct PublishRequest {
    topic: String,
    data: serde_json::Value,
}

async fn publish_event(
    state: web::Data<AppState>,
    body: web::Json<PublishRequest>,
) -> impl Responder {
    let event = Event::new(&body.topic, body.data.clone(), "http-api");
    match state.event_bus.send(event).await {
        Ok(()) => HttpResponse::Ok()
            .json(serde_json::json!({ "status": "published", "topic": body.topic })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

// ── Simple LLM ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct LlmChatRequest {
    messages: Vec<ChatMessage>,
    model: Option<String>,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
}

async fn llm_chat(state: web::Data<AppState>, body: web::Json<LlmChatRequest>) -> impl Responder {
    let llm = match &state.llm {
        Some(llm) => llm.clone(),
        None => {
            return HttpResponse::ServiceUnavailable()
                .json(serde_json::json!({ "error": "LLM not configured" }))
        }
    };
    match llm
        .send(LlmRequest {
            messages: body.messages.clone(),
            model: body.model.clone(),
            temperature: body.temperature,
            max_tokens: body.max_tokens,
        })
        .await
    {
        Ok(Ok(resp)) => HttpResponse::Ok().json(resp),
        Ok(Err(e)) => HttpResponse::BadGateway().json(serde_json::json!({ "error": e })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

// ── Full Chat (with tools + history) ─────────────────────────────────────────

#[derive(Deserialize)]
struct ChatPayload {
    message: String,
    /// 多会话标识（如 `android:<device_id>`）；省略时回退 `web:default`。
    peer_id: Option<String>,
    /// 用户显示名，透传给 LLM。
    user_name: Option<String>,
    /// 消息来源渠道（如 `android`、`web`）。
    source: Option<String>,
    /// 客户端明确要求这一轮用语音回复（返回 audio_base64）。
    #[serde(default)]
    voice: Option<bool>,
    /// 客户端随消息附带的图片（base64，可带 data: 前缀）。
    #[serde(default)]
    image_base64: Option<String>,
    #[serde(default)]
    image_mime: Option<String>,
    /// 随消息附带的文件（base64，可带 `data:<mime>;base64,` 前缀）。
    /// 服务端解出正文交给模型，并落一份到 `data/chat_files` 供历史回填下载。
    #[serde(default)]
    file_base64: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
}

/// 归一化多会话 peer_id：trim → 仅保留 `[A-Za-z0-9_.:-]` → 最多 128 字符；
/// 结果为空时回退 `web:default`（兼容旧版单会话请求）。
pub(crate) fn normalize_peer_id(raw: &str) -> String {
    let filtered: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        .take(128)
        .collect();
    if filtered.is_empty() {
        "web:default".to_string()
    } else {
        filtered
    }
}

/// 内核对一次聊天请求：刷新 peer 快照、按来源裁剪工具/上下文，走重试链路。
/// 供 `/api/chat` 与 `/api/chat/voice` 共用。
pub(crate) async fn run_chat(
    state: &AppState,
    message: &str,
    peer_id: String,
    user_name: String,
    source: String,
) -> Result<LlmResponse, (u16, String)> {
    run_chat_ex(
        state, message, peer_id, user_name, source, false, None, None, None, None,
    )
    .await
}

/// 同 [`run_chat`]；`force_voice` 为客户端显式要求语音回复。
///
/// 外面包一层心跳：HTTP / 手机这条通道不经过 pipeline，也不发 `user.message`
/// 事件，`proactive-plugin` 因此永远看不到「有人说过话」，主动开口一次都不会触发。
/// 这里在进入和返回各补一发 `chat.activity`（独立 topic，pipeline 不订阅，不会回环）。
pub(crate) async fn run_chat_ex(
    state: &AppState,
    message: &str,
    peer_id: String,
    user_name: String,
    source: String,
    force_voice: bool,
    image_base64: Option<String>,
    image_mime: Option<String>,
    file_base64: Option<String>,
    file_name: Option<String>,
) -> Result<LlmResponse, (u16, String)> {
    publish_chat_activity(&state.event_bus, &peer_id, &source, "user");
    let peer_for_activity = peer_id.clone();
    let source_for_activity = source.clone();
    // 在线状态取「真实结果」：这一轮成功 / 失败都要记，绿点才不会一直是假的。
    state.presence.begin_turn();
    let result = run_chat_inner(
        state,
        message,
        peer_id,
        user_name,
        source,
        force_voice,
        image_base64,
        image_mime,
        file_base64,
        file_name,
    )
    .await;
    match &result {
        Ok(_) => state.presence.finish_ok(),
        Err((_, message)) => state.presence.finish_err(message),
    }
    // 助手说完也要记一次：idle 从「最后一句话」开始算，否则模型答得慢时
    // 计时器会在回复途中就到点，主动消息插在对话中间。
    publish_chat_activity(
        &state.event_bus,
        &peer_for_activity,
        &source_for_activity,
        "assistant",
    );
    result
}

/// 发一条 `chat.activity` 心跳，只用来给 proactive-plugin 计时空闲。
///
/// 收 `&Addr<EventBus>` 而不是 `&AppState`：通话流式通道在 detached task 里也要发，
/// 那里拿不到整个 state。
pub(crate) fn publish_chat_activity(
    event_bus: &Addr<EventBus>,
    peer_id: &str,
    source: &str,
    role: &str,
) {
    let chat_id = peer_id
        .split_once(':')
        .map(|(_, c)| c.to_string())
        .unwrap_or_else(|| peer_id.to_string());
    event_bus.do_send(Event::new(
        "chat.activity",
        serde_json::json!({
            "peer_id": peer_id,
            "source": source,
            "chat_id": chat_id,
            "role": role,
        }),
        "main-app",
    ));
}

/// 把用户这一轮发的图广播给插件（生图插件用它实现 `image_indices` 和
/// 「最近一张图」编辑）。走独立 topic：`user.message` 会让 pipeline /
/// MessageRouter 把同一条消息再处理一遍，造成重复回复。
fn publish_user_image(
    event_bus: &Addr<EventBus>,
    peer_id: &str,
    source: &str,
    image_base64: &str,
    mime_type: &str,
    image_path: Option<&str>,
) {
    event_bus.do_send(Event::new(
        "user.image",
        serde_json::json!({
            "peer_id": peer_id,
            "source": source,
            "image_base64": image_base64,
            "mime_type": mime_type,
            "image_path": image_path,
        }),
        "main-app",
    ));
}

/// 图片文件名 → 服务端缓存里的绝对路径。只接受已落盘的安全 basename，
/// 防止把历史脏值拼到缓存目录之外。
fn resolve_chat_image_path(name: &str) -> Option<std::path::PathBuf> {
    let base = crate::chat_store::image_basename_for_context(name)?;
    let dir = chat_images_dir();
    let dir = if dir.is_absolute() {
        dir
    } else {
        std::env::current_dir().ok()?.join(dir)
    };
    let path = dir.join(base);
    path.is_file().then_some(path)
}

/// 会话里最近的用户图片（最新一张在前）。
///
/// `current_file` 是刚落盘、可能还没被 ChatStoreActor 写完的当前轮图片；
/// 把它排在最前，再按 SQLite 记录补齐，避免同一轮里查库查不到刚插入的行。
/// 返回值里的 `path` 是服务端缓存目录的绝对路径，生图插件可直接读取。
#[derive(Debug, Clone)]
struct CachedUserImage {
    pub path: std::path::PathBuf,
    pub created_at: String,
}

fn cached_user_images_prompt(images: &[CachedUserImage]) -> String {
    if images.is_empty() {
        return String::new();
    }
    let mut listed = String::from(
        "[会话图片缓存] 这个会话最近收到的用户图片已缓存在服务端，按时间从新到旧：\n",
    );
    for (index, image) in images.iter().enumerate() {
        listed.push_str(&format!(
            "{}. `{}`（收到于 {}）\n",
            index + 1,
            image.path.display(),
            image.created_at
        ));
    }
    listed.push_str(
        "用户说「穿这个/这件/这张」但本轮没附图时，把对应缓存路径传给 \
         comfyui_generate_image（scene=outfit，image_paths=[路径]）。\
         默认用第 1 张，明确说「上一张/之前那张」时用第 2 张或对应时间的图；\
         不要凭记忆猜衣服款式，也不要说自己忘了用户发过的图；这些路径是内部引用，\
         不要在回复里念出来。\n",
    );
    listed
}

async fn load_cached_user_images(
    state: &AppState,
    peer_id: &str,
    current_file: Option<&str>,
) -> Vec<CachedUserImage> {
    const IMAGE_CONTEXT_LIMIT: usize = 4;
    let mut files: Vec<(String, String)> = Vec::new();
    if let Some(name) = current_file.filter(|s| !s.trim().is_empty()) {
        files.push((name.to_string(), "本轮".to_string()));
    }
    if let Some(store) = &state.chat_store_addr {
        if let Ok(records) = store
            .send(FetchRecentUserImages {
                peer_id: peer_id.to_string(),
                limit: IMAGE_CONTEXT_LIMIT,
            })
            .await
        {
            for record in records {
                if !files.iter().any(|(name, _)| name == &record.file_name) {
                    files.push((record.file_name, record.created_at));
                }
            }
        }
    }
    files
        .into_iter()
        .take(IMAGE_CONTEXT_LIMIT)
        .filter_map(|(file_name, created_at)| {
            let Some(path) = resolve_chat_image_path(&file_name) else {
                log::warn!("[chat] 会话图片记录存在但缓存文件缺失：{}", file_name);
                return None;
            };
            Some(CachedUserImage {
                path,
                created_at,
            })
        })
        .collect()
}

/// [`run_chat_ex`] 的主体（不含心跳）。
async fn run_chat_inner(
    state: &AppState,
    message: &str,
    peer_id: String,
    user_name: String,
    source: String,
    force_voice: bool,
    image_base64: Option<String>,
    image_mime: Option<String>,
    file_base64: Option<String>,
    file_name: Option<String>,
) -> Result<LlmResponse, (u16, String)> {
    // 空串等同「没有附件」。有的客户端在没图时会发 `image_base64: ""`，
    // 若不挡住，整轮会被当带图请求：先打不支持图像的 IMAGE_MODEL（必失败），
    // 回落又注入「用户发送了一张图片」，她就一直说「你发的啥图，我看不清」。
    let image_base64 = image_base64.filter(|s| !s.trim().is_empty());
    // 大图先压小再发给视觉模型：手机原图 5~8MB（base64 后 7MB+）会让上游算 60s 以上，
    // 手机端 `/api/chat` 60s 就超时了，表现就是「发了图，她一个字都没回」。
    let (image_base64, image_mime) = match image_base64 {
        Some(b64) => match image_prep::downscale_if_large(&b64, image_mime.as_deref()) {
            Some(prep) => {
                log::info!("[chat] 原图过大，已压缩：{}", prep.note);
                (Some(prep.base64), Some(prep.mime))
            }
            None => (Some(b64), image_mime),
        },
        None => (None, image_mime),
    };
    // 用户发的图先落一份到服务端缓存，再把同一个文件名/路径交给插件和聊天库：
    // 文件是重启后仍有效的参考图句柄，内存里的 base64 只做 15 分钟热缓存。
    // 让生图插件缓存这张图：安卓/HTTP 通道不走 `user.message`，
    // 插件收不到就会让 `image_indices` / `comfyui_edit_image` 永远报
    // 「最近只收到 0 张图片」，用户发的衣服参考图也就用不上。
    let mut current_image_file: Option<String> = None;
    if let Some(b64) = image_base64.as_deref() {
        let mime = image_mime
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "image/jpeg".to_string());
        let saved_name = save_chat_image_async(b64.to_string(), mime.clone()).await;
        let saved_path = saved_name
            .as_ref()
            .and_then(|name| resolve_chat_image_path(name))
            .map(|path| path.display().to_string());
        current_image_file = saved_name.clone();
        if let Some(path) = saved_path.as_deref() {
            log::info!("[chat] 用户图片已缓存：{}", path);
        } else {
            log::warn!("[chat] 用户图片落盘失败，本轮只能用内存/直传参考图");
        }
        publish_user_image(
            &state.event_bus,
            &peer_id,
            &source,
            b64,
            &mime,
            saved_path.as_deref(),
        );
        // 换装/改图常发生在下一条文字消息里；按 peer 留一份 15 分钟的兜底。
        // 顺手清掉过期条目，避免长期运行后按会话无限堆积 base64。
        let mut cache = state.recent_user_images.lock();
        cache.retain(|_, (_, _, at)| {
            at.elapsed() <= std::time::Duration::from_secs(15 * 60)
        });
        cache.insert(
            peer_id.clone(),
            (b64.to_string(), mime, std::time::Instant::now()),
        );
    }
    // 聊天库只存文件名：手机换机 / 清数据后，重进会话靠
    // `/api/chat/history` 里的 image_url 把图片气泡还原。
    // 发给模型的占位文本「（对方给你发来一张图片）」保持原样，由客户端过滤。
    if let Some(name) = current_image_file.as_ref() {
        if let Some(store) = &state.chat_store_addr {
            store.do_send(plugin_interface::AppendChatImage {
                role: "user".to_string(),
                content: String::new(),
                peer_id: Some(peer_id.clone()),
                image: name.clone(),
            });
        }
    }

    // ── 文件附件 ────────────────────────────────────────────────────────
    // 空串等同「没有附件」（客户端早期版本会发 ""）。解码、大小校验在服务端做，
    // 落盘 + 历史记录都是尽力而为：失败只影响换机后的回填，不阻断本轮对话。
    let file_b64 = file_base64.filter(|s| !s.trim().is_empty());
    let file_name = file_name
        .map(|n| crate::file_attach::sanitize_name(&n))
        .filter(|n| !n.is_empty());
    // (原始 base64, 规范化后的文件名)：只有解码成功且没超上限才交给 LLM。
    let mut file_for_llm: Option<(String, String)> = None;
    if let Some(b64) = file_b64.as_ref() {
        let hint = file_name.clone().unwrap_or_else(|| "attachment".to_string());
        match crate::file_attach::decode(b64, Some(&hint)) {
            Some(decoded) if decoded.size() <= crate::file_attach::MAX_FILE_BYTES => {
                let bytes = decoded.bytes.clone();
                let ext = crate::file_attach::ext_of(&decoded.name);
                let display_name = decoded.name.clone();
                let mime = decoded.mime.clone();
                let size = decoded.size() as i64;
                if let Some(stored) = save_chat_file_async(bytes, ext).await {
                    if let Some(store) = &state.chat_store_addr {
                        store.do_send(plugin_interface::AppendChatFile {
                            role: "user".to_string(),
                            // 空正文 + file_stored 让手机端只渲染文件气泡，
                            // 模型上下文里另有 llm_actor 存的占位文本。
                            content: String::new(),
                            peer_id: Some(peer_id.clone()),
                            file_name: display_name.clone(),
                            file_size: size,
                            file_mime: mime,
                            stored,
                            hidden: false,
                        });
                    }
                }
                log::info!(
                    "[chat] 文件附件已接收：{}（{}，{}）",
                    display_name,
                    crate::file_attach::human_size(decoded.size()),
                    decoded.mime
                );
                file_for_llm = Some((b64.clone(), display_name));
            }
            Some(decoded) => log::warn!(
                "[chat] 文件超过 {} 字节上限，本轮忽略：{}（{} 字节）",
                crate::file_attach::MAX_FILE_BYTES,
                decoded.name,
                decoded.size()
            ),
            None => log::warn!("[chat] 文件 base64 解码失败，本轮按纯文本处理"),
        }
    }
    let retry_addr = state
        .retry_addr
        .clone()
        .ok_or((503u16, "LLM not configured".to_string()))?;

    // Refresh peer-scoped snapshots（带 query，供记忆海按相关度召回）。
    let _ = state
        .plugin_manager
        .send(RefreshSnapshotsForQuery {
            peer_id: peer_id.clone(),
            query: message.chars().take(400).collect(),
        })
        .await;
    let is_android = source == "android";
    // 聊天里「图片」和「穿这个」经常是两个请求；最近一张图在 15 分钟内仍可当参考。
    const RECENT_USER_IMAGE_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
    let recent_user_image = if is_android {
        state
            .recent_user_images
            .lock()
            .get(&peer_id)
            .filter(|(_, _, at)| at.elapsed() <= RECENT_USER_IMAGE_TTL)
            .map(|(b64, _, _)| b64.clone())
    } else {
        None
    };
    // 缓存里的图片按会话从 SQLite 反查：进程重启后 15 分钟内存缓存虽然没了，
    // 但 `data/chat_images/` 里的文件还在，重进会话 / 下一条换装请求仍能找到参考图。
    // 这里查到的路径同时也注入 prompt，模型下一轮说「穿那张」时能明确指向同一文件。
    let cached_user_images =
        load_cached_user_images(state, &peer_id, current_image_file.as_deref()).await;
    let has_user_image = image_base64.is_some()
        || recent_user_image.is_some()
        || !cached_user_images.is_empty();
    let latest_cached_user_image = cached_user_images.first().cloned();
    let latest_cached_user_path = latest_cached_user_image
        .as_ref()
        .map(|image| image.path.display().to_string());
    // 本轮上传成功落盘时，缓存第一条就是这张新图；落盘失败时不能拿上一张
    // 旧衣服图去顶替，宁可让下面的生图工具用本轮 base64 兜底。
    let current_image_path = current_image_file
        .as_ref()
        .and_then(|name| resolve_chat_image_path(name))
        .map(|path| path.display().to_string());
    let current_image_not_cached = image_base64.is_some() && current_image_path.is_none();
    let prompt_cached_images: &[CachedUserImage] = if current_image_not_cached {
        &[]
    } else {
        &cached_user_images
    };
    // Android 能不能在这轮打电话：取决于 call_user 工具是否注册（通话插件是否加载）。
    let can_call = is_android && {
        let reg = state.tool_registry.lock();
        reg.all_defs()
            .iter()
            .any(|d| !d.internal && d.name == "call_user")
    };
    // 生图同样完全在服务端完成，客户端只负责收图；模型不调工具就只会「嘴上换装」。
    let can_generate = is_android && {
        let reg = state.tool_registry.lock();
        reg.all_defs()
            .iter()
            .any(|d| !d.internal && d.name == "comfyui_generate_image")
    };
    // 旧照请求才放开相册；其它情况（看照片/换装/自拍）把相册工具藏起来，
    // 免得模型又拿一张旧图糊弄。AstrBot 那套流程里相册只服务于「以前的照片」。
    let album_request = wants_old_photo(message);
    // 只发来一张图、没有任何文字：先看图、问一句想干嘛，不要擅自开始换装/生图。
    // 否则模型会把「发了一张衣服图」当成「照这个画」自己开一单，GPU 白跑。
    let image_only = message.trim().is_empty() && image_base64.is_some();
    let intent_tool = if is_android {
        forced_image_tool(message, has_user_image)
    } else {
        None
    };
    let mut contexts: Vec<String> = state.snapshots.lock().clone();
    // 客户端不执行工具；但「要语音」这类请求要把语音消息发回去。
    if is_android {
        let want_voice = force_voice
            || (image_base64.is_none()
                && android_wants_voice(state, &peer_id, message).await);
        // 打电话和生图例外：两者都在服务端完成，手机只要收铃/收图。
        let call_line = if can_call {
            "想给他打电话就直接调用 call_user 工具（他真的会接到电话），\
             不要只在文字里说「那我打给你」却不拨，也不要发一段语音冒充电话。"
        } else {
            "这次没有可用的通话能力，别提打电话的事。"
        };
        let image_line = if can_generate {
            let cached_line = cached_user_images_prompt(prompt_cached_images);
            "对方说「看照片」「看看你」「发自拍」「想看你现在的样子」时，默认现画一张新的\
             （scene=selfie；头像/半身用 portrait），不要翻相册发旧图。\
             写自拍 prompt 时不要出现手机：不要写「举着手机」「手机前置镜头」「对镜自拍」，\
             画面里不出现手机；手自然放着、撑床或放在身上即可。\
             只有对方明确提到相册/以前/上次/旧照片，才用 album_browse + send_photo。\
             对方让你换装、试衣，或发来衣服图说「穿这个/穿这套」时，必须立刻调用\
             comfyui_generate_image：scene=outfit，use_user_image=true（或 image_indices=[1]）\
             把对方刚发的那张图当参考，衣服按图里那套画。\
             对方要改他发来的那张图本身（换背景/去掉东西/合成），用 comfyui_edit_image，\
             image_indices=[1]。\
             对方说「没拍好」「重拍」「这张不行」时，必须立刻重新调用 comfyui_generate_image \
             画一张新的（按上一张的服装/场景/姿势调整），不要只在文字里答应重拍。\
             对方追问「图呢」「画好了吗」「还没画好吗」时，也不是让你解释，\
             而是立刻重新调用 comfyui_generate_image 把图补出来；上一张画失败了更要直接重画。\
             不要只在文字里说「我穿上了」「你等着」「在画了」「画好了」——那等于没做。\
             图是异步画的：先回一句短的，画完会先给你自己看；你确认画面没问题，\
             再用 send_generated 发给他，不满意就重画。\
             只有生图成功消息里给出的 job_id 才能用；没有 job_id 时不要猜、不要拿旧任务号发图。"
                .to_string()
                + &cached_line
        } else {
            String::new()
        };
        if want_voice {
            contexts.push(format!(
                "【聊天客户端·语音回复】用户想要听到你的声音，这次回复会被合成语音消息发给他。\
                 请只输出要念出来的话：口语、短句，不要表情符号、旁白、动作描写；\
                 正文里不要贴工具调用语法或标签（真正要用工具时走标准 tool call）。{call_line}{image_line}"
            ));
        } else if image_only {
            contexts.push(format!(
                "【聊天客户端·只发来一张图】对方只发来一张图片，还没提要求。\
                 先用一两句自然地说你看到了什么、或问他想干嘛；\
                 不要自动换装、生图、发图，也不要假装已经在做，等他明确开口。{call_line}"
            ));
        } else {
            contexts.push(format!(
                "【聊天客户端】回复用自然语言；正文里不要贴工具调用语法、XML/JSON 标签、\
                 系统指令或定时任务语法。真正需要办事时照常走标准 tool call，不要只在正文里描述你做了。{call_line}{image_line}"
            ));
        }
    }

    // Android 客户端是纯聊天界面，多数工具它执行不了；暴露出去模型会返回
    // 空文本 + tool_calls（例如 proactive_schedule_once），客户端只能标记失败。
    // 但「打电话」例外：拨号完全在服务端完成（建房 + 签 token + 进房），
    // 手机只是轮询到来电后响铃，不需要客户端执行任何东西。
    let tools: Vec<serde_json::Value> = if is_android {
        let reg = state.tool_registry.lock();
        reg.all_defs()
            .iter()
            .filter(|d| !d.internal && ANDROID_SERVER_SIDE_TOOLS.contains(&d.name.as_str()))
            // 不是要旧照时，相册三件套不参与本轮（album_save / send_generated 保留）。
            .filter(|d| {
                album_request
                    || !matches!(d.name.as_str(), "album_browse" | "album_view" | "send_photo")
            })
            // 只发图不说话：本轮不给她生图/改图工具，先看清楚、问清楚再动手。
            .filter(|d| {
                !image_only
                    || !matches!(d.name.as_str(), "comfyui_generate_image" | "comfyui_edit_image")
            })
            .map(|d| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": d.name,
                        "description": d.description,
                        "parameters": d.parameters
                    }
                })
            })
            .collect()
    } else {
        let reg = state.tool_registry.lock();
        reg.all_defs()
            .iter()
            .filter(|d| !d.internal)
            // 语音气泡是手机端专有的下行通道；TG/Web 没有 assistant.voice 订阅者，
            // 暴露出去只会让模型调完以为发了。主动开口仍由 pipeline 的白名单放行。
            .filter(|d| d.name != "send_voice")
            .map(|d| {
                serde_json::json!({
                    "type": "function",
                    "function": { "name": d.name, "description": d.description, "parameters": d.parameters }
                })
            })
            .collect()
    };

    // 图片类明确意图直接钉死工具：模型不调也得调，不再出现「嘴上换好了」。
    let tool_choice = intent_tool.and_then(|name| {
        let available = tools
            .iter()
            .any(|t| t["function"]["name"].as_str() == Some(name));
        if !available {
            log::warn!("[chat] 图片意图需要的工具未注册，跳过强制调用：{}", name);
            return None;
        }
        log::info!("[chat] 图片意图强制调用工具：{}", name);
        Some(serde_json::json!({
            "type": "function",
            "function": { "name": name }
        }))
    });

    // 手机端能用到哪些工具，只有这一处决定。留一条日志，排查「手机上问旧事想不起来」时
    // 一眼能看出是模型没调，还是工具压根没下发。
    if is_android {
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        log::info!("[chat] 下发安卓端工具: {:?}", names);
    }

    let request_id = uuid::Uuid::new_v4().to_string();
    // 服务端工具执行时要用 peer（记忆检索按 peer 隔离），先留一份，后面 peer_id 会被 move。
    let tool_peer_id = peer_id.clone();
    // 工具跑完要把结果回灌给模型再要一次答复，这些字段也先留一份。
    let tools_for_followup = tools.clone();
    let peer_for_followup = peer_id.clone();
    let source_for_followup = source.clone();
    let user_for_followup = user_name.clone();

    // 只发了一张图 / 一个文件：给她一句系统侧提示，界面上不会多出任何用户文字。
    // 文件正文由 llm_actor 从 file_base64 解出来注入，这里只留占位。
    let outbound_message = if message.trim().is_empty() && image_base64.is_some() {
        "（对方给你发来一张图片）".to_string()
    } else if message.trim().is_empty() && file_for_llm.is_some() {
        format!(
            "（对方给你发来一个文件：{}）",
            file_for_llm.as_ref().map(|(_, n)| n.as_str()).unwrap_or("附件")
        )
    } else {
        message.to_string()
    };
    // 这一轮用户随消息附带的图（或 15 分钟内刚发的那张），工具执行时直接交给
    // 生图/改图插件（不进 tool_calls）。
    let current_image_b64 = image_base64.clone().or_else(|| recent_user_image.clone());

    match retry_addr
        .send(retry_actor::RetryChatRequest {
            request: ChatRequest {
                message: outbound_message,
                peer_id,
                tools,
                tool_choice,
                skip_store: false,
                contexts,
                jailbreak_index: None,
                image_base64: image_base64.clone(),
                video_base64: None,
                video_mime: None,
                file_base64: file_for_llm.as_ref().map(|(b, _)| b.clone()),
                file_name: file_for_llm.as_ref().map(|(_, n)| n.clone()),
                stream: true,
                request_id,
                source,
                user_name,
                max_tokens: None,
                original_user_msg: None,
                assistant_tool_calls: vec![],
                tool_results: vec![],
            },
            max_retries: 3,
        })
        .await
    {
        Ok(Ok(mut resp)) => {
            // 手机端执行不了工具，但有一类工具的效果完全在服务端（call_user 建房、
            // memory_search 查记忆海），可以就地代跑。跑完必须把结果回灌给模型、
            // 再要一次答复——否则模型只吐 tool_call 没有正文，手机上就是个空气泡。
            // 上限 3 轮：相册链路常见「browse → view/save → 发图」三步，2 轮会被截断，
            // 界面上就只剩一句「卡了一下」。再多又容易让一次说话拖成十几秒。
            let mut rounds = 0;
            let mut called: Vec<String> = Vec::new();
            let mut last_err: Option<String> = None;
            let mut extra_prompt = 0u32;
            let mut extra_completion = 0u32;
            let image_tool_cached_path = if image_base64.is_some() {
                current_image_path.as_deref()
            } else {
                latest_cached_user_path.as_deref()
            };
            let image_tool_cached_images: &[CachedUserImage] = if current_image_not_cached {
                &[]
            } else {
                &cached_user_images
            };
            // `album_view` 会把相册原图放在 metadata.self_view_base64 里回灌，
            // 下一轮 LLM 请求要作为视觉输入带上（只给模型看，不下发给用户）。
            let mut self_view_next: Option<String> = None;
            // 轮次耗尽后还要再要一次「收尾纯文本」；把最后一轮的工具链留下来，
            // 否则模型看不到自己刚查到了什么，没法就着结果说话。
            let mut final_calls: Vec<ToolCall> = Vec::new();
            let mut final_results: Vec<String> = Vec::new();
            while is_android && !resp.tool_calls.is_empty() && rounds < 3 {
                rounds += 1;
                // 上一轮末尾已经 take() 走了，这里必定是 None。
                let mut calls: Vec<ToolCall> = Vec::new();
                let mut results: Vec<String> = Vec::new();
                for mut tc in resp.tool_calls.clone() {
                    // 模型常把「最近第 1 张」写成 image_indices=[0]（schema 是 1 起）；
                    // 换装还常见漏传参考图，这里一并归一，避免工具白跑一次。
                    if tc.arguments.is_object()
                        && tc.name == "comfyui_generate_image"
                        && wants_outfit(message)
                    {
                        tc.arguments["scene"] = serde_json::json!("outfit");
                        tc.arguments["use_user_image"] = serde_json::json!(true);
                    } else if tc.arguments.is_object()
                        && tc.name == "comfyui_generate_image"
                        && wants_new_photo(message)
                        && tc.arguments.get("scene").is_none()
                    {
                        tc.arguments["scene"] = serde_json::json!("selfie");
                    }
                    normalize_image_tool_args(&tc.name, &mut tc.arguments);
                    let result = if ANDROID_SERVER_SIDE_TOOLS.contains(&tc.name.as_str()) {
                        let executor = {
                            let reg = state.tool_registry.lock();
                            reg.get_executor(&tc.name)
                        };
                        match executor {
                            Some(exec) => {
                                let mut exec_args = tc.arguments.clone();
                                attach_current_image_to_image_tool(
                                    &tc.name,
                                    &mut exec_args,
                                    current_image_b64.as_deref(),
                                    image_tool_cached_path,
                                    image_tool_cached_images,
                                );
                                crate::tool_exec::execute_with_timeout(
                                    exec,
                                    exec_args,
                                    &tc.name,
                                    crate::tool_exec::tool_timeout_secs(),
                                    &tool_peer_id,
                                )
                                .await
                            }
                            None => plugin_interface::ToolResult::err(&format!(
                                "tool '{}' not found",
                                tc.name
                            )),
                        }
                    } else {
                        // 手机端没这个能力：给模型一句明确的拒绝，别让它反复试。
                        plugin_interface::ToolResult::err(&format!(
                            "手机端不支持工具 '{}'，请直接回答用户，不要再调用它",
                            tc.name
                        ))
                    };
                    log::info!(
                        "[chat] 服务端工具 '{}' {}：{}",
                        tc.name,
                        if result.success { "成功" } else { "失败" },
                        if result.success {
                            result.content.clone()
                        } else {
                            result.error.clone().unwrap_or_default()
                        }
                    );
                    if result.success {
                        called.push(tc.name.clone());
                        results.push(result.content.clone());
                        if let Some(b64) = result
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("self_view_base64"))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            self_view_next = Some(b64.to_string());
                        }
                        // 图片下行（问题五）：手机端只能轮询 /api/chat/pending，
                        // 所以工具产出的图片必须同时塞进 outbox，否则用户只看到一句
                        // 「喏，刚洗完澡」而看不到图。
                        if is_android {
                            if let Some(b64) = result
                                .metadata
                                .as_ref()
                                .and_then(|m| m.get("image_base64"))
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                let mime = result
                                    .metadata
                                    .as_ref()
                                    .and_then(|m| m.get("mime_type"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("image/png");
                                let caption = result
                                    .metadata
                                    .as_ref()
                                    .and_then(|m| m.get("caption"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if let Some(id) = state.outbox.push_image(
                                    &peer_for_followup,
                                    caption,
                                    b64,
                                    mime,
                                ) {
                                    log::info!(
                                        "[chat] 工具 '{}' 产出的图片已入队 #{}（peer {}，{} KB）",
                                        tc.name,
                                        id,
                                        peer_for_followup,
                                        b64.len() / 1024
                                    );
                                }
                                // 同时落一条带图的聊天记录：手机端本地缓存丢了以后
                                // （换机 / 清数据），重进会话还能从 /api/chat/history 把图找回来。
                                if let Some(name) =
                                    save_chat_image_async(b64.to_string(), mime.to_string()).await
                                {
                                    if let Some(store) = &state.chat_store_addr {
                                        store.do_send(plugin_interface::AppendChatImage {
                                            role: "assistant".to_string(),
                                            content: caption.to_string(),
                                            peer_id: Some(peer_for_followup.clone()),
                                            image: name,
                                        });
                                    }
                                }
                            }
                        }
                    } else {
                        last_err = result.error.clone();
                        results.push(format!(
                            "调用失败：{}",
                            result.error.clone().unwrap_or_default()
                        ));
                    }
                    calls.push(tc);
                }

                let self_view = self_view_next.take();
                let self_view_prompt = if self_view.is_some() {
                    "（这是你刚才打开的那张相册原图，只有你自己看得到，没有发给对方。请按亲眼看到的判断。）"
                        .to_string()
                } else {
                    String::new()
                };
                final_calls = calls.clone();
                final_results = results.clone();
                let follow = retry_addr
                    .send(retry_actor::RetryChatRequest {
                        request: ChatRequest {
                            message: self_view_prompt,
                            peer_id: peer_for_followup.clone(),
                            tools: tools_for_followup.clone(),
                            tool_choice: None,
                            skip_store: true,
                            contexts: vec![],
                            jailbreak_index: None,
                            image_base64: self_view,
                            video_base64: None,
                            video_mime: None,
                            file_base64: None,
                            file_name: None,
                            stream: true,
                            request_id: uuid::Uuid::new_v4().to_string(),
                            source: source_for_followup.clone(),
                            user_name: user_for_followup.clone(),
                            max_tokens: None,
                            original_user_msg: None,
                            assistant_tool_calls: calls,
                            tool_results: results,
                        },
                        max_retries: 3,
                    })
                    .await;
                match follow {
                    Ok(Ok(next)) => {
                        extra_prompt += next.prompt_tokens;
                        extra_completion += next.completion_tokens;
                        resp = next;
                    }
                    Ok(Err(e)) => {
                        last_err = Some(e);
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                        break;
                    }
                }
            }

            // 工具轮次跑完却仍只有 tool_call、没有正文：再要一次「只说人话」的收尾。
            // 这一轮不下发任何工具，模型没法继续调，也没理由再吐工具语法；
            // 同时把「直接回复用户」的约束补回来（主请求有，工具回灌轮丢了）。
            // 关键点：收尾失败也绝不塞写死的话——宁可这轮不回应，也不能假装办成了。
            if is_android && rounds > 0 && strip_markup(&resp.content).trim().is_empty() {
                let tail = retry_addr
                    .send(retry_actor::RetryChatRequest {
                        request: ChatRequest {
                            message: String::new(),
                            peer_id: peer_for_followup.clone(),
                            tools: vec![],
                            tool_choice: None,
                            skip_store: true,
                            contexts: vec![
                                "【收尾回复】工具阶段已经结束，这一轮只说人话：\
                                 请根据上面的工具结果，用自然语言回应用户刚才那句话；\
                                 不要调用任何工具，不要输出任何标签或系统指令。"
                                    .to_string(),
                            ],
                            jailbreak_index: None,
                            image_base64: None,
                            video_base64: None,
                            video_mime: None,
                            file_base64: None,
                            file_name: None,
                            stream: true,
                            request_id: uuid::Uuid::new_v4().to_string(),
                            source: source_for_followup.clone(),
                            user_name: user_for_followup.clone(),
                            max_tokens: None,
                            original_user_msg: None,
                            assistant_tool_calls: final_calls.clone(),
                            tool_results: final_results.clone(),
                        },
                        max_retries: 2,
                    })
                    .await;
                match tail {
                    Ok(Ok(next)) => {
                        extra_prompt += next.prompt_tokens;
                        extra_completion += next.completion_tokens;
                        resp = next;
                    }
                    Ok(Err(e)) => log::warn!("[chat] 收尾回复失败，本轮保持静默：{}", e),
                    Err(e) => log::warn!("[chat] 收尾回复异常，本轮保持静默：{}", e),
                }
            }
            resp.prompt_tokens += extra_prompt;
            resp.completion_tokens += extra_completion;
            if is_android {
                resp.tool_calls.clear();
                // 手机端只会把 content 原样显示：模型偶尔把工具语法当正文吐出来
                // （现场见过 `<tool_call>image_describe</tool_call>` 直接出现在气泡里），
                // 这里统一剥掉标签。剥完还是空的，说明这轮真没话说——保持空，
                // 客户端按静默处理（不插气泡、不标失败）。
                // 以前这里会补「嗯，弄好了。」，工具明明没办成也说办成了，
                // 比沉默更打扰，所以兜底文案全部删掉。
                resp.content = strip_markup(&resp.content);
                if resp.content.trim().is_empty() {
                    log::warn!(
                        "[chat] 本轮无正文，静默不回应（peer={} rounds={} called={:?} last_err={:?}）",
                        tool_peer_id,
                        rounds,
                        called,
                        last_err
                    );
                }
            }
            // 上游连续拒答（重试后仍是审核文案）不能当成她的回复下发：
            // 返回 502，让客户端把这条标成发送失败、由用户决定重试，
            // 而不是把「系统检测到敏感内容」写进聊天记录。
            if crate::llm_actor::is_safety_refusal(&resp.content) {
                log::warn!(
                    "[chat] 上游连续内容审核拒答，本轮按失败返回（peer={}）",
                    tool_peer_id
                );
                return Err((502u16, "内容审核拦截，请重试".to_string()));
            }
            // 工具轮次的最终回复不经过 LlmActor 落库：首轮带 tool_calls 时它主动跳过，
            // follow-up 全是 skip_store=true。不补这一条的话，手机历史里只剩用户那句、
            // 没有她的最终答复；这里补一条普通 assistant 消息（不要再走 LlmActor，避免重复）。
            if rounds > 0 && !resp.content.trim().is_empty() {
                if let Some(store) = &state.chat_store_addr {
                    store.do_send(plugin_interface::AppendChatRecord {
                        role: "assistant".to_string(),
                        content: resp.content.clone(),
                        peer_id: Some(peer_for_followup.clone()),
                    });
                }
            }
            // Record token usage if available.
            if let Some(ref tu) = state.token_usage_addr {
                tu.do_send(token_usage_actor::RecordTokenUsage {
                    model: resp.model.clone(),
                    prompt_tokens: resp.prompt_tokens,
                    completion_tokens: resp.completion_tokens,
                    prompt_cache_hit_tokens: resp.prompt_cache_hit_tokens,
                    prompt_cache_miss_tokens: resp.prompt_cache_miss_tokens,
                });
            }
            Ok(resp)
        }
        Ok(Err(e)) => {
            // 失败必须留痕：以前这里静默返回 502，日志里只剩一行 attachments 就没了下文，
            // 排查「发了消息没回」时完全看不出是超时、图太大还是上游挂了。
            log::warn!(
                "[chat] 本轮 LLM 调用失败（peer={} source={}）：{}",
                tool_peer_id,
                source_for_followup,
                e
            );
            Err((502u16, e))
        }
        Err(e) => {
            log::warn!(
                "[chat] 本轮请求异常（peer={} source={}）：{}",
                tool_peer_id,
                source_for_followup,
                e
            );
            Err((500u16, format!("{}", e)))
        }
    }
}

async fn chat(state: web::Data<AppState>, body: web::Json<ChatPayload>) -> impl Responder {
    let peer_id = normalize_peer_id(body.peer_id.as_deref().unwrap_or(""));
    let source = body.source.clone().unwrap_or_default();
    let force_voice = body.voice.unwrap_or(false);
    match run_chat_ex(
        &state,
        &body.message,
        peer_id,
        body.user_name.clone().unwrap_or_default(),
        source.clone(),
        force_voice,
        // 客户端（Android 老版本）在「没图」时会发 `"image_base64": ""`，serde 会解析成
        // Some("")——于是整轮被当成「带图请求」：先打不支持图像的 IMAGE_MODEL（必失败），
        // 回落时又给模型塞一句「用户发送了一张图片」，她就开始不停说「你发的啥图，我看不清」。
        // 空串一律当没有。
        body.image_base64
            .clone()
            .filter(|s| !s.trim().is_empty()),
        body.image_mime.clone().filter(|s| !s.trim().is_empty()),
        body.file_base64.clone().filter(|s| !s.trim().is_empty()),
        body.file_name.clone().filter(|s| !s.trim().is_empty()),
    )
    .await
    {
        // 没正文就别合成语音：一条空语音比不回应更打扰人。
        Ok(resp) if force_voice && !resp.content.trim().is_empty() => {
            // 客户端要求语音：合成 WAV 一起返回；失败保留文字。
            let reply = resp.content.trim().to_string();
            match voice_api::synthesize(&reply).await {
                Ok(wav) => {
                    let duration = voice_api::wav_duration_secs(&wav)
                        .map(|secs| secs.round().max(1.0) as u32)
                        .unwrap_or(1);
                    let mut value = serde_json::to_value(&resp).unwrap_or_default();
                    value["audio_base64"] = serde_json::json!(
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &wav)
                    );
                    value["audio_mime"] = serde_json::json!("audio/wav");
                    value["duration_secs"] = serde_json::json!(duration);
                    HttpResponse::Ok().json(value)
                }
                Err(e) => {
                    log::warn!("[chat] 语音回复合成失败，返回文字：{e}");
                    let mut value = serde_json::to_value(&resp).unwrap_or_default();
                    value["tts_error"] = serde_json::json!(e);
                    HttpResponse::Ok().json(value)
                }
            }
        }
        Ok(resp) => HttpResponse::Ok().json(resp),
        Err((code, message)) => HttpResponse::build(
            actix_web::http::StatusCode::from_u16(code)
                .unwrap_or(actix_web::http::StatusCode::INTERNAL_SERVER_ERROR),
        )
        .json(serde_json::json!({ "error": message })),
    }
}

/// 去掉模型输出里的所有标签（如 `<qq_voice>…</qq_voice>`、`<tool_call>`），只留正文。
fn strip_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let Some(rel_end) = rest[start..].find('>') else { break };
        out.push_str(&rest[..start]);
        rest = &rest[start + rel_end + 1..];
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// 用户是否明确要求「用语音回」（要语音 / 发条语音 / 说给我听 …）。
fn wants_voice_reply(message: &str) -> bool {
    const HINTS: [&str; 8] = [
        "要语音", "发语音", "语音回", "用语音", "发条语音", "发个语音", "语音消息", "说给我听",
    ];
    HINTS.iter().any(|h| message.contains(h))
}

/// 用户是否在要「以前/相册里」的旧照片。
///
/// AstrBot 那套流程里相册只用来发旧照；只要没明确说旧照，就不该翻相册，
/// 而是现画一张新的（见 [`wants_new_photo`] / [`wants_outfit`]）。
fn wants_old_photo(message: &str) -> bool {
    const HINTS: [&str; 14] = [
        "相册", "以前", "上次", "之前", "旧照", "老照片", "拍过", "存过", "存的", "收藏",
        "翻翻", "翻一下", "找一张", "那张照片",
    ];
    HINTS.iter().any(|h| message.contains(h))
}

/// 用户在要一张新的照片/自拍（现画），而不是翻旧照。
fn wants_new_photo(message: &str) -> bool {
    const HINTS: [&str; 47] = [
        "看照片", "看看照片", "看下照片", "看一下照片", "看你的照片", "看看你的照片",
        "照片呢", "发张照片", "发个照片", "发一张照片", "来张照片", "来一张照片",
        "自拍", "看看你", "让我看看你", "让我看你", "想看你", "看看你现在", "看你一眼",
        "现在的样子", "现拍", "拍一张", "拍张", "拍个照", "画一张", "画张", "长什么样",
        "看图", "想看图", "看看图", "看下图", "发张图", "发个图", "发一张图", "来张图",
        "来一张图", "发我看看", "发来看看", "给我看看你", "拍给我看", "画给我看",
        "爆照",
        "selfie", "send me a photo", "send a pic", "photo of you", "show me you",
    ];
    let lower = message.to_ascii_lowercase();
    HINTS.iter().any(|h| lower.contains(&h.to_ascii_lowercase()))
}

/// 用户在追问「刚才那张图」：图呢、画好了吗、还没画好吗。
///
/// 这类话不带「照片/自拍」这类名词，以前的意图表全漏掉，模型就只回一句
/// 「在弄了/网络卡了一下」却一次工具都不调（2026-12-13 实测：用户问
/// 「你弄的图呢」，模型承诺重画，但整轮没有任何 tool_call，最后什么都没发）。
/// 只要不是在问截图/相册旧照，就当成「继续把图给我」，强制重新生图。
fn wants_pending_photo(message: &str) -> bool {
    // 截图/录屏说的是手机屏幕，不是她的照片。
    if ["截图", "截屏", "录屏", "屏幕", "这个图", "这图", "图里", "图中"]
        .iter()
        .any(|h| message.contains(h))
    {
        return false;
    }
    // 「还没画好/画好了吗」是在催上一张，明确到不需要再看别的词。
    const STRONG: [&str; 11] = [
        "图还没", "还没画好", "画好了吗", "画好了没", "画好没", "还没画", "拍好了吗",
        "拍好了没", "拍好没", "还没拍", "弄好了吗",
    ];
    if STRONG.iter().any(|h| message.contains(h)) {
        return true;
    }
    // 其余「图呢/照片呢」先让位给「相册/上次/以前」这类旧照语境。
    if [
        "相册", "以前", "上次", "之前", "旧照", "老照片", "拍过", "存过", "存的",
        "收藏", "翻翻", "翻一下", "找一张",
    ]
    .iter()
    .any(|h| message.contains(h))
    {
        return false;
    }
    const WEAK: [&str; 13] = [
        "图呢", "照片呢", "弄好没", "你弄的图", "你画的图", "刚才的图",
        "刚才那张图", "这张图呢", "发我看看", "让我看看图", "看看图", "想看图", "看图",
    ];
    WEAK.iter().any(|h| message.contains(h))
}

/// 用户发来衣服图/描述，要求「穿这个/换装/试穿」。
fn wants_outfit(message: &str) -> bool {
    const HINTS: [&str; 26] = [
        "穿这个", "穿这套", "穿这身", "穿这件", "穿这条", "穿这裙", "穿上这个", "穿上这",
        "换上这", "换这条", "换一件", "换一套", "换给我看", "换上看看", "换装", "试穿",
        "试衣", "试试这件", "试试这条", "这套衣服", "这件衣服", "同款", "照着穿",
        "照这个穿", "穿给我看", "想看你穿",
    ];
    HINTS.iter().any(|h| message.contains(h))
}

/// 用户对刚发的那张不满意，要求重拍/重画。
///
/// 这类话通常不带「照片」「自拍」这些名词（「没有，而且你没拍好」「重拍一张」），
/// 只靠 [`wants_new_photo`] 会漏掉；漏掉时模型就会像 2026-12-06 那次一样，
/// 嘴上答应「人家重拍」却不调工具，用户等半天什么都收不到。
fn wants_retake(message: &str) -> bool {
    // 明确不要拍的时候别硬塞一张图。
    const REFUSALS: [&str; 8] = [
        "别拍", "不要拍", "不用拍", "不想拍", "别重拍", "不要重拍", "我拍得", "我拍的",
    ];
    if REFUSALS.iter().any(|h| message.contains(h)) {
        return false;
    }
    const HINTS: [&str; 13] = [
        "重拍", "重新拍", "再拍", "再画一张", "重新画", "重画", "没拍好", "拍得不好",
        "拍得不行", "拍糊", "这张不行", "刚才那张不行", "再来一张",
    ];
    HINTS.iter().any(|h| message.contains(h))
}

/// 用户要改「刚发的那张图」本身（换背景、去掉东西、合成等）。
fn wants_photo_edit(message: &str) -> bool {
    const HINTS: [&str; 14] = [
        "换背景", "改这张", "把这张", "这张照片改", "这张图改", "p一下", "p图",
        "去掉", "抠掉", "合成", "加上", "改成", "修一下", "修图",
    ];
    HINTS.iter().any(|h| message.contains(h))
}

/// 这一轮必须让模型真正调用的图片工具。
///
/// Android 端模型经常「嘴上答应、不调工具」：嘴上说换好了，实际没画。
/// 对明确意图直接把 `tool_choice` 钉到具体函数上，服务端代跑，不再靠模型自觉。
/// 只认「旧照」时才让相册链路自己走（不强制、也不隐藏相册工具）。
fn forced_image_tool(message: &str, has_image: bool) -> Option<&'static str> {
    // 重拍优先于「旧照」：哪怕句子里带「上次那张」，意思也是重画一张新的。
    if wants_retake(message) {
        return Some("comfyui_generate_image");
    }
    // 追问刚才那张图（「图呢」「画好了吗」）同样要继续画，不能只靠模型自觉。
    // 放在旧照判断之前：上一张没画成时用户追问，重点是把图补出来，不是翻相册。
    if wants_pending_photo(message) {
        return Some("comfyui_generate_image");
    }
    if wants_old_photo(message) {
        return None;
    }
    if has_image && wants_photo_edit(message) {
        return Some("comfyui_edit_image");
    }
    if wants_outfit(message) || wants_new_photo(message) {
        return Some("comfyui_generate_image");
    }
    None
}

/// 把模型常写错的 `image_indices: [0]` 归一成 1（工具 schema 从 1 开始）。
fn normalize_image_tool_args(tool_name: &str, args: &mut serde_json::Value) {
    if !matches!(tool_name, "comfyui_generate_image" | "comfyui_edit_image")
        || !args.is_object()
    {
        return;
    }
    if let Some(list) = args.get_mut("image_indices").and_then(|v| v.as_array_mut()) {
        for item in list.iter_mut() {
            if item.as_u64() == Some(0) {
                *item = serde_json::json!(1);
            }
        }
    }
    // 换装时若模型没点名参考图，让插件自动取最近一张用户图（AstrBot 的 use_user_image 语义）。
    if tool_name == "comfyui_generate_image"
        && args.get("scene").and_then(|v| v.as_str()) == Some("outfit")
    {
        args["use_user_image"] = serde_json::json!(true);
    }
}

/// 同一轮里用户刚发的图直接塞给图片工具，不依赖插件缓存是否收到。
///
/// 只改传给工具的副本，不回写 `tool_calls` 的 arguments：那张图的 base64 有几百 KB，
/// 写进 tool_calls 后会在下一轮被整段塞进模型上下文。
fn attach_current_image_to_image_tool(
    tool_name: &str,
    args: &mut serde_json::Value,
    image_b64: Option<&str>,
    cached_image_path: Option<&str>,
    cached_images: &[CachedUserImage],
) {
    if !matches!(tool_name, "comfyui_generate_image" | "comfyui_edit_image")
        || !args.is_object()
    {
        return;
    }
    // 只有「按这张图来」（换装/改图）才塞用户图；普通自拍不要被上一张图带偏。
    let scene = args.get("scene").and_then(|v| v.as_str());
    let wants_user_ref = tool_name == "comfyui_edit_image"
        || scene == Some("outfit")
        || args.get("use_user_image").and_then(|v| v.as_bool()) == Some(true);
    if !wants_user_ref {
        return;
    }
    // 插件按「最近第 N 张」取的是它自己的内存队列，进程重启后为空；
    // 宿主能按会话查缓存文件，所以显式序号必须先翻译成路径再交给插件。
    if let Some(indices) = args
        .get("image_indices")
        .and_then(|v| v.as_array())
        .filter(|list| !list.is_empty())
        .cloned()
    {
        let mut paths = Vec::with_capacity(indices.len());
        for index in indices {
            let mapped = index
                .as_u64()
                .filter(|n| *n >= 1)
                .and_then(|n| cached_images.get(n as usize - 1));
            let Some(image) = mapped else {
                return;
            };
            paths.push(image.path.display().to_string());
        }
        args["image_paths"] = serde_json::json!(paths);
        if let Some(obj) = args.as_object_mut() {
            obj.remove("image_indices");
        }
    }
    // 磁盘缓存路径优先于 base64：路径重启后仍有效，插件会自己读盘；
    // base64 只在同轮内存缓存还热、或文件恰好被清理时兜底。
    let has_refs = ["image_indices", "image_paths", "image_base64s"].iter().any(|key| {
        args.get(*key)
            .and_then(|v| v.as_array())
            .is_some_and(|list| !list.is_empty())
    });
    if has_refs {
        return;
    }
    if let Some(path) = cached_image_path.filter(|p| !p.trim().is_empty()) {
        args["image_paths"] = serde_json::json!([path]);
        return;
    }
    let Some(image) = image_b64.filter(|s| !s.trim().is_empty()) else {
        return;
    };
    args["image_base64s"] = serde_json::json!([image]);
}

/// 让模型判断这一轮要不要用语音回复（只看最近一句，成本低）。
async fn android_wants_voice(state: &AppState, peer_id: &str, message: &str) -> bool {
    if wants_voice_reply(message) {
        return true;
    }
    let Some(retry) = state.retry_addr.clone() else {
        return false;
    };
    let prompt = format!(
        "用户在聊天里说：「{message}」\n请只回答 YES 或 NO：这句话是在要求我用语音（声音）回复吗？"
    );
    let request = ChatRequest {
        message: prompt,
        peer_id: format!("{peer_id}#voice-intent"),
        tools: Vec::new(),
        tool_choice: None,
        skip_store: true,
        contexts: vec!["你是意图分类器，只输出 YES 或 NO。".to_string()],
        jailbreak_index: None,
        image_base64: None,
        video_base64: None,
        video_mime: None,
        file_base64: None,
        file_name: None,
        stream: true,
        request_id: uuid::Uuid::new_v4().to_string(),
        source: "internal".to_string(),
        user_name: String::new(),
        max_tokens: Some(8),
        original_user_msg: None,
        assistant_tool_calls: vec![],
        tool_results: vec![],
    };
    match tokio::time::timeout(
        std::time::Duration::from_secs(20),
        retry.send(retry_actor::RetryChatRequest {
            request,
            max_retries: 0,
        }),
    )
    .await
    {
        Ok(Ok(Ok(resp))) => resp.content.trim().to_ascii_uppercase().starts_with("YES"),
        _ => false,
    }
}


// ── Chat history (per peer) ──────────────────────────────────────────────────

const CHAT_HISTORY_DEFAULT_LIMIT: usize = 50;
const CHAT_HISTORY_MAX_LIMIT: usize = 500;

/// 历史条数：缺省 50，clamp 到 `[1, 500]`。
fn clamp_history_limit(limit: Option<usize>) -> usize {
    limit
        .unwrap_or(CHAT_HISTORY_DEFAULT_LIMIT)
        .clamp(1, CHAT_HISTORY_MAX_LIMIT)
}

#[derive(Deserialize)]
struct ChatHistoryQuery {
    peer_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct PendingQuery {
    peer_id: Option<String>,
    /// `true` 时只看不取（调试用）。
    #[serde(default)]
    peek: bool,
}

// ── 聊天图片服务端缓存 ───────────────────────────────────────────────────────

/// 聊天图片落盘目录（服务端保留一份，供 `/api/chat/image/<file>` 回放）。
///
/// 手机端本地也缓存消息，但换机 / 清数据后只能靠服务端把图找回来。
/// 目录可用 `AGENT_CHAT_IMAGES_DIR` 覆盖，默认 `data/chat_images`（相对进程 cwd）。
pub(crate) fn chat_images_dir() -> std::path::PathBuf {
    let dir = std::env::var("AGENT_CHAT_IMAGES_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("data/chat_images"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 把 base64 图片写进服务端缓存目录，返回文件名；失败返回 None（不影响正常下发）。
fn save_chat_image(b64: &str, mime: &str) -> Option<String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    let ext = match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    };
    // 文件名用 UUID：路径不可枚举，配合下面的免鉴权读取也不会被人猜图。
    let name = format!("{}.{}", uuid::Uuid::new_v4().simple(), ext);
    std::fs::write(chat_images_dir().join(&name), bytes).ok()?;
    Some(name)
}

/// [`save_chat_image`] 的异步版本：base64 解码 + 写盘丢进 blocking 线程池。
///
/// 手机原图动辄数 MB，在 actix/tokio 的执行线程上同步解码会卡住整条请求链。
/// 返回 None 与同步版本一致（落盘失败不影响正常下发）。
pub(crate) async fn save_chat_image_async(b64: String, mime: String) -> Option<String> {
    tokio::task::spawn_blocking(move || save_chat_image(&b64, &mime))
        .await
        .ok()
        .flatten()
}

// ── 聊天文件服务端缓存 ───────────────────────────────────────────────────────

/// 聊天文件落盘目录（服务端留一份，供 `/api/chat/file/<file>` 下载）。
/// 目录可用 `AGENT_CHAT_FILES_DIR` 覆盖，默认 `data/chat_files`。
fn chat_files_dir() -> std::path::PathBuf {
    let dir = std::env::var("AGENT_CHAT_FILES_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("data/chat_files"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 写一份文件到服务端缓存，返回随机文件名；扩展名只留字母数字，防路径穿越。
fn save_chat_file(bytes: &[u8], ext: &str) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let safe_ext: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    let name = if safe_ext.is_empty() {
        uuid::Uuid::new_v4().simple().to_string()
    } else {
        format!("{}.{}", uuid::Uuid::new_v4().simple(), safe_ext)
    };
    std::fs::write(chat_files_dir().join(&name), bytes).ok()?;
    Some(name)
}

/// 解码 + 写盘丢进 blocking 线程池，避免大文件阻塞 actix 执行线程。
async fn save_chat_file_async(bytes: Vec<u8>, ext: String) -> Option<String> {
    tokio::task::spawn_blocking(move || save_chat_file(&bytes, &ext))
        .await
        .ok()
        .flatten()
}

/// `GET /api/chat/file/{name}`：下载聊天里发过的文件。
///
/// 文件名是随机 UUID（扩展名保留），不可枚举；与图片一样免 API Key，
/// 因为客户端用系统 Intent / OkHttp 直接取，带不上自定义头。
async fn chat_file(path: web::Path<String>) -> impl Responder {
    let name = path.into_inner();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return HttpResponse::BadRequest().finish();
    }
    let file = chat_files_dir().join(&name);
    match std::fs::read(&file) {
        Ok(bytes) => HttpResponse::Ok()
            .content_type(crate::file_attach::guess_mime(&name, None))
            .insert_header((
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", name),
            ))
            .insert_header(("Cache-Control", "public, max-age=604800"))
            .body(bytes),
        Err(_) => HttpResponse::NotFound().finish(),
    }
}

/// `GET /api/chat/image/{name}`：回放聊天里发过的图片。
///
/// 文件名是随机 UUID 且只做 basename 校验，故这条路由不需要 API Key
/// （Coil 直接加载 URL，塞不了自定义头）。
async fn chat_image(path: web::Path<String>) -> impl Responder {
    let name = path.into_inner();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return HttpResponse::BadRequest().finish();
    }
    let file = chat_images_dir().join(&name);
    match std::fs::read(&file) {
        Ok(bytes) => {
            let content_type = match file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "jpg" | "jpeg" => "image/jpeg",
                "webp" => "image/webp",
                "gif" => "image/gif",
                _ => "image/png",
            };
            HttpResponse::Ok()
                .content_type(content_type)
                .insert_header(("Cache-Control", "public, max-age=604800"))
                .body(bytes)
        }
        Err(_) => HttpResponse::NotFound().finish(),
    }
}

/// `GET /api/chat/pending?peer_id=<id>[&peek=true]`
///
/// 手机端轮询「服务端主动开口」的消息。默认**取走即删**（at-most-once）；
/// 加 `peek=true` 只看不取，方便排查。
///
/// 响应：`{"peer_id":"...","count":1,"messages":[{"id","peer_id","text","created_at_ms"}]}`
async fn chat_pending(
    state: web::Data<AppState>,
    query: web::Query<PendingQuery>,
) -> impl Responder {
    let peer_id = normalize_peer_id(query.peer_id.as_deref().unwrap_or(""));
    if peer_id.is_empty() {
        return HttpResponse::BadRequest()
            .json(serde_json::json!({ "error": "peer_id is required" }));
    }
    let messages = if query.peek {
        state.outbox.peek(&peer_id)
    } else {
        state.outbox.take(&peer_id)
    };
    HttpResponse::Ok().json(serde_json::json!({
        "peer_id": peer_id,
        "count": messages.len(),
        "messages": messages,
    }))
}

/// `GET /api/chat/history?peer_id=<id>&limit=<n>`
///
/// 返回按时间正序的 JSON 数组：`[{"role","content","peer_id"}, ...]`。
/// `peer_id` 经 `normalize_peer_id` 归一化（省略/非法时回退 `web:default`）。
/// 注意：`FetchChatHistory` 目前只取 role/content/peer_id 三列，故响应不含 created_at。
async fn chat_history(
    state: web::Data<AppState>,
    query: web::Query<ChatHistoryQuery>,
) -> impl Responder {
    let Some(store) = &state.chat_store_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Chat store not available" }));
    };
    let peer_id = normalize_peer_id(query.peer_id.as_deref().unwrap_or(""));
    let limit = clamp_history_limit(query.limit);
    match store
        .send(FetchChatHistory {
            limit,
            peer_id: Some(peer_id),
        })
        .await
    {
        Ok(records) => HttpResponse::Ok().json(records),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

// ── Append chat history (call transcripts) ───────────────────────────────────

/// `POST /api/chat/clear`：清空单个 peer 的聊天历史（含会话摘要）。
///
/// 手机端「清空聊天记录」必须走这里：历史以服务端为准，
/// 只清本地的话下次进会话会直接被 `/api/chat/history` 拉回来。
#[derive(Deserialize)]
struct ClearChatPayload {
    #[serde(default)]
    peer_id: Option<String>,
}

async fn clear_chat_history(
    state: web::Data<AppState>,
    body: web::Json<ClearChatPayload>,
) -> impl Responder {
    let Some(store) = &state.chat_store_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Chat store not available" }));
    };
    let raw = body.peer_id.as_deref().unwrap_or("").trim();
    if raw.is_empty() {
        return HttpResponse::BadRequest().json(serde_json::json!({ "error": "peer_id is required" }));
    }
    let peer_id = normalize_peer_id(raw);
    match store.send(ClearPeer { peer_id: peer_id.clone() }).await {
        Ok(deleted) => HttpResponse::Ok().json(serde_json::json!({
            "peer_id": peer_id,
            "deleted": deleted,
        })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

#[derive(Deserialize)]
struct AppendHistoryPayload {
    #[serde(default)]
    peer_id: Option<String>,
    #[serde(default)]
    messages: Vec<AppendHistoryMessage>,
}

#[derive(Deserialize)]
struct AppendHistoryMessage {
    role: String,
    content: String,
}

/// `POST /api/chat/append`：把通话产生的对话（ASR 用户句 + 助手回复）
/// 追加到指定 peer 的聊天历史，让后续文字聊天/通话延续同一上下文。
async fn append_chat_history(
    state: web::Data<AppState>,
    body: web::Json<AppendHistoryPayload>,
) -> impl Responder {
    let Some(store) = &state.chat_store else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Chat store not available" }));
    };
    let peer_id = normalize_peer_id(body.peer_id.as_deref().unwrap_or(""));
    let mut appended = 0usize;
    for message in &body.messages {
        let content = message.content.trim();
        if content.is_empty() {
            continue;
        }
        let role = if message.role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        match store
            .send(ChatStoreMsg::Append {
                role: role.to_string(),
                content: content.to_string(),
                peer_id: Some(peer_id.clone()),
                // 通话转写只用于给模型续上下文：手机端聊天历史不显示 ASR 原文。
                hidden: true,
            })
            .await
        {
            Ok(_) => appended += 1,
            Err(e) => {
                return HttpResponse::InternalServerError()
                    .json(serde_json::json!({ "error": format!("{}", e) }))
            }
        }
    }
    HttpResponse::Ok().json(serde_json::json!({
        "appended": appended,
        "peer_id": peer_id,
    }))
}

#[derive(Deserialize)]
struct ChatSessionsQuery {
    peer_id: Option<String>,
    limit: Option<usize>,
}

async fn list_chat_sessions(
    state: web::Data<AppState>,
    query: web::Query<ChatSessionsQuery>,
) -> impl Responder {
    let Some(store) = &state.chat_store_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Chat store not available" }));
    };
    match store
        .send(ListChatSessions {
            peer_id: query.peer_id.clone(),
            limit: query.limit.unwrap_or(100),
        })
        .await
    {
        Ok(sessions) => HttpResponse::Ok().json(sessions),
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

#[derive(Deserialize)]
struct RefreshChatSessionRequest {
    peer_id: String,
}

async fn refresh_chat_session(
    state: web::Data<AppState>,
    body: web::Json<RefreshChatSessionRequest>,
) -> impl Responder {
    let Some(store) = &state.chat_store_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Chat store not available" }));
    };
    let peer_id = body.peer_id.trim();
    if peer_id.is_empty() {
        return HttpResponse::BadRequest()
            .json(serde_json::json!({ "error": "peer_id is required" }));
    }

    match store
        .send(RefreshChatSession {
            peer_id: peer_id.to_string(),
        })
        .await
    {
        Ok(Some(session)) => HttpResponse::Ok().json(session),
        Ok(None) => {
            HttpResponse::NotFound().json(serde_json::json!({ "error": "session not found" }))
        }
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

// ── Tools ────────────────────────────────────────────────────────────────────

async fn list_tools(state: web::Data<AppState>) -> impl Responder {
    let reg = state.tool_registry.lock();
    HttpResponse::Ok().json(reg.all_defs())
}

#[derive(Deserialize)]
struct ToolCallPayload {
    tool_name: String,
    arguments: serde_json::Value,
}

async fn tool_call(state: web::Data<AppState>, body: web::Json<ToolCallPayload>) -> impl Responder {
    let result = {
        let reg = state.tool_registry.lock();
        reg.execute(&body.tool_name, &body.arguments)
    };
    match result {
        Some(r) => HttpResponse::Ok().json(serde_json::json!({
            "success": r.success, "content": r.content, "error": r.error,
        })),
        None => HttpResponse::NotFound()
            .json(serde_json::json!({ "error": format!("tool '{}' not found", body.tool_name) })),
    }
}

// ── Agent Loop ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct StartAgentLoopPayload {
    goal: String,
    peer_id: Option<String>,
    max_steps: Option<usize>,
    max_tool_rounds: Option<usize>,
}

async fn start_agent_loop(
    state: web::Data<AppState>,
    body: web::Json<StartAgentLoopPayload>,
) -> impl Responder {
    let Some(agent_loop_addr) = &state.agent_loop_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Agent loop not available" }));
    };

    match agent_loop_addr
        .send(StartAgentLoop {
            goal: body.goal.clone(),
            peer_id: body.peer_id.clone(),
            max_steps: body.max_steps,
            max_tool_rounds: body.max_tool_rounds,
        })
        .await
    {
        Ok(Ok(snapshot)) => HttpResponse::Ok().json(snapshot),
        Ok(Err(error)) => HttpResponse::BadRequest().json(serde_json::json!({ "error": error })),
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

async fn list_agent_loops(state: web::Data<AppState>) -> impl Responder {
    let Some(agent_loop_addr) = &state.agent_loop_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Agent loop not available" }));
    };

    match agent_loop_addr.send(ListAgentLoops).await {
        Ok(loops) => HttpResponse::Ok().json(loops),
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

async fn get_agent_loop(state: web::Data<AppState>, path: web::Path<String>) -> impl Responder {
    let Some(agent_loop_addr) = &state.agent_loop_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Agent loop not available" }));
    };

    match agent_loop_addr
        .send(GetAgentLoop {
            id: path.into_inner(),
        })
        .await
    {
        Ok(Some(snapshot)) => HttpResponse::Ok().json(snapshot),
        Ok(None) => HttpResponse::NotFound().json(serde_json::json!({ "error": "loop not found" })),
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

async fn stop_agent_loop(state: web::Data<AppState>, path: web::Path<String>) -> impl Responder {
    let Some(agent_loop_addr) = &state.agent_loop_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Agent loop not available" }));
    };

    let id = path.into_inner();
    match agent_loop_addr.send(StopAgentLoop { id }).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({ "status": "stopping" })),
        Ok(false) => {
            HttpResponse::NotFound().json(serde_json::json!({ "error": "loop not found" }))
        }
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

async fn pause_agent_loop(state: web::Data<AppState>, path: web::Path<String>) -> impl Responder {
    let Some(agent_loop_addr) = &state.agent_loop_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Agent loop not available" }));
    };

    let id = path.into_inner();
    match agent_loop_addr.send(PauseAgentLoop { id }).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({ "status": "paused" })),
        Ok(false) => HttpResponse::Conflict()
            .json(serde_json::json!({ "error": "loop not found or not running" })),
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

async fn resume_agent_loop(state: web::Data<AppState>, path: web::Path<String>) -> impl Responder {
    let Some(agent_loop_addr) = &state.agent_loop_addr else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "Agent loop not available" }));
    };

    let id = path.into_inner();
    match agent_loop_addr.send(ResumeAgentLoop { id }).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({ "status": "running" })),
        Ok(false) => HttpResponse::Conflict()
            .json(serde_json::json!({ "error": "loop not found or not paused" })),
        Err(error) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", error) })),
    }
}

// ── Metrics ──────────────────────────────────────────────────────────────────

async fn get_metrics(state: web::Data<AppState>) -> impl Responder {
    let metrics = match &state.metrics_addr {
        Some(a) => a
            .send(metrics_actor::GetMetrics)
            .await
            .unwrap_or_else(|_| "".into()),
        None => "Metrics not available".into(),
    };
    HttpResponse::Ok()
        .content_type("text/plain; version=0.0.4; charset=utf-8")
        .body(metrics)
}

async fn get_metrics_json(state: web::Data<AppState>) -> impl Responder {
    let json = match &state.metrics_addr {
        Some(a) => a
            .send(metrics_actor::GetMetricsJson)
            .await
            .unwrap_or_default(),
        None => serde_json::json!({ "error": "Metrics not available" }),
    };
    HttpResponse::Ok().json(json)
}

// ── Token usage ──────────────────────────────────────────────────────────────

async fn get_global_token_usage(state: web::Data<AppState>) -> impl Responder {
    let summary = match &state.token_usage_addr {
        Some(a) => a
            .send(token_usage_actor::GetGlobalTokenUsage)
            .await
            .unwrap_or_else(|_| token_usage_actor::TokenUsageSummary {
                total_prompt_tokens: 0,
                total_completion_tokens: 0,
                total_prompt_cache_hit_tokens: 0,
                total_prompt_cache_miss_tokens: 0,
                total_tokens: 0,
                total_calls: 0,
                by_model: std::collections::HashMap::new(),
            }),
        None => {
            return HttpResponse::NotFound()
                .json(serde_json::json!({ "error": "Token usage tracking not available" }))
        }
    };
    HttpResponse::Ok().json(summary)
}

async fn get_token_budget(state: web::Data<AppState>) -> impl Responder {
    let Some(tu) = &state.token_usage_addr else {
        return HttpResponse::NotFound()
            .json(serde_json::json!({ "error": "Token usage tracking not available" }));
    };
    match tu.send(token_usage_actor::CheckTokenBudget).await {
        Ok(check) => HttpResponse::Ok().json(serde_json::json!({
            "allowed": check.allowed,
            "exceeded_period": check.period,
            "used": check.used,
            "limit": check.limit,
        })),
        Err(e) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": format!("{}", e) })),
    }
}

// ── Cancellation ─────────────────────────────────────────────────────────────

async fn cancel_handler(state: web::Data<AppState>) -> impl Responder {
    let cancelled = match &state.cancellation_addr {
        Some(a) => a
            .send(cancellation_actor::CancelCurrent)
            .await
            .unwrap_or(false),
        None => false,
    };
    if cancelled {
        HttpResponse::Ok().json(serde_json::json!({ "status": "cancelled" }))
    } else {
        HttpResponse::Ok().json(serde_json::json!({ "status": "no_active_request" }))
    }
}

// ── Retry / Circuit Breaker state ────────────────────────────────────────────

async fn retry_state(state: web::Data<AppState>) -> impl Responder {
    let state_str = match &state.retry_addr {
        Some(a) => a
            .send(retry_actor::CircuitStateQuery)
            .await
            .unwrap_or_else(|_| "query failed".into()),
        None => "Retry not available".into(),
    };
    HttpResponse::Ok().json(serde_json::json!({ "circuit_breaker": state_str }))
}

// ── Plugin API proxy ─────────────────────────────────────────────────────────

async fn plugin_proxy(
    state: web::Data<AppState>,
    req: HttpRequest,
    path: web::Path<(String, String)>,
    body: Option<web::Bytes>,
) -> impl Responder {
    let (plugin_name, sub_path) = path.into_inner();

    let method = req.method().as_str().to_uppercase();
    let body_str = body.and_then(|b| String::from_utf8(b.to_vec()).ok());

    match state
        .plugin_manager
        .send(ApiRequest {
            plugin: plugin_name,
            method,
            path: sub_path,
            body: body_str,
        })
        .await
    {
        Ok(Some((status, body))) => HttpResponse::build(
            actix_web::http::StatusCode::from_u16(status)
                .unwrap_or(actix_web::http::StatusCode::OK),
        )
        .body(body),
        Ok(None) => HttpResponse::NotFound()
            .json(serde_json::json!({ "error": "plugin not found or no API handler" })),
        Err(_) => HttpResponse::InternalServerError()
            .json(serde_json::json!({ "error": "actor communication failed" })),
    }
}

async fn shutdown() -> impl Responder {
    log::info!("Shutdown requested via API");
    actix_rt::System::current().stop();
    HttpResponse::Ok().json(serde_json::json!({ "status": "shutting down" }))
}

// ── Main ─────────────────────────────────────────────────────────────────────

/// 可选 HTTPS 监听配置：手机浏览器在非 localhost 的 HTTP 页面上没有
/// `navigator.mediaDevices`（安全上下文限制），因此通话页需要 HTTPS。
/// 证书由 `deploy/livekit/tls/` 下的本地 CA 签发；`ca.crt` 可从
/// `/call/assets/ca.crt` 下载并安装到手机。
fn build_rustls_config(
    cert_path: &str,
    key_path: &str,
) -> Result<rustls::ServerConfig, String> {
    use std::io::BufReader;

    let cert_file =
        std::fs::File::open(cert_path).map_err(|e| format!("open cert {cert_path}: {e}"))?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("parse cert {cert_path}: {e}"))?;
    if certs.is_empty() {
        return Err(format!("{cert_path} 中没有证书"));
    }

    let key_file =
        std::fs::File::open(key_path).map_err(|e| format!("open key {key_path}: {e}"))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .map_err(|e| format!("parse key {key_path}: {e}"))?
        .ok_or_else(|| format!("{key_path} 中没有私钥"))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("rustls protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("rustls server config: {e}"))?;
    Ok(config)
}

fn main() -> std::io::Result<()> {
    let env_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".env");
    if let Err(e) = dotenvy::from_path(&env_path) {
        eprintln!("[main] .env load skipped: {}", e);
    }
    // ── Logging: stdout + rotating file ──
    let log_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_file = log_dir.join("app.log");
    // 启动前清理旧日志
    // RUST_LOG=debug 时直接清掉，否则超过 10MB 才轮转（最多留 3 个备份）
    let is_debug = std::env::var("RUST_LOG")
        .map(|v| v.to_lowercase().contains("debug"))
        .unwrap_or(false);
    if is_debug {
        let _ = std::fs::remove_file(&log_file);
    } else {
        const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
        const LOG_MAX_BACKUPS: u32 = 3;
        if let Ok(meta) = std::fs::metadata(&log_file) {
            if meta.len() > LOG_MAX_BYTES {
                for i in (1..=LOG_MAX_BACKUPS).rev() {
                    let old = log_dir.join(format!("app.log.{}.old", i));
                    if i == LOG_MAX_BACKUPS {
                        let _ = std::fs::remove_file(&old);
                    } else {
                        let dst = log_dir.join(format!("app.log.{}.old", i + 1));
                        let _ = std::fs::rename(&old, &dst);
                    }
                }
                let _ = std::fs::rename(&log_file, log_dir.join("app.log.1.old"));
            }
        }
    }
    let log_path = log_file.to_string_lossy().to_string();
    fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "[{} {} {}] {}",
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S"),
                record.level(),
                record.target(),
                message
            ))
        })
        .level(log::LevelFilter::Info)
        .level_for("actix_server", log::LevelFilter::Warn)
        .chain(std::io::stdout())
        .chain(fern::log_file(&log_file).expect("failed to open log file"))
        .apply()
        .expect("failed to initialize logging");
    log::info!("Logging to stdout + {}", log_path);
    log::info!("=== actix-actor plugin system starting ===");

    let sys = actix_rt::System::new();

    sys.block_on(async {
        // 1. EventBus.
        let event_bus = EventBus::new().start();
        log::info!("EventBus actor started");

        // 1b. MessageRouter（统一消息路由层）。
        let message_router_addr = MessageRouter::new(event_bus.clone()).start();
        event_bus.do_send(Subscribe {
            topic: "user.message".into(),
            recipient: message_router_addr.clone().recipient(),
        });
        event_bus.do_send(Subscribe {
            topic: "route.message".into(),
            recipient: message_router_addr.clone().recipient(),
        });
        event_bus.do_send(Subscribe {
            topic: "proactive.message".into(),
            recipient: message_router_addr.recipient(),
        });
        log::info!("MessageRouter actor started, subscribed to 'user.message' + 'route.message' + 'proactive.message'");

        // 1c. ChatOutbox —— 手机端没有推送通道，主动消息攒在这里等它轮询取走。
        // 只订阅 assistant.message：/api/chat 的回复是直接返回 HTTP 的，不走事件总线，
        // 所以不会在队列里重复出现。队列落盘到 data/chat_outbox.json：
        // 重启进程不会把还没被手机取走的图/话弄丢。
        let outbox = Arc::new(chat_outbox::ChatOutbox::with_persistence(
            "data/chat_outbox.json",
        ));
        let outbox_addr = chat_outbox::OutboxActor::new(outbox.clone()).start();
        event_bus.do_send(Subscribe {
            topic: "assistant.message".into(),
            recipient: outbox_addr.clone().recipient(),
        });
        // 图片下行：pipeline 在工具产出图片时发这条，手机端同样只能轮询取走。
        event_bus.do_send(Subscribe {
            topic: "assistant.image".into(),
            recipient: outbox_addr.clone().recipient(),
        });
        // 语音下行：send_voice 合成好的 WAV，同样进队列等手机轮询。
        event_bus.do_send(Subscribe {
            topic: "assistant.voice".into(),
            recipient: outbox_addr.clone().recipient(),
        });

        // 2. ChatStoreActor (SQLite history).
        let store_addr = {
            let db_path = ChatStoreActor::db_path();
            if let Some(parent) = db_path.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            match ChatStoreActor::open(db_path.to_str().unwrap_or("data/chat_history.db")) {
                Ok(actor) => {
                    let addr = actor.start();
                    log::info!("ChatStoreActor started");
                    let clear_history_on_start = std::env::var("CHAT_HISTORY_CLEAR_ON_START")
                        .ok()
                        .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
                        .unwrap_or(false);
                    if clear_history_on_start {
                        log::warn!("CHAT_HISTORY_CLEAR_ON_START=true; clearing chat history");
                        addr.do_send(ClearAll);
                    }
                    addr
                }
                Err(e) => {
                    panic!("ChatStoreActor failed to open: {}", e);
                }
            }
        };

        // ── 3. Shared ToolRegistry + PluginDirectory ──
        let tool_registry: Arc<Mutex<ToolRegistry>> = Arc::new(Mutex::new(ToolRegistry::new()));
        let plugin_dir = std::env::var("PLUGIN_DIR").unwrap_or_else(|_| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../target/debug")
                .to_string_lossy()
                .to_string()
        });
        log::info!("Plugin dir: {}", plugin_dir);

        // ── 4. PluginManager ──
        // Defer start until after LLM backend is ready, so plugins can access ctx.llm.
        let mut pm = PluginManager::new(
            event_bus.clone(),
            None,  // llm_recipient — will be set below
            tool_registry.clone(),
            plugin_dir,
            Some(store_addr.clone().recipient()),
        );
        let snapshots = pm.snapshots_arc();

        // ── 5. LLM Backend — openai (default) or claude ──
        let use_claude = std::env::var("LLM_BACKEND").as_deref() == Ok("claude");
        let llm_recipient: Option<Recipient<LlmRequest>>;
        let retry_addr: Option<Addr<RetryActor>>;

        if use_claude {
            // Claude backend: actor created in the main process (avoids DLL TLS issue)
            let (available, claude_path) = claude_backend::probe_claude();
            if available {
                log::info!("LLM_BACKEND=claude — creating ClaudeBridgeActor in main process");
                let addr = claude_backend::ClaudeBridgeActor::new(claude_path).start();
                let chat_rec: Recipient<ChatRequest> = addr.clone().recipient();
                llm_recipient = Some(addr.recipient());
                let config = retry_actor::RetryConfig::from_env();
                let actor = RetryActor::new(chat_rec, config);
                let addr = actor.start();
                log::info!("RetryActor (claude backend) started");
                retry_addr = Some(addr);
            } else {
                log::warn!("[main] Claude CLI not available — no LLM for pipeline");
                let rec = LlmConfig::from_env().ok().map(|config| {
                    let addr = LlmActor::new(config, event_bus.clone(), store_addr.clone()).start();
                    log::info!("LlmActor started (fallback, for plugins)");
                    addr.recipient()
                });
                llm_recipient = rec;
                retry_addr = None;
            }
        } else {
            // OpenAI 兼容后端（默认）
            let (llm_rec, chat_rec) = match LlmConfig::from_env() {
                Ok(config) => {
                    let addr = LlmActor::new(config, event_bus.clone(), store_addr.clone()).start();
                    log::info!("LlmActor started");
                    let llm_rec: Recipient<LlmRequest> = addr.clone().recipient();
                    let chat_rec: Recipient<ChatRequest> = addr.clone().recipient();
                    (Some(llm_rec), Some(chat_rec))
                }
                Err(e) => {
                    log::warn!("LLM not configured — {}", e);
                    (None, None)
                }
            };

            llm_recipient = llm_rec;
            retry_addr = chat_rec.map(|chat| {
                let config = retry_actor::RetryConfig::from_env();
                let addr = RetryActor::new(chat, config).start();
                log::info!("RetryActor started");
                addr
            });
        }

        // ── 5b. 通话专用通道：独立的 LlmActor + RetryActor ──
        // Actix 的邮箱是 FIFO，通话回复如果和文字聊天共用一个 LlmActor，就会排在
        // 整轮工具循环后面（实测空转 8–10 秒）。再起一套就彻底分开了：
        // 历史/记忆/落库都还是同一个 ChatStore，只是队列不是同一条。
        let voice_retry_addr: Option<Addr<RetryActor>> = if use_claude {
            None
        } else {
            match LlmConfig::from_env() {
                Ok(config) => {
                    let addr = LlmActor::new(config, event_bus.clone(), store_addr.clone()).start();
                    let chat_rec: Recipient<ChatRequest> = addr.recipient();
                    let config = retry_actor::RetryConfig::from_env();
                    let retry = RetryActor::new(chat_rec, config).start();
                    log::info!("Voice lane LlmActor + RetryActor started (call replies do not queue behind chat)");
                    Some(retry)
                }
                Err(e) => {
                    log::warn!("Voice lane not started — {}", e);
                    None
                }
            }
        };

        // ── Start PluginManager now that LLM is ready ──
        pm.set_llm_recipient(llm_recipient.clone());
        let plugin_manager = pm.start();
        log::info!("PluginManager actor started");

        // ── 6. TokenUsageActor ──
        let token_usage_addr = match TokenUsageActor::new() {
            Ok(actor) => {
                let addr = actor.start();
                log::info!("TokenUsageActor started");
                Some(addr)
            }
            Err(e) => {
                log::warn!("TokenUsageActor failed: {}", e);
                None
            }
        };

        // 5. RateLimitActor.
        let rate_limit_addr = {
            let config = rate_limit_actor::RateLimitConfig::from_env();
            let actor = RateLimitActor::new(config);
            let addr = actor.start();
            log::info!("RateLimitActor started");
            addr
        };

        // 6. MetricsActor.
        let metrics_addr = {
            let actor = MetricsActor::new();
            let addr = actor.start();
            log::info!("MetricsActor started");
            Some(addr)
        };

        // 7. CancellationActor.
        let cancellation_addr = {
            let actor = CancellationActor::new();
            let addr = actor.start();
            log::info!("CancellationActor started");
            Some(addr)
        };

        // ── 11. PipelineActor + AgentLoopActor (if LLM is available). ──
        let agent_loop_addr = if let (Some(ref retry), Some(ref tu), Some(ref metrics)) =
            (&retry_addr, &token_usage_addr, &metrics_addr)
        {
            let pipeline = pipeline::PipelineActor::new(
                retry.clone(),
                plugin_manager.clone(),
                tool_registry.clone(),
                snapshots.clone(),
                event_bus.clone(),
                rate_limit_addr.clone(),
                tu.clone(),
                metrics.clone(),
                store_addr.clone(),
            );
            let pipeline_addr = pipeline.start();
            log::info!("PipelineActor started");

            event_bus.do_send(Subscribe {
                topic: "user.message".into(),
                recipient: pipeline_addr.clone().recipient(),
            });
            event_bus.do_send(Subscribe {
                topic: "proactive.trigger".into(),
                recipient: pipeline_addr.clone().recipient(),
            });
            // 异步生图画完 → 开一轮带图的自检，模型亲眼看过才决定存/发/重画。
            event_bus.do_send(Subscribe {
                topic: "image.gen.complete".into(),
                recipient: pipeline_addr.clone().recipient(),
            });
            // HTTP / 语音用户回合不经过 HandleUserMessage，靠这条心跳把看图 streak 清零，
            // 否则连发第 4 张图会被永久跳过。
            event_bus.do_send(Subscribe {
                topic: "chat.activity".into(),
                recipient: pipeline_addr.clone().recipient(),
            });
            event_bus.do_send(Subscribe {
                topic: "image.gen.failed".into(),
                recipient: pipeline_addr.recipient(),
            });
            log::info!(
                "PipelineActor subscribed to 'user.message' + 'proactive.trigger' + 'image.gen.*' + 'chat.activity'"
            );

            let agent_loop = AgentLoopActor::new(
                retry.clone().recipient(),
                plugin_manager.clone().recipient(),
                tool_registry.clone(),
                snapshots.clone(),
                event_bus.clone(),
                tu.clone().recipient(),
                metrics.clone(),
            );
            let agent_loop_addr = agent_loop.start();
            log::info!("AgentLoopActor started");
            event_bus.do_send(Subscribe {
                topic: "agent.loop.start".into(),
                recipient: agent_loop_addr.clone().recipient(),
            });
            log::info!("AgentLoopActor subscribed to 'agent.loop.start'");
            Some(agent_loop_addr)
        } else {
            log::warn!("PipelineActor not started — missing LLM or infrastructure actors");
            None
        };

        // ── Register host-level tools (plugin management for LLM) ──
        {
            use std::sync::Arc;
            let mut reg = tool_registry.lock();
            reg.register(Arc::new(plugin_tools::LoadPluginTool::new(plugin_manager.clone())));
            reg.register(Arc::new(plugin_tools::UnloadPluginTool::new(plugin_manager.clone())));
            reg.register(Arc::new(plugin_tools::ReloadPluginTool::new(plugin_manager.clone())));
            log::info!("Registered 3 plugin management tools");
        }

        // Build shared state.
        let state = web::Data::new(AppState {
            started_at: std::time::Instant::now(),
            plugin_manager: plugin_manager.clone(),
            event_bus: event_bus.clone(),
            llm: llm_recipient,
            tool_registry,
            snapshots,
            metrics_addr,
            token_usage_addr,
            retry_addr,
            voice_retry_addr,
            cancellation_addr,
            chat_store_addr: Some(store_addr.clone()),
            chat_store: Some(store_addr.clone().recipient()),
            agent_loop_addr,
            outbox: outbox.clone(),
            presence: Arc::new(AgentPresence::new()),
            recent_user_images: Arc::new(Mutex::new(std::collections::HashMap::new())),
        });

        let bind_addr =
            std::env::var("HTTP_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
        log::info!("HTTP API listening on http://{}", bind_addr);
        let mut server = HttpServer::new(move || {
            actix_web::App::new()
                .app_data(state.clone())
                .app_data(web::JsonConfig::default().limit(20 * 1024 * 1024))
                .wrap(actix_web::middleware::from_fn(api_key_middleware))
                .route("/api/health", web::get().to(health))
                .route("/api/agents", web::get().to(list_agents))
                .route("/api/agents/presence", web::get().to(agents_presence))
                .route("/api/plugins", web::get().to(list_plugins))
                .route("/api/plugins/load", web::post().to(load_plugin))
                .route("/api/plugins/unload/{name}", web::post().to(unload_plugin))
                .route("/api/plugins/reload/{name}", web::post().to(reload_plugin))
                .route("/api/plugins/scan", web::post().to(scan_plugins))
                .route("/api/events", web::post().to(publish_event))
                .route("/api/llm/chat", web::post().to(llm_chat))
                .route("/api/chat", web::post().to(chat))
                .route("/api/chat/voice", web::post().to(voice_api::voice_chat))
                .route(
                    "/api/chat/voice/stream",
                    web::post().to(voice_stream::voice_chat_stream),
                )
                .route("/api/chat/history", web::get().to(chat_history))
                .route("/api/chat/image/{name}", web::get().to(chat_image))
                .route("/api/chat/file/{name}", web::get().to(chat_file))
                .route("/api/chat/pending", web::get().to(chat_pending))
                .route("/api/chat/append", web::post().to(append_chat_history))
                .route("/api/chat/clear", web::post().to(clear_chat_history))
                .route("/api/chat/sessions", web::get().to(list_chat_sessions))
                .route("/api/chat/sessions/refresh", web::post().to(refresh_chat_session))
                .route("/api/tools", web::get().to(list_tools))
                .route("/api/tools/call", web::post().to(tool_call))
                .route("/api/agent-loop/start", web::post().to(start_agent_loop))
                .route("/api/agent-loop/list", web::get().to(list_agent_loops))
                .route("/api/agent-loop/status/{id}", web::get().to(get_agent_loop))
                .route("/api/agent-loop/stop/{id}", web::post().to(stop_agent_loop))
                .route("/api/agent-loop/pause/{id}", web::post().to(pause_agent_loop))
                .route("/api/agent-loop/resume/{id}", web::post().to(resume_agent_loop))
                .route("/api/metrics", web::get().to(get_metrics))
                .route("/api/metrics/json", web::get().to(get_metrics_json))
                .route("/api/token-usage", web::get().to(get_global_token_usage))
                .route("/api/token-usage/budget", web::get().to(get_token_budget))
                .route("/api/cancel", web::post().to(cancel_handler))
                .route("/api/retry/state", web::get().to(retry_state))
                .route("/api/plugin-config", web::get().to(list_plugin_configs))
                .route("/api/plugin-config/{name}", web::get().to(get_plugin_config))
                .route("/api/plugin-config/{name}", web::put().to(put_plugin_config))
                .route(
                    "/api/plugin-config/{name}/reload",
                    web::post().to(reload_plugin_config),
                )
                .route("/ui/config", web::get().to(config_ui))
                .route("/config", web::get().to(config_ui))
                .route("/api/shutdown", web::post().to(shutdown))
                // ── 通话：/api/call/* 转发到 call-livekit-plugin，/call 提供浏览器页面 ──
                .route("/api/call/{action}", web::get().to(call_api::call_api))
                .route("/api/call/{action}", web::post().to(call_api::call_api))
                .route(
                    "/api/call/{action}",
                    web::method(actix_web::http::Method::OPTIONS).to(call_api::call_preflight),
                )
                .route("/call", web::get().to(call_api::call_page))
                .route("/call/", web::get().to(call_api::call_page))
                .route("/call/assets/{file}", web::get().to(call_api::call_asset))
                .route("/api/plugin/{name}/{path:.*}", web::method(actix_web::http::Method::GET).to(plugin_proxy))
                .route("/api/plugin/{name}/{path:.*}", web::method(actix_web::http::Method::POST).to(plugin_proxy))
        })
        .bind(bind_addr)?;
        // 可选 HTTPS：手机 getUserMedia 需要安全上下文
        if let Ok(https_bind) = std::env::var("HTTPS_BIND") {
            let https_bind = https_bind.trim().to_string();
            if !https_bind.is_empty() {
                let cert = std::env::var("TLS_CERT").unwrap_or_default();
                let key = std::env::var("TLS_KEY").unwrap_or_default();
                match build_rustls_config(&cert, &key) {
                    Ok(tls) => {
                        server = server.bind_rustls_0_23(&https_bind, tls)?;
                        log::info!("HTTPS API listening on https://{https_bind}");
                    }
                    Err(e) => log::warn!("HTTPS 未启用：{e}（检查 HTTPS_BIND/TLS_CERT/TLS_KEY）"),
                }
            }
        }
        server.run().await
    })
}

#[cfg(test)]
mod tests {
    use super::{
        attach_current_image_to_image_tool, build_health_json, cached_user_images_prompt,
        check_api_key, clamp_history_limit, forced_image_tool, normalize_image_tool_args,
        normalize_peer_id, truncate_chars, wants_new_photo, wants_old_photo, wants_outfit,
        wants_pending_photo, wants_photo_edit, wants_retake, AgentPresence, CachedUserImage,
        PRESENCE_FAILURE_LIMIT,
    };

    #[test]
    fn photo_request_generates_instead_of_opening_album() {
        for text in ["看看照片", "发张自拍", "想看你现在的样子", "send me a selfie"] {
            assert!(wants_new_photo(text), "{text}");
            assert!(!wants_old_photo(text), "{text}");
            assert_eq!(forced_image_tool(text, false), Some("comfyui_generate_image"));
        }
        // 明确要旧照才走相册，不强制生图。
        for text in ["相册里窗边喝咖啡那张", "上次拍的那张", "以前的照片发我一张"] {
            assert!(wants_old_photo(text), "{text}");
            assert_eq!(forced_image_tool(text, false), None, "{text}");
        }
    }

    #[test]
    fn outfit_request_is_forced_to_generate_with_user_image() {
        assert!(wants_outfit("穿这个"));
        assert!(wants_outfit("这套衣服穿上看看"));
        // 口语里更常见的「这条/这裙/换一件」也得认，漏了就是嘴上换装、实际不画。
        for text in [
            "穿这条",
            "你穿这条裙子给我看看",
            "穿上这裙试试",
            "换这条",
            "换一件吧",
            "换一套新的",
            "换上看看嘛",
            "换给我看",
            "试试这件",
            "试试这条",
        ] {
            assert!(wants_outfit(text), "{text}");
            assert_eq!(
                forced_image_tool(text, false),
                Some("comfyui_generate_image"),
                "{text}"
            );
        }
        // 单纯让人穿衣服别着凉，不是换装出图。
        assert!(!wants_outfit("把衣服穿上别着凉"));
        assert_eq!(forced_image_tool("把衣服穿上别着凉", false), None);
        assert_eq!(
            forced_image_tool("穿这个", true),
            Some("comfyui_generate_image")
        );
        // 文字回合没有随附图，也要按最近的图强制生图。
        assert_eq!(
            forced_image_tool("穿这个", false),
            Some("comfyui_generate_image")
        );

        let mut args = serde_json::json!({"prompt":"照着图里的衣服穿","scene":"outfit","image_indices":[0]});
        normalize_image_tool_args("comfyui_generate_image", &mut args);
        assert_eq!(args["image_indices"], serde_json::json!([1]));
        assert_eq!(args["use_user_image"], serde_json::json!(true));
    }

    fn cached_image(name: &str) -> CachedUserImage {
        CachedUserImage {
            path: std::path::PathBuf::from(name),
            created_at: "2026-11-14 13:00:00".into(),
        }
    }

    #[test]
    fn outfit_tool_uses_persisted_cache_path_as_second_reference() {
        let cached = vec![cached_image("data/chat_images/outfit.png")];
        let mut args = serde_json::json!({
            "prompt": "换上这套衣服",
            "scene": "outfit",
            "use_user_image": true
        });

        attach_current_image_to_image_tool(
            "comfyui_generate_image",
            &mut args,
            None,
            Some("data/chat_images/outfit.png"),
            &cached,
        );

        assert_eq!(
            args["image_paths"],
            serde_json::json!(["data/chat_images/outfit.png"])
        );
        assert!(args.get("image_base64s").is_none());
    }

    #[test]
    fn cached_image_indices_become_paths_after_plugin_restart() {
        let cached = vec![
            cached_image("data/chat_images/newest.png"),
            cached_image("data/chat_images/older.png"),
        ];
        let mut args = serde_json::json!({
            "prompt": "换成上一张图里的衣服",
            "scene": "outfit",
            "image_indices": [2]
        });

        attach_current_image_to_image_tool(
            "comfyui_generate_image",
            &mut args,
            None,
            Some("data/chat_images/newest.png"),
            &cached,
        );

        assert_eq!(
            args["image_paths"],
            serde_json::json!(["data/chat_images/older.png"])
        );
        assert!(
            args.get("image_indices").is_none(),
            "路径后不能再留序号，否则插件会重复挂图"
        );
    }

    #[test]
    fn selfie_tool_does_not_attach_old_user_image() {
        let cached = vec![cached_image("data/chat_images/old.png")];
        let mut args = serde_json::json!({"prompt": "窗边自拍", "scene": "selfie"});

        attach_current_image_to_image_tool(
            "comfyui_generate_image",
            &mut args,
            Some("AAAA"),
            Some("data/chat_images/old.png"),
            &cached,
        );

        assert!(args.get("image_paths").is_none());
        assert!(args.get("image_base64s").is_none());
    }

    #[test]
    fn cached_images_prompt_lists_latest_first_with_paths() {
        let prompt = cached_user_images_prompt(&[
            cached_image("data/chat_images/new.png"),
            cached_image("data/chat_images/old.png"),
        ]);

        assert!(prompt.contains("1. `data/chat_images/new.png`"), "{prompt}");
        assert!(prompt.contains("2. `data/chat_images/old.png`"), "{prompt}");
        assert!(prompt.contains("[会话图片缓存]"), "{prompt}");
        assert!(prompt.contains("image_paths"), "{prompt}");
        assert!(prompt.contains("第 2 张"), "{prompt}");
    }

    #[test]
    fn retake_request_is_forced_to_generate() {
        for text in [
            "没有，而且你没拍好",
            "重拍一张",
            "重新拍",
            "这张不行，再拍一张",
            "刚才那张拍糊了",
            "上次那张没拍好，重来",
        ] {
            assert!(wants_retake(text), "{text}");
            assert_eq!(
                forced_image_tool(text, false),
                Some("comfyui_generate_image"),
                "{text}"
            );
        }
        // 明确拒绝、或说的是用户自己拍的照片，不要强行生图。
        for text in ["别拍了", "不要重拍", "我拍得不好", "我拍的那张不发了"] {
            assert!(!wants_retake(text), "{text}");
            assert_ne!(
                forced_image_tool(text, false),
                Some("comfyui_generate_image"),
                "{text}"
            );
        }
    }

    #[test]
    fn casual_view_request_is_forced_to_generate() {
        // 2026-12-13 真实翻车句：模型答应「这就给你拍」，但整轮没调工具。
        for text in [
            "宝宝，让我看你，看着更有感觉",
            "想看你",
            "让我看看你现在的样子",
            "发张图给我",
            "发我看看",
            "画给我看",
            "拍个照给我",
            "爆照",
        ] {
            assert!(wants_new_photo(text), "{text}");
            assert_eq!(
                forced_image_tool(text, false),
                Some("comfyui_generate_image"),
                "{text}"
            );
        }
    }

    #[test]
    fn follow_up_about_pending_photo_retries_generation() {
        // 生图失败/没画完后用户追问，必须重新调工具，而不是只用文字解释。
        for text in [
            "你弄的图呢",
            "图呢",
            "画好了吗",
            "还没画好吗",
            "图还没出来？",
            "拍好了没",
            "弄好了吗",
            "刚才那张图呢",
        ] {
            assert!(wants_pending_photo(text), "{text}");
            assert_eq!(
                forced_image_tool(text, false),
                Some("comfyui_generate_image"),
                "{text}"
            );
        }
        // 截图/屏幕和相册旧照不能被当成「重新画一张」。
        for text in [
            "截图呢",
            "手机屏幕的截图发我看看",
            "相册里那张图呢",
            "以前的旧照呢",
            "上次那张照片呢",
        ] {
            assert!(!wants_pending_photo(text), "{text}");
        }
        assert_eq!(forced_image_tool("相册里那张图呢", false), None);
        assert_eq!(forced_image_tool("上次那张照片呢", false), None);
        // 「还没画好」这类催图句即使带「上次」也说明上一张没画成，要继续画。
        assert_eq!(
            forced_image_tool("上次那张还没画好吗", false),
            Some("comfyui_generate_image")
        );
    }

    #[test]
    fn edit_request_requires_an_image() {
        assert!(wants_photo_edit("把这张照片换个背景"));
        assert_eq!(
            forced_image_tool("把这张照片换个背景", true),
            Some("comfyui_edit_image")
        );
        assert_eq!(forced_image_tool("把这张照片换个背景", false), None);
    }

    #[test]
    fn empty_expected_allows_all() {
        assert!(check_api_key(None, ""));
        assert!(check_api_key(Some("anything"), ""));
    }

    #[test]
    fn missing_provided_rejected() {
        assert!(!check_api_key(None, "secret"));
    }

    #[test]
    fn bare_key_matches() {
        assert!(check_api_key(Some("secret"), "secret"));
        assert!(!check_api_key(Some("wrong"), "secret"));
    }

    #[test]
    fn bearer_prefix_matches() {
        assert!(check_api_key(Some("Bearer secret"), "secret"));
        assert!(!check_api_key(Some("Bearer wrong"), "secret"));
    }

    #[test]
    fn whitespace_trimmed_after_bearer() {
        assert!(check_api_key(Some("Bearer  secret "), "secret"));
    }

    #[test]
    fn health_json_has_expected_fields() {
        let v = build_health_json("1.2.3", 42, 5, 2);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["version"], "1.2.3");
        assert_eq!(v["uptime_secs"], 42);
        assert_eq!(v["plugins_loaded"], 5);
        assert_eq!(v["agent_loops_total"], 2);
    }

    #[test]
    fn presence_follows_real_signals() {
        let p = AgentPresence::new();
        // 模型通道没装配成功 → 离线。
        let s = p.snapshot(false);
        assert!(!s.online);
        assert_eq!(s.status, "offline");
        assert_eq!(s.detail, "模型通道未就绪");

        // 通道就绪且还没请求过 → 在线（不是 busy）。
        let s = p.snapshot(true);
        assert!(s.online);
        assert_eq!(s.status, "online");
        assert_eq!(s.last_seen_secs, None);

        // 一轮正在处理 → busy。
        p.begin_turn();
        let s = p.snapshot(true);
        assert!(s.busy);
        assert_eq!(s.status, "busy");
        p.finish_ok();
        let s = p.snapshot(true);
        assert!(s.online);
        assert!(!s.busy);
        assert_eq!(s.last_seen_secs, Some(0));

        // 连续失败到阈值 → 离线，并带上原因。
        for _ in 0..PRESENCE_FAILURE_LIMIT {
            p.begin_turn();
            p.finish_err("连接超时");
        }
        let s = p.snapshot(true);
        assert!(!s.online);
        assert_eq!(s.status, "offline");
        assert!(s.detail.contains("连接超时"));

        // 成功一次立刻恢复。
        p.begin_turn();
        p.finish_ok();
        let s = p.snapshot(true);
        assert!(s.online);
        assert!(s.detail.is_empty());
    }

    #[test]
    fn truncate_chars_keeps_char_boundaries() {
        assert_eq!(truncate_chars("齐悦在线", 2), "齐悦…");
        assert_eq!(truncate_chars("ok", 10), "ok");
    }

    #[test]
    fn auth_exempt_paths() {
        assert!(super::is_auth_exempt_path("/api/health"));
        assert!(super::is_auth_exempt_path("/ui/config"));
        assert!(super::is_auth_exempt_path("/config"));
        assert!(!super::is_auth_exempt_path("/api/plugin-config"));
        assert!(!super::is_auth_exempt_path("/api/plugin-config/demo"));
        assert!(!super::is_auth_exempt_path("/"));
    }

    #[test]
    fn normalize_peer_id_falls_back_to_default() {
        assert_eq!(normalize_peer_id(""), "web:default");
        assert_eq!(normalize_peer_id("   "), "web:default");
        assert_eq!(normalize_peer_id("用户张三"), "web:default");
        assert_eq!(normalize_peer_id("!!!/???"), "web:default");
    }

    #[test]
    fn normalize_peer_id_trims_and_keeps_allowed_chars() {
        assert_eq!(
            normalize_peer_id("  android:device-1_2.3  "),
            "android:device-1_2.3"
        );
        assert_eq!(normalize_peer_id("a b\tc\nd"), "abcd");
        assert_eq!(normalize_peer_id("tg:123@456"), "tg:123456");
    }

    #[test]
    fn normalize_peer_id_truncates_to_128_chars() {
        let raw = "a".repeat(200);
        let out = normalize_peer_id(&raw);
        assert_eq!(out.len(), 128);
        assert_eq!(out, "a".repeat(128));
        // 128 字符以内保持原样。
        let exact = "b".repeat(128);
        assert_eq!(normalize_peer_id(&exact), exact);
    }

    #[test]
    fn history_limit_defaults_and_caps() {
        assert_eq!(clamp_history_limit(None), 50);
        assert_eq!(clamp_history_limit(Some(10)), 10);
        assert_eq!(clamp_history_limit(Some(0)), 1);
        assert_eq!(clamp_history_limit(Some(500)), 500);
        assert_eq!(clamp_history_limit(Some(10_000)), 500);
    }
}

#[cfg(test)]
mod plugin_config_api {
    use super::*;
    use actix_web::test;

    struct StubPlugin;

    impl Plugin for StubPlugin {
        fn info(&self) -> PluginInfo {
            PluginInfo {
                name: "stub-plugin".into(),
                version: "0.1.0".into(),
                description: "stub for config API tests".into(),
                author: "test".into(),
                min_host_version: "0.1.0".into(),
            }
        }

        fn start(&mut self, _ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
            Ok(())
        }

        fn stop(&mut self) {}

        fn config_schema(&self) -> Option<PluginConfigSchema> {
            Some(
                serde_json::from_value(serde_json::json!({
                    "version": 1,
                    "title": "Stub 配置",
                    "fields": {
                        "url": {"type": "string", "default": "http://127.0.0.1:9"},
                        "token": {"type": "string", "default": "", "secret": true},
                        "n": {"type": "int", "default": 1, "min": 0, "max": 10}
                    }
                }))
                .unwrap(),
            )
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bn-agent-api-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn test_state() -> web::Data<AppState> {
        let event_bus = EventBus::new().start();
        let tool_registry: Arc<Mutex<ToolRegistry>> = Arc::new(Mutex::new(ToolRegistry::new()));
        let plugin_dir = temp_dir("empty-plugins");
        let manager = PluginManager::new(
            event_bus.clone(),
            None,
            tool_registry.clone(),
            plugin_dir.to_string_lossy().to_string(),
            None,
        )
        .start();
        manager
            .send(plugin_manager::InsertTestPlugin(Box::new(StubPlugin)))
            .await
            .expect("insert stub plugin");

        web::Data::new(AppState {
            started_at: std::time::Instant::now(),
            plugin_manager: manager,
            event_bus,
            llm: None,
            tool_registry,
            snapshots: Arc::new(Mutex::new(Vec::new())),
            metrics_addr: None,
            token_usage_addr: None,
            retry_addr: None,
            voice_retry_addr: None,
            cancellation_addr: None,
            chat_store_addr: None,
            chat_store: None,
            agent_loop_addr: None,
            outbox: Arc::new(chat_outbox::ChatOutbox::new()),
            presence: Arc::new(AgentPresence::new()),
            recent_user_images: Arc::new(Mutex::new(std::collections::HashMap::new())),
        })
    }

    #[actix_rt::test]
    async fn agents_presence_endpoint_reflects_model_state() {
        let state = test_state().await;
        let app = test::init_service(
            actix_web::App::new().app_data(state.clone())
                .route("/api/agents", web::get().to(list_agents))
                .route("/api/agents/presence", web::get().to(agents_presence)),
        )
        .await;

        // test_state 里没有模型通道（llm: None）→ 必须报离线，而不是写死的 true。
        let resp = test::call_service(
            &app,
            test::TestRequest::get().uri("/api/agents/presence").to_request(),
        )
        .await;
        assert!(resp.status().is_success());
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["agents"][0]["id"], "yueyue");
        assert_eq!(body["agents"][0]["online"], false);
        assert_eq!(body["agents"][0]["status"], "offline");
        assert_eq!(body["agents"][0]["detail"], "模型通道未就绪");

        // 列表接口与状态接口口径一致。
        let resp = test::call_service(
            &app,
            test::TestRequest::get().uri("/api/agents").to_request(),
        )
        .await;
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["agents"][0]["online"], false);
        assert_eq!(body["agents"][0]["busy"], false);
    }

    #[actix_rt::test]
    async fn config_api_end_to_end() {
        let dir = temp_dir("config");
        // SAFETY: 本测试独占 PLUGIN_CONFIG_DIR（其他测试不读取该变量）。
        std::env::set_var("PLUGIN_CONFIG_DIR", &dir);

        let state = test_state().await;
        let app = test::init_service(
            actix_web::App::new().app_data(state.clone())
                .route("/ui/config", web::get().to(config_ui))
                .route("/config", web::get().to(config_ui))
                .route("/api/plugin-config", web::get().to(list_plugin_configs))
                .route("/api/plugin-config/{name}", web::get().to(get_plugin_config))
                .route(
                    "/api/plugin-config/{name}",
                    web::put().to(put_plugin_config),
                )
                .route(
                    "/api/plugin-config/{name}/reload",
                    web::post().to(reload_plugin_config),
                ),
        )
        .await;

        // 静态页面可访问且包含页面标题（不含任何 secret）。
        let resp = test::call_service(
            &app,
            test::TestRequest::get().uri("/ui/config").to_request(),
        )
        .await;
        assert!(resp.status().is_success());
        let body = test::read_body(resp).await;
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("插件配置"));
        assert!(!html.contains("s3cret"));

        // 列表包含桩插件，editable=true。
        let resp = test::call_service(
            &app,
            test::TestRequest::get().uri("/api/plugin-config").to_request(),
        )
        .await;
        assert!(resp.status().is_success());
        let list: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(list["plugins"][0]["name"], "stub-plugin");
        assert_eq!(list["plugins"][0]["title"], "Stub 配置");
        assert_eq!(list["plugins"][0]["editable"], true);
        assert_eq!(list["plugins"][0]["field_count"], 3);

        // 详情返回默认值，secret 为空字符串（没有配置时不打码）。
        let resp = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/api/plugin-config/stub-plugin")
                .to_request(),
        )
        .await;
        assert!(resp.status().is_success());
        let detail: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(detail["values"]["url"], "http://127.0.0.1:9");
        assert_eq!(detail["values"]["token"], "");
        assert_eq!(detail["values"]["n"], 1);

        // 非法值拒绝（超出范围），且不触发写盘。
        let resp = test::call_service(
            &app,
            test::TestRequest::put()
                .uri("/api/plugin-config/stub-plugin")
                .set_json(serde_json::json!({ "values": { "n": 99 } }))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
        let err: serde_json::Value = test::read_body_json(resp).await;
        assert!(err["details"][0].as_str().unwrap().contains("n"));

        // 未知字段拒绝。
        let resp = test::call_service(
            &app,
            test::TestRequest::put()
                .uri("/api/plugin-config/stub-plugin")
                .set_json(serde_json::json!({ "values": { "nope": true } }))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);

        // 合法保存会写盘并触发 reload；桩插件没有动态库路径 → reload 失败，
        // 配置必须回滚（文件被删除），响应明确说明。
        let resp = test::call_service(
            &app,
            test::TestRequest::put()
                .uri("/api/plugin-config/stub-plugin")
                .set_json(serde_json::json!({
                    "values": { "url": "http://new:1", "n": 5, "token": "s3cret" }
                }))
                .to_request(),
        )
        .await;
        assert_eq!(
            resp.status(),
            actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["status"], "reload_failed");
        assert_eq!(body["config_rolled_back"], true);
        assert!(!dir.join("stub-plugin.json").exists());

        // 未知插件：GET / reload 均为 404。
        let resp = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/api/plugin-config/nope-plugin")
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::NOT_FOUND);

        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/plugin-config/nope-plugin/reload")
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::NOT_FOUND);

        std::env::remove_var("PLUGIN_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
