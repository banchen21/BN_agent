//! image-gen-plugin — 本地 SD 生图插件
//!
//! 对接 ComfyUI API，支持 TXT2IMG。注册 Tool: `generate_image`。
//!
//! ## 异步生图（v0.2）
//!
//! ComfyUI 一轮 30~60s，卡在工具调用里会把整段聊天挂住。现在工具**立即返回任务号**，
//! 后台线程去跑；画完把图放进暂存区（`AGENT_GEN_STAGING_DIR`，默认
//! `temp_images/agent_gen/`），再发 `image.gen.complete` 事件（带 job_id / peer_id / base64）。
//! 主程序订阅这个事件后，会开一轮「带图的自检回合」，让 Agent 亲眼检查画面有没有崩坏，
//! 再决定 `album_save` / `send_generated` / 重画——不合适的图不会被自动发出去。

use plugin_interface::*;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::runtime::Runtime;

const DEFAULT_SEED: u64 = u64::MAX;
const DEFAULT_STEPS: u64 = 25;
const DEFAULT_CFG: f64 = 7.0;
const DEFAULT_WIDTH: u64 = 768;
const DEFAULT_HEIGHT: u64 = 1024;

const DEFAULT_NEGATIVE: &str = "easynegative, worst quality, low quality, bad anatomy, bad hands, extra fingers, deformed, ugly, blurry, watermark, signature, multiple views, multiple girls, 2girls, 3girls, crowd, group, text, speech bubble";

const NSFW_NEGATIVE: &str = "worst quality, low quality, bad anatomy, bad hands, extra fingers, deformed, ugly, blurry, watermark, signature, multiple views, multiple girls, 2girls, 3girls, crowd, group, text, speech bubble";

const FACE_PROMPT: &str = "1girl, solo, extremely long twin tails, waist length twintails, very long white hair, silver hair, bangs, white sailor shirt, unbuttoned shirt, shirt open, visible cleavage, showing cleavage, bra visible, midriff exposed, bare waist, bare midriff, red ribbon, red pleated miniskirt, white thighhighs, black mary jane shoes, medium breasts, b cup, sitting on bed, soft bed, cozy bedroom, soft indoor lighting, looking at viewer, teasing, seductive smile, soft cute face, big eyes, fair skin, flawless skin, high quality, realistic, douyin style, loli face, innocent, perfect face";

/// NSFW 模式用：只保留人物特征（头发、脸、身材），不含任何服装。
const NSFW_FACE_PROMPT: &str = "1girl, solo, extremely long twin tails, waist length twintails, very long white hair, silver hair, bangs, medium breasts, b cup, looking at viewer, seductive smile, soft cute face, big eyes, fair skin, flawless skin, high quality, realistic, douyin style, loli face, innocent, perfect face";

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}

fn image_gen_output_dir() -> String {
    std::env::var("IMAGE_GEN_OUTPUT_DIR").unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|p| p.join("temp_images"))
            .unwrap_or_else(|_| PathBuf::from("temp_images"))
            .to_string_lossy()
            .into_owned()
    })
}

/// 刚画好、归属未定的图；album-plugin 的 `album_save` / `send_generated` 也读这里。
fn staging_dir() -> PathBuf {
    std::env::var("AGENT_GEN_STAGING_DIR").map(PathBuf::from).unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|p| p.join("temp_images").join("agent_gen"))
            .unwrap_or_else(|_| PathBuf::from("temp_images/agent_gen"))
    })
}

fn new_job_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("g{nanos:x}")
}

fn join_path(dir: &str, filename: &str) -> String {
    PathBuf::from(dir)
        .join(filename)
        .to_string_lossy()
        .into_owned()
}

// ── 工作流模板 ──────────────────────────────────────────────────
const WORKFLOW_TEMPLATE: &str = r#"{
  "1": {
    "inputs": { "ckpt_name": "revAnimated_v121_vae2.safetensors" },
    "class_type": "CheckpointLoaderSimple"
  },
  "2": {
    "inputs": { "text": "PROMPT_HERE", "clip": ["1", 1] },
    "class_type": "CLIPTextEncode"
  },
  "3": {
    "inputs": { "text": "NEGATIVE_HERE", "clip": ["1", 1] },
    "class_type": "CLIPTextEncode"
  },
  "4": {
    "inputs": { "width": WIDTH_VAL, "height": HEIGHT_VAL, "batch_size": 1 },
    "class_type": "EmptyLatentImage"
  },
  "5": {
    "inputs": {
      "seed": SEED_VAL, "steps": STEPS_VAL, "cfg": CFG_VAL,
      "sampler_name": "euler_ancestral", "scheduler": "normal",
      "denoise": 1.0,
      "model": ["1", 0],
      "positive": ["2", 0], "negative": ["3", 0],
      "latent_image": ["4", 0]
    },
    "class_type": "KSampler"
  },
  "6": {
    "inputs": { "samples": ["5", 0], "vae": ["1", 2] },
    "class_type": "VAEDecode"
  },

  "9": {
    "inputs": { "filename_prefix": "ComfyUI", "images": ["6", 0] },
    "class_type": "SaveImage"
  }
}"#;

