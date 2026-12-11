"""注意力层场景自测（不依赖 LiveKit，直接跑判断逻辑）。

为什么单独一个脚本：
- `bargein_test.py` 要建房 + 推流，跑一轮 2 分钟，改一行规则就得重来；
- 注意力层是纯文本判断，可以离线把典型场景全跑一遍，秒级反馈。

覆盖场景：
    1  点名                -> reply
    2  请求 + 你           -> reply
    3  短促打断            -> reply
    4  附和                -> backchannel
    5  回声（复读她刚说的话） -> silent / echo
    6  长段播报            -> silent / media
    7  播报腔词汇          -> silent / media
    8  对家人说话          -> silent / other-talk
    9  极短低能量碎片      -> silent / noise
    10 家常陈述（灰区）     -> reply / default
    11 日程陈述（灰区）     -> reply / default
    12 反问「干嘛呢」      -> reply（不能被"妈"字误伤）

用法：
    D:\\Python\\Python313\\python.exe scripts\\attention_test.py
    D:\\Python\\Python313\\python.exe scripts\\attention_test.py --no-llm   # 不调 LLM
    D:\\Python\\Python313\\python.exe scripts\\attention_test.py --mode llm # 灰区同步等 LLM
"""
from __future__ import annotations

import argparse
import asyncio
import logging
import os
import sys
import time
from dataclasses import dataclass, replace
from pathlib import Path

BASE_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(BASE_DIR))

for _stream in (sys.stdout, sys.stderr):
    try:
        _stream.reconfigure(encoding="utf-8", errors="replace", line_buffering=True)
    except Exception:  # noqa: BLE001
        pass

from attention import (  # noqa: E402
    BACKCHANNEL,
    REPLY,
    SILENT,
    AttentionJudge,
    wav_stats,
)
from bargein import BargeInState  # noqa: E402
from config import SETTINGS  # noqa: E402


@dataclass
class Case:
    text: str
    expect: str
    reason: str = ""  # 期望的判定原因（空表示不校验）
    duration: float = 0.0
    rms_db: float = 0.0
    last_tts: str = ""
    last_tts_age: float = 99.0
    gray: bool = False  # 灰区：接不接都有道理，不计入失败


CASES: list[Case] = [
    Case("悦悦，帮我查一下明天天气", REPLY, "address"),
    Case("你帮我把音量调小一点", REPLY, "address"),
    Case("等下，先别说了", REPLY, "address"),
    Case("嗯嗯", BACKCHANNEL, "backchannel"),
    Case("好的我记下了", SILENT, "echo", last_tts="好的，我记下了。", last_tts_age=1.2),
    Case(
        "下面播报一则紧急通知，请各位乘客注意安全，就近寻找出口有序撤离",
        SILENT,
        "media",
        duration=9.4,
    ),
    Case("观众朋友大家好，欢迎收看本期节目", SILENT, "media"),
    Case("老公你把门关一下", SILENT, "other-talk"),
    Case("喂", REPLY, "address", rms_db=-52.0),
    Case("呃", SILENT, "noise", rms_db=-52.0),
    # 灰区：没点名、没疑问、不是附和 —— 规则默认接话（宁可多接），LLM 可能判旁人，
    # 两种都不算错，只看它有没有把"七点出发"记下来。
    Case("今天这个菜有点咸", REPLY, "default", gray=True),
    Case("我们七点出发吧", REPLY, "default", gray=True),
    Case("干嘛呢你", REPLY, "address"),
]


async def run(cases: list[Case], *, use_llm: bool, mode: str = "") -> int:
    cfg = SETTINGS.attention
    overrides: dict = {}
    if not use_llm:
        overrides["llm_enabled"] = False
    if mode:
        overrides["mode"] = mode.strip().lower()
    if overrides:
        cfg = replace(cfg, **overrides)

    state = BargeInState()
    judge = AttentionJudge(cfg, bargein_state=state)

    print(f"\n模式: {cfg.mode}  llm={cfg.llm_enabled} {cfg.llm_model}")
    print("-" * 96)
    print(f"{'场景':<44}{'动作':<12}{'原因':<12}{'耗时':>8}")
    print("-" * 96)

    failures = 0
    latencies: list[float] = []
    for case in cases:
        state.last_tts_sentence = case.last_tts
        state.last_tts_at = time.time() - case.last_tts_age
        started = time.perf_counter()
        decision = await judge.decide(case.text, duration=case.duration, rms_db=case.rms_db)
        elapsed = (time.perf_counter() - started) * 1000.0
        latencies.append(elapsed)

        ok = decision.action == case.expect and (
            not case.reason or decision.reason == case.reason
        )
        if not ok and not case.gray:
            failures += 1
        flag = "  " if ok else ("~~" if case.gray else "!!")
        note = "" if ok else f"   ({case.expect}/{case.reason or '*'})"
        if case.gray:
            note += " 灰区"
        print(
            f"{flag}{case.text[:40]:<42}{decision.action:<12}{decision.reason:<12}{elapsed:>7.1f}ms{note}"
        )
        # 模拟 STT 层：交给后台标注（层内自己决定这句值不值得花一次 LLM）
        judge.spawn_observe(case.text, decision, duration=case.duration)

    if cfg.llm_enabled:
        print("\n等待后台语义标注…")
        started = time.perf_counter()
        await judge.drain()
        print(f"标注完成，耗时 {time.perf_counter() - started:.1f}s")

    print("-" * 96)
    avg = sum(latencies) / len(latencies)
    print(f"决策延迟: 平均 {avg:.2f}ms  最大 {max(latencies):.2f}ms（同步链路只看这个）")
    print(f"结果: {len(cases) - failures}/{len(cases)} 通过")
    print(f"统计: {judge.stats()}")

    # 环境记忆里应该留下些什么
    ambient = judge.ambient.recent_texts(5)
    if ambient:
        print("环境记忆最近 5 条:")
        for text in ambient:
            print("   -", text[:60])

    recall = judge.take_recall()
    if recall:
        print(f"下一轮可反问: “刚才你说的是{recall[:20]}吗？”")
    notable = judge.take_notable()
    if notable:
        print(f"下一轮可顺口提: “你刚说的{notable[:20]}…”")

    await judge.aclose()
    return 0 if failures == 0 else 1


def wav_probe() -> None:
    """顺带自检 wav_stats（STT 用它算段长/能量）。"""
    path = Path("E:/BN_agent/tmp_call_q.wav")
    if not path.exists():
        return
    duration, rms = wav_stats(path.read_bytes())
    print(f"wav_stats 自检: {path.name} dur={duration:.2f}s rms={rms:.0f}dB")


async def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--no-llm", action="store_true", help="不调用 LLM 标注")
    parser.add_argument("--mode", default="", help="覆盖 attention.mode（rules/hybrid/llm）")
    parser.add_argument("--quiet", action="store_true", help="不看判断层日志")
    args = parser.parse_args()

    if not args.quiet:
        logging.basicConfig(
            level=logging.INFO,
            format="%(levelname)-7s %(name)s %(message)s",
        )

    wav_probe()
    return await run(CASES, use_llm=not args.no_llm, mode=args.mode)


if __name__ == "__main__":
    code = asyncio.run(main())
    sys.stdout.flush()
    os._exit(code)
