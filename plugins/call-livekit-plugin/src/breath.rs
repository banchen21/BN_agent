//! 气息层（breath / arousal chain）：把 TTS 干声做成"带喘"的贴耳质感。
//!
//! 输入输出都是 **48k 单声道 i16**（`NativeAudioSource` 的格式），四段串联：
//!
//! 1. **气声混入** —— 带通白噪（≈1.2k–5.5kHz）乘人声包络，字缝、句尾自动出气；
//!    包络快起慢落（28ms / 160ms），所以一句话说完还会"余一口气"。
//! 2. **微合唱** —— 两路 18/23ms 变延迟（±1.5ms，0.23/0.31Hz），削掉 TTS 的硬边，
//!    带来那种音频"贴脸"的柔软感。
//! 3. **呼吸起伏** —— 0.4–2Hz 慢 LFO 只调制气声，整体音量不动，保住可懂度。
//! 4. **小房间混响** —— Schroeder 双梳 + 全通，尾巴 ~0.25s，湿声很浅，只给空间感。
//!
//! 末尾软限幅。全程 f32 内部，块间状态连续（可以按 10ms 一块喂，不会有接缝）。
//!
//! 另一半是 `VoiceFx::maybe_moan`：句尾按概率插一段预录的气息片段（wav），
//! 走的就是同一条 TTS 音轨，对端听不出是拼的。

use std::f32::consts::TAU;

use crate::config::CallConfig;
use crate::voice::{resample_mono, wav_to_pcm16};

/// 音轨采样率（与 `publish_tts_track` 一致）。
pub const SR: u32 = 48_000;
const SRF: f32 = SR as f32;

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

// ── 配置 ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct BreathCfg {
    pub enabled: bool,
    /// 气声最大混入比（0..1）。0.25~0.35 是"有呼吸"，0.5+ 会开始糊字。
    pub air: f32,
    /// 合唱湿声占比（0..0.8）。
    pub chorus: f32,
    /// 混响湿声占比（0..0.8），0.08~0.15 只给空间感。
    pub reverb: f32,
    /// 呼吸起伏频率 Hz。
    pub flutter_hz: f32,
    /// 起伏深度（0..0.9）。
    pub flutter_depth: f32,
    /// 输出增益 dB（气声叠进来会略微变响，默认 -1）。
    pub gain_db: f32,
}

impl Default for BreathCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            air: 0.30,
            chorus: 0.22,
            reverb: 0.10,
            flutter_hz: 0.85,
            flutter_depth: 0.14,
            gain_db: -1.0,
        }
    }
}

impl BreathCfg {
    pub fn from_config(config: &CallConfig) -> Self {
        Self {
            enabled: config.voice_fx_enabled,
            air: config.voice_air.clamp(0.0, 1.0),
            chorus: config.voice_chorus.clamp(0.0, 0.8),
            reverb: config.voice_reverb.clamp(0.0, 0.8),
            flutter_hz: config.voice_flutter_hz.clamp(0.1, 8.0),
            flutter_depth: config.voice_flutter_depth.clamp(0.0, 0.9),
            gain_db: config.voice_gain_db.clamp(-24.0, 12.0),
        }
    }
}

// ── 基础元件 ──────────────────────────────────────────────────────────────

struct Comb {
    buf: Vec<f32>,
    idx: usize,
    store: f32,
    fb: f32,
    damp: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            idx: 0,
            store: 0.0,
            fb: 0.76,
            damp: 0.30,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.buf[self.idx];
        self.store = y * (1.0 - self.damp) + self.store * self.damp;
        self.buf[self.idx] = x + self.store * self.fb;
        self.idx = (self.idx + 1) % self.buf.len();
        y
    }
}

struct Allpass {
    buf: Vec<f32>,
    idx: usize,
    g: f32,
}

impl Allpass {
    fn new(len: usize, g: f32) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            idx: 0,
            g,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let delayed = self.buf[self.idx];
        let y = -self.g * x + delayed;
        self.buf[self.idx] = x + self.g * y;
        self.idx = (self.idx + 1) % self.buf.len();
        y
    }
}