// ── API 类型 ────────────────────────────────────────────────────
#[derive(Serialize)]
struct ComfyPrompt {
    prompt: serde_json::Value,
    client_id: String,
}

#[derive(Deserialize)]
struct ComfyQueueResponse {
    prompt_id: String,
}

#[derive(Deserialize)]
struct ComfyHistoryEntry {
    outputs: HashMap<String, ComfyNodeOutput>,
    status: Option<ComfyStatus>,
}

#[derive(Deserialize)]
struct ComfyNodeOutput {
    images: Option<Vec<ComfyImage>>,
}

#[derive(Deserialize)]
struct ComfyImage {
    filename: String,
    #[allow(dead_code)]
    subfolder: String,
    #[serde(rename = "type")]
    #[allow(dead_code)]
    file_type: String,
}

#[derive(Deserialize)]
struct ComfyStatus {
    completed: bool,
}

#[derive(Deserialize)]
struct ComfyHistory {
    #[serde(flatten)]
    entries: HashMap<String, ComfyHistoryEntry>,
}

// ── 工具参数 ────────────────────────────────────────────────────
#[derive(Deserialize, Serialize, Clone, Debug)]
struct GenerateImageArgs {
    prompt: String,
    #[serde(default = "default_negative")]
    negative: String,
    #[serde(default = "default_seed")]
    seed: u64,
    #[serde(default = "default_steps")]
    steps: u64,
    #[serde(default = "default_cfg")]
    cfg: f64,
    #[serde(default = "default_width")]
    width: u64,
    #[serde(default = "default_height")]
    height: u64,
    /// 是否直接发送到 IM（默认 true，无需 LLM 手动发图）
    #[serde(default = "default_true")]
    auto_send: bool,
    /// NSFW 模式：启用无限制内容生成，去掉安全过滤词
    #[serde(default)]
    nsfw: bool,
}

fn default_true() -> bool {
    true
}

fn default_negative() -> String {
    DEFAULT_NEGATIVE.to_string()
}
fn default_seed() -> u64 {
    DEFAULT_SEED
}
fn default_steps() -> u64 {
    DEFAULT_STEPS
}
fn default_cfg() -> f64 {
    DEFAULT_CFG
}
fn default_width() -> u64 {
    DEFAULT_WIDTH
}
fn default_height() -> u64 {
    DEFAULT_HEIGHT
}

// ── 共享状态 ────────────────────────────────────────────────────
struct PluginState {
    /// 生图已改异步，这里保留一个 runtime 让 reqwest 的连接池有运行时可依附。
    #[allow(dead_code)]
    runtime: Runtime,
    client: Client,
    comfy_url: String,
    comfy_output_dir: String,
    output_dir: String,
    event_bus: Option<Addr<EventBus>>,
}

// ── 插件主体 ────────────────────────────────────────────────────

pub struct ImageGenPlugin {
    info: PluginInfo,
    state: Option<PluginState>,
}

