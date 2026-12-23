// A call's video in the call window: H.264 frames (Annex B access units,
// the parameter sets before each keyframe), decoded by the web view's
// WebCodecs and drawn on a canvas. The frames are handed to the decoder in
// the AVC format (each NAL unit after its length, the parameter sets in the
// decoder's description), which every web view's decoder takes.

/** The NAL units of an Annex B access unit, without their start codes. */
export function nalUnits(data: Uint8Array): Uint8Array[] {
  const units: Uint8Array[] = [];
  let start = -1;
  let i = 0;
  while (i + 2 < data.length) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1) {
      if (start >= 0) units.push(trimZeros(data.subarray(start, i)));
      i += 3;
      start = i;
    } else {
      i += 1;
    }
  }
  if (start >= 0 && start < data.length) units.push(data.subarray(start));
  return units.filter((u) => u.length > 0);
}

/** A NAL unit without the zero byte of the next one's 4-byte start code. */
function trimZeros(unit: Uint8Array): Uint8Array {
  let end = unit.length;
  while (end > 0 && unit[end - 1] === 0) end -= 1;
  return unit.subarray(0, end);
}

const nalType = (unit: Uint8Array) => (unit[0] ?? 0) & 0x1f;
const SPS = 7;
const PPS = 8;
const AUD = 9;

/** The codec string of a sequence parameter set (`avc1.PPCCLL`). */
export function codecString(sps: Uint8Array): string {
  const hex = (b: number | undefined) => (b ?? 0).toString(16).padStart(2, "0").toUpperCase();
  return `avc1.${hex(sps[1])}${hex(sps[2])}${hex(sps[3])}`;
}

/** The decoder's description (an AVCDecoderConfigurationRecord). */
export function avcConfig(sps: Uint8Array, pps: Uint8Array): Uint8Array {
  const out = new Uint8Array(11 + sps.length + pps.length);
  out.set([1, sps[1] ?? 0, sps[2] ?? 0, sps[3] ?? 0, 0xff, 0xe1, sps.length >> 8, sps.length & 0xff]);
  out.set(sps, 8);
  let at = 8 + sps.length;
  out.set([1, pps.length >> 8, pps.length & 0xff], at);
  out.set(pps, at + 3);
  at += 3 + pps.length;
  return out.subarray(0, at);
}

/** The picture's NAL units, each after its 4-byte length. */
export function toAvc(units: Uint8Array[]): Uint8Array {
  const kept = units.filter((u) => ![SPS, PPS, AUD].includes(nalType(u)));
  const out = new Uint8Array(kept.reduce((n, u) => n + 4 + u.length, 0));
  let at = 0;
  for (const u of kept) {
    out.set([(u.length >>> 24) & 0xff, (u.length >>> 16) & 0xff, (u.length >>> 8) & 0xff, u.length & 0xff], at);
    out.set(u, at + 4);
    at += 4 + u.length;
  }
  return out;
}

/** Frames waiting in the decoder before the next ones are dropped. */
const BEHIND = 4;

/** Plays one side's frames on a canvas. */
export class VideoPlayer {
  private decoder: VideoDecoder | null = null;
  private description = "";
  private waiting = true;
  private asked = 0;

  constructor(
    private canvas: HTMLCanvasElement,
    /** Asks the sender for a keyframe (after a loss or a decoder error). */
    private askKeyframe: () => void,
    /** Whether a picture was drawn since the last keyframe wait. */
    private onPicture: () => void = () => {},
  ) {}

  /** Whether this web view decodes video. */
  static supported(): boolean {
    return typeof VideoDecoder !== "undefined";
  }

  push(keyframe: boolean, micros: number, data: Uint8Array) {
    const units = nalUnits(data);
    if (keyframe) {
      const sps = units.find((u) => nalType(u) === SPS);
      const pps = units.find((u) => nalType(u) === PPS);
      if (sps && pps) this.configure(sps, pps);
    }
    if (!this.decoder || this.decoder.state !== "configured") return this.ask();
    if (this.waiting && !keyframe) return this.ask();
    if (!keyframe && this.decoder.decodeQueueSize > BEHIND) {
      // Behind: the frames until the next keyframe would not decode.
      this.waiting = true;
      return this.ask();
    }
    this.waiting = false;
    try {
      this.decoder.decode(new EncodedVideoChunk({ type: keyframe ? "key" : "delta", timestamp: micros, data: toAvc(units) }));
    } catch {
      this.restart();
    }
  }

  private configure(sps: Uint8Array, pps: Uint8Array) {
    const description = avcConfig(sps, pps);
    const key = Array.from(description).join(",");
    if (this.decoder && this.decoder.state === "configured" && key === this.description) return;
    this.description = key;
    if (!this.decoder || this.decoder.state === "closed") {
      this.decoder = new VideoDecoder({
        output: (frame) => this.draw(frame),
        error: () => this.restart(),
      });
    }
    this.decoder.configure({ codec: codecString(sps), description, optimizeForLatency: true });
    this.waiting = true;
  }

  private draw(frame: VideoFrame) {
    const { displayWidth: w, displayHeight: h } = frame;
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
    }
    this.canvas.getContext("2d")?.drawImage(frame, 0, 0, w, h);
    frame.close();
    this.onPicture();
  }

  /** A failed decoder: a new one from the next keyframe. */
  private restart() {
    try { this.decoder?.close(); } catch { /* closed already */ }
    this.decoder = null;
    this.description = "";
    this.waiting = true;
    this.ask();
  }

  /** A keyframe, asked at most once a second. */
  private ask() {
    const now = Date.now();
    if (now - this.asked < 1000) return;
    this.asked = now;
    this.askKeyframe();
  }

  /** The picture is gone (the camera turned off): cleared. */
  clear() {
    this.canvas.getContext("2d")?.clearRect(0, 0, this.canvas.width, this.canvas.height);
    this.waiting = true;
  }

  close() {
    try { this.decoder?.close(); } catch { /* closed already */ }
    this.decoder = null;
  }
}

/** A frame message from the app: flags (1: own, 2: keyframe), the capture
 *  time in microseconds (8 bytes, little-endian), then the frame. */
export function parseFrame(message: ArrayBuffer): { own: boolean; keyframe: boolean; micros: number; data: Uint8Array } | null {
  if (message.byteLength < 9) return null;
  const view = new DataView(message);
  const flags = view.getUint8(0);
  const micros = Number(view.getBigUint64(1, true));
  return { own: (flags & 1) !== 0, keyframe: (flags & 2) !== 0, micros, data: new Uint8Array(message, 9) };
}
