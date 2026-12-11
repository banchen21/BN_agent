//! 接听决策：悦悦自己决定要不要接这通电话。
//!
//! 三层判断，从便宜到贵：
//! 1. **硬规则**（不看她心情，永远生效）：同一时间只接一通；免打扰时段不接视频。
//! 2. **LLM 判断**（`answer_policy` 为 `llm` / `hybrid`）：把「现在几点、谁打来的、
//!    请求的是语音还是视频、最近聊到哪儿」交给她，她返回 `accept` / `decline` +
//!    一句给用户的话。
//! 3. **兜底**：LLM 未配置、超时、返回解析不出来 —— 一律接。
//!    宁可误接，也不能因为决策模块出问题让人打不进来。
//!
//! 时间一律按配置的 `utc_offset_hours`（默认东八区）折算，不依赖系统时区。

use crate::config::{AnswerPolicy, CallConfig};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 客户端带过来的最近对话（只用最后几条，太多的历史反而稀释重点）。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct HistoryLine {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: String,
}

/// 一次来电的全部上下文。
pub struct CallContext<'a> {
    pub media_type: &'a str,
    pub user_name: &'a str,
    pub history: &'a [HistoryLine],
    /// 已有别的房间在通话中（进程级 agent 表非空）。
    pub busy: bool,
    /// 最近几次拒接时她说过的原话（插件维护，最多几条）。
    /// 唯一用途：提醒模型换个说法，别每次都用同一句。
    pub recent_replies: &'a [String],
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Accept {
        /// 接之前「响铃」多久，模拟她拿起手机的那点延迟。
        ring_ms: u64,
        /// 决策依据（写日志用，不给用户看）。
        note: String,
    },
    Decline {
        /// 内部原因（日志 / 排查）。
        reason: String,
        /// 给用户看的一句话，聊天记录与提示条用它。
        reply: String,
    },
}

/// 上一次拒接留下的标记：谁的、什么类型、什么时候。
///
/// 用途只有一个——判断这次是不是「刚被拒又立刻打回来」。真人被吵醒后把手机按成静音，
/// 你再连拨几次也是没人接，不会每次换一句新借口回你。
#[derive(Debug, Clone)]
pub struct DeclineMark {
    pub peer: String,
    pub media_type: String,
    pub at: SystemTime,
}

/// 这次拨打是不是冷却窗内的重拨。
///
/// `cooldown_secs == 0` 表示不启用（每次照常问她）；会话或通话类型不同都不算重拨
/// ——刚拒了视频又改打语音，是另一个决定。
pub fn is_repeat_redial(
    last: Option<&DeclineMark>,
    peer: &str,
    media_type: &str,
    now: SystemTime,
    cooldown_secs: u64,
) -> bool {
    if cooldown_secs == 0 {
        return false;
    }
    let Some(last) = last else {
        return false;
    };
    if last.peer != peer || last.media_type != media_type {
        return false;
    }
    match now.duration_since(last.at) {
        Ok(gap) => gap < Duration::from_secs(cooldown_secs),
        // 时钟被往回调过：当重拨处理，总比再吵她一次好。
        Err(_) => true,
    }
}

// ── 时间 ────────────────────────────────────────────────────────────────────

/// 按 UTC 偏移折算出来的「本地」小时与分钟。
pub fn local_hour_minute(now: SystemTime, offset_hours: i32) -> (u32, u32) {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let local = secs + i64::from(offset_hours) * 3600;
    let minutes_of_day = ((local % 86_400) + 86_400) % 86_400;
    (
        (minutes_of_day / 3600) as u32,
        ((minutes_of_day % 3600) / 60) as u32,
    )
}

fn parse_hhmm(raw: &str) -> Option<u32> {
    let (h, m) = raw.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

/// `"23:30-07:00"` → `(1410, 420)`；跨零点（start > end）由调用方处理。
pub fn parse_quiet_hours(raw: &str) -> Option<(u32, u32)> {
    let (start, end) = raw.split_once('-')?;
    Some((parse_hhmm(start)?, parse_hhmm(end)?))
}

/// 当前时刻是否落在免打扰区间（支持跨零点）。
pub fn in_quiet_hours(now: SystemTime, offset_hours: i32, raw: &str) -> bool {
    let Some((start, end)) = parse_quiet_hours(raw) else {
        return false;
    };
    if start == end {
        return false;
    }
    let (h, m) = local_hour_minute(now, offset_hours);
    let cur = h * 60 + m;
    if start < end {
        cur >= start && cur < end
    } else {
        cur >= start || cur < end
    }
}

fn weekday_cn(now: SystemTime, offset_hours: i32) -> &'static str {
    const NAMES: [&str; 7] = [
        "周四", "周五", "周六", "周日", "周一", "周二", "周三",
    ];
    let secs = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = (secs + i64::from(offset_hours) * 3600).div_euclid(86_400);
    // 1970-01-01 是周四
    NAMES[(days.rem_euclid(7)) as usize]
}

