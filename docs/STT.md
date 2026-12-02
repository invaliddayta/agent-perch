# Optional Local Speech-to-Text (STT)

The dashboard includes a microphone button in the boss chat (requires HTTPS in browsers). Audio streams over WebSocket (`/api/stt`) as 16 kHz mono signed 16-bit PCM frames to `perch-stt`, which delegates transcription to an external worker subprocess.

Perch runs completely fine without STT—if no model or worker is configured, the rest of the dashboard is unaffected.

## Worker Protocol (`PERCH_STT_CMD`)

By default, `perch-web` launches `<perch> stt-worker`, which execs a sibling `perch-stt-worker` executable (or `PERCH_STT_WORKER`). Override the command with `PERCH_STT_CMD` to plug in **any** transcription engine (whisper.cpp, faster-whisper, Parakeet, tinygrad, etc.) that speaks the newline-delimited JSON + raw PCM stdio protocol:

1. **Startup:** Worker writes a readiness line to stdout once loaded:
   ```json
   {"ready":true,"loadMs":1240,"device":"CL"}
   ```
   (or `{"fatal":"reason"}` on startup failure).
2. **Request:** `perch-web` writes a JSON header line to stdin:
   ```json
   {"id":1,"rate":16000,"bytes":96000}
   ```
   followed immediately by `bytes` raw little-endian `s16le` mono PCM bytes at `rate` Hz.
3. **Response:** Worker writes one JSON line to stdout:
   ```json
   {"id":1,"text":"transcribed text","ms":180}
   ```
   (or `{"id":1,"error":"reason"}`).

## Included Reference Worker (`stt-worker/`)

`stt-worker/` is a reference GPU worker built on [tinygrad](https://github.com/tinygrad/tinygrad) for an FP16 safetensors conversion of NVIDIA Parakeet TDT 0.6B v3 (default bundle name `fluid-speech-pro-fp16` / Fluid Speech Pro 1.0) with:
- Automatic energy-valley chunking (`<= 58 s` per chunk) for arbitrary-length recordings.
- 128-entry BLAKE2b LRU chunk cache so long streaming takes only transcribe the newest tail chunk.
- Configurable GPU backend via tinygrad's standard `DEV` variable (`CL`, `CUDA`, `NV`, `AMD`, `HIP`, `METAL`). CPU fallback is refused by default unless `PERCH_STT_ALLOW_CPU=1` is explicitly set.

### Setup

The reference worker expects a local model directory containing:
- `encoder_fp16.safetensors`
- `decoder_joint_fp32.safetensors`
- `vocab.txt`
- (optional) `SHA256SUMS`

> **Note:** `scripts/prepare-stt.sh` verifies local weight files and warms the tinygrad GPU kernel cache; it does **not** download or convert model weights. If you prefer an off-the-shelf recognizer, wrap any local STT CLI with `PERCH_STT_CMD` using the 3-message protocol above.

1. Place your converted Parakeet TDT 0.6B v3 FP16 bundle in `$HOME/.perch/models/fluid-speech-pro-fp16` (or another directory passed to `--stt-model` / `PERCH_STT_MODEL`), then verify weights and warm the GPU kernel cache:
   ```bash
   ./scripts/prepare-stt.sh "$HOME/.perch/models/fluid-speech-pro-fp16"
   ```
2. Configure environment variables for `perch-web` as needed:
   - `PERCH_STT_MODEL`: path to model directory (default `$PERCH_HOME/models/fluid-speech-pro-fp16`).
   - `PERCH_STT_CMD`: override worker launch command (e.g. a Python virtualenv running `stt-worker/worker.py` or an alternative STT binary).
   - `PERCH_STT_WORKER`: override the executable launched by `perch stt-worker`.
   - `DEV`: tinygrad backend (`CL`, `CUDA`, `AMD`, `METAL`, etc.).
   - `PERCH_STT_DEVICE_FILTER`: optional substring filter to pick a specific GPU on multi-GPU hosts.
   - `PERCH_STT_ALLOW_CPU=1`: opt in to slow CPU inference when no GPU is present.
   - `PERCH_STT_CORPUS_DIR`: override directory used when local dictation corpus saving is opted in.

## Optional Local Dictation Corpus (Off by Default)

By default, Perch **does not save dictation audio or transcripts to disk**.

If you want to collect a private local corpus for personal accuracy evaluation or fine-tuning, opt in by editing `~/.perch/settings.json` directly:

```json
{
  "stt": {
    "keepAudio": true
  }
}
```

- The setting is checked live without restarting `perch-web` (and cannot be enabled from the web Settings UI; malformed JSON fails closed).
- When enabled, private WAV files (`0600`) and `index.jsonl` (`0600`) are written inside a `0700` directory at `~/data/voice/perch-dictation` (for the default `~/.perch`), `$PERCH_HOME/perch-dictation` (for a custom `PERCH_HOME`), or `$PERCH_STT_CORPUS_DIR` if set.
- **No automatic retention limit** is applied while enabled. Inspect, export, or prune takes with `perch corpus list|play|export|manifest`, or set `keepAudio` back to `false` and delete the directory.

## Custom Vocabulary / Jargon Rules

`crates/perch-stt/data/jargon.json` contains generic software-engineering phrase normalizations (e.g. `perch`, `tmux`, `systemd`, `GitHub`).

To add your own domain terms, project names, or acronyms without modifying the repository, place a JSON file at `~/.perch/stt-jargon.json` using the two-tier regex schema:

```json
{
  "tier1": [
    { "pattern": "\\bkube ernetes\\b", "replacement": "Kubernetes" }
  ],
  "tier2": [
    {
      "pattern": "\\bkube\\b",
      "replacement": "Kubernetes",
      "context": ["cluster", "pod", "deploy", "helm"]
    }
  ]
}
```

- `tier1` rules apply unconditionally on word boundaries.
- `tier2` rules apply only when at least one `context` keyword appears in the utterance.

User rules are appended to the built-in lexicon at startup.
