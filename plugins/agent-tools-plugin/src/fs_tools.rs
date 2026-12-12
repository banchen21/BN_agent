//! File read/write/search tools.

use crate::{clip_chars, Shared};
use globset::GlobBuilder;
use plugin_interface::*;
use regex::RegexBuilder;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "target",
    "node_modules",
    ".venv",
    ".venv-call",
    "embed-venv",
    "build",
    "dist",
    ".gradle",
    ".idea",
    "__pycache__",
    ".cache",
    "temp_images",
    "logs",
];

#[derive(Debug, Clone)]
struct EntryInfo {
    path: PathBuf,
    is_dir: bool,
    size: u64,
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn arg_usize(args: &Value, key: &str, default: usize, min: usize, max: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
        .clamp(min, max)
}

fn compile_glob(pattern: Option<&str>) -> Result<Option<globset::GlobMatcher>, String> {
    let Some(pattern) = pattern else {
        return Ok(None);
    };
    let glob = GlobBuilder::new(pattern)
        .literal_separator(false)
        .backslash_escape(true)
        .build()
        .map_err(|error| format!("invalid glob '{pattern}': {error}"))?;
    Ok(Some(glob.compile_matcher()))
}

fn matches_glob(matcher: Option<&globset::GlobMatcher>, relative: &str, name: &str) -> bool {
    matcher
        .map(|matcher| matcher.is_match(relative) || matcher.is_match(name))
        .unwrap_or(true)
}

fn is_ignored_dir(name: &str, include_ignored: bool) -> bool {
    !include_ignored && IGNORED_DIRS.contains(&name)
}

fn read_limited(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let file =
        fs::File::open(path).map_err(|error| format!("open {}: {}", path.display(), error))?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read {}: {}", path.display(), error))?;
    Ok(bytes)
}

fn decode_text(path: &Path, bytes: Vec<u8>, max_bytes: usize) -> Result<(String, bool), String> {
    let truncated = bytes.len() > max_bytes;
    let bytes = if truncated {
        bytes[..max_bytes].to_vec()
    } else {
        bytes
    };
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return Err(format!("{} looks like a binary file", path.display()));
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

#[allow(clippy::too_many_arguments)]
fn walk_entries(
    base: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    include_ignored: bool,
    matcher: Option<&globset::GlobMatcher>,
    files_only: bool,
    limit: usize,
    out: &mut Vec<EntryInfo>,
) -> Result<bool, String> {
    if out.len() >= limit {
        return Ok(true);
    }
    let entries =
        fs::read_dir(dir).map_err(|error| format!("list {}: {}", dir.display(), error))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("list {}: {}", dir.display(), error))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("stat {}: {}", entry.path().display(), error))?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let is_dir = file_type.is_dir();
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_dir && is_ignored_dir(&name, include_ignored) {
            continue;
        }
        let relative = path
            .strip_prefix(base)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if !is_dir && matches_glob(matcher, &relative, &name) {
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            out.push(EntryInfo {
                path: path.clone(),
                is_dir: false,
                size,
            });
            if out.len() >= limit {
                return Ok(true);
            }
        } else if is_dir && !files_only && matches_glob(matcher, &relative, &name) {
            let size = 0;
            out.push(EntryInfo {
                path: path.clone(),
                is_dir: true,
                size,
            });
            if out.len() >= limit {
                return Ok(true);
            }
        }
        if is_dir
            && depth < max_depth
            && walk_entries(
                base,
                &path,
                depth + 1,
                max_depth,
                include_ignored,
                matcher,
                files_only,
                limit,
                out,
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn render_entries(
    shared: &Shared,
    entries: &[EntryInfo],
    truncated: bool,
    max_chars: usize,
) -> String {
    let mut text = String::new();
    for entry in entries {
        let relative = shared.workspace.relative(&entry.path);
        if entry.is_dir {
            text.push_str(&format!("dir  {relative}/\n"));
        } else {
            text.push_str(&format!("file {}  {relative}\n", entry.size));
        }
    }
    if entries.is_empty() {
        text.push_str("(no matching entries)");
    }
    if truncated {
        text.push_str("\n… (results truncated)");
    }
    clip_chars(&text, max_chars)
}

pub struct ReadFileTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for ReadFileTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "read_file".into(),
            description: "Read a UTF-8 text file under the configured workspace. Use start_line/end_line for a line range (1-based, inclusive). Paths cannot escape the workspace.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative or absolute path"},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 1},
                    "max_bytes": {"type": "integer", "minimum": 1024, "maximum": 5000000}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let Some(raw_path) = arg_str(args, "path") else {
            return ToolResult::err("missing parameter: path");
        };
        let path = match self.shared.workspace.resolve(raw_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::err(&error),
        };
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => return ToolResult::err(&format!("stat {}: {}", path.display(), error)),
        };
        if !meta.is_file() {
            return ToolResult::err(&format!("not a regular file: {}", path.display()));
        }
        let max_bytes = arg_usize(
            args,
            "max_bytes",
            self.shared.config.max_read_bytes,
            1_024,
            self.shared.config.max_read_bytes,
        );
        let bytes = match read_limited(&path, max_bytes) {
            Ok(bytes) => bytes,
            Err(error) => return ToolResult::err(&error),
        };
        let (text, truncated) = match decode_text(&path, bytes, max_bytes) {
            Ok(text) => text,
            Err(error) => return ToolResult::err(&error),
        };
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let start = args
            .get("start_line")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(1);
        let end = args
            .get("end_line")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(total);
        if start > total && total > 0 {
            return ToolResult::err(&format!(
                "start_line {start} is beyond end of file ({total} lines)"
            ));
        }
        let end = end.clamp(start, total.max(start));
        let body = if total == 0 {
            String::new()
        } else {
            lines[start.saturating_sub(1)..end].join("\n")
        };
        let mut output = format!(
            "path: {}\nlines: {}-{} / {}\n---\n{}",
            self.shared.workspace.relative(&path),
            if total == 0 { 0 } else { start },
            end,
            total,
            body
        );
        if truncated {
            output.push_str("\n… (file truncated at max_bytes)");
        }
        ToolResult::ok(&clip_chars(&output, self.shared.config.max_output_chars))
    }
}

