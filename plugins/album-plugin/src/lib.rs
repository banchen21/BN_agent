//! album-plugin — 让 Agent 能「从自己的相册里挑张照片发给你」。
//!
//! ## 为什么单独一个插件
//!
//! 生图插件（image-gen-plugin / comfyui-qwen-plugin）需要 ComfyUI 常驻，模型随口一句
//! 「看看照片」时它多半不可用；而 Agent 的人设相册（`data/yueyue/album/*.png`）是现成的。
//! 这里提供五个**不依赖任何外部服务**的工具，围绕「这是她的相册」组织：
//! `album_browse` 翻清单、`album_view` 亲眼看原图、`album_save` 收新图、
//! `send_photo` 发旧照、`send_generated` 把刚画的一次性发走但不留档。
//!
//! ## 为什么分两步（v0.2）
//!
//! v0.1 是「随机挑一张直接发」——模型闭着眼发图，不知道自己发的是露脸特写还是衣冠不整的
//! 私房照，也就说不好「这张合不合适」。现在改成两步：
//!
//! 1. `album_browse`：只返回**候选清单**（序号 + 一句描述 + 标签 + sfw/private），不发图。
//! 2. `send_photo(index=N)`：只发模型自己挑中的那张，结果里回带这张的描述，
//!    模型因此知道自己刚发出去的是什么，也能顺着照片接话。
//!
//! 描述来自相册目录下的 `index.json`，由 `tools/build_album_index.py` 用视觉模型离线批量生成
//! （新照片重跑一次脚本即可增量补齐）。没索引时不会死锁：清单会标「未描述」，照样能发。
//!
//! ## 图片怎么到对方
//!
//! - **手机（peer 以 `android:` 开头）**：工具把图片放进 `ToolResult.metadata.image_base64`，
//!   主程序的 pipeline 看到这个字段就发 `assistant.image` 事件，由 ChatOutbox 按 peer 入队，
//!   手机轮询 `/api/chat/pending` 取走并落成图片气泡。
//! - **其它平台（Telegram / 微信 / web …）**：没有这条下行通道，所以不谎称「已发出」，
//!   只在结果里返回本地 `file_path`，由模型调用当前平台的发送图片工具
//!   （`tg_send_photo` / `wechat_send_image` 等）把文件发出去。
//!
//! ## 配置
//!
//! - `AGENT_ALBUM_DIR`：相册目录，默认依次尝试 `data/yueyue/album`、
//!   `main-app/data/yueyue/album`、`../data/yueyue/album`；
//! - `AGENT_ALBUM_MAX_BYTES`：单张上限（默认 8MB），超过的跳过，避免把队列撑爆。

use base64::Engine as _;
use plugin_interface::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const TOOL_SEND_PHOTO: &str = "send_photo";
const TOOL_ALBUM_BROWSE: &str = "album_browse";
const TOOL_ALBUM_VIEW: &str = "album_view";
const TOOL_ALBUM_SAVE: &str = "album_save";
const TOOL_SEND_GENERATED: &str = "send_generated";
/// 描述索引（`tools/build_album_index.py` 生成）。
const INDEX_FILE: &str = "index.json";

/// 支持的图片扩展名。
const EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

fn max_bytes() -> u64 {
    std::env::var("AGENT_ALBUM_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(8 * 1024 * 1024)
}

/// 相册目录：优先 env，其次按常见启动目录逐个探测。
fn album_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("AGENT_ALBUM_DIR") {
        let path = PathBuf::from(dir);
        if path.is_dir() {
            return Some(path);
        }
        log::warn!("[album-plugin] AGENT_ALBUM_DIR 不是目录：{:?}", path);
    }
    let candidates = [
        "data/yueyue/album",
        "main-app/data/yueyue/album",
        "../data/yueyue/album",
        "../../data/yueyue/album",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_dir())
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    }
}

/// 相册里的候选照片（按文件名排序，结果稳定，便于用 index 复现）。
fn album_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let cap = max_bytes();
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
                    .unwrap_or(false)
                && p.metadata().map(|m| m.len() <= cap).unwrap_or(false)
        })
        .collect();
    files.sort();
    files
}

/// 一张照片的「自我介绍」。
#[derive(Clone, Debug, Default)]
struct Caption {
    text: String,
    /// `sfw` 或 `private`（睡衣 / 裸露较多 / 明显私房）。
    level: String,
    tags: Vec<String>,
}

