// The processors that run on the audio rendering thread.
//
// Loaded as a Blob URL rather than a file, so the crate ships a string and an
// app has no asset to serve. Deliberately small and dependency-free: everything
// in here runs on a real-time thread with a 2.67 ms deadline, and the rule is
// that `process` never allocates.
//
// The render quantum is fixed at 128 frames by the spec, on every browser,
// forever. Blocks larger than that are this file's business, not the graph's.

class CaptureProcessor extends AudioWorkletProcessor {
  constructor(options) {
    super();
    const o = (options && options.processorOptions) || {};
    this.channels = Math.max(1, (o.channels | 0) || 1);
    this.blockFrames = Math.max(128, (o.blockFrames | 0) || 256);
    // One buffer for the life of the stream. See `process`.
    this.buf = new Float32Array(this.blockFrames * this.channels);
    this.filled = 0;
  }

  process(inputs) {
    const input = inputs[0];
    // No input connected yet, or the track ended. Staying alive rather than
    // returning false: a capture node that retires cannot be restarted, and a
    // track can go silent for a moment without going away.
    if (!input || input.length === 0 || !input[0]) return true;

    const frames = input[0].length;
    for (let i = 0; i < frames; i++) {
      const base = this.filled * this.channels;
      if (this.channels === 1 && input.length > 1) {
        // Both sides, not the left one: a game has things on the right.
        let sum = 0;
        for (let c = 0; c < input.length; c++) sum += input[c][i];
        this.buf[base] = sum / input.length;
      } else {
        for (let c = 0; c < this.channels; c++) {
          const ch = input[c] || input[0];
          this.buf[base + c] = ch[i];
        }
      }
      if (++this.filled === this.blockFrames) {
        // A structured clone, NOT a transfer. Transferring would detach the
        // buffer and force a fresh allocation every block — on the audio
        // thread, where an allocation is how you get a dropout that only
        // happens under GC pressure. Copying costs a memcpy of a few hundred
        // floats and lets one buffer last the whole call.
        this.port.postMessage(this.buf);
        this.filled = 0;
      }
    }
    return true;
  }
}

// For an elastic queue, in frames: the fades around running dry, how long the
// queue is watched before some of it is given back, what always stays over the
// least it was seen at (more each time it ran dry all the same, and slowly less
// again), and how long nothing is given back after running dry. One quiet block
// in so many is left out: a pause a tenth shorter is not heard, one that is gone
// is.
const FADE = 96;
const STRETCH = 48000 * 12;
const MARGIN = 48 * 60;
const MARGIN_MOST = 48 * 240;
const MARGIN_MORE = 48 * 50;
const MARGIN_LESS = 48 * 5;
const ONE_IN = 10;
const KEEP_AFTER_DRY = 48000 * 20;
const QUIET = 0.002;

class OutputProcessor extends AudioWorkletProcessor {
  constructor(options) {
    super();
    const o = (options && options.processorOptions) || {};
    this.channels = Math.max(1, (o.channels | 0) || 1);
    // Frames to accumulate before the first sample is played. The cushion only
    // has to cover jitter in the PRODUCER now — the render callback itself
    // cannot be late any more, because it is on this thread.
    this.primeFrames = Math.max(0, o.primeFrames | 0);
    this.queue = [];
    this.head = 0; // sample offset into queue[0]
    this.queued = 0; // frames available
    this.primed = false;
    this.underruns = 0;
    this.sinceReport = 0;
    // An elastic queue is given everything as soon as it is there, and keeps
    // no more of it than running dry has shown to be needed: what was never
    // touched in a while is given back, in the pauses.
    this.elastic = !!o.elastic;
    this.last = new Float32Array(this.channels);
    this.rise = 0; // samples left of the fade in after running dry
    this.lowest = Infinity; // the least that was queued in this stretch
    this.stretch = 0;
    this.spare = 0; // frames that may be left out
    this.margin = MARGIN;
    this.quiet = 0; // quiet blocks since one was left out
    this.hold = 0; // frames during which nothing is, after running dry
    this.port.onmessage = (e) => {
      const pcm = e.data;
      if (!pcm || pcm.length === undefined) return;
      this.queue.push(pcm);
      this.queued += pcm.length / this.channels;
    };
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    if (!out || out.length === 0) return true;
    const frames = out[0].length;

    if (!this.primed && this.queued >= this.primeFrames) {
      this.primed = true;
      if (this.elastic) this.rise = FADE;
    }
    if (this.elastic && this.primed) this.giveBack(frames);

    for (let i = 0; i < frames; i++) {
      if (!this.primed || this.queue.length === 0) {
        // Running dry after playing is an underrun; drop back to filling so the
        // cushion is rebuilt rather than stuttering sample by sample.
        if (this.primed) {
          this.underruns++;
          this.primed = false;
          this.hold = KEEP_AFTER_DRY;
          this.margin = Math.min(MARGIN_MOST, this.margin + MARGIN_MORE);
          this.spare = 0;
          this.lowest = Infinity;
          this.stretch = 0;
        }
        for (let c = 0; c < out.length; c++) {
          // Not to nothing from one sample to the next, which is a click.
          const at = c % this.channels;
          if (c < this.channels) this.last[at] = this.elastic ? this.last[at] * 0.98 : 0;
          out[c][i] = this.last[at];
        }
        continue;
      }
      const chunk = this.queue[0];
      for (let c = 0; c < out.length; c++) {
        let v = chunk[this.head + (c % this.channels)];
        if (this.rise > 0) v *= 1 - this.rise / FADE;
        out[c][i] = v;
        if (c < this.channels) this.last[c] = v;
      }
      if (this.rise > 0) this.rise--;
      this.head += this.channels;
      this.queued--;
      if (this.head >= chunk.length) {
        this.queue.shift();
        this.head = 0;
      }
    }

    // Telemetry, ~50 ms apart. The main thread cannot see this queue and an
    // underrun is otherwise indistinguishable from a quiet room — the same
    // reason the transport counts what it could not send.
    this.sinceReport += frames;
    if (this.sinceReport >= 2400) {
      this.sinceReport = 0;
      this.port.postMessage({ queued: this.queued, underruns: this.underruns });
    }
    return true;
  }

  // Leave out this block's worth of the queue if it is not needed and quiet.
  giveBack(frames) {
    if (this.hold > 0) {
      this.hold -= frames;
      return;
    }
    if (this.queued < this.lowest) this.lowest = this.queued;
    this.stretch += frames;
    if (this.stretch >= STRETCH) {
      this.spare = Math.max(0, this.lowest - this.margin);
      this.margin = Math.max(MARGIN, this.margin - MARGIN_LESS);
      this.lowest = Infinity;
      this.stretch = 0;
    }
    const chunk = this.queue[0];
    const n = frames * this.channels;
    if (this.spare < frames || !chunk || chunk.length - this.head <= n) return;
    for (let i = this.head; i < this.head + n; i++) if (Math.abs(chunk[i]) > QUIET) return;
    if (++this.quiet < ONE_IN) return;
    this.quiet = 0;
    this.head += n;
    this.queued -= frames;
    this.spare -= frames;
  }
}

registerProcessor('audio-io-capture', CaptureProcessor);
registerProcessor('audio-io-output', OutputProcessor);
