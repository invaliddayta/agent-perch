"""Unit tests for <=58 s energy-valley chunking in stt-worker/worker.py."""
from __future__ import annotations

from collections import OrderedDict
import importlib.util
from pathlib import Path
import unittest

import numpy as np

WORKER_PATH = Path(__file__).resolve().parents[1] / "worker.py"
spec = importlib.util.spec_from_file_location("stt_worker_under_test", WORKER_PATH)
assert spec is not None and spec.loader is not None
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)


class ChunkingTest(unittest.TestCase):
    def test_short_audio_not_split(self) -> None:
        sr = 16000
        for secs in (0.0, 1.0, 30.0, 58.0):
            x = np.ones(int(secs * sr), dtype=np.float32) * 0.1
            chunks = worker.split_energy_valleys(x, sr=sr)
            self.assertEqual(len(chunks), 1)
            self.assertIs(chunks[0], x)

    def test_180s_splits_at_quiet_valleys_and_is_lossless(self) -> None:
        sr = 16000
        x = np.full(180 * sr, 0.2, dtype=np.float32)
        # Plant clear 0.5 s silences centered at 49.0 s, 99.0 s, 149.0 s
        valleys_s = [49.0, 99.0, 149.0]
        for center in valleys_s:
            a = int((center - 0.25) * sr)
            b = int((center + 0.25) * sr)
            x[a:b] = 0.0

        chunks = worker.split_energy_valleys(x, sr=sr)
        self.assertEqual(len(chunks), 4)
        for ch in chunks:
            self.assertLessEqual(len(ch), 58 * sr)
            self.assertGreater(len(ch), 0)

        # Cuts land inside the planted quiet valleys
        cuts_s = []
        acc = 0
        for ch in chunks[:-1]:
            acc += len(ch)
            cuts_s.append(acc / sr)
        for got, want in zip(cuts_s, valleys_s):
            self.assertAlmostEqual(got, want, delta=0.26)

        # Bit-exact lossless partition
        self.assertTrue(np.array_equal(np.concatenate(chunks), x))

    def test_180s_constant_audio_stays_under_58s_cap(self) -> None:
        sr = 16000
        x = np.full(180 * sr, 0.15, dtype=np.float32)
        chunks = worker.split_energy_valleys(x, sr=sr)
        self.assertGreaterEqual(len(chunks), 4)
        for ch in chunks:
            self.assertLessEqual(len(ch), 58 * sr)
        self.assertTrue(np.array_equal(np.concatenate(chunks), x))

    def test_decode_samples_joins_chunks_and_skips_short(self) -> None:
        sr = 16000
        # 120 s -> 3 chunks (~42-58 s each)
        x = np.full(120 * sr, 0.1, dtype=np.float32)
        seen_lens = []

        def fake_features(chunk, n_mels=128):
            seen_lens.append(len(chunk))
            # Pretend second chunk is tiny/silent
            if len(seen_lens) == 2:
                return None, 1
            return chunk, max(2, len(chunk) // 160)

        class FakeEncoder:
            def encode(self, feat, flen):
                return feat, flen

        class FakeDecoder:
            def __init__(self):
                self.i = 0

            def decode(self, enc_out, enc_len):
                self.i += 1
                return [], f"  part {self.i}  "

        text = worker.decode_samples(x, fake_features, FakeEncoder(), FakeDecoder())
        self.assertEqual(len(seen_lens), 3)
        self.assertEqual(text, "part 1 part 2")

    def test_600s_and_900s_chunking_is_lossless_and_bounded(self) -> None:
        sr = 16000
        for total_s in (600, 900):
            x = np.full(total_s * sr, 0.2, dtype=np.float32)
            # Plant quiet 0.5 s pauses every 50 s
            for center in range(50, total_s, 50):
                a = int((center - 0.25) * sr)
                b = int((center + 0.25) * sr)
                x[a:b] = 0.0
            chunks = worker.split_energy_valleys(x, sr=sr)
            self.assertGreaterEqual(len(chunks), total_s // 58)
            for ch in chunks:
                self.assertLessEqual(len(ch), 58 * sr)
                self.assertGreater(len(ch), 0)
            self.assertTrue(np.array_equal(np.concatenate(chunks), x))

    def test_chunk_cache_reuses_completed_prefix_chunks_on_600s_take(self) -> None:
        sr = 16000
        # 600 s audio with distinct non-uniform values so every chunk has a distinct hash
        t = np.linspace(0.0, 600.0, 600 * sr, dtype=np.float32)
        x = (0.2 + 0.05 * np.sin(t * 0.1)).astype(np.float32)
        for center in range(50, 600, 50):
            a = int((center - 0.25) * sr)
            b = int((center + 0.25) * sr)
            x[a:b] = 0.0

        encode_calls = []

        def fake_features(chunk, n_mels=128):
            return chunk, max(2, len(chunk) // 160)

        class CountingEncoder:
            def encode(self, feat, flen):
                encode_calls.append(len(feat))
                # Encode chunk mean/length deterministically so text depends on chunk content
                return (round(float(feat[0]), 4), len(feat)), flen

        class DeterministicDecoder:
            def decode(self, enc_out, enc_len):
                return [], f"c{enc_out[0]}:{enc_out[1]}"

        cache: OrderedDict[bytes, str] = OrderedDict()
        # Simulate growing partial decodes at 70 s, 170 s, 320 s, 595 s, then final at 600 s
        for secs in (70, 170, 320, 595, 600):
            before = len(encode_calls)
            got = worker.decode_samples(
                x[: secs * sr],
                fake_features,
                CountingEncoder(),
                DeterministicDecoder(),
                chunk_cache=cache,
            )
            delta = len(encode_calls) - before
            if secs == 600:
                # Only the final tail chunk grew from 595 -> 600 s: exactly 1 encode call!
                self.assertEqual(delta, 1, f"expected 1 tail encode at 600s, got {delta}")
            elif secs == 70:
                self.assertEqual(delta, 2)

        # Final decode with identical audio must hit cache for 100% of chunks (0 encodes)
        before = len(encode_calls)
        cached_final = worker.decode_samples(
            x,
            fake_features,
            CountingEncoder(),
            DeterministicDecoder(),
            chunk_cache=cache,
        )
        self.assertEqual(len(encode_calls) - before, 0)

        # Must match uncached full decode bit-for-bit
        uncached_final = worker.decode_samples(
            x,
            fake_features,
            CountingEncoder(),
            DeterministicDecoder(),
            chunk_cache=None,
        )
        self.assertEqual(cached_final, uncached_final)

        # LRU bound is respected
        tiny_cache: OrderedDict[bytes, str] = OrderedDict()
        _ = worker.decode_samples(
            x,
            fake_features,
            CountingEncoder(),
            DeterministicDecoder(),
            chunk_cache=tiny_cache,
            max_chunk_cache=4,
        )
        self.assertEqual(len(tiny_cache), 4)


if __name__ == "__main__":
    unittest.main()
