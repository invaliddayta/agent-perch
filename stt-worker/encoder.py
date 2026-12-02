"""Native tinygrad Fluid Speech Pro 1.0 FastConformer encoder.

FP16 weights + FP32 matmul accumulation + FP32 LayerNorms/attention softmax,
chunked TinyJit (chunk_size=4), and bounded LRU bucket cache to keep VRAM footprint small.
"""
from __future__ import annotations

import gc
import math
from collections import OrderedDict
from pathlib import Path
from typing import Dict, Optional, Sequence, Tuple

import numpy as np
from safetensors import safe_open
from tinygrad import Device, Tensor, TinyJit, dtypes

DEFAULT_BUCKETS = (64, 128, 256, 384, 512, 768)  # 5.1s, 10.2s, 20.5s, 30.7s, 41.0s, 61.4s
N_LAYERS = 24
D_MODEL = 1024
N_HEADS = 8
D_HEAD = 128
INV_SQRT_D = 1.0 / math.sqrt(D_HEAD)
LN_EPS = 1e-5
JIT_CHUNK_SIZE = 4
# Keep all 6 standard buckets (64..768, covering 100% of <=60s dictations) warm in JIT
# so alternating dictation lengths never thrash JIT capture; rare >60s dynamic buckets evict LRU.
MAX_JIT_BUCKETS = 6


def sync_device() -> None:
    """Synchronize the active tinygrad compute device."""
    Device[Device.DEFAULT].synchronize()


def _layer_norm(x: Tensor, w: Tensor, b: Tensor, eps: float = LN_EPS) -> Tensor:
    xf = x.cast(dtypes.float32) if x.dtype != dtypes.float32 else x
    mean = xf.mean(axis=-1, keepdim=True)
    xc = xf - mean
    var = (xc * xc).mean(axis=-1, keepdim=True)
    return (xc * (var + eps).rsqrt() * w + b).cast(dtypes.float16)


def _gelu_exact(x: Tensor) -> Tensor:
    xf = x.cast(dtypes.float32) if x.dtype != dtypes.float32 else x
    return (0.5 * xf * (1.0 + (xf * (1.0 / math.sqrt(2.0))).erf())).cast(dtypes.float16)


class LinearFP16:
    """FP16 weight projection with FP32 accumulation."""

    def __init__(self, w_arr: np.ndarray, bias_arr: Optional[np.ndarray] = None):
        w16 = w_arr if (w_arr.dtype == np.float16 and w_arr.flags["C_CONTIGUOUS"]) else np.ascontiguousarray(w_arr, dtype=np.float16)
        self.w = Tensor(w16).realize()
        self.bias: Optional[Tensor] = None
        if bias_arr is not None:
            b16 = bias_arr if (bias_arr.dtype == np.float16 and bias_arr.flags["C_CONTIGUOUS"]) else np.ascontiguousarray(bias_arr, dtype=np.float16)
            self.bias = Tensor(b16).realize()

    def __call__(self, x: Tensor) -> Tensor:
        y = x.matmul(self.w, dtype=dtypes.float32).cast(dtypes.float16)
        if self.bias is not None:
            y = y + self.bias
        return y


