//! call-livekit-plugin — BN_agent 的 LiveKit 通话后端。
//!
//! 通过宿主 `/api/plugin/call-livekit-plugin/<action>` 暴露：
//! - `POST start`  `{userID, mediaType, identity?, peer_id}` → 建房 + 参与方 token + 内置 agent 进房
//! - `POST end`    `{room}` → 删除房间
//! - `GET  health` → LiveKit 连通性与配置状态
//! - `GET  rooms`  → 当前房间列表（调试/验收用）
//!
//! 浏览器通话页由 main-app 的 `/call` 路由提供（插件 API 只能返回纯文本 body，
//! 无法设置 `text/html`，因此页面放在 main-app 静态路由里）。

pub mod agent;
mod answer;
pub mod breath;
pub mod config;
mod jpeg;
mod jwt;
mod livekit;
pub mod voice;

pub use config::{CallConfig, PLUGIN_NAME};

use agent::{AgentBackend, AgentRun, CallSession, LogFn};
use livekit::LiveKitAdmin;
use plugin_interface::*;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

/// 收到挂断信号后，留给 agent 收尾（等最后一句、关房、回写记录）的时间；
/// 超过就强杀任务，免得一个卡住的通话把房间一直占着。
const ABORT_GRACE: Duration = Duration::from_secs(25);

// ── 共享状态 ────────────────────────────────────────────────────────────────

struct SharedState {
    runtime: Runtime,
    config: CallConfig,
    admin: LiveKitAdmin,
    logger: PluginLogger,
    /// 通话房间 → 后台 agent 任务。`end` 时通过它通知 agent 退出。
    agents: std::sync::Mutex<HashMap<String, oneshot::Sender<()>>>,
    /// 悦悦主动拨出、还没被手机取走的来电邀请。
    invites: std::sync::Mutex<Vec<PendingInvite>>,
    /// 最近几次拒接她对用户说的原话（最新的在前，最多 [`RECENT_DECLINE_KEEP`] 条）。
    /// 决策时喂回模型，逼它换说法——不然同一个情境她能连着说一模一样的一句。
    recent_declines: std::sync::Mutex<Vec<String>>,
    /// 上一次拒接：同一个人短时间内再拨同一种通话，就当手机静音了，只响不接。
    last_decline: std::sync::Mutex<Option<answer::DeclineMark>>,
}

