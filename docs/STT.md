# Optional Local Speech-to-Text (STT)

The dashboard includes a microphone button in the boss chat (requires HTTPS in browsers). Audio streams over WebSocket (`/api/stt`) as 16 kHz mono signed 16-bit PCM frames to `perch-stt`, which delegates transcription to an external worker command.

Perch runs completely fine without STT—if no model or worker is configured, the rest of the dashboard is unaffected.

## Worker Protocol (`PERCH_STT_CMD`)

By default, `perch-web` looks for `stt-worker/worker.py` or the command specified in `PERCH_STT_CMD`. You can plug in **any** transcription engine (whisper.cpp, faster-whisper, Parakeet, tinygrad, etc.) that speaks the newline-delimited JSON + raw PCM stdio protocol:

1. **Startup:** Worker writes `{"type":"ready"}` to stdout once loaded.
2. **Request:** `perch-stt` writes a JSON header line to stdin:
   ```json
   {"type":"transcribe","id":1,"samples":48000,"final":true}
   ```
   followed immediately by `samples * 2` bytes of little-endian `int16` PCM at 16 kHz.
3. **Response:** Worker writes one JSON line to stdout:
   ```json
   {"type":"result","id":1,"text":"transcribed text","final":true}
   ```

## Included Reference Worker (`stt-worker/`)

`stt-worker/` is a reference GPU worker built on [tinygrad](https://github.com/tinygrad/tinygrad) running NVIDIA Parakeet TDT 0.6B v3 (multilingual, FP16) with:
- Automatic energy-valley chunking (`<= 58 s` per chunk) for arbitrary-length recordings.
- 128-entry BLAKE2b LRU chunk cache so long streaming takes only transcribe the newest tail chunk.
- Configurable GPU backend via tinygrad's standard `DEV` variable (`CL`, `CUDA`, `NV`, `AMD`, `HIP`, `METAL`). CPU fallback is refused by default unless `PERCH_STT_ALLOW_CPU=1` is explicitly set.

### Setup

1. Download or prepare FP16 model weights:
   ```bash
   ./scripts/prepare-stt.sh "$HOME/data/models/fluid-speech-pro-fp16"
   ```
2. Configure environment variables for `perch-web` as needed:
   - `PERCH_STT_MODEL`: path to model directory (default `$HOME/data/models/fluid-speech-pro-fp16`).
   - `PERCH_STT_CMD`: override worker launch command (e.g. a Python virtualenv or alternative STT binary).
   - `DEV`: tinygrad backend (`CL`, `CUDA`, `AMD`, `METAL`, etc.).
   - `PERCH_STT_DEVICE_FILTER`: optional substring filter to pick a specific GPU on multi-GPU hosts.
   - `PERCH_STT_ALLOW_CPU=1`: opt in to slow CPU inference when no GPU is present.
   - `PERCH_STT_CORPUS=0`: disable saving local dictation clips for personal accuracy evaluation.

## Custom Vocabulary / Jargon Rules

`crates/perch-stt/data/jargon.json` contains generic software-engineering phrase normalizations (e.g. `perch`, `tmux`, `systemd`, `GitHub`).

To add your own domain terms, project names, or acronyms without modifying the repository, place a JSON file at `~/.perch/stt-jargon.json` using the same schema:

```json
{
  "entries": [
    {
      "canonical": "Kubernetes",
      "aliases": ["kube ernetes", "kuber netes"],
      "max_distance": 2
    }
  ]
}
```

User rules are merged on top of the built-in lexicon at startup.
