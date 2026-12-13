"""生成通话用句尾气息片段（合成，不依赖真人录音）。

输出：data/yueyue/voice/breath_soft.wav  （48k / mono / 16-bit）

用法：
  python tools/gen_breath_clip.py
  python tools/gen_breath_clip.py --out path/to/clip.wav --kind soft
  python tools/gen_breath_clip.py --kind deep --seconds 1.6
"""

from __future__ import annotations

import argparse
import math
import struct
import wave
from pathlib import Path

SR = 48_000


def write_wav(path: Path, samples: list[float]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(SR)
        frames = b"".join(
            struct.pack("<h", max(-32767, min(32767, int(s * 32767)))) for s in samples
        )
        w.writeframes(frames)


def envelope(n: int, attack: float, release: float) -> list[float]:
    a = int(attack * SR)
    r = int(release * SR)
    env = [1.0] * n
    for i in range(min(a, n)):
        env[i] = i / max(a, 1)
    for i in range(min(r, n)):
        env[n - 1 - i] = min(env[n - 1 - i], i / max(r, 1))
    return env


def soft_breath(seconds: float = 1.15) -> list[float]:
    """轻喘：带通噪声 + 慢起伏，适合日常句尾。"""
    n = int(seconds * SR)
    rng = 0xC0FFEE
    # 二阶带通（~1.8kHz）
    w0 = 2 * math.pi * 1800 / SR
    q = 0.7
    alpha = math.sin(w0) / (2 * q)
    a0 = 1 + alpha
    b0 = alpha / a0
    b2 = -alpha / a0
    a1 = -2 * math.cos(w0) / a0
    a2 = (1 - alpha) / a0
    x1 = x2 = y1 = y2 = 0.0
    noise = []
    for _ in range(n):
        rng = (rng * 1664525 + 1013904223) & 0xFFFFFFFF
        x = (rng / 0xFFFFFFFF) * 2 - 1
        y = b0 * x + b2 * x2 - a1 * y1 - a2 * y2
        x2, x1, y2, y1 = x1, x, y1, y
        noise.append(y)
    peak = max(abs(v) for v in noise) or 1.0
    noise = [v / peak * 0.55 for v in noise]

    # 两口气：吸 → 短停 → 吐
    env = [0.0] * n
    inhale_end = int(0.38 * SR)
    hold_end = int(0.48 * SR)
    for i in range(inhale_end):
        t = i / inhale_end
        env[i] = math.sin(t * math.pi) ** 1.4 * 0.7
    for i in range(hold_end, n):
        t = (i - hold_end) / max(n - hold_end, 1)
        env[i] = math.sin(min(t, 1.0) * math.pi) ** 1.1 * 0.95

    # 低频起伏（胸口起伏感）
    out = []
    for i, (nse, e) in enumerate(zip(noise, env)):
        t = i / SR
        flutter = 0.85 + 0.15 * math.sin(2 * math.pi * 0.9 * t)
        # 很轻的基频哼声（气声里藏一点点声带）
        hum = 0.08 * math.sin(2 * math.pi * 210 * t) * e
        out.append((nse * e * flutter + hum) * 0.85)
    return out


def deep_breath(seconds: float = 1.6) -> list[float]:
    """更重、更贴耳的喘：气声更浓、起伏更慢、带一点喉音。"""
    base = soft_breath(seconds)
    out = []
    for i, s in enumerate(base):
        t = i / SR
        pulse = 0.55 + 0.45 * (0.5 + 0.5 * math.sin(2 * math.pi * 0.55 * t))
        throat = 0.12 * math.sin(2 * math.pi * 140 * t) * pulse
        out.append(max(-1.0, min(1.0, s * 1.25 * pulse + throat)))
    return out


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument(
        "--out",
        default=str(Path(__file__).resolve().parents[1] / "data" / "yueyue" / "voice" / "breath_soft.wav"),
    )
    ap.add_argument("--kind", choices=("soft", "deep"), default="soft")
    ap.add_argument("--seconds", type=float, default=0.0)
    args = ap.parse_args()

    seconds = args.seconds or (1.15 if args.kind == "soft" else 1.6)
    samples = soft_breath(seconds) if args.kind == "soft" else deep_breath(seconds)
    # 两端淡化
    fade = int(0.03 * SR)
    for i in range(fade):
        w = i / fade
        samples[i] *= w
        samples[-1 - i] *= w

    out = Path(args.out)
    write_wav(out, samples)
    print(f"wrote {out}  samples={len(samples)}  dur={len(samples)/SR:.2f}s  kind={args.kind}")


if __name__ == "__main__":
    main()
