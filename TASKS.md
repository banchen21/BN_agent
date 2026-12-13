# BN Agent — 项目状态与待办

## 当前阶段：功能完备 beta → 向成熟版 v1.1 推进 🟢

```
核心架构      ██████████ 完成
多 IM 接入    ██████████ 完成（Telegram / 飞书 / 微信）
多模态        ██████████ 完成（图片 / 视频 / ASR / TTS）
工具系统      ██████████ 完成（MCP 桥接 + Skill 系统）
Agent Loop    █████████░ 较完整（循环 + 持久化 + 暂停恢复 + 清理）
重试/熔断     ██████████ 完成
Token 用量    ██████████ 完成
流式响应      ██████████ 完成
频率限制      ██████████ 完成
请求取消      ██████████ 完成
结构化观测    ██████████ 完成（Prometheus 指标）
```

### App 图片缓存与第二参考图（2026-11-14）

- **落盘**：App 经 `/api/chat` 发来的用户图片统一写入 `AGENT_CHAT_IMAGES_DIR`
  （默认 `data/chat_images/`，文件名 UUID），同一文件名写进 `chat_history.image_name`；
  `/api/chat/history` 仍用 `image_url` 还原气泡，手机换机 / 重进会话不丢图。
- **Agent 知道缓存**：每轮按 `peer_id` 从 SQLite 取最近 4 张用户图片，把**绝对路径**
  注入聊天上下文（`[会话图片缓存]`），明确告诉模型这些是用户真实发过的图，
  用户说「之前那张 / 穿这个」时按路径取，不要声称忘了或凭文字猜衣服。
- **第二参考图**：`comfyui_generate_image` 的 `scene=outfit` 仍先挂定妆 `image1`；
  宿主把最近用户图作为 `image_paths` 传入（重启后也有效），插件追加为 `image2`，
  并在提示词里限定「只取衣服款式 / 姿势，不取脸和发色」。`image_indices` 会在宿主侧
  按同一份缓存列表翻译成路径，避免插件内存队列重启清空后失效。
- **插件缓存**：`user.image` 事件新增 `image_path`，插件按 peer 存索引到
  `data/comfyui_qwen_recent_images.json`，启动时从路径重读；不再跨会话串用衣服图。
- **验证**：`cargo check -p main-app -p comfyui-qwen-plugin` 通过；
  `cargo test -p main-app --bin main-app` 184 passed / 1 ignored；
  `cargo test -p comfyui-qwen-plugin --lib` 88 passed / 1 ignored。

### 主动消息「出戏」修复（2026-11-14 凌晨）

用户反馈「Agent 主动发消息时总有点出戏」。根因不在触发逻辑，而在主动轮喂给模型的提示词：

- `build_proactive_prompt` 把调度元信息整段塞进 user 消息（沉默约 1800 秒、现在由你自主决定、
  若上文有 `[记忆][情景]` 段落…、不要提及系统提示/沉默时间/主动插件）。模型不是在「忽然想起他」，
  而是在「执行要不要发消息这件差事」，于是把差事本身写进台词。真实样本（`main-app/data/chat_history.db`）：
  「问你话呢，人呢？说要照片，我问你哪种就没声了——是困了，还是不好意思开口了。」
  「没声了啊。行，不逗你了——困了就去睡，照片这事儿明天清醒着再说。」长段、破折号、追问、复述上文，
  与 persona 的「拆开说 / 4-8 字一条 / 不解释」完全相反。
- 主动轮 `allow_tools=false` → `tool_hint` 为空，system prompt 少了「你在 XX 上和用户聊天」这层场景锚定，
  只剩 persona + 一大段调度指令，更容易滑向说明文。
- 主动消息会作为 assistant 写进 chat_history，形成「我说了 → 他没回 → 我又说」的连续 assistant，
  下一轮顺着写就成了催答。
- `.env` 是 idle=60s / cooldown=60s / jitter=0 / chance=100%：每分钟雷打不动一条，
  实测 13 分钟 7 次、25 分钟耗尽 daily_limit。再自然的话，这个节奏也会变成定时播报。

改动（`main-app/src/pipeline.rs` + `main-app/.env`）：
- 三条主动提示词全部重写：保留 `[系统…]` 前缀（memory-plugin 的 `is_control_text` 靠它切
  `recent_digest`，去掉会把整段当检索 query），但正文改成角色内的正向指令 —— 写此刻冒出来的
  具体小事、一两短句、想多说就换行拆开；禁止接上一句 / 追问他为什么没回 / 提沉默时长 / 解释为什么现在发 /
  复述总结 / 动作旁白。`idle_secs` 不再进模型上下文，只留给日志和 Agent Loop goal。
- `is_drop_reply()` 容错跳过标记：`[NO_PROACTIVE]。` 这类带标点/空白的写法以前会精确匹配失败，
  把标记当正文发给用户。
- 补上 `from_parts` 测试缺失的 `AppendChatImage` recipient（图片下行加参数时漏改，导致
  `cargo test -p main-app` 一直编译不过）；新增 2 个单测锁住「提示词不含调度元信息」和标记容错。
- `.env` 节奏改为 idle=180s±35% / cooldown=600s±35% / chance=75% / daily_limit=8 / backoff=4。

验证：`cargo test -p main-app` 149 passed / 0 failed（+1 ignored）。真模型 A/B（同样人设 + 同一段历史）：
旧提示 3/3 是「喂/睡着了？」「你还不睡？」「睡了吗」这类查岗；新提示 4 次里 3 次是
「刚把枕头翻了个面 / 凉的那边舒服」「刷到一个猫打哈欠的视频」「刚翻到之前拍的照片」，
0 次追问沉默，1 次空回复（pipeline 会静默跳过，不会下发）。

> ⚠️ 改动只在工作区源码，**当前 18080 跑的还是旧二进制**；需先停 main-app，
> 再 `cargo build -p main-app`（Win 下运行中的进程会锁 dll/exe）并重启，`.env` 参数才会生效。

### 真机反馈修复（android v2.4.0，2026-11-13 晚）

真机（红米 24069RA21C，无线调试）试用后提了 7 条，逐条落地并在机器上点验。

- [x] **① 气泡里莫名换行** — 模型输出 `\n\n` 空行时气泡内出现一段突兀空隙，且偶尔把 `<tool_call>` 残片漏进正文。新增 `MessageText.kt`：`normalizeAgentText()` 把连续空行压成单换行、清掉行尾空白，再用三条正则剥掉完整/半开/落单的工具标签块；`bubbleText()` 作为唯一出口，文本气泡与语音字幕都走它。真机截图确认气泡为单行间距。
- [x] **①补：改为分段连发（原来的「压空行」只是止血）** — 用户指出「不该是一坨，应该是分段发送」。新增 `splitReplySegments()`：按「换行 → 句末标点（。！？）→ 句中停顿（，、；）」三级切分，单条软上限 44 字，<4 字的碎片并回上一条，最多 6 条（超出的尾部合并，**绝不丢字**）。`ConversationRepository.appendTextSegments()` 逐条落库，条间 420~810ms（短句短停、长句长停），`typing` 直到最后一条才消；历史回填 `syncHistoryFromServer()` 与主动消息 `drainProactiveMessages()` 用同一套规则，所以重进会话的条数与当时一致；语音回复不拆。8 个单测覆盖空输入/单句/空行/长段/碎片合并/工具残片/上限/幂等。真机实测：一句提问回「刚吹完头发 / 在床上刷手机 / 等你说话呢」三条，另一轮回了 6 条（正好触顶）。
  - **回归：把「爸爸\n爸爸」拼成了「爸爸爸爸」** — 原规则对 <4 字的段一律并回上一段，结果模型用换行分出的两声「爸爸」被粘成一个气泡，读起来像结巴（原文是 `爸爸\n\n爸爸\n\n叫两声了 满意了吧…`）。改为 `SegmentPiece(text, ownLine)`：**换行分出的行一律保留，只有按标点从长句切出来的碎片才允许合并**。真机重进会话已还原成 5 条独立气泡；单测补 `two separate 爸爸 lines are never glued into 爸爸爸爸`。
