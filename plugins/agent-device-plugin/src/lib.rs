//! agent-device-plugin — 给 Agent 用的「一台 Android 设备」。
//!
//! ## 定位
//!
//! 这是「Agent 能控制设备」的最小可用版本：一台常驻的 Android 模拟器（AVD）通过
//! `adb` 暴露成一组工具，Agent 可以截屏看画面、点击、滑动、输字、按返回、开 App。
//! 后续接真实设备/多设备时，只要让 adb 指向另一台设备即可（`AGENT_DEVICE_SERIAL`）。
//!
//! ## 工具
//!
//! | 工具 | 作用 |
//! |---|---|
//! | `device_status` | 设备是否在线、屏幕分辨率、当前前台 App |
//! | `device_screenshot` | 截屏（画面回灌给 Agent 自己看，不替它发给用户） |
//! | `device_ui` | 当前界面的文字/可点元素清单（带物理像素中心坐标） |
//! | `device_tap` | 点按坐标 |
//! | `device_swipe` | 滑动 |
//! | `device_input_text` | 输入文本（走 adb input text，不支持中文） |
//! | `device_key` | 系统键：back / home / enter / recents … |
//! | `device_open_app` | 按包名或关键词启动 App |
//! | `device_list_apps` | 列出已安装的第三方 App |
//! | `device_shell` | 兜底 shell（Agent 自己的 VM，允许直接执行） |
//!
//! ## 配置
//!
//! - `AGENT_DEVICE_ADB`：adb 可执行文件路径（默认从 `LOCALAPPDATA`/`ANDROID_HOME` 推）；
//! - `AGENT_DEVICE_SERIAL`：目标设备序列号（默认取 `adb devices` 第一台在线设备）。

use base64::Engine as _;
use plugin_interface::*;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 默认 adb 命令超时（截屏较慢，给 20s）。
const ADB_TIMEOUT: Duration = Duration::from_secs(20);

// ── adb 调用 ────────────────────────────────────────────────────────────────

fn adb_path() -> String {
    if let Ok(p) = std::env::var("AGENT_DEVICE_ADB") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    let candidates: Vec<PathBuf> = [
        std::env::var("LOCALAPPDATA").ok(),
        std::env::var("ANDROID_HOME").ok(),
        std::env::var("ANDROID_SDK_ROOT").ok(),
    ]
    .into_iter()
    .flatten()
    .flat_map(|base| {
        [
            PathBuf::from(&base).join("Android/Sdk/platform-tools/adb.exe"),
            PathBuf::from(&base).join("Android/Sdk/platform-tools/adb"),
            PathBuf::from(&base).join("platform-tools/adb.exe"),
            PathBuf::from(&base).join("platform-tools/adb"),
        ]
    })
    .collect();
    for path in candidates {
        if path.is_file() {
            return path.to_string_lossy().into_owned();
        }
    }
    "adb".to_string()
}

/// 目标设备序列号：env 优先；否则**优先模拟器**（`emulator-*`），再退回第一台在线设备。
///
/// 为什么优先模拟器：`adb devices` 里常常还挂着开发者本人的真机（无线调试），
/// 若按顺序取第一台，Agent 就会去点用户的手机——这不是我们想要的「Agent 自己的设备」。
fn device_serial() -> Option<String> {
    if let Ok(s) = std::env::var("AGENT_DEVICE_SERIAL") {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    let out = Command::new(adb_path()).arg("devices").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let online: Vec<String> = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next()?;
            (state == "device").then(|| serial.to_string())
        })
        .collect();
    online
        .iter()
        .find(|s| s.starts_with("emulator-"))
        .cloned()
        .or_else(|| online.first().cloned())
}