// ── 规则层 ──────────────────────────────────────────────────────────────────

/// 比对用的归一化：只留文字，去掉标点空白，免得「忙完叫我」和「忙完，叫我～」
/// 被当成两句话。
fn normalize_for_cmp(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn bigrams(normalized: &str) -> Vec<String> {
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() < 2 {
        return vec![normalized.to_string()];
    }
    chars.windows(2).map(|w| w.iter().collect::<String>()).collect()
}

/// 两句话的相似度（0..=1，字符二元组重合率）。
fn overlap(a: &str, b: &str) -> f32 {
    let (a, b) = (normalize_for_cmp(a), normalize_for_cmp(b));
    if a.chars().count() < 2 || b.chars().count() < 2 {
        return if a == b { 1.0 } else { 0.0 };
    }
    if a == b {
        return 1.0;
    }
    // 一句被另一句原样包住，基本就是「换个壳子还回来」。
    let contains = (a.chars().count() >= 4 && b.contains(&a))
        || (b.chars().count() >= 4 && a.contains(&b));
    if contains {
        return 0.95;
    }
    let (ba, bb) = (bigrams(&a), bigrams(&b));
    let hit = ba.iter().filter(|g| bb.contains(g)).count();
    hit as f32 / ba.len().max(1) as f32
}

/// 最长公共子串长度（按字符算）。句子短，直接 DP。
fn lcs_len(a: &str, b: &str) -> usize {
    let a: Vec<char> = normalize_for_cmp(a).chars().collect();
    let b: Vec<char> = normalize_for_cmp(b).chars().collect();
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let mut prev = vec![0usize; b.len() + 1];
    let mut best = 0usize;
    for i in 1..=a.len() {
        let mut cur = vec![0usize; b.len() + 1];
        for j in 1..=b.len() {
            if a[i - 1] == b[j - 1] {
                cur[j] = prev[j - 1] + 1;
                best = best.max(cur[j]);
            }
        }
        prev = cur;
    }
    best
}

/// 「这句是不是从他/她自己刚说过的话里抠出来的」。
///
/// 只看重合率不够：她把自己那句「忙完叫我」再配上「先不接」还回来，
/// 重合率只有一半，但听感就是复读。所以再补一条「半句整段照搬」。
fn reuses(old: &str, reply: &str) -> bool {
    let reply_len = normalize_for_cmp(reply).chars().count();
    if reply_len == 0 {
        return false;
    }
    if overlap(old, reply) >= 0.45 {
        return true;
    }
    let shared = lcs_len(old, reply);
    // 连着 4 个字一模一样、而且占了回复的一半以上 → 就是在照搬。
    shared >= 4 && shared * 2 >= reply_len
}

/// 这句回复是不是在复述最近对话（或自己最近拒接时说过的话）。
///
/// 提示词已经写过「别复述」，但模型照样会把话还回去；这里做硬检查，
/// 命中了就让它重说一次。
fn reply_echoes(reply: &str, ctx: &CallContext<'_>) -> bool {
    if reply.trim().is_empty() {
        return false;
    }
    // 1) 自己最近拒接时说过的话，一个词都别照抄。
    if ctx.recent_replies.iter().any(|prev| reuses(prev, reply)) {
        return true;
    }
    // 2) 对话里自己刚说过的：半句照搬也算复读。
    if ctx
        .history
        .iter()
        .filter(|line| line.role == "assistant")
        .any(|line| reuses(&line.content, reply))
    {
        return true;
    }
    // 3) 把他的话换个说法还回去：只有整段照抄才算——
    //    「他在开会」这个原因本身是可以提的，提了才显得知道发生了什么。
    ctx.history.iter().filter(|line| line.role != "assistant").any(|line| {
        overlap(reply, &line.content) >= 0.75 || lcs_len(reply, &line.content) >= 6
    })
}

/// 硬规则给出的「必须拒」约束：只说原因，话术交给模型。
///
/// 以前这里连回话一起写死（占线/免打扰共 10 句），听几次就能听出是录音；
/// 现在规则只负责「接不接」这个结论，怎么说是模型的事。
pub fn forced_decline(config: &CallConfig, ctx: &CallContext, now: SystemTime) -> Option<String> {
    if ctx.busy {
        return Some("已经有一通电话在进行".to_string());
    }
    let quiet = in_quiet_hours(now, config.utc_offset_hours, &config.quiet_hours);
    if quiet {
        if ctx.media_type == "video" && !config.quiet_video_allowed {
            return Some(format!("免打扰时段 {} 里不接视频", config.quiet_hours));
        }
        if !config.quiet_audio_allowed {
            return Some(format!("免打扰时段 {} 里不接语音", config.quiet_hours));
        }
    }
    None
}

/// 只从模型输出里取 `reply`，不关心 `accept`——「必须拒」的场景下结论已经定了。
fn parse_reply_field(raw: &str) -> Option<String> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end <= start {
        return None;
    }
    let value: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    value
        .get("reply")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// ── LLM 层 ──────────────────────────────────────────────────────────────────

const SYSTEM_PROMPT: &str = "\
你叫悦悦，是一个有自己作息、情绪和事情的女生，正在用手机。现在有人给你打电话，\
你要决定接不接，就像真的拿起手机看一眼那样。

先看【最近对话】，它是你判断的最主要依据：
- 他明确说过「别接」「先别打扰我」「我等下再说」「我忙着/在开会/在开车」→ 拒，\
这时候接会觉得你没眼力。
- 你刚说过要忙、要开会、要出门、要去洗澡、要睡了、要写东西 → 拒。
- 你俩刚吵过、你语气还冷着 → 拒一次很正常。
- 他刚说「等下打给你」「我打个电话给你」→ 接。
- 你刚说「我在等你说」「那你打给我」→ 接。

再看时间和通话类型：
- 深夜或清晨的视频：你嫌麻烦、不想开灯露脸 → 可以拒（语音还能接）。
- 深夜里你已经说过要睡了 → 拒。

其它情况就接，别为了显得有性格而拒，也别编造你不知道的行程。
他明确说过不想被打扰的，优先于你自己想不想接。

拒的时候 reply 就是你随手回的那一句话：
- 必须点出这次的具体原因（在开会、要去洗澡、还在气头上…），别写「现在不太方便」\
这种谁都能用的空话。
- 不要复述【最近对话】里已经出现过的话，包括你自己刚说的那句；也别把他的话换个说法\
还回去（他说「忙完叫我」，你就别再来一句「忙完喊我」）。
- 换个角度：说你此刻在做什么、或者你什么时候回他，而不是重复他的请求。
- 每次换个说法：别用「忙完叫我」「等下说」「晚点再说」当开头，也别重复你最近说过的句子。
- 20 字以内，口语，不要客服腔，不要解释一大段。

只输出一个 JSON 对象，不要解释、不要 markdown 代码块：
{\"accept\": true 或 false, \"reason\": \"为什么（20字以内，给自己看的）\", \
\"reply\": \"若拒接，发给对方的一句话（口语，20字以内，你的语气，贴合这次的原因）\", \
\"ring_seconds\": 0到3的整数（接的话，你想让电话多响一会儿再接）}";

fn build_user_prompt(
    config: &CallConfig,
    ctx: &CallContext,
    now: SystemTime,
) -> String {
    let (h, m) = local_hour_minute(now, config.utc_offset_hours);
    let quiet = in_quiet_hours(now, config.utc_offset_hours, &config.quiet_hours);
    let kind = if ctx.media_type == "video" { "视频通话" } else { "语音通话" };
    let mut out = String::new();
    out.push_str(&format!(
        "现在：{} {:02}:{:02}（{}）{}\n",
        weekday_cn(now, config.utc_offset_hours),
        h,
        m,
        if quiet { "免打扰时段" } else { "正常时段" },
        if ctx.busy { "；你手头正有一通电话" } else { "；手头没别的事" }
    ));
    out.push_str(&format!(
        "来电：{}，{}\n",
        if ctx.user_name.trim().is_empty() { "他" } else { ctx.user_name.trim() },
        kind
    ));
    if !ctx.history.is_empty() {
        out.push_str("最近对话（由旧到新）：\n");
        for line in ctx.history {
            let text = line.content.trim();
            if text.is_empty() {
                continue;
            }
            let clipped: String = text.chars().take(160).collect();
            let who = match line.role.as_str() {
                "assistant" => "你",
                _ => "他",
            };
            out.push_str(&format!("{who}：{clipped}\n"));
        }
    }
    out.push_str("决定接不接。");
    if !ctx.recent_replies.is_empty() {
        out.push_str("\n你最近拒接时说过的话（这次必须换个说法，一个词都别照抄）：\n");
        for line in ctx.recent_replies.iter().take(3) {
            out.push_str(&format!("- {line}\n"));
        }
    }
    out
}

/// 从模型输出里抠出第一个 JSON 对象并解析。
/// 容忍 ```json 包裹、前后废话、`accept` 写成字符串 "true" 之类。
pub fn parse_llm_reply(raw: &str) -> Option<(bool, String, String, u64)> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end <= start {
        return None;
    }
    let value: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let accept = match value.get("accept") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "1" | "accept" | "接"
        ),
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => return None,
    };
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let reply = value
        .get("reply")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let ring = value
        .get("ring_seconds")
        .and_then(|v| match v {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        })
        .unwrap_or(1);
    Some((accept, reason, reply, ring))
}