/// 生成一段可循环的带通白噪（峰值归一化 + 首尾交叉淡化，循环点上不出爆音）。
fn bandpass_noise(len: usize, fc: f32, q: f32) -> Vec<f32> {
    let w0 = TAU * fc / SRF;
    let alpha = w0.sin() / (2.0 * q);
    let a0 = 1.0 + alpha;
    let b0 = alpha / a0;
    let b2 = -alpha / a0;
    let a1 = -2.0 * w0.cos() / a0;
    let a2 = (1.0 - alpha) / a0;

    let mut rng: u32 = 0x2545_F491;
    let (mut x1, mut x2, mut y1, mut y2) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        let x = (rng as f32 / u32::MAX as f32) * 2.0 - 1.0;
        let y = b0 * x + b2 * x2 - a1 * y1 - a2 * y2;
        x2 = x1;
        x1 = x;
        y2 = y1;
        y1 = y;
        out.push(y);
    }

    let peak = out.iter().fold(0.0f32, |m, v| m.max(v.abs())).max(1e-6);
    let k = 0.35 / peak;
    for v in out.iter_mut() {
        *v *= k;
    }

    let fade = (0.02 * SRF) as usize;
    let n = out.len();
    if n > 2 * fade {
        for i in 0..fade {
            let w = i as f32 / fade as f32;
            let j = n - fade + i;
            out[j] = out[j] * (1.0 - w) + out[i] * w;
        }
    }
    out
}

fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.985;
    if x.abs() <= KNEE {
        x
    } else {
        let over = (x.abs() - KNEE) / (1.0 - KNEE);
        let y = KNEE + (1.0 - KNEE) * over.tanh();
        x.signum() * y.min(1.0)
    }
}

// ── 主处理链 ──────────────────────────────────────────────────────────────

pub struct BreathChain {
    cfg: BreathCfg,
    att: f32,
    rel: f32,
    env: f32,
    noise: Vec<f32>,
    noise_pos: usize,
    lfo: f32,
    ring: Vec<f32>,
    ring_pos: usize,
    ch_phase: [f32; 2],
    /// 合唱湿声的高通状态：只让 900Hz 以上进合唱，保住 300–1.2k 的胸腔共鸣。
    ch_hp: f32,
    ch_hp_a: f32,
    combs: [Comb; 2],
    ap: Allpass,
    gain: f32,
}