/// 读 `index.json`：文件名 → 描述。缺文件 / 坏 JSON 都当成「还没描述」。
fn load_captions(dir: &Path) -> HashMap<String, Caption> {
    let mut map = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(dir.join(INDEX_FILE)) else {
        return map;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        log::warn!("[album-plugin] {} 解析失败，按无描述处理", INDEX_FILE);
        return map;
    };
    let Some(items) = value.get("items").and_then(|v| v.as_object()) else {
        return map;
    };
    for (name, item) in items {
        let text = item
            .get("caption")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        let level = item
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("sfw")
            .to_lowercase();
        let tags = item
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.as_str())
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        map.insert(
            name.to_string(),
            Caption {
                text,
                level: if level == "private" { "private".into() } else { "sfw".into() },
                tags,
            },
        );
    }
    map
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("photo")
        .to_string()
}

// ── 生图暂存区（和 image-gen-plugin 共用）─────────────────────────────────

/// 刚画好、还没决定归属的图放这里。环境变量可覆盖；默认与 `main-app` 的工作目录一致。
fn staging_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("AGENT_GEN_STAGING_DIR") {
        return PathBuf::from(dir);
    }
    let candidates = ["temp_images/agent_gen", "main-app/temp_images/agent_gen"];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("temp_images/agent_gen"))
}

/// 任务号只允许 [A-Za-z0-9_-]，防目录穿越。
fn safe_job_id(args: &serde_json::Value) -> Option<String> {
    let id = args.get("job_id")?.as_str()?.trim();
    if id.is_empty() || id.len() > 64 {
        return None;
    }
    id.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        .then(|| id.to_string())
}

/// 找到暂存图（按任务号，扩展名无所谓）。
fn staged_file(dir: &Path, job_id: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            p.is_file()
                && p.file_stem().and_then(|s| s.to_str()) == Some(job_id)
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
                    .unwrap_or(false)
        })
}

/// 把一张新收进相册的图写进 `index.json`（增量，不动其他条目）。
fn write_caption(
    dir: &Path,
    name: &str,
    caption: &str,
    tags: &[String],
    level: &str,
    bytes: u64,
    mtime: f64,
) -> Result<(), String> {
    let path = dir.join(INDEX_FILE);
    let mut root = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({"items": {}}));
    if root.get("items").is_none() {
        root["items"] = serde_json::json!({});
    }
    root["items"][name] = serde_json::json!({
        "caption": caption,
        "tags": tags,
        "level": level,
        "bytes": bytes,
        "mtime": mtime,
    });
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

/// 不引入 rand：用时间做种子的 xorshift，够随机了。
#[allow(dead_code)] // 现在筛选/洗牌走 shuffled()，这里保留给单张随机兜底与单测
fn pick_index(len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    let mut x = seed | 1;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    (x % len as u64) as usize
}

