//! comfyui-qwen-plugin — 本地 ComfyUI 图片生成与参考图编辑插件。
//!
//! 能力（只做这两项，不包含 SD / 图生视频 / Tagger）：
//! - 文生图：`comfyui_generate_image`
//! - 1~16 张参考图编辑：`comfyui_edit_image`（上传到 `/upload/image`，注入 `LoadImage` 节点）
//!
//! 工作流通过节点 `_meta.hub` 绑定 `positive` / `negative` / `width` / `height` /
//! `latent` / `output_image`（可选 `steps` / `cfg`），内置工作流见 `workflows/`。
//!
//! 完成后发布 `image.gen.complete` 事件（与 image-gen-plugin 兼容），
//! 并把 `file_path`、尺寸、耗时、seed 与 base64 返回给调用方。

mod comfy_api;
mod config;
mod engine;
mod references;
mod workflow;

use config::{QwenConfig, PLUGIN_NAME};
use engine::{decode_base64_image, Mode, QwenEngine, QwenRequest};
use references::{merge_references, ReferenceLibrary};
use plugin_interface::*;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;

const EVENT_TOPIC: &str = "image.gen.complete";
const RECENT_IMAGE_LIMIT: usize = 16;
const TOOL_GENERATE: &str = "comfyui_generate_image";
const TOOL_EDIT: &str = "comfyui_edit_image";

/// 刚生成、归属未定的图；和 album-plugin 的 `album_save` / `send_generated` 共用。
fn staging_dir() -> PathBuf {
    std::env::var("AGENT_GEN_STAGING_DIR").map(PathBuf::from).unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|p| p.join("temp_images").join("agent_gen"))
            .unwrap_or_else(|_| PathBuf::from("temp_images/agent_gen"))
    })
}

fn new_job_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("q{nanos:x}")
}

// ── 共享状态 ────────────────────────────────────────────────────

struct SharedState {
    runtime: Runtime,
    engine: Arc<QwenEngine>,
    event_bus: Addr<EventBus>,
    recent_images: Arc<Mutex<VecDeque<CachedImage>>>,
    publish_event: bool,
    /// 单次出图允许的参考图上限（来自 `max_reference_images` 配置）。
    max_reference_images: u32,
    /// 定妆/房间/校服参考图目录；每次出图重新扫描，换图不用重启。
    reference_dir: String,
    /// 未显式指定 scene 时的默认策略（auto / none / 具体场景）。
    default_scene: String,
    logger: PluginLogger,
}

#[derive(Clone, Debug)]
struct CachedImage {
    base64: String,
    received_ms: u64,
    /// 收到这张图的会话。换装只能拿本会话的衣服图，跨会话串台会画出别人的衣服。
    peer_id: String,
}

/// 插件重启后恢复最近图片用的轻量索引。
///
/// base64 不落盘（一张图几 MB，重启后按路径重读更省空间），只记「哪个会话
/// 发过哪张缓存文件」。这样 `use_user_image` / `image_indices` 在重启后仍指向
/// 同一张衣服图，而不是退回定妆参考。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PersistedImageRef {
    peer_id: String,
    path: String,
    received_ms: u64,
}

fn recent_images_index_path() -> PathBuf {
    std::env::var("COMFYUI_QWEN_USER_IMAGE_INDEX")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data/comfyui_qwen_recent_images.json"))
}

fn load_recent_image_index() -> Vec<PersistedImageRef> {
    let path = recent_images_index_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return vec![];
    };
    serde_json::from_str::<Vec<PersistedImageRef>>(&text).unwrap_or_else(|e| {
        eprintln!("[comfyui-qwen] 读取图片索引 {:?} 失败：{e}", path);
        vec![]
    })
}