impl SharedState {
    /// 把宿主 `PluginLogger` 包装成可跨线程调用的日志函数，交给 agent 任务。
    fn log_fn(&self) -> LogFn {
        let logger = self.logger.clone();
        LogFn(Arc::new(move |warn, msg| {
            if warn {
                logger.warn(msg);
            } else {
                logger.info(msg);
            }
        }))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn json_resp(status: u16, value: Value) -> (u16, String) {
    (status, value.to_string())
}

fn error_resp(status: u16, message: impl Into<String>) -> (u16, String) {
    json_resp(status, json!({ "error": message.into() }))
}

// ── 请求类型 ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct StartRequest {
    #[serde(rename = "userID", alias = "user_id", alias = "userId", default)]
    user_id: String,
    #[serde(rename = "mediaType", alias = "media_type", default)]
    media_type: Option<String>,
    #[serde(default)]
    identity: Option<String>,
    #[serde(rename = "peerID", alias = "peer_id", alias = "peerId", default)]
    peer_id: Option<String>,
    #[serde(rename = "userName", alias = "user_name", alias = "userName", default)]
    user_name: Option<String>,
    /// 客户端带过来的最近对话，供接听决策参考。
    #[serde(default)]
    history: Vec<answer::HistoryLine>,
}

#[derive(Debug, Deserialize)]
struct EndRequest {
    #[serde(default)]
    room: String,
}

fn parse_body<T: for<'de> Deserialize<'de>>(body: Option<&str>) -> Result<T, (u16, String)> {
    let raw = body.unwrap_or("").trim();
    if raw.is_empty() {
        return Err(error_resp(400, "请求体不能为空，需要 JSON"));
    }
    serde_json::from_str(raw).map_err(|e| error_resp(400, format!("JSON 解析失败：{e}")))
}

/// 校验并生成 (room, identity, media_type)。抽成纯函数便于单测。
fn resolve_start(
    config: &CallConfig,
    request: &StartRequest,
    timestamp_ms: u64,
) -> Result<(String, String, String), (u16, String)> {
    let user_id = request.user_id.trim();
    if user_id.is_empty() {
        return Err(error_resp(400, "userID 不能为空"));
    }
    if user_id.chars().count() > 128 {
        return Err(error_resp(400, "userID 过长（最多 128 字符）"));
    }

    let media_type = match request.media_type.as_deref() {
        Some(raw) => config::normalize_media_type(raw)
            .ok_or_else(|| error_resp(400, "mediaType 只能是 audio 或 video"))?,
        None => config.default_media_type.clone(),
    };

    let safe_user = config::sanitize_component(user_id);
    let identity = request
        .identity
        .as_deref()
        .map(config::sanitize_component)
        .filter(|s| !s.is_empty() && s != "user")
        .unwrap_or_else(|| format!("user-{safe_user}"));

    let room = format!("{}{}-{}", config.room_prefix, safe_user, timestamp_ms);
    Ok((room, identity, media_type))
}

// ── agent 进房 ──────────────────────────────────────────────────────────────

/// `peer_id` 归一化：与主后端 `normalize_peer_id` 同口径（trim → 只留
/// `[A-Za-z0-9_.:-]` → ≤128 字符 → 空则回退 `android:yueyue`）。
fn normalize_peer_id(raw: Option<&str>) -> String {
    normalize_peer_id_opt(raw).unwrap_or_else(|| "android:yueyue".to_string())
}

fn normalize_peer_id_opt(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        .take(128)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn default_user_name(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("苏雨")
        .to_string()
}

/// 以 agent 身份进同一房间并启动接话循环（阻塞到 `Room::connect` 返回）。
fn join_agent(
    state: Arc<SharedState>,
    room: &str,
    peer_id: &str,
    user_name: &str,
    outgoing: bool,
) -> Result<(), String> {
    let identity = agent::agent_identity(room);
    let token = jwt::sign_token(
        &state.config.api_key,
        &state.config.api_secret,
        &identity,
        jwt::agent_grants(room),
        state.config.token_ttl_secs,
    )?;

    let session = Arc::new(
        CallSession::new(
            room.to_string(),
            normalize_peer_id(Some(peer_id)),
            default_user_name(Some(user_name)),
            AgentBackend::from_config(
                &state.config,
                format!("{}/api/chat", state.config.backend_url),
                format!("{}/api/chat/append", state.config.backend_url),
                format!("{}/api/tools/call", state.config.backend_url),
            ),
            state.log_fn(),
        )
        .with_voice_fx(&state.config),
    );
    let stop = Arc::new(tokio::sync::Notify::new());
    let run = AgentRun {
        login_url: state.config.signaling_url.clone(),
        token,
        session: session.clone(),
        stop: stop.clone(),
        outgoing,
        ring_timeout: outgoing.then(|| Duration::from_secs(state.config.outgoing_ring_secs)),
    };

    // 宿主回调是同步的：进房结果通过 std 通道回传，`end` 通过 oneshot 通知退出。
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    state
        .agents
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(room.to_string(), stop_tx);

    let room_name = room.to_string();
    let cleanup_state = state.clone();
    let cleanup_room = room_name.clone();
    let abort_handle = state.runtime.spawn({
        let room_name = room_name.clone();
        async move {
            match run.drive(Some(ready_tx)).await {
                Ok(()) => log::info!("[{room_name}] agent 通话结束"),
                Err(e) => log::warn!("[{room_name}] agent 异常退出：{e}"),
            }
            // 这通结束后必须把自己从表里摘掉：`agents` 非空意味着「正在通话」，
            // 残留会让后面每一通来电都被判成占线而拒接。
            cleanup_state
                .agents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&cleanup_room);
            // 自己拨出去、没人接的那种，房间得自己删（呼出/拒接由客户端那边删）。
            if outgoing {
                let _ = cleanup_state.admin.delete_room(&cleanup_room).await;
            }
        }
    });
    // 挂断信号：先让 agent 自己收尾（回写通话记录、关房），拖太久才强杀。
    state.runtime.spawn(async move {
        let _ = stop_rx.await;
        log::info!("[{room_name}] 收到挂断信号，结束 agent");
        stop.notify_one();
        tokio::time::sleep(ABORT_GRACE).await;
        log::warn!("[{room_name}] 收尾超时，强制结束 agent");
        abort_handle.abort();
    });

    match ready_rx.recv_timeout(Duration::from_secs(20)) {
        Ok(Ok(())) => {
            state.logger.info(format!(
                "悦悦已进房 {room}（peer_id={}）",
                session.peer_id()
            ));
            Ok(())
        }
        Ok(Err(e)) => {
            state
                .agents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(room);
            Err(e)
        }
        Err(_) => {
            state
                .agents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(room);
            Err("agent 进房超时（20 秒）".to_string())
        }
    }
}

// ── 主动来电（悦悦打给用户）─────────────────────────────────────────────────
//
// 手机端没有推送通道，只能前台轮询 `GET /incoming`。所以「她打给你」拆成两步：
//   1. `/outgoing`（或 `call_user` 工具）建房 + 给用户签 token，放进 pending 队列；
//   2. 手机轮询到来电、响铃，取走后 agent 才进房 —— 没人取走就不会占着房间。
// 对方没接：客户端点「拒绝」走 `/decline`；一直不点就等 `outgoing_ring_secs` 自己挂。

/// 一条待接来电。`created_ms` 用来丢弃过期邀请（手机一直没在轮询）。
#[derive(Clone)]
struct PendingInvite {
    room: String,
    token: String,
    identity: String,
    media_type: String,
    peer_id: String,
    created_ms: u64,
}

/// 邀请在队列里最多待多久：超过说明手机根本没来取，直接作废。
const INVITE_TTL_MS: u64 = 60_000;

/// 记住最近几条拒接话术，喂回模型做「换个说法」提示。
const RECENT_DECLINE_KEEP: usize = 5;

impl PendingInvite {
    fn to_json(&self, state: &SharedState) -> Value {
        json!({
            "url": state.config.livekit_url,
            "urlLocal": state.config.livekit_url_local,
            "token": self.token,
            "room": self.room,
            "identity": self.identity,
            "mediaType": self.media_type,
            "expiresInSecs": state.config.token_ttl_secs,
            "peerId": self.peer_id,
        })
    }
}

/// 清掉过期邀请并返回它们的房间名：手机没来取（应用退后台/被杀）时，
/// 邀请作废的同时要把它对应的空房间一起删掉，别等 LiveKit 的 5 分钟空房超时。
/// 调用方在锁外拿着返回值删房（避免持锁做网络请求）。
fn collect_expired(queue: &mut Vec<PendingInvite>) -> Vec<PendingInvite> {
    let now = now_ms();
    let (expired, alive): (Vec<PendingInvite>, Vec<PendingInvite>) = queue
        .drain(..)
        .partition(|i| now.saturating_sub(i.created_ms) >= INVITE_TTL_MS);
    *queue = alive;
    expired
}

/// 建房 + 给用户签 token，并把邀请放进队列。调用方负责随后把房间删掉/交接。
fn create_invite(
    state: &SharedState,
    media_type: &str,
    peer_id: &str,
    user_identity: &str,
) -> Result<PendingInvite, String> {
    let media_type = config::normalize_media_type(media_type)
        .unwrap_or_else(|| state.config.default_media_type.clone());
    let timestamp = now_ms();
    let room = format!("{}back-{timestamp}", state.config.room_prefix);

    let metadata = json!({
        "userID": "android",
        "identity": user_identity,
        "mediaType": media_type,
        "direction": "outgoing",
    })
    .to_string();
    state
        .runtime
        .block_on(state.admin.create_room(
            &room,
            state.config.empty_timeout_secs,
            &metadata,
        ))
        .map_err(|e| format!("创建房间 {room} 失败：{e}"))?;

    let token = jwt::sign_token(
        &state.config.api_key,
        &state.config.api_secret,
        user_identity,
        jwt::participant_grants(&room),
        state.config.token_ttl_secs,
    )
    .map_err(|e| format!("签发 token 失败：{e}"))?;

    let invite = PendingInvite {
        room,
        token,
        identity: user_identity.to_string(),
        media_type,
        peer_id: normalize_peer_id(Some(peer_id)),
        created_ms: timestamp,
    };
    let expired = {
        let mut queue = state.invites.lock().unwrap_or_else(|e| e.into_inner());
        let expired = collect_expired(&mut queue);
        queue.push(invite.clone());
        expired
    };
    for stale in &expired {
        let _ = state.runtime.block_on(state.admin.delete_room(&stale.room));
        state
            .logger
            .info(format!("来电邀请 {} 过期无人接，房间已删除", stale.room));
    }
    state.logger.info(format!(
        "悦悦拨出去（{}）：房间 {}，等对方接",
        invite.media_type, invite.room
    ));
    Ok(invite)
}

/// 取走一条待接来电（手机端轮询即消费）。`want` 为空表示「随便哪条」。
fn take_invite(state: &SharedState, want: Option<&str>) -> Option<PendingInvite> {
    let (expired, picked) = {
        let mut queue = state.invites.lock().unwrap_or_else(|e| e.into_inner());
        let expired = collect_expired(&mut queue);
        let picked = match want {
            Some(room) if !room.is_empty() => queue
                .iter()
                .position(|i| i.room == room)
                .map(|pos| queue.remove(pos)),
            _ if queue.is_empty() => None,
            _ => Some(queue.remove(0)),
        };
        (expired, picked)
    };
    // 过期邀请的房间在锁外删。
    for stale in &expired {
        let _ = state.runtime.block_on(state.admin.delete_room(&stale.room));
        state
            .logger
            .info(format!("来电邀请 {} 过期无人接，房间已删除", stale.room));
    }
    picked
}

// ── API 实现 ────────────────────────────────────────────────────────────────

#[derive(Clone, Default)]
pub struct CallApi {
    state: Arc<Mutex<Option<Arc<SharedState>>>>,
}

impl CallApi {
    pub fn new() -> Self {
        Self::default()
    }