/// 洗牌（Fisher-Yates），种子来自时钟 —— 每次 browse 给不同的一批。
fn shuffled(mut items: Vec<usize>) -> Vec<usize> {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for i in (1..items.len()).rev() {
        let j = (next() % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
    items
}

fn level_of(captions: &HashMap<String, Caption>, name: &str) -> String {
    captions
        .get(name)
        .map(|c| c.level.clone())
        .unwrap_or_else(|| "sfw".into())
}

/// 是否是手机端（只有手机端有 `assistant.image` 下行通道）。
///
/// 未知 peer（内部调用 / 老调用方）保持旧语义：当作手机端，结果仍是「已发出」。
fn is_android_peer(peer: Option<&str>) -> bool {
    peer.map(|p| p.starts_with("android:")).unwrap_or(true)
}

/// 返回给模型的绝对路径——平台发送工具（tg_send_photo / wechat_send_image）在宿主进程里
/// 直接按这个路径读文件，相对路径在换工作目录后就会失效。
fn absolute_path(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// 非手机端：告诉模型用当前平台的哪个工具把本地文件发出去。
fn platform_send_hint(peer: Option<&str>, file_path: &str) -> String {
    let prefix = peer
        .and_then(|p| p.split_once(':').map(|(s, _)| s))
        .unwrap_or("");
    match prefix {
        "telegram" => format!("调用 tg_send_photo(file_path=\"{file_path}\") 把图发给对方"),
        "wechat" => format!("调用 wechat_send_image(file_path=\"{file_path}\") 把图发给对方"),
        _ => format!(
            "调用当前平台对应的发送图片工具（Telegram 是 tg_send_photo，微信是 wechat_send_image），\
             传 file_path=\"{file_path}\"，把图发给对方"
        ),
    }
}

// ── album_browse ─────────────────────────────────────────────────────────────

struct AlbumBrowseTool;

impl AlbumBrowseTool {
    fn execute_inner(&self, args: &serde_json::Value) -> ToolResult {
        let Some(dir) = album_dir() else {
            return ToolResult::err("相册目录不存在。请设置 AGENT_ALBUM_DIR 指向存放照片的目录。");
        };
        browse_in(&dir, args)
    }
}

/// `album_browse` 的主体（目录显式传入，测试不依赖进程环境变量）。
fn browse_in(dir: &Path, args: &serde_json::Value) -> ToolResult {
    {
        let files = album_files(dir);
        if files.is_empty() {
            return ToolResult::err(&format!("相册里没有可用照片：{:?}", dir));
        }
        let captions = load_captions(&dir);

        let want = args
            .get("count")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .clamp(1, 12) as usize;
        // level：sfw（默认，能随手发的）/ private（私房）/ any。
        let level = args
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("sfw")
            .to_ascii_lowercase();
        let keyword = args
            .get("keyword")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let mut pool: Vec<usize> = Vec::new();
        for (idx, path) in files.iter().enumerate() {
            let name = file_name(path);
            let level_ok = match level.as_str() {
                "any" => true,
                "private" => true, // private 请求也允许给 sfw 的（不够露就是不够，让模型自己判断）
                _ => level_of(&captions, &name) == "sfw",
            };
            if !level_ok {
                continue;
            }
            if let Some(kw) = keyword.as_ref() {
                let hay = match captions.get(&name) {
                    Some(c) => format!("{} {}", c.text, c.tags.join(" ")).to_lowercase(),
                    None => String::new(),
                };
                if !hay.contains(kw.as_str()) {
                    continue;
                }
            }
            pool.push(idx);
        }
        if pool.is_empty() {
            return ToolResult::ok(&format!(
                "相册共 {} 张，但没有符合筛选条件的（level={}，keyword={:?}）。\
                 可以放宽条件再 album_browse 一次。",
                files.len(),
                level,
                keyword
            ));
        }

        let total = pool.len();
        let picked: Vec<usize> = shuffled(pool).into_iter().take(want).collect();
        let mut lines = vec![format!(
            "相册候选（符合条件 {total} 张，本次给 {} 张）：",
            picked.len()
        )];
        for idx in &picked {
            let name = file_name(&files[*idx]);
            match captions.get(&name) {
                Some(c) => {
                    let tags = if c.tags.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", c.tags.join("/"))
                    };
                    lines.push(format!(
                        "[{idx}] {}{tags} ｜{}",
                        c.text,
                        if c.level == "private" { "private" } else { "sfw" }
                    ));
                }
                None => lines.push(format!("[{idx}] （这张还没有描述）")),
            }
        }
        lines.push(
            "挑好后调用 send_photo(index=N) 把那张发出去；都不合适就再 album_browse 换一批，\
             或者干脆不发、用话说过去。"
                .into(),
        );
        ToolResult::ok(&lines.join("\n"))
    }
}

impl ToolExecutor for AlbumBrowseTool {
    fn def(&self) -> &ToolDef {
        static DEF: LazyLock<ToolDef> = LazyLock::new(|| ToolDef {
            name: TOOL_ALBUM_BROWSE.into(),
            description: "翻自己的相册：返回几张候选照片的序号 + 一句描述 + 标签（sfw/private），\
                不会真发出去。**只在对方明确要旧照片时用**（提到相册/以前/上次/之前那张/拍过的）。\
                对方只是想看你的照片、要自拍、让你换装时，不要翻相册——直接 comfyui_generate_image 现画一张。\
                翻到后看清楚手里有哪些、哪张合适，再决定发哪张（或者不发）。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "count": {
                        "type": "integer",
                        "description": "一次看几张，默认 5，最多 12"
                    },
                    "level": {
                        "type": "string",
                        "enum": ["sfw", "private", "any"],
                        "description": "sfw=衣着完整、能随手发的（默认）；private=睡衣/裸露较多/私房；any=都看"
                    },
                    "keyword": {
                        "type": "string",
                        "description": "按描述/标签过滤，比如「睡衣」「窗边」「全身」"
                    }
                }
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.execute_inner(args)
    }
}

// ── album_view / album_save / send_generated ────────────────────────────────

/// `album_view`：把相册里那张图**作为视觉输入**回灌给模型自己看（不下发给用户）。
struct AlbumViewTool;

fn view_from(dir: &Path, args: &serde_json::Value) -> ToolResult {
    let files = album_files(dir);
    if files.is_empty() {
        return ToolResult::err("相册里没有可用照片。");
    }
    let Some(raw) = args.get("index").and_then(|v| v.as_u64()) else {
        return ToolResult::err("要看哪张？传 index（album_browse 给的序号）。");
    };
    let idx = (raw as usize) % files.len();
    let path = &files[idx];
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return ToolResult::err(&format!("读取照片失败：{}", e)),
    };
    let caption = load_captions(dir)
        .get(&file_name(path))
        .map(|c| c.text.clone())
        .unwrap_or_else(|| "（这张还没有描述）".into());
    ToolResult::ok_with_metadata(
        &format!(
            "这是你相册第 {}/{} 张（只有你自己看得到，不会发给对方）。索引里记的是：{caption}。\
             现在按你亲眼看到的为准，留意脸、手、身体比例、衣服和背景有没有崩坏或诡异的地方。",
            idx + 1,
            files.len()
        ),
        serde_json::json!({
            "self_view_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "mime_type": mime_for(path),
            "index": idx,
        }),
    )
}

impl ToolExecutor for AlbumViewTool {
    fn def(&self) -> &ToolDef {
        static DEF: LazyLock<ToolDef> = LazyLock::new(|| ToolDef {
            name: TOOL_ALBUM_VIEW.into(),
            description: "打开自己相册里的一张，亲眼看看画面（只有你自己能看到，不会发给对方）。\
                 想确认某张到底什么样、或发出去之前再核对一次时用；描述索引只是文字，眼睛看到的才算数。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "index": {"type": "integer", "description": "album_browse 返回的序号（0 起）"}
                },
                "required": ["index"]
            }),
        });
        &DEF
    }
    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        album_dir()
            .map(|dir| view_from(&dir, args))
            .unwrap_or_else(|| ToolResult::err("相册目录不存在。"))
    }
}

