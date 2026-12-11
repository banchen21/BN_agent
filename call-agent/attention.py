"""注意力判断层：决定"这句话要不要接"，而不是"要不要丢"。

与"闸门"方案的区别：
- 不丢弃音频：每一句都进 `AmbientMemory`（环境记忆），只是不一定产生回复；
- 声纹/事件分类只是"传感器"（P0 先用回声、能量、段长、文本线索四类信号）；
- 输出四选一：reply（接话）/ backchannel（附和）/ silent（沉默）/ remember（沉默但记住）；
- 硬规则同步跑完（<1ms），永远不阻塞一轮对话；
- LLM 只做**异步语义标注**（谁在说、值不值得记住），不进实时链路。

为什么 LLM 不进同步路径（2026-11-13 实测，`deepseek/deepseek-flash`）：
    n=6  min=1235ms  p50=1661ms  max=2412ms
    同一句重复判定结果还会摆动（C -> D / B -> B）。
放进主链路意味着每句话多等 1.6s，体验直接崩，所以：
    决策 = 规则（即时）
    理解 = LLM（后台，补齐"这句话是什么、要不要记住"）

三种模式（config.attention.mode）：
    rules   纯规则，不调 LLM（离线/无网环境）
    hybrid  规则实时决策 + LLM 异步标注（默认）
    llm     灰区同步等 LLM（仅用于对比实验，会明显变慢）

日志格式（QA 可 grep）：
    attention: reply (address, 0.00s) text='悦悦，帮我查一下天气'
    attention: silent (echo, 0.00s) sim=0.92 text='好的我记下了'
    attention: silent (media, 0.00s) dur=6.2s text='下面播报一则紧急通知...'
    attention: annotate who=C notable=0 (1.51s) text='下面播报一则紧急通知...'
"""
from __future__ import annotations

import asyncio
import difflib
import json
import logging
import math
import os
import time
import wave
from collections import deque
from dataclasses import dataclass
from io import BytesIO
from pathlib import Path

import httpx

from bargein import is_backchannel, normalize_text
from config import AttentionSettings

logger = logging.getLogger("call.attention")

# 四选一动作
REPLY = "reply"
BACKCHANNEL = "backchannel"
SILENT = "silent"
REMEMBER = "remember"

# LLM 第一个字母 -> 这句话像什么
_WHO = {
    "A": "human",  # 像人在对话里说的话
    "B": "backchannel",  # 只是附和
    "C": "media",  # 像电视 / 广播 / 视频里的话
    "D": "unknown",  # 说不清
}

# 短促打断词：出现即视为"在跟她说"，不问 LLM
_INTERRUPT_WORDS = (
    "等等", "等一下", "等下", "不对", "不是", "别说了", "停", "慢点",
    "你说什么", "再说一遍", "重说", "打住", "听我说",
)

# 疑问/请求线索：命中即视为在对她说
# 注意：不要放泛词（如"一下"），否则"老公你把门关一下"会被当成在使唤她。
_ADDRESS_HINTS = (
    "?", "？", "吗", "呢", "怎么", "为什么", "什么", "哪", "谁", "多少",
    "帮我", "帮我看看", "请你", "能不能", "可以吗", "是不是", "要不要",
    "你觉得", "你说", "给我", "告诉我", "查一下", "查查",
)

# 明确在跟第三人称说话（家里有人/打电话时最常见）
# 注意：不要放单字"妈/爸"，否则"干嘛"这类词会被误伤（疑问句虽然先被 addressed 拦住，
# 但"我妈说"这种就没救了）。这里只放不易歧义的多字称呼。
_OTHER_HINTS = (
    "老公", "老婆", "媳妇", "宝贝", "儿子", "女儿", "宝宝", "孩子",
    "妈妈", "爸爸", "咱妈", "咱爸", "我妈", "我爸", "爸妈", "父母",
    "你们", "他俩", "他们", "她们", "咱家",
)

# 开场问候：音量再低也是在对她说（通话第一句常常很轻）
_GREETINGS = ("喂", "在吗", "在不在", "听得到吗", "听得到我说话吗", "能听到吗")

# 媒体/播报腔线索：命中越多越像电视或视频里的话
_MEDIA_HINTS = (
    "观众朋友", "听众朋友", "下面播报", "本台", "记者", "据报道", "通讯员",
    "欢迎收看", "接下来请看", "广告", "订阅", "点赞", "下集", "上集",
    "第一节", "第二集", "本期", "本视频", "感谢观看", "敬请期待",
)