struct AdbOutput {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn run_adb(args: &[&str]) -> Result<AdbOutput, String> {
    let Some(serial) = device_serial() else {
        return Err(
            "没有在线的 Android 设备。请先启动模拟器（或接上真机并在开发者选项里打开 USB 调试），\
             再用 adb devices 确认。"
                .to_string(),
        );
    };
    let mut cmd = Command::new(adb_path());
    cmd.arg("-s").arg(&serial);
    cmd.args(args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("启动 adb 失败：{}", e))?;
    // 简单轮询等待，避免没有 wait_timeout 依赖。
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > ADB_TIMEOUT {
                    let _ = child.kill();
                    return Err(format!("adb 超时（>{:?}）：{:?}", ADB_TIMEOUT, args));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(format!("等待 adb 失败：{}", e)),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("读取 adb 输出失败：{}", e))?;
    Ok(AdbOutput {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

fn require_ok(args: &[&str]) -> Result<String, String> {
    let out = run_adb(args)?;
    if out.ok {
        Ok(out.stdout)
    } else {
        Err(format!(
            "adb {:?} 失败：{}",
            args,
            out.stderr.trim().if_empty("(无 stderr)")
        ))
    }
}

trait IfEmpty {
    fn if_empty(&self, fallback: &str) -> String;
}

impl IfEmpty for str {
    fn if_empty(&self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_string()
        } else {
            self.to_string()
        }
    }
}

// ── 工具公共 ────────────────────────────────────────────────────────────────

fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str()).map(str::trim)
}

fn arg_i64(args: &serde_json::Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
}

fn need_i64(args: &serde_json::Value, key: &str) -> Result<i64, String> {
    arg_i64(args, key).ok_or_else(|| format!("缺少参数：{}", key))
}

// ── device_status ───────────────────────────────────────────────────────────

struct DeviceStatusTool;

impl ToolExecutor for DeviceStatusTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_status".into(),
            description: "查看 Agent 那台 Android 设备的当前状态：是否在线、屏幕分辨率、\
                当前前台 App。操作设备前建议先调一次。"
                .into(),
            internal: false,
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        });
        &DEF
    }

    fn execute(&self, _args: &serde_json::Value) -> ToolResult {
        let size = require_ok(&["shell", "wm", "size"]).unwrap_or_default();
        let model = require_ok(&["shell", "getprop", "ro.product.model"]).unwrap_or_default();
        let focus = require_ok(&["shell", "dumpsys", "window"]).unwrap_or_default();
        let current = focus
            .lines()
            .find(|l| l.contains("mCurrentFocus") || l.contains("mFocusedApp"))
            .map(|l| l.trim().to_string())
            .unwrap_or_else(|| "(未知)".to_string());
        let serial = device_serial().unwrap_or_else(|| "(无设备)".to_string());
        ToolResult::ok(&format!(
            "设备序列号：{}\n型号：{}\n屏幕：{}\n前台：{}\n\n\
             （坐标要用物理分辨率，不是截图尺寸；截图是缩放过的。）",
            serial,
            model.trim().if_empty("(未知)"),
            size.trim().if_empty("(未知)"),
            current
        ))
    }
}

// ── device_screenshot ───────────────────────────────────────────────────────

struct DeviceScreenshotTool;

impl ToolExecutor for DeviceScreenshotTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_screenshot".into(),
            description: "截取 Agent 那台 Android 设备的屏幕，把画面直接给你自己看\
                （只有你能看到，不会发给对方）。调用后你就能「看到」设备画面；\
                坐标换算也以截图为准。想把画面给用户看，要另外调用当前平台的发送图片工具。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "caption": {
                        "type": "string",
                        "description": "随图说明一句（可选，例如「我现在在设置页」）"
                    },
                    "with_ui": {
                        "type": "boolean",
                        "description": "是否同时返回界面元素清单，默认 true（模型看不了图时靠它定位）"
                    }
                }
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        // exec-out 直接拿二进制（不能经过 String，Windows 的换行转换会毁掉 PNG）。
        let png = match run_adb_raw(&["exec-out", "screencap", "-p"]) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => return ToolResult::err("截屏返回空数据（设备可能锁屏或未授权调试）"),
            Err(e) => return ToolResult::err(&e),
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let caption = arg_str(args, "caption").unwrap_or("").to_string();
        log::info!("[agent-device] screenshot {} KB", b64.len() / 1024);
        let with_ui = args
            .get("with_ui")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let mut content = format!(
            "已截屏（{} KB），画面只给你自己看，不会发给对方；点击坐标用物理像素。",
            b64.len() / 1024
        );
        if with_ui {
            match ui_digest(40) {
                Ok(list) => {
                    content.push_str("\n\n当前界面元素（物理像素，可直接给 device_tap）：\n");
                    content.push_str(&list);
                }
                Err(e) => content.push_str(&format!("\n\n（没取到界面元素清单：{e}）")),
            }
        }
        ToolResult::ok_with_metadata(&content, screenshot_metadata(&b64, &caption))
    }
}