/// `album_save`：把刚画好、还在暂存区的图收进自己的相册，并补上描述。
struct AlbumSaveTool;

fn save_from(dir: &Path, staging: &Path, args: &serde_json::Value) -> ToolResult {
    let Some(job_id) = safe_job_id(args) else {
        return ToolResult::err("需要合法的 job_id（生图任务号）。");
    };
    let src = match staged_file(staging, &job_id) {
        Some(p) => p,
        None => return ToolResult::err(&format!("暂存区没有任务 {job_id} 的图，可能已经收进相册或被清理了。")),
    };
    let bytes = match std::fs::read(&src) {
        Ok(b) => b,
        Err(e) => return ToolResult::err(&format!("读取暂存图失败：{}", e)),
    };
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let name = format!("yueyue_gen_{job_id}.{ext}");
    let dest = dir.join(&name);
    if let Err(e) = std::fs::write(&dest, &bytes) {
        return ToolResult::err(&format!("存入相册失败：{}", e));
    }
    let meta = std::fs::read_to_string(staging.join(format!("{job_id}.json")))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let fallback = meta
        .as_ref()
        .and_then(|m| m.get("prompt"))
        .and_then(|v| v.as_str())
        .unwrap_or("刚画的一张");
    let caption = args
        .get("caption")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string();
    let tags: Vec<String> = args
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec!["新画的".into(), "自拍".into()]);
    let level = if args
        .get("level")
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("private"))
        .unwrap_or(false)
    {
        "private"
    } else {
        "sfw"
    };
    let stat = dest.metadata().ok();
    if let Err(e) = write_caption(
        dir,
        &name,
        &caption,
        &tags,
        level,
        stat.as_ref().map(|m| m.len()).unwrap_or(bytes.len() as u64),
        stat.and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
    ) {
        return ToolResult::err(&format!("图片存好了，但描述写入失败：{}", e));
    }
    let idx = album_files(dir)
        .iter()
        .position(|p| p == &dest)
        .unwrap_or(0);
    log::info!("[album-plugin] album_save -> {} ({} KB, 第 {} 张)", name, bytes.len() / 1024, idx);
    ToolResult::ok(&format!(
        "已收进你自己的相册（{name}），并记下：「{caption}」[{level}]。\
         相册索引 idx={idx}（从 0 开始，别加一）。\
         要发刚画的这张，直接用 send_generated，别用 send_photo 绕；\
         以后想从相册里翻旧图，再先 album_browse 拿准确序号。"
    ))
}

impl ToolExecutor for AlbumSaveTool {
    fn def(&self) -> &ToolDef {
        static DEF: LazyLock<ToolDef> = LazyLock::new(|| ToolDef {
            name: TOOL_ALBUM_SAVE.into(),
            description: "把刚生成、还在暂存区的那张图收进自己的相册（长期留着），并写下你自己看过之后的一句描述。\
                 只有你确认这张没崩、值得留下时才调用；不满意就别存，可以重画。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "description": "生图任务号（generate_image 返回 / 自检消息里带的）"},
                    "caption": {"type": "string", "description": "你亲眼看过之后写的一句中文描述，留空则用生成提示词"},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "几个短标签，可选"},
                    "level": {"type": "string", "enum": ["sfw", "private"], "description": "这张的尺度，默认 sfw"}
                },
                "required": ["job_id"]
            }),
        });
        &DEF
    }
    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        album_dir()
            .map(|dir| save_from(&dir, &staging_dir(), args))
            .unwrap_or_else(|| ToolResult::err("相册目录不存在。"))
    }
}

