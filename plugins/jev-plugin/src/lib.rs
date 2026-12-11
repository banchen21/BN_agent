//! jev-plugin — TypeSafe JEV（System One）结构化决策判定插件。
//!
//! 注册两个工具：
//! - `jev_decide`：任意 choice / noul / score 问题，原样交给 JEV 判定；
//! - `jev_choose`：在 2–8 个候选中做一次 choice 决策，返回最优项与概率。
//!
//! JEV 不生成自由文本，只返回带置信度的结构化答案，适合让 Agent
//! 在方案选择、是否判断、风险/完成度打分上少做无效推理。

mod client;
mod config;

use client::JevClient;
use config::{JevConfig, PLUGIN_NAME};
use plugin_interface::*;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

const TOOL_DECIDE: &str = "jev_decide";
const TOOL_CHOOSE: &str = "jev_choose";

// ── 共享状态 ────────────────────────────────────────────────────

struct SharedState {
    config: JevConfig,
    logger: PluginLogger,
}

impl SharedState {
    /// 每次调用都新建 client：工具在 `spawn_blocking` 线程执行，
    /// client 的 runtime 在同一线程创建/销毁，不会跨进 async 上下文。
    fn decide(&self, state: &Value, questions: &Value) -> Result<client::DecisionOutput, String> {
        let client = JevClient::new(self.config.clone())?;
        client.decide(state, questions)
    }
}

// ── 参数校验 ────────────────────────────────────────────────────

/// 校验并取出 `jev_decide` 的 state / questions。
fn validate_decide_args(args: &Value) -> Result<(Value, Value), String> {
    let obj = args.as_object().ok_or("参数必须是 JSON 对象")?;
    let state = obj
        .get("state")
        .filter(|value| value.is_object())
        .ok_or("缺少 state 或 state 不是 JSON 对象")?;
    let questions = obj
        .get("questions")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
        .ok_or("questions 必须是非空对象（问题名 → 问题定义）")?;

    for (name, question) in questions {
        let question = question
            .as_object()
            .ok_or_else(|| format!("问题 '{name}' 必须是 JSON 对象"))?;
        let question_type = question
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("问题 '{name}' 缺少 type"))?;
        if !matches!(question_type, "choice" | "noul" | "score") {
            return Err(format!(
                "问题 '{name}' 的 type 必须是 choice / noul / score（收到 {question_type}）"
            ));
        }
        if question
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .is_none()
        {
            return Err(format!("问题 '{name}' 缺少非空的 instructions"));
        }

        match question_type {
            "choice" => {
                let criteria = question
                    .get("criteria")
                    .and_then(Value::as_object)
                    .filter(|map| map.len() >= 2)
                    .ok_or_else(|| format!("choice 问题 '{name}' 的 criteria 至少需要 2 个选项"))?;
                if criteria
                    .iter()
                    .any(|(key, value)| key.trim().is_empty() || !value.is_string())
                {
                    return Err(format!(
                        "choice 问题 '{name}' 的 criteria 必须是「选项编码 → 描述字符串」对象"
                    ));
                }
            }
            "noul" => {
                if let Some(criteria) = question.get("criteria") {
                    if !criteria.is_object() {
                        return Err(format!(
                            "noul 问题 '{name}' 的 criteria 必须是「true/false → 判定标准」对象"
                        ));
                    }
                }
            }
            "score" => {
                if let Some(criteria) = question.get("criteria") {
                    let anchors = criteria.as_array().filter(|list| !list.is_empty());
                    let anchors = anchors.ok_or_else(|| {
                        format!("score 问题 '{name}' 的 criteria 必须是非空字符串数组")
                    })?;
                    if anchors.iter().any(|anchor| !anchor.is_string()) {
                        return Err(format!(
                            "score 问题 '{name}' 的 criteria 必须是非空字符串数组"
                        ));
                    }
                }
            }
            _ => unreachable!("type checked above"),
        }
    }

    Ok((state.clone(), Value::Object(questions.clone())))
}

