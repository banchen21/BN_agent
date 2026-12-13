//! Peer-scoped task list persisted as JSON.

use crate::Shared;
use plugin_interface::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

const MAX_ITEMS: usize = 50;
const MAX_CONTENT_CHARS: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TodoItem {
    pub content: String,
    pub status: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TodoFile {
    #[serde(default)]
    peers: HashMap<String, Vec<TodoItem>>,
}

pub struct TodoStore {
    path: PathBuf,
    state: Mutex<TodoFile>,
}

impl TodoStore {
    pub fn new(path: PathBuf) -> Self {
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<TodoFile>(&text).ok())
            .unwrap_or_default();
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    pub fn list(&self, peer: &str) -> Vec<TodoItem> {
        let state = self.state.lock();
        state.peers.get(peer).cloned().unwrap_or_default()
    }

    pub fn replace(&self, peer: &str, items: Vec<TodoItem>) -> Result<Vec<TodoItem>, String> {
        let mut state = self.state.lock();
        if items.is_empty() {
            state.peers.remove(peer);
        } else {
            state.peers.insert(peer.to_string(), items.clone());
        }
        self.persist(&state)?;
        Ok(items)
    }

    fn persist(&self, state: &TodoFile) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("create todo dir {}: {}", parent.display(), error))?;
        }
        let text = serde_json::to_string_pretty(state)
            .map_err(|error| format!("serialize todos: {error}"))?;
        std::fs::write(&self.path, text)
            .map_err(|error| format!("write todo file {}: {}", self.path.display(), error))
    }
}

pub fn peer_key(ctx: &ToolContext) -> String {
    ctx.peer().unwrap_or("shared").to_string()
}

fn render(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "(empty task list)".to_string();
    }
    items
        .iter()
        .map(|item| {
            let mark = match item.status.as_str() {
                "completed" => "x",
                "in_progress" => "~",
                _ => " ",
            };
            format!("[{mark}] {}", item.content)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_items(args: &Value) -> Result<Vec<TodoItem>, String> {
    let items = args
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing array parameter: items".to_string())?;
    if items.len() > MAX_ITEMS {
        return Err(format!("too many todo items (max {MAX_ITEMS})"));
    }
    let mut parsed = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|content| !content.is_empty())
            .ok_or_else(|| format!("items[{index}].content must be a non-empty string"))?;
        if content.chars().count() > MAX_CONTENT_CHARS {
            return Err(format!(
                "items[{index}].content exceeds {MAX_CONTENT_CHARS} chars"
            ));
        }
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .trim();
        if !matches!(status, "pending" | "in_progress" | "completed") {
            return Err(format!(
                "items[{index}].status must be pending, in_progress or completed"
            ));
        }
        parsed.push(TodoItem {
            content: content.to_string(),
            status: status.to_string(),
        });
    }
    Ok(parsed)
}

pub struct TodoWriteTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for TodoWriteTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "todo_write".into(),
            description: "Replace the current peer's task list. Use this for multi-step work: keep items concrete, mark one item in_progress while working, and mark it completed when done. Passing an empty items array clears the list.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "maxItems": MAX_ITEMS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string", "maxLength": MAX_CONTENT_CHARS},
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed"],
                                    "default": "pending"
                                }
                            },
                            "required": ["content"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["items"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        self.execute_with_ctx(args, &ToolContext::default())
    }

    fn execute_with_ctx(&self, args: &Value, ctx: &ToolContext) -> ToolResult {
        let items = match parse_items(args) {
            Ok(items) => items,
            Err(error) => return ToolResult::err(&error),
        };
        match self.shared.todos.replace(&peer_key(ctx), items) {
            Ok(items) => ToolResult::ok(&render(&items)),
            Err(error) => ToolResult::err(&error),
        }
    }
}

pub struct TodoReadTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for TodoReadTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| ToolDef {
            name: "todo_read".into(),
            description: "Read the current peer's task list.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        self.execute_with_ctx(args, &ToolContext::default())
    }

    fn execute_with_ctx(&self, _args: &Value, ctx: &ToolContext) -> ToolResult {
        let items = self.shared.todos.list(&peer_key(ctx));
        ToolResult::ok(&render(&items))
    }
}

pub fn snapshot_for_peer(shared: &Shared, peer: &str) -> Option<String> {
    let items = shared.todos.list(peer);
    if items.is_empty() {
        return None;
    }
    let mut text = String::from("【任务清单】\n");
    for item in items.iter().take(20) {
        let mark = match item.status.as_str() {
            "completed" => "x",
            "in_progress" => "~",
            _ => " ",
        };
        text.push_str(&format!("[{mark}] {}\n", item.content));
    }
    if items.len() > 20 {
        text.push_str(&format!("…（另有 {} 项）", items.len() - 20));
    }
    Some(text.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "bn-agent-tools-todo-{}-{}-{}.json",
            tag,
            std::process::id(),
            seq
        ))
    }

    #[test]
    fn replace_and_reload_are_peer_scoped() {
        let path = temp_path("roundtrip");
        let store = TodoStore::new(path.clone());
        store
            .replace(
                "android:alice",
                vec![TodoItem {
                    content: "build".into(),
                    status: "in_progress".into(),
                }],
            )
            .unwrap();
        store
            .replace(
                "web:bob",
                vec![TodoItem {
                    content: "docs".into(),
                    status: "pending".into(),
                }],
            )
            .unwrap();

        let reloaded = TodoStore::new(path.clone());
        assert_eq!(reloaded.list("android:alice")[0].content, "build");
        assert_eq!(reloaded.list("web:bob")[0].content, "docs");
        assert!(reloaded.list("nobody").is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn parse_rejects_bad_status() {
        let error = parse_items(&serde_json::json!({
            "items": [{"content": "x", "status": "done"}]
        }))
        .unwrap_err();
        assert!(error.contains("status"));
    }

    #[test]
    fn render_uses_stable_marks() {
        let text = render(&[
            TodoItem {
                content: "a".into(),
                status: "pending".into(),
            },
            TodoItem {
                content: "b".into(),
                status: "in_progress".into(),
            },
            TodoItem {
                content: "c".into(),
                status: "completed".into(),
            },
        ]);
        assert_eq!(text, "[ ] a\n[~] b\n[x] c");
    }
}