@dataclass(frozen=True)
class AttentionDecision:
    action: str
    reason: str
    latency_ms: float = 0.0
    detail: str = ""


def _read_text(path: str | Path) -> str:
    try:
        return Path(path).expanduser().read_text(encoding="utf-8").strip()
    except Exception:  # noqa: BLE001
        return ""


def wav_stats(wav: bytes) -> tuple[float, float]:
    """返回 (时长秒, RMS dBFS)。解析失败时返回 (0.0, 0.0)。"""
    try:
        with wave.open(BytesIO(wav)) as w:
            frames = w.getnframes()
            rate = w.getframerate() or 1
            raw = w.readframes(frames)
    except Exception:  # noqa: BLE001
        return 0.0, 0.0
    duration = frames / float(rate)
    try:
        import numpy as np

        samples = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
        if samples.size == 0:
            return duration, 0.0
        rms = float(math.sqrt(float((samples * samples).mean())))
        return duration, round(20.0 * math.log10(rms + 1e-9), 1)
    except Exception:  # noqa: BLE001
        return duration, 0.0


def containment(needle: str, haystack: str) -> float:
    """needle 有多少比例"被包含"在 haystack 里（回声判定用）。

    与 SequenceMatcher.ratio() 的区别：ratio 会被长度差稀释，
    这里关心的是"识别出来的这段话，是不是她刚说过的内容"。
    """
    n, h = normalize_text(needle), normalize_text(haystack)
    if not n or not h:
        return 0.0
    if n in h:
        return 1.0
    matcher = difflib.SequenceMatcher(None, n, h, autojunk=False)
    best = max((block.size for block in matcher.get_matching_blocks()), default=0)
    return best / float(len(n))


class AmbientMemory:
    """环境记忆：听到但没回应的内容。

    与主人的"记忆海"区分开：短时效、低权重、不进长期记忆，
    避免她把电视剧情当成主人的事。
    """

    def __init__(
        self,
        *,
        ttl_secs: float = 300.0,
        notable_window_secs: float = 150.0,
        max_items: int = 60,
    ) -> None:
        self.ttl = ttl_secs
        self.notable_window = notable_window_secs
        self._items: deque[dict] = deque(maxlen=max_items)
        self._notable: deque[dict] = deque(maxlen=10)
        self.counts = {SILENT: 0, REMEMBER: 0, BACKCHANNEL: 0, REPLY: 0}

    def _prune(self, now: float) -> None:
        while self._items and now - self._items[0]["t"] > self.ttl:
            self._items.popleft()
        while self._notable and now - self._notable[0]["t"] > self.notable_window:
            self._notable.popleft()

    def add(
        self,
        text: str,
        *,
        action: str,
        reason: str = "",
        who: str = "",
        notable: bool = False,
    ) -> None:
        text = (text or "").strip()
        if not text:
            return
        now = time.time()
        self._prune(now)
        item = {"t": now, "text": text, "reason": reason, "who": who, "notable": notable}
        self._items.append(item)
        self.counts[action] = self.counts.get(action, 0) + 1
        if notable:
            self._notable.append(item)

    def mark_notable(self, text: str) -> bool:
        """LLM 事后判定"值得记住"时，给已入库的这条补标记。"""
        for item in reversed(self._items):
            if item["text"] == text:
                if not item["notable"]:
                    item["notable"] = True
                    self._notable.append(item)
                return True
        return False

    def recent_texts(self, limit: int = 3) -> list[str]:
        self._prune(time.time())
        return [item["text"] for item in list(self._items)[-limit:]]

    def take_notable(self) -> str:
        """取一条"值得顺口提一句"的内容（取走即消费，避免反复念叨）。"""
        self._prune(time.time())
        if not self._notable:
            return ""
        return str(self._notable.popleft()["text"])

    def stats(self) -> dict:
        self._prune(time.time())
        return {"ambient": len(self._items), "notable": len(self._notable), **self.counts}