/// `send_generated`：把暂存图发给对方，但**不收进相册**（一次性）。
struct SendGeneratedTool;

fn send_generated_in(staging: &Path, args: &serde_json::Value, peer: Option<&str>) -> ToolResult {
    let Some(job_id) = safe_job_id(args) else {
        return ToolResult::err("需要合法的 job_id（生图任务号）。");
    };
    let src = match staged_file(staging, &job_id) {
        Some(p) => p,
        None => return ToolResult::err(&format!(
            "暂存区没有任务 {job_id} 的图。不要猜任务号、也不要拿旧任务号发图；\
             先重新调用 comfyui_generate_image，等生图完成消息里给出新的 job_id 再发。"
        )),
    };
    let bytes = match std::fs::read(&src) {
        Ok(b) => b,
        Err(e) => return ToolResult::err(&format!("读取暂存图失败：{}", e)),
    };
    let caption = args
        .get("caption")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    log::info!(
        "[album-plugin] send_generated -> 任务 {} ({} KB，不入相册，peer={:?})",
        job_id,
        bytes.len() / 1024,
        peer
    );
    if is_android_peer(peer) {
        return ToolResult::ok_with_metadata(
            &format!(
                "已把刚画的那张发出去（任务 {job_id}），**没有**收进你的相册。\
                 顺着这张图接一句自然的话，不要说「图片已发送」、不要提任务号。"
            ),
            serde_json::json!({
                "image_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
                "mime_type": mime_for(&src),
                "caption": caption,
                "file": file_name(&src),
                "job_id": job_id,
                "saved_to_album": false,
            }),
        );
    }

    // 非手机端：没有 assistant.image 下行通道，只回本地路径，让模型用平台工具发。
    let file_path = absolute_path(&src);
    ToolResult::ok_with_metadata(
        &format!(
            "这张图还在暂存区（任务 {job_id}），没有收进相册，也还没有发出去。\
             想让对方看到，就{}。\
             发完顺着这张图接一句自然的话，不要提任务号。",
            platform_send_hint(peer, &file_path)
        ),
        serde_json::json!({
            "file_path": file_path,
            "mime_type": mime_for(&src),
            "caption": caption,
            "file": file_name(&src),
            "job_id": job_id,
            "saved_to_album": false,
            "sent": false,
        }),
    )
}

impl ToolExecutor for SendGeneratedTool {
    fn def(&self) -> &ToolDef {
        static DEF: LazyLock<ToolDef> = LazyLock::new(|| ToolDef {
            name: TOOL_SEND_GENERATED.into(),
            description: "把刚生成、你已亲眼检查过的那张图发给对方，一次性，不收进相册。\
                 只有确认画面正常、且不想留档时才用；想长期留下先用 album_save。\
                 手机端会直接送到对方；其它平台只返回本地 file_path，\
                 还需要你调用当前平台的发送图片工具（tg_send_photo / wechat_send_image）真正发出去。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "description": "生图任务号"},
                    "caption": {"type": "string", "description": "随图一句话，可选"}
                },
                "required": ["job_id"]
            }),
        });
        &DEF
    }
    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.execute_with_ctx(args, &ToolContext::default())
    }

    fn execute_with_ctx(&self, args: &serde_json::Value, ctx: &ToolContext) -> ToolResult {
        send_generated_in(&staging_dir(), args, ctx.peer())
    }
}

// ── send_photo ───────────────────────────────────────────────────────────────

struct SendPhotoTool;

impl SendPhotoTool {
    fn execute_inner(&self, args: &serde_json::Value, peer: Option<&str>) -> ToolResult {
        let Some(dir) = album_dir() else {
            return ToolResult::err(
                "相册目录不存在。请设置 AGENT_ALBUM_DIR 指向存放照片的目录。",
            );
        };
        send_from(&dir, args, peer)
    }
}

