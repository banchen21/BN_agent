//! PipelineActor — orchestrates the UserMessage → LLM → tool-calling loop.
//!
//! ## Flow
//!
//! 1. Receive `HandleUserMessage` with user text + source.
//! 2. Check rate limit (via `RateLimitActor`).
//! 3. Generate request_id, register with `CancellationActor`.
//! 4. Refresh plugin snapshots.
//! 5. Collect tool definitions from `ToolRegistry`.
//! 6. Send `ChatRequest` to `RetryActor` (wraps `LlmActor` with retry+circuit-breaker).
//! 7. Record token usage (via `TokenUsageActor`) and metrics (via `MetricsActor`).
//! 8. If the response contains `tool_calls`, execute each tool.
//! 9. Broadcast the assistant reply via `BroadcastEvent`.

use actix::prelude::*;
use parking_lot::Mutex;
use plugin_interface::*;
use std::collections::HashMap;
use std::sync::Arc;

use crate::chat_store::{AppendJsonMessage, ChatStoreActor};
use crate::llm_actor::is_safety_refusal;
use crate::metrics_actor::{MetricsActor, RecordError, RecordLlmLatency, RecordToolCall};
use crate::plugin_manager::PluginManager;
use crate::rate_limit_actor::{CheckRateLimit, RateLimitActor};
use crate::retry_actor::{RetryActor, RetryChatRequest};
use crate::token_usage_actor::{CheckTokenBudget, RecordTokenUsage, TokenUsageActor};

const NO_PROACTIVE_MARKER: &str = "[NO_PROACTIVE]";

/// 主动开口时允许模型调用的工具。
///
/// 以前主动回合是 `allow_tools=false`，模型只能发文字，所以看起来「太死」。
/// 这里只放开「表达自己」相关的：现画照片、从相册挑旧照、发语音；
/// 设备控制、文件、命令这类有副作用的工具一律不开放，避免半夜自己乱动手机。
const PROACTIVE_TOOLS: &[&str] = &[
    "comfyui_generate_image",
    "album_browse",
    "album_view",
    "album_save",
    "send_photo",
    "send_generated",
    "send_voice",
];

/// 一轮生成最终有没有形成可投递的回复；主动插件用它决定是否提交额度/退避。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessOutcome {
    Sent,
    Skipped,
    Failed,
}

impl ProcessOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

/// 同一 peer 连续开自检的上限。模型可以「重画 → image.gen.complete → 自检 → 再重画」
/// 无限循环，每一轮都真跑一次 GPU。连续第 4 次完成时不再开自检，直接收尾。
const MAX_CONSECUTIVE_IMAGE_REVIEWS: u32 = 3;

