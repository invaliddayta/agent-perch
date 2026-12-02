"""Perch local GPU STT worker: Fluid Speech Pro 1.0 via tinygrad.

Wire-compatible stdin/stdout NDJSON + raw s16le PCM framing protocol:
  stdin:  `{"id": n, "rate": 16000, "bytes": N}\n` followed by `N` raw bytes of s16le mono PCM
  stdout: `{"ready": true, "loadMs": ms, "device": "..."}\n` (or `{"fatal": "..."}\n` + exit 1),
          then per request `{"id": n, "text": "...", "ms": decode_ms}\n` or `{"id": n, "error": "..."}\n`.
  EOF on stdin exits 0.

Backend selection:
- Defaults to tinygrad OpenCL (`DEV=CL`), or honors any GPU `DEV` supported by tinygrad
  (`CL`, `CUDA`, `NV`, `AMD`, `HIP`, `METAL`). Refuses slow CPU fallback unless `PERCH_STT_ALLOW_CPU=1`.
- Optional `PERCH_STT_DEVICE_FILTER` substring restricts OpenCL platform/device selection.
- Exits 1 with a clear `{"fatal": ...}` line + stderr log if the GPU backend or model files are unavailable.
"""
from __future__ import annotations

import argparse
from collections import OrderedDict
import ctypes
import hashlib
import json
import os
import signal
import sys
import time
from pathlib import Path
from typing import Tuple

REQUIRED_MODEL_FILES = (
    "encoder_fp16.safetensors",
    "decoder_joint_fp32.safetensors",
    "vocab.txt",
)

# Bounded LRU cache of decoded <=58 s chunk texts keyed by 16-byte BLAKE2b digest.
# Because `split_energy_valleys` fixes every completed chunk boundary once audio passes
# `pos + 58 s`, caching completed chunks makes partial and final decodes of 10-15 min takes
# O(1) (decoding only the <=58 s tail chunk) with bit-exact parity.
MAX_CHUNK_CACHE = 128