/// `send_photo` 的主体（目录显式传入）。
fn send_from(dir: &Path, args: &serde_json::Value, peer: Option<&str>) -> ToolResult {
    {
        let files = album_files(dir);
        if files.is_empty() {
            return ToolResult::err(&format!("相册里没有可用照片：{:?}", dir));
        }
        let captions = load_captions(dir);

        // index 必填（v0.2）：先 album_browse 看清楚，再按序号发。
        // 老调用方式若只给了 index 之外的参数，这里明确要求先看一眼，避免「闭眼发图」。
        let Some(raw_index) = args.get("index").and_then(|v| v.as_u64()) else {
            let hint = if captions.is_empty() {
                "（相册还没有描述索引，先跑一次 plugins/album-plugin/tools/build_album_index.py）"
            } else {
                ""
            };
            return ToolResult::err(&format!(
                "先调 album_browse 看一下手里有哪些照片，再用 index 指定要发哪一张{hint}。\
                 不要闭着眼随机发——你得知道发出去的是什么。"
            ));
        };
        let idx = (raw_index as usize) % files.len();
        let path = &files[idx];
        let name = file_name(path);
        let caption = captions.get(&name).cloned().unwrap_or_default();
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => return ToolResult::err(&format!("读取照片失败：{}", e)),
        };
        let caption_arg = args
            .get("caption")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        log::info!(
            "[album-plugin] send_photo -> {} ({} KB, {}/{} 张, {}, {}, peer={:?})",
            name,
            bytes.len() / 1024,
            idx + 1,
            files.len(),
            caption.level,
            caption.text,
            peer
        );

        let what = if caption.text.is_empty() {
            "（这张还没有描述，你也说不清细节，别硬编）".to_string()
        } else {
            let tags = if caption.tags.is_empty() {
                String::new()
            } else {
                format!("（标签：{}）", caption.tags.join("/"))
            };
            format!("{} {tags}", caption.text)
        };

        if is_android_peer(peer) {
            return ToolResult::ok_with_metadata(
                &format!(
                    "已发出（第 {}/{} 张）。这张画面上是：{what}。\
                     你现在知道自己刚发出去的是什么了，顺着它接一句自然的话；\
                     不要复述这段描述、不要提序号/文件名、也不要说「图片已发送」这种系统口吻。",
                    idx + 1,
                    files.len(),
                ),
                serde_json::json!({
                    "image_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
                    "mime_type": mime_for(path),
                    "caption": caption_arg,
                    "file": name,
                    "index": idx,
                    "level": caption.level,
                    "description": caption.text,
                }),
            );
        }

        // 非手机端：没有 assistant.image 下行通道，只回本地路径，让模型用平台工具发。
        let file_path = absolute_path(path);
        ToolResult::ok_with_metadata(
            &format!(
                "这张还没有发出去（第 {}/{} 张）。这张画面上是：{what}。\
                 想让对方看到，就{}；发完再顺着它接一句自然的话。\
                 不要复述这段描述、不要提序号/文件名、也不要用系统口吻汇报。",
                idx + 1,
                files.len(),
                platform_send_hint(peer, &file_path)
            ),
            serde_json::json!({
                "file_path": file_path,
                "mime_type": mime_for(path),
                "caption": caption_arg,
                "file": name,
                "index": idx,
                "level": caption.level,
                "description": caption.text,
                "sent": false,
            }),
        )
    }
}

impl ToolExecutor for SendPhotoTool {
    fn def(&self) -> &ToolDef {
        static DEF: LazyLock<ToolDef> = LazyLock::new(|| ToolDef {
            name: TOOL_SEND_PHOTO.into(),
            description: "从自己的相册里发出一张**已经看过的旧照片**给对方。\
                必须先用 album_browse 拿到序号，再用 index 指定那一张；没有 index 会被拒绝。\
                只用于对方明确要「以前/相册里」的照片；对方只是要看你的照片、自拍或让你换装时，\
                不要用这个，去 comfyui_generate_image 现画一张。\
                发之前想清楚这张合不合适（sfw / private）。\
                手机端会直接送到对方；其它平台只返回本地 file_path，\
                还需要你调用当前平台的发送图片工具（tg_send_photo / wechat_send_image）真正发出去。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "index": {
                        "type": "integer",
                        "description": "album_browse 返回的序号（从 0 开始），必填"
                    },
                    "caption": {
                        "type": "string",
                        "description": "随图一起发的一句话（可选，口语化，比如「刚拍的」「今天有点困」）"
                    }
                },
                "required": ["index"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        self.execute_with_ctx(args, &ToolContext::default())
    }

    fn execute_with_ctx(&self, args: &serde_json::Value, ctx: &ToolContext) -> ToolResult {
        self.execute_inner(args, ctx.peer())
    }
}

// ── Plugin ───────────────────────────────────────────────────────────────────

struct AlbumPlugin {
    info: PluginInfo,
}

impl AlbumPlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: "album-plugin".into(),
                version: "0.3.0".into(),
                description: "相册插件 — 她的独立相册：翻清单 / 看原图 / 收新图 / 发旧照 / 直接发暂存图"
                    .into(),
                author: "BN_agent".into(),
                min_host_version: "0.1.0".into(),
            },
        }
    }
}

