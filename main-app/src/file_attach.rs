//! 聊天文件附件：base64 解码、类型推断与正文提取。
//!
//! 之前 `file_base64` 通道只在 prompt 里拼一句「用户发送了文件：xxx」，模型
//! 根本读不到内容，于是只能编造或反复说「看不清」。这里把常见文件类型的正文
//! 抽出来再注入 user content，让 Agent 真的能「读」文件。
//!
//! 支持：
//! - 纯文本 / 代码 / CSV / JSON / XML / Markdown（UTF-8，GB18030 兜底）
//! - docx / xlsx / pptx（ZIP 里的 XML，抽 `w:t` / `t` / `a:t`）
//! - PDF（FlateDecode 流里的字符串字面量，best-effort）
//!
//! 其余二进制类型返回 None，`render_for_llm` 会明确告诉模型「只能看到文件名」，
//! 避免它凭文件名编造内容。所有依赖都在 workspace 里（无外部服务、无新网络调用）。

use std::io::Read;

/// 单文件上限：base64 会放大约 1/3，20MB 正文约 27MB 请求体。
pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
/// 注入 prompt 的正文上限（字符数），避免一份日志顶爆整轮上下文。
pub const MAX_TEXT_CHARS: usize = 12_000;

pub struct DecodedFile {
    pub bytes: Vec<u8>,
    pub name: String,
    pub mime: String,
}

impl DecodedFile {
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    pub fn size_label(&self) -> String {
        human_size(self.bytes.len())
    }
}

pub fn human_size(n: usize) -> String {
    if n < 1024 {
        format!("{} B", n)
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

/// 解码 base64，兼容 `data:<mime>;base64,<payload>` 前缀；失败返回 None。
pub fn decode(raw: &str, name_hint: Option<&str>) -> Option<DecodedFile> {
    use base64::Engine as _;
    let raw = raw.trim();
    let (payload, mime_hint) = match raw.strip_prefix("data:") {
        Some(rest) => {
            let (head, data) = rest.split_once(";base64,")?;
            (data, Some(head.to_string()))
        }
        None => (raw, None),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    let name = sanitize_name(name_hint.unwrap_or("attachment"));
    let mime = guess_mime(&name, mime_hint.as_deref());
    Some(DecodedFile { bytes, name, mime })
}

/// 只留 basename，去掉控制字符，防止客户端把 `/../../etc/passwd` 当文件名塞进来。
pub fn sanitize_name(raw: &str) -> String {
    let base = raw.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(raw).trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '\0')
        .take(120)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "attachment".to_string()
    } else {
        cleaned
    }
}

pub fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 下载接口用：优先用客户端给的 MIME，否则按扩展名推断。
pub fn guess_mime(name: &str, hint: Option<&str>) -> String {
    if let Some(h) = hint {
        let h = h.split(';').next().unwrap_or("").trim();
        if !h.is_empty() && h != "application/octet-stream" {
            return h.to_ascii_lowercase();
        }
    }
    match ext_of(name).as_str() {
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "zip" => "application/zip",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        _ if is_text_ext(&ext_of(name)) || ext_of(name).is_empty() => "text/plain",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt" | "text" | "md" | "markdown" | "log" | "csv" | "tsv" | "json" | "jsonl"
            | "xml" | "yaml" | "yml" | "toml" | "ini" | "conf" | "config" | "env"
            | "py" | "js" | "jsx" | "ts" | "tsx" | "rs" | "go" | "java" | "kt" | "kts"
            | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "sh" | "bash" | "bat" | "cmd"
            | "ps1" | "sql" | "css" | "scss" | "html" | "htm" | "vue" | "svelte"
            | "rb" | "php" | "swift" | "scala" | "lua" | "r" | "m" | "pl" | "gradle"
            | "properties" | "diff" | "patch" | "svg" | "tex" | "bib" | "gitignore"
    )
}

/// 抽正文。返回 None = 这个类型暂时读不了（不是读失败，别混为一谈）。
pub fn extract_text(file: &DecodedFile) -> Option<String> {
    let ext = ext_of(&file.name);
    let text = if is_text_ext(&ext) || file.mime.starts_with("text/") {
        decode_text(&file.bytes)?
    } else {
        match ext.as_str() {
            "docx" => zip_texts(&file.bytes, |n| n == "word/document.xml", "w:t")?,
            "xlsx" => zip_texts(
                &file.bytes,
                |n| {
                    n == "xl/sharedStrings.xml"
                        || (n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml"))
                },
                "t",
            )?,
            "pptx" => zip_texts(
                &file.bytes,
                |n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml"),
                "a:t",
            )?,
            "pdf" => pdf_text(&file.bytes)?,
            _ => return None,
        }
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_chars(trimmed))
    }
}

fn decode_text(bytes: &[u8]) -> Option<String> {
    let bytes = bytes
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s.to_string()),
        // 国内 Windows 记事本 / CSV 常见 GBK：GB18030 向下兼容 GBK 与 GB2312。
        Err(_) => {
            let (cow, _, had_errors) = encoding_rs::GB18030.decode(bytes);
            if had_errors {
                None
            } else {
                Some(cow.into_owned())
            }
        }
    }
}