pub struct WriteFileTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for WriteFileTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "write_file".into(),
            description: "Write a text file under the configured workspace. mode=overwrite replaces the file, append adds to it, create_new fails if it already exists. Parent directories are created by default.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                    "mode": {
                        "type": "string",
                        "enum": ["overwrite", "append", "create_new"],
                        "default": "overwrite"
                    },
                    "create_parents": {"type": "boolean", "default": true}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let Some(raw_path) = arg_str(args, "path") else {
            return ToolResult::err("missing parameter: path");
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return ToolResult::err("missing string parameter: content");
        };
        if content.len() > self.shared.config.max_write_bytes {
            return ToolResult::err(&format!(
                "content exceeds max_write_bytes ({})",
                self.shared.config.max_write_bytes
            ));
        }
        let path = match self.shared.workspace.resolve(raw_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::err(&error),
        };
        if arg_bool(args, "create_parents", true) {
            if let Some(parent) = path.parent() {
                if let Err(error) = fs::create_dir_all(parent) {
                    return ToolResult::err(&format!(
                        "create parent {}: {}",
                        parent.display(),
                        error
                    ));
                }
            }
        }
        let mode = arg_str(args, "mode").unwrap_or("overwrite");
        let result = match mode {
            "overwrite" => fs::write(&path, content.as_bytes()),
            "append" => fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| file.write_all(content.as_bytes())),
            "create_new" => fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut file| file.write_all(content.as_bytes())),
            other => return ToolResult::err(&format!("unknown write mode: {other}")),
        };
        match result {
            Ok(()) => ToolResult::ok(&format!(
                "wrote {} bytes to {} (mode={mode})",
                content.len(),
                self.shared.workspace.relative(&path)
            )),
            Err(error) => ToolResult::err(&format!("write {}: {}", path.display(), error)),
        }
    }
}

