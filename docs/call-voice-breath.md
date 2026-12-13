# 通话气息层（让悦悦说话带喘）

> 目标：语音通话里听到的不是 TTS 干声，而是**有呼吸、句尾带喘、贴耳**的声音。
> 全部在 `call-livekit-plugin`（生产通话链路）里做，不加网络环节、不加延迟。

## 1. 链路位置

```
8877 /api/tts_stream (PCM, 32k)
   → agent.rs: downmix → resample 48k
   → breath::VoiceFx.process  ← 新加，逐样本，零延迟
   → push_pcm48 → NativeAudioSource(48k) → 对端
```

改动文件：

| 文件 | 作用 |
| --- | --- |
| `plugins/call-livekit-plugin/src/breath.rs` | DSP：气声混入 / 微合唱 / 呼吸起伏 / 小房间混响 + 句尾片段 |
| `src/agent.rs` | `speak_piece` 里接上处理链；整轮收尾按概率插片段 |
| `src/config.rs` | 10 个 `voice_*` 配置项（json / 环境变量都能设） |
| `config_schema.json` | 插件配置面板字段 |
| `tools/gen_breath_clip.py` | 合成句尾气息片段（不需要真人素材） |

`speak_piece` 里两处 `resample_mono(...48_000)` 之后各加了一行 `session.process_voice(&mut pcm48)`。

片段刻意**不**在 `speak_piece` 里插：一条回复会被切成好几段播，而且最后一段以句号结尾时根本没有
tail 分支。所以统一放在**整轮收尾**（tail 块之后）按概率发一次，发之前重新拿 `speaking` permit，
被打断（generation 变了）就不发。

## 2. DSP 在做什么

- **气声混入**：2s 循环带通白噪（≈1.2–5.5kHz），乘人声包络。包络快起慢落（28ms / 160ms），
  所以每个字缝里有气、每句话说完还有一口"余气"。静音处也保留 12% 的气声底噪。
- **微合唱**：两路 18/23ms 变延迟（±1.5ms，0.23/0.31Hz）。湿声先过 900Hz 高通再叠加，
  只加空气感，不削 300–1.2k 的胸腔共鸣（等功率交叉会让低频掉 2–3dB，已避开）。
- **呼吸起伏**：0.4–2Hz 慢 LFO，只调制气声，人声主干音量不动 → 可懂度不掉。
- **小房间混响**：Schroeder 双梳 + 全通，尾巴 ~0.25s，湿声很浅，只给"贴耳"的空间感。
- **句尾片段**：`voice_moan_clip` 的 wav 自动转 48k、两端 25ms 淡化，前面垫 160ms 静音，
  按 `voice_moan_prob` 概率插在**整轮回复**之后（走同一条 TTS 轨，对端听不出是拼的）。

实测（`tmp_voice_test.wav` 5.9s → 48k，默认参数）：

| 频段 | 变化 |
| --- | --- |
| 20–300Hz | −0.6 ~ 0 dB（共鸣保住） |
| 300–1200Hz | −1.0 dB |
| 1200–2500Hz | +1.2 dB |
| 2500–6000Hz | **+5.2 dB**（气声） |
| 6000–12000Hz | +4.3 dB |
| 总 RMS | −0.6 dB，峰值 −8 dBFS（不削顶） |

## 3. 参数速查（想要什么改哪个）

| 想要 | 调 |
| --- | --- |
| 呼吸更明显 | `voice_air` 0.32 → 0.42（到 0.5 开始糊字） |
| 更"贴耳/枕头边" | `voice_reverb` 0.12 → 0.18，`voice_chorus` 0.30 |
| 起伏更急、更像喘 | `voice_flutter_hz` 1.2–1.6，`voice_flutter_depth` 0.25 |
| 更软、少齿音 | `voice_chorus` 0.30，`voice_air` 0.28 |
| 句尾更频繁出气 | `voice_moan_prob` 0.45 → 0.8，`voice_moan_gain` 1.2 |
| 想听干声对比 | `voice_fx_enabled: false` |

只加处理、不插片段：`voice_moan_clip` 留空。

## 4. 部署