fn save_recent_image_index(refs: &[PersistedImageRef]) {
    let path = recent_images_index_path();
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(text) = serde_json::to_string(refs) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ── 工具参数 ────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct GenerateArgs {
    prompt: String,
    #[serde(default)]
    negative: Option<String>,
    #[serde(default)]
    width: Option<i64>,
    #[serde(default)]
    height: Option<i64>,
    #[serde(default)]
    scale: Option<f64>,
    /// 场景：auto / selfie / portrait / school / indoor / bedroom / outfit /
    /// outdoor / couple / none。
    #[serde(default)]
    scene: Option<String>,
    /// 直接点名的参考图别名（self / school / room / room_single），覆盖 scene。
    #[serde(default)]
    references: Option<Vec<String>>,
    #[serde(default)]
    image_paths: Option<Vec<String>>,
    #[serde(default)]
    image_indices: Option<Vec<usize>>,
    #[serde(default)]
    image_base64s: Option<Vec<String>>,
    /// 把对方最近发来的图当参考（AstrBot 的 use_user_image 语义）。
    /// 换装/「照着这张」时由宿主置为 true；提示词里出现相应关键词时也会自动打开。
    #[serde(default)]
    use_user_image: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct EditArgs {
    prompt: String,
    #[serde(default)]
    negative: Option<String>,
    #[serde(default)]
    width: Option<i64>,
    #[serde(default)]
    height: Option<i64>,
    #[serde(default)]
    scale: Option<f64>,
    #[serde(default)]
    image_paths: Option<Vec<String>>,
    #[serde(default)]
    image_indices: Option<Vec<usize>>,
    #[serde(default)]
    image_base64s: Option<Vec<String>>,
}

// ── 工具执行 ────────────────────────────────────────────────────

struct GenerateImageTool {
    state: Arc<SharedState>,
}

impl ToolExecutor for GenerateImageTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: TOOL_GENERATE.into(),
            description: "本地出图（中文/英文），立刻返回任务号、不阻塞聊天。\
                 只用于「画新图」：想看你自己的照片、自拍、对方让你换装/试穿，或按对方发来的图生成，都用这个。\
                 画她本人时必须靠 scene 挂定妆参考，否则长相会漂。scene 可选：selfie=自拍近景、\
                 portrait=头像/半身、outfit=换装、outdoor=户外、school=校园/校服、indoor=室内房间、\
                 bedroom=卧室床上、couple=双人合影（另一个人用 image_paths 传）、none=纯景物/物件/文字图。\
                 自拍是「手机在画面外」的第一人称视角：提示词里绝不要写「举着手机」「手机前置镜头」\
                 「对镜自拍」或任何让手机入镜的描述，画面里也不要出现手机；手自然放着、撑床或放在身上即可。\
                 对方发来一张图并让你穿图里的衣服、照着图里的样子/姿势来时：scene=outfit，\
                 把 use_user_image 设为 true（或 image_indices=[1]）。插件会把对方刚发的图作为参考，\
                 也会从上次运行留下的图片缓存索引恢复这张图，\
                 只取服装款式/姿势/场景，绝不用图里的人替换你的脸。\
                 画完会把原图先给你自己看，由你亲眼检查脸／手／构图有没有崩坏或诡异，\
                 再决定 album_save 收进相册、send_generated 直接发但不留档、或重画；不合适的别发。\
                 未指定尺寸时自动按场景出图：人物/自拍是 768×1024 竖图，纯景物是 1024×768 横图；\
                 除非用户明确要求，省略 width/height/scale。\
                 依据已有图修改、保留用户发来的照片内容（换背景/去东西/合成），用 comfyui_edit_image。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "minLength": 1,
                        "description": "使用中文或英文自然语言，保留用户指定的主体种类、数量、动作、相对位置和文字原文。补足必要表达即可，不擅自增加主体、情节或限制；不堆砌通用画质词。画她自己时不要写发色、发型、长相、年龄这类外貌描述——那些以定妆参考图为准，写错会直接把人画成另一个，只写场景、服装、动作、表情和光线。自拍不要写手机或举手机的动作——手机在画面外，手自然放着或做别的动作。"
                    },
                    "negative": {
                        "type": "string",
                        "description": "可选的不希望出现的内容。未明确需要时省略，不机械套用通用负面词，也不要否定用户要求的主体或效果。"
                    },
                    "width": {
                        "type": "integer",
                        "minimum": 64,
                        "maximum": 4096,
                        "description": "可选输出宽度（像素）。仅在用户指定尺寸或需要特定画幅时填写；否则省略，不随意设置为 512。"
                    },
                    "height": {
                        "type": "integer",
                        "minimum": 64,
                        "maximum": 4096,
                        "description": "可选输出高度（像素）。仅在用户指定尺寸或需要特定画幅时填写；否则省略。"
                    },
                    "scale": {
                        "type": "number",
                        "minimum": 1,
                        "maximum": 8,
                        "description": "仅当用户要求放大时填写，例如 2。否则省略，不默认追加放大操作。"
                    },
                    "scene": {
                        "type": "string",
                        "enum": ["auto", "selfie", "portrait", "school", "indoor", "bedroom", "outfit", "outdoor", "couple", "none"],
                        "description": "场景，决定自动挂哪几张定妆/房间参考图。画她自己：自拍=selfie，头像=portrait，换装=outfit，户外=outdoor，校园/校服=school，室内=indoor，卧室/床上=bedroom，双人合影=couple。纯景物或物件=none。不确定就省略（auto）。"
                    },
                    "references": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 4,
                        "description": "直接点名参考图，覆盖 scene。可用别名：self（定妆）、school（校园）、room（房间拼图）、room_single（房间单图），也可写 refs 目录里的文件名。一般不用填，scene 已经够。"
                    },
                    "image_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 4,
                        "description": "额外的本地图片路径（例如用户发来的合影对象、指定要照着画的图；可用聊天上下文「会话图片缓存」给出的绝对路径）。按顺序接在场景参考之后。"
                    },
                    "image_indices": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 1 },
                        "description": "选择最近收到的图片，1 = 最近一张。需要按用户刚发的照片画时使用。"
                    },
                    "image_base64s": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 4,
                        "description": "Base64 图片，一般不用；聊天场景优先 image_paths / image_indices。"
                    },
                    "use_user_image": {
                        "type": "boolean",
                    "description": "是否把对方最近发来的图片当参考。换装/「穿这个」「照着这张」时设为 true；插件会按会话取最近一张用户图（重启后可从缓存索引恢复），不需要再猜路径或序号。"
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
            internal: false,
        })
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.execute_with_ctx(args, &ToolContext::default())
    }

    fn execute_with_ctx(&self, args: &serde_json::Value, ctx: &ToolContext) -> ToolResult {
        let parsed: GenerateArgs = match serde_json::from_value(args.clone()) {
            Ok(value) => value,
            Err(e) => return ToolResult::err(&format!("参数解析失败：{}", e)),
        };
        let resolved = match resolve_generate_references(&self.state, &parsed, ctx.peer()) {
            Ok(value) => value,
            Err(e) => return ToolResult::err(&e),
        };
        let scene_note = if resolved.names.is_empty() {
            "无参考图（纯景物）".to_string()
        } else {
            format!("场景 {}，参考 {}", resolved.scene, resolved.names.join(" + "))
        };
        self.state
            .logger
            .info(format!("generate 参考图：{scene_note}"));

        // 挂了定妆图就把「照着她画」写进提示词：只给图不给约束时，
        // 模型会按文字描述另画一个人（提示词写「黑色长直发」就真画成黑长直）。
        // 用户图（AstrBot 的 <image2>）只取衣服/姿势/场景，不能盖掉人物长相。
        let user_ref_note = if resolved.user_image_used {
            format!(
                "\n参考图 <image{}> 是对方刚发来的图：只取其中的服装款式、姿势或场景，\
                 绝不要用图里的人替换你的脸、发色和发型；人物一律以 <image1> 为准。",
                resolved.scene_ref_count + 1
            )
        } else {
            String::new()
        };
        // 模型被点名裸露时会退成「上身裸露」这类模糊说法，Qwen 按字面画成半遮半掩；
        // 这里按委婉语补显式 tag，让「露多少」不依赖模型自觉。
        let body = references::reinforce_exposure(parsed.prompt.trim());
        let prompt = match references::identity_prefix(&resolved.scene) {
            Some(prefix) if !resolved.images.is_empty() => {
                format!(
                    "{prefix}{body}{user_ref_note}{}",
                    references::SINGLE_FRAME_SUFFIX
                )
            }
            _ => body,
        };
        // 自拍是手机在画面外的视角：提示词里「举着手机自拍」会被照字面画出来，
        // 人像场景统一删掉这类分句（cfg=1 的 Qwen 不吃负向提示，只能正向清）。
        let prompt = references::scrub_phone_from_prompt(&prompt, &resolved.scene);

        let reference_names = resolved.names.clone();
        // 画幅：用户/模型没点名尺寸时按场景给默认值——人物竖图、纯景物横图。
        let (default_w, default_h) = references::default_size_for_scene(&resolved.scene);
        let (width, height) = if parsed.width.is_none() && parsed.height.is_none() {
            (Some(i64::from(default_w)), Some(i64::from(default_h)))
        } else {
            (parsed.width, parsed.height)
        };
        let request = QwenRequest {
            prompt,
            negative: parsed.negative,
            width,
            height,
            scale: parsed.scale,
            reference_images: resolved.images,
            ..Default::default()
        };
        let job_id = new_job_id();
        let peer_id = ctx.peer_id.clone();
        let hint = job_id.clone();
        let state = Arc::clone(&self.state);
        std::thread::spawn(move || {
            run_generation_async(
                state,
                Mode::Generate,
                request,
                job_id,
                peer_id,
                reference_names,
            );
        });
        ToolResult::ok(&format!(
            "已开始画（任务 {hint}，{scene_note}）。异步的，不用等，先照常回话。\
             现在还没画好：不要说你已经换好/拍好/发出去了，最多说「等我一下」。\
             画完会把图先给你自己看，由你亲眼检查有没有脸崩／多手多脚／诡异现象，\
             再决定 album_save 收进相册、send_generated 直接发但不留档、或者重画；\
             不合适的就别发。"
        ))
    }
}

struct EditImageTool {
    state: Arc<SharedState>,
}