class ConformerLayer:
    def __init__(self, weights: Dict[str, np.ndarray], idx: int):
        p = f"layers.{idx}."

        def f32(k: str) -> Tensor:
            arr = weights[p + k]
            if arr.dtype != np.float32 or not arr.flags["C_CONTIGUOUS"]:
                arr = np.ascontiguousarray(arr, dtype=np.float32)
            return Tensor(arr).realize()

        def f16(k: str) -> Tensor:
            arr = weights[p + k]
            if arr.dtype != np.float16 or not arr.flags["C_CONTIGUOUS"]:
                arr = np.ascontiguousarray(arr, dtype=np.float16)
            return Tensor(arr).realize()

        self.norm_ff1_w, self.norm_ff1_b = f32("norm_feed_forward1.weight"), f32("norm_feed_forward1.bias")
        self.norm_att_w, self.norm_att_b = f32("norm_self_att.weight"), f32("norm_self_att.bias")
        self.norm_conv_w, self.norm_conv_b = f32("norm_conv.weight"), f32("norm_conv.bias")
        self.norm_ff2_w, self.norm_ff2_b = f32("norm_feed_forward2.weight"), f32("norm_feed_forward2.bias")
        self.norm_out_w, self.norm_out_b = f32("norm_out.weight"), f32("norm_out.bias")

        self.ff1_w1 = LinearFP16(weights[p + "ff1.w1_t"])
        self.ff1_w2 = LinearFP16(weights[p + "ff1.w2_t"])
        self.ff2_w1 = LinearFP16(weights[p + "ff2.w1_t"])
        self.ff2_w2 = LinearFP16(weights[p + "ff2.w2_t"])

        self.attn_wqkv = LinearFP16(weights[p + "attn.wqkv_b3"])
        self.attn_wo = LinearFP16(weights[p + "attn.wo_t"])
        self.pos_bias_u = f16("attn.pos_bias_u").reshape(1, 1, N_HEADS, D_HEAD)
        self.pos_bias_v = f16("attn.pos_bias_v").reshape(1, 1, N_HEADS, D_HEAD)

        pt = weights[p + "attn.p_table"]
        self.p_center = pt.shape[-1] // 2
        self.p_table = Tensor(
            pt if (pt.dtype == np.float16 and pt.flags["C_CONTIGUOUS"]) else np.ascontiguousarray(pt, dtype=np.float16)
        ).realize()

        self.conv_pw1 = LinearFP16(weights[p + "conv.pw1_t"])
        self.conv_pw2 = LinearFP16(weights[p + "conv.pw2_t"])
        self.conv_dw_w = f16("conv.dw.weight")
        self.conv_dw_b = f16("conv.dw.bias")

    def __call__(self, x: Tensor, valid_1d: Tensor, attn_mask_k: Tensor, attn_mask_q: Tensor) -> Tensor:
        t = x.shape[1]

        # 1. Macaron FFN1 (0.5x)
        h = _layer_norm(x, self.norm_ff1_w, self.norm_ff1_b)
        x = x + (self.ff1_w2(self.ff1_w1(h).silu()) * 0.5)

        # 2. RelPos MHSA (batched QKV [3, T, 1024])
        h = _layer_norm(x, self.norm_att_w, self.norm_att_b)
        qkv = self.attn_wqkv(h.expand(3, t, D_MODEL))
        q = qkv[0:1].reshape(1, t, N_HEADS, D_HEAD)
        k = qkv[1:2].reshape(1, t, N_HEADS, D_HEAD).permute(0, 2, 3, 1)
        v = qkv[2:3].reshape(1, t, N_HEADS, D_HEAD).permute(0, 2, 1, 3)

        q_u = (q + self.pos_bias_u).permute(0, 2, 1, 3)
        q_v = (q + self.pos_bias_v).permute(0, 2, 1, 3)

        p_mat = self.p_table[:, :, :, self.p_center - (t - 1) : self.p_center + t]
        ac = q_u.matmul(k, dtype=dtypes.float32)
        bd = q_v.matmul(p_mat, dtype=dtypes.float32)
        bd = bd.pad(((0, 0), (0, 0), (0, 0), (1, 0))).reshape(1, N_HEADS, 2 * t, t)[:, :, 1:, :].reshape(
            1, N_HEADS, t, 2 * t - 1
        )[:, :, :, :t]

        scores = (ac + bd) * INV_SQRT_D + attn_mask_k
        attn = (scores.softmax(axis=-1) * attn_mask_q).cast(dtypes.float16)
        att_out = attn.matmul(v, dtype=dtypes.float32).cast(dtypes.float16).permute(0, 2, 1, 3).reshape(1, t, D_MODEL)
        x = x + self.attn_wo(att_out)

        # 3. Conformer Conv Module
        h = _layer_norm(x, self.norm_conv_w, self.norm_conv_b)
        pw1 = self.conv_pw1(h)
        a, b = pw1[:, :, :D_MODEL], pw1[:, :, D_MODEL:]
        g = (a * b.sigmoid()).permute(0, 2, 1) * valid_1d
        dw = g.conv2d(self.conv_dw_w, self.conv_dw_b, groups=D_MODEL, padding=4).silu()
        x = x + self.conv_pw2(dw.permute(0, 2, 1))

        # 4. Macaron FFN2 (0.5x)
        h = _layer_norm(x, self.norm_ff2_w, self.norm_ff2_b)
        x = x + (self.ff2_w2(self.ff2_w1(h).silu()) * 0.5)

        # 5. Final LayerNorm
        return _layer_norm(x, self.norm_out_w, self.norm_out_b)