/// 截图只回灌给模型自己看（`self_view_base64`），不下发给用户。
///
/// 之前放在「可下发给用户」的图片字段里：模型看不到（只有 `self_view_base64` 会作为
/// 视觉输入回灌），pipeline 却会把它当成「她要发给用户的图」投递出去——用户莫名收到
/// 一张模拟器截图。
fn screenshot_metadata(b64: &str, caption: &str) -> serde_json::Value {
    serde_json::json!({
        "self_view_base64": b64,
        "mime_type": "image/png",
        "caption": caption,
        "serial": device_serial(),
    })
}

/// 拿 adb 的原始字节输出（截图专用）。
fn run_adb_raw(args: &[&str]) -> Result<Vec<u8>, String> {
    let Some(serial) = device_serial() else {
        return Err("没有在线的 Android 设备".to_string());
    };
    let out = Command::new(adb_path())
        .arg("-s")
        .arg(serial)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("启动 adb 失败：{}", e))?;
    Ok(out.stdout)
}

// ── UI 层级：让 Agent 知道「点哪里」 ────────────────────────────────────────

/// 抓一次 uiautomator 层级，压缩成「文本 / 可点元素 + 物理像素中心坐标」的清单。
///
/// 为什么需要它：截图只回灌给模型自己看，模型若觉得画面不够清楚、或只想快速定位，
/// 可以直接读这份元素清单；把中心坐标算好，`device_tap` 一次就能点中。
fn ui_digest(max_items: usize) -> Result<String, String> {
    const REMOTE: &str = "/sdcard/window_dump.xml";
    let dumped = run_adb(&["shell", "uiautomator", "dump", REMOTE])?;
    // 有的机型/界面退出码非 0 但仍然 dump 成功了，两种信号都认。
    let dumped_ok = dumped.ok
        || dumped.stdout.contains("dumped to")
        || dumped.stderr.contains("dumped to");
    if !dumped_ok {
        let msg = if dumped.stderr.trim().is_empty() {
            dumped.stdout.trim().to_string()
        } else {
            dumped.stderr.trim().to_string()
        };
        return Err(format!("uiautomator dump 失败：{msg}"));
    }
    let xml = run_adb(&["exec-out", "cat", REMOTE])?;
    if xml.stdout.trim().is_empty() {
        return Err("读取 UI 层级为空".to_string());
    }
    Ok(parse_ui_nodes(&xml.stdout, max_items))
}

/// 从 uiautomator 的 XML 里挑出有文字/可点的节点，拼成紧凑清单。
fn parse_ui_nodes(xml: &str, max_items: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for chunk in xml.split("<node ").skip(1) {
        let Some(end) = chunk.find('>') else { continue };
        let attrs = &chunk[..end];
        let text = unescape_xml(&attr(attrs, "text"));
        let desc = unescape_xml(&attr(attrs, "content-desc"));
        let clickable = attr(attrs, "clickable") == "true";
        let scrollable = attr(attrs, "scrollable") == "true";
        let label = if !text.trim().is_empty() {
            text.trim().to_string()
        } else {
            desc.trim().to_string()
        };
        // 空标签没有信息量；超长段落（聊天正文、文章）会挤爆清单，统一丢掉。
        if label.is_empty() || label.chars().count() > 60 {
            continue;
        }
        let (cx, cy) = bounds_center(&attr(attrs, "bounds"));
        if cx <= 0 || cy <= 0 {
            continue;
        }
        let kind = if clickable {
            "可点"
        } else if scrollable {
            "可滑"
        } else {
            "文本"
        };
        lines.push(format!("- {label}（{kind}，中心 {cx},{cy}）"));
        if lines.len() >= max_items {
            break;
        }
    }
    if lines.is_empty() {
        "（界面里没读出可点元素，可能是不支持无障碍的界面，或页面还在加载）".to_string()
    } else {
        lines.join("\n")
    }
}

