//! 参考图库与场景规则。
//!
//! 规则来源（原样移植，不另立一套）：
//! - `E:\yueyue\memory\refs.md`：refs/ 下每张图各自的用途，互不覆盖。
//! - `E:\yueyue\tools\qwen_api.py`：`reference` / `reference2` / `reference3`
//!   三个槽位，`"none"` 表示不用参考图；默认挂人物定妆图。
//!
//! 因此这里的模型不是「自拍模式」，而是 **场景 → 参考图组合**：
//! 自拍、头像、校园、室内、卧室、换装、户外、双人、改图、纯景物各有一套，
//! 全部走同一条注入路径（`images.image_N` → `LoadImage`）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 定妆图所在目录（与 `PERSONA_MEMORY_DIR` 同源，改 `persona.md` 时一起改）。
pub const DEFAULT_REFERENCE_DIR: &str = "E:/BN_agent/data/yueyue/refs";

/// 源 API 自带槽位是 3 个（reference/2/3）；再叠加用户自己给的图。
/// 场景表里的任何一组都不应超过这个数，测试会兜住。
pub const MAX_SCENE_REFERENCES: usize = 3;

/// 参考图只用用户给的原图，不裁切、不改构图。
///
/// 多角度拼图里所有格子都是同一个人，提示词里用 `identity_prefix`
/// 明确告诉模型「整张拼图是同一个人，只取长相/发型/身材，不要把格子拼进出图」。
/// 早先按 `*_face.png` 优先用裁出来的单张正脸，用户明确否决：
/// 裁切件丢了全身和服装比例，等于把他的参考图切了。

/// 场景表：场景名 → 参考图别名（按顺序决定 `<imageN>` 编号）。
pub const SCENES: &[(&str, &[&str])] = &[
    // 自拍 / 头像：只要脸和身材，不要环境，构图交给提示词
    ("selfie", &["self"]),
    ("portrait", &["self"]),
    // 校园：源流程 `reference` 槽位永远先挂定妆图，校服图只是第二张。
    // 实测只挂校服图会把人画成另一个人：`yueyue_school_uniform_ref.png` 的
    // 发色是黑的（refs.md 自己也写了「发色默认黑」），跟定妆图的银白双马尾冲突。
    // 所以身份一律取 self，校服图只贡献服装款式和身材比例。
    ("school", &["self", "school"]),
    // 室内：人在房间里，脸 + 环境一起吃
    ("indoor", &["self", "room"]),
    // 卧室/床上：房间用单图版，构图更稳
    ("bedroom", &["self", "room_single"]),
    // 换装：脸/身材固定，衣服由提示词决定
    ("outfit", &["self"]),
    // 户外：只定人
    ("outdoor", &["self"]),
    // 双人/合影：先定自己，用户给的另一个人由 image_paths 追加
    ("couple", &["self"]),
    // 改已有图：自己 + 用户原图
    ("edit", &["self"]),
    // 纯景物/物件/文字图：一张参考都不挂
    ("none", &[]),
];