impl ToolExecutor for EditImageTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: TOOL_EDIT.into(),
            description: "参考图编辑、合成及参考图驱动的生成。需要修改已有图、保留主体或参考多图时使用。参考图按给定顺序对应 <image1>、<image2> 等；可用 image_paths 指定本地图片路径，或用 image_indices 选择最近收到的图片（1 = 最近一张）；都省略时使用最近收到的一张。没有可用图片时请用户提供，不要编造输入，也不要改成纯文生图。参数最多 16 张；实际受 max_reference_images 配置限制（默认 4 张），超限会直接拒绝且不调用 ComfyUI。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "minLength": 1,
                        "description": "使用中文或英文自然语言，说明要改什么、哪些内容保持不变；多图时用 <image1>、<image2> 等指明各图用途，编号按最终输入顺序。只修改用户要求的范围。"
                    },
                    "negative": {
                        "type": "string",
                        "description": "可选的不希望出现的内容。未明确需要时省略，不机械套用通用负面词，也不要否定用户要求的主体或效果。"
                    },
                    "image_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 16,
                        "description": "已知存在的本地图片文件路径列表，不猜测路径、不接受 URL；可用聊天上下文「会话图片缓存」给出的绝对路径。与 image_indices 同时提供时，选中的最近图片在前，文件图片在后。"
                    },
                    "image_indices": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 1 },
                        "description": "最近收到图片的序号列表，1 = 最近一张，2 = 上一张。省略或留空时不按序号选择。"
                    },
                    "image_base64s": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 16,
                        "description": "Base64 编码的图片列表（可带 data:image/... 前缀）。一般由程序调用时使用，聊天场景优先用 image_paths 或 image_indices。"
                    },
                    "width": {
                        "type": "integer",
                        "minimum": 64,
                        "maximum": 4096,
                        "description": "可选输出宽度（像素）。省略时跟随第一张参考图的宽高比；仅在用户指定画布尺寸时填写。"
                    },
                    "height": {
                        "type": "integer",
                        "minimum": 64,
                        "maximum": 4096,
                        "description": "可选输出高度（像素）。省略时跟随第一张参考图的宽高比。"
                    },
                    "scale": {
                        "type": "number",
                        "minimum": 1,
                        "maximum": 8,
                        "description": "仅当用户要求放大时填写，例如 2。否则省略。"
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
            internal: false,
        })
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.execute_with_ctx(args, &ToolContext::default())
    }

    fn execute_with_ctx(&self, args: &serde_json::Value, ctx: &ToolContext) -> ToolResult {
        let parsed: EditArgs = match serde_json::from_value(args.clone()) {
            Ok(value) => value,
            Err(e) => return ToolResult::err(&format!("参数解析失败：{}", e)),
        };

        let reference_images = match collect_edit_images(
            &self.state.recent_images,
            &parsed,
            self.state.max_reference_images,
            ctx.peer(),
        ) {
            Ok(images) => images,
            Err(e) => return ToolResult::err(&e),
        };

        let reference_names: Vec<String> = reference_images
            .iter()
            .enumerate()
            .map(|(i, _)| format!("参考图{}", i + 1))
            .collect();
        let request = QwenRequest {
            prompt: references::reinforce_exposure(parsed.prompt.trim()),
            negative: parsed.negative,
            width: parsed.width,
            height: parsed.height,
            scale: parsed.scale,
            reference_images,
            ..Default::default()
        };
        // 和 generate 一样改成异步：ComfyUI 一轮可能 2~10 分钟，同步调用会被
        // 工具超时（默认 180s）拦腰截断，模型只能回一句「卡住了」；更关键的是
        // 同步路径不会发 image.gen.complete，Agent 就没有「先看再发」的机会。
        let job_id = new_job_id();
        let peer_id = ctx.peer_id.clone();
        let hint = job_id.clone();
        let state = Arc::clone(&self.state);
        std::thread::spawn(move || {
            run_generation_async(state, Mode::Edit, request, job_id, peer_id, reference_names);
        });
        ToolResult::ok(&format!(
            "已开始改（任务 {hint}）。异步的，不用等，先照常回话。\
             现在还没改好：不要说你已经改好/发出去了，最多说「等我一下」。\
             画完会把图先给你自己看，检查有没有崩坏、有没有改坏原图；\
             确认没问题再用 send_generated 发给对方，不满意就重画或如实说没改好。"
        ))
    }
}

/// 一次生成最终挂上的参考图（场景解析 + 用户自带图）。
#[derive(Debug)]
struct ResolvedReferences {
    /// 实际生效的场景名（auto 已解析成具体场景）
    scene: String,
    /// 用于日志/回执的文件名或来源标记，顺序与 `<imageN>` 一致
    names: Vec<String>,
    images: Vec<Vec<u8>>,
    /// 场景参考图张数；用户图从它后面开始编号（`<image{scene_ref_count + 1}>`）。
    scene_ref_count: usize,
    /// 这次是否把「对方最近发来的图」挂进了参考图。
    user_image_used: bool,
}

/// 按 yueyue 的规则决定挂哪些参考图：
/// 1. `references` 显式点名 → 用它（覆盖场景）；
/// 2. 否则按 `scene` 取（`auto` 时看提示词有没有人物线索）；
/// 3. 再追加用户自己给的图（路径 / 最近收到的图 / base64）；
/// 4. 去重后不得超过 `max_reference_images`。
fn resolve_generate_references(
    state: &SharedState,
    args: &GenerateArgs,
    peer_id: Option<&str>,
) -> Result<ResolvedReferences, String> {
    let max = state.max_reference_images as usize;
    let declared = args.references.as_ref().map_or(0, Vec::len)
        + args.image_paths.as_ref().map_or(0, Vec::len)
        + args.image_indices.as_ref().map_or(0, Vec::len)
        + args.image_base64s.as_ref().map_or(0, Vec::len);
    if declared > max {
        return Err(format!(
            "参考图 {} 张超过本机上限 {} 张（max_reference_images，可在插件配置中调整）",
            declared, max
        ));
    }

    // 每次出图重新扫 refs 目录：换图/加图不用重启插件。
    let library = ReferenceLibrary::scan(&state.reference_dir);

    let requested = args
        .scene
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| state.default_scene.clone());
    let scene = if requested == "auto" {
        references::detect_scene(&args.prompt).to_string()
    } else {
        requested
    };

    let scene_paths = if let Some(tokens) = args.references.as_ref().filter(|list| !list.is_empty())
    {
        library.resolve_tokens(tokens)?
    } else {
        library.resolve_scene(&scene)?
    };

    let explicit: Vec<PathBuf> = args
        .image_paths
        .as_ref()
        .map(|paths| paths.iter().map(PathBuf::from).collect())
        .unwrap_or_default();
    let scene_keys: HashSet<PathBuf> = scene_paths
        .iter()
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.clone()))
        .collect();
    let merged = merge_references(scene_paths, explicit, max)?;

    let mut names: Vec<String> = merged
        .iter()
        .filter_map(|path| {
            path.file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .collect();
    // 这里统计的是最终图片里属于「场景自带」的图，而不是 merged.len()。
    // 后者把 image_paths 里用户给的图也算进去，会导致 user_image_used
    // 永远为 false —— 换装时没有「<image2> 只取衣服」的约束，脸和衣服都漂。
    let scene_ref_count = merged
        .iter()
        .filter(|path| {
            let key = path.canonicalize().unwrap_or_else(|_| (*path).clone());
            scene_keys.contains(&key)
        })
        .count();
    let mut images: Vec<Vec<u8>> = Vec::with_capacity(merged.len());
    for path in &merged {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("读取参考图失败 {}：{}", path.display(), e))?;
        engine::validate_reference_image(images.len() + 1, &bytes)?;
        images.push(bytes);
    }

    // AstrBot 的 use_user_image：换装/「照着这张」时，把对方最近发来的图自动挂成
    // <image{scene_refs+1}>。模型漏传 image_indices 也能用上那件衣服。
    let prompt_wants_user_image = [
        "这张图", "图里", "参考图", "照这张", "照着", "同款", "这个动作", "这个姿势",
        "穿这个", "穿这套", "图2",
    ]
    .iter()
    .any(|hint| args.prompt.contains(hint));
    let use_user_image = args.use_user_image.unwrap_or(false) || prompt_wants_user_image;
    let has_explicit_user_refs = args
        .image_paths
        .as_ref()
        .is_some_and(|list| !list.is_empty())
        || args
            .image_indices
            .as_ref()
            .is_some_and(|list| !list.is_empty())
        || args
            .image_base64s
            .as_ref()
            .is_some_and(|list| !list.is_empty());
    if use_user_image && !has_explicit_user_refs {
        const USER_IMAGE_TTL_MS: u64 = 15 * 60 * 1000;
        let cache = state.recent_images.lock();
        let latest = cache
            .iter()
            .find(|image| peer_id.map_or(true, |peer| image.peer_id == peer));
        match latest {
            Some(latest) if now_ms().saturating_sub(latest.received_ms) <= USER_IMAGE_TTL_MS => {
                images.push(decode_base64_image(&latest.base64)?);
                names.push("对方刚发的图".into());
            }
            Some(_) => {
                state
                    .logger
                    .info("换装参考：最近一张用户图已超过 15 分钟，本次只挂定妆参考");
            }
            None => {
                state
                    .logger
                    .info("换装参考：还没有收到用户图片，本次只挂定妆参考");
            }
        }
    }

    if let Some(indices) = args.image_indices.as_ref().filter(|list| !list.is_empty()) {
        let cache = state.recent_images.lock();
        let scoped: Vec<&CachedImage> = cache
            .iter()
            .filter(|image| peer_id.map_or(true, |peer| image.peer_id == peer))
            .collect();
        for index in indices {
            if *index == 0 || *index > scoped.len() {
                return Err(format!(
                    "图片序号无效：最近只收到 {} 张图片，序号从 1（最近一张）开始",
                    scoped.len()
                ));
            }
            images.push(decode_base64_image(&scoped[*index - 1].base64)?);
            names.push(format!("最近第{index}张"));
        }
    }
    if let Some(base64s) = args.image_base64s.as_ref() {
        for (offset, base64) in base64s.iter().enumerate() {
            images.push(
                decode_base64_image(base64)
                    .map_err(|e| format!("第 {} 张 Base64 图片无法解码：{}", offset + 1, e))?,
            );
            names.push(format!("base64#{}", offset + 1));
        }
    }
    if images.len() > max {
        return Err(format!(
            "参考图 {} 张超过本机上限 {} 张（max_reference_images，可在插件配置中调整）",
            images.len(),
            max
        ));
    }

    // 场景参考之后还有图，就是这次一并挂上的用户图（换装的衣服/姿势/场景）。
    let user_image_used = images.len() > scene_ref_count;
    Ok(ResolvedReferences {
        scene,
        names,
        images,
        scene_ref_count,
        user_image_used,
    })
}

