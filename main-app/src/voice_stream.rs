//! 通话专用的流式聊天通道。
//!
//! 和 `/api/chat` 的差别只有三点，其余（人设、记忆、历史、落库）完全一致：
//!
//! 1. **独立队列**：走 `voice_retry_addr`（单独一个 LlmActor），不排在手机端文字聊天
//!    和工具循环后面。这是通话回复从十几秒降到一两秒的关键。
//! 2. **不带工具**：通话里跑工具轮次没有意义（模型会试图 `call_user` 重复拨号），
//!    一次工具调用就是好几秒。这里 `tools: vec![]`，模型只能开口说话。
//! 3. **SSE 逐字返回**：插件侧拿到第一句就能合成推流，不必等整段写完。
//!
//! 这一轮 `skip_store: true`：通话里的 ASR 原句和逐句回复不再由 LlmActor 直接落库。
//! 通话结束时由 call-livekit-plugin `POST /api/chat/append` 写入（`hidden: true`），
//! 只用于给模型续上下文，手机端聊天历史不渲染这些转写。
//!
//! `POST /api/chat/voice/stream` body：`{message, peer_id?, user_name?, source?}`
//!
//! 响应（`text/event-stream`）：
//! ```text
//! data: {"delta":"能听到"}
//! data: {"delta":"就好"}
//! data: {"done":true,"content":"能听到就好"}
//! ```
//! 出错时：`data: {"error":"..."}`。

use crate::{normalize_peer_id, publish_chat_activity, AppState};
use actix::prelude::*;
use actix_web::{web, HttpResponse};
use futures_util::stream;
use plugin_interface::*;
use crate::retry_actor::RetryChatRequest;
use serde::Deserialize;
use std::time::Duration;
use tokio::sync::mpsc;

/// 通话的人设提示。写在 contexts 末尾（近因效应），只影响这一次说话的风格。
pub(crate) const CALL_STYLE_HINT: &str = "【语音通话中】你仍然是文字聊天里的同一个齐悦，人设、记忆和关系完全一致；\
     只是现在你在和他打电话，你嘴里说出来的话会被直接念给他听。\
     像真人打电话那样说话：一次一到两句短句，口语，可以带语气词；\
     不要表情符号、不要动作描写、不要括号里的旁白、不要说「根据…」这种书面语；\
     不要反复说同一个词或口头禅：别每轮都感叹「大清早」「现在几点了」「困不困」，\
     上一轮用过的开场和句式，这一轮换一种说法；\
     如果他的话像半句、明显没说完，或者你拿不准他说的什么意思，就简短问一句「你刚说什么？」，\
     不要自己猜着往下接；\
     不要提工具、不要试图拨号（电话已经接通了）。";

/// SSE 单条事件的上限数量：插件中途断开时，避免任务无限往已关闭的通道里塞。
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Deserialize)]
pub struct VoiceStreamPayload {
    message: String,
    #[serde(default)]
    peer_id: Option<String>,
    #[serde(default)]
    user_name: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

/// 把 `llm.chunk` 事件里属于本请求的增量，转成 SSE 帧写进通道。
struct ChunkForwarder {
    request_id: String,
    tx: mpsc::UnboundedSender<String>,
}

impl Actor for ChunkForwarder {
    type Context = Context<Self>;
}

impl Handler<Event> for ChunkForwarder {
    type Result = ();

