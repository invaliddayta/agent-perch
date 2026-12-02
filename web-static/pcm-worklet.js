// Strictly necessary Web Audio API AudioWorkletGlobalScope shim.
// Browsers require a JS AudioWorkletProcessor class registration on the audio thread
// to capture mono float32 frames and transfer s16le PCM chunks to the Rust WASM UI.
class PcmCapture extends AudioWorkletProcessor {
  constructor(opts) {
    super();
    const rate = (opts && opts.processorOptions && opts.processorOptions.sampleRate) || sampleRate || 16000;
    this.chunk = Math.max(128, Math.round(rate / 10));
    this.buf = new Int16Array(this.chunk);
    this.n = 0;
    this.stopped = false;
    this.port.onmessage = (e) => {
      if (e.data === "stop" && !this.stopped) {
        this.stopped = true;
        if (this.n > 0) {
          const out = this.buf.slice(0, this.n);
          this.port.postMessage(out.buffer, [out.buffer]);
          this.n = 0;
        }
        this.port.postMessage(null);
      }
    };
  }
  process(inputs) {
    if (this.stopped) return false;
    const ch = inputs[0] && inputs[0][0];
    if (!ch) return true;
    for (let i = 0; i < ch.length; i++) {
      const s = Math.max(-1, Math.min(1, ch[i]));
      this.buf[this.n++] = s < 0 ? s * 32768 : s * 32767;
      if (this.n === this.chunk) {
        const out = this.buf;
        this.buf = new Int16Array(this.chunk);
        this.n = 0;
        this.port.postMessage(out.buffer, [out.buffer]);
      }
    }
    return true;
  }
}
registerProcessor("pcm", PcmCapture);