/// 按 AstrBot 的语义收集参考图：序号图在前、文件图在后；
/// 三者都为空时回退到最近收到的一张图片。
///
/// 上限校验在任何文件读取/解码/ComfyUI 请求之前完成，超限直接拒绝。
fn collect_edit_images(
    recent_images: &Mutex<VecDeque<CachedImage>>,
    args: &EditArgs,
    max_reference_images: u32,
    peer_id: Option<&str>,
) -> Result<Vec<Vec<u8>>, String> {
    let declared_count = args
        .image_indices
        .as_ref()
        .map_or(0, Vec::len)
        + args.image_paths.as_ref().map_or(0, Vec::len)
        + args.image_base64s.as_ref().map_or(0, Vec::len);
    if declared_count > 0 {
        ensure_reference_limit(declared_count, max_reference_images)?;
    }

    let mut images: Vec<Vec<u8>> = Vec::new();

    if let Some(indices) = args.image_indices.as_ref().filter(|list| !list.is_empty()) {
        let cache = recent_images.lock();
        let scoped: Vec<&CachedImage> = cache
            .iter()
            .filter(|image| peer_id.map_or(true, |peer| image.peer_id == peer))
            .collect();
        for index in indices {
            if *index == 0 || *index > scoped.len() {
                return Err(format!(
                    "图片序号无效：最近只收到 {} 张图片，序号从 1（最近一张）开始",
                    scoped.len()
                ));
            }
            let cached = scoped[*index - 1];
            images.push(decode_base64_image(&cached.base64).map_err(|e| {
                format!("第 {} 张最近图片无法解码：{}", index, e)
            })?);
        }
    }

    if let Some(paths) = args.image_paths.as_ref() {
        for path in paths {
            let bytes = std::fs::read(path)
                .map_err(|e| format!("读取参考图失败 {}：{}", path, e))?;
            images.push(bytes);
        }
    }

    if let Some(base64s) = args.image_base64s.as_ref() {
        for (offset, base64) in base64s.iter().enumerate() {
            images.push(
                decode_base64_image(base64)
                    .map_err(|e| format!("第 {} 张 Base64 图片无法解码：{}", offset + 1, e))?,
            );
        }
    }

    if images.is_empty() {
        let cache = recent_images.lock();
        if let Some(latest) = cache
            .iter()
            .find(|image| peer_id.map_or(true, |peer| image.peer_id == peer))
        {
            images.push(decode_base64_image(&latest.base64)?);
        }
    }

    if images.is_empty() {
        return Err(
            "编辑需要至少一张参考图片：请在消息中附图，或提供 image_paths / image_base64s".into(),
        );
    }
    ensure_reference_limit(images.len(), max_reference_images)?;
    Ok(images)
}

fn ensure_reference_limit(count: usize, max_reference_images: u32) -> Result<(), String> {
    if count > max_reference_images as usize {
        return Err(format!(
            "参考图 {} 张超过本机上限 {} 张（max_reference_images，可在插件配置中调整）",
            count, max_reference_images
        ));
    }
    if count > workflow::MAX_REFERENCE_IMAGES {
        return Err(format!(
            "最多支持 {} 张参考图（收到 {} 张）",
            workflow::MAX_REFERENCE_IMAGES, count
        ));
    }
    Ok(())
}

/// 后台跑完一轮生成：把图放进暂存区，并发布带 `job_id` / `peer_id` 的完成事件。
/// 主程序订阅后会开「带图自检」回合，由 Agent 亲眼看过再决定存相册 / 发图 / 重画。
/// 生成失败是不是「ComfyUI 暂时连不上 / 显卡或内存一时分不出来」这类可重试错误。
///
/// 2026-12-13 本地实测：ComfyUI 重启的几十秒里，`/history` 和 `/upload/image`
/// 直接 connection refused；同一晚还有 comfy-aimdo 的 VBAR 分页故障
/// （`Fault failed: 2`）和宿主内存吃紧（`Unable to allocate … float32`）——
/// 这些都不是提示词/参数的问题，退避几十秒再提一次通常就能过。
/// 参数错误、真正的等待超时不重试，免得把真正的失败拖成十几分钟。
fn is_transient_generation_error(err: &str) -> bool {
    const HINTS: [&str; 9] = [
        "无法连接 comfyui",
        "error sending request",
        "connection refused",
        "连接被拒绝",
        // comfy-aimdo 的 VBAR 显存分页故障：重新提交一次往往就能分配成功。
        "fault failed",
        "vbar oom",
        // 宿主内存一时吃紧或显存临时不够：退避后重提，别直接判死。
        "unable to allocate",
        "cuda out of memory",
        "out of memory",
    ];
    let lower = err.to_ascii_lowercase();
    HINTS.iter().any(|hint| lower.contains(hint))
}