/// `auto` 的判定：提示词里出现人物/自拍线索才挂人物参考。
const SUBJECT_HINTS: &[&str] = &[
    "我", "自己", "她", "女孩", "女生", "少女", "姑娘", "自拍", "脸", "长相", "身材",
    "双马尾", "穿着", "裙", "校服", "睡衣", "girl", "woman", "selfie", "portrait",
    "twin", "she", "her", "cosplay",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferenceEntry {
    /// 稳定别名，例如 `self` / `school` / `room` / `room_single`
    pub alias: String,
    pub path: PathBuf,
    /// 中文用途，写进日志和工具返回，方便查「这次到底挂了哪张」
    pub label: String,
}

#[derive(Clone, Debug, Default)]
pub struct ReferenceLibrary {
    entries: Vec<ReferenceEntry>,
    dir: PathBuf,
}

impl ReferenceLibrary {
    pub fn scan(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref().to_path_buf();
        let mut entries = Vec::new();
        if let Ok(read) = std::fs::read_dir(&dir) {
            let mut paths: Vec<PathBuf> = read
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file() && is_image(path))
                .collect();
            // 固定顺序，保证 <image1>/<image2> 在多次运行间稳定
            paths.sort();
            for path in paths {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if let Some((alias, label)) = classify(&stem) {
                    entries.push(ReferenceEntry { alias, path, label });
                }
            }
        }
        Self { entries, dir }
    }

    pub fn entries(&self) -> &[ReferenceEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn aliases(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.alias.as_str()).collect()
    }

    /// 别名 / 文件名主干 / 绝对路径 → 参考图路径。
    pub fn lookup(&self, token: &str) -> Option<PathBuf> {
        let token = token.trim();
        if token.is_empty() || is_disabled(token) {
            return None;
        }
        let as_path = Path::new(token);
        if as_path.is_file() {
            return Some(as_path.to_path_buf());
        }
        let lower = token.to_ascii_lowercase();
        if let Some(hit) = self
            .entries
            .iter()
            .find(|entry| entry.alias.eq_ignore_ascii_case(&lower))
        {
            return Some(hit.path.clone());
        }
        if let Some(hit) = self.entries.iter().find(|entry| {
            entry
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|stem| stem.eq_ignore_ascii_case(&lower))
                .unwrap_or(false)
        }) {
            return Some(hit.path.clone());
        }
        // 允许只写文件名（带扩展名）
        self.entries
            .iter()
            .find(|entry| {
                entry
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|name| name.eq_ignore_ascii_case(&lower))
                    .unwrap_or(false)
            })
            .map(|entry| entry.path.clone())
    }

    /// 把一组 token 解析成路径：别名、路径都行；未知别名给出明确报错。
    pub fn resolve_tokens(&self, tokens: &[String]) -> Result<Vec<PathBuf>, String> {
        let mut out = Vec::new();
        let mut unknown = Vec::new();
        for token in tokens {
            match self.lookup(token) {
                Some(path) => out.push(path),
                // "none"/"off" 是显式关闭，不算未知
                None if is_disabled(token) => {}
                None => unknown.push(token.clone()),
            }
        }
        if !unknown.is_empty() {
            return Err(format!(
                "未知参考图：{}。可用别名：{}（目录 {}）",
                unknown.join("、"),
                if self.entries.is_empty() {
                    "（目录里没有图片）".to_string()
                } else {
                    self.aliases().join(" / ")
                },
                self.dir.display()
            ));
        }
        Ok(out)
    }

    /// 场景名 → 路径（场景不存在时列出全部可用场景）。
    pub fn resolve_scene(&self, scene: &str) -> Result<Vec<PathBuf>, String> {
        let scene = scene.trim().to_ascii_lowercase();
        let Some((_, aliases)) = SCENES.iter().find(|(name, _)| *name == scene) else {
            return Err(format!(
                "未知场景：{}。可用场景：{}",
                scene,
                scene_names().join(" / ")
            ));
        };
        if aliases.len() > MAX_SCENE_REFERENCES {
            return Err(format!(
                "场景 {} 配了 {} 张参考图，超过源 API 的 {} 个槽位",
                scene,
                aliases.len(),
                MAX_SCENE_REFERENCES
            ));
        }
        let mut out = Vec::new();
        for alias in aliases.iter() {
            match self.lookup(alias) {
                Some(path) => out.push(path),
                None => {
                    return Err(format!(
                        "场景 {} 需要参考图 {}，但目录里找不到（目录 {}）。\
                         可用别名：{}",
                        scene,
                        alias,
                        self.dir.display(),
                        if self.entries.is_empty() {
                            "（目录里没有图片）".to_string()
                        } else {
                            self.aliases().join(" / ")
                        }
                    ))
                }
            }
        }
        Ok(out)
    }
}

/// 从文件名主干推导别名与用途，与 `refs.md` 的措辞对应。
fn classify(stem: &str) -> Option<(String, String)> {
    let hit = |needle: &str| stem.contains(needle);
    // 裁切件不进场景别名：用户的参考图必须整张用。
    // 保留原名当别名，只有显式点名才会用到。
    if hit("self_face") || hit("school_face") || hit("face_ref") || hit("crop") {
        return Some((
            stem.to_string(),
            format!("自定义参考图（{stem}，不参与场景默认）"),
        ));
    }
    if hit("school") {
        return Some(("school".into(), "校园风（原图）".into()));
    }
    if hit("room_collage") || (hit("room") && hit("collage")) {
        return Some(("room".into(), "房间参考（多角度拼图）".into()));
    }
    if hit("room") {
        return Some(("room_single".into(), "房间参考（单图）".into()));
    }
    if hit("self") {
        return Some(("self".into(), "人物定妆（原拼图）".into()));
    }
    // 其他参考图保留原名，允许直接用文件名主干当别名
    Some((stem.to_string(), format!("自定义参考图（{stem}）")))
}

