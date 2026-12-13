//! JEV（TypeSafe System One）HTTP 客户端。
//!
//! 请求形态：`POST {base}/systemone`，Bearer 鉴权，
//! body `{model, state, questions}`；响应取 `answers`。
//!
//! 使用 blocking 客户端：宿主在 `spawn_blocking` 线程里执行工具，
//! 这里不持有跨调用的 runtime，避免插件卸载时在 async 上下文里 drop runtime。

use crate::config::JevConfig;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const MAX_ERROR_BODY_CHARS: usize = 500;
const MAX_PARSE_ERROR_BODY_CHARS: usize = 300;

#[derive(Debug, Clone)]
pub struct DecisionOutput {
    pub model: String,
    pub answers: Value,
    pub usage: Value,
    pub elapsed_ms: u64,
}

pub struct JevClient {
    http: reqwest::blocking::Client,
    config: JevConfig,
}

impl JevClient {
    pub fn new(config: JevConfig) -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(config.timeout_ms))
            // Command Code 代理的 Cloudflare 会拦无 UA 请求（error 1010），这里固定带上插件标识。
            .user_agent(concat!("bn-agent-jev-plugin/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("创建 JEV HTTP 客户端失败：{e}"))?;
        Ok(Self { http, config })
    }

    pub fn decide(&self, state: &Value, questions: &Value) -> Result<DecisionOutput, String> {
        if self.config.api_key.trim().is_empty() {
            return Err(
                "未配置 JEV API Key：请在插件配置 jev-plugin 的 api_key 中填写 TypeSafe 密钥，\
                 或设置环境变量 TYPESAFE_API_KEY"
                    .into(),
            );
        }

        let url = self.config.systemone_url();
        let started = Instant::now();
        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.config.api_key)
            .json(&json!({
                "model": self.config.model,
                "state": state,
                "questions": questions,
            }))
            .send()
            .map_err(|e| describe_reqwest_error(&e, &url, self.config.timeout_ms))?;

        let status = response.status();
        let body = response
            .text()
            .map_err(|e| format!("读取 JEV 响应失败：{e}"))?;

        if !status.is_success() {
            return Err(format!(
                "JEV 返回 HTTP {}：{}",
                status.as_u16(),
                truncate(&body, MAX_ERROR_BODY_CHARS)
            ));
        }

        let parsed: Value = serde_json::from_str(&body).map_err(|e| {
            format!(
                "JEV 响应不是合法 JSON：{e}（原文：{}）",
                truncate(&body, MAX_PARSE_ERROR_BODY_CHARS)
            )
        })?;
        let answers = parsed
            .get("answers")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or("JEV 响应缺少 answers 对象")?;
        let model = parsed
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.model)
            .to_string();
        let usage = parsed.get("usage").cloned().unwrap_or_else(|| json!({}));

        Ok(DecisionOutput {
            model,
            answers,
            usage,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }
}

fn describe_reqwest_error(err: &reqwest::Error, url: &str, timeout_ms: u64) -> String {
    if err.is_timeout() {
        format!("JEV 请求超时（{timeout_ms}ms）：{url}")
    } else if err.is_connect() {
        format!("无法连接 JEV（{url}）：{err}")
    } else {
        format!("JEV 请求失败：{err}")
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_keeps_short_text_and_marks_long_text() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc…");
    }
}