/// 取 `key="value"` 的值（属性名前必须带空格，避免 `text` 误配到别的属性）。
fn attr(attrs: &str, key: &str) -> String {
    let pat = format!(" {key}=\"");
    let Some(start) = attrs.find(&pat) else {
        return String::new();
    };
    let rest = &attrs[start + pat.len()..];
    match rest.find('"') {
        Some(end) => rest[..end].to_string(),
        None => String::new(),
    }
}

/// `bounds="[x1,y1][x2,y2]"` → 中心点（物理像素）。
fn bounds_center(bounds: &str) -> (i64, i64) {
    let nums: Vec<i64> = bounds
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect();
    if nums.len() == 4 {
        (
            (nums[0] + nums[2]) / 2,
            (nums[1] + nums[3]) / 2,
        )
    } else {
        (0, 0)
    }
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

struct DeviceUiTool;

impl ToolExecutor for DeviceUiTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_ui".into(),
            description: "读出当前界面的文字与可点元素清单（自带物理像素中心坐标）。\
                比截图轻，点之前先用它确认位置最稳。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "max_items": {
                        "type": "integer",
                        "description": "最多列多少个元素，默认 40"
                    }
                }
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let max = arg_i64(args, "max_items").unwrap_or(40).clamp(5, 120) as usize;
        match ui_digest(max) {
            Ok(list) => ToolResult::ok(&format!(
                "当前界面元素（物理像素坐标，可直接给 device_tap）：\n{}",
                list
            )),
            Err(e) => ToolResult::err(&e),
        }
    }
}


// ── 交互类工具 ──────────────────────────────────────────────────────────────

struct TapTool;

impl ToolExecutor for TapTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_tap".into(),
            description: "点击设备屏幕上的一个点。坐标是物理像素（用 device_status 的屏幕分辨率换算）。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "x": {"type": "integer", "description": "横坐标（物理像素）"},
                    "y": {"type": "integer", "description": "纵坐标（物理像素）"}
                },
                "required": ["x", "y"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let (Ok(x), Ok(y)) = (need_i64(args, "x"), need_i64(args, "y")) else {
            return ToolResult::err("缺少参数：x / y");
        };
        match require_ok(&["shell", "input", "tap", &x.to_string(), &y.to_string()]) {
            Ok(_) => ToolResult::ok(&format!("已点击 ({}, {})", x, y)),
            Err(e) => ToolResult::err(&e),
        }
    }
}

struct SwipeTool;

impl ToolExecutor for SwipeTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_swipe".into(),
            description: "在设备屏幕上滑动（从起点滑到终点）。坐标是物理像素，\
                时长默认 300ms，慢一点更接近人手。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "x1": {"type": "integer", "description": "起点 x"},
                    "y1": {"type": "integer", "description": "起点 y"},
                    "x2": {"type": "integer", "description": "终点 x"},
                    "y2": {"type": "integer", "description": "终点 y"},
                    "duration_ms": {"type": "integer", "description": "滑动时长，默认 300"}
                },
                "required": ["x1", "y1", "x2", "y2"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
            need_i64(args, "x1"),
            need_i64(args, "y1"),
            need_i64(args, "x2"),
            need_i64(args, "y2"),
        ) else {
            return ToolResult::err("缺少参数：x1 / y1 / x2 / y2");
        };
        let dur = arg_i64(args, "duration_ms").unwrap_or(300).clamp(50, 5000);
        match require_ok(&[
            "shell",
            "input",
            "swipe",
            &x1.to_string(),
            &y1.to_string(),
            &x2.to_string(),
            &y2.to_string(),
            &dur.to_string(),
        ]) {
            Ok(_) => ToolResult::ok(&format!(
                "已从 ({}, {}) 滑到 ({}, {})，耗时 {}ms",
                x1, y1, x2, y2, dur
            )),
            Err(e) => ToolResult::err(&e),
        }
    }
}