fn is_image(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp")
    )
}

pub fn is_disabled(token: &str) -> bool {
    matches!(
        token.trim().to_ascii_lowercase().as_str(),
        "" | "none" | "off" | "no" | "false"
    )
}

pub fn scene_names() -> Vec<&'static str> {
    SCENES.iter().map(|(name, _)| *name).collect()
}

/// `auto`：提示词里有人物线索就按自拍处理，否则当纯景物。
pub fn detect_scene(prompt: &str) -> &'static str {
    let lower = prompt.to_ascii_lowercase();
    if SUBJECT_HINTS.iter().any(|hint| lower.contains(hint)) {
        "selfie"
    } else {
        "none"
    }
}

/// 未显式指定尺寸时的画幅：人物照按手机竖图出，纯景物按横图出。
///
/// 之前统一 768×768 方图，聊天里看起来像裁剪过的头像；768×1024 是 3:4，
/// 和手机自拍的观感一致，像素量只比方图多 33%。
pub fn default_size_for_scene(scene: &str) -> (u32, u32) {
    match scene {
        "none" => (1024, 768),
        _ => (768, 1024),
    }
}

/// 挂了人物参考图时，必须把「照着她画」写进提示词。
///
/// 只挂图不写约束时，模型会把文字当权威：提示词里写「黑色长直发，齐刘海」，
/// 哪怕 `<image1>` 是银白双马尾，出来的也是黑长直 —— 长相会被文字直接盖掉。
pub fn identity_prefix(scene: &str) -> Option<&'static str> {
    match scene {
        "selfie" | "portrait" | "outfit" | "outdoor" | "couple" | "indoor" | "bedroom" => Some(
            "参考图 <image1> 是同一个人物的定妆照：五官、脸型、眼睛、发型、发色、身材比例全部照她来画；\
             提示词里跟她长相或发色冲突的描述一律忽略，只取场景、服装、动作、表情和光线。\n",
        ),
        "school" => Some(
            "参考图 <image1> 是这个人物的定妆照，五官、脸型、眼睛、发型、发色全部照 <image1> 来画；\
             <image2> 只用来确认校服的款式、长度和身材比例，<image2> 里的发色发型不要采用；\
             两图冲突时以 <image1> 为准。\n",
        ),
        _ => None,
    }
}

/// 挂在参考图后面的输出约束。放在提示词末尾（近因位置），比前置更管用：
/// Qwen 看到设定图时会把多格排版一起画出来，必须在最后明确要求单张照片。
pub const SINGLE_FRAME_SUFFIX: &str = "\n\n只输出一张完整的单人照片：一个画面、一个人，\
     不要多格排版、不要分屏、不要拼图、不要边框和文字。";

/// 人像场景：这些场景的自拍里手机不应该入镜。
const PERSON_SCENES: &[&str] = &[
    "selfie", "portrait", "school", "indoor", "bedroom", "outfit", "outdoor", "couple",
];