/// 把 ZIP 里选中条目的 XML 按 tag 抽文本，段落边界补换行。
fn zip_texts(bytes: &[u8], selector: fn(&str) -> bool, tag: &str) -> Option<String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok()?;
    // zip 9 的 file_names() 返回 ZipResult<Cow<str>>，不是 &str。
    let mut names: Vec<String> = archive
        .file_names()
        .filter_map(|n| n.ok())
        .filter(|n| selector(n.as_ref()))
        .map(|n| n.into_owned())
        .collect();
    names.sort();
    let mut out = String::new();
    for name in names {
        let mut xml = String::new();
        if let Ok(mut entry) = archive.by_name(&name) {
            let _ = entry.read_to_string(&mut xml);
        }
        if !xml.is_empty() {
            out.push_str(&tag_texts(&xml, tag));
            out.push('\n');
        }
    }
    if out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn tag_texts(xml: &str, tag: &str) -> String {
    let normalized = xml
        .replace("</w:p>", "\n")
        .replace("</a:p>", "\n")
        .replace("</row>", "\n");
    let open = format!("<{}", tag);
    let close = format!("</{}>", tag);
    let mut out = String::new();
    let mut rest = normalized.as_str();
    while let Some(pos) = rest.find(&open) {
        // 段落换行在标签之间的空白里，别丢掉。
        out.extend(rest[..pos].chars().filter(|c| *c == '\n'));
        let after = &rest[pos + open.len()..];
        let Some(gt) = after.find('>') else { break };
        let body = &after[gt + 1..];
        let Some(end) = body.find(&close) else { break };
        out.push_str(&xml_unescape(&body[..end]));
        rest = &body[end + close.len()..];
    }
    out
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// PDF：解 FlateDecode 流，抽 `(...) Tj` / `[...] TJ` 里的字符串字面量。
/// 中文 CID 字体常常解不出可读文字，所以只当 best-effort，并在 prompt 里标注。
fn pdf_text(bytes: &[u8]) -> Option<String> {
    let mut out = String::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let Some(rel) = find_bytes(&bytes[cursor..], b"stream") else {
            break;
        };
        let marker = cursor + rel;
        let mut start = marker + 6;
        while start < bytes.len() && (bytes[start] == b'\r' || bytes[start] == b'\n') {
            start += 1;
        }
        let Some(end_rel) = find_bytes(&bytes[start..], b"endstream") else {
            break;
        };
        let end = start + end_rel;
        let head_start = marker.saturating_sub(256);
        let is_flate = find_bytes(&bytes[head_start..marker], b"/FlateDecode").is_some();
        let raw = &bytes[start..end];
        let decoded = if is_flate {
            inflate(raw)
        } else {
            Some(raw.to_vec())
        };
        if let Some(data) = decoded {
            let piece = pdf_strings(&data);
            if !piece.is_empty() {
                out.push_str(&piece);
                out.push('\n');
            }
        }
        cursor = end + 9;
        if out.chars().count() > MAX_TEXT_CHARS * 2 {
            break;
        }
    }
    let cleaned = clean_pdf_lines(&out);
    if cleaned.trim().is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

fn inflate(raw: &[u8]) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    if flate2::read::ZlibDecoder::new(raw)
        .read_to_end(&mut buf)
        .is_ok()
        && !buf.is_empty()
    {
        return Some(buf);
    }
    buf.clear();
    // 有些 PDF 写的是裸 deflate（无 zlib 头）。
    if flate2::read::DeflateDecoder::new(raw)
        .read_to_end(&mut buf)
        .is_ok()
        && !buf.is_empty()
    {
        return Some(buf);
    }
    None
}

