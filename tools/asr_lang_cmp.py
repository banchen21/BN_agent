"""对比 sherpa-onnx SenseVoice 的 language / use_itn 配置对中文识别的影响。

不改动 8877 服务，只在本进程内加载两次模型做离线解码。
用法：python tools/asr_lang_cmp.py <wav> [<wav> ...]
"""
from __future__ import annotations

import sys
import time
import wave
from pathlib import Path

import numpy as np
import sherpa_onnx

MODEL = r"C:\Users\banch\.dsh\speech-to-text\sensevoice\models\sensevoice-onnx\model.int8.onnx"
TOKENS = r"C:\Users\banch\.dsh\speech-to-text\sensevoice\models\sensevoice-onnx\tokens.txt"


def load(language: str, use_itn: bool = True):
    t0 = time.time()
    rec = sherpa_onnx.OfflineRecognizer.from_sense_voice(
        model=MODEL, tokens=TOKENS, num_threads=4,
        use_itn=use_itn, language=language, debug=False,
    )
    print(f"loaded language={language!r} itn={use_itn} in {time.time() - t0:.1f}s")
    return rec


def read(path: Path) -> tuple[np.ndarray, int]:
    with wave.open(str(path)) as w:
        sr = w.getframerate()
        n = w.getnframes()
        data = np.frombuffer(w.readframes(n), dtype=np.int16).astype(np.float32) / 32768.0
    return data, sr


def decode(rec, samples: np.ndarray, sr: int) -> tuple[str, float]:
    t0 = time.time()
    stream = rec.create_stream()
    stream.accept_waveform(sr, samples)
    rec.decode_stream(stream)
    return stream.result.text.strip(), time.time() - t0


def main() -> None:
    paths = [Path(p) for p in sys.argv[1:]]
    if not paths:
        print("用法: python tools/asr_lang_cmp.py a.wav [b.wav ...]")
        return
    variants = [("zh", True), ("auto", True), ("zh", False)]
    recs = {v: load(*v) for v in variants}
    for path in paths:
        samples, sr = read(path)
        print(f"\n--- {path.name} ({len(samples) / sr:.2f}s @ {sr}Hz)")
        for v, rec in recs.items():
            text, cost = decode(rec, samples, sr)
            print(f"  lang={v[0]:5s} itn={str(v[1]):5s} {cost:.2f}s  {text}")


if __name__ == "__main__":
    main()