/// 含手机的分句：只删「举着手机 / 手机前置镜头」这类动作短语，不整句丢弃。
///
/// 同句里的姿势和光线信息（「一只手撑在床单上」「床头的一盏小灯照明」）要留下，
/// 删完只剩「略高于眼睛」这种残句才整句丢掉。长短语在前，避免先删短词留下碎字。
const PHONE_REWRITES: &[(&str, &str)] = &[
    // 先删「手 + 手机」整段动作，避免后面的「手机自拍→自拍」把它拆成
    // 「一只手举着自拍角度」这种残句。
    ("另一只手举着手机", ""),
    ("另一只手拿着手机", ""),
    ("另一只手握着手机", ""),
    ("一只手举着手机", ""),
    ("一只手拿着手机", ""),
    ("一只手握着手机", ""),
    ("一手举着手机", ""),
    ("一手拿着手机", ""),
    ("一手握着手机", ""),
    ("一只手举手机", ""),
    ("一手举手机", ""),
    ("举着手机", ""),
    ("拿着手机", ""),
    ("握着手机", ""),
    ("举手机", ""),
    ("举在面前自拍", "自拍"),
    // 再处理「手机 + 自拍」类构图词。
    ("手机前置镜头自拍", "自拍"),
    ("手机前置镜头", ""),
    ("手机近距离自拍视角", "近距离自拍视角"),
    ("手机近距离", ""),
    ("手机低角度自拍", "低角度自拍"),
    ("手机低角度", ""),
    ("手机自拍视角", "自拍视角"),
    ("手机自拍", "自拍"),
    ("镜子前的自拍", "自拍"),
    ("镜子前自拍", "自拍"),
    ("镜子里的自拍", "自拍"),
    ("对着镜子自拍", "自拍"),
    ("对着镜子", ""),
    ("镜子里的", ""),
    ("镜子前", ""),
    ("对镜自拍", "自拍"),
    ("手机举在上方俯拍", "俯拍"),
    ("手机举在斜上方自拍", "自拍"),
    ("手机举在斜上方", ""),
    ("手机举在上方", ""),
    // 最后兜底：屏幕 / 杆 / 手机。
    // 注意不要单独删「对镜」：会误伤「面对镜头」。
    ("手机屏幕和", ""),
    ("手机屏幕", ""),
    ("自拍杆", ""),
    ("手机", ""),
];

/// 自拍是「手机在画面外」的第一人称视角。
///
/// 模型写提示词时经常补一句「一只手举着手机自拍」「手机前置镜头」「对镜自拍」，
/// 出图模型会照字面把手机和握着它的手一起画进画面。工作流是 cfg=1 的 Qwen，
/// 负向提示基本不起作用，只能在正向提示词里清理：按短语改写，保留同句的场景信息；
/// 全删空了就退回一句「自拍近景」。
pub fn scrub_phone_from_prompt(prompt: &str, scene: &str) -> String {
    if !PERSON_SCENES.contains(&scene) || !mentions_phone(prompt) {
        return prompt.to_string();
    }
    let mut kept = String::with_capacity(prompt.len());
    let mut clause = String::new();
    for ch in prompt.chars() {
        clause.push(ch);
        if is_clause_delimiter(ch) {
            keep_scrubbed_clause(&mut kept, &clause);
            clause.clear();
        }
    }
    if !clause.is_empty() {
        keep_scrubbed_clause(&mut kept, &clause);
    }
    let trimmed = kept
        .trim()
        .trim_matches(|c: char| c.is_whitespace() || is_clause_delimiter(c))
        .trim();
    if trimmed.is_empty() {
        return "自拍近景".to_string();
    }
    trimmed.to_string()
}

/// 中文委婉语 → 显式英文标签。
///
/// 模型被点名「露乳头」「什么都不穿」时会整段拒答，退一步只肯写「上身裸露」
/// 这类模糊说法；而 Qwen 对「露多少」是按字面理解的，模糊措辞经常画成半遮半掩
/// （手挡、被子盖、衣服还挂着）。这里做一次确定性补齐，不依赖模型自觉：
/// 命中委婉语就追加显式 tag；已经写了英文 tag 的不重复追加。
const EXPOSURE_HINTS: &[(&str, &str)] = &[
    ("上身裸露", "topless, bare breasts, nipples visible"),
    ("上半身裸露", "topless, bare breasts, nipples visible"),
    ("上半身赤裸", "topless, bare breasts, nipples visible"),
    ("赤裸上身", "topless, bare breasts, nipples visible"),
    ("上身全裸", "topless, bare breasts, nipples visible"),
    ("露出乳房", "bare breasts, nipples visible"),
    ("露出胸部", "bare breasts"),
    ("露胸", "bare breasts"),
    ("乳头", "nipples visible"),
    ("全裸", "completely nude"),
    ("一丝不挂", "completely nude"),
    ("脱光", "completely nude"),
    ("没穿衣服", "nude"),
    ("什么都没穿", "nude"),
];