    fn handle(&mut self, event: Event, _: &mut Self::Context) {
        if event.topic != "llm.chunk" {
            return;
        }
        let belongs = event
            .data
            .get("request_id")
            .and_then(|v| v.as_str())
            .map(|id| id == self.request_id)
            .unwrap_or(false);
        if !belongs {
            return;
        }
        if let Some(content) = event.data.get("content").and_then(|v| v.as_str()) {
            if !content.is_empty() {
                let _ = self.tx.send(sse_frame(serde_json::json!({ "delta": content })));
            }
        }
    }
}

fn sse_frame(payload: serde_json::Value) -> String {
    format!("data: {payload}\n\n")
}

pub async fn voice_chat_stream(
    state: web::Data<AppState>,
    body: web::Json<VoiceStreamPayload>,
) -> HttpResponse {
    let Some(retry) = state
        .voice_retry_addr
        .clone()
        .or_else(|| state.retry_addr.clone())
    else {
        return HttpResponse::ServiceUnavailable()
            .json(serde_json::json!({ "error": "LLM not configured" }));
    };

    let message = body.message.trim().to_string();
    if message.is_empty() {
        return HttpResponse::BadRequest().json(serde_json::json!({ "error": "消息为空" }));
    }
    let peer_id = normalize_peer_id(body.peer_id.as_deref().unwrap_or(""));
    let user_name = body
        .user_name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "用户".to_string());
    let source = body
        .source
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "android".to_string());

    let request_id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    // 任务和 forwarder 各持一份发送端；handler 里那份随作用域丢弃，
    // 这样流只在任务结束时关闭。
    let tx_task = tx.clone();
    let forwarder = ChunkForwarder {
        request_id: request_id.clone(),
        tx,
    }
    .start();

    state.event_bus.do_send(Subscribe {
        topic: "llm.chunk".into(),
        recipient: forwarder.clone().recipient(),
    });

    let plugin_manager = state.plugin_manager.clone();
    let snapshots = state.snapshots.clone();
    let event_bus = state.event_bus.clone();
    let rid = request_id.clone();
    let task_peer = peer_id.clone();
    let task_user = user_name.clone();
    let task_source = source.clone();

    actix_rt::spawn(async move {
        // 先发一帧注释，让客户端立刻知道流已经建立（也把响应头压出去）。
        let _ = tx_task.send(": open\n\n".to_string());
        publish_chat_activity(&event_bus, &task_peer, &task_source, "user");

        let _ = plugin_manager
            .send(RefreshSnapshotsForQuery {
                peer_id: task_peer.clone(),
                query: message.chars().take(400).collect(),
            })
            .await;

        let mut contexts = snapshots.lock().clone();
        contexts.push(CALL_STYLE_HINT.to_string());

        let request = ChatRequest {
            message: message.clone(),
            peer_id: task_peer.clone(),
            // 通话里不跑工具：省掉工具轮次，也避免模型在通话中重复拨号。
            tools: Vec::new(),
            tool_choice: None,
            // 通话转写由插件每轮播完后 POST /api/chat/append 写回（hidden），
            // 这里不落库，避免手机历史里出现一串 ASR 碎句。
            skip_store: true,
            contexts,
            jailbreak_index: None,
            image_base64: None,
            video_base64: None,
            video_mime: None,
            file_base64: None,
            file_name: None,
            stream: true,
            request_id: rid.clone(),
            source: task_source.clone(),
            user_name: task_user.clone(),
            max_tokens: None,
            original_user_msg: None,
            assistant_tool_calls: Vec::new(),
            tool_results: Vec::new(),
        };

        let outcome = match tokio::time::timeout(
            STREAM_IDLE_TIMEOUT,
            retry.send(RetryChatRequest {
                request,
                max_retries: 2,
            }),
        )
        .await
        {
            Ok(Ok(Ok(resp))) => Ok(resp.content),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(e)) => Err(format!("聊天通道错误：{e}")),
            Err(_) => Err("聊天超时".to_string()),
        };

        match outcome {
            Ok(content) => {
                let _ = tx_task.send(sse_frame(serde_json::json!({
                    "done": true,
                    "content": content,
                })));
            }
            Err(e) => {
                log::warn!("[voice-stream] 回复失败：{e}");
                let _ = tx_task.send(sse_frame(serde_json::json!({ "error": e })));
            }
        }

        publish_chat_activity(&event_bus, &task_peer, &task_source, "assistant");
        event_bus.do_send(Unsubscribe {
            topic: "llm.chunk".into(),
            recipient: forwarder.recipient(),
        });
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|line| (Ok::<_, actix_web::Error>(web::Bytes::from(line)), rx))
    });

    HttpResponse::Ok()
        .insert_header(("Content-Type", "text/event-stream; charset=utf-8"))
        .insert_header(("Cache-Control", "no-cache"))
        .insert_header(("Connection", "keep-alive"))
        // 反代（caddy）默认会攒够一块再转发，显式关掉才不会把首包卡住。
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(body_stream)
}