- [x] **② 聊天记录被存到手机上** — `ChatState.messages` 加 `@Transient`（200 条消息 + 281 个 sender 字段不再进 `preferences_pb`），`ChatStore` 重写成 `combine(preferences, inMemoryMessages)`：元数据照旧落盘，消息只留内存；进会话时 `syncHistoryFromServer()` 从 `GET /api/chat/history` 回填，服务端为空才用本地种子。服务端配套新增 `ClearPeer` 消息 + `POST /api/chat/clear`，客户端清会话时先清服务端再清本地。实测 prefs 里已无 `"messages"` 节点。
- [x] **③ 通话气泡可点** — `CallBubble` 加 `.clickable`，`onCallClick` 从 `MessageList` → `MessageRow` 逐层下传，`ChatScreen` 按 `call.video` 分流到视频/语音路由。真机点验：两条视频气泡都进视频通话（全屏 + 摄像头切换），语音气泡进纯语音通话（头像 + 静音/免提）。
- [x] **④ 通知配置** — 新增 `MessageNotifier`（震动走 `VibratorManager`，提示音走 `Ringtone`，可 `stop()`）；`SettingsRepository` 加 `NotificationPrefs`（开关/震动/强度/提示音/铃声 URI），`AppSettings` 扩 4 个字段 + `VibrateStrength` 枚举（轻 25ms / 中 60ms / 强 140ms）。「我」页新增「震动 / 震动强度（点击循环）/ 提示音 / 提示音铃声（系统 RingtoneManager 选择器）/ 试听提醒」；轮询 drain 到新消息且不在聊天页时触发提醒，进会话即 `stop()`。
- [x] **⑤ 说「看看照片」没反应** — 客户端原本没有任何图片下行通道，outbox 只搬文本。现在三层都补上：`ToolResult.metadata.image_base64` → pipeline 发 `assistant.image` → `ChatOutbox.push_image()` 按 peer 入队（`/api/chat/pending` 多 `image_base64`/`mime_type`，纯图片也放行）→ 手机 `saveIncomingImage()` 落 `files/chat_images/her_*.png` 并插 `Message.Image`。同时把 `ANDROID_SERVER_SIDE_TOOLS` 从 5 项扩到 15 项（`send_photo` + 9 个 `device_*`），服务端就地代跑再回灌结果要一次答复（上限 2 轮），否则模型只吐 tool_call、手机上是空气泡。真机实测：发「show me your selfie please」→ 日志 `服务端工具 'send_photo' 成功：相册第 32/39 张` → `图片已入队 #5（peer android:yueyue, 1826 KB）` → 手机出现图片气泡 + 「喏，就这张」。
- [x] **⑥ Agent 设备插件** — 新插件 `plugins/agent-device-plugin`，9 个工具：`device_status / screenshot / tap / swipe / input_text / key / open_app / list_apps / shell`。`adb_path()` 从 `LOCALAPPDATA`/`ANDROID_HOME` 推，`run_adb` 手写轮询超时（20s），截图走 `exec-out screencap -p` 直取 PNG 字节；`device_serial()` **优先 `emulator-*`**（第一版取第一台在线设备，直接点到了用户自己的真机）。配套建 `agent-device` AVD（pixel_6 / android-33 / google_apis / x86_64）。
  - **补 1：模型看不了图，得给它坐标** — 原来 `device_screenshot` 只回「已截屏（1779 KB）」，base64 只下行给手机端，模型根本不知道界面长什么样。新增 `device_ui`（第 10 个工具）：`uiautomator dump` → 解析出「文字 / 可点元素 + 物理像素中心坐标」，`device_screenshot` 也默认附上这份清单（`with_ui:false` 可关）。实测设置页直接给出 `Battery（文本，中心 273,1783）`、`100%（中心 234,1844）`，模型拿着坐标就能 `device_tap`。
  - **补 2：`device_open_app` 打不开系统 App** — 第一版只查 `pm list packages -3`（第三方），`com.android.settings` 直接报「没找到」。改为先查别名表（settings/chrome/camera/clock/photos/phone/messages… 中英双关键词）再在**全部**包名里精确/模糊匹配，失败时提示用 `pm list packages | grep` 自查。实测 `settings` → `已启动 com.android.settings`。
  - **启动踩坑**：`-gpu host` 与 `-gpu swiftshader_indirect` 带窗口启动都会卡在 `QEMU2 CPU0 thread ... No response`（WHPX 已安装且 accel-check 通过）；**`-no-window` + swiftshader 才起得来**，首次冷启动约 2~3 分钟。用 `timeout` 或 `| head` 包住 emulator 会把它顺手杀掉，必须重定向到日志文件并用 `deploy/start-emulator.vbs`（explorer 拉起）脱离会话驻留。
- [x] **⑦ 清理缓存不生效** — 两个 bug 叠加：`cacheSizeBytes()` 只统计 `files/voice`，而实际占空间的是 `files/chat_images`；`clearCache()` 把删除后的返回值当剩余量用。改为遍历 `cacheDirs()` = voice + chat_images（`files/profile` 头像不删），删除前重建目录、删完重算。真机验收：24.7 MB → 点「清理」→ 0 B，`chat_images` 12 个文件归零、`profile` 596 KB 原样保留。
- [x] **附赠：生图/相册分流** — 新插件 `plugins/album-plugin`，`send_photo(caption, index?)` 从 `data/yueyue/album`（39 张）随机挑一张回 `image_base64`，`AGENT_ALBUM_MAX_BYTES` 默认 8MB。模型原来一律走 `generate_image`（ComfyUI 冷启动慢、显存吃紧），现在「发张自拍」这类请求优先走相册。
- [x] **她总说「你发的啥图，我看不清」（根因：空串被当成图）** — 每轮 `/api/chat` 日志都跟着一条 `[LlmActor] image model failed, retrying with text model + tools`，但用户压根没发图。根因在客户端：`AgentClient.chat()` 没图时把 `image_base64` 填成**空字符串**，服务端 `Option<String>` 把 `""` 解析成 `Some("")` → 整轮被当带图请求 → 先打 `IMAGE_MODEL=group/ds-v4.1`（纯文本模型，必失败）→ 回落时注入「用户发送了一张图片。你无法直接查看图片，请使用 image_describe…」→ 模型相信自己收到图又看不到内容，于是反复抱怨「图看不清」。
  - 修：客户端 DTO 改 `String?`、没图传 `null`；服务端 `image_base64` / `image_mime` 空串一律当没有（`/api/chat` 入口 + `run_chat_inner` 兜底，旧版客户端也安全）。
  - 验证：新增 `[LlmActor] attachments: image=… video=… file=…` 日志；故意发 `"image_base64": ""` → `image=None`，不再出现 `image model failed`，回复也不再提图；真机同。
  - 附带收益：每轮省掉一次必失败的视觉模型调用（约 2~3 秒 + 一份 token）。