fn run_generation_async(
    state: Arc<SharedState>,
    mode: Mode,
    request: QwenRequest,
    job_id: String,
    peer_id: String,
    reference_names: Vec<String>,
) {
    let prompt = request.prompt.clone();
    // 连接/分配类错误自动重试 5 次（5s、10s、15s、20s、25s 退避，共约 75 秒），
    // 覆盖 ComfyUI 重启、显存分页故障和宿主内存一时吃紧。
    const MAX_ATTEMPTS: usize = 6;
    let mut attempt = 0;
    let outcome = loop {
        attempt += 1;
        match state.runtime.block_on(state.engine.generate(mode, &request)) {
            Ok(artifact) => break Ok(artifact),
            Err(e) if attempt < MAX_ATTEMPTS && is_transient_generation_error(&e) => {
                let backoff = (attempt * 5).min(30);
                state.logger.warn(format!(
                    "{} 第 {} 次可重试失败，{} 秒后重试：{}",
                    mode.as_str(),
                    attempt,
                    backoff,
                    e
                ));
                std::thread::sleep(Duration::from_secs(backoff as u64));
            }
            Err(e) => break Err(e),
        }
    };
    match outcome {
        Ok(artifact) => {
            let staging = staging_dir();
            if let Err(e) = fs::create_dir_all(&staging) {
                state.logger.error(format!("暂存区创建失败: {e}"));
                return;
            }
            let ext = std::path::Path::new(&artifact.file_path)
                .extension()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("png")
                .to_ascii_lowercase();
            let staged = staging.join(format!("{job_id}.{ext}"));
            if let Err(e) = fs::copy(&artifact.file_path, &staged) {
                state.logger.error(format!("暂存图拷贝失败: {e}"));
                return;
            }
            let _ = fs::write(
                staging.join(format!("{job_id}.json")),
                json!({
                    "prompt": prompt,
                    "seed": artifact.seed,
                    "peer_id": peer_id,
                    "source": artifact.file_path,
                    "mode": mode.as_str(),
                    "references": reference_names.clone(),
                })
                .to_string(),
            );
            state.logger.info(format!(
                "{} 完成（任务 {}，{} bytes，{} ms，暂存 {:?}），等待自检",
                mode.as_str(), job_id, artifact.bytes_len, artifact.elapsed_ms, staged
            ));
            if state.publish_event {
                state.event_bus.do_send(Event::new(
                    EVENT_TOPIC,
                    json!({
                        "status": "success",
                        "job_id": job_id,
                        "peer_id": peer_id,
                        "mode": artifact.mode.as_str(),
                        "path": staged.to_string_lossy(),
                        "file_path": artifact.file_path,
                        "filename": artifact.filename,
                        "prompt": prompt,
                        "width": artifact.width,
                        "height": artifact.height,
                        "bytes": artifact.bytes_len,
                        "elapsed_ms": artifact.elapsed_ms,
                        "seed": artifact.seed,
                        "reference_count": artifact.reference_count,
                        "prompt_id": artifact.prompt_id,
                        "queue_extra_secs": artifact.queue_extra_secs,
                        "uses_reference_latent": artifact.uses_reference_latent,
                        "references": reference_names,
                        "base64": artifact.base64,
                        "mime_type": artifact.mime_type,
                    }),
                    PLUGIN_NAME,
                ));
            } else {
                state
                    .logger
                    .info("publish_event=false，跳过 image.gen.complete（本轮不会自检/下发）");
            }
        }
        Err(e) => {
            state.logger.error(format!("{} 失败: {}", mode.as_str(), e));
            if state.publish_event {
                state.event_bus.do_send(Event::new(
                    "image.gen.failed",
                    json!({"job_id": job_id, "peer_id": peer_id, "error": e, "prompt": prompt}),
                    PLUGIN_NAME,
                ));
            }
        }
    }
}

// ── 插件主体 ────────────────────────────────────────────────────

pub struct ComfyQwenPlugin {
    info: PluginInfo,
    state: Option<Arc<SharedState>>,
    recent_images: Arc<Mutex<VecDeque<CachedImage>>>,
}

impl ComfyQwenPlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: PLUGIN_NAME.into(),
                version: "0.1.0".into(),
                description: "本地 ComfyUI 图片生成与参考图编辑插件。注册 comfyui_generate_image / comfyui_edit_image 工具；支持 1~16 张参考图编辑，生成完成后发布 image.gen.complete 事件。".into(),
                author: "BN_agent".into(),
                min_host_version: "0.1.0".into(),
            },
            state: None,
            recent_images: Arc::new(Mutex::new(VecDeque::new())),
        }
    }
}

impl Plugin for ComfyQwenPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        // 重新 start 同一实例时先清掉旧状态，避免半初始化残留。
        self.state = None;
        ctx.logger.info("comfyui-qwen-plugin 启动中...");
        // 从磁盘恢复最近图片索引：主程序发给插件的「本轮图」会带 image_path，
        // 插件重启 / 热重载后按这个索引重新读盘，image_indices 不会突然全空。
        {
            let mut cache = self.recent_images.lock();
            cache.clear();
            for item in load_recent_image_index() {
                let Ok(bytes) = std::fs::read(&item.path) else {
                    continue;
                };
                if bytes.is_empty() {
                    continue;
                }
                use base64::Engine as _;
                cache.push_back(CachedImage {
                    base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    received_ms: item.received_ms,
                    peer_id: item.peer_id,
                });
            }
            ctx.logger.info(format!(
                "恢复最近用户图片 {} 张（索引 {}）",
                cache.len(),
                recent_images_index_path().display()
            ));
        }
        let config = QwenConfig::load(Some(&ctx.config));
        ctx.logger.info(format!(
            "ComfyUI: {} | workflow: {} | output: {} | timeout: {}s",
            config.server_url,
            if config.workflow_file.trim().is_empty() {
                // 与实际加载的保持一致，别再写死旧文件名
                format!("内置 {}", engine::BUNDLED_WORKFLOW_NAME)
            } else {
                config.workflow_file.clone()
            },
            config.resolved_output_dir().display(),
            config.timeout_secs
        ));

        let reference_dir = config.reference_dir.clone();
        let default_scene = config.default_scene.clone();
        let engine = match QwenEngine::new(config) {
            Ok(engine) => engine,
            Err(e) => {
                let message = format!(
                    "初始化失败（请检查 ComfyUI 地址/工作流配置）：{}",
                    e
                );
                ctx.logger.error(&message);
                // 必须向上返回 Err，宿主才能回滚配置并保持工具注册状态一致。
                return Err(message.into());
            }
        };
        ctx.logger.info(format!("工作流：{}", engine.workflow_source()));

        let runtime = match Runtime::new() {
            Ok(runtime) => runtime,
            Err(e) => {
                let message = format!("创建 tokio runtime 失败：{}", e);
                ctx.logger.error(&message);
                return Err(message.into());
            }
        };

        let library = ReferenceLibrary::scan(&reference_dir);
        ctx.logger.info(format!(
            "参考图库：{}（{} 张：{}）| 默认场景 {}",
            reference_dir,
            library.entries().len(),
            if library.is_empty() {
                "空".to_string()
            } else {
                library.aliases().join(" / ")
            },
            default_scene
        ));

        let state = Arc::new(SharedState {
            runtime,
            publish_event: engine.publish_event(),
            max_reference_images: engine.max_reference_images(),
            engine: Arc::new(engine),
            event_bus: ctx.event_bus.clone(),
            recent_images: self.recent_images.clone(),
            reference_dir,
            default_scene,
            logger: ctx.logger.clone(),
        });

        if let Some(registry) = &ctx.tool_registry {
            registry
                .lock()
                .register(Arc::new(GenerateImageTool { state: state.clone() }));
            registry
                .lock()
                .register(Arc::new(EditImageTool { state: state.clone() }));
            ctx.logger.info(format!(
                "工具 {} / {} 已注册",
                TOOL_GENERATE, TOOL_EDIT
            ));
        }

        self.state = Some(state);
        ctx.logger.info("comfyui-qwen-plugin 启动完成");
        Ok(())
    }

    fn stop(&mut self) {
        self.state = None;
    }

    fn on_event(&self, event: &Event) -> bool {
        // 安卓 / HTTP 通道由 main-app 发 `user.image`；IM 通道走 `user.message`。
        if matches!(event.topic.as_str(), "user.message" | "user.image") {
            if let Some(base64) = event.data.get("image_base64").and_then(Value::as_str) {
                if !base64.is_empty() {
                    let mime = event
                        .data
                        .get("mime_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/jpeg")
                        .to_string();
                    let path = event
                        .data
                        .get("image_path")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let mut cache = self.recent_images.lock();
                    let peer_id = event
                        .data
                        .get("peer_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    cache.push_front(CachedImage {
                        base64: base64.to_string(),
                        received_ms: now_ms(),
                        peer_id: peer_id.clone(),
                    });
                    cache.truncate(RECENT_IMAGE_LIMIT);
                    if let Some(path) = path.filter(|p| !p.trim().is_empty()) {
                        let mut refs = load_recent_image_index();
                        refs.retain(|item| item.path != path);
                        refs.insert(
                            0,
                            PersistedImageRef {
                                peer_id: peer_id.clone(),
                                path,
                                received_ms: now_ms(),
                            },
                        );
                        refs.truncate(RECENT_IMAGE_LIMIT);
                        save_recent_image_index(&refs);
                    }
                    if let Some(state) = self.state.as_ref() {
                        state.logger.info(format!(
                            "缓存用户图片 {} KB（peer={:?}，{}）",
                            base64.len() / 1024,
                            peer_id,
                            mime
                        ));
                    }
                }
            }
        }
        true
    }

    fn config_schema(&self) -> Option<PluginConfigSchema> {
        serde_json::from_str::<PluginConfigSchema>(include_str!("../config_schema.json")).ok()
    }
}