/// 截断检索查询：只取用户这句话的前若干字符，避免把整段粘贴内容当查询。
/// 按 char 边界切分，保证中文不被截断成半个字符。
fn truncate_query(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars.min(text.len()));
    for (i, ch) in text.chars().enumerate() {
        if i >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

/// 记一次「生图完成」，返回该 peer 连续第几次。收到该 peer 的 user.message 时清零。
fn bump_image_review_streak(streak: &mut HashMap<String, u32>, peer_id: &str) -> u32 {
    let count = streak.entry(peer_id.to_string()).or_insert(0);
    *count += 1;
    *count
}

/// `chat.activity` 里「用户这一侧」的 peer。
///
/// Android / HTTP 的 `/api/chat` 用户回合不经过 `HandleUserMessage`，只能在心跳上判断：
/// `role=user` 才算用户开口，用来清零连续生图自检计数。空 peer 视为未知，返回 None。
fn chat_activity_user_peer(data: &serde_json::Value) -> Option<&str> {
    if data.get("role").and_then(|v| v.as_str()) != Some("user") {
        return None;
    }
    // 原样返回（不做 trim），必须和 image.gen.complete 里的 peer_id 完全一致才能命中。
    data.get("peer_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

/// 生图完成后的自检提示。
///
/// 手机端有 `assistant.image` 下行通道，所以走相册流程（album_save / send_generated）；
/// TG / 微信 / web 没有这条通道，必须把本地文件路径交给模型，让它调用当前平台的发送图片工具。
fn build_image_review_prompt(
    peer_id: &str,
    job_id: &str,
    prompt_hint: &str,
    staged_path: &str,
) -> String {
    if peer_id.starts_with("android:") {
        return format!(
            "（内部自检，不是对方说的话）你刚画的那张图（任务 {job_id}）好了，就附在这条消息里；\
             只有你自己看得到，对方还没收到，发不发由你决定。\n\
             先亲眼检查脸、手、身体比例、衣服、背景有没有崩坏、糊、多手多脚、奇怪文字，\
             以及跟你原本想画的（{prompt_hint}）差得远不远；不要凭提示词编造没看到的细节。\n\
             然后自己决定：\n\
             · 满意、要发给他 → 立刻 send_generated(job_id=\"{job_id}\")。\
               只说话不调它，对方什么也收不到。\n\
             · 想长期留下 → album_save(job_id=\"{job_id}\", caption=你看过之后写的一句描述)。\
               要发给对方再补 send_generated，不要用 send_photo：相册序号按文件名排，容易发成旧图。\n\
             · 有问题或不合适 → 什么都别发也别存，最多再 comfyui_generate_image 重画一次；\
               还不行就直接跟对方说这次没画好。\n\
             这张是你自己刚画的，不是对方发来的照片；不要说「图片已生成」这种系统口吻，\
             用一两句话自然地回。"
        );
    }

    let path_hint = if staged_path.trim().is_empty() {
        "（事件里没带本地路径，先去暂存区确认文件）".to_string()
    } else {
        staged_path.trim().to_string()
    };
    format!(
        "（内部自检，不是对方说的话）你刚画的那张图（任务 {job_id}）好了，就附在这条消息里。\n\
         先亲眼检查脸、手、身体比例、衣服、背景有没有崩坏、糊、多手多脚、奇怪文字，\
         以及跟你原本想画的（{prompt_hint}）差得远不远。\n\
         当前对话不在手机端，图不会自己送到对方，所以看完之后：\n\
         · 画面正常 → 调用当前平台的发送图片工具，把本地文件发出去（file_path=\"{path_hint}\"）：\
           当前是 Telegram 就用 tg_send_photo，微信就用 wechat_send_image，其它平台用该平台对应的发图工具；\
           要跟着图说的那一两句必须放进工具的 caption（tg_send_photo）或 text（wechat_send_image）参数里。\
           不要用 album_save / send_generated 代替发图，它们不会把图送到对方。\n\
         · 画面正常、也想长期留档 → 先 album_save(job_id=\"{job_id}\", caption=你看过之后写的一句描述) 收进相册，\
           之后用 send_photo(index=保存后告诉你的序号) 拿到本地 file_path，再用上面的平台工具发出去。\n\
         · 有问题或不合适 → 什么都别发也别存，最多再重新生成一次；\
           还不行就直接跟对方说今天画不出来。\n\
         发图本身算「直接发送」，之后单独写的正文可能不会下发，所以想说的话一定要随图放进 caption/text。\
         不要编造没看到的细节，不要说「图片已生成」这种系统口吻。"
    )
}

// ── Messages ─────────────────────────────────────────────────────────────────

/// Incoming user message from any source (IM plugin, HTTP, etc.).
#[derive(Message)]
#[rtype(result = "()")]
pub struct HandleUserMessage {
    pub text: String,
    pub source: String,
    pub user_name: String,
    pub peer_id: String,
}

// ── Actor ────────────────────────────────────────────────────────────────────

pub struct PipelineActor {
    retry_addr: Recipient<RetryChatRequest>,
    snapshot_refresher: Recipient<RefreshSnapshotsForQuery>,
    tool_registry: Arc<Mutex<ToolRegistry>>,
    snapshots: Arc<Mutex<Vec<String>>>,
    event_bus: Recipient<Event>,
    rate_limit_addr: Recipient<CheckRateLimit>,
    token_budget_addr: Recipient<CheckTokenBudget>,
    token_usage_addr: Recipient<RecordTokenUsage>,
    llm_latency_addr: Recipient<RecordLlmLatency>,
    tool_call_addr: Recipient<RecordToolCall>,
    error_addr: Recipient<RecordError>,
    store_addr: Recipient<AppendJsonMessage>,
    /// 图片下行时同步写一条「带图」的历史记录，手机端缓存丢了也能重进会话找回。
    chat_image_addr: Recipient<AppendChatImage>,
    /// 每个 peer 连续「生图完成 → 自检」的次数；收到该 peer 的 user.message 时清零。
    image_review_streak: HashMap<String, u32>,
}

impl PipelineActor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        retry_addr: Addr<RetryActor>,
        plugin_manager: Addr<PluginManager>,
        tool_registry: Arc<Mutex<ToolRegistry>>,
        snapshots: Arc<Mutex<Vec<String>>>,
        event_bus: Addr<EventBus>,
        rate_limit_addr: Addr<RateLimitActor>,
        token_usage_addr: Addr<TokenUsageActor>,
        metrics_addr: Addr<MetricsActor>,
        store_addr: Addr<ChatStoreActor>,
    ) -> Self {
        Self::from_parts(
            retry_addr.recipient(),
            plugin_manager.recipient(),
            tool_registry,
            snapshots,
            event_bus.recipient(),
            rate_limit_addr.recipient(),
            token_usage_addr.clone().recipient(),
            token_usage_addr.recipient(),
            metrics_addr.clone().recipient(),
            metrics_addr.clone().recipient(),
            metrics_addr.recipient(),
            store_addr.clone().recipient(),
            store_addr.recipient(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        retry_addr: Recipient<RetryChatRequest>,
        snapshot_refresher: Recipient<RefreshSnapshotsForQuery>,
        tool_registry: Arc<Mutex<ToolRegistry>>,
        snapshots: Arc<Mutex<Vec<String>>>,
        event_bus: Recipient<Event>,
        rate_limit_addr: Recipient<CheckRateLimit>,
        token_budget_addr: Recipient<CheckTokenBudget>,
        token_usage_addr: Recipient<RecordTokenUsage>,
        llm_latency_addr: Recipient<RecordLlmLatency>,
        tool_call_addr: Recipient<RecordToolCall>,
        error_addr: Recipient<RecordError>,
        store_addr: Recipient<AppendJsonMessage>,
        chat_image_addr: Recipient<AppendChatImage>,
    ) -> Self {
        Self {
            retry_addr,
            snapshot_refresher,
            tool_registry,
            snapshots,
            event_bus,
            rate_limit_addr,
            token_budget_addr,
            token_usage_addr,
            llm_latency_addr,
            tool_call_addr,
            error_addr,
            store_addr,
            chat_image_addr,
            image_review_streak: HashMap::new(),
        }
    }
}

impl Actor for PipelineActor {
    type Context = Context<Self>;

    fn started(&mut self, _ctx: &mut Self::Context) {
        log::info!("[PipelineActor] started");
    }
}

// ── Shared message processing ────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn process_message(
    text: String,
    source: String,
    peer_id: String,
    user_name: String,
    image_base64: Option<String>,
    video_base64: Option<String>,
    video_mime: Option<String>,
    file_base64: Option<String>,
    file_name: Option<String>,
    retry_addr: Recipient<RetryChatRequest>,
    snapshot_refresher: Recipient<RefreshSnapshotsForQuery>,
    tool_registry: Arc<Mutex<ToolRegistry>>,
    snapshots: Arc<Mutex<Vec<String>>>,
    event_bus: Recipient<Event>,
    rate_limit_addr: Recipient<CheckRateLimit>,
    token_budget_addr: Recipient<CheckTokenBudget>,
    token_usage_addr: Recipient<RecordTokenUsage>,
    llm_latency_addr: Recipient<RecordLlmLatency>,
    tool_call_addr: Recipient<RecordToolCall>,
    error_addr: Recipient<RecordError>,
    store_addr: Recipient<AppendJsonMessage>,
    // 图片下行时补一条带图的历史记录（手机端本地缓存丢了也能找回）。
    chat_image_addr: Recipient<AppendChatImage>,
    // 存库时用的真实 user 文本：传 Some(String::new()) 可让本次 user 消息不入库（主动触发用）
    original_user_msg: Option<String>,
    allow_tools: bool,
    defer_store: bool,
    drop_reply_marker: Option<String>,
    // 主动消息专用：要求 MessageRouter 精确投递，禁止 source 未知时广播兜底。
    strict_target: bool,
    // 本轮允许调用的工具白名单；None = 不额外限制（仍受 allow_tools 控制）。
    tool_allowlist: Option<&'static [&'static str]>,
) -> ProcessOutcome {
    // 1. Rate limit check.
    let allowed = rate_limit_addr.send(CheckRateLimit).await.unwrap_or(true);
    if !allowed {
        log::warn!("[Pipeline] rate limited");
        if strict_target {
            return ProcessOutcome::Failed;
        }
        emit_reply_ex(
            "⏳ 请求过于频繁，请稍后再试。",
            &source,
            &peer_id,
            None,
            &event_bus,
            strict_target,
        )
        .await;
        return ProcessOutcome::Failed;
    }

    // 1b. Token budget check.
    if let Ok(check) = token_budget_addr.send(CheckTokenBudget).await {
        if !check.allowed {
            let period = check.period.as_deref().unwrap_or("?");
            log::warn!(
                "[Pipeline] token budget exceeded ({}): {}/{}",
                period,
                check.used,
                check.limit
            );
            if strict_target {
                return ProcessOutcome::Failed;
            }
            emit_reply_ex(
                &format!(
                    "🪙 Token 额度（{}）已用尽（{}/{}），请稍后再试。",
                    period, check.used, check.limit
                ),
                &source,
                &peer_id,
                None,
                &event_bus,
                strict_target,
            )
            .await;
            return ProcessOutcome::Failed;
        }
    }

    // 2. Generate request_id and register with cancellation.
    let request_id = uuid::Uuid::new_v4().to_string();

    // 3. Refresh peer-scoped snapshots — 带上用户原话，供记忆类插件按 query 检索。
    let retrieve_query = truncate_query(&text, 400);
    let _ = snapshot_refresher
        .send(RefreshSnapshotsForQuery {
            peer_id: peer_id.clone(),
            query: retrieve_query,
        })
        .await;
    let contexts: Vec<String> = snapshots.lock().clone();

    // 4. Collect tool definitions.
    let tools: Vec<serde_json::Value> = if allow_tools {
        let reg = tool_registry.lock();
        reg.all_defs()
            .iter()
            .filter(|d| !d.internal)
            .filter(|d| {
                tool_allowlist
                    .map(|list| list.contains(&d.name.as_str()))
                    .unwrap_or(true)
            })
            .map(|d| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": d.name,
                        "description": d.description,
                        "parameters": d.parameters,
                    }
                })
            })
            .collect()
    } else {
        vec![]
    };

    // 5. Send to RetryActor (streaming enabled).
    let req_start = std::time::Instant::now();
    let retry_msg = RetryChatRequest {
        request: ChatRequest {
            message: text.clone(),
            peer_id: peer_id.clone(),
            tools: tools.clone(),
            tool_choice: None,
            skip_store: defer_store,
            contexts: contexts.clone(),
            jailbreak_index: None,
            image_base64,
            video_base64,
            video_mime,
            file_base64,
            file_name,
            stream: true,
            request_id: request_id.clone(),
            source: source.clone(),
            user_name: user_name.clone(),
            max_tokens: None,
            original_user_msg,
            assistant_tool_calls: vec![],
            tool_results: vec![],
        },
        max_retries: 3,
    };

    let resp = match retry_addr.send(retry_msg).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            log::error!("[Pipeline] LLM error: {}", e);
            llm_latency_addr.do_send(RecordLlmLatency {
                seconds: req_start.elapsed().as_secs_f64(),
                model: std::env::var("LLM_MODEL").unwrap_or_else(|_| "unknown".into()),
                success: false,
            });
            error_addr.do_send(RecordError {
                category: "llm_api".into(),
            });
            if strict_target {
                return ProcessOutcome::Failed;
            }
            emit_reply_ex(
                &format!("抱歉，出错了：{}", e),
                &source,
                &peer_id,
                Some(&request_id),
                &event_bus,
                strict_target,
            )
            .await;
            return ProcessOutcome::Failed;
        }
        Err(e) => {
            log::error!("[Pipeline] LLM mailbox error: {}", e);
            return ProcessOutcome::Failed;
        }
    };

    let llm_elapsed = req_start.elapsed();

    // 6. Record token usage.
    token_usage_addr.do_send(RecordTokenUsage {
        model: resp.model.clone(),
        prompt_tokens: resp.prompt_tokens,
        completion_tokens: resp.completion_tokens,
        prompt_cache_hit_tokens: resp.prompt_cache_hit_tokens,
        prompt_cache_miss_tokens: resp.prompt_cache_miss_tokens,
    });

    // Record metrics.
    llm_latency_addr.do_send(RecordLlmLatency {
        seconds: llm_elapsed.as_secs_f64(),
        model: resp.model.clone(),
        success: true,
    });

    // 7. Tool call loop — 最多 LLM_MAX_TOOL_ROUNDS 轮（默认 20）。
    let max_tool_rounds: usize = std::env::var("LLM_MAX_TOOL_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);

    let mut current_resp = resp;
    let mut tool_round: usize = 0;
    // 累积全部轮次的 tool_calls 和 tool_results，每轮一起传给 LLM。
    let mut all_tool_calls: Vec<ToolCall> = Vec::new();
    let mut all_tool_results: Vec<String> = Vec::new();
    // `album_view` 的图只回灌给模型自己看，不作为下行消息发给用户。
    let mut self_view_next: Option<String> = None;
    // 是否已通过 IM 插件工具直接发送了消息（避免 emit_reply 重复发送）
    let mut already_sent_via_im = false;
    // 本轮是否真的产出了可投递的媒体（图片/语音/已启动的生图任务）。
    // 主动开口时模型可能「只发图不说话」，这种也算已送达。
    let mut tool_delivered = false;
    let mut current_request_id = request_id.clone();

    let outcome = loop {
        if current_resp.tool_calls.is_empty() || tool_round >= max_tool_rounds {
            let final_text = current_resp.content.trim();
            // 上游连续拒答（自动重生成之后仍是审核文案）不能投递到 IM，
            // 也不能写进历史：它既不是角色台词，还会在下一轮被当成她自己说过的话回放。
            let final_is_refusal = is_safety_refusal(final_text);
            let drop_final_reply = final_is_refusal
                || drop_reply_marker
                    .as_deref()
                    .map(|marker| is_drop_reply(final_text, marker))
                    .unwrap_or(false);

            // 持久化：工具调用链（不论最终有无文本回复，都要保存）
            if tool_round > 0 {
                // 保存助手 tool_calls 消息（作为 tool role 结果的前导）
                let tc_array: Vec<serde_json::Value> = all_tool_calls.iter().map(|tc| {
                    serde_json::json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": serde_json::to_string(&tc.arguments).unwrap_or_default()
                        }
                    })
                }).collect();
                store_addr.do_send(AppendJsonMessage {
                    peer_id: peer_id.clone(),
                    message_json: serde_json::json!({
                        "role": "assistant",
                        "content": null,
                        "tool_calls": tc_array
                    })
                    .to_string(),
                });
                // 保存每轮工具调用的结果（tool role 消息）
                for (i, tc) in all_tool_calls.iter().enumerate() {
                    let result_text = all_tool_results.get(i).cloned().unwrap_or_default();
                    let tool_msg = serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": result_text,
                    });
                    store_addr.do_send(AppendJsonMessage {
                        peer_id: peer_id.clone(),
                        message_json: tool_msg.to_string(),
                    });
                }
                // 保存最终助理文本回复（可能为空，但确保链完整）
                store_addr.do_send(AppendJsonMessage {
                    peer_id: peer_id.clone(),
                    message_json: serde_json::json!({
                        "role": "assistant",
                        "content": if current_resp.content.is_empty() || final_is_refusal {
                            serde_json::Value::Null
                        } else {
                            serde_json::Value::String(current_resp.content.clone())
                        }
                    })
                    .to_string(),
                });
            }
            if defer_store
                && tool_round == 0
                && !current_resp.content.trim().is_empty()
                && !drop_final_reply
            {
                store_addr.do_send(AppendJsonMessage {
                    peer_id: peer_id.clone(),
                    message_json: serde_json::json!({
                        "role": "assistant",
                        "content": current_resp.content.clone()
                    })
                    .to_string(),
                });
            }
            // 广播最终回复（仅当有文本且未通过 IM 工具直接发送时）
            if !current_resp.content.trim().is_empty() && !already_sent_via_im && !drop_final_reply
            {
                emit_reply_ex(
                    &current_resp.content,
                    &source,
                    &peer_id,
                    Some(&current_request_id),
                    &event_bus,
                    strict_target,
                )
                .await;
            }
            // 如果已通过 IM 工具发送，发静默事件通知插件对话已完成
            if already_sent_via_im && !drop_final_reply {
                let chat_id = chat_id_from_peer_id(&peer_id, &source);
                event_bus.do_send(Event::new(
                    "assistant.message",
                    serde_json::json!({
                        "text": current_resp.content,
                        "source": source,
                        "peer_id": peer_id,
                        "chat_id": chat_id,
                        "silent": true
                    }),
                    "pipeline",
                ));
            }
            let sent = already_sent_via_im
                || tool_delivered
                || (!current_resp.content.trim().is_empty() && !drop_final_reply);
            let outcome = if sent {
                ProcessOutcome::Sent
            } else if drop_final_reply || current_resp.content.trim().is_empty() {
                ProcessOutcome::Skipped
            } else {
                ProcessOutcome::Failed
            };
            break outcome;
        }

        log::info!(
            "[Pipeline] tool round {}/{} — {} tool call(s): {:?}",
            tool_round + 1,
            max_tool_rounds,
            current_resp.tool_calls.len(),
            current_resp
                .tool_calls
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>()
        );

        // 执行本轮工具调用（上轮末尾已 take() 走，self_view_next 此刻为 None）。
        let mut round_results: Vec<String> = Vec::new();
        for tc in &current_resp.tool_calls {
            let executor = {
                let reg = tool_registry.lock();
                reg.get_executor(&tc.name)
            };

            let args = tc.arguments.clone();

            let tool_start = std::time::Instant::now();
            let result = match executor {
                Some(exec) => {
                    crate::tool_exec::execute_with_timeout(
                        exec,
                        args,
                        &tc.name,
                        crate::tool_exec::tool_timeout_secs(),
                        &peer_id,
                    )
                    .await
                }
                None => ToolResult::err(&format!("tool '{}' not found", tc.name)),
            };
            let tool_ms = tool_start.elapsed().as_millis() as u64;

            tool_call_addr.do_send(RecordToolCall {
                tool_name: tc.name.clone(),
                success: result.success,
                duration_ms: tool_ms,
            });

            if result.success {
                log::info!(
                    "[Pipeline] tool '{}' ok ({}ms): {}",
                    tc.name,
                    tool_ms,
                    result.content
                );
                round_results.push(format!("【{}】\n{}", tc.name, result.content));
                if let Some(b64) = result
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("self_view_base64"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    self_view_next = Some(b64.to_string());
                }

                // 标记：IM 插件工具已直接发送消息到用户，避免 emit_reply 重复
                if tc.name.starts_with("tg_send_")
                    || tc.name == "feishu_send_message"
                    || tc.name == "wechat_send_message"
                {
                    already_sent_via_im = true;
                }

                // 图片下行（问题五）：手机没有自己的图片通道（原来只有 tg_send_photo /
                // wechat_send_image 这类 IM 插件能把图发出去）。任何工具只要在 metadata 里
                // 带回 image_base64，就在这里发一条 `assistant.image` 事件，
                // 由 ChatOutbox 按 peer 收进队列，手机轮询 /api/chat/pending 时取走。
                if peer_id.starts_with("android:") {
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
                            .unwrap_or("image/png")
                            .to_string();
                        let caption = result
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("caption"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        log::info!(
                            "[Pipeline] tool '{}' 产出图片（{} KB），投递给手机 peer {}",
                            tc.name,
                            b64.len() / 1024,
                            peer_id
                        );
                        tool_delivered = true;
                        // 先落一份服务端缓存并写历史，再发事件（b64 随后被 move 走）。
                        if let Some(name) = crate::save_chat_image(b64, &mime) {
                            chat_image_addr.do_send(AppendChatImage {
                                role: "assistant".to_string(),
                                content: caption.clone(),
                                peer_id: Some(peer_id.clone()),
                                image: name,
                            });
                        }
                        event_bus.do_send(Event {
                            topic: "assistant.image".into(),
                            data: serde_json::json!({
                                "peer_id": peer_id.clone(),
                                "image_base64": b64,
                                "mime_type": mime,
                                "text": caption,
                                "tool": tc.name.clone(),
                            }),
                            source: "pipeline".into(),
                            timestamp: 0,
                        });
                    }

                    // 语音下行：send_voice 在 metadata 里带回 WAV base64，
                    // 和图片一样由 ChatOutbox 收进队列，手机轮询 /api/chat/pending 取走。
                    if let Some(b64) = result
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("audio_base64"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        let mime = result
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("mime_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("audio/wav")
                            .to_string();
                        let transcript = result
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("transcript"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let duration = result
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("duration_secs"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(1)
                            .max(1);
                        log::info!(
                            "[Pipeline] tool '{}' 产出语音（{} KB，{}s），投递给手机 peer {}",
                            tc.name,
                            b64.len() / 1024,
                            duration,
                            peer_id
                        );
                        tool_delivered = true;
                        event_bus.do_send(Event {
                            topic: "assistant.voice".into(),
                            data: serde_json::json!({
                                "peer_id": peer_id.clone(),
                                "audio_base64": b64,
                                "mime_type": mime,
                                "duration_secs": duration,
                                "text": transcript,
                                "tool": tc.name.clone(),
                            }),
                            source: "pipeline".into(),
                            timestamp: 0,
                        });
                    }
                }

                // 异步生图只是启动了任务，图稍后经自检回合投递；
                // 这里也记「已行动」，避免模型只调工具不说话时被当成没开口。
                if tc.name == "comfyui_generate_image" {
                    tool_delivered = true;
                }

                if tc.name == "generate_image" {
                    let desc_args = result.metadata.as_ref().and_then(|m| {
                        let b64 = m.get("image_base64")?.as_str()?;
                        if b64.is_empty() {
                            return None;
                        }
                        Some(serde_json::json!({
                            "image_base64": b64,
                            "mime_type": m.get("mime_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("image/png"),
                        }))
                    });
                    if let Some(desc_args) = desc_args {
                        {
                            let reg = tool_registry.lock();
                            if let Some(desc_exec) = reg.get_executor("image_describe") {
                                let desc_result = desc_exec.execute(&desc_args);
                                if desc_result.success {
                                    log::info!(
                                        "[Pipeline] auto image_describe ok: {}",
                                        desc_result.content
                                    );
                                    round_results
                                        .push(format!("【自动图片理解】\n{}", desc_result.content));
                                } else if let Some(err) = &desc_result.error {
                                    log::warn!("[Pipeline] auto image_describe failed: {}", err);
                                }
                            }
                        }
                    }
                }
            } else {
                let err = result.error.as_deref().unwrap_or("unknown");
                log::warn!(
                    "[Pipeline] tool '{}' failed ({}ms): {}",
                    tc.name,
                    tool_ms,
                    err
                );
                round_results.push(format!("【{}】错误：{}", tc.name, err));
            }
        }

        // 累积到历史。
        all_tool_calls.extend(current_resp.tool_calls.clone());
        all_tool_results.extend(round_results);

        // 喂回 LLM（带上所有历史 tool_calls + results）。
        let req_start = std::time::Instant::now();
        let next_request_id = format!("{}-t{}", request_id, tool_round + 1);
        let next = retry_addr
            .send(RetryChatRequest {
                request: ChatRequest {
                    message: if self_view_next.is_some() {
                        "（这是你刚才打开的那张相册原图，只有你自己看得到，没有发给对方。请按亲眼看到的判断。）"
                            .to_string()
                    } else {
                        String::new()
                    },
                    peer_id: peer_id.clone(),
                    tools: tools.clone(),
            tool_choice: None,
                    skip_store: true,
                    original_user_msg: None,
                    contexts: contexts.clone(),
                    jailbreak_index: None,
                    image_base64: self_view_next.take(),
                    video_base64: None,
                    video_mime: None,
                    file_base64: None,
                    file_name: None,
                    stream: true,
                    request_id: next_request_id.clone(),
                    source: source.clone(),
                    user_name: user_name.clone(),
                    max_tokens: None,
                    assistant_tool_calls: all_tool_calls.clone(),
                    tool_results: all_tool_results.clone(),
                },
                max_retries: 2,
            })
            .await;

        match next {
            Ok(Ok(r)) => {
                let elapsed = req_start.elapsed();
                token_usage_addr.do_send(RecordTokenUsage {
                    model: r.model.clone(),
                    prompt_tokens: r.prompt_tokens,
                    completion_tokens: r.completion_tokens,
                    prompt_cache_hit_tokens: r.prompt_cache_hit_tokens,
                    prompt_cache_miss_tokens: r.prompt_cache_miss_tokens,
                });
                llm_latency_addr.do_send(RecordLlmLatency {
                    seconds: elapsed.as_secs_f64(),
                    model: r.model.clone(),
                    success: true,
                });
                current_resp = r;
                current_request_id = next_request_id;
                tool_round += 1;
            }
            Ok(Err(e)) => {
                log::error!("[Pipeline] tool round {} LLM error: {}", tool_round + 1, e);
                llm_latency_addr.do_send(RecordLlmLatency {
                    seconds: req_start.elapsed().as_secs_f64(),
                    model: std::env::var("LLM_MODEL").unwrap_or_else(|_| "unknown".into()),
                    success: false,
                });
                error_addr.do_send(RecordError {
                    category: "llm_api".into(),
                });
                break ProcessOutcome::Failed;
            }
            Err(e) => {
                log::error!(
                    "[Pipeline] tool round {} mailbox error: {:?}",
                    tool_round + 1,
                    e
                );
                break ProcessOutcome::Failed;
            }
        }
    };
    outcome
}

// ── Handler: HandleUserMessage ───────────────────────────────────────────────

impl Handler<HandleUserMessage> for PipelineActor {
    type Result = ResponseActFuture<Self, ()>;

    fn handle(&mut self, msg: HandleUserMessage, _ctx: &mut Self::Context) -> Self::Result {
        // 用户主动说话说明新一轮对话开始，连续自检计数清零。
        self.image_review_streak.remove(&msg.peer_id);
        let retry_addr = self.retry_addr.clone();
        let snapshot_refresher = self.snapshot_refresher.clone();
        let tool_registry = self.tool_registry.clone();
        let snapshots = self.snapshots.clone();
        let event_bus = self.event_bus.clone();
        let rate_limit_addr = self.rate_limit_addr.clone();
        let token_budget_addr = self.token_budget_addr.clone();
        let token_usage_addr = self.token_usage_addr.clone();
        let llm_latency_addr = self.llm_latency_addr.clone();
        let tool_call_addr = self.tool_call_addr.clone();
        let error_addr = self.error_addr.clone();
        let store_addr = self.store_addr.clone();
        let chat_image_addr = self.chat_image_addr.clone();
        let text = msg.text;
        let source = msg.source;
        let user_name = msg.user_name;
        let peer_id = msg.peer_id;

        let fut = async move {
            log::info!("[Pipeline] @{}: {}", user_name, text);
            process_message(
                text,
                source,
                peer_id,
                user_name,
                None,
                None,
                None,
                None,
                None,
                retry_addr,
                snapshot_refresher,
                tool_registry,
                snapshots,
                event_bus,
                rate_limit_addr,
                token_budget_addr,
                token_usage_addr,
                llm_latency_addr,
                tool_call_addr,
                error_addr,
                store_addr,
                chat_image_addr,
                None,
                true,
                false,
                None,
                false,
                None,
            )
            .await;
        }
        .into_actor(self)
        .map(|_, _ctx: &mut Self, _| ());

        Box::pin(fut)
    }
}

// ── Handler: Event (bridges EventBus → process_message) ──────────────────────

impl Handler<Event> for PipelineActor {
    type Result = ();

    fn handle(&mut self, event: Event, _ctx: &mut Self::Context) {
        // ── HTTP / 手机通道的用户回合心跳：清零连续生图自检计数 ──
        // Android / HTTP 的 /api/chat 不走 HandleUserMessage，这里再兜一次；
        // 否则同一 Android peer 连画 3 张后，用户新提的第 4 张会被永久跳过自检。
        if event.topic == "chat.activity" {
            if let Some(peer_id) = chat_activity_user_peer(&event.data) {
                self.image_review_streak.remove(peer_id);
            }
            return;
        }

        // ── 主动触发：到期后回调 LLM，按当前上下文实时生成主动消息 ──
        if event.topic == "proactive.trigger" {
            let source = event
                .data
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let peer_id = event
                .data
                .get("peer_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| derive_peer_id(&event.data, &source))
                .unwrap_or_else(|| {
                    if source.is_empty() {
                        "system:proactive".to_string()
                    } else {
                        format!("{}:{}", source, "proactive")
                    }
                });
            let note = event
                .data
                .get("note")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reason = event
                .data
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("scheduled")
                .to_string();
            let idle_secs = event.data.get("idle_secs").and_then(|v| v.as_u64());
            let recent: Vec<String> = event
                .data
                .get("recent")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default();
            let now_label = event
                .data
                .get("now")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let trigger_id = event
                .data
                .get("trigger_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            // 只有手机通道能收图片/语音下行（assistant.image / assistant.voice → ChatOutbox）。
            let can_media = peer_id.starts_with("android:");
            // 这条提示作为临时 user 消息引导 LLM 主动开口；original_user_msg=Some("") 使其不入库。
            let text =
                build_proactive_prompt(&note, &reason, idle_secs, &recent, &now_label, can_media);

            let retry_addr = self.retry_addr.clone();
            let snapshot_refresher = self.snapshot_refresher.clone();
            let tool_registry = self.tool_registry.clone();
            let snapshots = self.snapshots.clone();
            let event_bus = self.event_bus.clone();
            let result_bus = event_bus.clone();
            let rate_limit_addr = self.rate_limit_addr.clone();
            let token_budget_addr = self.token_budget_addr.clone();
            let token_usage_addr = self.token_usage_addr.clone();
            let llm_latency_addr = self.llm_latency_addr.clone();
            let tool_call_addr = self.tool_call_addr.clone();
            let error_addr = self.error_addr.clone();
            let store_addr = self.store_addr.clone();
            let chat_image_addr = self.chat_image_addr.clone();
            let result_peer = peer_id.clone();
            let result_reason = reason.clone();
            actix::spawn(async move {
                log::info!(
                    "[Pipeline] proactive trigger (source={}, peer_id={})",
                    source,
                    peer_id
                );
                let outcome = process_message(
                    text,
                    source,
                    peer_id,
                    String::new(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    retry_addr,
                    snapshot_refresher,
                    tool_registry,
                    snapshots,
                    event_bus,
                    rate_limit_addr,
                    token_budget_addr,
                    token_usage_addr,
                    llm_latency_addr,
                    tool_call_addr,
                    error_addr,
                    store_addr,
                    chat_image_addr,
                    Some(String::new()),
                    can_media, // 主动回合只对手机放开「表达自己」的工具
                    true,
                    if reason == "autonomous_idle" {
                        Some(NO_PROACTIVE_MARKER.to_string())
                    } else {
                        None
                    },
                    true,
                    Some(PROACTIVE_TOOLS),
                )
                .await;
                result_bus.do_send(Event::new(
                    "proactive.result",
                    serde_json::json!({
                        "trigger_id": trigger_id,
                        "peer_id": result_peer,
                        "reason": result_reason,
                        "status": outcome.as_str(),
                    }),
                    "pipeline",
                ));
            });
            return;
        }

        // ── 异步生图完成：开一轮「带图的自检」，让 Agent 亲眼看过再决定归属 ──
        // 生成的图常常会有脸崩／多手多脚／诡异构图，所以不自动下发；
        // 模型在这轮里可以调 album_save / send_generated / 再 generate_image 重画。
        if event.topic == "image.gen.complete" || event.topic == "image.gen.failed" {
            let peer_id = event
                .data
                .get("peer_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let job_for_log = event
                .data
                .get("job_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if peer_id.is_empty() {
                // 没有 peer 就不知道该把自检发给谁；一定要留痕，否则表现就是「画完没下文」。
                log::warn!(
                    "[Pipeline] {} 缺少 peer_id，跳过自检（job={job_for_log}）",
                    event.topic
                );
                return;
            }
            log::info!(
                "[Pipeline] 收到 {} peer={} job={}",
                event.topic,
                peer_id,
                job_for_log
            );
            let source = peer_id
                .split_once(':')
                .map(|(s, _)| s.to_string())
                .unwrap_or_else(|| "android".to_string());
            let event_bus = self.event_bus.clone();
            if event.topic == "image.gen.failed" {
                let err = event
                    .data
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("生成失败");
                log::warn!("[Pipeline] image gen failed for {peer_id}: {err}");
                // 以前这里固定回一句「刚想画张图，卡住了，等会儿再试吧。」，
                // 连试几次就变成复读机。改成让她自己用一两句话交代，
                // 每轮说法都不一样；这一轮禁用工具，避免对着故障的 ComfyUI 连环重画。
                let err_short: String = err.chars().take(120).collect();
                let text = format!(
                    "（内部提示，不是对方说的话）刚才那张图没画成（原因：{err_short}）。\
                     用一两句自然的话告诉他这次没画出来，像平时发微信那样；\
                     不要编原因、别说已经画好了、别提工具/插件/接口/错误码这些词；\
                     可以说等下再试，但别承诺具体时间，也不用道歉个没完。"
                );
                let retry_addr = self.retry_addr.clone();
                let snapshot_refresher = self.snapshot_refresher.clone();
                let tool_registry = self.tool_registry.clone();
                let snapshots = self.snapshots.clone();
                let rate_limit_addr = self.rate_limit_addr.clone();
                let token_budget_addr = self.token_budget_addr.clone();
                let token_usage_addr = self.token_usage_addr.clone();
                let llm_latency_addr = self.llm_latency_addr.clone();
                let tool_call_addr = self.tool_call_addr.clone();
                let error_addr = self.error_addr.clone();
                let store_addr = self.store_addr.clone();
                let chat_image_addr = self.chat_image_addr.clone();
                actix::spawn(async move {
                    process_message(
                        text,
                        source,
                        peer_id,
                        String::new(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        retry_addr,
                        snapshot_refresher,
                        tool_registry,
                        snapshots,
                        event_bus,
                        rate_limit_addr,
                        token_budget_addr,
                        token_usage_addr,
                        llm_latency_addr,
                        tool_call_addr,
                        error_addr,
                        store_addr,
                        chat_image_addr,
                        Some(String::new()), // 内部提示不进聊天记录
                        false,               // 失败回话这一轮不调工具，避免连环重画
                        true,
                        None,
                        false,
                        None,
                    )
                    .await;
                });
                return;
            }
            // 连续自检上限：同一 peer 第 4 次完成事件不再开自检，免得模型无限「重画→自检」烧 GPU。
            let streak = bump_image_review_streak(&mut self.image_review_streak, &peer_id);
            if streak > MAX_CONSECUTIVE_IMAGE_REVIEWS {
                log::warn!(
                    "[Pipeline] image self-review limit hit for {peer_id} ({} consecutive completions), skip",
                    streak
                );
                let event_bus = self.event_bus.clone();
                actix::spawn(async move {
                    emit_reply(
                        "这张怎么都画不好，今天先不画了。",
                        &source,
                        &peer_id,
                        None,
                        &event_bus,
                    )
                    .await;
                });
                return;
            }
            let Some(b64) = event
                .data
                .get("base64")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
            else {
                log::warn!(
                    "[Pipeline] {} 没有带图片 base64，无法开自检（peer={peer_id} job={job_for_log}）",
                    event.topic
                );
                return;
            };
            let job_id = event
                .data
                .get("job_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let prompt_hint = event
                .data
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let staged_path = event
                .data
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = {
                let mut text =
                    build_image_review_prompt(&peer_id, &job_id, &prompt_hint, &staged_path);
                // 同一 peer 连续自检：AstrBot 的语义是「不满意最多重试一次」。
                // 第 2 次还继续重画会无限烧 GPU，明确要求这一轮只能发或如实说不发。
                if streak >= 2 {
                    text.push_str(&format!(
                        "\n（提醒：这已经是第 {streak} 次自检。这一轮不许再重画，\
                         只能在「发送」和「如实说这次没画好」之间选一个。）"
                    ));
                }
                text
            };

            let retry_addr = self.retry_addr.clone();
            let snapshot_refresher = self.snapshot_refresher.clone();
            let tool_registry = self.tool_registry.clone();
            let snapshots = self.snapshots.clone();
            let rate_limit_addr = self.rate_limit_addr.clone();
            let token_budget_addr = self.token_budget_addr.clone();
            let token_usage_addr = self.token_usage_addr.clone();
            let llm_latency_addr = self.llm_latency_addr.clone();
            let tool_call_addr = self.tool_call_addr.clone();
            let error_addr = self.error_addr.clone();
            let store_addr = self.store_addr.clone();
            let chat_image_addr = self.chat_image_addr.clone();
            actix::spawn(async move {
                log::info!("[Pipeline] image self-review for {peer_id}, job={job_id}");
                process_message(
                    text,
                    source,
                    peer_id,
                    String::new(),
                    Some(b64),
                    None,
                    None,
                    None,
                    None,
                    retry_addr,
                    snapshot_refresher,
                    tool_registry,
                    snapshots,
                    event_bus,
                    rate_limit_addr,
                    token_budget_addr,
                    token_usage_addr,
                    llm_latency_addr,
                    tool_call_addr,
                    error_addr,
                    store_addr,
                    chat_image_addr,
                    Some(String::new()), // 这条内部提示不进聊天记录
                    true,                // 这轮需要工具：存相册 / 发图 / 重画
                    true,
                    None,
                    false,
                    None,
                )
                .await;
            });
            return;
        }

        if event.topic != "user.message" {
            return;
        }

        let raw_text = event
            .data
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let source = event
            .data
            .get("source")
            .and_then(|v| v.as_str())
            .or_else(|| event.data.get("platform").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        // 平台信息已在系统提示中注入，直接使用原始文本即可
        let text = raw_text;
        let peer_id = event
            .data
            .get("peer_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| derive_peer_id(&event.data, &source))
            .unwrap_or_else(|| {
                if source.is_empty() {
                    "unknown:anonymous".to_string()
                } else {
                    format!("{}:{}", source, "anonymous")
                }
            });
        // 用户开口了，说明新的对话轮次开始，连续自检计数清零。
        self.image_review_streak.remove(&peer_id);
        let user_name = event
            .data
            .get("user_name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let image_base64 = event
            .data
            .get("image_base64")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let video_base64 = event
            .data
            .get("video_base64")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let video_mime = event
            .data
            .get("video_mime")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let file_base64 = event
            .data
            .get("file_base64")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let file_name = event
            .data
            .get("file_name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        if text.is_empty()
            && image_base64.is_none()
            && video_base64.is_none()
            && file_base64.is_none()
        {
            return;
        }

        let retry_addr = self.retry_addr.clone();
        let snapshot_refresher = self.snapshot_refresher.clone();
        let tool_registry = self.tool_registry.clone();
        let snapshots = self.snapshots.clone();
        let event_bus = self.event_bus.clone();
        let rate_limit_addr = self.rate_limit_addr.clone();
        let token_budget_addr = self.token_budget_addr.clone();
        let token_usage_addr = self.token_usage_addr.clone();
        let llm_latency_addr = self.llm_latency_addr.clone();
        let tool_call_addr = self.tool_call_addr.clone();
        let error_addr = self.error_addr.clone();
        let store_addr = self.store_addr.clone();
        let chat_image_addr = self.chat_image_addr.clone();
        actix::spawn(async move {
            if !text.is_empty() {
                log::info!("[Pipeline] @{}: {}", user_name, text);
            }
            if image_base64.is_some() {
                log::info!("[Pipeline] @{} sent a photo", user_name);
            }

            process_message(
                text,
                source,
                peer_id,
                user_name,
                image_base64,
                video_base64,
                video_mime,
                file_base64,
                file_name,
                retry_addr,
                snapshot_refresher,
                tool_registry,
                snapshots,
                event_bus,
                rate_limit_addr,
                token_budget_addr,
                token_usage_addr,
                llm_latency_addr,
                tool_call_addr,
                error_addr,
                store_addr,
                chat_image_addr,
                None,
                true,
                false,
                None,
                false,
                None,
            )
            .await;
        });
    }
}

// ── Helper ───────────────────────────────────────────────────────────────────

async fn emit_reply(
    text: &str,
    source: &str,
    peer_id: &str,
    request_id: Option<&str>,
    event_bus: &Recipient<Event>,
) {
    emit_reply_ex(text, source, peer_id, request_id, event_bus, false).await;
}

async fn emit_reply_ex(
    text: &str,
    source: &str,
    peer_id: &str,
    request_id: Option<&str>,
    event_bus: &Recipient<Event>,
    strict_target: bool,
) {
    let chat_id = chat_id_from_peer_id(peer_id, source);
    // 服务端只收拾格式（空行、工具残片），不再替模型切句：模型写多长就发多长，
    // 分条由它自己换行决定。旧 APK 仍会在客户端按老规则切，但正文和标点不会被
    // 服务端改写。
    let text = crate::reply_segments::bubble_text(text);
    if text.is_empty() {
        return;
    }
    let mut payload = serde_json::json!({
        "text": text,
        "source": source,
        "peer_id": peer_id,
        "chat_id": chat_id,
        "strict_target": strict_target,
    });
    if let Some(request_id) = request_id {
        payload["request_id"] = serde_json::json!(request_id);
    }
    let reply = Event::new("route.message", payload, "pipeline");
    event_bus.do_send(reply);
}

/// 主动开口「怎么说」的共用约束。
///
/// 之前三条分支都在跟模型交代差事本身（沉默了几秒、现在由你自主决定、不要提及
/// 系统提示/插件），模型于是把这件差事写进了台词：点评对方沉默、追问为什么没回、
/// 解释自己为什么开口、把 [记忆] 资料念出来，语气一下从「她」变成「执行任务的助手」。
/// 这里改成只给角色内的正向指令：写一句具体的小事，其余一概不写。
/// 保留 `[系统…]` 前缀是硬约束 —— memory-plugin 的 `is_control_text` 靠它把
/// 这轮切到 `recent_digest`，否则整段会被当成检索 query 召回一堆字面垃圾。
const PROACTIVE_STYLE: &str = "只输出要发出去的那句话：一两短句，像平时发微信那样想到什么说什么，别写成长段。\
     想多说一句就换行拆开，一条别超过十来个字。\
     说此刻冒出来的具体小事——刚看见什么、在做什么、忽然记起你们之前聊过的什么；\
     每次换一件新的，别接着上次那件小事往下编。\
     别接上一句，别问他为什么没回、别提他多久没说话、别解释为什么现在发；不复述、不总结、不写动作和旁白。";

/// 模型偶尔会把跳过标记写成 `[NO_PROACTIVE]。` 或裹一层空白/标点，
/// 只做精确相等比较会把标记当正文发到用户手机上。
fn is_drop_reply(text: &str, marker: &str) -> bool {
    let t = text.trim();
    if t == marker {
        return true;
    }
    t.strip_prefix(marker)
        .map(|rest| {
            rest.chars()
                .all(|c| c.is_whitespace() || "。，.、!！?？:：~～".contains(c))
        })
        .unwrap_or(false)
}

/// 提醒内容明确要「语音」时，必须走 send_voice，而不是当普通台词说过去。
fn note_wants_voice(note: &str) -> bool {
    const HINTS: [&str; 8] = [
        "语音",
        "声音",
        "说给我听",
        "说话给我听",
        "念给我听",
        "唱给我听",
        "录一段",
        "发条语音",
    ];
    HINTS.iter().any(|h| note.contains(h))
}

/// 提醒内容明确要「照片/自拍」时，必须现画一张，而不是只回文字。
fn note_wants_photo(note: &str) -> bool {
    const HINTS: [&str; 8] = [
        "照片",
        "自拍",
        "拍一张",
        "发张图",
        "发张照片",
        "看看你",
        "拍给",
        "画一张",
    ];
    HINTS.iter().any(|h| note.contains(h))
}

/// 模型偶尔把「以齐悦身份、不换行、不要提到…」这类提示词指令本身写进 note。
/// 这种 note 不能当提醒内容念给她听，否则她会复述任务说明。
fn note_looks_like_prompt(note: &str) -> bool {
    const META: [&str; 6] = ["以齐悦身份", "不换行", "一行，", "不加括号", "不提到", "不要提到"];
    META.iter().any(|marker| note.contains(marker))
}

/// 取 note 里真正可用的自然由头：meta 段丢掉，保留最后一句像人话的。
fn natural_note(note: &str) -> Option<String> {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !note_looks_like_prompt(trimmed) {
        return Some(trimmed.to_string());
    }
    trimmed
        .split('。')
        .map(str::trim)
        .filter(|part| !part.is_empty() && !note_looks_like_prompt(part))
        .last()
        .map(|s| s.to_string())
}

fn build_proactive_prompt(
    note: &str,
    reason: &str,
    _idle_secs: Option<u64>,
    recent: &[String],
    now_label: &str,
    can_media: bool,
) -> String {
    let time_line = if now_label.trim().is_empty() {
        String::new()
    } else {
        format!("现在是{}。", now_label.trim())
    };
    let recent_line = if recent.is_empty() {
        String::new()
    } else {
        format!(
            "你最近说过：{}。别重复里面出现过的场景、动作、话题，换一件新的。",
            recent.join(" / ")
        )
    };
    // 手机通道能收图片/语音。给「可以」而不是「必须」：大多数时候还是随口一句，
    // 偶尔发张此刻的照片或一条语音，才像真人而不是打卡机器人。
    let media_line = if can_media {
        "要是这会儿正好想让他看见你——刚换了衣服、在外面、刚拍了张好看的——\
         就现画一张（comfyui_generate_image），图好了你自己看过再发。\
         想让他听见你的声音，就用 send_voice 把这句话说出来，说了就别再重复发文字。\
         不想发就只说话，别每次都用。"
    } else {
        ""
    };
    // 提醒内容本身点名要语音/照片时，不能只当一句普通台词说过去——
    // 和用户聊天里的 forced_image_tool 一个道理，明确意图必须落到工具上。
    let scrubbed_note = natural_note(note);
    let media_directive = if !can_media {
        ""
    } else if scrubbed_note
        .as_deref()
        .map(note_wants_voice)
        .unwrap_or(false)
    {
        "这一条必须用 send_voice 说给他听（text 就是你要说的那句话），不要用文字代替。"
    } else if scrubbed_note
        .as_deref()
        .map(note_wants_photo)
        .unwrap_or(false)
    {
        "这一条必须现画一张照片（comfyui_generate_image），图好了你自己看过再发，不要用文字代替。"
    } else {
        ""
    };

    if reason == "autonomous_idle" {
        return format!(
            "[系统·自主主动] {time_line}你忽然想起他，想随口说一句。{PROACTIVE_STYLE}{recent_line}\
             {media_line}实在没话可说，就只输出 {}。",
            NO_PROACTIVE_MARKER
        );
    }

    let Some(note) = scrubbed_note else {
        return format!(
            "[系统·主动消息] {time_line}你想找他说句话。{PROACTIVE_STYLE}{recent_line}{media_line}"
        );
    };

    format!(
        "[系统·定时提醒] {time_line}之前说好到点要做的事：{}。{media_directive}\
         用一句自然的、跟平时一样的话把它办掉：一两短句，短，想到什么说什么。\
         只办这一件，不延伸新话题，不追问他（不问“叫我干嘛”“有什么事”“要做什么”），\
         不解释这是提醒，不照抄这句话，不写动作和旁白。{recent_line}{media_line}",
        note
    )
}

fn derive_peer_id(data: &serde_json::Value, source: &str) -> Option<String> {
    let source = if source.is_empty() {
        data.get("source")
            .and_then(|v| v.as_str())
            .or_else(|| data.get("platform").and_then(|v| v.as_str()))
            .unwrap_or("")
    } else {
        source
    };
    if source.is_empty() {
        return None;
    }

    let raw_id = data
        .get("chat_id")
        .and_then(|v| v.as_str().map(String::from))
        .or_else(|| {
            data.get("chat_id")
                .and_then(|v| v.as_i64().map(|n| n.to_string()))
        })
        .or_else(|| {
            data.get("from_user_id")
                .and_then(|v| v.as_str().map(String::from))
        })
        .or_else(|| {
            data.get("user_id")
                .and_then(|v| v.as_str().map(String::from))
        });

    raw_id.and_then(|id| {
        let id = id.trim();
        if id.is_empty() {
            None
        } else {
            Some(format!("{}:{}", source, id))
        }
    })
}

fn chat_id_from_peer_id(peer_id: &str, source: &str) -> Option<String> {
    let (prefix, id) = peer_id.split_once(':')?;
    if id.is_empty() {
        return None;
    }
    if !source.is_empty() && prefix != source {
        return None;
    }
    Some(id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_usage_actor::BudgetCheck;

    #[derive(Default)]
    struct RetryState {
        requests: Vec<(ChatRequest, u32)>,
    }

    struct MockRetry {
        state: Arc<Mutex<RetryState>>,
    }

    impl Actor for MockRetry {
        type Context = Context<Self>;
    }

    impl Handler<RetryChatRequest> for MockRetry {
        type Result = Result<LlmResponse, String>;

        fn handle(&mut self, msg: RetryChatRequest, _ctx: &mut Self::Context) -> Self::Result {
            self.state
                .lock()
                .requests
                .push((msg.request, msg.max_retries));
            Ok(LlmResponse {
                content: "mock reply".into(),
                model: "mock-model".into(),
                prompt_tokens: 7,
                completion_tokens: 8,
                prompt_cache_hit_tokens: 1,
                prompt_cache_miss_tokens: 2,
                tool_calls: vec![],
            })
        }
    }

    struct MockSnapshotRefresher {
        peers: Arc<Mutex<Vec<String>>>,
    }

    impl Actor for MockSnapshotRefresher {
        type Context = Context<Self>;
    }

    impl Handler<RefreshSnapshotsForQuery> for MockSnapshotRefresher {
        type Result = ();

        fn handle(&mut self, msg: RefreshSnapshotsForQuery, _ctx: &mut Self::Context) {
            self.peers.lock().push(msg.peer_id);
        }
    }

    #[derive(Default)]
    struct TokenState {
        budget_checks: usize,
        records: Vec<(String, u32, u32, u32, u32)>,
    }

    struct MockTokenUsage {
        state: Arc<Mutex<TokenState>>,
    }

    impl Actor for MockTokenUsage {
        type Context = Context<Self>;
    }

    impl Handler<CheckTokenBudget> for MockTokenUsage {
        type Result = BudgetCheck;

        fn handle(&mut self, _msg: CheckTokenBudget, _ctx: &mut Self::Context) -> Self::Result {
            self.state.lock().budget_checks += 1;
            BudgetCheck {
                allowed: true,
                period: None,
                used: 0,
                limit: 0,
            }
        }
    }

    impl Handler<RecordTokenUsage> for MockTokenUsage {
        type Result = ();

        fn handle(&mut self, msg: RecordTokenUsage, _ctx: &mut Self::Context) {
            self.state.lock().records.push((
                msg.model,
                msg.prompt_tokens,
                msg.completion_tokens,
                msg.prompt_cache_hit_tokens,
                msg.prompt_cache_miss_tokens,
            ));
        }
    }

    #[derive(Default)]
    struct MetricsState {
        latencies: Vec<(String, bool)>,
        tool_calls: usize,
        errors: Vec<String>,
    }

    struct MockMetrics {
        state: Arc<Mutex<MetricsState>>,
    }

    impl Actor for MockMetrics {
        type Context = Context<Self>;
    }

    impl Handler<RecordLlmLatency> for MockMetrics {
        type Result = ();

        fn handle(&mut self, msg: RecordLlmLatency, _ctx: &mut Self::Context) {
            self.state.lock().latencies.push((msg.model, msg.success));
        }
    }

    impl Handler<RecordToolCall> for MockMetrics {
        type Result = ();

        fn handle(&mut self, _msg: RecordToolCall, _ctx: &mut Self::Context) {
            self.state.lock().tool_calls += 1;
        }
    }

    impl Handler<RecordError> for MockMetrics {
        type Result = ();

        fn handle(&mut self, msg: RecordError, _ctx: &mut Self::Context) {
            self.state.lock().errors.push(msg.category);
        }
    }

    struct MockRateLimit;

    impl Actor for MockRateLimit {
        type Context = Context<Self>;
    }

    impl Handler<CheckRateLimit> for MockRateLimit {
        type Result = bool;

        fn handle(&mut self, _msg: CheckRateLimit, _ctx: &mut Self::Context) -> Self::Result {
            true
        }
    }

    #[derive(Default)]
    struct StoreState {
        messages: Vec<AppendJsonMessage>,
    }

    struct MockStore {
        state: Arc<Mutex<StoreState>>,
    }

    impl Actor for MockStore {
        type Context = Context<Self>;
    }

    impl Handler<AppendJsonMessage> for MockStore {
        type Result = ();

        fn handle(&mut self, msg: AppendJsonMessage, _ctx: &mut Self::Context) {
            self.state.lock().messages.push(msg);
        }
    }

    // 图片下行加进 from_parts 后测试少传了一个 recipient，补一个空壳 actor。
    struct MockChatImageStore;

    impl Actor for MockChatImageStore {
        type Context = Context<Self>;
    }

    impl Handler<AppendChatImage> for MockChatImageStore {
        type Result = ();

        fn handle(&mut self, _msg: AppendChatImage, _ctx: &mut Self::Context) {}
    }

    #[derive(Message)]
    #[rtype(result = "Vec<Event>")]
    struct RecordedEvents;

    struct EventRecorder {
        events: Arc<Mutex<Vec<Event>>>,
    }

    impl Actor for EventRecorder {
        type Context = Context<Self>;
    }

    impl Handler<Event> for EventRecorder {
        type Result = ();

        fn handle(&mut self, msg: Event, _ctx: &mut Self::Context) {
            self.events.lock().push(msg);
        }
    }

    impl Handler<RecordedEvents> for EventRecorder {
        type Result = Vec<Event>;

        fn handle(&mut self, _msg: RecordedEvents, _ctx: &mut Self::Context) -> Self::Result {
            self.events.lock().clone()
        }
    }

    #[actix_rt::test]
    async fn handle_user_message_sends_chat_request_and_routes_reply() {
        let retry_state = Arc::new(Mutex::new(RetryState::default()));
        let retry = MockRetry {
            state: retry_state.clone(),
        }
        .start();
        let refreshed_peers = Arc::new(Mutex::new(Vec::new()));
        let refresher = MockSnapshotRefresher {
            peers: refreshed_peers.clone(),
        }
        .start();
        let token_state = Arc::new(Mutex::new(TokenState::default()));
        let token = MockTokenUsage {
            state: token_state.clone(),
        }
        .start();
        let metrics_state = Arc::new(Mutex::new(MetricsState::default()));
        let metrics = MockMetrics {
            state: metrics_state.clone(),
        }
        .start();
        let store_state = Arc::new(Mutex::new(StoreState::default()));
        let store = MockStore {
            state: store_state.clone(),
        }
        .start();
        let snapshots = Arc::new(Mutex::new(vec!["[记忆] snapshot".to_string()]));
        let event_bus = EventBus::new().start();
        let recorder = EventRecorder {
            events: Arc::new(Mutex::new(Vec::new())),
        }
        .start();
        event_bus
            .send(Subscribe {
                topic: "route.message".into(),
                recipient: recorder.clone().recipient(),
            })
            .await
            .unwrap();

        let pipeline = PipelineActor::from_parts(
            retry.recipient(),
            refresher.recipient(),
            Arc::new(Mutex::new(ToolRegistry::new())),
            snapshots,
            event_bus.clone().recipient(),
            MockRateLimit.start().recipient(),
            token.clone().recipient(),
            token.recipient(),
            metrics.clone().recipient(),
            metrics.clone().recipient(),
            metrics.recipient(),
            store.recipient(),
            MockChatImageStore.start().recipient(),
        )
        .start();

        pipeline
            .send(HandleUserMessage {
                text: "hello".into(),
                source: "telegram".into(),
                user_name: "Alice".into(),
                peer_id: "telegram:42".into(),
            })
            .await
            .unwrap();
        event_bus
            .send(Event::new("test.flush", serde_json::json!({}), "test"))
            .await
            .unwrap();
        let events = recorder.send(RecordedEvents).await.unwrap();

        let requests = &retry_state.lock().requests;
        assert_eq!(requests.len(), 1);
        let (request, max_retries) = &requests[0];
        assert_eq!(*max_retries, 3);
        assert_eq!(request.message, "hello");
        assert_eq!(request.peer_id, "telegram:42");
        assert_eq!(request.source, "telegram");
        assert_eq!(request.user_name, "Alice");
        assert_eq!(request.contexts, vec!["[记忆] snapshot"]);
        assert!(request.tools.is_empty());
        assert!(request.stream);
        assert!(!request.request_id.is_empty());

        assert_eq!(refreshed_peers.lock().as_slice(), &["telegram:42"]);
        assert_eq!(token_state.lock().budget_checks, 1);
        assert_eq!(
            token_state.lock().records,
            vec![("mock-model".into(), 7, 8, 1, 2)]
        );
        assert_eq!(
            metrics_state.lock().latencies,
            vec![("mock-model".into(), true)]
        );
        assert!(metrics_state.lock().errors.is_empty());
        assert!(store_state.lock().messages.is_empty());

        let routed = events
            .iter()
            .find(|event| event.topic == "route.message")
            .expect("route.message event");
        assert_eq!(routed.source, "pipeline");
        assert_eq!(routed.data["text"], "mock reply");
        assert_eq!(routed.data["source"], "telegram");
        assert_eq!(routed.data["peer_id"], "telegram:42");
        assert_eq!(routed.data["chat_id"], "42");
        assert_eq!(
            routed.data["request_id"].as_str(),
            Some(request.request_id.as_str())
        );
    }

    /// 服务端不再替模型切句：模型写多长就发多长，标点原样保留。
    /// 分条由模型自己换行决定，客户端只按换行拆气泡。
    #[actix_rt::test]
    async fn emit_reply_does_not_rewrite_model_text() {
        let event_bus = EventBus::new().start();
        let recorder = EventRecorder {
            events: Arc::new(Mutex::new(Vec::new())),
        }
        .start();
        event_bus
            .send(Subscribe {
                topic: "route.message".into(),
                recipient: recorder.clone().recipient(),
            })
            .await
            .unwrap();

        let raw = "爸爸 人家想快点你要人家快吗人家自己忍不住了 手就快了嗯 人家叫出来了爸爸 \
                   人家腰都弓起来了人家快到了再一下 人家就嗯 到了人家手指还搁着腿都绷直了缓不过来\
                   爸爸 人家现在整个人都在抖你还在吗人家想听你说句话";
        emit_reply_ex(
            raw,
            "android",
            "android:yueyue",
            None,
            &event_bus.clone().recipient(),
            false,
        )
        .await;
        event_bus
            .send(Event::new("test.flush", serde_json::json!({}), "test"))
            .await
            .unwrap();

        let events = recorder.send(RecordedEvents).await.unwrap();
        let routed = events
            .iter()
            .find(|event| event.topic == "route.message")
            .expect("route.message event");
        let text = routed.data["text"].as_str().expect("text");
        assert_eq!(text, raw.trim(), "服务端不能改写模型正文");
        assert!(!text.contains('\n'), "没有换行的长句不能被代码硬切：{text}");
    }

    #[test]
    fn proactive_prompt_with_note_is_reminder_only() {        let prompt = build_proactive_prompt("3秒后叫主人", "scheduled", None, &[], "", false);

        assert!(prompt.contains("[系统·定时提醒]"));
        assert!(prompt.contains("只办这一件"));
        assert!(prompt.contains("不问“叫我干嘛”"));
    }

    #[test]
    fn proactive_prompt_without_note_stays_open_ended() {
        let prompt = build_proactive_prompt("", "scheduled", None, &[], "", false);

        assert!(prompt.contains("[系统·主动消息]"));
        assert!(!prompt.contains("[系统·定时提醒]"));
    }

    #[test]
    fn proactive_prompt_mentions_media_only_when_channel_supports_it() {
        let with_media = build_proactive_prompt("", "scheduled", None, &[], "", true);
        assert!(with_media.contains("comfyui_generate_image"), "{with_media}");
        assert!(with_media.contains("send_voice"), "{with_media}");

        let without_media = build_proactive_prompt("", "scheduled", None, &[], "", false);
        assert!(!without_media.contains("comfyui_generate_image"));
        assert!(!without_media.contains("send_voice"));
    }

    #[test]
    fn proactive_prompt_forces_voice_or_photo_when_note_asks() {
        let voice = build_proactive_prompt(
            "发条语音说想他了",
            "scheduled",
            None,
            &[],
            "",
            true,
        );
        assert!(voice.contains("必须用 send_voice"), "{voice}");

        let photo = build_proactive_prompt("发张自拍给他", "scheduled", None, &[], "", true);
        assert!(photo.contains("必须现画一张照片"), "{photo}");

        // 没有点名媒体时不许强推工具，避免每次都发图/发语音。
        let plain = build_proactive_prompt("叫他吃药", "scheduled", None, &[], "", true);
        assert!(!plain.contains("必须用 send_voice"), "{plain}");
        assert!(!plain.contains("必须现画一张照片"), "{plain}");

        // 通道不支持媒体时，即使 note 点名也不提工具。
        let no_channel = build_proactive_prompt("发条语音", "scheduled", None, &[], "", false);
        assert!(!no_channel.contains("send_voice"), "{no_channel}");
    }

    #[test]
    fn proactive_prompt_for_autonomous_idle_is_distinct() {
        let prompt = build_proactive_prompt("", "autonomous_idle", Some(1800), &[], "", false);

        assert!(prompt.contains("[系统·自主主动]"));
        assert!(prompt.contains(NO_PROACTIVE_MARKER));
        assert!(prompt.contains("想多说一句就换行拆开"));
    }

    #[test]
    fn proactive_prompt_hides_scheduling_machinery() {
        // 沉默秒数、系统/插件这类元信息一旦进提示，模型就会顺着它写台词
        // （「咋不说话了」「是又在忙吗」），这是主动消息最出戏的来源。
        for reason in ["autonomous_idle", "scheduled"] {
            let prompt = build_proactive_prompt("", reason, Some(1800), &[], "", false);
            assert!(!prompt.contains("1800"), "{reason}: {prompt}");
            assert!(!prompt.contains("沉默"), "{reason}: {prompt}");
            assert!(!prompt.contains("自主决定"), "{reason}: {prompt}");
            assert!(!prompt.contains("主动插件"), "{reason}: {prompt}");
            assert!(!prompt.contains("系统提示"), "{reason}: {prompt}");
            assert!(prompt.contains("别问他为什么没回"), "{reason}: {prompt}");
            // memory-plugin 的 is_control_text 依赖这个前缀切 recent_digest
            assert!(prompt.starts_with("[系统"), "{reason}: {prompt}");
        }
    }

    #[test]
    fn proactive_prompt_carries_time_and_anti_repeat_hint() {
        let recent = vec!["刚叠好被子，又想起你了".to_string(), "在吃呢".to_string()];
        let prompt = build_proactive_prompt(
            "",
            "autonomous_idle",
            Some(900),
            &recent,
            "11月14日 周六 22:40",
            false,
        );

        assert!(prompt.contains("现在是11月14日 周六 22:40"));
        assert!(prompt.contains("你最近说过："));
        assert!(prompt.contains("刚叠好被子"));
        assert!(prompt.contains("别重复里面出现过的场景、动作、话题"));
        assert!(prompt.contains("别接着上次那件小事往下编"));
    }

    #[test]
    fn proactive_prompt_scrubs_meta_note() {
        let note = "以齐悦身份主动发一到两句，一行，不换行，不加括号，不提到定时任务。刚刚事后，语气软一点，问他还好吗。";
        let prompt = build_proactive_prompt(note, "scheduled", None, &[], "", false);

        assert!(prompt.contains("[系统·定时提醒]"));
        assert!(prompt.contains("刚刚事后"));
        assert!(!prompt.contains("以齐悦身份"), "{prompt}");
        assert!(!prompt.contains("不换行"), "{prompt}");
    }

    #[test]
    fn proactive_prompt_meta_only_note_falls_back_to_open_message() {
        let note = "以齐悦身份发一句，一行，不换行，不提到系统。";
        let prompt = build_proactive_prompt(note, "scheduled", None, &[], "", false);

        assert!(prompt.contains("[系统·主动消息]"));
        assert!(!prompt.contains("定时提醒"));
        assert!(!prompt.contains("以齐悦身份"));
    }

    #[test]
    fn image_review_streak_allows_three_then_stops_on_fourth() {
        let mut streak = HashMap::new();
        for expected in 1..=MAX_CONSECUTIVE_IMAGE_REVIEWS {
            assert_eq!(bump_image_review_streak(&mut streak, "telegram:42"), expected);
        }
        let fourth = bump_image_review_streak(&mut streak, "telegram:42");
        assert_eq!(fourth, 4);
        assert!(fourth > MAX_CONSECUTIVE_IMAGE_REVIEWS);

        // 另一个 peer 各算各的。
        assert_eq!(bump_image_review_streak(&mut streak, "wechat:7"), 1);

        // 用户说话后清零。
        streak.remove("telegram:42");
        assert_eq!(bump_image_review_streak(&mut streak, "telegram:42"), 1);
    }

    #[test]
    fn chat_activity_user_role_resets_image_review_streak() {
        let mut streak = HashMap::new();
        for _ in 0..=MAX_CONSECUTIVE_IMAGE_REVIEWS {
            bump_image_review_streak(&mut streak, "android:yueyue");
        }
        assert!(
            streak["android:yueyue"] > MAX_CONSECUTIVE_IMAGE_REVIEWS,
            "连续 4 次后应达到上限"
        );

        // Android / HTTP 的一轮新用户请求只表现为 chat.activity(role=user)。
        let data = serde_json::json!({
            "role": "user",
            "peer_id": "android:yueyue",
            "source": "android",
            "chat_id": "yueyue",
        });
        let peer = chat_activity_user_peer(&data).expect("user activity");
        streak.remove(peer);

        assert_eq!(bump_image_review_streak(&mut streak, "android:yueyue"), 1);
    }

    #[test]
    fn chat_activity_non_user_role_or_empty_peer_does_not_reset() {
        assert!(chat_activity_user_peer(&serde_json::json!({
            "role": "assistant",
            "peer_id": "android:yueyue"
        }))
        .is_none());
        assert!(chat_activity_user_peer(&serde_json::json!({"peer_id": "android:yueyue"})).is_none());
        assert!(chat_activity_user_peer(&serde_json::json!({
            "role": "user",
            "peer_id": "   "
        }))
        .is_none());
        assert!(chat_activity_user_peer(&serde_json::json!({"role": "user"})).is_none());
    }

    #[test]
    fn image_review_prompt_for_android_keeps_album_flow() {
        let prompt = build_image_review_prompt("android:yueyue", "g123", "窗边自拍", "/tmp/g123.png");

        assert!(prompt.contains("album_save(job_id=\"g123\""), "{prompt}");
        assert!(prompt.contains("send_generated(job_id=\"g123\")"), "{prompt}");
        // 手机端不该被指去调用 IM 发图工具。
        assert!(!prompt.contains("tg_send_photo"), "{prompt}");
    }

    #[test]
    fn image_review_prompt_for_telegram_carries_local_path_and_platform_tool() {
        let prompt =
            build_image_review_prompt("telegram:42", "g123", "窗边自拍", "/tmp/g123.png");

        assert!(prompt.contains("file_path=\"/tmp/g123.png\""), "{prompt}");
        assert!(prompt.contains("tg_send_photo"), "{prompt}");
        assert!(prompt.contains("wechat_send_image"), "{prompt}");
        // 关键：非手机端不能让它用只对手机有效的相册流程把图「发出去」。
        assert!(
            prompt.contains("不要用 album_save / send_generated 代替发图"),
            "{prompt}"
        );
        // 图片工具算直接发送，会抑制后续正文——要说的话必须随图放进 caption/text。
        assert!(prompt.contains("caption"), "{prompt}");
        assert!(prompt.contains("text（wechat_send_image）"), "{prompt}");
        assert!(prompt.contains("可能不会下发"), "{prompt}");
    }

    #[test]
    fn image_review_prompt_without_path_still_points_at_platform_tool() {
        let prompt = build_image_review_prompt("wechat:7", "g9", "", "");

        assert!(prompt.contains("wechat_send_image"), "{prompt}");
        assert!(prompt.contains("暂存区"), "{prompt}");
    }

    #[test]
    fn drop_reply_marker_tolerates_punctuation_and_whitespace() {
        assert!(is_drop_reply(NO_PROACTIVE_MARKER, NO_PROACTIVE_MARKER));
        assert!(is_drop_reply(
            &format!("  {}。  ", NO_PROACTIVE_MARKER),
            NO_PROACTIVE_MARKER
        ));
        assert!(is_drop_reply(
            &format!("{}\n", NO_PROACTIVE_MARKER),
            NO_PROACTIVE_MARKER
        ));
        assert!(!is_drop_reply("在干嘛呢", NO_PROACTIVE_MARKER));
        assert!(!is_drop_reply(
            &format!("{} 算了还是说一句吧", NO_PROACTIVE_MARKER),
            NO_PROACTIVE_MARKER
        ));
    }
}