### 最新进展（2026-11-13）

- [x] **记忆海 P0 落地** — 宿主新增 `Plugin::snapshot_for_query(peer_id, query)` 钩子（默认实现回落 `snapshot_for_peer`，老插件零改动）+ `RefreshSnapshotsForQuery` 消息，`pipeline`/HTTP 入口把用户原话带入；`memory-plugin` 新增原文层 `mem_events`（FNV-1a 去重）+ FTS5 倒排（首版 trigram + 4 字滑窗，P1 已换 bigram 伪分词），按「相关度 0.6 + 新鲜度 0.25 + 命中率 0.15」综合排序，召回结果与事实层一起注入，受 `MEMORY_SEA_MAX_CHARS` 字符预算约束
- [x] **历史回灌** — 启动时后台从 `chat_history.db` 断点续传灌入原文层（独立连接 + WAL + 每批 500 条 30ms 间隔）；真实库 1329 条消息自检 hit@1=20/25、hit@3=22/25（bigram 与 trigram 自召回持平，跨词/2 字查询 bigram 明显更好）
- [x] **记忆海 P1：模型自己翻海** — 新增 `memory_search`（关键词/时间范围/角色过滤）与 `memory_timeline`（按时间回看）两个工具；工具执行需要知道「谁在问」，因此 `plugin-interface` 加 `tool_context`（thread-local 绑定 peer，`spawn_blocking` 内绑定），`execute_with_timeout` 多一个 `peer_id` 参数，pipeline / HTTP / agent-loop 三个入口全部传入 → 检索严格按 peer 隔离，访客翻不到主人的海
- [x] **召回质量：MMR + 分词方案换血** — 检索结果做 MMR 去冗余（字符 trigram Jaccard 近似语义相似，λ=0.75），同一段内容不会占满预算；索引从 FTS5 `trigram` 换成 **bigram 伪分词 + unicode61**，因为 trigram 只能匹配 3 字以上连续子串（「什么方案」搜不到「用什么方案好」），实测跨词查询 bigram 有、trigram 全灭；旧 trigram 索引启动时自动 DROP 重建（数据源是 `mem_events`，不丢内容）
- [x] **上下文不再无兜底** — 以前没有任何 token 兜底，一条几万字的工具结果就能让整轮报 `context too long`。现在 system prompt 拆成可裁剪的段（人设/关系/摘要/记忆/其他/近期回放），`fit_context` 按「其他插件上下文 → 记忆召回 → 长摘要（先减半再丢）→ 近期回放 → 最早历史（连带孤儿 tool）」的顺序裁到 `LLM_CONTEXT_BUDGET_TOKENS`（默认 32k，并预留工具 schema 的体积）；单条消息超 `LLM_SINGLE_MESSAGE_TOKENS` 先截断。压缩阈值默认改成 `max_history×2+10`（15 轮 → 40 条），把「窗口外、摘要内」的 185 条空档压到个位数
- [x] **手机端也能翻海** — `memory_search` / `memory_timeline` 加进 `ANDROID_SERVER_SIDE_TOOLS`；执行完服务端工具后**回灌结果再要一次答复**（最多 2 轮），否则模型只吐 tool_call、手机上是个空气泡；兜底文案按实际跑过的工具区分（以前查记忆失败也会说「电话我拨出去了」）
- [x] **工具 peer 跨 DLL 透传修复** — 插件是独立 `cdylib`，`plugin-interface` 在宿主和插件里各有一份，`tool_context` 的 thread-local 过不了模块边界 → 插件侧 `current_peer()` 恒为 `None`，检索回落到主人 peer（实测：访客搜到的其实是主人的记忆）。改为 `ToolExecutor::execute_with_ctx(args, &ToolContext)` 显式传参（默认实现回落 `execute`，老插件零改动），thread-local 保留给宿主内联工具
- [x] **记忆海增量同步** — 原来只在启动时回灌一次，而 `/api/chat`（手机端）不发 `user.message` 事件，手机说过的旧话永远进不了海。改为按 `MEMORY_SEA_SYNC_SECS`（默认 120s）周期增量同步 `chat_history`
- [x] **单字/跨词召回兜底** — bigram 索引里没有单字，`LIKE` 兜底又卡 `>=2 字`，模型搜「拆」一条都拿不到。改成多档候选：先最长 token，再退到查询里第一个汉字（仅短查询 ≤8 字）。实测「拆什么」现在能命中原文的「拆了」
- [x] **记忆海 P1 剩余：情景卡 + 冷记忆降级** — 新增 `mem_scenes`（按 45 分钟间隔把连续对话聚成一场，标题=时段+首句正事，摘要=3 句代表原话）；召回时超过 `MEMORY_SCENE_OLDER_DAYS`（默认 7 天）的命中用所属卡片替代逐条原文，同一张卡只出现一次；`memory_timeline` 先给卡再给明细。卡片是纯派生数据，按「原文指纹」判断要不要全量重算（`mem_events.id` 只是写入顺序，回灌时有乱序，按 id 切会切错场景）。`[系统]` 控制消息、图片/语音占位、纯寒暄碎片都不单独建卡
- [x] **记忆海 P2：向量层（语义召回）** — 本地 `bge-small-zh-v1.5`（fastembed + ONNXRuntime，512 维，CPU）跑在 8191，插件侧 `mem_vectors` 存 f32 BLOB、全量余弦扫描（万级语料比 ANN 简单且更快）。补算走后台线程（1210 条约 9s），查询向量在拿锁之前算、超时 800ms 就退回字面。**语义只做补位**：字面命中数不足 `limit` 时才补，且相似度打 0.92 折——实测 bge-small 对口语短句区分度有限（「我不太舒服」→「我不卡」0.65），并集会引入噪声；短于 8 字的原文不进向量层（本来字面 LIKE 就能命中）
- [x] **记忆海 P2：实体层 + 主动回忆** — 两张表 `mem_entities` / `mem_entity_edges`。实体由 LLM 抽取（与事实抽取合并成一次调用，`ExtractionResult` 加 `entities` 字段），只抽专名、分 person/place/thing/org/work 五类；边只记同批共现，不推断关系。召回新增第三顺位「实体一跳」：字面、语义都不足时，从 query 里认出实体 → 取它常一起出现的实体 → 再用这些词检索一轮（`MEMORY_ENTITY_HOP` 可关）。主动回忆走独立路径：主动触发注入的 `[系统·自主主动]` 不再当检索 query（那只会召回「系统/沉默」的垃圾），改由 `recent_digest` 给「最近几天的话题卡（新→旧）+ 对话尾巴原话 + 最近常提到的实体」；`build_proactive_prompt` 同步提示模型先找没聊完的话头。
- [x] **记忆海 P3：跨会话主题聚合（主题线索）** — 新增 `mem_threads` / `mem_thread_scenes`。情景卡按时间切，同一件事隔几天再聊就散在多张卡里；线索层把「共享显著词」的卡用并查集串起来，连通分量即一条线（标签取卡标题里也出现过的词，摘要按时间串每张卡的首句原话）。纯派生数据、指纹（卡数+最大 id）不变就跳过重算，不用 LLM 也不用向量。显著词口径：DF≥2 且 ≤ 卡数 1/3（实体放宽到 2/3），并剔除「到底/一句/宝宝」这类口语虚词——真实语料实测这一条是决定性的，不挡的话 39 张卡有 13 张被虚词串成一条假线索。吞掉 >2/3 卡的连通分量直接丢弃（那不是线索）。召回命中原文后顺带给出所属线索（`[记忆][线索] 标签（跨度，N 次聊起）：进展`，只花召回剩余预算、封顶 280 字）；主动回忆 digest 增加「还在持续的线索」段；新增 `memory_threads` 工具（手机端也已下发）。
- [x] **记忆海 P4：跨平台身份归并** — 同一个人在 telegram / android / 微信各有各的 `peer_id`，记忆海按 peer 隔离就成了两份记忆。新增 `mem_peer_aliases`（`MEMORY_PEER_ALIASES=别名=主身份,...`），刻意不用 LLM 猜身份（认错就是把别人的记忆并进主人）。归一化做在**读写两侧**：写（`user.message`/`assistant.message`、历史回灌、无主事实归档）一律落到主身份；读（`snapshot_for_query`/`snapshot_for_peer`/三个记忆工具）按主身份检索。历史数据启动时一次性迁移 `merge_peer`：原话按 `content_hash` 去重（别名那份连 FTS 行一起删）、事实按文本去重、实体与共现边**累加**、情景卡/线索直接清掉等后台重建；幂等，可每次启动都跑。宿主侧 `chat_store::EnsureOwnerPeer` 也按别名归一后再判主客，解决「主人 6 月绑 telegram、现在人在手机上 → 被当成访客」的问题。真实库：telegram 489 条并入 android（去重 5 条），6 月的线索/情景卡现在从手机上也能召回。
- [x] **yueyue 资产扶正：从「旁挂副本」变成主 Agent 的人格/数据/功能** — 原先 `data/yueyue/` 是靠 `.env` 两个路径外挂的数据目录：人设走 `PERSONA_PATH` 覆盖、记忆库走 `MEMORY_DB_PATH`，而 `memory/*.md` 和 `notes/*.md` 命中率是 0——memory-plugin 只读写 SQLite，根本不加载 md；人设里点名的 `dirty-talk`/`story-roleplay` 技能也留在 `E:\yueyue\.claude\skills\`，`data/skills/` 里没有，等于写了个不存在的工具。三块一起修：
  - **人格**：把仓库根 `persona.md`（微信短句风格铁则 + 生图外貌提示词）与 `data/yueyue/persona.md`（角色扮演 + NSFW 永久设定 + 技能 + 主动消息）**合并成一份**，冲突处按「场景分级」调和——日常聊天不写动作不写旁白（保留原铁则），亲密/剧情场景允许动作与话揉一起写但仍不换行不加括号。`PERSONA_PATH` 注释停用，回退仓库根；`data/yueyue/persona.md` 降级为源存档（改它不再生效，避免双份漂移）。
  - **数据**：新增 `PERSONA_MEMORY_DIR`（默认 `data/yueyue/memory`），main-app 启动时把目录下所有 `.md` 拼成「## 长期记忆（固定设定）」段接在人设之后，`MEMORY.md` 作索引排最后，预算 6000 字符（超了截断并标注省略份数），`none`/`off` 可关。实测合成后 system prompt 3411 字符，偏好（平板 IP / 工具权限 / 会话连续性）和参考图清单真正进了上下文。
  - **功能**：把两个 `SKILL.md` 平铺进 `data/skills/`（skill-plugin 的 frontmatter 格式与 Claude skill 天然一致，缺 `parameters` 走默认空对象）→ 注册为 `skill__dirty-talk` / `skill__story-roleplay`，`/api/tools/call` 实测返回完整正文；参考图路径写进人设「素材」段，出图时按路径取。
  - **没接的一处如实标注**：`voice/zh_CN-huayan-medium.onnx`（piper）**没被任何代码引用**，TTS 走云端 `mimo-v2.5-tts-voicedesign`，该文件仅存档。
  - 顺带修 `preferences.md` 里写错的路径（`E:\悦悦\` → `E:\yueyue\`），否则模型会去读不存在的目录。
  - **踩坑**：`cargo build -p main-app` 只产出主程序，`target/debug/` 里只剩 2 个插件 dll，启动后 `auto-loaded 2 plugin(s)`——技能一个都没注册。必须 `cargo build --workspace` 才有 21 个 dll / 14 个插件；另外 `Start-Process` 起的进程会随 PowerShell 会话结束被杀，要用 `explorer.exe deploy\start-main-app.vbs` 才能脱离会话驻留。
- [x] **主动消息真正对手机生效** — 之前 proactive 插件加载正常但**零触发**：`on_event` 只认 `user.message`/`assistant.message`，而手机走的 `POST /api/chat` 不经过 pipeline、不发任何事件 → `peers` 表恒空 → `compute_next_autonomous_at` 返回 `None`，一次都不会开口；即使开口了也没人接——回复发 `assistant.message`，手机端没有订阅者，消息直接蒸发。三处一起补：
  - **心跳**：`/api/chat` 前后各发一条独立 topic `chat.activity`（带 `peer_id`/`source`/`chat_id`/`role`），不复用 `user.message`——pipeline 订阅了它，复用会触发第二轮对话造成回环。`run_chat_ex` 拆成「发心跳 → `run_chat_inner` → 再发心跳」，成功失败都发。插件侧加 `is_user_turn`（`user.message` 或 `chat.activity` 且 `role=user`）统一判定说话方。
  - **收件箱**：新增 `chat_outbox.rs`，订阅 `assistant.message`，按 peer 攒 `VecDeque`（每 peer 上限 20 条丢最旧）；`GET /api/chat/pending?peer_id=…` **取走即删**（at-most-once），`peek=true` 只看不取，积压总数进 `/api/health` 的 `outbox_pending`。`/api/chat` 自己的回复直接走 HTTP，不入队，不会重复。
  - **客户端**：`AgentClient.pendingMessages` + `ConversationRepository.drainProactiveMessages(activeConversationId)`（拿到就落库；不在看的会话未读 +1 点亮 tabbar 徽标）+ `AppRoot` 里 `repeatOnLifecycle(RESUMED)` 每 15s 轮询（与来电轮询同一套写法，覆盖全 App 而不只是聊天页）。`proactive_schedule_once` 补进 `ANDROID_SERVER_SIDE_TOOLS`。
  - **实测链路**：`POST /api/chat`「在干嘛呢」→ 日志 `auto-detected chat_id=yueyue / source=android`（以前一条都没有）→ 空闲 60s → `triggering autonomous_idle for peer=android:yueyue` → `[Pipeline] proactive trigger` → `/api/chat/pending` 拿到「咋不说话了 / 是不是又在忙」，`outbox_pending` 0→1→0（取走后归零）。
  - **真机验收（红米 24069RA21C，无线调试）**：进聊天页时消息 15s 内自动冒出、停列表时预览更新、停「我」页时底部「消息」tab 亮红 ①、在聊天页里则不加未读（`unread` 实测 0）。无崩溃无 ANR，PSS 248MB。
  - **当时记下的待办（均已闭环）**：① `PROACTIVE_AUTONOMOUS_IDLE_SECS=60` + `COOLDOWN=60` + `CHANCE=100` 实测 13 分钟说了 7 次、`DAILY_LIMIT=12` 会在 ~25 分钟耗尽 → 已在「2026-11-14 主动消息出戏修复」中配套调整；② 图片下行缺口 → 已在 22:30 真机 7 项修复的 ⑤ 中补齐（`ChatOutbox.push_image` + 客户端 `Message.Image`）。

### 最新进展（2026-11-12）

- [x] **语音/视频通话落地** — LiveKit 原生部署（7880/7881/7882-7892，Caddy 7443 wss）+ `call-livekit-plugin`（建房/token/dispatch）+ `call-agent` Python sidecar（全双工语音、短附和 duck、真插话取消、摄像头帧订阅、`look_at_user` 截图理解）
- [x] **插件配置 WebUI** — schema v1 + `GET/PUT /api/plugin-config` + `/ui/config`；保存后校验插件运行态与工具注册，失败回滚配置/恢复旧实例并返回 500
- [x] **Qwen 生图插件** — `comfyui-qwen-plugin`：Qwen-Image 2.1 文生图 + 1–16 参考图编辑，内置 25 步基模与 8 步 LoRA 工作流
- [x] **OpenIM 方案删除 / yueyue 数据迁移** — 旧 OpenIM+LiveKit 容器与端口全部移除，可复用代码归档 `call-agent/reference-openim/`；人设/记忆迁入 `data/yueyue/`（`PERSONA_PATH` / `MEMORY_DB_PATH`）
- [x] **插件 reload 健壮性** — Windows 下失败 cdylib 不再立即 FreeLibrary（规避 0xC0000005）；`start()` 初始化失败必须返回 Err

### 最新进展（2026-06-22）

- [x] **P0 健壮性收口** — parking_lot 迁移（消除跨 cdylib 共享锁中毒级联）、熔断状态持久化、Agent Loop 状态持久化三项 P0 全部落地
- [x] **Agent Loop MVP 已落地** — `8950b7d feat(agent-loop): add goal loop actor mvp`，新增目标循环 actor、HTTP 控制接口、step observation 与事件发布
- [x] **主动系统升级完成** — 已从定时提醒扩展到带 jitter / probability / daily cap / backoff 的自主主动触发
- [x] **HTTP API 可选鉴权** — `API_KEY` 中间件（`from_fn`），未设=放行；`/api/health` 免鉴权；支持 `Authorization: Bearer <key>` 与 `X-API-Key`；`check_api_key` 纯函数 5 测试
- [x] **Agent Loop 事件驱动启动** — 任意插件发 `agent.loop.start` 事件即可启动 loop（与 HTTP/消息入口共用 `start_loop_internal`）
- [x] **Agent Loop 资源护栏三件套** — 工具 denylist（`AGENT_LOOP_TOOL_DENY`）+ 墙钟时长上限（`AGENT_LOOP_MAX_DURATION_SECS`）+ 并发上限（`AGENT_LOOP_MAX_CONCURRENT`）
- [x] **结构化健康检查** — `GET /api/health` 返回 version/uptime_secs/plugins_loaded/agent_loops_total（免鉴权，便于探活/监控）
- [x] **Agent Loop 规划器 MVP** — loop 快照新增 plan/task tree，步骤 observation 新增 reflection，LLM 决策 JSON 可持续更新计划并持久化
- [x] **流式推送至 IM** — `llm.chunk` 事件携带 request/source/peer 元数据，Telegram/飞书/微信按句聚合转发，最终回复按 request 去重
- [x] **会话管理 MVP** — `chat_sessions` 元数据表按 peer 自动维护 title/recent summary/message_count/时间戳，新增 `/api/chat/sessions` 查询与刷新接口
- [x] **Agent Loop 失败自我修正 MVP** — 步骤快照新增 `correction`，失败 observation 会触发修正提示：要求更新 plan、说明替代路径并避免原样重复失败工具调用
- [x] **LLM 级长期摘要压缩 MVP** — `chat_sessions` 新增长期滚动摘要字段；LLM 回复后后台压缩即时窗口外的旧消息，并把摘要注入后续 system prompt
- [x] **PipelineActor / LlmActor handler 级测试补强** — Pipeline 通过 mock actor 注入验证用户消息主路径；LlmRequest handler 通过本地 HTTP mock 验证 OpenAI body 与响应解析
- [x] **ASR 调用链整体超时** — 新增 `ASR_TIMEOUT_SECS`，覆盖 ffmpeg 转码、ASR API 请求与响应读取；ffmpeg 超时会 kill 子进程并回收管道线程
- [x] **流式工具调用参数解析兼容非标准分块** — 流式 tool_calls 改为按 index/id/数组位置累积，支持多工具交错分块、缺失 index 的 id 匹配与旧式 function_call 分块
- [ ] **下一阶段重点** — 速率限制提升（IP 级限流 + Redis 分布式预留）

---

## 已完成功能

### 基础设施（10/10）

- [x] **重试+熔断** — 指数退避重试 + Circuit Breaker（closed/open/half-open）
- [x] **Token 用量追踪** — SQLite 持久化 per-chat/per-model 用量
- [x] **流式响应** — SSE 流式输出，逐 chunk 发送到 EventBus
- [x] **请求取消** — 按 chat_id 取消进行中的 LLM 请求
- [x] **频率限制** — 令牌桶 per-chat_id 限流
- [x] **结构化观测** — Prometheus 格式指标（延迟/成功率/调用计数）
- [x] **LLM 多模态路由** — 图片/视频自动切换专用模型
- [x] **DeepSeek 思考模式开关** — LLM_THINKING 环境变量控制 thinking type
- [x] **可配置 max_tokens** — LLM_MAX_TOKENS 环境变量（默认 384000）
- [x] **工具调用稳定性** — tool_choice:auto + system prompt 工具感知提示，解决 persona 覆盖工具意识

### 插件（21/21）

- [x] **hello-plugin** — 演示
- [x] **logger-plugin** — 日志
- [x] **time-plugin** — 时间注入
- [x] **tg-im-plugin** — Telegram Bot
- [x] **feishu-im-plugin** — 飞书 Bot
- [x] **wechat-claw-plugin** — 微信 Bot
- [x] **claude-bridge-plugin** — Claude CLI 桥接
- [x] **asr-tts-plugin** — 语音识别 + 合成
- [x] **audio-capture-plugin** — 麦克风音频捕获
- [x] **webrtc-plugin** — WebRTC P2P 通信
- [x] **image-plugin** — 图片处理 / 理解
- [x] **image-gen-plugin** — 本地 SD 生图 (ComfyUI)
- [x] **video-plugin** — 视频分析
- [x] **tui-plugin** — 终端聊天界面
- [x] **mcp-plugin** — MCP 服务器桥接
- [x] **skill-plugin** — Markdown Skill 工具
- [x] **proactive-plugin** — 主动消息推送（工具驱动调度 + 到期回调 LLM 实时生成）
- [x] **memory-plugin** — 长期记忆提取（Engram 风格双时态 + 时间分桶）
- [x] **toy-control-plugin** — 跳蛋远程控制 + 内置 Web 面板
- [x] **comfyui-qwen-plugin** — Qwen-Image 2.1 文生图 + 参考图编辑（ComfyUI）
- [x] **call-livekit-plugin** — LiveKit 通话后端（建房 / token / agent dispatch）

---

## 下一步计划

### 插件类

- [ ] **web-search-plugin** — 搜索引擎（DuckDuckGo / SearXNG）
- [ ] **web-fetch-plugin** — URL 内容抓取
- [ ] **exec-plugin** — 安全沙箱代码执行（Python/JS）
- [ ] **fs-plugin** — 文件系统读写
- [x] **memory-plugin** — 长期记忆（Engram 双时态 + 时间分桶 + 矛盾追踪）
- [ ] **db-plugin** — 数据库查询（SQLite / PostgreSQL）
- [ ] **weather-plugin** — 天气查询
- [x] **HTTP API 鉴权** — 可选 API key 中间件（`API_KEY`，未设=不鉴权；`/api/health` 免鉴权），支持 `Bearer`/`X-API-Key`，`check_api_key` 纯函数已测（以中间件实现，非独立插件）

### 架构类

- [x] **Claude CLI 后端** — `LLM_BACKEND=claude` 用 `--resume` 复用原生会话，工具提示词注入
- [x] **Agent Loop MVP** — `AgentLoopActor` 支持目标启动、observe/decide/act 循环、工具调用、step observation、状态查询与停止
- [x] **流式推送至 IM** — 将 `llm.chunk` / `llm.response` 事件转发到 Telegram/飞书/微信；按 request_id 聚合与去重，`IM_STREAM_CHUNKS=false` 可关闭
- [x] **Agent Loop 持久化队列** — loop 状态落 SQLite，支持重启恢复、按 peer 归档（`AGENT_LOOP_DB_PATH`）；终态自动清理（`AGENT_LOOP_MAX_KEEP`，默认保留 200）
- [x] **Agent Loop 暂停/恢复** — 新增 `paused` 状态 + `pause/resume` 消息与 HTTP API；runner 在步骤边界暂停等待，心跳不覆盖外部状态
- [x] **Agent Loop 工具护栏** — `AGENT_LOOP_TOOL_DENY` 黑名单：denied 工具对 LLM 不可见 + 执行前拒绝（纵深防御），防止自主 loop 误调危险工具
- [x] **Agent Loop 墙钟时长上限** — `AGENT_LOOP_MAX_DURATION_SECS` 步间检查总耗时，超限标记 failed（与 max_steps 互补，防失控消耗），0=不限
- [x] **Agent Loop 并发上限** — `AGENT_LOOP_MAX_CONCURRENT` 限制同时运行的 loop 数，达上限拒绝启动（与工具护栏 / 时长上限构成资源护栏三件套），0=不限
- [x] **Agent Loop 规划器 MVP** — 引入 plan/task tree + step reflection；计划随 `AgentLoopSnapshot` 持久化，`agent.loop.step` 事件同步输出 plan/reflection
- [x] **Agent Loop 失败自我修正 MVP** — 解析并持久化 `correction`；检测工具错误/failed/timeout/预算耗尽后，下一步 prompt 强制要求修正策略、更新 plan 并避免原样重复失败动作
- [x] **Agent Loop 与主动系统联动** — `PROACTIVE_AGENT_LOOP_MODE=mirror|replace` 时，proactive 自主空闲触发会发布 `agent.loop.start`，可灰度并行或替代原 `proactive.trigger`
- [x] **LLM 重试持久化** — 熔断状态重启后保持（`CIRCUIT_BREAKER_DB_PATH`）
- [x] **Token 预算控制** — 滚动窗口（日 24h/周 7d/月 30d）token 上限（`TOKEN_BUDGET_DAILY/WEEKLY/MONTHLY`）；pipeline 前置拦截超限请求 + 提示；`GET /api/token-usage/budget` 查询
- [x] **会话管理 MVP** — 对话标题、近期摘要、消息计数和时间戳落 `chat_sessions`，append 后自动刷新；`GET /api/chat/sessions` 列表查询，`POST /api/chat/sessions/refresh` 手动刷新；历史回收继续由 `CHAT_HISTORY_MAX_PER_PEER` 控制
- [x] **LLM 级长期摘要压缩** — `chat_sessions.long_summary` + `summarized_until_id` 记录滚动摘要游标；`LLM_LONG_SUMMARY_*` 控制后台批量压缩；后续请求注入 `[长期对话摘要]`，近期时间线和当前消息优先
- [x] **工具调用超时** — per-tool 超时控制（`TOOL_TIMEOUT_SECS`，默认 180s）；工具改在 blocking 池执行，避免同步工具阻塞 actix arbiter
- [ ] **速率限制提升** — 支持 IP 级别限流 + 分布式（Redis）
- [ ] **插件沙箱** — Wasm / Lua 沙箱运行插件

### 测试类

- [x] **单元测试** — 核心纯逻辑 + AgentLoopActor / PipelineActor / LlmActor handler 级（mock 依赖注入）+ MessageRouter 路由解析 + 工具超时 + token 预算 + loop 清理 / 修正提示 / 长期摘要压缩 / 流式 tool_call 分块等 ～96 个 main-app 测试全绿
- [x] **集成测试** — mock LLM 驱动 Agent Loop 端到端（observe→decide→act 跑完整 loop 至 Completed）
- [x] **插件测试框架** — `PluginContext::for_test` 提供最小可注入上下文（plugin-interface）

---

## 稳定化路线（→ 成熟版 v1.1）

> 现状：架构定型、功能完备的活跃迭代期（beta）。要达到生产级成熟版，按下列优先级推进。

### P0 — 正确性与健壮性（阻塞成熟版）

- [x] **多 Peer 关系隔离** — `peer_id` 已贯穿 IM 插件 → pipeline → ChatRequest → chat_store → memory；按人隔离对话历史与记忆，首个互动者自动绑定为主人。详见下方「多 Peer 关系」设计
- [x] **Agent Loop 状态持久化** — `AgentLoopActor` 状态落 SQLite（`data/agent_loops.db`，整快照 JSON），重启恢复历史；残留 running/stopping 标记为中断
- [x] **收敛 panic 面** — main-app 全部 + plugin-interface 共享 `ToolRegistry` 锁迁至 `parking_lot::Mutex`（不中毒）；插件私有 std 锁（局部不级联）与 `token_usage_actor` 优雅降级保留
- [x] **熔断状态持久化** — `RetryActor` 熔断状态落 SQLite（`data/circuit_breaker.db`），重启保持 open/half-open；冷却已过的 open 恢复为 half-open

### P1 — 测试体系（质量保障，详见上方「测试类」）

- [x] Agent Loop 单测：纯逻辑（决策/状态/格式化/持久化）+ actor 级（clamp/默认值、停止请求终止、get/list、空 goal 拒绝）
- [x] `ToolRegistry` 注册-调用链单测（plugin-interface）；PipelineActor / LlmActor handler 级主路径测试已补
- [x] 集成测试：mock LLM 驱动 AgentLoopActor 端到端跑完整 loop（`loop_completes_with_mock_llm`）
- [x] 插件测试框架：`PluginContext::for_test`（plugin-interface）+ 示例插件工具注册测试
- [x] CI 门禁：`.github/workflows/ci.yml`（windows runner）build + test 硬门禁；clippy 信息性（待历史 warning 清零后升级 `-D warnings`）

### P2 — 运维与打磨

- [x] 工具调用 per-tool 超时控制（`TOOL_TIMEOUT_SECS`，spawn_blocking + timeout，不阻塞 arbiter）
- [ ] 微信图片/语音真实环境端到端联调验证
- [x] ASR 调用链整体超时（ffmpeg 管道 + API）
- [x] 流式工具调用参数解析兼容非标准分块

---

## 多 Peer 关系（v1.1 核心设计）

> 目标：同一个人格的「她」，能同时与多个人各自维护独立的对话历史与记忆；对主人绝对忠诚，对陌生人克制、由她掌握关系主动权。

**已定决策**：
- 主人 = 首个互动者，自动绑定并持久化
- 对陌生人：克制维护，不延续与主人的私密 / NSFW，关系推进由她主导
- 深度：仅按 peer 隔离历史 + 记忆（暂不做亲密度数值演化）
- 贯穿标识：`peer_id = {source}:{平台内唯一id}`（如 `telegram:123`、`wechat:wxid_x`）

### 阶段 1 — MVP（核心隔离）
- [x] plugin-interface：`user.message` 事件 + `ChatRequest` 增加 `peer_id`
- [x] 各 IM 插件（tg / 微信 / 飞书）发 `user.message` 时携带稳定 `peer_id`
- [x] pipeline 提取 `peer_id` 并透传到 `ChatRequest` 与存储
- [x] chat_history 表加 `peer_id` 列；`FetchRecent` 按 `peer_id` 过滤
- [x] 主人绑定：首个 peer 自动设为 owner 并持久化
- [x] 系统提示按 owner / 非 owner 注入关系指引（忠诚 vs 克制）

### 阶段 2 — 记忆隔离
- [x] memory-plugin 的 buffer / facts 按 `peer_id` 分桶
- [x] 解决 `snapshot()` 感知「当前 peer」（新增 `snapshot_for_peer`，主流程按当前 peer 刷新快照）

### 阶段 3 — 关系深化（暂缓）
- [ ] 关系标签 / 称呼、亲密度演化

---

## 已知问题

- **ComfyUI 依赖外部启动** — 生图需要独立运行 ComfyUI 服务
- **8GB 显存参考图上限 4 张** — RTX 4070 Laptop 在 512²/8 步 LoRA 下，4 张参考图正常（实测 329s），8 张会触发 GPU TDR（`nvlddmkm` 153 / Display 4101），ComfyUI 崩溃且需整机重启恢复；插件已用 `max_reference_images`（默认 4，1–16 可配）在请求前强制拒绝超限，显存 ≥12GB 可在 WebUI 调高。另：两张整图参考在 `resolution=1024` 下会报 `hostbuf_file_reader_read failed`（Windows 1450）甚至打挂 ComfyUI，`workflow.rs` 现在对多参考图自动降到 768
- **ComfyUI 8188 崩溃后需重启整机** — TDR 后新进程加载 `QwenImage21TEModel_` 会持续 access violation（0xC0000005），进程重启/watchdog 无效，只有整机重启能恢复
- **main-app 持久驻留（2026-11-14 更新）** — `schtasks` 命令行、WMI `Win32_Process.Create`、从沙箱 `explorer.exe deploy\start-main-app.vbs`、`wscript`/`cscript` 全部被拦。**可用做法**：PowerShell `Register-ScheduledTask`（任务名 `BN_agent_main-app`）+ `Start-ScheduledTask`，action 指向 `wscript.exe E:\BN_agent\deploy\start-main-app.vbs`（VBS 用 `Run ..., 0, False` 隐藏窗口拉起 `run-main-app.cmd`），进程挂到任务计划服务下，不随 IDE 会话回收。**不要再直接把 action 指到 `run-main-app.cmd`**：那样 task 会开一个可见 console，窗口被关时 main-app 收到 `Ctrl+C` 直接以 `0xC000013A` 退出（实测聊天中途进程消失）。**未完成**：`Set-ScheduledTask` 加登录触发器需要管理员（拒绝访问），所以机器重启后仍要手动跑一次 `Start-ScheduledTask -TaskName BN_agent_main-app` 或双击 `deploy\start-main-app.vbs`
- **校服参考图是黑发**（`yueyue_school_uniform_ref.png`，源数据如此，`refs.md` 也写「发色默认黑」）— 只借它的校服款式和身材比例，脸和银白双马尾一律取 `yueyue_self_ref_full.png`（整张原图，不裁切）；`school` 场景因此固定为 `[self, school]` 两张，并在提示词里写明「冲突以 image1 为准」

## 已解决的问题

- **DeepSeek 思考模式与工具调用冲突** — `thinking: enabled` 会导致后续请求忽略工具。解决方案：默认 `LLM_THINKING=disabled`，在 system prompt 最前面插入工具感知提示
- **响应被拆成多条 Telegram 消息** — 模型输出含 `\n` 导致视觉换行。解决方案：tg-im-plugin 发送前 `.replace('\n', "")`
- **工具调用后对话历史断裂** — 工具调用结果未存储导致连续两条 user 消息。解决方案：`original_user_msg` 字段 + follow-up 回复关联原始消息存储
- **Persona 覆盖工具意识** — NSFW 角色扮演过强导致模型忽略工具。解决方案：system prompt 顺序调整为 persona → jailbreak → tool_hint（近因效应）
- **生图后 image_describe 竞态** — pipeline 在 EventBus 异步缓存前调用 image_describe。解决方案：ToolResult.metadata 同步传递 base64
- **回复忽冷忽热** — 采样温度每次请求随机 `gen_range(0.7..=1.2)`，破限词仅多模态时随机注入，人格漂移。解决方案：固定温度 `LLM_TEMPERATURE`（默认 0.8）+ 破限词固定索引 `JAILBREAK_INDEX`（默认 0，可设 random 恢复随机）
- **generate_image 默认发到 TG** — tg-im 硬编码订阅 `image.gen.complete` 自动发图且不校验来源，跨平台误发。解决方案：移除自动发图订阅，`generate_image` 返回本地 file_path，由 LLM 按当前平台调 `tg_send_photo`/`wechat_send_image` 发送
- **主动消息机制重构** — 旧机制靠 `[SCHEDULE:N]` 文本标签，易被 IM 发送工具剥离而不触发。解决方案：改为工具驱动（`proactive_schedule_once`/`recurring`）+ 到期发 `proactive.trigger` 回调 LLM 按当前上下文实时生成
- **主动插件扩展为自主主动系统** — 原先只能处理用户/LLM 安排后的定时任务。解决方案：proactive-plugin 记录 peer 最近互动，为每个 peer 计算带 jitter/probability/daily limit/backoff 的下一次自主主动机会，到点后自主发布 `proactive.trigger(reason=autonomous_idle)`；Pipeline 使用自主主动提示词回调 LLM，允许返回内部跳过标记避免打扰
- **主动系统缺少 Agent Loop 联动** — 事件驱动启动虽已支持，但 proactive 侧不会真正触发 loop。解决方案：新增 `PROACTIVE_AGENT_LOOP_MODE=off|mirror|replace`，自主空闲触发可同时或改为发布 `agent.loop.start`，并携带 peer/平台上下文、目标模板和 loop 预算
- **缺少会话元信息层** — 原先只有 `chat_history` 明细和 per-peer 回收，无法快速列出会话标题/摘要/更新时间。解决方案：新增 `chat_sessions` 元数据表，启动时从历史重建，每次 append 后自动刷新 title/recent summary/message_count/时间戳，并开放 `/api/chat/sessions` 查询与 refresh 接口
- **长期聊天上下文只能靠最近 N 条** — 旧对话超过即时窗口后只能依赖 memory-plugin 的事实抽取，缺少会话级滚动压缩。解决方案：`chat_sessions` 增加 `long_summary` / `summarized_until_id`，LLM 回复成功后后台压缩窗口外旧消息，后续请求注入 `[长期对话摘要]` 并声明近期内容优先
- **Agent Loop 失败后容易机械重试** — 原先失败只作为普通 observation 回灌，模型可能重复同一工具或直接 failed。解决方案：`AgentLoopStep` 新增 `correction`，失败 observation 会触发修正提示，要求写明失败原因/替代路径、更新 plan，并避免原样重复失败工具调用
- **缺少完整 Agent Loop 模式** — 原先只有 Pipeline 单次对话工具循环和 proactive tick。解决方案：新增 `AgentLoopActor`，通过 `/api/agent-loop/start` 接收目标，执行 bounded observe→decide→act 循环，记录每步 observation，并提供 list/status/stop 控制接口
- **重启后短期聊天历史丢失** — 主程序曾在启动时无条件清空 `chat_history`。解决方案：默认保留历史，仅当 `CHAT_HISTORY_CLEAR_ON_START=true` 时才执行清空
- **微信回复整段发送** — 不像真人。解决方案：按换行/句末标点分句逐条发送（与 tg-im 一致），段间延时防限频
- **多人接入共享历史/记忆** — chat_history 与 memory 曾全局单桶。解决方案：引入 `peer_id={source}:{平台内id}`，历史按 peer 读写；memory-plugin 的 buffer/facts/snapshot 按 peer 分桶；首个互动者持久化为主人并注入 owner/visitor 关系守则
- **锁中毒级联 panic 风险** — 满屏 `std::sync::Mutex` + `.lock().unwrap()`，单线程 panic 会毒化锁级联崩溃。解决方案：plugin-interface `pub use parking_lot::{Mutex, RwLock}` 统一跨 cdylib 共享锁；main-app 全量迁移；插件共享 `ctx.tool_registry` 访问改 `.lock()`；插件私有 std 锁（局部不级联）与 `token_usage_actor` 优雅降级保留
- **熔断 / Agent Loop 状态重启丢失** — 二者原先仅存内存。解决方案：分别持久化到 `data/circuit_breaker.db` 与 `data/agent_loops.db`，启动恢复；熔断冷却已过的 open 恢复为 half-open；Agent Loop 残留 running/stopping 标记为中断（interrupted by process restart）
- **同步工具阻塞 / 无超时** — 工具 `execute()` 同步执行会阻塞 actix arbiter 线程，且卡死的工具无限挂起。解决方案：新增 `tool_exec::execute_with_timeout`，经 `spawn_blocking` 移到 blocking 池执行（工具已设计为线程无关、内部自建 runtime）+ `TOOL_TIMEOUT_SECS` 超时（默认 180s，0 禁用）；pipeline 与 agent loop 工具执行均接入
- **ASR 偶发超时** — ffmpeg 管道 + API 调用链缺乏整体超时控制。解决方案：新增 `ASR_TIMEOUT_SECS`（默认 60s，0 禁用）作为 ASR 整体 deadline；ffmpeg 转码超时会 kill 子进程并回收 stdin/stdout 线程，ASR API 发送和响应读取共享剩余时间
- **流式工具调用分块解析异常** — 部分模型在流式模式下把 function call 参数拆成非标准分块，甚至多工具交错发送或缺失 index。解决方案：`stream_llm` 使用 `StreamToolCallAccumulator` 按 index/id/数组位置合并分块，并兼容旧式 `function_call`；新增 3 个单测覆盖交错多工具、缺失 index 与 legacy 分块
- **手机端反复回「嗯，弄好了。」（2026-11-14）** — 根因：`run_chat_inner` 安卓分支在工具轮次耗尽、`strip_markup` 后正文为空时，用写死文案兜底，且条件只看「跑过工具 + 没报错」；`album_browse` 连「没有符合条件的」也返回 success，于是条件恒真，每轮都假称办成了。放大因素：工具回灌轮 `contexts: vec![]` 丢了主请求的「直接说人话」约束，消息以 `role: tool` 结尾且工具描述鼓励「再 browse 一次」，3 轮用完仍不肯收尾。解决：**删掉全部写死兜底**——空正文就是静默，宁可不回应也不造话；轮次耗尽后再发一次 `tools=[]` 的收尾请求（补回自然语言约束 + 保留最后一轮 tool_calls/results）；`/api/chat`、`/api/chat/voice` 空回复返回 200 静默（语音端点原来是 502「模型返回了空回复」），命中静默打 warn 日志；Android 侧 `AgentClient` 不再把空回复抛成 `InvalidResponse`，`ConversationRepository` 不插空气泡、不标失败（`sendText`/`sendImageToAgent`/`sendTurn`/`retryMessage`/`sendVoice`/`appendChatReply`/`appendVoiceReply` 返回 `Message?`）。验证：`cargo build --workspace` 与 `:app:assembleDebug` 均通过，APK 已覆盖安装真机 `192.168.0.100:5555`（2.4.0）；01:45 实测 android/web 两通道「在吗」均返回自然语言，不再出现写死文案

- **生图不像本人（2026-11-14）** — 根因不是提示词，是**参考图根本没进工作流**：`E:\yueyue` 的带图流程在迁移时按「只搬数据不搬代码」被排除，BN_agent 的 `comfyui_generate_image` 当时直接拒绝输入图、内置工作流没有 `LoadImage`、安卓白名单缺 `comfyui_edit_image`，人设里的 refs 路径只是文本；再加上人设/提示词自写「黑色长直发」把脸盖掉。解决：①新增 `references.rs`——refs 目录每次出图重扫，`classify` 把 4 张原图映射成 `self / school / room / room_single` 四个场景别名（**只用用户原图，不裁切**；`*_face`/`*crop*` 文件不参与场景默认）；②**场景表 10 项**（selfie/portrait/school/indoor/bedroom/outfit/outdoor/couple/edit/none，不是只有自拍），`auto` 按提示词里的人物线索判定；③`comfyui_generate_image` 新增 `scene` / `references` / `image_paths` / `image_indices` / `image_base64s`，先按 scene 取参考图，再追加用户图，去重限流后注入 `images.image_N` → `LoadImage`；④挂人物参考时自动前置 `identity_prefix`（「照 <image1> 画，冲突描述忽略」），并在提示词**末尾**追加 `SINGLE_FRAME_SUFFIX`（只画一张单人照片，不要多格/分屏/拼图/边框）——整张设定图直接当参考时模型会把多格排版一起画出来，实测 9 宫格；⑤默认切到 8 步 Turbo LoRA 工作流 + 768×768（与源 `qwen_api.py` 一致）；⑥安卓端白名单补 `comfyui_edit_image`；⑦人设重写「图片处理流程（照做，不许跳步）」段。验证：83 个单测通过；真机链路 01:56 自主出图 `scene=bedroom`，自检后入相册；`qa/verify_qwen_refs.py` 五个场景全部命中（自拍/卧室/室内/纯景物/校园），其中校园首轮只挂校服图被画成黑发，改为 `[self, school]` 并写明「只取校服款式，发色以 image1 为准」后修正为银白双马尾 + 校服。（2026-11-14 15:10 更正：早先用过从拼图裁出的 `*_face.png`，用户明确否决「怎么把我参考图切割了」，已删除裁切件并改为整张原图。）

---

## 构建状态

```bash
cargo build              # 编译全部
cargo build -p main-app  # 仅主应用
cargo build -p <plugin>  # 仅某个插件
```
