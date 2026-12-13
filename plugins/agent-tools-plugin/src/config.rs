//! Runtime configuration for the generic agent tools.

use serde_json::Value;
use std::path::PathBuf;

pub const PLUGIN_NAME: &str = "agent-tools-plugin";

pub const DEFAULT_COMMAND_DENY: &[&str] = &[
    "format ",
    "diskpart",
    "shutdown",
    "reboot",
    "bcdedit",
    "reg delete",
    "reg add",
    "schtasks",
    "sc delete",
    "net user",
    "runas",
    "takeown",
    "icacls",
    "git push --force",
    "git reset --hard",
    "git clean",
    "rm -rf /",
    "del /s",
    "rd /s",
    "remove-item -recurse",
    "stop-process",
    "taskkill",
];

#[derive(Debug, Clone)]
pub struct AgentToolsConfig {
    pub workspace_root: PathBuf,
    pub shell_enabled: bool,
    pub shell_timeout_secs: u64,
    pub command_deny: Vec<String>,
    pub max_read_bytes: usize,
    pub max_write_bytes: usize,
    pub max_list_results: usize,
    pub max_grep_results: usize,
    pub max_grep_file_bytes: usize,
    pub max_output_chars: usize,
    pub max_command_output_bytes: usize,
    pub web_timeout_secs: u64,
    pub web_max_bytes: usize,
    pub web_max_chars: usize,
    pub web_proxy: String,
    pub allow_private_network: bool,
    pub search_url: String,
    pub todo_path: PathBuf,
}

impl AgentToolsConfig {
    pub fn from_value(value: &Value) -> Self {
        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let workspace_root = text(value, "workspace_root")
            .or_else(|| std::env::var("AGENT_TOOLS_WORKSPACE").ok())
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(current_dir);

        let todo_path = text(value, "todo_path")
            .map(PathBuf::from)
            .map(|path| {
                if path.is_absolute() {
                    path
                } else {
                    workspace_root.join(path)
                }
            })
            .unwrap_or_else(|| {
                workspace_root
                    .join("data")
                    .join("agent_tools")
                    .join("todos.json")
            });

        let command_deny = value
            .get("command_deny")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|item| item.trim().to_ascii_lowercase())
                    .filter(|item| !item.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| {
                DEFAULT_COMMAND_DENY
                    .iter()
                    .map(|item| item.to_string())
                    .collect()
            });

        Self {
            workspace_root,
            shell_enabled: boolean(value, "shell_enabled", false),
            shell_timeout_secs: integer(value, "shell_timeout_secs", 120, 1, 600) as u64,
            command_deny,
            max_read_bytes: integer(value, "max_read_bytes", 200_000, 1_024, 5_000_000),
            max_write_bytes: integer(value, "max_write_bytes", 2_000_000, 1_024, 10_000_000),
            max_list_results: integer(value, "max_list_results", 500, 10, 5_000),
            max_grep_results: integer(value, "max_grep_results", 200, 10, 2_000),
            max_grep_file_bytes: integer(
                value,
                "max_grep_file_bytes",
                2_000_000,
                1_024,
                20_000_000,
            ),
            max_output_chars: integer(value, "max_output_chars", 60_000, 1_000, 500_000),
            max_command_output_bytes: integer(
                value,
                "max_command_output_bytes",
                65_536,
                4_096,
                1_000_000,
            ),
            web_timeout_secs: integer(value, "web_timeout_secs", 20, 3, 120) as u64,
            web_max_bytes: integer(value, "web_max_bytes", 2_000_000, 65_536, 10_000_000),
            web_max_chars: integer(value, "web_max_chars", 60_000, 1_000, 500_000),
            web_proxy: text(value, "web_proxy").unwrap_or_default(),
            allow_private_network: boolean(value, "allow_private_network", false),
            search_url: text(value, "search_url")
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| "https://www.bing.com/search".to_string()),
            todo_path,
        }
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn boolean(value: &Value, key: &str, default: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn integer(value: &Value, key: &str, default: usize, min: usize, max: usize) -> usize {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
        .clamp(min, max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_are_safe() {
        let config = AgentToolsConfig::from_value(&json!({}));
        assert!(!config.shell_enabled);
        assert!(!config.allow_private_network);
        assert!(!config.command_deny.is_empty());
        assert_eq!(config.max_grep_results, 200);
    }

    #[test]
    fn explicit_empty_deny_list_is_respected() {
        let config = AgentToolsConfig::from_value(&json!({"command_deny": []}));
        assert!(config.command_deny.is_empty());
    }

    #[test]
    fn relative_todo_path_is_workspace_scoped() {
        let config = AgentToolsConfig::from_value(&json!({
            "workspace_root": "C:/work",
            "todo_path": "state/todos.json"
        }));
        assert_eq!(config.todo_path, PathBuf::from("C:/work/state/todos.json"));
    }

    #[test]
    fn numeric_values_are_clamped() {
        let config = AgentToolsConfig::from_value(&json!({
            "max_read_bytes": 1,
            "max_grep_results": 999999,
            "shell_timeout_secs": 0
        }));
        assert_eq!(config.max_read_bytes, 1_024);
        assert_eq!(config.max_grep_results, 2_000);
        assert_eq!(config.shell_timeout_secs, 1);
    }
}