/// 目标是不是本机地址（本机请求一律不走代理）。
fn is_local_endpoint(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["//127.0.0.1", "//localhost", "//0.0.0.0", "//[::1]"]
        .iter()
        .any(|host| lower.contains(host))
}

/// 真正打 LLM（异步）。由调用方用插件自己的 runtime 跑，超时由 `answer_timeout_ms` 控制。
///
/// `hint` 用于「重说一次」：第一版回复在复述最近对话时，把它附在末尾提要求。
pub async fn ask_llm(
    config: &CallConfig,
    ctx: &CallContext<'_>,
    now: SystemTime,
    hint: Option<&str>,
) -> Result<String, String> {
    let base = std::env::var("LLM_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| "LLM_BASE_URL 未配置".to_string())?;
    let key = std::env::var("LLM_API_KEY")
        .or_else(|_| std::env::var("OPENAI_API_KEY"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| "LLM_API_KEY 未配置".to_string())?;
    let model = if config.answer_model.trim().is_empty() {
        std::env::var("LLM_MODEL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "gpt-4o-mini".to_string())
    } else {
        config.answer_model.trim().to_string()
    };

    let url = format!("{}/chat/completions", base.trim_end_matches('/'));
    let mut user_prompt = build_user_prompt(config, ctx, now);
    if let Some(hint) = hint {
        user_prompt.push_str("\n\n");
        user_prompt.push_str(hint);
    }
    let body = json!({
        "model": model,
        "messages": [
            { "role": "system", "content": SYSTEM_PROMPT },
            { "role": "user", "content": user_prompt },
        ],
        // 决策要快：推理模型会把预算全花在思考链上，2 秒内 content 还是 null。
        "thinking": { "type": "disabled" },
        "temperature": 0.6,
        "max_tokens": 400,
        "stream": false,
    });

    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_millis(config.answer_timeout_ms));
    // 本机地址必须绕开系统代理：机器上配了 HTTP_PROXY 时，reqwest 会把
    // 127.0.0.1 的请求也丢给代理，结果是「连接失败 → 永远按接听兜底」，
    // 看起来像是决策模块坏了（实际是被代理劫持）。
    if is_local_endpoint(&url) {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| format!("构建 HTTP 客户端失败：{e}"))?;
    let response = client
        .post(&url)
        .bearer_auth(key)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("请求 LLM 失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!("LLM 返回 HTTP {}", response.status()));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|e| format!("LLM 响应不是 JSON：{e}"))?;
    payload
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "LLM 响应里没有 choices[0].message.content".to_string())
}

// ── 主入口 ──────────────────────────────────────────────────────────────────

fn clamp_ring(config: &CallConfig, seconds: u64) -> u64 {
    let wanted = seconds.saturating_mul(1000);
    wanted.clamp(config.ring_min_ms, config.ring_max_ms.max(config.ring_min_ms))
}

/// 默认「拿起手机」的延迟：在配置区间里按当前时间取一个伪随机值，
/// 免得每次都是一模一样的节奏。
fn default_ring(config: &CallConfig, now: SystemTime) -> u64 {
    let min = config.ring_min_ms;
    let max = config.ring_max_ms.max(min);
    if max == min {
        return min;
    }
    let seed = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_millis() as u64;
    min + seed % (max - min + 1)
}

/// 问模型要一句「必须拒」时用的回话。
///
/// 结论已经由规则定了，这里只要措辞——所以明确告诉它 accept 必须是 false，
/// 省得它又想接。
fn forced_decline_hint(reason: &str) -> String {
    format!(
        "补充：这通电话你现在确实接不了（{reason}），accept 必须是 false。\
         现在只写 reply：一句口语，说清你为什么这会儿接不了、或者什么时候回他，\
         20 字以内，别用「现在不太方便」这种空话。"
    )
}

/// 决策主入口。
///
/// `ask` 是「问模型要一段文本」的闭包（参数是补充提示，第一次为 None），
/// 出错就回退到默认——这样单测里可以塞假数据。
pub fn decide_with<F>(
    config: &CallConfig,
    ctx: &CallContext<'_>,
    now: SystemTime,
    mut ask: F,
) -> Decision
where
    F: FnMut(Option<&str>) -> Result<String, String>,
{
    // auto = 旧行为：无条件接，硬规则也不拦。
    if config.answer_policy == AnswerPolicy::Auto {
        return Decision::Accept {
            ring_ms: default_ring(config, now),
            note: "策略 auto：直接接".into(),
        };
    }

    // 规则层只给结论（接不了 + 为什么），话术照样由模型写。
    // 模型不可用时宁可不给回话（客户端有兜底文案），也不塞一句写死的。
    if let Some(reason) = forced_decline(config, ctx, now) {
        // rules 策略的意思是「完全按规则，别问模型」——那就连措辞也不问。
        if config.answer_policy == AnswerPolicy::Rules {
            return Decision::Decline {
                reason,
                reply: String::new(),
            };
        }
        let hint = forced_decline_hint(&reason);
        let mut reply = ask(Some(&hint))
            .ok()
            .and_then(|raw| parse_reply_field(&raw))
            .unwrap_or_default();
        if reply.is_empty() {
            // 一次重试：模型偶尔只回 {"accept": false}，不带 reply。
            reply = ask(Some(&format!("{hint}另外：reply 不能为空。")))
                .ok()
                .and_then(|raw| parse_reply_field(&raw))
                .unwrap_or_default();
        }
        reply = rewrite_if_echoing(&mut ask, ctx, reply);
        return Decision::Decline { reason, reply };
    }

    let policy = config.answer_policy;
    if policy == AnswerPolicy::Rules {
        return Decision::Accept {
            ring_ms: default_ring(config, now),
            note: "策略 rules：硬规则没拦，直接接".into(),
        };
    }

    match ask(None) {
        Ok(raw) => match parse_llm_reply(&raw) {
            Some((true, _, _, ring)) => Decision::Accept {
                ring_ms: clamp_ring(config, ring),
                note: "LLM 同意接听".into(),
            },
            Some((false, reason, reply, _)) => {
                let reason = if reason.is_empty() {
                    "LLM 拒接".to_string()
                } else {
                    reason
                };
                let reply = rewrite_if_echoing(&mut ask, ctx, reply.trim().to_string());
                Decision::Decline { reason, reply }
            }
            None => Decision::Accept {
                ring_ms: default_ring(config, now),
                note: format!("LLM 输出无法解析，按接听处理：{}", raw.chars().take(80).collect::<String>()),
            },
        },
        Err(e) => Decision::Accept {
            ring_ms: default_ring(config, now),
            note: format!("LLM 不可用（{e}），按接听处理"),
        },
    }
}

/// 回话在复述最近对话时，让模型重说（最多两次）。
///
/// 没有任何写死的备选句子：两次都还在复述，就挑重合度最低的那句发出去，
/// 至少不是逐字复读；真的给不出话时返回空串，由客户端兜底。
fn rewrite_if_echoing<F>(ask: &mut F, ctx: &CallContext<'_>, reply: String) -> String
where
    F: FnMut(Option<&str>) -> Result<String, String>,
{
    if reply.is_empty() || !reply_echoes(&reply, ctx) {
        return reply;
    }
    let mut best = reply.clone();
    for round in 1..=2 {
        let hint = if round == 1 {
            format!(
                "注意：你刚才那句「{reply}」跟最近对话里的说法重复了。\
                 换一个完全不同的说法——说你此刻在做什么、或者什么时候回他，\
                 别出现上面任何一个句子里的词。"
            )
        } else {
            format!(
                "还是太像了（「{best}」）。这次说一件你手上正在做的具体小事，\
                 别再用「忙」「等」「会儿」这些词。"
            )
        };
        match ask(Some(&hint)) {
            Ok(raw) => {
                if let Some(next) = parse_reply_field(&raw).or_else(|| {
                    parse_llm_reply(&raw)
                        .map(|(_, _, r, _)| r)
                        .filter(|r| !r.trim().is_empty())
                }) {
                    let next = next.trim().to_string();
                    if !reply_echoes(&next, ctx) {
                        return next;
                    }
                    if overlap(&next, &reply) < overlap(&best, &reply) {
                        best = next;
                    }
                }
            }
            Err(_) => break,
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> CallConfig {
        CallConfig::default()
    }

    fn ctx(media: &'static str, busy: bool) -> CallContext<'static> {
        CallContext {
            media_type: media,
            user_name: "苏雨",
            history: &[],
            busy,
            recent_replies: &[],
        }
    }

    /// 2026-11-13 23:45 北京时间（UTC 15:45），落在免打扰时段内
    fn night() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1794584700)
    }

    /// 2026-11-13 15:00 北京时间（UTC 07:00）
    fn afternoon() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_794_553_200)
    }

    #[test]
    fn local_hour_uses_offset() {
        assert_eq!(local_hour_minute(night(), 8), (23, 45));
        assert_eq!(local_hour_minute(afternoon(), 8), (15, 0));
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        let q = "23:30-07:00";
        assert!(in_quiet_hours(night(), 8, q));
        assert!(!in_quiet_hours(afternoon(), 8, q));
        assert!(!in_quiet_hours(night(), 8, ""));
        assert!(!in_quiet_hours(night(), 8, "坏配置"));
    }

    #[test]
    fn busy_declines_even_at_noon() {
        let c = config();
        assert!(forced_decline(&c, &ctx("audio", true), afternoon()).is_some());
        // 结论归规则，措辞归模型：规则只给原因，不给句子。
        let d = decide_with(&c, &ctx("audio", true), afternoon(), |_| {
            Ok(r#"{"accept": false, "reason": "占线", "reply": "这通还没挂，等我说完找你"}"#.into())
        });
        match d {
            Decision::Decline { reply, .. } => assert_eq!(reply, "这通还没挂，等我说完找你"),
            other => panic!("占线必须拒，实际 {other:?}"),
        }
    }

    /// 默认不该有免打扰：用户没配，就不能替他拒接。
    #[test]
    fn default_config_has_no_quiet_hours() {
        let c = config();
        assert!(c.quiet_hours.is_empty(), "默认免打扰时段应为空，实际 {:?}", c.quiet_hours);
        assert!(forced_decline(&c, &ctx("video", false), night()).is_none());
        assert!(forced_decline(&c, &ctx("audio", false), night()).is_none());
    }

    #[test]
    fn quiet_hours_only_block_video_by_default() {
        let mut c = config();
        c.quiet_hours = "23:30-07:00".to_string();
        assert!(forced_decline(&c, &ctx("video", false), night()).is_some());
        assert!(forced_decline(&c, &ctx("audio", false), night()).is_none());
    }

    /// 模型不可用时也不能退回写死的句子：宁可不给回话（客户端有兜底文案）。
    #[test]
    fn forced_decline_without_llm_has_no_canned_line() {
        let c = config();
        let d = decide_with(&c, &ctx("audio", true), afternoon(), |_| Err("超时".into()));
        match d {
            Decision::Decline { reply, .. } => assert!(reply.is_empty(), "不该有写死的回话：{reply}"),
            other => panic!("占线必须拒，实际 {other:?}"),
        }
    }

    #[test]
    fn rules_policy_never_asks_llm() {
        let mut c = config();
        c.answer_policy = AnswerPolicy::Rules;
        let d = decide_with(&c, &ctx("audio", false), afternoon(), |_| {
            panic!("rules 策略不该调用模型")
        });
        assert!(matches!(d, Decision::Accept { .. }));
    }

    #[test]
    fn llm_decline_is_used() {
        let c = config();
        let d = decide_with(&c, &ctx("audio", false), afternoon(), |_| {
            Ok(r#"```json
{"accept": false, "reason": "在洗澡", "reply": "等我一下，洗完给你拨", "ring_seconds": 0}
```"#
                .into())
        });
        match d {
            Decision::Decline { reply, .. } => assert_eq!(reply, "等我一下，洗完给你拨"),
            other => panic!("应当拒接，实际 {other:?}"),
        }
    }

    #[test]
    fn llm_failure_falls_back_to_accept() {
        let c = config();
        let d = decide_with(&c, &ctx("video", false), afternoon(), |_| Err("超时".into()));
        assert!(matches!(d, Decision::Accept { .. }));
    }

    #[test]
    fn unparsable_llm_output_accepts() {
        let c = config();
        let d = decide_with(&c, &ctx("audio", false), afternoon(), |_| Ok("我觉得可以接吧".into()));
        assert!(matches!(d, Decision::Accept { .. }));
    }

    #[test]
    fn redial_within_cooldown_is_repeat() {
        let mark = DeclineMark {
            peer: "android:yueyue".into(),
            media_type: "video".into(),
            at: night(),
        };
        // 20 秒后又打视频 → 重拨（这次不该再生成一句新回话）
        let soon = night() + Duration::from_secs(20);
        assert!(is_repeat_redial(Some(&mark), "android:yueyue", "video", soon, 180));
        // 过了冷却窗 → 重新问她
        let later = night() + Duration::from_secs(181);
        assert!(!is_repeat_redial(Some(&mark), "android:yueyue", "video", later, 180));
        // 换了通话类型或换了人 → 不是重拨
        assert!(!is_repeat_redial(Some(&mark), "android:yueyue", "audio", soon, 180));
        assert!(!is_repeat_redial(Some(&mark), "web:default", "video", soon, 180));
        // 关闭冷却 / 没有历史 → 都不是重拨
        assert!(!is_repeat_redial(Some(&mark), "android:yueyue", "video", soon, 0));
        assert!(!is_repeat_redial(None, "android:yueyue", "video", soon, 180));
    }

    #[test]
    fn clock_rollback_counts_as_repeat() {
        // 记录在 23:45，当前却回到 15:00（系统时间被往回调）→ 当重拨，别再吵她一次。
        let mark = DeclineMark {
            peer: "p".into(),
            media_type: "audio".into(),
            at: night(),
        };
        assert!(is_repeat_redial(Some(&mark), "p", "audio", afternoon(), 180));
    }

    #[test]
    fn echo_detection_catches_paraphrase() {
        // 把自己的话接上半句还回来 → 算复读
        assert!(reuses("好，那你先去忙，忙完叫我", "忙完叫我，先不接"));
        assert!(reuses("那我先不接啦", "那我先不接啦"));
        // 只是话题相同、换角度说自己在做什么 → 不算
        assert!(!reuses("准备去洗澡了", "我这边还在冲头发，一会儿回你"));
        assert!(!reuses("我十分钟后要开个会", "会还得一会儿，散了我拨给你"));
        // 他说的「忙完」和她的「忙完」只是部分撞词，不该一刀切成复读
        assert!(overlap("忙完喊我", "忙完叫我") > 0.3);
    }

    #[test]
    fn echoing_reply_is_retried_once() {
        let mut c = config();
        c.answer_policy = AnswerPolicy::Llm; // 走模型层
        let history = vec![
            HistoryLine {
                role: "user".into(),
                content: "我十分钟后要开个会，等下别接我电话".into(),
            },
            HistoryLine {
                role: "assistant".into(),
                content: "好，那你先去忙，忙完叫我".into(),
            },
        ];
        let ctx = CallContext {
            media_type: "audio",
            user_name: "苏雨",
            history: &history,
            busy: false,
            recent_replies: &[],
        };
        // 第一次复述了他的话，第二次才说人话。
        let mut calls = 0;
        let d = decide_with(&c, &ctx, afternoon(), |hint| {
            calls += 1;
            if calls == 1 {
                assert!(hint.is_none());
                Ok(r#"{"accept": false, "reason": "在开会", "reply": "忙完叫我，先不接"}"#.into())
            } else {
                assert!(hint.is_some(), "重说时要带上提示");
                Ok(r#"{"accept": false, "reason": "在开会", "reply": "会还没散，散了我拨给你"}"#.into())
            }
        });
        match d {
            Decision::Decline { reply, .. } => {
                assert_eq!(reply, "会还没散，散了我拨给你");
                assert!(!reply_echoes(&reply, &ctx));
            }
            other => panic!("应当拒接，实际 {other:?}"),
        }
        assert_eq!(calls, 2);
    }

    #[test]
    fn echo_twice_keeps_the_least_similar_line() {
        let mut c = config();
        c.answer_policy = AnswerPolicy::Llm;
        let history = vec![HistoryLine {
            role: "user".into(),
            content: "等下别接我电话，我在开会".into(),
        }];
        let ctx = CallContext {
            media_type: "audio",
            user_name: "苏雨",
            history: &history,
            busy: false,
            recent_replies: &[],
        };
        // 每次都在复述，但第二句重合得少一点 → 用第二句，不回退任何写死的话。
        let mut calls = 0;
        let d = decide_with(&c, &ctx, afternoon(), |_| {
            calls += 1;
            if calls == 1 {
                Ok(r#"{"accept": false, "reason": "在开会", "reply": "我在开会呢，等下别接"}"#.into())
            } else {
                Ok(r#"{"accept": false, "reason": "在开会", "reply": "桌上一堆资料要对，散了我喊你"}"#.into())
            }
        });
        match d {
            Decision::Decline { reply, .. } => assert_eq!(reply, "桌上一堆资料要对，散了我喊你"),
            other => panic!("应当拒接，实际 {other:?}"),
        }
        assert!(calls >= 2, "复述时必须再问一次");
    }

    #[test]
    fn ring_seconds_are_clamped() {
        let mut c = config();
        c.ring_min_ms = 300;
        c.ring_max_ms = 1200;
        assert_eq!(clamp_ring(&c, 0), 300);
        assert_eq!(clamp_ring(&c, 1), 1000);
        assert_eq!(clamp_ring(&c, 9), 1200);
    }

    #[test]
    fn accept_string_and_number_are_tolerated() {
        assert!(parse_llm_reply(r#"{"accept":"true"}"#).unwrap().0);
        assert!(!parse_llm_reply(r#"{"accept":0}"#).unwrap().0);
        assert!(parse_llm_reply("没有 JSON").is_none());
    }

    /// 真打模型的联调用例（默认忽略，不走 CI）。改提示词时用它快速看效果：
    /// `LLM_BASE_URL=... LLM_API_KEY=... LLM_MODEL=... \
    ///  cargo test -p call-livekit-plugin decide_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn decide_live() {
        fn line(role: &str, content: &str) -> HistoryLine {
            HistoryLine {
                role: role.into(),
                content: content.into(),
            }
        }
        let scenarios: Vec<(&str, &str, bool, Vec<HistoryLine>)> = vec![
            (
                "他要开会，说了别接",
                "audio",
                true,
                vec![
                    line("user", "我十分钟后要开个会，等下别接我电话"),
                    line("assistant", "好，那你先去忙，忙完叫我"),
                ],
            ),
            ("没上下文，普通下午", "audio", false, vec![]),
            (
                "她刚说要去洗澡",
                "audio",
                true,
                vec![
                    line("user", "在干嘛"),
                    line("assistant", "刚洗完头，准备去洗澡了"),
                ],
            ),
            (
                "他说等下打给你",
                "audio",
                false,
                vec![
                    line("user", "我先去拿个外卖，等下打给你"),
                    line("assistant", "行，我等你电话"),
                ],
            ),
            (
                "吵完架她还在气头上",
                "audio",
                true,
                vec![
                    line("user", "你爱怎么想怎么想吧"),
                    line("assistant", "行，那我不说了，你也别来找我"),
                ],
            ),
        ];
        let c = CallConfig::default();
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        for (label, media, busy, history) in scenarios {
            let ctx = CallContext {
                media_type: media,
                user_name: "苏雨",
                history: &history,
                busy,
                recent_replies: &[],
            };
            let verdict = match rt.block_on(ask_llm(&c, &ctx, afternoon(), None)) {
                Ok(raw) => parse_llm_reply(&raw)
                    .map(|(a, r, reply, ring)| {
                        format!("accept={a} ring={ring} reason={r} reply={reply}")
                    })
                    .unwrap_or_else(|| format!("解析失败：{raw}")),
                Err(e) => format!("调用失败：{e}"),
            };
            println!("【{label}】{verdict}");
        }
    }
}