#[derive(Debug, Deserialize)]
struct ChooseArgs {
    question: String,
    options: Map<String, Value>,
    #[serde(default)]
    state: Option<Value>,
}

/// 把 `jev_choose` 的简化参数翻译成 JEV 的 choice 问题。
fn build_choose_request(args: &Value) -> Result<(Value, Value), String> {
    let parsed: ChooseArgs =
        serde_json::from_value(args.clone()).map_err(|e| format!("参数解析失败：{e}"))?;
    let question = parsed.question.trim().to_string();
    if question.is_empty() {
        return Err("question 不能为空".into());
    }
    if !(2..=8).contains(&parsed.options.len()) {
        return Err(format!(
            "options 需要 2–8 个候选（收到 {} 个）",
            parsed.options.len()
        ));
    }

    let mut criteria = Map::new();
    for (key, value) in parsed.options {
        let key = key.trim().to_string();
        if key.is_empty() {
            return Err("options 的候选 id 不能为空".into());
        }
        let description = value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("候选 '{key}' 的描述必须是非空字符串"))?;
        criteria.insert(key, json!(description));
    }

    let mut state = match parsed.state {
        None => json!({}),
        Some(value) if value.is_object() => value,
        Some(_) => return Err("state 必须是 JSON 对象".into()),
    };
    state
        .as_object_mut()
        .expect("state object checked above")
        .insert("question".into(), json!(question));

    let questions = json!({
        "decision": {
            "type": "choice",
            "instructions": format!(
                "{question} 只从给定候选中选择最匹配的一个，不要创造新选项。"
            ),
            "criteria": criteria
        }
    });
    Ok((state, questions))
}

// ── 工具：jev_decide ────────────────────────────────────────────

struct DecideTool {
    state: Arc<SharedState>,
}

impl ToolExecutor for DecideTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: TOOL_DECIDE.into(),
            description: "用 TypeSafe JEV（System One）做结构化决策判定，不生成自由文本。\
                适合在多个方案/分类中选一个（choice）、判断是否（noul）、给完成度或风险打分（score）。\
                返回每个问题的答案、confidence 与 probabilities。state 放事实与约束，\
                questions 放原子问题；一次问多个独立问题比多轮调用快。不要放 API Key 等密钥。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "state": {
                        "type": "object",
                        "description": "交给 JEV 的全部事实、上下文、候选与约束。"
                    },
                    "questions": {
                        "type": "object",
                        "minProperties": 1,
                        "description": "问题名 → 问题定义。",
                        "additionalProperties": {
                            "type": "object",
                            "properties": {
                                "type": {
                                    "type": "string",
                                    "enum": ["choice", "noul", "score"]
                                },
                                "instructions": {
                                    "type": "string",
                                    "minLength": 1,
                                    "description": "该问题要判定的内容。"
                                },
                                "criteria": {
                                    "description": "choice：{选项编码: 判定标准}（至少 2 项）；noul：{true: 标准, false: 标准}；score：分数锚点字符串数组。"
                                }
                            },
                            "required": ["type", "instructions"],
                            "additionalProperties": true
                        }
                    }
                },
                "required": ["state", "questions"],
                "additionalProperties": false
            }),
            internal: false,
        })
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let (state, questions) = match validate_decide_args(args) {
            Ok(values) => values,
            Err(e) => return ToolResult::err(&e),
        };

        match self.state.decide(&state, &questions) {
            Ok(out) => {
                self.state.logger.info(format!(
                    "jev_decide 完成：model={} elapsed={}ms",
                    out.model, out.elapsed_ms
                ));
                ToolResult::ok(
                    &json!({
                        "status": "ok",
                        "model": out.model,
                        "answers": out.answers,
                        "usage": out.usage,
                        "elapsed_ms": out.elapsed_ms,
                    })
                    .to_string(),
                )
            }
            Err(e) => {
                self.state.logger.warn(format!("jev_decide 失败：{e}"));
                ToolResult::err(&e)
            }
        }
    }
}

