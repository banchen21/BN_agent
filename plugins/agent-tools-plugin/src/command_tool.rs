//! Controlled host command execution.

use crate::{clip_chars, Shared};
use plugin_interface::*;
use serde_json::Value;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

struct CommandOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    duration_ms: u128,
    truncated: bool,
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn arg_usize(args: &Value, key: &str, default: usize, min: usize, max: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
        .clamp(min, max)
}

fn denied_reason(command: &str, deny: &[String]) -> Option<String> {
    let lower = command.to_ascii_lowercase();
    deny.iter()
        .find(|pattern| !pattern.is_empty() && lower.contains(pattern.as_str()))
        .cloned()
}

#[cfg(windows)]
fn make_command(command: &str, cwd: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        command,
    ])
    .current_dir(cwd)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    cmd.creation_flags(0x08000000);
    cmd
}

#[cfg(not(windows))]
fn make_command(command: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-lc", command])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn read_limited<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if output.len() < limit {
                    let remaining = limit - output.len();
                    output.extend_from_slice(&buffer[..read.min(remaining)]);
                }
                if output.len() >= limit {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (output, truncated)
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<(Option<i32>, bool), String> {
    let started = Instant::now();
    loop {
        match child
            .try_wait()
            .map_err(|error| format!("wait command: {error}"))?
        {
            Some(status) => return Ok((status.code(), false)),
            None if started.elapsed() >= timeout => {
                let _ = child.kill();
                let status = child
                    .wait()
                    .map_err(|error| format!("wait after timeout: {error}"))?;
                return Ok((status.code(), true));
            }
            None => thread::sleep(Duration::from_millis(25)),
        }
    }
}

fn run_shell(
    command: &str,
    cwd: &Path,
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<CommandOutput, String> {
    let started = Instant::now();
    let mut child = make_command(command, cwd)
        .spawn()
        .map_err(|error| format!("spawn command: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "command stdout unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "command stderr unavailable".to_string())?;
    let stdout_thread = thread::spawn(move || read_limited(stdout, max_bytes));
    let stderr_thread = thread::spawn(move || read_limited(stderr, max_bytes));
    let (code, timed_out) = wait_with_timeout(&mut child, Duration::from_secs(timeout_secs))?;
    let (stdout, stdout_truncated) = stdout_thread.join().unwrap_or_else(|_| (Vec::new(), true));
    let (stderr, stderr_truncated) = stderr_thread.join().unwrap_or_else(|_| (Vec::new(), true));
    Ok(CommandOutput {
        code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        timed_out,
        duration_ms: started.elapsed().as_millis(),
        truncated: stdout_truncated || stderr_truncated,
    })
}

pub struct RunCommandTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for RunCommandTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "run_command".into(),
            description: "Run a host command in the configured workspace with a timeout and bounded output. Use it for builds, tests, and read-only diagnostics; use read_file/write_file/edit_file for file operations. confirm must be true. High-risk command patterns are rejected.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "cwd": {"type": "string", "description": "Optional working directory under the workspace"},
                    "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 600},
                    "confirm": {
                        "type": "boolean",
                        "description": "Must be true. Set it only when the user asked you to run this command."
                    }
                },
                "required": ["command", "confirm"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        if !self.shared.config.shell_enabled {
            return ToolResult::err(
                "run_command is disabled; enable shell_enabled in agent-tools-plugin config",
            );
        }
        if args.get("confirm").and_then(Value::as_bool) != Some(true) {
            return ToolResult::err("run_command requires confirm=true");
        }
        let Some(command) = arg_str(args, "command") else {
            return ToolResult::err("missing parameter: command");
        };
        if let Some(reason) = denied_reason(command, &self.shared.config.command_deny) {
            return ToolResult::err(&format!("command rejected by safety rule: {reason}"));
        }
        let cwd = match arg_str(args, "cwd")
            .map(|cwd| self.shared.workspace.resolve(cwd))
            .unwrap_or_else(|| Ok(self.shared.workspace.root().to_path_buf()))
        {
            Ok(cwd) => cwd,
            Err(error) => return ToolResult::err(&error),
        };
        let meta = match std::fs::metadata(&cwd) {
            Ok(meta) => meta,
            Err(error) => {
                return ToolResult::err(&format!("stat cwd {}: {}", cwd.display(), error))
            }
        };
        if !meta.is_dir() {
            return ToolResult::err(&format!("cwd is not a directory: {}", cwd.display()));
        }
        let timeout_secs = arg_usize(
            args,
            "timeout_secs",
            self.shared.config.shell_timeout_secs as usize,
            1,
            600,
        ) as u64;
        let output = match run_shell(
            command,
            &cwd,
            timeout_secs,
            self.shared.config.max_command_output_bytes,
        ) {
            Ok(output) => output,
            Err(error) => return ToolResult::err(&error),
        };
        let mut text = format!(
            "cwd: {}\ncommand: {}\nexit_code: {}\nduration_ms: {}\n",
            self.shared.workspace.relative(&cwd),
            command,
            output
                .code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string()),
            output.duration_ms
        );
        if output.timed_out {
            text.push_str("timed_out: true\n");
        }
        if output.truncated {
            text.push_str("output_truncated: true\n");
        }
        text.push_str("--- stdout ---\n");
        if output.stdout.trim().is_empty() {
            text.push_str("(empty)\n");
        } else {
            text.push_str(output.stdout.trim_end());
            text.push('\n');
        }
        text.push_str("--- stderr ---\n");
        if output.stderr.trim().is_empty() {
            text.push_str("(empty)\n");
        } else {
            text.push_str(output.stderr.trim_end());
            text.push('\n');
        }
        let content = clip_chars(&text, self.shared.config.max_output_chars);
        if output.timed_out {
            return ToolResult {
                success: false,
                content,
                error: Some(format!("command timed out after {timeout_secs}s")),
                metadata: None,
            };
        }
        ToolResult::ok(&content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_configured_dangerous_fragment() {
        let deny = vec!["git reset --hard".to_string(), "taskkill".to_string()];
        assert_eq!(
            denied_reason("git reset --hard HEAD", &deny),
            Some("git reset --hard".to_string())
        );
        assert!(denied_reason("cargo test", &deny).is_none());
    }

    #[test]
    fn read_limit_keeps_draining_input() {
        let input = b"abcdefghijklmnopqrstuvwxyz";
        let (output, truncated) = read_limited(&input[..], 5);
        assert_eq!(output, b"abcde");
        assert!(truncated);
    }
}
