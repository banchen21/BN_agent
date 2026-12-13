"""本地文本向量服务：bge-small-zh-v1.5（fastembed + ONNXRuntime，CPU）。

给 memory-plugin 的记忆海做语义召回用——纯字面匹配搜不到「毯子 → 毛毯」这种近义表达。

启动：
    E:\\BN_agent\\tools\\embed-venv\\Scripts\\python.exe E:\\BN_agent\\tools\\embed_server.py --port 8191

接口（OpenAI 兼容，方便以后换任何远端 embedding）：
    GET  /health                 → {status, model, dim, loaded}
    POST /v1/embeddings          → {"input": "文本" | ["a","b"], "model": "..."} 返回归一化向量

设计取舍：
- 单进程单模型，模型常驻内存（~100MB），首次请求预热。
- 输出已做 L2 归一化，调用方直接点积即余弦相似度。
- 显式限制批量大小：一次最多 64 条，防止模型侧内存峰值。
"""
from __future__ import annotations

import argparse
import threading
import time
from pathlib import Path
from typing import Any, Union

import numpy as np
from fastapi import FastAPI, HTTPException
from pydantic import BaseModel

DEFAULT_MODEL_DIR = Path(__file__).resolve().parent / "models" / "bge-small-zh"
MODEL_NAME = "BAAI/bge-small-zh-v1.5"
MAX_BATCH = 64

app = FastAPI(title="BN_agent Embedding API", version="1.0")

_model = None
_dim = 0
_lock = threading.Lock()  # ONNXRuntime session 并发调用更稳妥起见串行化（CPU 场景够快）


def load_model(model_dir: Path) -> None:
    """加载模型（幂等）；失败时抛异常由调用方决定是否降级。"""
    global _model, _dim
    if _model is not None:
        return
    from fastembed import TextEmbedding

    if not (model_dir / "model_optimized.onnx").exists():
        raise FileNotFoundError(f"模型文件缺失：{model_dir / 'model_optimized.onnx'}")

    t0 = time.time()
    _model = TextEmbedding(model_name=MODEL_NAME, specific_model_path=str(model_dir))
    # 预热：第一次推理会分配 arena，提前做掉，避免首个真实请求超时
    first = list(_model.embed(["预热"]))[0]
    _dim = len(first)
    print(f"[embed] model loaded in {time.time() - t0:.1f}s, dim={_dim}", flush=True)


class EmbeddingRequest(BaseModel):
    input: Union[str, list[str]]
    model: str | None = None


def _embed(texts: list[str]) -> list[list[float]]:
    if not texts:
        return []
    if len(texts) > MAX_BATCH:
        raise HTTPException(status_code=400, detail=f"单次最多 {MAX_BATCH} 条")
    with _lock:
        vectors = list(_model.embed(texts))  # type: ignore[union-attr]
    out: list[list[float]] = []
    for vec in vectors:
        arr = np.asarray(vec, dtype=np.float32)
        norm = float(np.linalg.norm(arr))
        if norm > 0:
            arr = arr / norm
        out.append(arr.tolist())
    return out


@app.get("/health")
def health() -> dict[str, Any]:
    return {
        "status": "ok" if _model is not None else "loading",
        "model": MODEL_NAME,
        "dim": _dim,
        "loaded": _model is not None,
    }


@app.post("/v1/embeddings")
def embeddings(req: EmbeddingRequest) -> dict[str, Any]:
    if _model is None:
        try:
            load_model(Path(app.state.model_dir))
        except Exception as exc:  # noqa: BLE001 - 交给调用方降级
            raise HTTPException(status_code=503, detail=f"模型未就绪：{exc}") from exc

    texts = [req.input] if isinstance(req.input, str) else list(req.input)
    try:
        vectors = _embed(texts)
    except HTTPException:
        raise
    except Exception as exc:  # noqa: BLE001
        raise HTTPException(status_code=500, detail=f"向量计算失败：{exc}") from exc

    return {
        "object": "list",
        "model": MODEL_NAME,
        "data": [
            {"object": "embedding", "index": i, "embedding": vec}
            for i, vec in enumerate(vectors)
        ],
        "usage": {"prompt_tokens": 0, "total_tokens": 0},
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=8191)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--model-dir", default=str(DEFAULT_MODEL_DIR))
    parser.add_argument("--no-preload", action="store_true", help="不在启动时加载模型")
    args = parser.parse_args()

    model_dir = Path(args.model_dir)
    app.state.model_dir = model_dir
    if not args.no_preload:
        load_model(model_dir)

    import uvicorn

    uvicorn.run(app, host=args.host, port=args.port, log_level="warning")


if __name__ == "__main__":
    main()