class TinygradFluidEncoder:
    """Fluid Speech Pro FastConformer encoder running on tinygrad."""

    def __init__(
        self,
        safetensors_path: Path,
        buckets: Sequence[int] = DEFAULT_BUCKETS,
        max_jit_buckets: int = MAX_JIT_BUCKETS,
    ):

        self.buckets = tuple(sorted(buckets))
        self.max_jit_buckets = max(1, int(max_jit_buckets))

        weights: Dict[str, np.ndarray] = {}
        with safe_open(str(safetensors_path), framework="numpy") as f:
            for k in f.keys():
                weights[k] = f.get_tensor(k)

        if "__packed_fp16_max_t__" not in weights:
            raise RuntimeError(f"{safetensors_path} is not a packed FP16 Fluid encoder safetensors bundle")
        self.max_t = int(weights["__packed_fp16_max_t__"][0])
        if max(self.buckets) > self.max_t:
            raise RuntimeError(f"Bucket max {max(self.buckets)} exceeds packed max_t {self.max_t}")

        def f16(k: str) -> Tensor:
            arr = weights[k]
            if arr.dtype != np.float16 or not arr.flags["C_CONTIGUOUS"]:
                arr = np.ascontiguousarray(arr, dtype=np.float16)
            return Tensor(arr).realize()

        def f32(k: str) -> Tensor:
            arr = weights[k]
            if arr.dtype != np.float32 or not arr.flags["C_CONTIGUOUS"]:
                arr = np.ascontiguousarray(arr, dtype=np.float32)
            return Tensor(arr).realize()

        self.sub_c0_w, self.sub_c0_b = f16("pre_encode.conv.0.weight"), f16("pre_encode.conv.0.bias")
        self.sub_c2_w, self.sub_c2_b = f16("pre_encode.conv.2.weight"), f16("pre_encode.conv.2.bias")
        self.sub_c3_w, self.sub_c3_b = f16("pre_encode.conv.3.weight"), f16("pre_encode.conv.3.bias")
        self.sub_c5_w, self.sub_c5_b = f16("pre_encode.conv.5.weight"), f16("pre_encode.conv.5.bias")
        self.sub_c6_w, self.sub_c6_b = f16("pre_encode.conv.6.weight"), f16("pre_encode.conv.6.bias")
        self.sub_out = LinearFP16(weights["pre_encode.out.weight_t"], bias_arr=weights["pre_encode.out.bias"])

        self.fv_ln_w, self.fv_ln_b = f32("fv_insert.ln.weight"), f32("fv_insert.ln.bias")
        self.fv_down = LinearFP16(weights["fv_insert.down.weight_t"], bias_arr=weights["fv_insert.down.bias"])
        self.fv_mix_w, self.fv_mix_b = f16("fv_insert.mix.weight"), f16("fv_insert.mix.bias")
        self.fv_up = LinearFP16(weights["fv_insert.up.weight_t"], bias_arr=weights["fv_insert.up.bias"])

        self.layers = [ConformerLayer(weights, i) for i in range(N_LAYERS)]
        sync_device()

        self._runners: OrderedDict[int, object] = OrderedDict()

    def _frontend_graph(self, mel, m0, m1, m2, m3, valid_1d) -> Tensor:
        x = (mel * m0).conv2d(self.sub_c0_w, self.sub_c0_b, stride=2, padding=1)
        x = (x * m1).relu()
        x = x.conv2d(self.sub_c2_w, self.sub_c2_b, stride=2, padding=1, groups=256) * m2
        x = (x.conv2d(self.sub_c3_w, self.sub_c3_b, stride=1, padding=0) * m2).relu()
        x = x.conv2d(self.sub_c5_w, self.sub_c5_b, stride=2, padding=1, groups=256) * m3
        x = (x.conv2d(self.sub_c6_w, self.sub_c6_b, stride=1, padding=0) * m3).relu()

        t_enc = x.shape[2]
        x = self.sub_out(x.permute(0, 2, 1, 3).reshape(1, t_enc, 4096))

        h = self.fv_down(_layer_norm(x, self.fv_ln_w, self.fv_ln_b))
        h = h.permute(0, 2, 1) * valid_1d
        h = _gelu_exact(h.conv2d(self.fv_mix_w, self.fv_mix_b, groups=D_MODEL, padding=7))
        return (x + self.fv_up(h.permute(0, 2, 1))).contiguous().realize()

    def _finish_output(self, x: Tensor) -> Tensor:
        return x.permute(0, 2, 1).cast(dtypes.float32).contiguous().realize()

    def _get_runner(self, t_enc: int):
        if t_enc in self._runners:
            self._runners.move_to_end(t_enc)
            return self._runners[t_enc]

        while len(self._runners) >= self.max_jit_buckets:
            self._runners.popitem(last=False)
            gc.collect()
            Device[Device.DEFAULT].allocator.free_cache()

        @TinyJit
        def _jit_front(mel, m0, m1, m2, m3, valid_1d):
            return self._frontend_graph(mel, m0, m1, m2, m3, valid_1d)

        chunk_jits = []
        for start in range(0, N_LAYERS, JIT_CHUNK_SIZE):
            end = min(start + JIT_CHUNK_SIZE, N_LAYERS)
            is_last = end == N_LAYERS
            sub_layers = self.layers[start:end]

            def _make_chunk(layers_slice, finish):
                @TinyJit
                def _jit_chunk(x, valid_1d, attn_k, attn_q):
                    for lyr in layers_slice:
                        x = lyr(x, valid_1d, attn_k, attn_q)
                    if finish:
                        return self._finish_output(x)
                    return x.contiguous().realize()

                return _jit_chunk

            chunk_jits.append(_make_chunk(sub_layers, is_last))

        def _run_chunked(mel, m0, m1, m2, m3, valid_1d, attn_k, attn_q):
            x = _jit_front(mel, m0, m1, m2, m3, valid_1d)
            for cj in chunk_jits:
                x = cj(x, valid_1d, attn_k, attn_q)
            return x

        self._runners[t_enc] = _run_chunked
        return _run_chunked

    def pick_bucket(self, frames: int) -> int:
        needed = max(1, (frames + 7) // 8)
        for b in self.buckets:
            if b >= needed:
                return b
        aligned = ((needed + 63) // 64) * 64
        if aligned > self.max_t:
            raise ValueError(f"audio too long: T_enc={needed} exceeds max_t={self.max_t}")
        return aligned

    def _prepare_inputs(self, features: np.ndarray, feat_len: int, bucket_t_enc: Optional[int] = None):
        frames = features.shape[2]
        t_enc = bucket_t_enc if bucket_t_enc is not None else self.pick_bucket(frames)
        t_mel = t_enc * 8

        mel_np = np.zeros((1, 1, t_mel, 128), dtype=np.float16)
        mel_np[0, 0, :frames, :] = features[0].T.astype(np.float16, copy=False)

        l0 = feat_len
        l1 = (l0 - 1) // 2 + 1
        l2 = (l1 - 1) // 2 + 1
        l3 = (l2 - 1) // 2 + 1

        def mask_1d(total: int, valid: int, shape: Tuple[int, ...], dt=np.float16) -> np.ndarray:
            arr = np.zeros(total, dtype=dt)
            arr[: min(valid, total)] = 1.0
            return arr.reshape(shape)

        m0 = mask_1d(t_mel, l0, (1, 1, t_mel, 1))
        m1 = mask_1d(t_mel // 2, l1, (1, 1, t_mel // 2, 1))
        m2 = mask_1d(t_mel // 4, l2, (1, 1, t_mel // 4, 1))
        m3 = mask_1d(t_enc, l3, (1, 1, t_enc, 1))
        valid_1d = mask_1d(t_enc, l3, (1, 1, t_enc))

        attn_k = np.full((1, 1, 1, t_enc), -10000.0, dtype=np.float32)
        attn_k[:, :, :, :l3] = 0.0
        attn_q = mask_1d(t_enc, l3, (1, 1, t_enc, 1), dt=np.float32)

        tensors = (
            Tensor(mel_np),
            Tensor(m0),
            Tensor(m1),
            Tensor(m2),
            Tensor(m3),
            Tensor(valid_1d),
            Tensor(attn_k),
            Tensor(attn_q),
        )
        return t_enc, l3, tensors

    def warmup_bucket(self, t_enc: int) -> None:
        dummy = np.zeros((1, 128, t_enc * 8), dtype=np.float32)
        feat_len = t_enc * 8 - 1
        runner = self._get_runner(t_enc)
        for _ in range(3):
            _, _, tensors = self._prepare_inputs(dummy, feat_len, bucket_t_enc=t_enc)
            _ = runner(*tensors).numpy()

    def encode(self, features: np.ndarray, feat_len: int, bucket_t_enc: Optional[int] = None) -> Tuple[np.ndarray, int]:
        t_enc, l3, tensors = self._prepare_inputs(features, feat_len, bucket_t_enc=bucket_t_enc)
        runner = self._get_runner(t_enc)
        out = runner(*tensors).numpy()
        return np.ascontiguousarray(out[:, :, :l3], dtype=np.float32), l3