    fn set_state(&self, state: Option<Arc<SharedState>>) {
        *self.state.lock() = state;
    }

    fn current(&self) -> Option<Arc<SharedState>> {
        self.state.lock().clone()
    }

    fn handle_start(&self, state: Arc<SharedState>, body: Option<&str>) -> (u16, String) {
        let request: StartRequest = match parse_body(body) {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let (room, identity, media_type) = match resolve_start(&state.config, &request, now_ms()) {
            Ok(v) => v,
            Err(resp) => return resp,
        };

        // 通话和文字聊天必须落在同一个 peer 上。Android 端一直会带
        // `android:<conversationId>`；如果这里静默回退到 android:yueyue，
        // 从别的会话发起通话就会切到另一份历史，表现成「不是同一个人」。
        let peer_key = match normalize_peer_id_opt(request.peer_id.as_deref()) {
            Some(peer) => peer,
            None if request.user_id.trim() == "android" => {
                return error_resp(400, "Android 通话缺少 peer_id，拒绝猜测会话");
            }
            None => format!("web:{}", config::sanitize_component(request.user_id.trim())),
        };

        let room_metadata = json!({
            "userID": request.user_id.trim(),
            "identity": identity.clone(),
            "mediaType": media_type.clone(),
            "peerId": peer_key.clone(),
        })
        .to_string();

        match state.runtime.block_on(state.admin.create_room(
            &room,
            state.config.empty_timeout_secs,
            &room_metadata,
        )) {
            Ok(_) => {}
            Err(e) => {
                state.logger.error(format!("创建房间 {room} 失败：{e}"));
                return error_resp(502, format!("创建房间失败：{e}"));
            }
        }

        let token = match jwt::sign_token(
            &state.config.api_key,
            &state.config.api_secret,
            &identity,
            jwt::participant_grants(&room),
            state.config.token_ttl_secs,
        ) {
            Ok(token) => token,
            Err(e) => {
                state.logger.error(format!("签发 token 失败：{e}"));
                return error_resp(500, format!("签发 token 失败：{e}"));
            }
        };

        // ── 先问她接不接 ──────────────────────────────────────────────
        // 建房 → 签 token → 决策 → 接了才把 agent 拉进来。
        // 拒接就把刚建好的房间删掉，不给客户端返回值（token 随之作废）。
        let busy = !state
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        let now = SystemTime::now();
        // 刚被拒又立刻打回来：不再问她、也不再编一句新话——手机已经静音了。
        let silent_repeat = {
            let last = state
                .last_decline
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            answer::is_repeat_redial(
                last.as_ref(),
                &peer_key,
                &media_type,
                now,
                state.config.redial_cooldown_secs,
            )
        };
        let recent_replies = state
            .recent_declines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let ctx = answer::CallContext {
            media_type: &media_type,
            user_name: request.user_name.as_deref().unwrap_or(""),
            history: &request.history,
            busy,
            recent_replies: &recent_replies,
        };
        let decision = if silent_repeat {
            answer::Decision::Decline {
                reason: format!(
                    "{} 秒内重复拨打同一通（手机已静音）",
                    state.config.redial_cooldown_secs
                ),
                reply: String::new(),
            }
        } else {
            answer::decide_with(&state.config, &ctx, now, |hint| {
                state
                    .runtime
                    .block_on(answer::ask_llm(&state.config, &ctx, now, hint))
            })
        };
        let ring_ms = match decision {
            answer::Decision::Decline { reason, reply } => {
                if reply.trim().is_empty() {
                    state.logger.info(format!(
                        "悦悦没接 {room}（{media_type}）：{reason}｜不再回话（上下文 {} 条）",
                        request.history.len()
                    ));
                } else {
                    state.logger.info(format!(
                        "悦悦拒接 {room}（{media_type}）：{reason}｜回复：{reply}（上下文 {} 条）",
                        request.history.len()
                    ));
                }
                {
                    // 记住这句，下次拒接时让模型避开同样的说法。
                    let mut recent = state
                        .recent_declines
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if !reply.trim().is_empty() {
                        recent.insert(0, reply.trim().to_string());
                        recent.truncate(RECENT_DECLINE_KEEP);
                    }
                }
                {
                    // 拒接时间点决定冷却窗：连拨会不断刷新，等于一直静音。
                    let mut last = state
                        .last_decline
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *last = Some(answer::DeclineMark {
                        peer: peer_key.clone(),
                        media_type: media_type.clone(),
                        at: now,
                    });
                }
                if let Err(e) = state.runtime.block_on(state.admin.delete_room(&room)) {
                    if !e.is_not_found() {
                        state
                            .logger
                            .warn(format!("拒接后删除房间 {room} 失败：{e}"));
                    }
                }
                return json_resp(
                    200,
                    json!({
                        "answered": false,
                        "reason": reason,
                        "reply": reply,
                        "room": room,
                        "identity": identity,
                        "peerId": peer_key,
                        "mediaType": media_type,
                        "url": state.config.livekit_url,
                        "urlLocal": state.config.livekit_url_local,
                        "agent": { "name": state.config.agent_name, "joined": false },
                        "answerPolicy": state.config.answer_policy.as_str(),
                    }),
                );
            }
            answer::Decision::Accept { ring_ms, note } => {
                state.logger.info(format!(
                    "悦悦接听 {room}（{media_type}，响铃 {ring_ms}ms）：{note}（上下文 {} 条）",
                    request.history.len()
                ));
                // 接了就不再是「静音状态」，下一通重新问她。
                *state
                    .last_decline
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                ring_ms
            }
        };
        // 接之前先「响」一会儿：她也要拿起手机，不是机器人秒接。
        if ring_ms > 0 {
            state.runtime.block_on(async {
                tokio::time::sleep(Duration::from_millis(ring_ms)).await;
            });
        }

        let mut agent_info = json!({
            "name": state.config.agent_name,
            "joined": false,
        });
        if state.config.backend_agent_enabled && state.config.credentials_ok() {
            match join_agent(
                state.clone(),
                &room,
                &peer_key,
                request.user_name.as_deref().unwrap_or(""),
                false,
            ) {
                Ok(()) => {
                    agent_info["joined"] = json!(true);
                }
                Err(e) => {
                    state
                        .logger
                        .warn(format!("悦悦进房失败（房间 {room} 仍可用，但不接话）：{e}"));
                    agent_info["warning"] = json!(e);
                }
            }
        } else if !state.config.backend_agent_enabled {
            agent_info["disabled"] = json!(true);
        }

        json_resp(
            200,
            json!({
                "answered": true,
                "ringMs": ring_ms,
                "url": state.config.livekit_url,
                "urlLocal": state.config.livekit_url_local,
                "token": token,
                "room": room,
                "identity": identity,
                "peerId": peer_key,
                "mediaType": media_type,
                "agent": agent_info,
                "iceServers": state.config.ice_server_objects(),
                "expiresInSecs": state.config.token_ttl_secs,
                "answerPolicy": state.config.answer_policy.as_str(),
            }),
        )
    }

    /// 结束房间内的 agent 任务（挂断 / 删除房间时调用）。
    fn stop_agent(&self, state: &SharedState, room: &str) {
        if let Some(tx) = state
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(room)
        {
            let _ = tx.send(());
        }
    }

    /// 悦悦主动拨出：建房 + 给用户签 token，邀请挂进队列等手机来取。
    fn handle_outgoing(&self, state: &SharedState, body: Option<&str>) -> (u16, String) {
        let request: StartRequest = match parse_body(body) {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let media_type = request
            .media_type
            .as_deref()
            .unwrap_or(&state.config.default_media_type);
        let peer_id = normalize_peer_id(request.peer_id.as_deref());
        let raw_user = request.user_id.trim();
        let safe_user = if raw_user.is_empty() {
            "android".to_string()
        } else {
            config::sanitize_component(raw_user)
        };
        let identity = format!("user-{safe_user}");
        match create_invite(state, media_type, &peer_id, &identity) {
            Ok(invite) => json_resp(200, json!({ "invite": invite.to_json(state) })),
            Err(e) => {
                state.logger.error(e.clone());
                error_resp(502, e)
            }
        }
    }

    /// 手机轮询来电。取走即消费 —— 同一个邀请不会被响两次。
    fn handle_incoming(&self, state: Arc<SharedState>, query: Option<&str>) -> (u16, String) {
        let want = query
            .unwrap_or("")
            .split('&')
            .find_map(|kv| kv.strip_prefix("room="))
            .map(|v| {
                v.replace("%3A", ":").replace("%3a", ":").replace("%2D", "-")
            });
        let Some(invite) = take_invite(&state, want.as_deref()) else {
            return json_resp(200, json!({ "invite": null }));
        };
        // 来电已经被手机拿到（准备响铃），这会儿才让悦悦进房等着接话。
        let room = invite.room.clone();
        let peer_id = invite.peer_id.clone();
        let st = state.clone();
        std::thread::spawn(move || {
            if let Err(e) = join_agent(st.clone(), &room, &peer_id, "", true) {
                st.logger.warn(format!("主叫进房失败（{room}）：{e}"));
                let _ = st.runtime.block_on(st.admin.delete_room(&room));
            }
        });
        json_resp(200, json!({ "invite": invite.to_json(&state) }))
    }

    /// 用户拒接：停掉 agent、删房，别留空房间。
    fn handle_decline(&self, state: &SharedState, body: Option<&str>) -> (u16, String) {
        let request: EndRequest = match parse_body(body) {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let room = request.room.trim();
        if room.is_empty() {
            return error_resp(400, "room 不能为空");
        }
        state
            .invites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|i| i.room != room);
        self.stop_agent(state, room);
        let _ = state.runtime.block_on(state.admin.delete_room(room));
        state.logger.info(format!("用户拒接了来电 {room}"));
        json_resp(200, json!({ "status": "declined", "room": room }))
    }

    fn handle_end(&self, state: &SharedState, body: Option<&str>) -> (u16, String) {
        let request: EndRequest = match parse_body(body) {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let room = request.room.trim();
        if room.is_empty() {
            return error_resp(400, "room 不能为空");
        }

        self.stop_agent(state, room);
        match state.runtime.block_on(state.admin.delete_room(room)) {
            Ok(_) => json_resp(
                200,
                json!({ "status": "deleted", "room": room, "deleted": true }),
            ),
            Err(e) if e.is_not_found() => {
                state
                    .logger
                    .info(format!("删除房间 {room}：房间不存在，按已删除处理"));
                json_resp(
                    200,
                    json!({ "status": "ok", "room": room, "deleted": false }),
                )
            }
            Err(e) => {
                state.logger.error(format!("删除房间 {room} 失败：{e}"));
                error_resp(502, format!("删除房间失败：{e}"))
            }
        }
    }

    fn handle_health(&self, state: &SharedState) -> (u16, String) {
        match state.runtime.block_on(state.admin.list_rooms()) {
            Ok(rooms) => json_resp(
                200,
                json!({
                    "status": "ok",
                    "livekit": true,
                    "apiUrl": state.admin.api_url(),
                    "url": state.config.livekit_url,
                    "urlLocal": state.config.livekit_url_local,
                    "agentName": state.config.agent_name,
                    "agentEnabled": state.config.backend_agent_enabled,
                    "signalingUrl": state.config.signaling_url,
                    "configured": state.config.credentials_ok(),
                    "rooms": rooms.len(),
                    "activeAgents": state.agents.lock().unwrap_or_else(|e| e.into_inner()).len(),
                    "pendingInvites": state.invites.lock().unwrap_or_else(|e| e.into_inner()).len(),
                    "answerPolicy": state.config.answer_policy.as_str(),
                    "quietHours": state.config.quiet_hours,
                }),
            ),
            Err(e) => {
                state.logger.warn(format!("LiveKit 健康检查失败：{e}"));
                json_resp(
                    503,
                    json!({
                        "status": "error",
                        "livekit": false,
                        "apiUrl": state.admin.api_url(),
                        "url": state.config.livekit_url,
                        "agentName": state.config.agent_name,
                        "configured": state.config.credentials_ok(),
                        "error": e.to_string(),
                    }),
                )
            }
        }
    }

    fn handle_rooms(&self, state: &SharedState) -> (u16, String) {
        match state.runtime.block_on(state.admin.list_rooms()) {
            Ok(rooms) => {
                let rooms: Vec<Value> = rooms
                    .iter()
                    .map(|room| {
                        json!({
                            "name": room.get("name").cloned().unwrap_or(Value::Null),
                            "sid": room.get("sid").cloned().unwrap_or(Value::Null),
                            "numParticipants": room
                                .get("numParticipants")
                                .or_else(|| room.get("num_participants"))
                                .cloned()
                                .unwrap_or(json!(0)),
                            "creationTime": room
                                .get("creationTime")
                                .or_else(|| room.get("creation_time"))
                                .cloned()
                                .unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                json_resp(200, json!({ "rooms": rooms }))
            }
            Err(e) => error_resp(502, format!("获取房间列表失败：{e}")),
        }
    }
}

impl PluginApi for CallApi {
    fn handle_api(&self, method: &str, path: &str, body: Option<&str>) -> Option<(u16, String)> {
        let action = path.split('?').next().unwrap_or("").trim_matches('/');
        let Some(state) = self.current() else {
            return Some(error_resp(503, "call 插件尚未启动（配置加载失败或未加载）"));
        };

        match (method, action) {
            ("POST", "start") => Some(self.handle_start(state.clone(), body)),
            ("POST", "end") => Some(self.handle_end(&state, body)),
            ("POST", "outgoing") => Some(self.handle_outgoing(&state, body)),
            ("POST", "decline") => Some(self.handle_decline(&state, body)),
            ("GET", "incoming") => {
                let query = path.split_once('?').map(|(_, q)| q);
                Some(self.handle_incoming(state.clone(), query))
            }
            ("GET", "health") | ("GET", "") => Some(self.handle_health(&state)),
            ("GET", "rooms") => Some(self.handle_rooms(&state)),
            // 客户端通话中会定期心跳；这里只需回 200，免得出 404 刷日志。
            ("POST", "heartbeat") => Some(json_resp(200, json!({ "status": "ok" }))),
            ("OPTIONS", _) => Some((204, String::new())),
            (m, a) => Some(error_resp(
                404,
                format!(
                    "未知接口：{m} /{a}（可用：POST start、POST end、POST outgoing、\
                     POST decline、POST heartbeat、GET incoming、GET health、GET rooms）"
                ),
            )),
        }
    }
}

// ── 工具：悦悦自己拨号 ──────────────────────────────────────────────────────

/// `call_user`：模型想给用户打电话时调用。只挂邀请，不直接进房 ——
/// 手机会在下一次轮询（≤4s）拿到并响铃，接了她才进房开口。
struct CallUserTool {
    api: CallApi,
}

impl ToolExecutor for CallUserTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "call_user".into(),
            description: "给用户打一通电话（语音或视频）。拨出去后他的手机会响铃，接通后你先开口，\
                          之后就是实时通话。只要他提到「打给我」「想听你的声音」「我们语音吧」\
                          「给我打个电话」，或者你自己想听听他的声音，就**直接调用这个工具拨号**；\
                          不要只在文字里说「那我打给你」却不拨 —— 那样他真的收不到电话。\
                          一次只拨一通，等他接了或拒了再考虑下一通。"
                .into(),
            internal: false,
            parameters: json!({
                "type": "object",
                "properties": {
                    "media_type": {
                        "type": "string",
                        "enum": ["audio", "video"],
                        "description": "audio = 语音，video = 视频；不填用默认"
                    }
                },
                "required": []
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let Some(state) = self.api.current() else {
            return ToolResult::err("通话插件还没启动");
        };
        // 已经有通话 / 已经有没被接的来电：不要再拨。否则通话中聊着聊着
        // 她又拨一通，手机上会莫名再响一次。
        let busy = !state
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        let ringing = !state
            .invites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        if busy || ringing {
            return ToolResult::err("已经有一通电话在进行/正在响铃了，不要重复拨号，直接在通话里说话就行");
        }
        let media = args
            .get("media_type")
            .and_then(|v| v.as_str())
            .unwrap_or(state.config.default_media_type.as_str());
        match create_invite(&state, media, "android:yueyue", "user-android") {
            Ok(invite) => ToolResult::ok(&format!(
                "电话拨出去了（{}通话，房间 {}），他的手机在响，等他接。",
                if invite.media_type == "video" {
                    "视频"
                } else {
                    "语音"
                },
                invite.room
            )),
            Err(e) => ToolResult::err(&e),
        }
    }
}

// ── 插件主体 ────────────────────────────────────────────────────────────────

pub struct CallLivekitPlugin {
    info: PluginInfo,
    api: CallApi,
}

impl CallLivekitPlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: PLUGIN_NAME.into(),
                version: "0.1.0".into(),
                description: "LiveKit 通话后端：创建房间、签发 token、内置悦悦直接进房，提供浏览器通话页所需接口".into(),
                author: "BN_agent".into(),
                min_host_version: "0.1.0".into(),
            },
            api: CallApi::new(),
        }
    }
}

impl Plugin for CallLivekitPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        let config = CallConfig::from_json(&ctx.config);
        ctx.logger.info(format!(
            "call-livekit-plugin 启动：url={} api={} agent={} prefix={} media={}",
            config.livekit_url,
            config.api_url,
            config.agent_name,
            config.room_prefix,
            config.default_media_type
        ));
        if !config.credentials_ok() {
            ctx.logger.warn(
                "LiveKit api_key/api_secret 为空：建房与 health 会失败，请在 WebUI 配置或设置 LIVEKIT_API_KEY / LIVEKIT_API_SECRET",
            );
        }

        let runtime = Runtime::new().map_err(|e| format!("创建 tokio runtime 失败：{e}"))?;
        let admin = LiveKitAdmin::new(&config);
        self.api.set_state(Some(Arc::new(SharedState {
            runtime,
            config,
            admin,
            logger: ctx.logger.clone(),
            agents: std::sync::Mutex::new(HashMap::new()),
            invites: std::sync::Mutex::new(Vec::new()),
            recent_declines: std::sync::Mutex::new(Vec::new()),
            last_decline: std::sync::Mutex::new(None),
        })));
        if let Some(ref registry) = ctx.tool_registry {
            registry.lock().register(Arc::new(CallUserTool {
                api: self.api.clone(),
            }));
            ctx.logger.info("registered tool: call_user");
        }
        ctx.logger.info(
            "call-livekit-plugin 启动完成 — API: POST /api/call/start, POST /api/call/end, \
             POST /api/call/outgoing, POST /api/call/decline, GET /api/call/incoming, \
             GET /api/call/health",
        );
        Ok(())
    }

    fn stop(&mut self) {
        self.api.set_state(None);
    }

    fn api_handler(&self) -> Option<&dyn PluginApi> {
        Some(&self.api)
    }

    fn config_schema(&self) -> Option<PluginConfigSchema> {
        serde_json::from_str::<PluginConfigSchema>(include_str!("../config_schema.json")).ok()
    }
}

// ── FFI ─────────────────────────────────────────────────────────────────────

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(CallLivekitPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_interface::config::merge_with_defaults;

    fn config() -> CallConfig {
        CallConfig::from_json(&json!({
            "api_key": "key",
            "api_secret": "secret",
            "room_prefix": "ai-call-",
            "default_media_type": "audio",
        }))
    }

    #[test]
    fn schema_parses_and_covers_runtime_fields() {
        let schema = CallLivekitPlugin::new()
            .config_schema()
            .expect("schema should parse");
        assert_eq!(schema.version, 1);
        for name in [
            "livekit_url",
            "livekit_url_local",
            "api_url",
            "api_key",
            "api_secret",
            "api_ca_cert",
            "agent_name",
            "room_prefix",
            "default_media_type",
            "ice_servers",
            "turn_username",
            "turn_password",
            "empty_timeout_secs",
            "token_ttl_secs",
        ] {
            assert!(schema.fields.contains_key(name), "missing field {name}");
        }
        assert!(schema.fields["api_key"].secret);
        assert!(schema.fields["api_secret"].secret);
        assert!(schema.fields["turn_password"].secret);
        assert!(!schema.fields["agent_name"].secret);
    }

    #[test]
    fn schema_defaults_match_runtime_defaults() {
        let schema = CallLivekitPlugin::new().config_schema().expect("schema");
        let merged = merge_with_defaults(&schema, &json!({}));
        let from_schema = CallConfig::from_json(&merged);
        assert_eq!(from_schema, CallConfig::default());
    }

    #[test]
    fn peer_id_normalization_matches_backend() {
        assert_eq!(normalize_peer_id(None), "android:yueyue");
        assert_eq!(normalize_peer_id(Some("  ")), "android:yueyue");
        assert_eq!(normalize_peer_id_opt(None), None);
        assert_eq!(normalize_peer_id_opt(Some("  ")), None);
        assert_eq!(
            normalize_peer_id(Some(" android:yueyue ")),
            "android:yueyue"
        );
        assert_eq!(normalize_peer_id(Some("a b!?")), "ab");
        let long = "x".repeat(300);
        assert_eq!(normalize_peer_id(Some(&long)).len(), 128);
    }

    #[test]
    fn user_name_defaults_to_su_yu() {
        assert_eq!(default_user_name(None), "苏雨");
        assert_eq!(default_user_name(Some("  ")), "苏雨");
        assert_eq!(default_user_name(Some(" 小雨 ")), "小雨");
    }

    #[test]
    fn resolve_start_builds_room_identity_and_media() {
        let cfg = config();
        let (room, identity, media) = resolve_start(
            &cfg,
            &StartRequest {
                user_id: "alice-01".into(),
                media_type: Some("video".into()),
                identity: None,
                peer_id: None,
                user_name: None,
                history: Vec::new(),
            },
            1_700_000_000_123,
        )
        .unwrap();
        assert_eq!(room, "ai-call-alice-01-1700000000123");
        assert_eq!(identity, "user-alice-01");
        assert_eq!(media, "video");
    }

    #[test]
    fn resolve_start_defaults_media_type_and_custom_identity() {
        let cfg = config();
        let (_, identity, media) = resolve_start(
            &cfg,
            &StartRequest {
                user_id: "bob".into(),
                media_type: None,
                identity: Some("phone-a".into()),
                peer_id: None,
                user_name: None,
                history: Vec::new(),
            },
            1,
        )
        .unwrap();
        assert_eq!(identity, "phone-a");
        assert_eq!(media, "audio");
    }

    #[test]
    fn resolve_start_rejects_bad_input() {
        let cfg = config();
        let cases = [("", None), ("   ", None), ("alice", Some("screen"))];
        for (user_id, media) in cases {
            let result = resolve_start(
                &cfg,
                &StartRequest {
                    user_id: user_id.into(),
                    media_type: media.map(str::to_string),
                    identity: None,
                    peer_id: None,
                    user_name: None,
                    history: Vec::new(),
                },
                1,
            );
            assert!(result.is_err(), "user_id={user_id:?}");
            assert_eq!(result.unwrap_err().0, 400);
        }
    }

    #[test]
    fn api_without_state_returns_503() {
        let api = CallApi::new();
        let (status, body) = api.handle_api("GET", "health", None).unwrap();
        assert_eq!(status, 503);
        assert!(body.contains("尚未启动"));
    }

    #[test]
    fn validation_errors_do_not_touch_network() {
        // 在独立 actix system 上创建 EventBus，拿到 PluginLogger 后 system 即可退出；
        // 校验路径不会写日志，logger 只需存在。
        let logger = {
            let system = actix_rt::System::new();
            system.block_on(async { PluginLogger::new(EventBus::new().start(), "test".into()) })
        };
        let runtime = Runtime::new().unwrap();
        let cfg = CallConfig::from_json(&json!({ "api_key": "k", "api_secret": "s" }));
        let api = CallApi::new();
        api.set_state(Some(Arc::new(SharedState {
            runtime,
            admin: LiveKitAdmin::new(&cfg),
            config: cfg,
            logger,
            agents: std::sync::Mutex::new(HashMap::new()),
            invites: std::sync::Mutex::new(Vec::new()),
            recent_declines: std::sync::Mutex::new(Vec::new()),
            last_decline: std::sync::Mutex::new(None),
        })));

        let (status, _) = api.handle_api("POST", "end", Some("{}")).unwrap();
        assert_eq!(status, 400);
        let (status, _) = api.handle_api("POST", "start", Some("{}")).unwrap();
        assert_eq!(status, 400);
        let (status, _) = api.handle_api("POST", "start", Some("not-json")).unwrap();
        assert_eq!(status, 400);
        let (status, _) = api.handle_api("GET", "nope", None).unwrap();
        assert_eq!(status, 404);
    }
}