pub struct EditFileTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for EditFileTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "edit_file".into(),
            description: "Replace an exact text block in a UTF-8 file. By default the old_text must occur exactly once; set replace_all=true to replace every occurrence. Read the file first and keep edits narrow.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"},
                    "replace_all": {"type": "boolean", "default": false}
                },
                "required": ["path", "old_text", "new_text"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let Some(raw_path) = arg_str(args, "path") else {
            return ToolResult::err("missing parameter: path");
        };
        let Some(old_text) = args.get("old_text").and_then(Value::as_str) else {
            return ToolResult::err("missing string parameter: old_text");
        };
        let Some(new_text) = args.get("new_text").and_then(Value::as_str) else {
            return ToolResult::err("missing string parameter: new_text");
        };
        if old_text.is_empty() {
            return ToolResult::err("old_text must not be empty");
        }
        let path = match self.shared.workspace.resolve(raw_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::err(&error),
        };
        let bytes = match read_limited(&path, self.shared.config.max_write_bytes) {
            Ok(bytes) => bytes,
            Err(error) => return ToolResult::err(&error),
        };
        let (content, truncated) =
            match decode_text(&path, bytes, self.shared.config.max_write_bytes) {
                Ok(text) => text,
                Err(error) => return ToolResult::err(&error),
            };
        if truncated {
            return ToolResult::err(&format!(
                "file exceeds max_write_bytes ({}), refusing to edit a truncated file",
                self.shared.config.max_write_bytes
            ));
        }
        let occurrences = content.matches(old_text).count();
        if occurrences == 0 {
            return ToolResult::err("old_text was not found in the file");
        }
        if occurrences > 1 && !arg_bool(args, "replace_all", false) {
            return ToolResult::err(&format!(
                "old_text occurs {occurrences} times; set replace_all=true or make the block more specific"
            ));
        }
        let updated = if arg_bool(args, "replace_all", false) {
            content.replace(old_text, new_text)
        } else {
            content.replacen(old_text, new_text, 1)
        };
        if updated.len() > self.shared.config.max_write_bytes {
            return ToolResult::err(&format!(
                "result exceeds max_write_bytes ({})",
                self.shared.config.max_write_bytes
            ));
        }
        match fs::write(&path, updated.as_bytes()) {
            Ok(()) => ToolResult::ok(&format!(
                "replaced {occurrences} occurrence(s) in {}",
                self.shared.workspace.relative(&path)
            )),
            Err(error) => ToolResult::err(&format!("write {}: {}", path.display(), error)),
        }
    }
}

pub struct ListFilesTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for ListFilesTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "list_files".into(),
            description: "List files and directories under the workspace. Use pattern for a glob such as '*.rs', 'src/**/*.rs' or 'Cargo.*'. Common build/cache directories are skipped unless include_ignored=true.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "default": "."},
                    "recursive": {"type": "boolean", "default": false},
                    "pattern": {"type": "string"},
                    "max_depth": {"type": "integer", "minimum": 1, "maximum": 32},
                    "include_ignored": {"type": "boolean", "default": false},
                    "max_results": {"type": "integer", "minimum": 10, "maximum": 5000}
                },
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let raw_path = arg_str(args, "path").unwrap_or(".");
        let path = match self.shared.workspace.resolve(raw_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::err(&error),
        };
        let recursive = arg_bool(args, "recursive", false);
        let max_depth = if recursive {
            arg_usize(args, "max_depth", 12, 1, 32)
        } else {
            0
        };
        let include_ignored = arg_bool(args, "include_ignored", false);
        let max_results = arg_usize(
            args,
            "max_results",
            self.shared.config.max_list_results,
            10,
            5_000,
        );
        let matcher = match compile_glob(arg_str(args, "pattern")) {
            Ok(matcher) => matcher,
            Err(error) => return ToolResult::err(&error),
        };

        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => return ToolResult::err(&format!("stat {}: {}", path.display(), error)),
        };
        if meta.is_file() {
            let entries = vec![EntryInfo {
                path,
                is_dir: false,
                size: meta.len(),
            }];
            return ToolResult::ok(&render_entries(
                &self.shared,
                &entries,
                false,
                self.shared.config.max_output_chars,
            ));
        }
        if !meta.is_dir() {
            return ToolResult::err(&format!("not a directory: {}", path.display()));
        }
        let mut entries = Vec::new();
        let truncated = match walk_entries(
            self.shared.workspace.root(),
            &path,
            0,
            max_depth,
            include_ignored,
            matcher.as_ref(),
            false,
            max_results,
            &mut entries,
        ) {
            Ok(truncated) => truncated,
            Err(error) => return ToolResult::err(&error),
        };
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        ToolResult::ok(&render_entries(
            &self.shared,
            &entries,
            truncated,
            self.shared.config.max_output_chars,
        ))
    }
}

