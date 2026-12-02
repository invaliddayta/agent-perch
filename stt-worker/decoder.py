"""Pure-NumPy/OpenBLAS greedy TDT decoder & joiner loading `decoder_joint_fp32.safetensors`."""
from __future__ import annotations

import re
from pathlib import Path
from typing import List, Tuple

import numpy as np
from safetensors import safe_open

_SPACE_RE = re.compile(r"\A\s|\s\B|(\s)\b")


def load_vocab(vocab_path: Path) -> Tuple[List[str], int]:
    """Load SentencePiece vocab.txt and return `(vocab_tokens, blank_idx)`."""
    tokens: List[Tuple[int, str]] = []
    for line in vocab_path.read_text(encoding="utf-8").splitlines():
        if not line:
            continue
        tok, idx_str = line.rsplit(" ", 1)
        tokens.append((int(idx_str), tok))
    tokens.sort(key=lambda x: x[0])
    vocab = [t for _, t in tokens]
    blank_idx = vocab.index("<blk>") if "<blk>" in vocab else len(vocab) - 1
    return vocab, blank_idx


def decode_tokens(vocab: List[str], token_ids: List[int]) -> str:
    """Decode SentencePiece token IDs into display text (matching NeMo / onnx-asr / Perch)."""
    raw = "".join(vocab[i] for i in token_ids if 0 <= i < len(vocab)).replace("\u2581", " ")
    return _SPACE_RE.sub(lambda m: " " if m.group(1) is not None else "", raw).strip()


def _sigmoid(x: np.ndarray) -> np.ndarray:
    return 1.0 / (1.0 + np.exp(-x))


class FastTDTDecoder:
    """Pure-NumPy/OpenBLAS greedy TDT decoder with batched encoder projection and blank-frame LSTM caching."""

    def __init__(self, safetensors_path: Path, vocab_path: Path, max_tokens_per_step: int = 10):
        self.vocab, self.blank_idx = load_vocab(vocab_path)
        self.vocab_size = len(self.vocab)
        self.max_tokens_per_step = max_tokens_per_step

        t = {}
        with safe_open(str(safetensors_path), framework="numpy") as f:
            for k in f.keys():
                t[k] = np.ascontiguousarray(f.get_tensor(k), dtype=np.float32)

        self.embed = t["embed"]
        self.hidden = int(self.embed.shape[1])
        self.lstm_layers = [
            (t["lstm0.w_t"], t["lstm0.r_t"], t["lstm0.b"]),
            (t["lstm1.w_t"], t["lstm1.r_t"], t["lstm1.b"]),
        ]
        self.w_enc, self.b_enc = t["w_enc"], t["b_enc"]
        self.w_pred, self.b_pred = t["w_pred"], t["b_pred"]
        self.w_out, self.b_out = t["w_out"], t["b_out"]

    def _pred_step(
        self, tok: int, h0: np.ndarray, c0: np.ndarray, h1: np.ndarray, c1: np.ndarray
    ) -> Tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray, np.ndarray]:
        H = self.hidden
        x = self.embed[tok]

        w0_t, r0_t, b0 = self.lstm_layers[0]
        g0 = x @ w0_t + h0 @ r0_t + b0
        c0_new = _sigmoid(g0[2 * H : 3 * H]) * c0 + _sigmoid(g0[:H]) * np.tanh(g0[3 * H :])
        h0_new = _sigmoid(g0[H : 2 * H]) * np.tanh(c0_new)

        w1_t, r1_t, b1 = self.lstm_layers[1]
        g1 = h0_new @ w1_t + h1 @ r1_t + b1
        c1_new = _sigmoid(g1[2 * H : 3 * H]) * c1 + _sigmoid(g1[:H]) * np.tanh(g1[3 * H :])
        h1_new = _sigmoid(g1[H : 2 * H]) * np.tanh(c1_new)

        pred_proj = h1_new @ self.w_pred + self.b_pred
        return pred_proj, h0_new, c0_new, h1_new, c1_new

    def decode(self, enc_out: np.ndarray, enc_len: int) -> Tuple[List[int], str]:
        """Greedy TDT decode from encoder output `[1, 1024, T_enc]` float32 and valid `enc_len`."""
        t_max = min(int(enc_len), enc_out.shape[2])
        if t_max <= 0:
            return [], ""

        enc_t = np.ascontiguousarray(enc_out[0, :, :t_max].T, dtype=np.float32)
        enc_proj = enc_t @ self.w_enc + self.b_enc

        H = self.hidden
        h0 = np.zeros(H, dtype=np.float32)
        c0 = np.zeros(H, dtype=np.float32)
        h1 = np.zeros(H, dtype=np.float32)
        c1 = np.zeros(H, dtype=np.float32)

        pred_proj, cand_h0, cand_c0, cand_h1, cand_c1 = self._pred_step(self.blank_idx, h0, c0, h1, c1)

        tokens: List[int] = []
        v_size = self.vocab_size
        w_out = self.w_out
        b_out = self.b_out
        blank_idx = self.blank_idx
        max_per_step = self.max_tokens_per_step

        t = 0
        emitted = 0
        while t < t_max:
            joint = enc_proj[t] + pred_proj
            np.maximum(joint, 0.0, out=joint)
            logits = joint @ w_out + b_out

            tok = int(np.argmax(logits[:v_size]))
            step = int(np.argmax(logits[v_size:])) if logits.size > v_size else 0

            if tok != blank_idx:
                h0, c0, h1, c1 = cand_h0, cand_c0, cand_h1, cand_c1
                tokens.append(tok)
                emitted += 1
                pred_proj, cand_h0, cand_c0, cand_h1, cand_c1 = self._pred_step(tok, h0, c0, h1, c1)

            if step > 0:
                t += step
                emitted = 0
            elif tok == blank_idx or emitted == max_per_step:
                t += 1
                emitted = 0

        return tokens, decode_tokens(self.vocab, tokens)