// ── 工具：jev_choose ────────────────────────────────────────────

struct ChooseTool {
    state: Arc<SharedState>,
}

impl ToolExecutor for ChooseTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: TOOL_CHOOSE.into(),
            description: "在 2–8 个候选方案中做一次决策判定。state 放背景与约束，\
                options 是「候选 id → 描述」，返回最优 choice、confidence 与各候选概率。\
                置信度低于 0.6 时不要硬选：向用户说明不确定或补充信息后再判定。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "minLength": 1,
                        "description": "要判定的问题，例如「哪种回复更符合当前关系」。"
                    },
                    "options": {
                        "type": "object",
                        "minProperties": 2,
                        "maxProperties": 8,
                        "description": "候选 id → 候选描述（字符串）。",
                        "additionalProperties": { "type": "string" }
                    },
                    "state": {
                        "type": "object",
                        "description": "可选的事实、上下文与约束。"
                    }
                },
                "required": ["question", "options"],
                "additionalProperties": false
            }),
            internal: false,
        })
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let (state, questions) = match build_choose_request(args) {
            Ok(values) => values,
            Err(e) => return ToolResult::err(&e),
        };

        match self.state.decide(&state, &questions) {
            Ok(out) => {
                let answer = out.answers.get("decision").cloned().unwrap_or(Value::Null);
                let choice = answer.get("choice").cloned().unwrap_or(Value::Null);
                let confidence = answer.get("confidence").cloned().unwrap_or(Value::Null);
                let probabilities = answer.get("probabilities").cloned().unwrap_or(Value::Null);
                self.state.logger.info(format!(
                    "jev_choose 完成：choice={} confidence={} model={} elapsed={}ms",
                    choice, confidence, out.model, out.elapsed_ms
                ));
                ToolResult::ok(
                    &json!({
                        "status": "ok",
                        "choice": choice,
                        "confidence": confidence,
                        "probabilities": probabilities,
                        "answers": out.answers,
                        "model": out.model,
                        "usage": out.usage,
                        "elapsed_ms": out.elapsed_ms,
                    })
                    .to_string(),
                )
            }
            Err(e) => {
                self.state.logger.warn(format!("jev_choose 失败：{e}"));
                ToolResult::err(&e)
            }
        }
    }
}

// ── 插件主体 ────────────────────────────────────────────────────

pub struct JevPlugin {
    info: PluginInfo,
    state: Option<Arc<SharedState>>,
}

impl JevPlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: PLUGIN_NAME.into(),
                version: "0.1.0".into(),
                description:
                    "TypeSafe JEV（System One）结构化决策判定。注册 jev_decide / jev_choose 工具。"
                        .into(),
                author: "BN_agent".into(),
                min_host_version: "0.1.0".into(),
            },
            state: None,
        }
    }
}

impl Plugin for JevPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        self.state = None;
        let config = JevConfig::load(&ctx.config);
        let key_state = if config.api_key.is_empty() {
            "未配置"
        } else {
            "已配置"
        };
        ctx.logger.info(format!(
            "JEV: {} | model={} | API Key={key_state}",
            config.systemone_url(),
            config.model
        ));
        if config.api_key.is_empty() {
            ctx.logger.warn(
                "未配置 JEV API Key：工具会返回配置提示；可在 /ui/config 或 \
                 data/plugin_configs/jev-plugin.json 设置，也可用 TYPESAFE_API_KEY 环境变量",
            );
        }

        let state = Arc::new(SharedState {
            config,
            logger: ctx.logger.clone(),
        });

        if let Some(registry) = &ctx.tool_registry {
            registry.lock().register(Arc::new(DecideTool {
                state: state.clone(),
            }));
            registry.lock().register(Arc::new(ChooseTool {
                state: state.clone(),
            }));
            ctx.logger
                .info(format!("工具 {TOOL_DECIDE} / {TOOL_CHOOSE} 已注册"));
        }

        self.state = Some(state);
        Ok(())
    }

    fn stop(&mut self) {
        self.state = None;
    }

    fn config_schema(&self) -> Option<PluginConfigSchema> {
        serde_json::from_str::<PluginConfigSchema>(include_str!("../config_schema.json")).ok()
    }
}