pub struct GrepTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for GrepTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "grep".into(),
            description: "Search text files under the workspace with a regular expression (or fixed string). Returns path:line:column and the matching line. Use pattern to restrict paths with a glob.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression, or literal text when fixed_strings=true"},
                    "path": {"type": "string", "default": "."},
                    "glob": {"type": "string", "description": "Optional path glob, e.g. 'src/**/*.rs'"},
                    "case_sensitive": {"type": "boolean", "default": false},
                    "fixed_strings": {"type": "boolean", "default": false},
                    "max_results": {"type": "integer", "minimum": 10, "maximum": 2000}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let Some(pattern) = arg_str(args, "pattern") else {
            return ToolResult::err("missing parameter: pattern");
        };
        let path_raw = arg_str(args, "path").unwrap_or(".");
        let path = match self.shared.workspace.resolve(path_raw) {
            Ok(path) => path,
            Err(error) => return ToolResult::err(&error),
        };
        let case_sensitive = arg_bool(args, "case_sensitive", false);
        let fixed_strings = arg_bool(args, "fixed_strings", false);
        let regex_pattern = if fixed_strings {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };
        let regex = match RegexBuilder::new(&regex_pattern)
            .case_insensitive(!case_sensitive)
            .build()
        {
            Ok(regex) => regex,
            Err(error) => return ToolResult::err(&format!("invalid regex: {error}")),
        };
        let matcher = match compile_glob(arg_str(args, "glob")) {
            Ok(matcher) => matcher,
            Err(error) => return ToolResult::err(&error),
        };
        let max_results = arg_usize(
            args,
            "max_results",
            self.shared.config.max_grep_results,
            10,
            2_000,
        );

        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => return ToolResult::err(&format!("stat {}: {}", path.display(), error)),
        };
        let files = if meta.is_file() {
            vec![path]
        } else if meta.is_dir() {
            let mut entries = Vec::new();
            if let Err(error) = walk_entries(
                self.shared.workspace.root(),
                &path,
                0,
                32,
                false,
                matcher.as_ref(),
                true,
                10_000,
                &mut entries,
            ) {
                return ToolResult::err(&error);
            }
            entries
                .into_iter()
                .map(|entry| entry.path)
                .collect::<Vec<_>>()
        } else {
            return ToolResult::err(&format!("not a file or directory: {}", path.display()));
        };

        let mut output = String::new();
        let mut hits = 0usize;
        for file in files {
            if hits >= max_results {
                break;
            }
            let meta = match fs::metadata(&file) {
                Ok(meta) if meta.is_file() => meta,
                _ => continue,
            };
            if meta.len() as usize > self.shared.config.max_grep_file_bytes {
                continue;
            }
            let bytes = match read_limited(&file, self.shared.config.max_grep_file_bytes) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            if bytes.iter().take(8192).any(|byte| *byte == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let relative = self.shared.workspace.relative(&file);
            for (line_index, line) in text.lines().enumerate() {
                let Some(found) = regex.find(line) else {
                    continue;
                };
                output.push_str(&format!(
                    "{}:{}:{}: {}\n",
                    relative,
                    line_index + 1,
                    found.start() + 1,
                    line.trim_end()
                ));
                hits += 1;
                if hits >= max_results {
                    break;
                }
            }
        }
        if output.is_empty() {
            return ToolResult::ok("(no matches)");
        }
        if hits >= max_results {
            output.push_str("… (results truncated)\n");
        }
        ToolResult::ok(&clip_chars(&output, self.shared.config.max_output_chars))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentToolsConfig;
    use crate::Workspace;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "bn-agent-tools-fs-{}-{}-{}",
            tag,
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    fn config_for(root: &Path) -> AgentToolsConfig {
        AgentToolsConfig::from_value(&serde_json::json!({
            "workspace_root": root
        }))
    }

    #[test]
    fn write_read_edit_roundtrip() {
        let root = temp_dir("roundtrip");
        let config = config_for(&root);
        let shared = Arc::new(crate::Shared::new(config));

        let write = WriteFileTool {
            shared: shared.clone(),
        };
        let read = ReadFileTool {
            shared: shared.clone(),
        };
        let edit = EditFileTool {
            shared: shared.clone(),
        };

        let result = write.execute(&serde_json::json!({
            "path": "src/lib.rs",
            "content": "fn main() {}\n",
            "mode": "create_new"
        }));
        assert!(result.success, "{result:?}");

        let result = read.execute(&serde_json::json!({"path": "src/lib.rs"}));
        assert!(result.success, "{result:?}");
        assert!(result.content.contains("fn main"), "{}", result.content);

        let result = edit.execute(&serde_json::json!({
            "path": "src/lib.rs",
            "old_text": "main",
            "new_text": "run"
        }));
        assert!(result.success, "{result:?}");

        let content = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert_eq!(content, "fn run() {}\n");
    }

    #[test]
    fn list_and_grep_skip_targets() {
        let root = temp_dir("search");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("src/main.rs"), "fn hello() {}\n").unwrap();
        fs::write(root.join("target/generated.rs"), "fn hello() {}\n").unwrap();
        let shared = Arc::new(crate::Shared::new(config_for(&root)));

        let list = ListFilesTool {
            shared: shared.clone(),
        };
        let result = list.execute(&serde_json::json!({
            "recursive": true,
            "pattern": "*.rs"
        }));
        assert!(result.success, "{result:?}");
        assert!(result.content.contains("src/main.rs"), "{}", result.content);
        assert!(
            !result.content.contains("target/generated.rs"),
            "{}",
            result.content
        );

        let grep = GrepTool { shared };
        let result = grep.execute(&serde_json::json!({
            "pattern": "hello",
            "glob": "*.rs"
        }));
        assert!(result.success, "{result:?}");
        assert!(
            result.content.contains("src/main.rs:1:4"),
            "{}",
            result.content
        );
        assert!(
            !result.content.contains("target/generated.rs"),
            "{}",
            result.content
        );
    }

    #[test]
    fn path_escape_is_rejected() {
        let root = temp_dir("path");
        let shared = Arc::new(crate::Shared::new(config_for(&root)));
        let read = ReadFileTool { shared };
        let result = read.execute(&serde_json::json!({"path": "../../outside"}));
        assert!(!result.success);
    }

    #[test]
    fn edit_requires_unique_match_by_default() {
        let root = temp_dir("edit");
        let shared = Arc::new(crate::Shared::new(config_for(&root)));
        fs::write(root.join("a.txt"), "x x\n").unwrap();
        let edit = EditFileTool { shared };
        let result = edit.execute(&serde_json::json!({
            "path": "a.txt",
            "old_text": "x",
            "new_text": "y"
        }));
        assert!(!result.success);
        assert!(result.error.unwrap().contains("replace_all"));
    }

    #[test]
    fn workspace_is_exported_from_crate() {
        let root = temp_dir("workspace");
        let workspace = Workspace::new(&root).unwrap();
        assert_eq!(workspace.root(), root);
    }
}