impl BreathChain {
    pub fn new(cfg: BreathCfg) -> Self {
        // 实测 48k/1ms 起步的系数取整；a = 1 - e^{-1/(τ·fs)}
        let att = 1.0 - (-1.0 / (0.028 * SRF)).exp();
        let rel = 1.0 - (-1.0 / (0.160 * SRF)).exp();
        let gain = db_to_gain(cfg.gain_db);
        Self {
            cfg,
            att,
            rel,
            env: 0.0,
            noise: bandpass_noise(2 * SR as usize, 2_600.0, 0.7),
            noise_pos: 0,
            lfo: 0.0,
            ring: vec![0.0; 4096],
            ring_pos: 0,
            ch_phase: [0.0, 0.35],
            ch_hp: 0.0,
            ch_hp_a: 1.0 - (-TAU * 900.0 / SRF).exp(),
            // Schroeder 梳状延迟按 44.1k 的经典值折算到 48k
            combs: [Comb::new(1_836), Comb::new(1_743)],
            ap: Allpass::new(605, 0.5),
            gain,
        }
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn chorus_read(&mut self, base: f32, depth: f32, rate: f32, slot: usize) -> f32 {
        self.ch_phase[slot] += rate / SRF;
        if self.ch_phase[slot] >= 1.0 {
            self.ch_phase[slot] -= 1.0;
        }
        let delay = base + depth * (self.ch_phase[slot] * TAU).sin();
        let len = self.ring.len() as f32;
        let mut pos = self.ring_pos as f32 - delay;
        while pos < 0.0 {
            pos += len;
        }
        let i0 = pos.floor() as usize % self.ring.len();
        let i1 = (i0 + 1) % self.ring.len();
        let frac = pos - pos.floor();
        self.ring[i0] * (1.0 - frac) + self.ring[i1] * frac
    }

    /// 就地处理一段 48k 单声道 PCM。
    pub fn process(&mut self, pcm: &mut [i16]) {
        if !self.cfg.enabled || pcm.is_empty() {
            return;
        }
        let air = self.cfg.air;
        let chorus = self.cfg.chorus;
        let reverb = self.cfg.reverb;
        let flutter_hz = self.cfg.flutter_hz;
        let flutter_depth = self.cfg.flutter_depth;
        let denom = 0.20f32;

        for s in pcm.iter_mut() {
            let dry = *s as f32 / 32_768.0;

            // 1. 人声包络（快起慢落 → 句尾留一口气）
            let rect = dry.abs();
            let a = if rect > self.env { self.att } else { self.rel };
            self.env += a * (rect - self.env);

            let air_gain = air * (0.12 + 0.88 * (self.env / denom).min(1.0));
            let noise = self.noise[self.noise_pos];
            self.noise_pos = (self.noise_pos + 1) % self.noise.len();

            // 2. 呼吸起伏（只调制气声）
            self.lfo += flutter_hz / SRF;
            if self.lfo >= 1.0 {
                self.lfo -= 1.0;
            }
            let flutter = 1.0 + flutter_depth * (self.lfo * TAU).sin();
            let air_sample = noise * air_gain * flutter;

            // 3. 微合唱（先读再写，保证延迟环正确）
            let c0 = self.chorus_read(0.018 * SRF, 0.0015 * SRF, 0.23, 0);
            let c1 = self.chorus_read(0.023 * SRF, 0.0012 * SRF, 0.31, 1);
            let ch_wet = (c0 + c1) * 0.5;
            // 湿声先高通：不然 18/23ms 的梳状陷波会把基频削薄
            self.ch_hp += self.ch_hp_a * (ch_wet - self.ch_hp);
            let ch_wet = ch_wet - self.ch_hp;
            // 干声保持 0dB 不衰减，湿声只是叠上去（换成等功率交叉会让低频掉 2~3dB）
            let voiced = dry + ch_wet * chorus * 0.5;
            self.ring[self.ring_pos] = dry;
            self.ring_pos = (self.ring_pos + 1) % self.ring.len();

            // 4. 小房间混响
            let send = voiced + air_sample;
            let wet = (self.combs[0].process(send) + self.combs[1].process(send)) * 0.5;
            let wet = self.ap.process(wet);

            let mut out = voiced * (1.0 - 0.30 * reverb) + air_sample + wet * reverb * 2.4;
            out = soft_limit(out * self.gain);
            *s = (out * 32_767.0).round() as i16;
        }
    }
}

// ── 句尾气息片段 ──────────────────────────────────────────────────────────

/// 一条通话的音色状态：`BreathChain` + 可选的预录气息片段。
pub struct VoiceFx {
    chain: BreathChain,
    moan: Option<Vec<i16>>,
    moan_prob: f32,
    rng: u64,
}

impl VoiceFx {
    /// 完全直通（关闭声音特效、不插片段）。
    pub fn bypass() -> Self {
        Self {
            chain: BreathChain::new(BreathCfg {
                enabled: false,
                ..Default::default()
            }),
            moan: None,
            moan_prob: 0.0,
            rng: 0x9E37_79B9_7F4A_7C15,
        }
    }

    pub fn from_config(config: &CallConfig) -> Self {
        Self {
            chain: BreathChain::new(BreathCfg::from_config(config)),
            moan: load_clip(&config.voice_moan_clip, config.voice_moan_gain),
            moan_prob: config.voice_moan_prob.clamp(0.0, 1.0),
            rng: 0x9E37_79B9_7F4A_7C15,
        }
    }