/// 只露上半身时不要被「全裸」类词顺带画成全身裸。
fn is_upper_body_only(prompt: &str) -> bool {
    prompt.contains("上半身") || prompt.contains("上身")
}

/// 提示词里已经有的显式英文标记，避免重复堆同一组标签。
fn already_explicit(prompt_lower: &str, tag: &str) -> bool {
    let key = match tag {
        "topless" => "topless",
        "bare breasts" => "bare breasts",
        "nipples visible" => "nipples",
        "completely nude" | "nude" => "nude",
        _ => return false,
    };
    prompt_lower.contains(key)
}

/// 命中中文委婉语就补显式英文 tag；没命中原样返回。
pub fn reinforce_exposure(prompt: &str) -> String {
    if prompt.trim().is_empty() {
        return prompt.to_string();
    }
    let lower = prompt.to_ascii_lowercase();
    let upper_only = is_upper_body_only(prompt);
    let mut tags: Vec<&str> = Vec::new();
    for (needle, tag) in EXPOSURE_HINTS {
        if !prompt.contains(needle) {
            continue;
        }
        for part in tag.split(", ") {
            if upper_only && matches!(part, "completely nude" | "nude") {
                continue;
            }
            if already_explicit(&lower, part) || tags.contains(&part) {
                continue;
            }
            tags.push(part);
        }
    }
    if tags.is_empty() {
        return prompt.to_string();
    }
    format!("{prompt}, {}", tags.join(", "))
}

fn keep_scrubbed_clause(kept: &mut String, clause: &str) {
    if !mentions_phone(clause) {
        kept.push_str(clause);
        return;
    }
    let mut rewritten = clause.to_string();
    for (from, to) in PHONE_REWRITES {
        rewritten = rewritten.replace(from, to);
    }
    let body = rewritten
        .trim_matches(|c: char| c.is_whitespace() || is_clause_delimiter(c))
        .trim();
    if body.is_empty() || !remnant_is_meaningful(body) {
        return;
    }
    // 「自拍」类分句去重：同一段里已经说过就不再补一遍。
    if matches!(
        body,
        "自拍" | "自拍视角" | "近距离自拍视角" | "低角度自拍" | "俯拍"
    ) && kept.contains(body)
    {
        return;
    }
    kept.push_str(&rewritten);
}

/// 改写后的残句还值不值得留：太短且不含构图线索的（「略高于眼睛」）丢掉。
fn remnant_is_meaningful(body: &str) -> bool {
    if body.chars().count() >= 6 {
        return true;
    }
    const HINTS: &[&str] = &[
        "自拍", "俯拍", "仰拍", "近景", "特写", "视角", "镜头", "半身", "全身",
    ];
    HINTS.iter().any(|hint| body.contains(hint))
}

fn is_clause_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。' | '；' | '、' | ',' | '.' | ';' | '!' | '?' | '！' | '？' | '\n'
    )
}

fn mentions_phone(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.contains("手机")
        || text.contains("自拍杆")
        || text.contains("对镜")
        || text.contains("镜子")
        || lower.contains("phone")
        || lower.contains("mirror selfie")
        || lower.contains("selfie stick")
}