struct InputTextTool;

impl ToolExecutor for InputTextTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_input_text".into(),
            description: "往设备的输入框里打字。只支持 ASCII（adb input text 的限制），\
                空格要写成 %s。中文请改用 device_shell + am broadcast 等方式。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "要输入的文本（ASCII）"}
                },
                "required": ["text"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let Some(text) = arg_str(args, "text") else {
            return ToolResult::err("缺少参数：text");
        };
        if text.is_empty() {
            return ToolResult::err("text 不能为空");
        }
        let escaped = text.replace(' ', "%s");
        match require_ok(&["shell", "input", "text", &escaped]) {
            Ok(_) => ToolResult::ok(&format!("已输入：{}", text)),
            Err(e) => ToolResult::err(&e),
        }
    }
}

struct KeyTool;

impl ToolExecutor for KeyTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_key".into(),
            description: "按设备上的系统键。支持：back / home / recents / enter / delete / \
                power / volume_up / volume_down / menu。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string", "description": "键名，见工具描述"}
                },
                "required": ["key"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let Some(key) = arg_str(args, "key") else {
            return ToolResult::err("缺少参数：key");
        };
        let code = match key.to_ascii_lowercase().as_str() {
            "back" => "KEYCODE_BACK",
            "home" => "KEYCODE_HOME",
            "recents" | "recent" => "KEYCODE_APP_SWITCH",
            "enter" => "KEYCODE_ENTER",
            "delete" | "backspace" => "KEYCODE_DEL",
            "power" => "KEYCODE_POWER",
            "volume_up" => "KEYCODE_VOLUME_UP",
            "volume_down" => "KEYCODE_VOLUME_DOWN",
            "menu" => "KEYCODE_MENU",
            other => return ToolResult::err(&format!("不支持的键：{}", other)),
        };
        match require_ok(&["shell", "input", "keyevent", code]) {
            Ok(_) => ToolResult::ok(&format!("已按键：{}", key)),
            Err(e) => ToolResult::err(&e),
        }
    }
}

struct OpenAppTool;

impl ToolExecutor for OpenAppTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_open_app".into(),
            description: "在设备上启动一个 App。package 可以是完整包名（com.android.settings），\
                也可以是关键词（settings / camera / chrome），会按已安装列表模糊匹配。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "package": {"type": "string", "description": "包名或关键词"}
                },
                "required": ["package"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let Some(query) = arg_str(args, "package") else {
            return ToolResult::err("缺少参数：package");
        };
        if query.is_empty() {
            return ToolResult::err("package 不能为空");
        }
        // 先看别名表（「设置」「chrome」这种），再在**全部**包里精确/模糊匹配。
        // 只查第三方列表会打不开系统 App（第一版就踩了这个坑：com.android.settings 报「没找到」）。
        let all = list_all_packages().unwrap_or_default();
        let lowered = query.to_ascii_lowercase();
        let alias_hit = PACKAGE_ALIASES
            .iter()
            .find(|(keys, _)| {
                keys.iter().any(|k| {
                    let k = k.to_ascii_lowercase();
                    lowered == k || lowered.contains(&k)
                })
            })
            .map(|(_, pkg)| pkg.to_string())
            .filter(|pkg| all.iter().any(|p| p == pkg));
        let target = if all.iter().any(|p| p == query) {
            Some(query.to_string())
        } else if let Some(pkg) = alias_hit {
            Some(pkg)
        } else {
            all.iter()
                .find(|p| p.to_ascii_lowercase().contains(&lowered))
                .cloned()
        };
        let Some(target) = target else {
            return ToolResult::err(&format!(
                "没找到匹配「{query}」的 App：这台设备上没装。\
                 不要再反复调 device_status / device_list_apps 去查——\
                 直接把「设备上没装这个应用」告诉用户。\
                 确实需要自己查包名时用 device_shell 工具（command 参数），\
                 但不要把 shell 命令或包名当成聊天内容发给用户。"
            ));
        };
        // monkey 启动：不需要知道 Activity 名，最省事。
        match require_ok(&[
            "shell",
            "monkey",
            "-p",
            &target,
            "-c",
            "android.intent.category.LAUNCHER",
            "1",
        ]) {
            Ok(_) => ToolResult::ok(&format!("已启动 {}", target)),
            Err(e) => ToolResult::err(&e),
        }
    }
}