impl Plugin for AlbumPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(ref reg) = ctx.tool_registry {
            let mut reg = reg.lock();
            reg.register(std::sync::Arc::new(AlbumBrowseTool));
            reg.register(std::sync::Arc::new(AlbumViewTool));
            reg.register(std::sync::Arc::new(AlbumSaveTool));
            reg.register(std::sync::Arc::new(SendGeneratedTool));
            reg.register(std::sync::Arc::new(SendPhotoTool));
        }
        match album_dir() {
            Some(dir) => {
                let count = album_files(&dir).len();
                let captions = load_captions(&dir);
                ctx.logger.info(&format!(
                    "registered 5 tools: {} / {} / {} / {} / {}（相册 {:?}，{} 张，其中 {} 张有描述，暂存区 {:?}）",
                    TOOL_ALBUM_BROWSE,
                    TOOL_ALBUM_VIEW,
                    TOOL_ALBUM_SAVE,
                    TOOL_SEND_GENERATED,
                    TOOL_SEND_PHOTO,
                    dir,
                    count,
                    captions.len(),
                    staging_dir(),
                ));
            }
            None => ctx.logger.warn(&format!(
                "registered 5 tools，但没找到相册目录（设置 AGENT_ALBUM_DIR）"
            )),
        }
        Ok(())
    }

    fn stop(&mut self) {}
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(AlbumPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_detection() {
        assert_eq!(mime_for(Path::new("a.PNG")), "image/png");
        assert_eq!(mime_for(Path::new("a.jpeg")), "image/jpeg");
        assert_eq!(mime_for(Path::new("a.webp")), "image/webp");
    }

    #[test]
    fn pick_index_is_in_range() {
        for _ in 0..50 {
            assert!(pick_index(3) < 3);
        }
        assert_eq!(pick_index(0), 0);
        assert_eq!(pick_index(1), 0);
    }

    #[test]
    fn shuffled_keeps_all_items() {
        let out = shuffled((0..10).collect());
        assert_eq!(out.len(), 10);
        let mut sorted = out.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn send_photo_requires_index() {
        // 没有 index 时不该偷偷发图，而是让模型先 browse。
        let dir = tempdir_with_album();
        let result = send_from(
            dir.path(),
            &serde_json::json!({"caption": "hi"}),
            Some("android:yueyue"),
        );
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("album_browse"));
    }

    #[test]
    fn browse_lists_captions_and_respects_level() {
        let dir = tempdir_with_album();
        let result = browse_in(dir.path(), &serde_json::json!({"count": 5}));
        assert!(result.success, "{:?}", result.error);
        let text = result.content;
        assert!(text.contains("穿着睡衣坐在床边"), "{text}");
        assert!(!text.contains("没穿"), "sfw 过滤失效：{text}");
        assert!(text.contains("send_photo(index=N)"), "{text}");
    }

    #[test]
    fn send_photo_reports_what_it_sent_to_android() {
        let dir = tempdir_with_album();
        // 第 1 张是 sfw 那张（文件名排序后 a_* 在前）。
        let result = send_from(
            dir.path(),
            &serde_json::json!({"index": 0}),
            Some("android:yueyue"),
        );
        assert!(result.success, "{:?}", result.error);
        assert!(result.content.contains("穿着睡衣坐在床边"), "{}", result.content);
        assert!(result.content.contains("已发出"), "{}", result.content);
        let meta = result.metadata.expect("metadata");
        assert!(meta.get("image_base64").is_some());
        assert_eq!(meta.get("level").and_then(|v| v.as_str()), Some("sfw"));
    }

    #[test]
    fn send_photo_non_android_returns_file_path_without_claiming_sent() {
        let dir = tempdir_with_album();
        let result = send_from(
            dir.path(),
            &serde_json::json!({"index": 0}),
            Some("telegram:42"),
        );
        assert!(result.success, "{:?}", result.error);
        let meta = result.metadata.expect("metadata");
        // 手机端之外的平台：把本地路径交回给模型，让它调平台发图工具。
        let file_path = meta
            .get("file_path")
            .and_then(|v| v.as_str())
            .expect("file_path");
        assert_eq!(
            Path::new(file_path),
            std::fs::canonicalize(dir.path().join("a_00001_.png")).unwrap()
        );
        assert!(meta.get(concat!("image", "_base64")).is_none());
        // 不能假装已经发到对方。
        assert!(!result.content.contains("已发给你"), "{}", result.content);
        assert!(!result.content.contains("已把"), "{}", result.content);
        assert!(!result.content.contains("已发出"), "{}", result.content);
        assert!(result.content.contains("tg_send_photo"), "{}", result.content);
        assert!(result.content.contains(file_path), "{}", result.content);
    }

    #[test]
    fn send_photo_wechat_points_at_wechat_tool() {
        let dir = tempdir_with_album();
        let result = send_from(
            dir.path(),
            &serde_json::json!({"index": 0}),
            Some("wechat:7"),
        );
        assert!(result.success, "{:?}", result.error);
        assert!(result.content.contains("wechat_send_image"), "{}", result.content);
        assert!(!result.content.contains("已把"), "{}", result.content);
    }

    #[test]
    fn view_is_private_to_the_agent() {
        let dir = tempdir_with_album();
        let result = view_from(dir.path(), &serde_json::json!({"index": 0}));
        assert!(result.success, "{:?}", result.error);
        let meta = result.metadata.unwrap();
        assert!(meta.get("self_view_base64").is_some());
        // 关键：不能误走「下发给用户」的通道。
        assert!(meta.get("image_base64").is_none());
        assert!(result.content.contains("不会发给对方"));
    }

    #[test]
    fn save_adds_caption_and_send_generated_never_saves() {
        let album = tempdir_with_album();
        let staging = TempDir::new();
        std::fs::write(staging.path().join("jobA.png"), b"fake-png").unwrap();
        std::fs::write(
            staging.path().join("jobA.json"),
            serde_json::json!({"prompt": "窗边自拍"}).to_string(),
        )
        .unwrap();

        let saved = save_from(
            album.path(),
            staging.path(),
            &serde_json::json!({"job_id": "jobA", "caption": "她刚画的一张"}),
        );
        assert!(saved.success, "{:?}", saved.error);
        assert!(album.path().join("yueyue_gen_jobA.png").exists());
        let captions = load_captions(album.path());
        assert_eq!(
            captions["yueyue_gen_jobA.png"].text,
            "她刚画的一张"
        );
        assert!(saved.content.contains("idx=2"), "{}", saved.content);
        assert!(
            saved.content.contains("直接用 send_generated"),
            "{}",
            saved.content
        );

        let sent = send_generated_in(
            staging.path(),
            &serde_json::json!({"job_id": "jobA"}),
            Some("android:yueyue"),
        );
        assert!(sent.success, "{:?}", sent.error);
        assert!(sent.content.contains("已把"), "{}", sent.content);
        assert_eq!(sent.metadata.unwrap()["saved_to_album"], false);
    }

    #[test]
    fn send_generated_non_android_returns_staged_file_path() {
        let staging = TempDir::new();
        std::fs::write(staging.path().join("jobB.png"), b"fake-png").unwrap();

        let sent = send_generated_in(
            staging.path(),
            &serde_json::json!({"job_id": "jobB", "caption": "刚画的"}),
            Some("telegram:42"),
        );
        assert!(sent.success, "{:?}", sent.error);
        let meta = sent.metadata.expect("metadata");
        let file_path = meta
            .get("file_path")
            .and_then(|v| v.as_str())
            .expect("file_path");
        assert_eq!(
            Path::new(file_path),
            std::fs::canonicalize(staging.path().join("jobB.png")).unwrap()
        );
        assert!(meta.get(concat!("image", "_base64")).is_none());
        assert_eq!(meta.get("saved_to_album").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(meta.get("sent").and_then(|v| v.as_bool()), Some(false));

        assert!(!sent.content.contains("已发给你"), "{}", sent.content);
        assert!(!sent.content.contains("已把"), "{}", sent.content);
        assert!(sent.content.contains("tg_send_photo"), "{}", sent.content);
        assert!(sent.content.contains(file_path), "{}", sent.content);
    }

    #[test]
    fn job_id_rejects_path_traversal() {
        assert!(safe_job_id(&serde_json::json!({"job_id": "../secrets"})).is_none());
        assert!(safe_job_id(&serde_json::json!({"job_id": ""})).is_none());
        assert_eq!(
            safe_job_id(&serde_json::json!({"job_id": "job_123-a"})),
            Some("job_123-a".to_string())
        );
    }

    /// 建一个临时相册：两张图 + 一份 index.json。
    fn tempdir_with_album() -> TempDir {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("a_00001_.png"), b"png").unwrap();
        std::fs::write(dir.path().join("b_00002_.png"), b"png").unwrap();
        let index = serde_json::json!({
            "items": {
                "a_00001_.png": {"caption": "穿着睡衣坐在床边自拍，半身", "tags": ["睡衣"], "level": "sfw"},
                "b_00002_.png": {"caption": "没穿衣服躺在床上", "tags": ["私房"], "level": "private"}
            }
        });
        std::fs::write(
            dir.path().join(INDEX_FILE),
            serde_json::to_string(&index).unwrap(),
        )
        .unwrap();
        dir
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "album-plugin-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