class AttentionJudge:
    def __init__(
        self,
        cfg: AttentionSettings,
        *,
        bargein_state=None,
        client: httpx.AsyncClient | None = None,
    ) -> None:
        self.cfg = cfg
        self.bargein = bargein_state
        self.ambient = AmbientMemory(
            ttl_secs=cfg.ambient_ttl_secs,
            notable_window_secs=cfg.ambient_notable_window_secs,
        )
        self._client = client or httpx.AsyncClient(
            timeout=httpx.Timeout(cfg.llm_timeout_ms / 1000.0, connect=3.0),
            trust_env=False,
        )
        self._owns_client = client is None
        self._token = ""
        self._tasks: set[asyncio.Task] = set()
        self._sem = asyncio.Semaphore(2)
        self.llm_calls = 0
        self.llm_errors = 0
        # 两个方向的错判，用来调阈值：
        self.missed = 0  # 规则判 silent，其实在对她说（漏接）
        self.false_reply = 0  # 规则判 reply，其实是旁人/电视（误接）
        self._recall: deque[str] = deque(maxlen=3)
        logger.info(
            "attention: mode=%s enabled=%s llm=%s/%s async_annotate=%s",
            cfg.mode,
            cfg.enabled,
            cfg.llm_enabled,
            cfg.llm_model,
            cfg.mode == "hybrid" and cfg.llm_enabled,
        )

    async def aclose(self) -> None:
        for task in list(self._tasks):
            task.cancel()
        if self._tasks:
            await asyncio.gather(*self._tasks, return_exceptions=True)
        if self._owns_client:
            await self._client.aclose()

    # ---------------------------------------------------------------- 主入口
    async def decide(
        self, text: str, *, duration: float = 0.0, rms_db: float = 0.0
    ) -> AttentionDecision:
        """同步决策（hybrid/rules 模式全程规则，<1ms）。"""
        text = (text or "").strip()
        cfg = self.cfg
        if not cfg.enabled or cfg.mode == "off":
            return AttentionDecision(REPLY, "disabled")
        if not text:
            return AttentionDecision(SILENT, "empty")

        started = time.perf_counter()
        norm = normalize_text(text)

        # 1) 回声：她自己的声音被麦克风收回（外放必现）
        echo = self._echo_check(norm)
        if echo >= 0 and echo >= cfg.echo_similarity and len(norm) >= cfg.echo_min_chars:
            return self._finish(SILENT, "echo", started, text, f"sim={echo:.2f}")

        # 2) 硬规则：点了名字 / 是疑问或请求 / 是短促打断 —— 一定是在对她说
        if self._is_addressed(text, norm):
            return self._finish(REPLY, "address", started, text)

        # 3) 只是附和：给个半秒回应，不展开
        if cfg.backchannel_enabled and is_backchannel(text):
            return self._finish(BACKCHANNEL, "backchannel", started, text)

        # 4) 明确在跟第三人称说话（"老公你把门关一下"）—— 不是对她说
        if self._is_other_talk(text, norm):
            return self._finish(SILENT, "other-talk", started, text)

        # 5) 能量门控：极低声 + 极短文本，多半是噪声碎片
        if rms_db and rms_db < cfg.noise_floor_db and len(norm) <= 6:
            return self._finish(SILENT, "noise", started, text, f"rms={rms_db}")

        # 6) 媒体特征：超长连续段 + 长文本，没点名就先按媒体处理
        media_hits = sum(1 for k in _MEDIA_HINTS if k in text)
        if duration >= cfg.media_min_secs and len(norm) >= cfg.media_min_chars:
            return self._finish(SILENT, "media", started, text, f"dur={duration:.1f}s")
        if media_hits >= 2:
            return self._finish(SILENT, "media", started, text, f"hits={media_hits}")

        # 7) 灰区：只有显式的 llm 模式才同步等（会慢 1~2s，仅用于对比实验）
        if cfg.mode == "llm" and cfg.llm_enabled:
            verdict = await self._llm_verdict(text, duration=duration, rms_db=rms_db)
            if verdict:
                return self._finish(verdict, "llm", started, text)
            return self._finish(REPLY, "llm-fallback", started, text)

        # 8) 兜底：没点名、没疑问、不是附和的独立陈述句 —— 按旁人处理会误杀，
        #    默认仍然接话（宁可多接一句，不可漏掉指令）。
        return self._finish(REPLY, "default", started, text)

    # ---------------------------------------------------------------- 规则
    def _echo_check(self, norm: str) -> float:
        """返回与最近 TTS 的包含度；不在回声窗口内返回 -1。"""
        state = self.bargein
        if state is None or not getattr(state, "last_tts_sentence", ""):
            return -1.0
        age = time.time() - float(getattr(state, "last_tts_at", 0.0) or 0.0)
        if age > self.cfg.echo_window_secs:
            return -1.0
        return containment(norm, state.last_tts_sentence)

    def _is_addressed(self, text: str, norm: str) -> bool:
        if any(v in text for v in self.cfg.vocatives):
            return True
        if norm in _GREETINGS or any(g in norm for g in _GREETINGS if len(g) > 1):
            return True
        if any(w in norm for w in _INTERRUPT_WORDS):
            return True
        # 「你」开头的短句基本都是在跟她说
        if norm.startswith("你") and len(norm) <= 12:
            return True
        return any(h in text for h in _ADDRESS_HINTS)

    def _is_other_talk(self, text: str, norm: str) -> bool:
        """明确在对第三人称说话（"老公你把门关一下"）。

        只在句首 10 个字里找称呼词：家人在旁边时，她对别人说的话不该被接。
        误判代价是"少接一句"，比她对着家人说话时突然插嘴要好。
        """
        head = norm[:10]
        return any(h in head for h in _OTHER_HINTS)

    # ---------------------------------------------------------------- 异步理解
    def spawn_observe(
        self, text: str, decision: AttentionDecision, *, duration: float = 0.0
    ) -> None:
        """把这句话交给后台 LLM 做语义标注（不阻塞、不改变本轮决策）。

        只标注两类值得花这次调用的：
        - 被静默的（silent / remember）—— 需要知道旁人对不对、要不要记住；
        - 灰区兜底接话的（default）—— 需要知道有没有误接电视/旁人。
        点名、疑问、回声这些规则很确定的，不花这个钱。
        """
        cfg = self.cfg
        if not (cfg.enabled and cfg.llm_enabled and cfg.mode == "hybrid"):
            return
        if not text.strip() or decision.reason not in ("default", "media", "other-talk", "noise"):
            return
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return
        task = loop.create_task(self._annotate(text, decision, duration))
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)

    async def _annotate(self, text: str, decision: AttentionDecision, duration: float) -> None:
        async with self._sem:
            started = time.perf_counter()
            who, notable = await self._llm_annotate(text, duration=duration)
            elapsed = time.perf_counter() - started
            if who is None:
                return
            logger.info(
                "attention: annotate who=%s notable=%d (%.2fs) text=%r",
                who,
                int(notable),
                elapsed,
                text[:60],
            )
            # 电视/广播内容、以及明确对家人说的话，即使含信息也不主动提
            # （只留在环境记忆里可检索），否则她会突然跟你聊电视剧情或插嘴家常。
            keep = notable and who != "media" and decision.reason != "other-talk"
            self.ambient.add(
                text,
                action=decision.action,
                reason=decision.reason,
                who=who,
                notable=keep,
            )
            if (
                who == "human"
                and decision.action in (SILENT, REMEMBER)
                and decision.reason != "other-talk"
            ):
                # 规则漏接：像人在说话，但被当成旁人了。
                # 不追溯（话已经过去了），但记下来，下一轮可以自然地问一句。
                self.missed += 1
                self._recall.append(text)
                logger.info("attention: 漏接，已入待回顾队列 text=%r", text[:40])
            elif who == "media" and decision.action == REPLY:
                # 误接：电视/广播被当成对她说的，已经回了一句。
                self.false_reply += 1
                logger.info("attention: 误接（媒体） text=%r", text[:40])

    def take_recall(self) -> str:
        """取一条"刚才好像是在跟我说但我没接"的内容（取走即消费）。"""
        if not self.cfg.recall_enabled or not self._recall:
            return ""
        return self._recall.popleft()

    def take_notable(self) -> str:
        return self.ambient.take_notable()

    async def drain(self) -> None:
        """等所有后台标注任务结束（测试 / 优雅退出时用）。"""
        for _ in range(3):
            pending = [t for t in self._tasks if not t.done()]
            if not pending:
                return
            await asyncio.gather(*pending, return_exceptions=True)

    def stats(self) -> dict:
        return {
            "llm_calls": self.llm_calls,
            "llm_errors": self.llm_errors,
            "missed": self.missed,
            "false_reply": self.false_reply,
            **self.ambient.stats(),
        }

    # ---------------------------------------------------------------- LLM
    def _load_token(self) -> str:
        if self._token:
            return self._token
        cfg = self.cfg
        if cfg.llm_api_key_file:
            token = _read_text(cfg.llm_api_key_file)
            if token:
                self._token = token.splitlines()[0].strip()
                return self._token
        token = (
            os.environ.get(cfg.llm_api_key_env) or os.environ.get("MAGPIE_AUTH_TOKEN") or ""
        ).strip()
        if token:
            self._token = token
            return token
        try:
            data = json.loads(
                Path(cfg.llm_claude_settings_path).expanduser().read_text(encoding="utf-8")
            )
            env = data.get("env") if isinstance(data, dict) else None
            if isinstance(env, dict):
                token = str(env.get("ANTHROPIC_AUTH_TOKEN") or "").strip()
        except Exception:  # noqa: BLE001
            token = ""
        self._token = token
        return token

    def _build_prompt(self, text: str, duration: float) -> str:
        recent = self.ambient.recent_texts(2)
        ctx = "／".join(recent)[:120] if recent else "（刚开始，还没听到别的声音）"
        extra = f"这句话持续了{duration:.1f}秒。" if duration else ""
        return (
            "你在帮一个语音助手分辨麦克风收到的声音。\n"
            f"刚才环境里还听到过：{ctx}\n"
            f"这句话：{text}\n"
            f"{extra}\n"
            "只回两个字符，不要解释、不要标点，例如 A0：\n"
            "第一个字符：A=像人在对话里说的话 "
            "B=只是附和（嗯/哦/对/好） "
            "C=像电视、广播、视频里的话（播报、栏目、旁白、广告等特征明显才选，拿不准就选A） "
            "D=说不清\n"
            "第二个字符：1=含值得记住的信息（时间、约定、人名、计划、要做的事） 0=没有\n"
        )

    async def _request(self, text: str, duration: float, timeout_ms: int) -> str | None:
        cfg = self.cfg
        body = {
            "model": cfg.llm_model,
            "messages": [{"role": "user", "content": self._build_prompt(text, duration)}],
            "max_tokens": cfg.llm_max_tokens,
            "temperature": 0,
        }
        if cfg.llm_reasoning_effort:
            body["reasoning_effort"] = cfg.llm_reasoning_effort
        headers = {"Content-Type": "application/json"}
        token = self._load_token()
        if token:
            headers["Authorization"] = f"Bearer {token}"

        self.llm_calls += 1
        try:
            resp = await self._client.post(
                f"{cfg.llm_base_url.rstrip('/')}/chat/completions",
                json=body,
                headers=headers,
                timeout=httpx.Timeout(timeout_ms / 1000.0, connect=3.0),
            )
        except asyncio.CancelledError:
            raise
        except httpx.TimeoutException:
            self.llm_errors += 1
            logger.warning("attention: LLM 超时（%dms）", timeout_ms)
            return None
        except Exception as exc:  # noqa: BLE001
            self.llm_errors += 1
            logger.warning("attention: LLM 调用失败 %s", exc)
            return None
        if resp.status_code >= 400:
            self.llm_errors += 1
            logger.warning("attention: LLM HTTP %s %s", resp.status_code, resp.text[:160])
            return None
        try:
            return str(resp.json()["choices"][0]["message"].get("content") or "")
        except Exception:  # noqa: BLE001
            self.llm_errors += 1
            logger.warning("attention: LLM 响应格式异常 %s", resp.text[:120])
            return None

    async def _llm_annotate(self, text: str, *, duration: float) -> tuple[str | None, bool]:
        content = await self._request(text, duration, self.cfg.llm_timeout_ms)
        if content is None:
            return None, False
        upper = content.strip().upper()
        who_key = next((ch for ch in upper if ch in _WHO), None)
        if who_key is None:
            logger.warning("attention: LLM 返回无法解析: %r", content[:40])
            return None, False
        notable = "1" in upper[upper.index(who_key) + 1:]
        return _WHO[who_key], notable

    async def _llm_verdict(self, text: str, *, duration: float = 0.0, rms_db: float = 0.0) -> str | None:
        """mode=llm 时的同步判定：只用来做实验对比，会明显变慢。"""
        content = await self._request(text, duration, self.cfg.llm_sync_timeout_ms)
        if content is None:
            return None
        who_key = next((ch for ch in content.strip().upper() if ch in _WHO), None)
        if who_key is None:
            return None
        mapping = {
            "human": REPLY,
            "backchannel": BACKCHANNEL,
            "media": SILENT,
            "unknown": REMEMBER,
        }
        return mapping[_WHO[who_key]]

    # ---------------------------------------------------------------- 收尾
    def _finish(
        self, action: str, reason: str, started: float, text: str, detail: str = ""
    ) -> AttentionDecision:
        latency = (time.perf_counter() - started) * 1000.0
        logger.info(
            "attention: %s (%s, %.2fs)%s text=%r",
            action,
            reason,
            latency / 1000.0,
            f" {detail}" if detail else "",
            text[:60],
        )
        return AttentionDecision(action, reason, latency, detail)
