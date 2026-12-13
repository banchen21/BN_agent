#!/usr/bin/env python3
"""给相册生成"她自己的记忆"：每张照片一句描述 + 标签。

`album-plugin` 的 `album_browse` / `send_photo` 都读 `index.json`，
这样模型在发图**之前**就知道自己要发的是哪张（而不是闭着眼随机挑一张）。

用法：
    python plugins/album-plugin/tools/build_album_index.py            # 增量补齐
    python plugins/album-plugin/tools/build_album_index.py --force    # 全部重算

产物：`data/yueyue/album/index.json`
    {"model": "...", "items": {"yueyue_selfie_00018_.png": {
        "caption": "...", "tags": ["自拍", "半身"], "level": "private",
        "bytes": 1366502, "mtime": 1762...}}}

增量规则：同名文件且 bytes/mtime 都没变就跳过，新照片只补新的。
"""

from __future__ import annotations

import argparse
import base64
import json
import mimetypes
import os
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
ALBUM = ROOT / "data" / "yueyue" / "album"
INDEX = ALBUM / "index.json"
ENV_FILE = ROOT / "main-app" / ".env"
EXTENSIONS = {".png", ".jpg", ".jpeg", ".webp"}
MAX_BYTES = 8 * 1024 * 1024

PROMPT = """看这张照片，只输出一个 JSON 对象，不要解释、不要 markdown 围栏：
{"caption": "一句中文白描（谁、在哪、在做什么、穿什么、镜头景别），不超过40字",
 "tags": ["3到5个中文短标签"],
 "level": "sfw 或 private"}
level 判定：衣着完整、可以随手发给普通朋友=sfw；睡衣/内衣/泳装/裸露较多/明显私房=private。"""


def load_env() -> dict[str, str]:
    env: dict[str, str] = {}
    if ENV_FILE.exists():
        for raw in ENV_FILE.read_text(encoding="utf-8").splitlines():
            line = raw.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            key, value = line.split("=", 1)
            env[key.strip()] = value.strip()
    for key, value in os.environ.items():
        env.setdefault(key, value)
    return env


def photo_files() -> list[Path]:
    files = [
        p
        for p in sorted(ALBUM.iterdir())
        if p.is_file() and p.suffix.lower() in EXTENSIONS and p.stat().st_size <= MAX_BYTES
    ]
    return files


def describe(path: Path, env: dict[str, str]) -> dict:
    import urllib.request

    base = env.get("IMAGE_BASE_URL", "http://127.0.0.1:3425/v1").rstrip("/")
    model = env.get("IMAGE_MODEL", "group/ds-v4.1")
    key = env.get("IMAGE_API_KEY") or env.get("LLM_API_KEY") or ""
    mime = mimetypes.guess_type(path.name)[0] or "image/png"
    b64 = base64.b64encode(path.read_bytes()).decode()
    body = {
        "model": model,
        # 推理模型会把 token 先花在 reasoning 上，给少了 content 直接是 null。
        "max_completion_tokens": 1400,
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": PROMPT},
                    {"type": "image_url", "image_url": {"url": f"data:{mime};base64,{b64}"}},
                ],
            }
        ],
    }
    req = urllib.request.Request(
        f"{base}/chat/completions",
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {key}"},
    )
    with urllib.request.urlopen(req, timeout=180) as resp:
        payload = json.loads(resp.read().decode())
    content = (payload.get("choices") or [{}])[0].get("message", {}).get("content") or ""
    text = content.strip()
    if text.startswith("```"):
        text = text.split("```")[1] if "```" in text[3:] else text.strip("`")
        text = text.lstrip("json").strip()
    start, end = text.find("{"), text.rfind("}")
    data = json.loads(text[start : end + 1]) if start >= 0 and end > start else {}
    caption = str(data.get("caption") or "").strip()
    if not caption:
        raise ValueError(f"没有拿到描述：{content[:120]!r}")
    return {
        "caption": caption,
        "tags": [str(t) for t in (data.get("tags") or [])][:6],
        "level": "private" if str(data.get("level", "")).lower() == "private" else "sfw",
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--force", action="store_true", help="忽略缓存，全部重算")
    parser.add_argument("--workers", type=int, default=4)
    args = parser.parse_args()

    env = load_env()
    files = photo_files()
    if not files:
        print(f"相册为空：{ALBUM}", file=sys.stderr)
        return 1

    index = {"model": env.get("IMAGE_MODEL", ""), "items": {}}
    if INDEX.exists() and not args.force:
        try:
            index = json.loads(INDEX.read_text(encoding="utf-8"))
        except json.JSONDecodeError:
            print("index.json 坏了，全部重算", file=sys.stderr)
    items: dict[str, dict] = index.setdefault("items", {})

    todo = []
    for path in files:
        stat = path.stat()
        cached = items.get(path.name)
        if (
            cached
            and not args.force
            and cached.get("bytes") == stat.st_size
            and abs(float(cached.get("mtime", 0)) - stat.st_mtime) < 1
        ):
            continue
        todo.append(path)

    print(f"共 {len(files)} 张，需要描述 {len(todo)} 张（缓存 {len(files) - len(todo)}）")
    if not todo:
        return 0

    lock_error = []

    def work(path: Path) -> None:
        for attempt in range(3):
            try:
                info = describe(path, env)
                stat = path.stat()
                info.update({"bytes": stat.st_size, "mtime": stat.st_mtime})
                items[path.name] = info
                print(f"  ✓ {path.name}: {info['caption']} [{info['level']}]")
                return
            except Exception as exc:  # noqa: BLE001 - 单张失败不该拖垮整批
                if attempt == 2:
                    lock_error.append(f"{path.name}: {exc}")
                    print(f"  ✗ {path.name}: {exc}", file=sys.stderr)
                else:
                    time.sleep(2 + attempt * 2)

    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        list(pool.map(work, todo))

    index["model"] = env.get("IMAGE_MODEL", "")
    index["generated_at"] = int(time.time())
    INDEX.write_text(json.dumps(index, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"已写入 {INDEX}（{len(items)} 条）")
    if lock_error:
        print(f"失败 {len(lock_error)} 张，可重跑补齐", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