struct ListAppsTool;

impl ToolExecutor for ListAppsTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_list_apps".into(),
            description: "列出设备上已安装的第三方 App 包名（用于 device_open_app）。\
                用户要找的 App 不在列表里时，直接告诉用户设备上没装，不要重复调用本工具或 device_status 空转。"
                .into(),
            internal: false,
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        });
        &DEF
    }

    fn execute(&self, _args: &serde_json::Value) -> ToolResult {
        match list_packages() {
            Ok(list) if !list.is_empty() => {
                let show: Vec<&String> = list.iter().take(60).collect();
                ToolResult::ok(&format!(
                    "已安装 {} 个 App：\n{}\n（用户要找的 App 不在上面，就直接说设备上没装；\
                     不要再反复查设备状态/应用列表。）",
                    list.len(),
                    show.iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                ))
            }
            Ok(_) => ToolResult::ok("(没有可列出的第三方 App)"),
            Err(e) => ToolResult::err(&e),
        }
    }
}

fn list_packages() -> Result<Vec<String>, String> {
    // `-3` 只列第三方：给 device_list_apps 用（系统包一百多个，列出来没用）。
    // 但 device_open_app 要能打开「设置 / 相册 / 时钟」这类系统 App，所以另有 list_all_packages。
    let out = require_ok(&["shell", "pm", "list", "packages", "-3"])?;
    Ok(parse_packages(&out))
}

fn list_all_packages() -> Result<Vec<String>, String> {
    let out = require_ok(&["shell", "pm", "list", "packages"])?;
    Ok(parse_packages(&out))
}

fn parse_packages(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| l.strip_prefix("package:"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 关键词 → 常见系统 App 包名（Agent 说「打开设置」时别让它去翻一百多个包名）。
const PACKAGE_ALIASES: &[(&[&str], &str)] = &[
    (&["settings", "设置"], "com.android.settings"),
    (&["chrome", "browser", "浏览器"], "com.android.chrome"),
    (&["camera", "相机", "camera2"], "com.android.camera2"),
    (&["clock", "时钟", "闹钟"], "com.google.android.deskclock"),
    (&["calendar", "日历"], "com.google.android.calendar"),
    (&["photos", "gallery", "相册", "图库"], "com.google.android.apps.photos"),
    (&["phone", "dialer", "电话", "拨号"], "com.google.android.dialer"),
    (&["messages", "sms", "短信"], "com.google.android.apps.messaging"),
    (&["contacts", "通讯录"], "com.google.android.contacts"),
    (&["files", "文件"], "com.google.android.documentsui"),
    (&["calculator", "计算器"], "com.google.android.calculator"),
    (&["play", "应用商店"], "com.android.vending"),
    (&["youtube"], "com.google.android.youtube"),
    (&["gmail", "邮件"], "com.google.android.gm"),
    (&["maps", "地图"], "com.google.android.apps.maps"),
];

struct ShellTool;

impl ToolExecutor for ShellTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "device_shell".into(),
            description: "在设备上执行一条 adb shell 命令（这是 Agent 自己的设备，允许直接用）。\
                例如 dumpsys battery、settings get system screen_brightness、uiautomator dump。\
                这是工具调用：命令放进 command 参数执行，不要把它当聊天文字或包名发给用户。"
                .into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "要执行的 shell 命令"}
                },
                "required": ["command"]
            }),
        });
        &DEF
    }

    fn execute(&self, args: &serde_json::Value) -> ToolResult {
        let Some(command) = arg_str(args, "command") else {
            return ToolResult::err("缺少参数：command");
        };
        if command.is_empty() {
            return ToolResult::err("command 不能为空");
        }
        match run_adb(&["shell", command]) {
            Ok(out) => {
                let body = if out.stdout.trim().is_empty() {
                    out.stderr.clone()
                } else {
                    out.stdout.clone()
                };
                let body = body.trim();
                let clipped: String = body.chars().take(4000).collect();
                if out.ok {
                    ToolResult::ok(if clipped.is_empty() { "(无输出)" } else { &clipped })
                } else {
                    ToolResult::ok(&format!(
                        "命令返回非零退出码，输出：\n{}",
                        if clipped.is_empty() { "(无)" } else { &clipped }
                    ))
                }
            }
            Err(e) => ToolResult::err(&e),
        }
    }
}