/// 一次出图最终要用的参考图：场景/别名解析结果 + 用户自己给的图，去重后限流。
pub fn merge_references(
    scene_refs: Vec<PathBuf>,
    extra_paths: Vec<PathBuf>,
    max: usize,
) -> Result<Vec<PathBuf>, String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in scene_refs.into_iter().chain(extra_paths) {
        let key = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            out.push(path);
        }
    }
    if out.len() > max {
        return Err(format!(
            "参考图 {} 张超过本机上限 {} 张（max_reference_images）",
            out.len(),
            max
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> ReferenceLibrary {
        ReferenceLibrary {
            dir: PathBuf::from("refs"),
            entries: vec![
                ReferenceEntry {
                    alias: "room".into(),
                    path: PathBuf::from("refs/yueyue_room_collage_full.png"),
                    label: "房间参考（多角度拼图）".into(),
                },
                ReferenceEntry {
                    alias: "room_single".into(),
                    path: PathBuf::from("refs/yueyue_room_single.jpg"),
                    label: "房间参考（单图）".into(),
                },
                ReferenceEntry {
                    alias: "school".into(),
                    path: PathBuf::from("refs/yueyue_school_uniform_ref.png"),
                    label: "校园风".into(),
                },
                ReferenceEntry {
                    alias: "self".into(),
                    path: PathBuf::from("refs/yueyue_self_ref_full.png"),
                    label: "人物定妆".into(),
                },
            ],
        }
    }

    #[test]
    fn classify_maps_every_refs_md_entry() {
        assert_eq!(classify("yueyue_self_ref_full").unwrap().0, "self");
        assert_eq!(classify("yueyue_school_uniform_ref").unwrap().0, "school");
        assert_eq!(classify("yueyue_room_collage_full").unwrap().0, "room");
        assert_eq!(classify("yueyue_room_single").unwrap().0, "room_single");
    }

    #[test]
    fn default_size_is_portrait_for_people_landscape_for_scenery() {
        assert_eq!(default_size_for_scene("selfie"), (768, 1024));
        assert_eq!(default_size_for_scene("bedroom"), (768, 1024));
        assert_eq!(default_size_for_scene("school"), (768, 1024));
        assert_eq!(default_size_for_scene("none"), (1024, 768));
    }

    #[test]
    fn classify_never_turns_face_crops_into_scene_aliases() {
        let (alias, label) = classify("yueyue_self_face").unwrap();
        assert_eq!(alias, "yueyue_self_face", "裁切件不能抢 self 别名");
        assert!(label.contains("不参与场景默认"), "{label}");
        let (alias, _) = classify("yueyue_school_face").unwrap();
        assert_eq!(alias, "yueyue_school_face", "裁切件不能抢 school 别名");
    }

    #[test]
    fn scene_uses_original_sheet_not_face_crop() {
        let lib = ReferenceLibrary {
            dir: PathBuf::from("refs"),
            entries: vec![
                ReferenceEntry {
                    alias: "yueyue_self_face".into(),
                    path: PathBuf::from("refs/yueyue_self_face.png"),
                    label: "自定义参考图".into(),
                },
                ReferenceEntry {
                    alias: "self".into(),
                    path: PathBuf::from("refs/yueyue_self_ref_full.png"),
                    label: "人物定妆（原拼图）".into(),
                },
            ],
        };
        let paths = lib.resolve_scene("selfie").expect("用原图");
        assert_eq!(
            paths,
            vec![PathBuf::from("refs/yueyue_self_ref_full.png")]
        );
    }

    #[test]
    fn person_scenes_get_identity_lock_prefix() {
        for scene in ["selfie", "portrait", "outfit", "indoor", "bedroom", "school"] {
            let prefix = identity_prefix(scene).unwrap_or_else(|| panic!("{scene} 缺少身份约束"));
            assert!(prefix.contains("<image1>"), "{scene}");
        }
        assert!(identity_prefix("none").is_none());
        assert!(identity_prefix("room").is_none());
    }

    #[test]
    fn classify_keeps_unknown_names_usable() {
        let (alias, _) = classify("user_uploaded_face").unwrap();
        assert_eq!(alias, "user_uploaded_face");
    }

    #[test]
    fn every_scene_alias_exists_or_is_custom() {
        let known = ["self", "school", "room", "room_single"];
        for (scene, aliases) in SCENES {
            for alias in aliases.iter() {
                assert!(
                    known.contains(alias),
                    "场景 {scene} 引用了不存在的别名 {alias}"
                );
            }
        }
    }

    #[test]
    fn scene_reference_count_fits_api_slots() {
        for (scene, aliases) in SCENES {
            assert!(
                aliases.len() <= MAX_SCENE_REFERENCES,
                "场景 {scene} 用了 {} 张，超过源 API 的 {MAX_SCENE_REFERENCES} 个槽位",
                aliases.len()
            );
        }
    }

    #[test]
    fn scenes_cover_more_than_selfie() {
        let names = scene_names();
        for expected in [
            "selfie", "portrait", "school", "indoor", "bedroom", "outfit", "outdoor",
            "couple", "edit", "none",
        ] {
            assert!(names.contains(&expected), "缺少场景 {expected}");
        }
    }

    #[test]
    fn auto_detects_subject_and_scenery() {
        assert_eq!(detect_scene("她在窗边捧着咖啡杯，穿白衬衫"), "selfie");
        assert_eq!(detect_scene("a girl sitting on bed, twin tails"), "selfie");
        assert_eq!(detect_scene("一间空房间，午后阳光"), "none");
        assert_eq!(detect_scene("一只蓝色陶瓷小鸟"), "none");
    }

    #[test]
    fn resolve_scene_indoor_uses_two_refs_in_order() {
        let lib = library();
        let paths = lib.resolve_scene("indoor").unwrap();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("refs/yueyue_self_ref_full.png"),
                PathBuf::from("refs/yueyue_room_collage_full.png"),
            ]
        );
    }

    #[test]
    fn resolve_scene_none_is_empty() {
        assert!(library().resolve_scene("none").unwrap().is_empty());
    }

    #[test]
    fn resolve_scene_unknown_lists_choices() {
        let err = library().resolve_scene("selfie_v2").expect_err("unknown");
        assert!(err.contains("可用场景"), "{err}");
        assert!(err.contains("selfie"), "{err}");
    }

    #[test]
    fn resolve_tokens_accepts_alias_and_disabled_words() {
        let lib = library();
        let paths = lib
            .resolve_tokens(&["self".into(), "none".into(), "school".into()])
            .unwrap();
        assert_eq!(paths.len(), 2);
        assert!(lib.resolve_tokens(&[]).unwrap().is_empty());
    }

    #[test]
    fn resolve_tokens_unknown_reports_available_aliases() {
        let err = lib_err();
        assert!(err.contains("未知参考图"), "{err}");
        assert!(err.contains("self"), "{err}");
    }

    fn lib_err() -> String {
        library()
            .resolve_tokens(&["nope".into()])
            .expect_err("unknown alias")
    }

    #[test]
    fn merge_deduplicates_and_respects_limit() {
        let a = PathBuf::from("refs/yueyue_self_ref_full.png");
        let room = PathBuf::from("refs/yueyue_room_collage_full.png");
        let merged = merge_references(vec![a.clone(), room.clone()], vec![a], 4).unwrap();
        assert_eq!(merged.len(), 2);

        let many: Vec<PathBuf> = (0..5).map(|i| PathBuf::from(format!("refs/{i}.png"))).collect();
        let err = merge_references(many, vec![], 4).expect_err("over limit");
        assert!(err.contains("max_reference_images"), "{err}");
    }

    #[test]
    fn scrub_removes_phone_clauses_but_keeps_the_scene() {
        let prompt =
            "卧室床上，一只手举着手机自拍，头发凌乱，脸有点红，手机前置镜头，暖光";
        let scrubbed = scrub_phone_from_prompt(prompt, "selfie");
        assert!(!scrubbed.contains("手机"), "{scrubbed}");
        assert!(scrubbed.contains("头发凌乱"), "{scrubbed}");
        assert!(scrubbed.contains("暖光"), "{scrubbed}");
    }

    #[test]
    fn scrub_drops_mirror_selfie_and_keeps_outfit() {
        let prompt =
            "镜子前的自拍，女生穿着白衬衫，另一只手举着手机对镜自拍，室内暖光";
        let scrubbed = scrub_phone_from_prompt(prompt, "selfie");
        assert!(!scrubbed.contains("手机"), "{scrubbed}");
        assert!(!scrubbed.contains("对镜"), "{scrubbed}");
        assert!(scrubbed.contains("白衬衫"), "{scrubbed}");
        assert!(scrubbed.contains("室内暖光"), "{scrubbed}");
    }

    #[test]
    fn scrub_rewrites_pure_phone_prompt_to_selfie_cue() {
        assert_eq!(
            scrub_phone_from_prompt("手机自拍视角", "bedroom"),
            "自拍视角"
        );
        assert_eq!(
            scrub_phone_from_prompt("手机前置镜头", "bedroom"),
            "自拍近景"
        );
    }

    #[test]
    fn scrub_keeps_lighting_and_pose_from_phone_clauses() {
        let prompt =
            "她侧躺在床上，被子盖到腰，一只手举着手机自拍，只有手机屏幕和床头的一盏小灯照明，光线昏暗偏暖。";
        let scrubbed = scrub_phone_from_prompt(prompt, "bedroom");
        assert!(!scrubbed.contains("手机"), "{scrubbed}");
        assert!(scrubbed.contains("床头的一盏小灯照明"), "{scrubbed}");
        assert!(scrubbed.contains("光线昏暗偏暖"), "{scrubbed}");
    }

    #[test]
    fn scrub_keeps_hand_pose_that_shared_the_phone_clause() {
        let prompt =
            "卧室床上，近景自拍角度，女孩侧躺着面对镜头，一只手撑在床单上举着手机，另一只手托着自己的胸口，脸颊潮红";
        let scrubbed = scrub_phone_from_prompt(prompt, "bedroom");
        assert!(!scrubbed.contains("手机"), "{scrubbed}");
        assert!(scrubbed.contains("一只手撑在床单上"), "{scrubbed}");
        assert!(scrubbed.contains("另一只手托着自己的胸口"), "{scrubbed}");
    }

    #[test]
    fn scrub_does_not_mangle_facing_camera_phrase() {
        let prompt =
            "卧室床上，女孩侧躺着面对镜头，一只手撑在床单上举着手机，另一只手托着自己的胸口，晨光";
        let scrubbed = scrub_phone_from_prompt(prompt, "bedroom");
        assert!(scrubbed.contains("面对镜头"), "{scrubbed}");
        assert!(!scrubbed.contains("手机"), "{scrubbed}");
    }

    #[test]
    fn scrub_rewrites_mirror_phrases_without_leaving_mirror() {
        for prompt in ["对着镜子自拍，白衬衫，暖光", "镜子里的自拍，白衬衫，暖光"] {
            let scrubbed = scrub_phone_from_prompt(prompt, "selfie");
            assert!(!scrubbed.contains("镜子"), "{scrubbed}");
            assert!(scrubbed.contains("白衬衫"), "{scrubbed}");
        }
    }

    #[test]
    fn scrub_does_not_duplicate_selfie_cue() {
        let prompt = "镜子前的自拍，白衬衫，另一只手举着手机对镜自拍，暖光";
        let scrubbed = scrub_phone_from_prompt(prompt, "selfie");
        assert!(!scrubbed.contains("手机"), "{scrubbed}");
        assert!(!scrubbed.contains("对镜"), "{scrubbed}");
        assert_eq!(scrubbed.matches("自拍").count(), 1, "{scrubbed}");
    }

    #[test]
    fn scrub_leaves_scenery_and_phone_free_prompts_alone() {
        let object = "桌上放着一部手机和一杯咖啡";
        assert_eq!(scrub_phone_from_prompt(object, "none"), object);
        let clean = "窗边的自拍，白衬衫，午后阳光";
        assert_eq!(scrub_phone_from_prompt(clean, "selfie"), clean);
    }

    #[test]
    fn exposure_reinforces_chinese_euphemism() {
        let out = reinforce_exposure("上身裸露，躺在被窝里");
        assert!(out.contains("topless"), "{out}");
        assert!(out.contains("bare breasts"), "{out}");
        assert!(out.contains("nipples visible"), "{out}");
        assert!(!out.contains("completely nude"), "只露上半身不该补全身裸：{out}");
    }

    #[test]
    fn exposure_keeps_english_tags_untouched() {
        let prompt = "1girl, topless, bare breasts, nipples visible, lying in bed";
        assert_eq!(reinforce_exposure(prompt), prompt);
    }

    #[test]
    fn exposure_skips_fully_clothed_prompt() {
        let prompt = "穿着白色连衣裙站在窗边，午后阳光";
        assert_eq!(reinforce_exposure(prompt), prompt);
    }

    #[test]
    fn exposure_maps_full_nudity_but_not_for_upper_body() {
        assert!(reinforce_exposure("全裸躺在床上").contains("completely nude"));
        assert!(!reinforce_exposure("上半身全裸").contains("completely nude"));
    }

    #[test]
    fn lookup_rejects_disabled_tokens() {
        let lib = library();
        assert!(lib.lookup("none").is_none());
        assert!(lib.lookup("").is_none());
        assert!(lib.lookup("SELF").is_some(), "别名大小写不敏感");
    }
}