// ── FFI ─────────────────────────────────────────────────────────

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(JevPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}

// ── 测试 ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    /// 起一个只服务一次请求的 mock JEV，返回 (base_url, 请求原文)。
    fn spawn_mock_jev(response_body: Value) -> (String, JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("mock addr");
        let body = response_body.to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .expect("set timeout");

            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                let read = stream.read(&mut chunk).expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if header_end.is_none() {
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&request[..pos]);
                        for line in headers.lines() {
                            let line = line.to_ascii_lowercase();
                            if let Some(value) = line.strip_prefix("content-length:") {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if request.len() >= end + content_length {
                        break;
                    }
                }
            }

            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            stream.flush().expect("flush response");
            request
        });
        (format!("http://{addr}/v1"), handle)
    }

    fn start_plugin(base_url: &str, api_key: &str) -> Arc<Mutex<ToolRegistry>> {
        let mut ctx = PluginContext::for_test(PLUGIN_NAME);
        ctx.config = json!({
            "api_key": api_key,
            "base_url": base_url,
            "model": "jev-latest",
            "timeout_ms": 5000
        });
        let registry = ctx.tool_registry.clone().expect("test registry");
        let mut plugin = JevPlugin::new();
        plugin.start(ctx).expect("plugin start");
        registry
    }

    /// 模拟宿主的 `spawn_blocking`：工具在独立线程执行，
    /// blocking HTTP client 不会在 async 测试上下文里创建/销毁 runtime。
    fn execute_tool(
        registry: &Arc<Mutex<ToolRegistry>>,
        tool: &str,
        args: Value,
    ) -> plugin_interface::ToolResult {
        let executor = registry
            .lock()
            .get_executor(tool)
            .unwrap_or_else(|| panic!("tool '{tool}' should be registered"));
        std::thread::spawn(move || executor.execute(&args))
            .join()
            .expect("tool thread")
    }

    fn sample_answers() -> Value {
        json!({
            "model": "jev-1.13.0",
            "answers": {
                "decision": {
                    "type": "choice",
                    "choice": "A",
                    "confidence": 0.91,
                    "probabilities": { "A": 0.91, "B": 0.09 }
                },
                "sensitive": {
                    "type": "noul",
                    "noul": 0.03,
                    "confidence": 0.98
                }
            },
            "usage": { "input_tokens": 12, "output_tokens": 3 }
        })
    }

    #[actix_rt::test]
    async fn decide_tool_posts_state_and_questions() {
        let (base_url, server) = spawn_mock_jev(sample_answers());
        let registry = start_plugin(&base_url, "test-key");

        let result = execute_tool(
            &registry,
            TOOL_DECIDE,
            json!({
                "state": { "text": "待判定内容", "scene": "archive" },
                "questions": {
                    "decision": {
                        "type": "choice",
                        "instructions": "选择最终结论",
                        "criteria": { "A": "通过", "B": "驳回" }
                    },
                    "sensitive": {
                        "type": "noul",
                        "instructions": "是否包含敏感内容？"
                    }
                }
            }),
        );
        assert!(result.success, "{:?}", result.error);

        let output: Value = serde_json::from_str(&result.content).expect("json output");
        assert_eq!(output["status"], "ok");
        assert_eq!(output["model"], "jev-1.13.0");
        assert_eq!(output["answers"]["decision"]["choice"], "A");
        assert_eq!(output["answers"]["sensitive"]["noul"], 0.03);

        let request = server.join().expect("mock server");
        let request = String::from_utf8_lossy(&request);
        let lower = request.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer test-key"),
            "{request}"
        );
        assert!(
            lower.contains("user-agent: bn-agent-jev-plugin/"),
            "{request}"
        );
        assert!(request.contains("\"model\":\"jev-latest\""), "{request}");
        assert!(request.contains("\"text\":\"待判定内容\""), "{request}");
        assert!(request.contains("\"scene\":\"archive\""), "{request}");
        assert!(request.contains("\"type\":\"noul\""), "{request}");
    }

    #[actix_rt::test]
    async fn choose_tool_builds_choice_question_and_returns_pick() {
        let (base_url, server) = spawn_mock_jev(sample_answers());
        let registry = start_plugin(&base_url, "test-key");

        let result = execute_tool(
            &registry,
            TOOL_CHOOSE,
            json!({
                "question": "哪种回复更自然？",
                "options": { "A": "轻松调侃", "B": "认真解释" },
                "state": { "mood": "happy" }
            }),
        );
        assert!(result.success, "{:?}", result.error);

        let output: Value = serde_json::from_str(&result.content).expect("json output");
        assert_eq!(output["choice"], "A");
        assert_eq!(output["confidence"], 0.91);
        assert_eq!(output["probabilities"]["B"], 0.09);

        let request = server.join().expect("mock server");
        let request = String::from_utf8_lossy(&request);
        assert!(
            request.contains("\"question\":\"哪种回复更自然？\""),
            "{request}"
        );
        assert!(request.contains("\"mood\":\"happy\""), "{request}");
        assert!(request.contains("\"type\":\"choice\""), "{request}");
        assert!(request.contains("\"A\":\"轻松调侃\""), "{request}");
    }

    #[actix_rt::test]
    async fn missing_api_key_returns_actionable_error_without_http() {
        let registry = start_plugin("http://127.0.0.1:1/v1", "");

        let result = execute_tool(
            &registry,
            TOOL_CHOOSE,
            json!({
                "question": "选一个",
                "options": { "a": "甲", "b": "乙" }
            }),
        );
        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("未配置 JEV API Key"), "{error}");
    }

    #[actix_rt::test]
    async fn invalid_choice_question_is_rejected_before_http() {
        let registry = start_plugin("http://127.0.0.1:1/v1", "test-key");

        let result = execute_tool(
            &registry,
            TOOL_DECIDE,
            json!({
                "state": {},
                "questions": {
                    "bad": {
                        "type": "choice",
                        "instructions": "只有一个选项",
                        "criteria": { "only": "唯一" }
                    }
                }
            }),
        );
        assert!(!result.success);
        assert!(result
            .error
            .unwrap_or_default()
            .contains("至少需要 2 个选项"));
    }

    #[actix_rt::test]
    async fn choose_rejects_out_of_range_option_count() {
        let registry = start_plugin("http://127.0.0.1:1/v1", "test-key");

        let result = execute_tool(
            &registry,
            TOOL_CHOOSE,
            json!({
                "question": "选一个",
                "options": { "only": "唯一" }
            }),
        );
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("2–8"));
    }

    #[test]
    fn config_schema_json_covers_all_fields() {
        let schema = JevPlugin::new()
            .config_schema()
            .expect("config schema should parse");
        for name in ["api_key", "base_url", "model", "timeout_ms"] {
            assert!(schema.fields.contains_key(name), "missing {name}");
        }
        assert!(schema.fields["api_key"].secret);
    }

    #[test]
    fn validate_decide_rejects_unknown_question_type() {
        let error = validate_decide_args(&json!({
            "state": {},
            "questions": {
                "q": { "type": "maybe", "instructions": "?" }
            }
        }))
        .expect_err("must reject");
        assert!(error.contains("choice / noul / score"), "{error}");
    }

    #[test]
    fn build_choose_request_puts_question_into_state() {
        let (state, questions) = build_choose_request(&json!({
            "question": "去哪里？",
            "options": { "home": "回家", "park": "公园" }
        }))
        .expect("valid args");
        assert_eq!(state["question"], "去哪里？");
        assert_eq!(questions["decision"]["type"], "choice");
        assert_eq!(questions["decision"]["criteria"]["home"], "回家");
    }
}