// ── FFI ─────────────────────────────────────────────────────────

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(ComfyQwenPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_interface::config::merge_with_defaults;

    #[test]
    fn transient_connection_errors_are_retried() {
        assert!(is_transient_generation_error(
            "查询生成状态失败：error sending request for url (http://127.0.0.1:8188/history/x)"
        ));
        assert!(is_transient_generation_error(
            "上传参考图失败（无法连接 ComfyUI）：error sending request"
        ));
        // 2026-12-13 实测的两类非连接故障：VBAR 分页故障与宿主内存分配失败，
        // 退避后重提通常能过，也按可重试处理。
        assert!(is_transient_generation_error("ComfyUI 执行失败：Fault failed: 2"));
        assert!(is_transient_generation_error(
            "ComfyUI 执行失败：Unable to allocate 8.44 MiB for an array with shape (1280, 576, 3) and data type float32"
        ));
        assert!(is_transient_generation_error("CUDA out of memory. Tried to allocate 2.00 GiB"));
        // 参数错误 / 超时 / 确定性执行失败不重试，避免把真正的失败拖长。
        assert!(!is_transient_generation_error("提示词不能为空"));
        assert!(!is_transient_generation_error("等待生成结果超时（900 秒）"));
        assert!(!is_transient_generation_error("ComfyUI 执行失败：node error"));
    }

    #[test]
    fn config_schema_json_covers_all_fields() {
        let schema = ComfyQwenPlugin::new()
            .config_schema()
            .expect("schema should parse");
        assert_eq!(schema.version, 1);
        assert!(schema.title.contains("生图"));
        for name in [
            "server_url",
            "timeout_secs",
            "workflow_file",
            "default_width",
            "default_height",
            "default_steps",
            "default_cfg",
            "default_negative",
            "output_dir",
            "publish_event",
            "max_reference_images",
            "reference_dir",
            "default_scene",
        ] {
            assert!(schema.fields.contains_key(name), "missing field {name}");
        }
        assert!(schema.fields.values().all(|field| !field.secret));
        let limit = &schema.fields["max_reference_images"];
        assert_eq!(limit.default, json!(4));
        assert_eq!(limit.min, Some(1.0));
        assert_eq!(limit.max, Some(16.0));
    }

    #[test]
    fn schema_defaults_match_runtime_defaults() {
        let schema = ComfyQwenPlugin::new().config_schema().expect("schema");
        let merged = merge_with_defaults(&schema, &json!({}));
        let config = QwenConfig::from_json(&merged);
        assert_eq!(config, QwenConfig::default());
    }

    #[test]
    fn edit_args_accept_null_optional_arrays() {
        let args: EditArgs = serde_json::from_value(json!({
            "prompt": "把背景改成白色",
            "image_paths": null,
            "image_indices": null,
            "image_base64s": null
        }))
        .expect("null arrays accepted");
        assert!(args.image_paths.is_none());
        assert!(args.image_indices.is_none());
        assert!(args.image_base64s.is_none());
    }

    #[test]
    fn generate_args_reject_unknown_fields_only_when_strict() {
        // serde 默认忽略未知字段；工具 schema 的 additionalProperties=false 由宿主/LLM 约束。
        let args: GenerateArgs = serde_json::from_value(json!({
            "prompt": "test",
            "unexpected": true
        }))
        .expect("unknown field tolerated at deserialize layer");
        assert_eq!(args.prompt, "test");
    }

    fn edit_args() -> EditArgs {
        EditArgs {
            prompt: "p".into(),
            negative: None,
            width: None,
            height: None,
            scale: None,
            image_paths: None,
            image_indices: None,
            image_base64s: None,
        }
    }

    #[test]
    fn collect_edit_images_reports_missing_images() {
        let cache = Mutex::new(VecDeque::new());
        let err = collect_edit_images(&cache, &edit_args(), 4, None).expect_err("no images");
        assert!(err.contains("至少一张参考图片"), "{err}");
    }

    #[test]
    fn collect_edit_images_uses_recent_image_fallback() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&8u32.to_be_bytes());
        png.extend_from_slice(&8u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let base64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
        let cache = Mutex::new(VecDeque::from([CachedImage {
            base64: base64.clone(),
            received_ms: 0,
            peer_id: String::new(),
        }]));

        let images = collect_edit_images(&cache, &edit_args(), 4, None).expect("fallback");
        assert_eq!(images, vec![png]);

        let mut args = edit_args();
        args.image_indices = Some(vec![2]);
        let err = collect_edit_images(&cache, &args, 4, None).expect_err("index out of range");
        assert!(err.contains("序号无效"), "{err}");
    }

    #[test]
    fn collect_edit_images_keeps_index_order() {
        let newest = b"\x89PNG\r\n\x1a\nnewest".to_vec();
        let older = b"\x89PNG\r\n\x1a\nolder".to_vec();
        let encode = |bytes: &[u8]| {
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
        };
        let cache = Mutex::new(VecDeque::from([
            CachedImage {
                base64: encode(&newest),
                received_ms: 2,
                peer_id: String::new(),
            },
            CachedImage {
                base64: encode(&older),
                received_ms: 1,
                peer_id: String::new(),
            },
        ]));

        let mut args = edit_args();
        args.image_indices = Some(vec![2, 1]);
        let images = collect_edit_images(&cache, &args, 4, None).expect("indices");
        assert_eq!(images, vec![older, newest], "index 2 在前，index 1 在后");
    }

    // ── 参考图上限（max_reference_images，默认 4） ───────────────

    fn base64_image(tag: &str) -> String {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(tag.as_bytes());
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)
    }

    #[test]
    fn default_max_reference_images_is_four() {
        assert_eq!(QwenConfig::default().max_reference_images, 4);
    }

    #[test]
    fn collect_edit_images_allows_configured_eight() {
        let cache = Mutex::new(VecDeque::new());
        let mut args = edit_args();
        args.image_base64s = Some((0..8).map(|i| base64_image(&format!("u{i}"))).collect());
        let images = collect_edit_images(&cache, &args, 8, None).expect("8 allowed");
        assert_eq!(images.len(), 8);
    }

    #[test]
    fn collect_edit_images_rejects_over_limit_before_reading_files() {
        let cache = Mutex::new(VecDeque::new());
        let mut args = edit_args();
        // 故意使用不存在的路径：如果先读文件会报「读取参考图失败」，这里应优先报上限。
        args.image_paths = Some(
            (0..5)
                .map(|i| format!("definitely-missing-{i}.png"))
                .collect(),
        );
        let err = collect_edit_images(&cache, &args, 4, None).expect_err("5 > 4");
        assert!(err.contains("参考图 5 张超过本机上限 4 张"), "{err}");
        assert!(err.contains("max_reference_images"), "{err}");
        assert!(!err.contains("读取参考图失败"), "{err}");
    }

    #[test]
    fn collect_edit_images_counts_all_sources_together() {
        let cache = Mutex::new(VecDeque::new());
        let mut args = edit_args();
        args.image_indices = Some(vec![1, 1]); // 序号会在索引检查时失败，但上限应优先
        args.image_paths = Some(vec!["a.png".into(), "b.png".into()]);
        args.image_base64s = Some(vec![base64_image("c")]);
        let err = collect_edit_images(&cache, &args, 4, None).expect_err("2+2+1=5 > 4");
        assert!(err.contains("参考图 5 张超过本机上限 4 张"), "{err}");
    }

    #[test]
    fn edit_tool_rejects_over_limit_without_network_call() {
        // 在普通测试上下文构造（System::block_on 仅用于创建 EventBus），
        // 避免在 async 上下文中 drop tokio Runtime。
        let system = actix_rt::System::new();
        let (state, tool, args) = system.block_on(async {
            // server 指向不可达端口：若发生任何 ComfyUI 请求，错误会是连接失败而不是上限提示。
            let config = QwenConfig {
                server_url: "http://127.0.0.1:1".into(),
                max_reference_images: 4,
                ..Default::default()
            };
            let engine = QwenEngine::new(config).expect("engine builds without connecting");
            let event_bus = EventBus::new().start();
            let state = Arc::new(SharedState {
                runtime: Runtime::new().expect("runtime"),
                engine: Arc::new(engine),
                event_bus: event_bus.clone(),
                recent_images: Arc::new(Mutex::new(VecDeque::new())),
                publish_event: false,
                max_reference_images: 4,
                reference_dir: references::DEFAULT_REFERENCE_DIR.to_string(),
                default_scene: "auto".to_string(),
                logger: PluginLogger::new(event_bus, PLUGIN_NAME.to_string()),
            });
            let tool = EditImageTool {
                state: state.clone(),
            };
            let args = json!({
                "prompt": "把背景改成白色",
                "image_base64s": (0..5).map(|i| base64_image(&format!("n{i}"))).collect::<Vec<_>>()
            });
            (state, tool, args)
        });

        let result = tool.execute(&args);
        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("参考图 5 张超过本机上限 4 张"), "{error}");
        assert!(!error.contains("无法连接"), "must fail before network: {error}");

        drop(tool);
        drop(state);
    }

    #[test]
    fn plugin_info_name_matches_config_file_name() {
        let plugin = ComfyQwenPlugin::new();
        assert_eq!(plugin.info().name, "comfyui-qwen-plugin");
        assert_eq!(plugin.info().name, PLUGIN_NAME);
    }

    // ── 启动失败必须向上返回 Err（QA #7 回归） ───────────────────

    fn start_config(workflow_file: &str) -> Value {
        json!({
            "server_url": "http://127.0.0.1:8188",
            "timeout_secs": 900,
            "workflow_file": workflow_file,
            "default_width": 1024,
            "default_height": 1024,
            "default_steps": 25,
            "default_cfg": 1.0,
            "default_negative": "",
            "output_dir": "",
            "publish_event": true,
            "max_reference_images": 4
        })
    }

    #[actix_rt::test]
    async fn start_returns_err_and_registers_no_tools_when_workflow_missing() {
        let mut plugin = ComfyQwenPlugin::new();
        let mut ctx = PluginContext::for_test(PLUGIN_NAME);
        ctx.config = start_config("definitely-missing-workflow.json");
        let registry = ctx.tool_registry.clone().expect("test registry");

        let error = plugin.start(ctx).expect_err("missing workflow must fail start");
        let message = error.to_string();
        assert!(message.contains("初始化失败"), "{message}");
        assert!(message.contains("找不到工作流文件"), "{message}");
        assert!(plugin.state.is_none(), "must not keep half-initialized state");
        assert!(
            registry.lock().all_defs().is_empty(),
            "no tools may be registered on failed start"
        );
    }

    #[actix_rt::test]
    async fn start_returns_err_when_workflow_json_invalid() {
        let path = std::env::temp_dir().join(format!(
            "bn-qwen-invalid-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, "{not valid json").expect("write temp workflow");

        let mut plugin = ComfyQwenPlugin::new();
        let mut ctx = PluginContext::for_test(PLUGIN_NAME);
        ctx.config = start_config(&path.to_string_lossy());
        let registry = ctx.tool_registry.clone().expect("test registry");

        let error = plugin.start(ctx).expect_err("invalid workflow must fail start");
        let message = error.to_string();
        assert!(message.contains("不是有效 JSON"), "{message}");
        assert!(plugin.state.is_none());
        assert!(registry.lock().all_defs().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[actix_rt::test]
    async fn start_returns_err_when_required_bindings_missing() {
        let path = std::env::temp_dir().join(format!(
            "bn-qwen-nobind-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &path,
            r#"{"1":{"class_type":"KSampler","inputs":{"steps":25}}}"#,
        )
        .expect("write temp workflow");

        let mut plugin = ComfyQwenPlugin::new();
        let mut ctx = PluginContext::for_test(PLUGIN_NAME);
        ctx.config = start_config(&path.to_string_lossy());
        let error = plugin.start(ctx).expect_err("missing bindings must fail start");
        let message = error.to_string();
        assert!(message.contains("缺少绑定"), "{message}");
        assert!(plugin.state.is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[actix_rt::test]
    async fn start_returns_err_when_max_reference_images_out_of_range() {
        for value in [0, 17] {
            let mut plugin = ComfyQwenPlugin::new();
            let mut ctx = PluginContext::for_test(PLUGIN_NAME);
            ctx.config = start_config("");
            ctx.config["max_reference_images"] = json!(value);
            let registry = ctx.tool_registry.clone().expect("test registry");

            let error = plugin
                .start(ctx)
                .expect_err("invalid max_reference_images must fail start");
            let message = error.to_string();
            assert!(message.contains("max_reference_images"), "{message}");
            assert!(message.contains("1~16"), "{message}");
            assert!(plugin.state.is_none());
            assert!(registry.lock().all_defs().is_empty());
        }
    }

    // ── 场景 → 参考图：每个场景都要挂对自己那几张（不止自拍） ─────

    /// 造一个和 `data/yueyue/refs` 同名的临时图库，只校验魔数，所以内容随意。
    fn make_ref_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bn-qwen-refs-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create refs dir");
        for name in [
            "yueyue_self_face.png",
            "yueyue_self_ref_full.png",
            "yueyue_school_face.png",
            "yueyue_school_uniform_ref.png",
            "yueyue_room_collage_full.png",
            "yueyue_room_single.jpg",
        ] {
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.extend_from_slice(name.as_bytes());
            std::fs::write(dir.join(name), bytes).expect("write ref");
        }
        dir
    }

    fn generate_args(prompt: &str, scene: Option<&str>) -> GenerateArgs {
        GenerateArgs {
            prompt: prompt.into(),
            negative: None,
            width: None,
            height: None,
            scale: None,
            scene: scene.map(str::to_string),
            references: None,
            image_paths: None,
            image_indices: None,
            image_base64s: None,
            use_user_image: None,
        }
    }

    fn state_with_refs(
        system: &actix_rt::SystemRunner,
        dir: &std::path::Path,
        default_scene: &str,
    ) -> SharedState {
        // EventBus 必须在 actor system 里 start；SharedState 自带 tokio Runtime，
        // 所以整个构造放到 block_on 里，建完再交回同步上下文（否则 drop 会 panic）。
        system.block_on(async {
            let event_bus = EventBus::new().start();
            let config = QwenConfig {
                server_url: "http://127.0.0.1:1".into(),
                ..Default::default()
            };
            let engine = QwenEngine::new(config).expect("engine builds without connecting");
            SharedState {
                runtime: Runtime::new().expect("runtime"),
                engine: Arc::new(engine),
                event_bus: event_bus.clone(),
                recent_images: Arc::new(Mutex::new(VecDeque::new())),
                publish_event: false,
                max_reference_images: 4,
                reference_dir: dir.to_string_lossy().into_owned(),
                default_scene: default_scene.into(),
                logger: PluginLogger::new(event_bus, PLUGIN_NAME.to_string()),
            }
        })
    }

    #[test]
    fn every_scene_resolves_its_own_references() {
        let dir = make_ref_dir();
        let system = actix_rt::System::new();
        let state = state_with_refs(&system, &dir, "auto");

        let cases: [(&str, &str, &[&str]); 10] = [
            ("selfie", "她坐在窗边捧着咖啡杯", &["yueyue_self_ref_full.png"]),
            ("portrait", "特写头像，看向镜头", &["yueyue_self_ref_full.png"]),
            (
                "school",
                "她站在教室里，白衬衫校服",
                &["yueyue_self_ref_full.png", "yueyue_school_uniform_ref.png"],
            ),
            (
                "indoor",
                "她坐在客厅沙发上",
                &["yueyue_self_ref_full.png", "yueyue_room_collage_full.png"],
            ),
            (
                "bedroom",
                "她坐在床上抱着膝盖",
                &["yueyue_self_ref_full.png", "yueyue_room_single.jpg"],
            ),
            ("outfit", "换一条白色连衣裙", &["yueyue_self_ref_full.png"]),
            ("outdoor", "走在傍晚的街上", &["yueyue_self_ref_full.png"]),
            ("couple", "她和朋友一起合影", &["yueyue_self_ref_full.png"]),
            ("edit", "把背景换成白色", &["yueyue_self_ref_full.png"]),
            ("none", "一只蓝色陶瓷小鸟", &[]),
        ];

        for (scene, prompt, expected) in cases {
            let resolved =
                resolve_generate_references(&state, &generate_args(prompt, Some(scene)), None)
                .unwrap_or_else(|e| panic!("场景 {scene} 解析失败：{e}"));
            assert_eq!(resolved.scene, scene);
            assert_eq!(resolved.names, expected, "场景 {scene} 挂错了参考图");
            assert_eq!(
                resolved.images.len(),
                expected.len(),
                "场景 {scene} 图片数与名字数不一致"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_scene_attaches_refs_only_for_people() {
        let dir = make_ref_dir();
        let system = actix_rt::System::new();
        let state = state_with_refs(&system, &dir, "auto");

        let person =
            resolve_generate_references(&state, &generate_args("她的自拍，银白双马尾", None), None)
                .expect("有人物线索");
        assert_eq!(person.scene, "selfie");
        assert_eq!(person.names, vec!["yueyue_self_ref_full.png"]);

        let scenery =
            resolve_generate_references(&state, &generate_args("一间空房间，午后阳光", None), None)
                .expect("纯景物");
        assert_eq!(scenery.scene, "none");
        assert!(scenery.names.is_empty());
        assert!(scenery.images.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outfit_prompt_auto_attaches_latest_user_image() {
        let dir = make_ref_dir();
        let system = actix_rt::System::new();
        let state = state_with_refs(&system, &dir, "auto");
        let user_image = base64_image("outfit");
        state.recent_images.lock().push_front(CachedImage {
            base64: user_image.clone(),
            received_ms: now_ms(),
            peer_id: String::new(),
        });

        let resolved = resolve_generate_references(
            &state,
            &generate_args("穿这个，照着图里的衣服换", Some("outfit")),
            None,
        )
        .expect("outfit refs");
        assert_eq!(resolved.scene_ref_count, 1, "定妆参考在前");
        assert!(resolved.user_image_used);
        assert_eq!(resolved.images.len(), 2, "定妆 + 用户图");
        assert_eq!(resolved.names[1], "对方刚发的图");

        // 超过 15 分钟的旧图不再自动挂，避免拿过期截图当衣服参考。
        state.recent_images.lock().front_mut().unwrap().received_ms =
            now_ms().saturating_sub(16 * 60 * 1000);
        let expired = resolve_generate_references(
            &state,
            &generate_args("穿这个，照着图里的衣服换", Some("outfit")),
            None,
        )
        .expect("expired refs");
        assert!(!expired.user_image_used);
        assert_eq!(expired.images.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_user_path_still_counts_as_reference() {
        let dir = make_ref_dir();
        let system = actix_rt::System::new();
        let state = state_with_refs(&system, &dir, "auto");
        let outfit_path = dir.join("user_outfit.jpg");
        let outfit_base64 = base64_image("outfit");
        let outfit_bytes = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            outfit_base64,
        )
        .expect("decode outfit");
        std::fs::write(&outfit_path, outfit_bytes).expect("write outfit");

        let mut args = generate_args("换上这套衣服", Some("outfit"));
        args.image_paths = Some(vec![outfit_path.display().to_string()]);
        let resolved = resolve_generate_references(&state, &args, None).expect("outfit path");

        assert_eq!(resolved.scene_ref_count, 1, "image2 仍从定妆之后编号");
        assert!(resolved.user_image_used, "用户图必须被识别成第二参考图");
        assert_eq!(resolved.images.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_images_from_other_peers_do_not_leak() {
        let cache = Mutex::new(VecDeque::from([CachedImage {
            base64: base64_image("someone-else"),
            received_ms: now_ms(),
            peer_id: "android:other".into(),
        }]));
        let err = collect_edit_images(&cache, &edit_args(), 4, Some("android:me"))
            .expect_err("peer must not leak");
        assert!(!err.contains("someone-else"), "{err}");
        assert!(err.contains("至少一张参考图片"), "{err}");
    }

    #[test]
    fn user_image_event_persists_path_index_for_restart() {
        let dir = std::env::temp_dir().join(format!("bn-qwen-index-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let index_path = dir.join("recent.json");
        let image_path = dir.join("outfit.png");
        std::fs::write(&image_path, b"\x89PNG\r\n\x1a\noutfit").expect("write image");

        let previous = std::env::var("COMFYUI_QWEN_USER_IMAGE_INDEX").ok();
        std::env::set_var("COMFYUI_QWEN_USER_IMAGE_INDEX", &index_path);

        let plugin = ComfyQwenPlugin::new();
        let event = Event::new(
            "user.image",
            json!({
                "peer_id": "android:me",
                "image_base64": base64_image("outfit"),
                "mime_type": "image/png",
                "image_path": image_path.display().to_string(),
            }),
            "test",
        );
        assert!(plugin.on_event(&event));

        let persisted: Vec<PersistedImageRef> =
            serde_json::from_str(&std::fs::read_to_string(&index_path).expect("index file"))
                .expect("index json");
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].peer_id, "android:me");
        assert_eq!(persisted[0].path, image_path.display().to_string());
        assert_eq!(plugin.recent_images.lock().len(), 1);
        assert_eq!(load_recent_image_index().len(), 1, "重启恢复应读到索引");

        match previous {
            Some(value) => std::env::set_var("COMFYUI_QWEN_USER_IMAGE_INDEX", value),
            None => std::env::remove_var("COMFYUI_QWEN_USER_IMAGE_INDEX"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_references_override_scene_and_unknown_scene_lists_choices() {
        let dir = make_ref_dir();
        let system = actix_rt::System::new();
        let state = state_with_refs(&system, &dir, "selfie");

        let mut args = generate_args("随便画", Some("bedroom"));
        args.references = Some(vec!["school".into(), "room".into()]);
        let resolved = resolve_generate_references(&state, &args, None).expect("显式点名优先");
        assert_eq!(
            resolved.names,
            vec![
                "yueyue_school_uniform_ref.png",
                "yueyue_room_collage_full.png"
            ]
        );

        let err =
            resolve_generate_references(&state, &generate_args("p", Some("selfie_v2")), None)
                .expect_err("未知场景要报错");
        assert!(err.contains("可用场景"), "{err}");
        assert!(err.contains("selfie"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