impl ImageGenPlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: "image-gen-plugin".into(),
                version: "0.2.0".into(),
                description: "本地 SD 生图插件，通过 ComfyUI API 生成动漫风格图片。LLM 可通过 generate_image 工具调用。生成完成后自动发布 image.gen.complete 事件。".into(),
                author: "BN_agent".into(),
                min_host_version: "0.2.0".into(),
            },
            state: None,
        }
    }

    fn build_workflow(
        prompt: &str,
        negative: &str,
        seed: u64,
        steps: u64,
        cfg: f64,
        width: u64,
        height: u64,
        nsfw: bool,
    ) -> serde_json::Value {
        let face = if nsfw { NSFW_FACE_PROMPT } else { FACE_PROMPT };
        let full_prompt = format!("{}, {}", face, prompt);
        let neg = if nsfw { NSFW_NEGATIVE } else { negative };
        let wf_str = WORKFLOW_TEMPLATE
            .replace("PROMPT_HERE", &full_prompt)
            .replace("NEGATIVE_HERE", neg)
            .replace("SEED_VAL", &seed.to_string())
            .replace("STEPS_VAL", &steps.to_string())
            .replace("CFG_VAL", &cfg.to_string())
            .replace("WIDTH_VAL", &width.to_string())
            .replace("HEIGHT_VAL", &height.to_string());
        serde_json::from_str(&wf_str).unwrap()
    }

    async fn generate_image_inner(
        client: &Client,
        comfy_url: &str,
        args: &GenerateImageArgs,
    ) -> Result<String, String> {
        let workflow = Self::build_workflow(
            &args.prompt,
            &args.negative,
            args.seed,
            args.steps,
            args.cfg,
            args.width,
            args.height,
            args.nsfw,
        );

        let client_id = uuid::Uuid::new_v4().to_string();
        let body = ComfyPrompt {
            prompt: workflow,
            client_id: client_id.clone(),
        };

        let queue_resp = client
            .post(format!("{}/prompt", comfy_url.trim_end_matches('/')))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("ComfyUI 请求失败: {}", e))?
            .json::<ComfyQueueResponse>()
            .await
            .map_err(|e| format!("解析响应失败: {}", e))?;

        let prompt_id = queue_resp.prompt_id;

        for _ in 0..240 {
            let history = client
                .get(format!(
                    "{}/history/{}",
                    comfy_url.trim_end_matches('/'),
                    prompt_id
                ))
                .send()
                .await
                .map_err(|e| format!("查询历史失败: {}", e))?
                .json::<ComfyHistory>()
                .await
                .map_err(|e| format!("解析历史失败: {}", e))?;

            if let Some(entry) = history.entries.get(&prompt_id) {
                if let Some(status) = &entry.status {
                    if !status.completed {
                        return Err("生成失败: ComfyUI 报告执行错误".into());
                    }
                }
                for (_, output) in &entry.outputs {
                    if let Some(images) = &output.images {
                        if let Some(img) = images.first() {
                            return Ok(img.filename.clone());
                        }
                    }
                }
                return Err("生成完成但未找到输出图片".into());
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        }
        Err("生成超时 (120s)".into())
    }

    fn make_plugin_state(
        event_bus: Addr<EventBus>,
    ) -> Result<PluginState, Box<dyn std::error::Error>> {
        Ok(PluginState {
            runtime: Runtime::new()?,
            client: Client::new(),
            comfy_url: env_or("COMFYUI_URL", "http://127.0.0.1:8188"),
            comfy_output_dir: env_or("COMFYUI_OUTPUT_DIR", "output"),
            output_dir: image_gen_output_dir(),
            event_bus: Some(event_bus),
        })
    }
}

// ── Tool Executor ────────────────────────────────────────────────

struct GenerateImageTool {
    state: Arc<Mutex<Option<PluginState>>>,
}