// ── Plugin ───────────────────────────────────────────────────────────────────

struct AgentDevicePlugin {
    info: PluginInfo,
}

impl AgentDevicePlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: "agent-device-plugin".into(),
                version: "0.1.0".into(),
                description: "Agent 设备插件 — 通过 adb 操作一台 Android 设备（截屏/点击/滑动/输入/开 App）"
                    .into(),
                author: "BN_agent".into(),
                min_host_version: "0.1.0".into(),
            },
        }
    }
}

impl Plugin for AgentDevicePlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(ref reg) = ctx.tool_registry {
            let mut reg = reg.lock();
            reg.register(std::sync::Arc::new(DeviceStatusTool));
            reg.register(std::sync::Arc::new(DeviceScreenshotTool));
            reg.register(std::sync::Arc::new(DeviceUiTool));
            reg.register(std::sync::Arc::new(TapTool));
            reg.register(std::sync::Arc::new(SwipeTool));
            reg.register(std::sync::Arc::new(InputTextTool));
            reg.register(std::sync::Arc::new(KeyTool));
            reg.register(std::sync::Arc::new(OpenAppTool));
            reg.register(std::sync::Arc::new(ListAppsTool));
            reg.register(std::sync::Arc::new(ShellTool));
        }
        match device_serial() {
            Some(serial) => ctx.logger.info(&format!(
                "registered 10 device tools, 当前设备 {}（adb: {}）",
                serial,
                adb_path()
            )),
            None => ctx.logger.warn(
                "registered 10 device tools，但当前没有在线设备（先启动模拟器 / 开 USB 调试）",
            ),
        }
        Ok(())
    }

    fn stop(&mut self) {}
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(AgentDevicePlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_metadata_is_self_view_only() {
        let meta = screenshot_metadata("AAAA", "设置页");
        assert_eq!(meta["self_view_base64"], "AAAA");
        assert_eq!(meta["mime_type"], "image/png");
        assert_eq!(meta["caption"], "设置页");
        // 截图不能被当成「她发给用户的图」投递出去。
        assert!(meta.get(concat!("image", "_base64")).is_none());
    }

    #[test]
    fn screenshot_tool_description_says_self_view() {
        let def = DeviceScreenshotTool.def();
        assert!(def.description.contains("你自己看"), "{}", def.description);
        assert!(
            def.description.contains("不会发给对方"),
            "{}",
            def.description
        );
        // 描述里不能再出现「返回图片本身」这种会让人以为自动下发的说法。
        assert!(!def.description.contains("返回图片本身"), "{}", def.description);
    }

    #[test]
    fn screenshot_path_has_no_image_downlink_key() {
        // 一旦截图又写回「可下发给用户」的图片字段，模型看不到图、手机端却会收到模拟器截图。
        let needle = concat!("image", "_base64");
        let src = include_str!("lib.rs");
        assert!(
            !src.contains(needle),
            "device_screenshot 的源码里不应再出现 {needle}"
        );
    }
}