def _out(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def _log(msg: str) -> None:
    sys.stderr.write(f"perch-stt-worker: {msg}\n")
    sys.stderr.flush()


def _fatal(msg: str, as_health: bool = False) -> int:
    _log(f"FATAL: {msg}")
    if as_health:
        _out({"ok": False, "error": msg})
    else:
        _out({"fatal": msg})
    return 1


def _resolve_model_dir(cli_model: str | None = None) -> Path:
    raw = cli_model or os.environ.get("PERCH_STT_MODEL", "").strip()
    if not raw:
        raise RuntimeError("no speech model in (PERCH_STT_MODEL not set): run scripts/prepare-stt.sh")
    p = Path(raw)
    missing = [f for f in REQUIRED_MODEL_FILES if not (p / f).is_file()]
    if missing:
        raise RuntimeError(
            f"no speech model in {p} (missing {', '.join(missing)}): run scripts/prepare-stt.sh"
        )
    return p


def _ensure_cache_dir() -> str:
    cache_path = os.environ.get("CACHEDB", "").strip()
    if not cache_path:
        xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
        base = Path(xdg) if xdg else (Path.home() / ".cache")
        cache_path = str(base / "perch-stt" / "cl_tinygrad_cache.db")
        os.environ["CACHEDB"] = cache_path
    Path(cache_path).parent.mkdir(parents=True, exist_ok=True)
    return cache_path


def _cl_str(fn, handle, param: int) -> str:
    sz = ctypes.c_size_t(0)
    if fn(handle, param, 0, None, ctypes.byref(sz)) != 0 or sz.value == 0:
        return ""
    buf = ctypes.create_string_buffer(sz.value)
    if fn(handle, param, sz.value, buf, None) != 0:
        return ""
    return buf.value.decode("utf-8", errors="replace").strip()


def verify_gpu_backend() -> Tuple[str, str]:
    """Verify tinygrad selected a working compute backend (no accidental CPU fallback)."""
    dev_env = os.environ.get("DEV", "CL").strip().upper() or "CL"
    allow_cpu = os.environ.get("PERCH_STT_ALLOW_CPU", "").strip() == "1"
    if dev_env in ("CPU", "PYTHON", "LLVM") and not allow_cpu:
        raise RuntimeError(
            f"refusing slow CPU backend DEV={dev_env!r} (set PERCH_STT_ALLOW_CPU=1 to override)"
        )
    os.environ["DEV"] = dev_env

    from tinygrad import Device, Tensor, dtypes

    active = Device.DEFAULT
    if active in ("CPU", "PYTHON") and not allow_cpu:
        raise RuntimeError(f"tinygrad fell back to DEV={active!r} (set PERCH_STT_ALLOW_CPU=1 to override)")

    plat_name = active
    dev_name = active
    if active == "CL":
        from tinygrad.runtime.autogen import opencl as cl

        dev = Device["CL"]
        dev_name = _cl_str(cl.clGetDeviceInfo, dev.cl_dev, cl.CL_DEVICE_NAME) or "OpenCL"
        plat_id = cl.cl_platform_id()
        st = cl.clGetDeviceInfo(
            dev.cl_dev, cl.CL_DEVICE_PLATFORM, ctypes.sizeof(plat_id), ctypes.byref(plat_id), None
        )
        plat_name = _cl_str(cl.clGetPlatformInfo, plat_id, cl.CL_PLATFORM_NAME) if st == 0 else "OpenCL"
        if "llvmpipe" in dev_name.lower() and not allow_cpu:
            raise RuntimeError(f"refusing software OpenCL device {dev_name!r} ({plat_name!r})")
        dev_filter = os.environ.get("PERCH_STT_DEVICE_FILTER", "").strip().lower()
        if dev_filter and dev_filter not in dev_name.lower() and dev_filter not in plat_name.lower():
            raise RuntimeError(
                f"OpenCL device {dev_name!r} ({plat_name!r}) does not match PERCH_STT_DEVICE_FILTER={dev_filter!r}"
            )

    # Quick 16x16 FP16 matmul probe to verify actual compute execution
    a = Tensor.ones(16, 16, dtype=dtypes.float16)
    s = float(a.matmul(a, dtype=dtypes.float32).sum().numpy())
    if abs(s - 4096.0) > 1e-2:
        raise RuntimeError(f"sanity matmul failed on {dev_name}: got {s}, expected 4096.0")
    Device[active].synchronize()
    return plat_name, dev_name


def _read_exact(stream, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def split_energy_valleys(
    samples,
    sr: int = 16000,
    max_chunk_s: float = 58.0,
    search_lo_s: float = 42.0,
    win_ms: int = 250,
):
    """Split >58 s audio into <=58 s chunks at low-energy pauses in [42 s, 58 s].

    Keeps every encode within the pre-warmed DEFAULT_BUCKETS (<=61.44 s), avoiding both the
    packed FP16 encoder's max_t=1536 (122.88 s) ceiling and FastConformer >60 s word-drop.
    Takes <=58 s return `[samples]` untouched.
    """
    import numpy as np

    max_n = int(round(max_chunk_s * sr))
    n = len(samples)
    if n <= max_n:
        return [samples]

    lo_off = int(round(search_lo_s * sr))
    win = max(1, int(round(win_ms * sr / 1000.0)))
    chunks = []
    pos = 0
    while n - pos > max_n:
        lo = pos + lo_off
        hi = pos + max_n
        seg = samples[lo:hi]
        if len(seg) > win:
            sq = np.square(seg.astype(np.float64, copy=False))
            cs = np.empty(len(sq) + 1, dtype=np.float64)
            cs[0] = 0.0
            np.cumsum(sq, out=cs[1:])
            wsum = cs[win:] - cs[:-win]
            cut = lo + int(np.argmin(wsum)) + (win // 2)
        else:
            cut = hi
        chunks.append(samples[pos:cut])
        pos = cut
    if pos < n:
        chunks.append(samples[pos:])
    return chunks


def decode_samples(
    samples,
    compute_features,
    encoder,
    decoder,
    chunk_cache: OrderedDict[bytes, str] | None = None,
    max_chunk_cache: int = MAX_CHUNK_CACHE,
) -> str:
    """Decode mono 16 kHz float32 samples, chunking takes >58 s at energy valleys.

    When `chunk_cache` is provided, each <=58 s chunk is keyed by its 16-byte BLAKE2b digest so
    repeated partials and the final decode of a long take reuse already-decoded prefix chunks
    without re-running feature extraction, the GPU encoder, or the TDT decoder.
    """
    import numpy as np

    parts: list[str] = []
    for chunk in split_energy_valleys(samples):
        key: bytes | None = None
        if chunk_cache is not None:
            c_contig = np.ascontiguousarray(chunk, dtype=np.float32)
            key = hashlib.blake2b(memoryview(c_contig), digest_size=16).digest()
            cached = chunk_cache.get(key)
            if cached is not None:
                chunk_cache.move_to_end(key)
                if cached:
                    parts.append(cached)
                continue
        feat, flen = compute_features(chunk, n_mels=128)
        if flen < 2:
            part = ""
        else:
            enc_out, enc_len = encoder.encode(feat, flen)
            _, part = decoder.decode(enc_out, enc_len)
            part = part.strip()
        if chunk_cache is not None and key is not None:
            chunk_cache[key] = part
            chunk_cache.move_to_end(key)
            while len(chunk_cache) > max_chunk_cache:
                chunk_cache.popitem(last=False)
        if part:
            parts.append(part)
    return " ".join(parts)


def cmd_health_check(model_arg: str | None) -> int:
    t0 = time.perf_counter()
    try:
        cache_path = _ensure_cache_dir()
        model_dir = _resolve_model_dir(model_arg)
        plat, dev = verify_gpu_backend()
    except Exception as e:
        return _fatal(f"GPU STT health check failed: {e}", as_health=True)
    _out(
        {
            "ok": True,
            "platform": plat,
            "device": dev,
            "model": str(model_dir),
            "cache": cache_path,
            "ms": int((time.perf_counter() - t0) * 1000),
        }
    )
    return 0


def cmd_warmup(model_arg: str | None) -> int:
    t0 = time.perf_counter()
    try:
        cache_path = _ensure_cache_dir()
        model_dir = _resolve_model_dir(model_arg)
        plat, dev = verify_gpu_backend()
        from .decoder import FastTDTDecoder
        from .encoder import DEFAULT_BUCKETS, TinygradFluidEncoder

        _log(f"warming kernel cache {cache_path} on {dev} ({plat})...")
        enc = TinygradFluidEncoder(model_dir / "encoder_fp16.safetensors")
        _ = FastTDTDecoder(model_dir / "decoder_joint_fp32.safetensors", model_dir / "vocab.txt")
        bucket_times = {}
        for b in DEFAULT_BUCKETS:
            tb = time.perf_counter()
            enc.warmup_bucket(b)
            dt_ms = int((time.perf_counter() - tb) * 1000)
            bucket_times[str(b)] = dt_ms
            _log(f"  warmed bucket T={b} ({b * 0.08:.1f}s) in {dt_ms} ms")
    except Exception as e:
        return _fatal(f"GPU STT warmup failed: {e}")

    _out(
        {
            "ok": True,
            "device": dev,
            "cache": cache_path,
            "bucketsMs": bucket_times,
            "totalMs": int((time.perf_counter() - t0) * 1000),
        }
    )
    return 0


def cmd_serve(model_arg: str | None) -> int:
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    t0 = time.perf_counter()
    try:
        _ensure_cache_dir()
        model_dir = _resolve_model_dir(model_arg)
        plat, dev = verify_gpu_backend()

        from .decoder import FastTDTDecoder
        from .encoder import TinygradFluidEncoder
        from .nemo_features import compute_features, pcm_s16le_to_16k

        encoder = TinygradFluidEncoder(model_dir / "encoder_fp16.safetensors")
        decoder = FastTDTDecoder(model_dir / "decoder_joint_fp32.safetensors", model_dir / "vocab.txt")
    except Exception as e:
        return _fatal(str(e))

    load_ms = int((time.perf_counter() - t0) * 1000)
    _log(f"ready in {load_ms} ms on {dev} ({plat}), model={model_dir}")
    _out({"ready": True, "loadMs": load_ms, "device": f"{dev} ({plat})"})

    inp = sys.stdin.buffer
    chunk_cache: OrderedDict[bytes, str] = OrderedDict()
    while True:
        raw_line = inp.readline()
        if not raw_line:
            return 0
        try:
            req = json.loads(raw_line.decode("utf-8"))
            if not isinstance(req, dict):
                raise ValueError(f"expected JSON object, got {type(req).__name__}")
        except Exception as e:
            _out({"id": None, "error": str(e)})
            continue

        req_id = req.get("id")
        rate = int(req.get("rate", 16000))
        nbytes = int(req.get("bytes", 0))
        pcm = _read_exact(inp, nbytes) if nbytes > 0 else b""

        td0 = time.perf_counter()
        try:
            samples = pcm_s16le_to_16k(pcm, rate)
            text = decode_samples(samples, compute_features, encoder, decoder, chunk_cache=chunk_cache)
            ms = int((time.perf_counter() - td0) * 1000)
            _out({"id": req_id, "text": text, "ms": ms})
        except Exception as e:
            _log(f"decode error (id={req_id}): {e}")
            _out({"id": req_id, "error": str(e)})


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Perch Fluid Speech Pro local GPU STT worker (tinygrad)")
    ap.add_argument("--model", default=None, help="Override PERCH_STT_MODEL directory")
    ap.add_argument("--health-check", action="store_true", help="Verify tinygrad GPU backend + model files and exit")
    ap.add_argument("--warmup", action="store_true", help="Pre-compile all standard buckets into CACHEDB and exit")
    args = ap.parse_args(argv)

    if args.health_check:
        return cmd_health_check(args.model)
    if args.warmup:
        return cmd_warmup(args.model)
    return cmd_serve(args.model)


if __name__ == "__main__":
    raise SystemExit(main())
