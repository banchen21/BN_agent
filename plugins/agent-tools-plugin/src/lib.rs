//! agent-tools-plugin — general-purpose tools for the BN Agent.
//!
//! Tools:
//! - read_file / write_file / edit_file / list_files / grep
//! - web_fetch / web_search
//! - todo_write / todo_read
//! - run_command (only when explicitly enabled)
//!
//! The file tools are confined to `workspace_root`. The shell tool is off by
//! default and additionally rejects a configurable list of high-risk patterns.

mod command_tool;
mod config;
mod fs_tools;
mod path_guard;
mod todo_tool;
mod web_tools;

use command_tool::RunCommandTool;
pub(crate) use config::{AgentToolsConfig, PLUGIN_NAME};
use fs_tools::{EditFileTool, GrepTool, ListFilesTool, ReadFileTool, WriteFileTool};
pub(crate) use path_guard::Workspace;
use plugin_interface::*;
use std::sync::Arc;
use todo_tool::{TodoReadTool, TodoStore, TodoWriteTool};
use web_tools::{WebFetchTool, WebSearchTool};

pub(crate) struct Shared {
    pub(crate) config: AgentToolsConfig,
    pub(crate) workspace: Workspace,
    pub(crate) todos: TodoStore,
}

impl Shared {
    #[cfg(test)]
    pub(crate) fn new(config: AgentToolsConfig) -> Self {
        let workspace = Workspace::new(&config.workspace_root)
            .expect("test workspace must be a valid directory");
        let todos = TodoStore::new(config.todo_path.clone());
        Self {
            config,
            workspace,
            todos,
        }
    }
}

pub(crate) fn clip_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(24).max(1);
    format!(
        "{}… (truncated {} chars)",
        text.chars().take(keep).collect::<String>(),
        total - keep
    )
}

struct AgentToolsPlugin {
    info: PluginInfo,
    shared: Option<Arc<Shared>>,
}

impl AgentToolsPlugin {
    fn new() -> Self {
        Self {
            info: PluginInfo {
                name: PLUGIN_NAME.into(),
                version: "0.1.0".into(),
                description: "基础 Agent 工具：文件读写/检索、网页访问、任务清单与受控命令执行"
                    .into(),
                author: "BN_agent".into(),
                min_host_version: "0.1.0".into(),
            },
            shared: None,
        }
    }
}

impl Plugin for AgentToolsPlugin {
    fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    fn start(&mut self, ctx: PluginContext) -> Result<(), Box<dyn std::error::Error>> {
        self.shared = None;
        let config = AgentToolsConfig::from_value(&ctx.config);
        let workspace = Workspace::new(&config.workspace_root)?;
        let todos = TodoStore::new(config.todo_path.clone());
        let shared = Arc::new(Shared {
            config,
            workspace,
            todos,
        });
        let registry = ctx
            .tool_registry
            .as_ref()
            .ok_or("tool registry is unavailable")?;

        let tools: Vec<Arc<dyn ToolExecutor>> = vec![
            Arc::new(ReadFileTool {
                shared: shared.clone(),
            }),
            Arc::new(WriteFileTool {
                shared: shared.clone(),
            }),
            Arc::new(EditFileTool {
                shared: shared.clone(),
            }),
            Arc::new(ListFilesTool {
                shared: shared.clone(),
            }),
            Arc::new(GrepTool {
                shared: shared.clone(),
            }),
            Arc::new(WebFetchTool {
                shared: shared.clone(),
            }),
            Arc::new(WebSearchTool {
                shared: shared.clone(),
            }),
            Arc::new(TodoWriteTool {
                shared: shared.clone(),
            }),
            Arc::new(TodoReadTool {
                shared: shared.clone(),
            }),
        ];
        for tool in &tools {
            registry.lock().register(tool.clone());
        }

        if shared.config.shell_enabled {
            registry.lock().register(Arc::new(RunCommandTool {
                shared: shared.clone(),
            }));
        }

        let count = tools.len() + if shared.config.shell_enabled { 1 } else { 0 };
        ctx.logger.info(format!(
            "registered {count} tools; workspace={} shell={}",
            shared.workspace.root().display(),
            shared.config.shell_enabled
        ));
        self.shared = Some(shared);
        Ok(())
    }

    fn stop(&mut self) {
        self.shared = None;
    }

    fn snapshot_for_peer(&self, peer_id: &str) -> Option<String> {
        let shared = self.shared.as_ref()?;
        todo_tool::snapshot_for_peer(shared, peer_id)
    }

    fn config_schema(&self) -> Option<PluginConfigSchema> {
        serde_json::from_str::<PluginConfigSchema>(include_str!("../config_schema.json")).ok()
    }
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_create() -> Box<dyn Plugin> {
    Box::new(AgentToolsPlugin::new())
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn plugin_destroy(_plugin: Box<dyn Plugin>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "bn-agent-tools-plugin-{}-{}-{}",
            tag,
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn config_schema_covers_core_fields() {
        let schema = AgentToolsPlugin::new().config_schema().expect("schema");
        for field in [
            "workspace_root",
            "shell_enabled",
            "command_deny",
            "todo_path",
        ] {
            assert!(schema.fields.contains_key(field), "missing {field}");
        }
    }

    #[actix_rt::test]
    async fn registers_file_web_and_todo_tools_by_default() {
        let dir = temp_dir("default");
        let mut ctx = PluginContext::for_test(PLUGIN_NAME);
        ctx.config = serde_json::json!({"workspace_root": dir});
        let mut plugin = AgentToolsPlugin::new();
        let registry = ctx.tool_registry.clone().unwrap();
        plugin.start(ctx).unwrap();

        let names: Vec<String> = registry
            .lock()
            .all_defs()
            .into_iter()
            .map(|def| def.name)
            .collect();
        for tool in [
            "read_file",
            "write_file",
            "edit_file",
            "list_files",
            "grep",
            "web_fetch",
            "web_search",
            "todo_write",
            "todo_read",
        ] {
            assert!(names.iter().any(|name| name == tool), "missing {tool}");
        }
        assert!(!names.iter().any(|name| name == "run_command"));
        plugin.stop();
    }

    #[actix_rt::test]
    async fn shell_tool_appears_only_when_enabled() {
        let dir = temp_dir("shell");
        let mut ctx = PluginContext::for_test(PLUGIN_NAME);
        ctx.config = serde_json::json!({
            "workspace_root": dir,
            "shell_enabled": true
        });
        let mut plugin = AgentToolsPlugin::new();
        let registry = ctx.tool_registry.clone().unwrap();
        plugin.start(ctx).unwrap();
        let names: Vec<String> = registry
            .lock()
            .all_defs()
            .into_iter()
            .map(|def| def.name)
            .collect();
        assert!(names.iter().any(|name| name == "run_command"));
        plugin.stop();
    }
}
