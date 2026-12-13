//! 回复气泡分段：把一条回复按模型自己写的换行拆成「像真人连发」的几条。
//!
//! 只按换行分条，不再按长度硬切、不再按标点重排、也不再合并短句——那样会把
//! 一句完整的话拦腰截断，标点也跟着丢。文风由人设和系统提示里的文风提醒引导；
//! 这里只收拾格式（换行、空行、工具残片），不改正文。
//!
//! 幂等：`bubble_text(bubble_text(x)) == bubble_text(x)`。

/// 把一条回复整理成「换行分隔的几条气泡」。
///
/// 带代码围栏的回复原样返回：收拾空行会把代码缩进和空行弄乱。
pub fn bubble_text(raw: &str) -> String {
    if raw.contains("```") {
        return raw.trim().to_string();
    }
    split_reply_segments(raw).join("\n")
}

/// 按模型自己写的换行切段；不做长度切分、不做标点重排、不做短句合并。
pub fn split_reply_segments(raw: &str) -> Vec<String> {
    let text = normalize_agent_text(raw);
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n')
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}

/// 收拾模型文本：换行统一、删空行、剥工具调用残片。
pub fn normalize_agent_text(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let text = strip_tool_tags(&text);
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim_end_matches([' ', '\t', '\u{3000}']);
        if trimmed.trim().is_empty() {
            continue; // 空行/纯空白行整行丢掉
        }
        lines.push(trimmed.to_string());
    }
    lines.join("\n").trim().to_string()
}

/// 剥掉 `<tool_call>…</tool_call>` 这类被当成正文吐出来的残片。
///
/// 兼容 `antml:` 前缀、`tool_call` / `tool_calls` / `function_call` / `tool_use`；
/// 只有左标签（被截断）时，从标签起到结尾全删。
fn strip_tool_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some((open_end, name, closing)) = parse_tag(text, i) {
                if !closing {
                    // 找对应的闭合标签；找不到就丢到结尾。
                    let close_pat = format!("</{name}");
                    match text[open_end..].find(&close_pat) {
                        Some(rel) => {
                            let close_start = open_end + rel;
                            let close_end = match text[close_start..].find('>') {
                                Some(r) => close_start + r + 1,
                                None => text.len(),
                            };
                            out.push(' ');
                            i = close_end;
                            continue;
                        }
                        None => {
                            i = text.len();
                            continue;
                        }
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 解析 `i` 处是否是一个工具标签：返回 (开标签结束位置, 规范名, 是否闭合标签)。
fn parse_tag(text: &str, i: usize) -> Option<(usize, String, bool)> {
    const NAMES: [&str; 4] = ["tool_call", "tool_calls", "function_call", "tool_use"];
    let rest = &text[i..];
    if !rest.starts_with('<') {
        return None;
    }
    let mut body = &rest[1..];
    let mut closing = false;
    if let Some(stripped) = body.strip_prefix('/') {
        closing = true;
        body = stripped;
    }
    body = body.strip_prefix("antml:").unwrap_or(body);
    let lower = body.to_ascii_lowercase();
    let mut found: Option<&'static str> = None;
    for name in NAMES {
        let ok = lower.starts_with(name)
            && lower[name.len()..]
                .chars()
                .next()
                .map(|c| c == '>' || c == '/' || c.is_whitespace())
                .unwrap_or(false);
        if ok {
            found = Some(name);
            break;
        }
    }
    let name = found?;
    let end_rel = rest.find('>')?;
    let end = i + end_rel + 1;
    Some((end, name.to_string(), closing))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars_only(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace()).collect()
    }

    #[test]
    fn short_reply_is_untouched() {
        assert_eq!(bubble_text("就轻轻的"), "就轻轻的");
        assert_eq!(bubble_text("在呢。"), "在呢。");
    }

    #[test]
    fn long_line_is_never_hard_cut() {
        // 模型写多长就显示多长；分段由模型自己换行决定，代码不再按长度切。
        let raw = "今天下午去了趟超市买了一堆东西回来以后才发现忘了买酱油，然后又下楼跑了一趟便利店，累死了真的。";
        assert_eq!(bubble_text(raw), raw);
        assert_eq!(split_reply_segments(raw), vec![raw.to_string()]);
    }

    #[test]
    fn punctuation_is_preserved_verbatim() {
        let raw = "人家解开了，就这么靠床头，你看。";
        assert_eq!(bubble_text(raw), raw);
        assert_eq!(split_reply_segments(raw), vec![raw.to_string()]);
    }

    #[test]
    fn each_model_written_line_becomes_one_bubble() {
        let raw = "刚洗完澡\n头发还湿着\n你等会儿再打来";
        assert_eq!(
            split_reply_segments(raw),
            vec![
                "刚洗完澡".to_string(),
                "头发还湿着".to_string(),
                "你等会儿再打来".to_string(),
            ]
        );
    }

    #[test]
    fn many_lines_are_not_capped_or_packed() {
        // 以前超过 6 条会把尾巴拼成一坨；现在模型写几行就显示几行。
        let raw = (1..=12)
            .map(|i| format!("第{i}句她说的话"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = split_reply_segments(&raw);
        assert_eq!(out.len(), 12);
        assert_eq!(chars_only(&out.join("")), chars_only(&raw));
    }

    #[test]
    fn idempotent() {
        let raw = "人家解开了，就这么靠床头，你看。\n手别停啊";
        let once = bubble_text(raw);
        let twice = bubble_text(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn tool_tags_are_stripped() {
        let raw = "在呢\n<tool_call>{\"name\":\"x\"}</tool_call>\n别停";
        assert_eq!(bubble_text(raw), "在呢\n别停");
        let truncated = "在呢<tool_call>{\"name\":";
        assert_eq!(bubble_text(truncated), "在呢");
    }

    #[test]
    fn blank_lines_collapse() {
        assert_eq!(bubble_text("嗯\n\n\n好"), "嗯\n好");
    }

    #[test]
    fn code_fence_is_left_alone() {
        let raw = "给你这段\n```rust\nfn a() {\n\n    b();\n}\n```";
        assert_eq!(bubble_text(raw), raw.trim());
    }
}