    /// 是否有任何一段生效（气息链开，或有气息片段）。
    pub fn enabled(&self) -> bool {
        self.chain.enabled() || self.moan.is_some()
    }

    /// 一行状态，便于在通话日志里确认参数真的生效了。
    pub fn describe(&self) -> String {
        let c = &self.chain.cfg;
        format!(
            "chain={} air={:.2} chorus={:.2} reverb={:.2} flutter={:.2}Hz/{:.2} gain={:.1}dB clip={} prob={:.2}",
            if c.enabled { "on" } else { "off" },
            c.air,
            c.chorus,
            c.reverb,
            c.flutter_hz,
            c.flutter_depth,
            c.gain_db,
            if self.moan.is_some() { "on" } else { "off" },
            self.moan_prob
        )
    }

    pub fn process(&mut self, pcm: &mut [i16]) {
        self.chain.process(pcm);
    }

    fn next_f32(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 40) as f32 / (1u64 << 24) as f32
    }

    /// 句尾按概率给一段气息片段：`gap_ms` 静音起头，避免和最后一个字黏在一起。
    pub fn maybe_moan(&mut self, gap_ms: u32) -> Option<Vec<i16>> {
        let clip_len = self.moan.as_ref().map(|c| c.len()).unwrap_or(0);
        if clip_len == 0 || self.moan_prob <= 0.0 {
            return None;
        }
        if self.next_f32() > self.moan_prob {
            return None;
        }
        let mut out = vec![0i16; (SR as u64 * gap_ms as u64 / 1000) as usize];
        out.extend_from_slice(self.moan.as_ref()?);
        Some(out)
    }
}

