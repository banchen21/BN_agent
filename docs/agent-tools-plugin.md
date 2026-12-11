# agent-tools-plugin

通用工作区工具插件。它补齐了主 Agent 的基础工作能力，同时保留工作区边界和默认关闭的高风险命令执行。

## 工具

| 工具 | 用途 |
|---|---|
| `read_file` | 读取 UTF-8 文件，支持 `start_line` / `end_line` |
| `write_file` | 覆盖、追加或仅新建文件；默认自动创建父目录 |
| `edit_file` | 精确文本替换；默认要求 `old_text` 只出现一次 |
| `list_files` | 列出目录，支持递归、glob、忽略构建/缓存目录 |
| `grep` | 在工作区内按正则或字面量搜索文本 |
| `web_fetch` | 抓取 http(s) 页面并转成可读文本 |
| `web_search` | 通过 Bing（也支持 DuckDuckGo HTML）搜索网页 |
| `todo_write` | 替换当前 peer 的任务清单 |
| `todo_read` | 读取当前 peer 的任务清单 |
| `run_command` | 在工作区内执行受控命令；默认不注册，需要显式开启 |

## 构建与加载

```powershell
cargo build -p agent-tools-plugin
```

把插件加入 `PLUGIN_LOAD`，例如：

```dotenv
PLUGIN_LOAD=...,agent-tools-plugin
```

运行中的 main-app 可以热加载：

```powershell
$body = @{path='E:\BN_agent\target\debug\agent_tools_plugin.dll'} | ConvertTo-Json
Invoke-RestMethod -Method Post -Uri 'http://127.0.0.1:18080/api/plugins/load' `
  -Headers @{Authorization='Bearer <API_KEY>'} -ContentType 'application/json' -Body $body
```

## 配置

配置位于 `data/plugin_configs/agent-tools-plugin.json`，也可以在 `/ui/config` 中编辑。主要字段：

```json
{
  "workspace_root": "E:/BN_agent",
  "shell_enabled": false,
  "shell_timeout_secs": 120,
  "search_url": "https://www.bing.com/search",
  "web_proxy": "",
  "allow_private_network": false,
  "todo_path": ""
}
```

- `workspace_root`：所有文件工具和命令执行的工作区根目录。留空时使用 `AGENT_TOOLS_WORKSPACE` 或进程当前目录。
- `shell_enabled`：是否向 LLM 暴露 `run_command`。默认关闭。
- `command_deny`：命令片段黑名单，不区分大小写；可按需覆盖。
- `search_url`：搜索页地址。默认 Bing；配置 DuckDuckGo HTML 端点时会自动使用对应解析器。
- `web_proxy`：网页请求代理，例如 `http://127.0.0.1:10808`；留空使用系统/环境变量代理。
- `allow_private_network`：是否允许网页工具访问 localhost/局域网。默认关闭。
- `todo_path`：任务清单持久化文件；留空使用 `<workspace>/data/agent_tools/todos.json`。

## 安全边界

- 文件路径会先规范化并校验是否仍在 `workspace_root` 内，`..` 和指向工作区外的符号链接都会拒绝。
- `run_command` 的 cwd 必须位于工作区内；命令有超时、输出上限和危险片段拦截。
- `run_command` 不是操作系统级沙箱。黑名单只是纵深防御，无法阻止所有恶意命令；只在信任当前模型和会话来源时开启。
- `web_fetch` 默认阻止 localhost、私网、链路本地地址和常见云元数据主机；重定向也会检查。
- `todo_write` / `todo_read` 按 `peer_id` 隔离；通过 `/api/tools/call` 直接调用时使用 `shared` 作用域。

## 验证

```powershell
cargo test -p agent-tools-plugin
cargo clippy -p agent-tools-plugin --all-targets -- -A clippy::derivable_impls -A clippy::new_without_default -D warnings
```

加载后可检查 `GET /api/tools`，确认 10 个工具已注册；再用 `POST /api/tools/call` 对 `list_files`、`read_file`、`web_fetch` 做冒烟测试。
