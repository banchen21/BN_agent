"""ASR 准确率实测：TTS 合成已知文本 -> 多种劣化 -> 回灌 /api/asr -> 算 CER。

用法：python tools/asr_eval.py
不依赖 ffmpeg 之外的第三方库（numpy 可选，用于加噪）。
"""
from __future__ import annotations

import io
import re
import subprocess
import tempfile
import wave
from pathlib import Path

import httpx

ASR_URL = "http://127.0.0.1:8877/api/asr"
TTS_URL = "http://127.0.0.1:8877/api/tts"

REFS = [
    "悦悦，帮我查一下明天上海到杭州的高铁票，顺便提醒我晚上八点给妈妈打电话。",
    "你刚才说的那个方案我觉得还可以，但是成本是不是有点高了？",
    "我昨天在人民医院做了个检查，医生说没什么大问题。",
    "把这个文件改成 PDF 格式，然后发到我的邮箱里。",
    "最近天气总是忽冷忽热的，出门记得多穿一件外套。",
]

PUNCT = re.compile(r"[\s，。！？、,.!?；;：:“”\"'（）()…~—-]")


def norm(text: str) -> str:
    return PUNCT.sub("", text)


def edit_distance(a: str, b: str) -> int:
    if a == b:
        return 0
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (ca != cb)))
        prev = cur
    return prev[-1]


def cer(ref: str, hyp: str) -> float:
    r, h = norm(ref), norm(hyp)
    return edit_distance(r, h) / max(1, len(r))


def read_wav(path: Path) -> tuple[bytes, int]:
    with wave.open(str(path)) as w:
        return w.readframes(w.getnframes()), w.getframerate()


def write_wav(path: Path, frames: bytes, sr: int) -> None:
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(sr)
        w.writeframes(frames)


def ffmpeg(args: list[str]) -> None:
    subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *args], check=True
    )


def degrade(src: Path, kind: str, out: Path) -> Path:
    """按条件劣化音频：模拟真实通话/麦克风链路。"""
    if kind == "clean":
        return src
    if kind == "noise15":  # 加白噪声，SNR≈15dB（安静房间 + 键盘声）
        ffmpeg(["-i", str(src), "-filter_complex",
                "anoisesrc=c=white:a=0.02[a];[0:a][a]amix=inputs=2:duration=first:weights=1 0.5",
                "-ar", "16000", "-ac", "1", str(out)])
    elif kind == "quiet":  # 整体降 20dB（离麦克风远）
        ffmpeg(["-i", str(src), "-af", "volume=-20dB", "-ar", "16000", "-ac", "1", str(out)])
    elif kind == "phone8k":  # 电话窄带 + 轻微削波
        ffmpeg(["-i", str(src), "-af", "highpass=f=300,lowpass=f=3400,volume=6dB",
                "-ar", "8000", "-ac", "1", str(out)])
    elif kind == "cut200":  # 掐掉开头 200ms（模拟 VAD 触发延迟吃字）
        ffmpeg(["-ss", "0.2", "-i", str(src), "-ar", "16000", "-ac", "1", str(out)])
    else:
        return src
    return out


def synth(text: str, path: Path, client: httpx.Client) -> None:
    resp = client.post(TTS_URL, json={"text": text}, timeout=180)
    resp.raise_for_status()
    path.write_bytes(resp.content)


def transcribe(path: Path, client: httpx.Client) -> str:
    data = path.read_bytes()
    resp = client.post(
        ASR_URL, files={"file": ("a.wav", data, "audio/wav")}, timeout=60
    )
    resp.raise_for_status()
    return str(resp.json().get("text") or "")


def main() -> None:
    kinds = ["clean", "noise15", "quiet", "phone8k", "cut200"]
    rows: list[dict[str, float | str]] = []
    with httpx.Client(trust_env=False) as client, tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        for idx, ref in enumerate(REFS, 1):
            src = tmp / f"ref{idx}.wav"
            synth(ref, src, client)
            for kind in kinds:
                audio = degrade(src, kind, tmp / f"ref{idx}_{kind}.wav")
                hyp = transcribe(audio, client)
                score = cer(ref, hyp)
                rows.append({"kind": kind, "cer": score, "ref": ref, "hyp": hyp})
                print(f"[{idx}] {kind:8s} CER={score:6.1%}  {hyp}")

    print("\n=== 汇总（字错率，越低越好）===")
    for kind in kinds:
        vals = [r["cer"] for r in rows if r["kind"] == kind]
        avg = sum(vals) / len(vals)  # type: ignore[arg-type]
        print(f"{kind:8s} 平均CER={avg:6.1%}  最差={max(vals):6.1%}")  # type: ignore[type-var]


if __name__ == "__main__":
    main()