/// 读 wav → 48k 单声道 i16，两端加 25ms 淡入淡出（拼接处不爆音）。
fn load_clip(path: &str, gain: f32) -> Option<Vec<i16>> {
    if path.trim().is_empty() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let (pcm, rate, channels) = wav_to_pcm16(&bytes).ok()?;
    let mono = crate::voice::downmix(&pcm, channels);
    let mut pcm48 = resample_mono(&mono, rate.max(1), SR);
    if pcm48.is_empty() {
        return None;
    }
    let g = gain.clamp(0.0, 3.0);
    for s in pcm48.iter_mut() {
        *s = (*s as f32 * g).clamp(-32768.0, 32767.0) as i16;
    }
    let fade = (0.025 * SRF) as usize;
    let n = pcm48.len();
    if n > 2 * fade {
        for i in 0..fade {
            let w = i as f32 / fade as f32;
            pcm48[i] = (pcm48[i] as f32 * w) as i16;
            pcm48[n - 1 - i] = (pcm48[n - 1 - i] as f32 * w) as i16;
        }
    }
    Some(pcm48)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_f32(key: &str, default: f32) -> f32 {
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(default)
    }

    fn sine(freq: f32, ms: u32, amp: f32) -> Vec<i16> {        let n = (SR as u64 * ms as u64 / 1000) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / SRF;
                (amp * 32_767.0 * (TAU * freq * t).sin()) as i16
            })
            .collect()
    }

    #[test]
    fn keeps_length_and_does_not_clip() {
        let mut chain = BreathChain::new(BreathCfg::default());
        let mut pcm = sine(220.0, 500, 0.8);
        let len = pcm.len();
        chain.process(&mut pcm);
        assert_eq!(pcm.len(), len);
        assert!(pcm.iter().any(|s| *s != 0));
        // 满载输入下也不能顶到 i16 边界
        assert!(pcm.iter().all(|s| s.abs() < 32_000));
    }

    #[test]
    fn air_shows_up_in_silence() {
        let mut chain = BreathChain::new(BreathCfg {
            air: 0.5,
            ..Default::default()
        });
        let mut head = sine(200.0, 300, 0.5);
        chain.process(&mut head);
        let mut tail = vec![0i16; SR as usize / 4]; // 250ms 静音
        chain.process(&mut tail);
        let energy: f64 = tail.iter().map(|s| (*s as f64).powi(2)).sum();
        assert!(energy > 1.0, "句尾应该有余气，实测能量 {energy}");
    }

    #[test]
    fn disabled_is_passthrough() {
        let mut chain = BreathChain::new(BreathCfg {
            enabled: false,
            ..Default::default()
        });
        let mut pcm = sine(180.0, 100, 0.3);
        let orig = pcm.clone();
        chain.process(&mut pcm);
        assert_eq!(pcm, orig);
    }

    #[test]
    fn moan_is_gated_by_probability() {
        let mut fx = VoiceFx::bypass();
        assert!(fx.maybe_moan(150).is_none());
        fx.moan = Some(vec![100; 480]);
        fx.moan_prob = 1.0;
        let tail = fx.maybe_moan(100).expect("prob=1 必出");
        assert_eq!(tail.len(), 4_800 + 480);
        assert!(tail[..4_800].iter().all(|s| *s == 0));
    }

    /// 手动试听：不起 LiveKit / 通话，把一段 wav 过一遍真实气息链。
    ///
    /// ```text
    /// set BN_BREATH_IN=E:\BN_agent\tts_sample.wav
    /// set BN_BREATH_OUT=E:\BN_agent\tmp_breath_on.wav
    /// set BN_BREATH_CLIP=E:\BN_agent\data\yueyue\voice\breath_soft.wav
    /// cargo test -p call-livekit-plugin --lib preview_wav -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "手动试听用"]
    fn preview_wav() {
        use crate::voice::{downmix, pcm16_to_wav, resample_mono, wav_to_pcm16};

        let Ok(in_path) = std::env::var("BN_BREATH_IN") else {
            eprintln!("未设置 BN_BREATH_IN，跳过");
            return;
        };
        let out_path =
            std::env::var("BN_BREATH_OUT").unwrap_or_else(|_| "tmp_breath_on.wav".to_string());

        let bytes = std::fs::read(&in_path).expect("读不到输入 wav");
        let (pcm, rate, channels) = wav_to_pcm16(&bytes).expect("解析 wav 失败");
        let mut pcm48 = resample_mono(&downmix(&pcm, channels), rate.max(1), SR);
        let src_len = pcm48.len();

        let cfg = BreathCfg {
            enabled: true,
            air: env_f32("BN_AIR", 0.30),
            chorus: env_f32("BN_CHORUS", 0.22),
            reverb: env_f32("BN_REVERB", 0.10),
            flutter_hz: env_f32("BN_FLUTTER_HZ", 0.85),
            flutter_depth: env_f32("BN_FLUTTER_DEPTH", 0.14),
            gain_db: env_f32("BN_GAIN_DB", -1.0),
        };
        let mut chain = BreathChain::new(cfg.clone());
        chain.process(&mut pcm48);

        if let Ok(clip_path) = std::env::var("BN_BREATH_CLIP") {
            if let Some(clip) = load_clip(&clip_path, env_f32("BN_CLIP_GAIN", 1.0)) {
                pcm48.extend(std::iter::repeat_n(0i16, (0.160 * SRF) as usize));
                pcm48.extend_from_slice(&clip);
                eprintln!("追加片段 {clip_path}（{} 样本）", clip.len());
            }
        }

        let peak = pcm48.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        std::fs::write(&out_path, pcm16_to_wav(&pcm48, SR)).expect("写输出失败");
        eprintln!(
            "输入 {in_path} → 48k {} 样本 {:.2}s；输出 {out_path} 共 {:.2}s，peak={peak} ({:.1} dBFS)；参数 {cfg:?}",
            src_len,
            src_len as f64 / SRF as f64,
            pcm48.len() as f64 / SRF as f64,
            20.0 * (peak as f64 / 32_768.0).max(1e-9).log10(),
        );
    }
}