```powershell
# 1) 停 main-app（dll 被占用时 cargo 会报 LNK1104: 无法打开 call_livekit_plugin.dll）
# 2) 重新编译插件
cd E:\BN_agent
cargo build -p call-livekit-plugin
# 3) 起 main-app（deploy\run-main-app.cmd 或 start-all.ps1）
```

`state.config` 和 `VoiceFx` 都在**进房时**建，所以要改参数必须重启 main-app，
不能指望一通电话中途生效。每次进房日志会有一行确认：

```
声音气息层：chain=on air=0.32 chorus=0.24 reverb=0.12 flutter=0.85Hz/0.16 gain=-1.0dB clip=on prob=0.45
```

## 5. 不上线先试听

不起 LiveKit、不打电话，直接把一段 wav 过真实链路：

```powershell
cd E:\BN_agent
$env:BN_BREATH_IN  = 'E:\BN_agent\tmp_voice_test.wav'      # 任意 32k/48k TTS wav
$env:BN_BREATH_OUT = 'E:\BN_agent\qa\breath_ab_wet.wav'
$env:BN_BREATH_CLIP= 'E:\BN_agent\data\yueyue\voice\breath_soft.wav'   # 可省
# 参数覆盖（都可省，默认 = BreathCfg::default）
$env:BN_AIR = '0.32'; $env:BN_CHORUS = '0.24'; $env:BN_REVERB = '0.12'
$env:BN_FLUTTER_HZ = '0.85'; $env:BN_FLUTTER_DEPTH = '0.16'
$env:BN_GAIN_DB = '-1'; $env:BN_CLIP_GAIN = '1.2'
cargo test -p call-livekit-plugin --lib -- --ignored preview_wav --nocapture
```

现成的 A/B：`qa/breath_ab_dry.wav`（原始 TTS，48k）对 `qa/breath_ab_wet.wav`
（当前线上参数 + 句尾片段）。

单元测试：`cargo test -p call-livekit-plugin --lib breath::`（4 个：不削顶、静音有余气、关掉是直通、片段按概率出）。

## 6. 片段素材

合成（够用、无版权问题）：

```powershell
python tools\gen_breath_clip.py                          # → data\yueyue\voice\breath_soft.wav (1.15s)
python tools\gen_breath_clip.py --kind deep              # → breath_deep.wav (1.6s，更重)
```

换真人素材的要求：单人、近麦、无背景音、48k 或 32k 单声道最好；单个片段 0.8–1.6s；
不要带明显词句（一有字就会被 ASR 当成人声/回声）。放 `data/yueyue/voice/`，
把 `voice_moan_clip` 指过去即可，重采样和淡化由 Rust 侧负责。

多个片段想做随机轮换：现在是单文件，轮换要改 `VoiceFx::maybe_moan` 成 `Vec<Vec<i16>>` 按 rng 取下标。

## 7. 另一条更狠的路线：TTS 端

处理链是"给干声加气"，GSV 是"直接合成带气的声音"，两条可以叠加：

- `/api/tts_stream` 的**参考音频决定音色和语气**。换一段带喘的参考音频（同一个人的），
  合成出来自带气息，比后处理自然得多；比后处理更吃显存（8GB 上要跟生图互斥）。
- 文本里在停顿处插 `…` 或逗号，GSV 会拉长气口；部分实现认 `[breath]` 这类标记，
  要看 `E:\yueyue\call` 那边的文本预处理有没有白名单。
- 顺序建议：**TTS 端先带一半气 → 处理链只补一点点**（`voice_air` 0.18 左右），
  两边都拉满会糊。

## 8. 会被对面"吃掉"的坑

- 微信/QQ 默认开**主动降噪 + AEC**，气声是它最爱砍的东西。测试优先用浏览器通话页 / Discord。
- 对端开"噪声抑制"等级高时，2.5k 以上的气声会被削掉一半，这时候把 `voice_air` 提到 0.4、
  `voice_flutter_depth` 提到 0.2，让包络起伏更明显（起伏比纯噪声更容易穿过降噪）。
- 片段音量别超过人声（`voice_moan_gain` > 2.2 会像贴了层白噪）。