impl ToolExecutor for GenerateImageTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: "generate_image".into(),
            description: "异步生成一张自己的照片（动漫风）。立刻返回任务号，不阻塞当前这轮对话。\
                 画完后会把原图先给你自己看，由你亲眼检查有没有脸崩／多手多脚／诡异现象，\
                 再决定：album_save 收进自己的相册、send_generated 直接发给对方但不留档、\
                 或再调一次本工具重画。不合适的图不要发。\
                 prompt 用英文 Danbooru 标签写服装+场景+姿势，人物外貌已固定不用写。".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "英文Danbooru标签格式。拆解每件衣物: 上衣+下装+鞋袜+配饰，再写场景动作表情。人物外貌(双马尾、黑发、体型)已固定不用写。例: 'white shirt, red pleated skirt, black kneehighs, loafers, red ribbon, standing in classroom, looking at viewer, sweet smile' 或 'loose hoodie, denim shorts, sneakers, walking on street, happy'。必须英文逗号分隔，从衣物到场景依次写。"
                    },
                    "negative": {
                        "type": "string",
                        "description": "反向提示词，一般不需要填，系统已内置"
                    },
                    "seed": {
                        "type": "integer",
                        "description": "随机种子，默认最大值。换种子换构图，不改人物脸型"
                    },
                    "nsfw": {
                        "type": "boolean",
                        "description": "NSFW无限制模式。当用户要求生成成人/色情/裸露内容时必须设为true，否则正常图片设为false",
                        "default": false
                    }
                },
                "required": ["prompt"]
            }),
            internal: false,
        })
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.execute_with_ctx(args, &ToolContext::default())
    }

    fn execute_with_ctx(&self, args: &serde_json::Value, ctx: &ToolContext) -> ToolResult {
        let gen_args: GenerateImageArgs = match serde_json::from_value(args.clone()) {
            Ok(a) => a,
            Err(e) => return ToolResult::err(&format!("参数解析失败: {}", e)),
        };

        // 只短暂取一次锁，把需要的句柄拷出来；真正的 ComfyUI 调用放后台线程。
        let snapshot = {
            let guard = self.state.lock().unwrap();
            let Some(s) = guard.as_ref() else {
                return ToolResult::err("插件未初始化");
            };
            (
                s.client.clone(),
                s.comfy_url.clone(),
                s.comfy_output_dir.clone(),
                s.output_dir.clone(),
                s.event_bus.clone(),
            )
        };
        let (client, comfy_url, comfy_output_dir, output_dir, event_bus) = snapshot;
        let job_id = new_job_id();
        let peer_id = ctx.peer_id.clone();
        let job_for_result = job_id.clone();
        let (width, height) = (gen_args.width, gen_args.height);

        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("[image-gen-plugin] 无法创建后台 runtime: {e}");
                    return;
                }
            };
            let filename = match rt.block_on(ImageGenPlugin::generate_image_inner(
                &client,
                &comfy_url,
                &gen_args,
            )) {
                Ok(f) => f,
                Err(e) => {
                    log::warn!("[image-gen-plugin] 任务 {job_id} 生成失败: {e}");
                    if let Some(eb) = event_bus.as_ref() {
                        eb.do_send(Event::new(
                            "image.gen.failed",
                            serde_json::json!({
                                "job_id": job_id, "peer_id": peer_id, "error": e,
                                "prompt": gen_args.prompt,
                            }),
                            "image-gen-plugin",
                        ));
                    }
                    return;
                }
            };

            // 留一份常规产物，同时把「归属未定」的一版放进暂存区。
            let src = join_path(&comfy_output_dir, &filename);
            fs::create_dir_all(&output_dir).ok();
            let full_path = join_path(&output_dir, &filename);
            if let Err(e) = fs::copy(&src, &full_path) {
                log::warn!("[image-gen-plugin] 任务 {job_id} 拷贝失败: {e}");
                return;
            }
            let staging = staging_dir();
            if let Err(e) = fs::create_dir_all(&staging) {
                log::warn!("[image-gen-plugin] 暂存区创建失败: {e}");
                return;
            }
            let staged = staging.join(format!("{job_id}.png"));
            if fs::copy(&full_path, &staged).is_err() {
                return;
            }
            let _ = fs::write(
                staging.join(format!("{job_id}.json")),
                serde_json::json!({
                    "prompt": gen_args.prompt,
                    "seed": gen_args.seed,
                    "nsfw": gen_args.nsfw,
                    "peer_id": peer_id,
                    "source": full_path,
                })
                .to_string(),
            );
            let b64 = match fs::read(&staged) {
                Ok(bytes) => {
                    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)
                }
                Err(e) => {
                    log::warn!("[image-gen-plugin] 任务 {job_id} 读取失败: {e}");
                    return;
                }
            };
            log::info!(
                "[image-gen-plugin] 任务 {job_id} 完成（{} KB，暂存 {:?}），等待 Agent 自检",
                b64.len() / 1024,
                staged
            );
            if let Some(eb) = event_bus.as_ref() {
                eb.do_send(Event::new(
                    "image.gen.complete",
                    serde_json::json!({
                        "job_id": job_id,
                        "peer_id": peer_id,
                        "path": staged.to_string_lossy(),
                        "filename": filename,
                        "prompt": gen_args.prompt,
                        "seed": gen_args.seed,
                        "nsfw": gen_args.nsfw,
                        "base64": &b64,
                        "mime_type": "image/png",
                        "width": gen_args.width,
                        "height": gen_args.height,
                    }),
                    "image-gen-plugin",
                ));
            }
        });

        ToolResult::ok(&format!(
            "已开始画（任务 {job_for_result}，{}x{}）。这是异步的：不用等，先照常把这句话回给对方。\
             画完会把图先给你自己看，由你亲眼检查有没有崩坏／诡异，再决定 \
             album_save 收进相册、send_generated 直接发但不留档、或者重画一张；\
             不合适的就别发。",
            width, height
        ))
    }
}

// ── Plugin trait ─────────────────────────────────────────────────

impl Plugin for ImageGenPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        ctx.logger.info("image-gen-plugin 启动中...");

        let shared_state = ImageGenPlugin::make_plugin_state(ctx.event_bus.clone())?;
        ctx.logger.info(&format!(
            "ComfyUI: {} | output: {} | local: {}",
            shared_state.comfy_url, shared_state.comfy_output_dir, shared_state.output_dir
        ));

        if let Some(tool_registry) = &ctx.tool_registry {
            let tool_state = Arc::new(Mutex::new(Some(ImageGenPlugin::make_plugin_state(
                ctx.event_bus.clone(),
            )?)));

            tool_registry
                .lock()
                .register(Arc::new(GenerateImageTool { state: tool_state }));
            ctx.logger.info("工具 generate_image 已注册");
        }

        self.state = Some(shared_state);
        ctx.logger.info("image-gen-plugin 启动完成");
        Ok(())
    }

    fn stop(&mut self) {
        self.state = None;
    }

    fn on_event(&self, event: &Event) -> bool {
        if event.topic == "image.gen.request" {
            // 可通过事件触发生成（未来扩展）
        }
        true
    }
}

// ── FFI ──────────────────────────────────────────────────────────

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(ImageGenPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}