fn pdf_strings(data: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    while i < data.len() {
        if data[i] != b'(' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut depth = 1usize;
        let mut buf: Vec<u8> = Vec::new();
        while j < data.len() && depth > 0 {
            match data[j] {
                b'\\' => {
                    j += 1;
                    if j < data.len() {
                        buf.push(data[j]);
                        j += 1;
                    }
                }
                b'(' => {
                    depth += 1;
                    buf.push(b'(');
                    j += 1;
                }
                b')' => {
                    depth -= 1;
                    if depth > 0 {
                        buf.push(b')');
                    }
                    j += 1;
                }
                c => {
                    buf.push(c);
                    j += 1;
                }
            }
        }
        let s = String::from_utf8_lossy(&buf);
        let printable: String = s
            .chars()
            .filter(|c| !c.is_control() || *c == ' ' || *c == '\t')
            .collect();
        let trimmed = printable.trim();
        // 过滤二进制噪声：可打印字符占比太低的片段直接丢。
        let total = trimmed.chars().count();
        let readable = trimmed
            .chars()
            .filter(|c| c.is_ascii_graphic() || c.is_ascii_whitespace() || is_cjk(*c))
            .count();
        if total >= 2 && total > 0 && readable * 10 >= total * 8 {
            out.push_str(trimmed);
            out.push(' ');
        }
        i = j.max(i + 1);
    }
    out.trim().to_string()
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

fn clean_pdf_lines(s: &str) -> String {
    s.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_chars(s: &str) -> String {
    if s.chars().count() <= MAX_TEXT_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(MAX_TEXT_CHARS).collect();
    out.push_str("\n…[文件内容已截断]");
    out
}

/// 生成注入 user content 的文本块。模型看到的是「文件名 + 大小 + 类型 + 正文」，
/// 而不是一句空泛的「用户发送了文件」。
pub fn render_for_llm(b64: &str, name_hint: Option<&str>) -> String {
    let Some(file) = decode(b64, name_hint) else {
        return "用户发送了一个文件，但文件内容解码失败。请如实说明没能读到文件，不要编造内容。"
            .to_string();
    };
    let mut out = format!(
        "用户发送了一个文件：{}（{}，{}）。\n",
        file.name,
        file.size_label(),
        file.mime
    );
    match extract_text(&file) {
        Some(text) => {
            out.push_str("以下是服务端从文件中自动提取的正文（可能不完整，已按长度截断）：\n");
            out.push_str("--- 文件内容开始 ---\n");
            out.push_str(&text);
            out.push_str("\n--- 文件内容结束 ---\n");
            out.push_str("请基于上面的内容回答；若正文明显是乱码或缺页，如实说明，不要编造。\n");
        }
        None => {
            out.push_str("该文件类型暂不支持自动提取正文，你现在只能看到文件名、大小和类型。\n");
            out.push_str(
                "请如实告诉用户你无法直接读到文件内容，可以请他把关键内容贴成文字，不要编造文件内容。\n",
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_plain_base64_and_data_url() {
        let plain = decode("aGVsbG8=", Some("note.txt")).unwrap();
        assert_eq!(plain.bytes, b"hello");
        assert_eq!(plain.name, "note.txt");
        assert_eq!(plain.mime, "text/plain");
        let data = decode("data:text/csv;base64,YQ==", Some("a.csv")).unwrap();
        assert_eq!(data.bytes, b"a");
        assert_eq!(data.mime, "text/csv");
    }

    #[test]
    fn sanitizes_path_traversal() {
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name("C:\\tmp\\report.pdf"), "report.pdf");
        assert_eq!(sanitize_name(".."), "attachment");
    }

    #[test]
    fn extracts_utf8_and_gbk_text() {
        let f = DecodedFile {
            bytes: "你好，世界".as_bytes().to_vec(),
            name: "a.md".into(),
            mime: "text/plain".into(),
        };
        assert_eq!(extract_text(&f).unwrap(), "你好，世界");
        let (gbk, _, _) = encoding_rs::GBK.encode("中文内容");
        let f = DecodedFile {
            bytes: gbk.to_vec(),
            name: "a.txt".into(),
            mime: "text/plain".into(),
        };
        assert_eq!(extract_text(&f).unwrap(), "中文内容");
    }

    #[test]
    fn binary_file_reports_no_text() {
        let f = DecodedFile {
            bytes: vec![0u8, 1, 2, 3],
            name: "blob.bin".into(),
            mime: "application/octet-stream".into(),
        };
        assert!(extract_text(&f).is_none());
        let rendered = render_for_llm(
            &base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                [0u8, 1, 2, 3],
            ),
            Some("blob.bin"),
        );
        assert!(rendered.contains("暂不支持自动提取正文"));
    }

    #[test]
    fn xml_tag_extraction_keeps_paragraphs() {
        let xml = "<w:p><w:t>第一行</w:t></w:p><w:p><w:t>第二行</w:t></w:p>";
        assert_eq!(tag_texts(xml, "w:t"), "第一行\n第二行");
    }

    #[test]
    fn truncates_long_text_by_chars() {
        let long = "字".repeat(MAX_TEXT_CHARS + 100);
        let cut = truncate_chars(&long);
        assert!(cut.contains("[文件内容已截断]"));
        assert!(cut.chars().count() < MAX_TEXT_CHARS + 30);
    }
}
