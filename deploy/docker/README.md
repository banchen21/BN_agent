# BN Agent Docker 栈

本目录把后端三件套装进 Docker，生图模型（ComfyUI）仍跑在 Windows 宿主机上。

## 组成

| 容器 | 作用 | 宿主端口（仅 127.0.0.1） |
| --- | --- | --- |
| `bn-main-app` | Rust 后端 + 14 个插件 | 28080 → 18080, 28443 → 18443 |
| `bn-livekit` | LiveKit 信令/媒体 | 27880 → 7880, 27881 → 7881, 17882-17892 → 7882-7892/udp |
| `bn-caddy` | LiveKit 的 wss TLS 反代 | 27443 → 7443 |

宿主机上的 `port-forward.py` 把局域网端口转到上面的 127.0.0.1 端口：

```
18080 -> 28080     18443 -> 28443     7443 -> 27443
7880  -> 27880     7881  -> 27881     7882-7892/udp -> 17882-17892
```

这样手机/局域网访问 `192.168.0.101:18080`、`https://192.168.0.101:18443`
和 `wss://192.168.0.101:7443` 都可用。

> 为什么需要 port-forward：Docker Desktop(WSL2) 的端口发布只监听
> `127.0.0.1`，绑定 `0.0.0.0` 或宿主 LAN IP 也连不上（实测）。

## 控制

```powershell
# 启动容器 + 局域网转发
powershell -NoProfile -ExecutionPolicy Bypass -File deploy/docker/bn.ps1 start

# 停止（容器 + 转发）
... bn.ps1 stop

# 重启 / 状态 / 日志
... bn.ps1 restart
... bn.ps1 status
... bn.ps1 logs
```

也可以直接在 Docker Desktop 里对 `bn-main-app` / `bn-livekit` / `bn-caddy`
单独启动、停止、重启；但局域网转发由 `bn.ps1 start` 负责，单独在
Docker Desktop 启动容器不会自动拉起转发。

## 数据与配置

- `E:\BN_agent\data` 挂到 `/app/data`，聊天记录、相册、插件配置沿用原目录。
- `memories.db` 放在 Docker 卷 `bn-memory`（SQLite WAL 在 Windows 绑定挂载上会
  报 `disk I/O error`），首次迁移已复制原库。
- `E:\BN_agent` 挂到 `/workspace`，`agent-tools-plugin` 的文件/命令工具仍以仓库
  为工作区（命令在容器内执行）。
- 生图：`COMFYUI_URL=http://host.docker.internal:8188`，ComfyUI 不进 Docker；
  `D:\banch\ai\ComfyUI\output` 挂到 `/comfyui-output`。
- 语音：`yueyue` 8877 / GSV-TTS 9880 仍在宿主机，容器通过
  `host.docker.internal` 访问。
- LLM：`LLM_BASE_URL=http://host.docker.internal:3425/v1`，模型用
  `group/bot-stable`（旧的 `group/ds-v4.1` 已从 Magpie 下线）。
- Magpie 的代理设置仍指向 `127.0.0.1:7890`，而 mihomo 实际监听 `7891`；
  `bn.ps1 start` 会顺带拉起 `tools/tcp-bridge.py` 做 `7890 -> 7891` 转发。

## 构建

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File deploy/docker/build.ps1
```

前置条件：

- `E:\bn-webrtc\extract\linux-x64-release`：LiveKit 的 Linux libwebrtc 产物
- `E:\bn-webrtc\llvm`：LLVM 23（webrtc-sys 要求 clang 21+）
- 本地 Cargo 缓存（`%USERPROFILE%\.cargo\registry`）

构建产物落在 `.docker-stage`，运行时镜像为 `bn-main-app:dev`。

## 已知限制

- LiveKit 媒体优先走 UDP；UDP 转发是尽力而为，失败时客户端会回退到 TCP 7881。
- `agent-tools-plugin` 的 `run_command` 在容器内执行，宿主机工具链（cargo、adb 等）
  不在镜像里。
- 宿主机 `192.168.0.101` 或 LiveKit key 变更时，要同步改
  `deploy/livekit/livekit.yaml` 和 `deploy/docker/runtime/call-livekit-plugin.json`。
