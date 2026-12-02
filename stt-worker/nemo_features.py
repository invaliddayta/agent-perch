"""NeMo 128-mel log-mel frontend and s16le PCM resampler (pure NumPy + SciPy)."""
from __future__ import annotations

import math
from functools import lru_cache
from typing import Tuple

import numpy as np
from scipy.signal import resample_poly

N_FFT = 512
WIN = 400
HOP = 160
TARGET_SR = 16000
PREEMPH = np.float32(0.97)
LOG_GUARD = np.float32(1.0 / (1 << 24))
BINS = N_FFT // 2 + 1
SUPPORTED_RATES = (8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000)


def _hz_to_mel(hz: float) -> float:
    f_sp = 200.0 / 3.0
    min_log_hz = 1000.0
    min_log_mel = min_log_hz / f_sp
    logstep = math.log(6.4) / 27.0
    if hz >= min_log_hz:
        return min_log_mel + math.log(hz / min_log_hz) / logstep
    return hz / f_sp


def _mel_to_hz(mel: float) -> float:
    f_sp = 200.0 / 3.0
    min_log_hz = 1000.0
    min_log_mel = min_log_hz / f_sp
    logstep = math.log(6.4) / 27.0
    if mel >= min_log_mel:
        return min_log_hz * math.exp(logstep * (mel - min_log_mel))
    return f_sp * mel


@lru_cache(maxsize=4)
def mel_filterbank(n_mels: int = 128) -> np.ndarray:
    """Return `[257, n_mels]` float32 Slaney-normalized mel filterbank."""
    sr = float(TARGET_SR)
    fft_freqs = np.linspace(0.0, sr / 2.0, BINS, dtype=np.float64)
    lo, hi = _hz_to_mel(0.0), _hz_to_mel(sr / 2.0)
    mel_f = np.array(
        [_mel_to_hz(lo + (hi - lo) * i / (n_mels + 1)) for i in range(n_mels + 2)],
        dtype=np.float64,
    )
    out = np.zeros((BINS, n_mels), dtype=np.float32)
    for m in range(n_mels):
        d0 = mel_f[m + 1] - mel_f[m]
        d1 = mel_f[m + 2] - mel_f[m + 1]
        enorm = 2.0 / (mel_f[m + 2] - mel_f[m])
        lower = -(mel_f[m] - fft_freqs) / d0
        upper = (mel_f[m + 2] - fft_freqs) / d1
        w = np.maximum(0.0, np.minimum(lower, upper)).astype(np.float32)
        out[:, m] = (w.astype(np.float64) * enorm).astype(np.float32)
    return out


_HANN_WIN = np.hanning(WIN).astype(np.float64)
_PAD = (N_FFT - WIN) // 2


def pcm_s16le_to_16k(pcm: bytes, sample_rate: int) -> np.ndarray:
    """Convert raw s16le mono PCM bytes at `sample_rate` Hz to contiguous float32 at 16 kHz."""
    if sample_rate not in SUPPORTED_RATES:
        raise ValueError(f"unsupported sample rate {sample_rate}")
    n_bytes = len(pcm) & ~1
    if n_bytes == 0:
        return np.empty(0, dtype=np.float32)
    audio = np.frombuffer(pcm[:n_bytes], dtype="<i2").astype(np.float32) * np.float32(1.0 / 32768.0)
    if sample_rate != TARGET_SR:
        g = math.gcd(TARGET_SR, sample_rate)
        audio = resample_poly(audio, TARGET_SR // g, sample_rate // g).astype(np.float32, copy=False)
    return np.ascontiguousarray(audio, dtype=np.float32)


def compute_features(samples_16k: np.ndarray, n_mels: int = 128) -> Tuple[np.ndarray, int]:
    """Compute `[1, n_mels, frames]` float32 normalized log-mel features and valid `length`."""
    samples = np.asarray(samples_16k, dtype=np.float32).reshape(-1)
    n = samples.shape[0]
    lens = n // HOP
    if lens < 2:
        return np.zeros((1, n_mels, 0), dtype=np.float32), 0

    x = np.zeros(n + N_FFT, dtype=np.float32)
    x[N_FFT // 2] = samples[0]
    if n > 1:
        x[N_FFT // 2 + 1 : N_FFT // 2 + n] = samples[1:] - PREEMPH * samples[:-1]

    frames = lens + 1
    stride = x.strides[0]
    framed = np.lib.stride_tricks.as_strided(
        x, shape=(frames, N_FFT), strides=(HOP * stride, stride)
    )
    windowed = np.zeros((frames, N_FFT), dtype=np.float64)
    windowed[:, _PAD : _PAD + WIN] = framed[:, _PAD : _PAD + WIN].astype(np.float64) * _HANN_WIN
    spec = np.fft.rfft(windowed, n=N_FFT, axis=1)
    mag = np.abs(spec).astype(np.float32)
    power = mag * mag

    mel = power @ mel_filterbank(n_mels)
    logmel = np.log(mel + LOG_GUARD)

    valid = logmel[:lens, :]
    mean = np.sum(valid, axis=0, dtype=np.float32) / np.float32(lens)
    diff = valid - mean
    var = np.sum(diff * diff, axis=0, dtype=np.float32) / np.float32(lens - 1)
    sd = np.sqrt(var) + np.float32(1e-5)

    out = np.zeros((1, n_mels, frames), dtype=np.float32)
    out[0, :, :lens] = ((valid - mean) / sd).T
    return out, lens
