import { describe, expect, it } from "vitest";
import { avcConfig, codecString, nalUnits, parseFrame, toAvc } from "./video";

// A keyframe as the encoders send it: an access unit delimiter, the
// parameter sets, then the picture, with 4- and 3-byte start codes.
const sps = [0x67, 0x42, 0xc0, 0x1f, 0xaa];
const pps = [0x68, 0xce, 0x3c];
const idr = [0x65, 0x88, 0x84, 0x00, 0x21];
const access = new Uint8Array([0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, ...sps, 0, 0, 1, ...pps, 0, 0, 0, 1, ...idr]);

describe("video frames", () => {
  it("are split into NAL units", () => {
    const units = nalUnits(access).map((u) => Array.from(u));
    expect(units).toEqual([[0x09, 0xf0], sps, pps, idr]);
  });

  it("name their codec and describe it", () => {
    expect(codecString(new Uint8Array(sps))).toBe("avc1.42C01F");
    const d = Array.from(avcConfig(new Uint8Array(sps), new Uint8Array(pps)));
    expect(d).toEqual([1, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0, 5, ...sps, 1, 0, 3, ...pps]);
  });

  it("go to the decoder with lengths, without parameter sets", () => {
    expect(Array.from(toAvc(nalUnits(access)))).toEqual([0, 0, 0, 5, ...idr]);
  });

  it("come from the app with their flags and time", () => {
    const m = new Uint8Array([3, 0x40, 0x42, 0x0f, 0, 0, 0, 0, 0, 0xaa]);
    const f = parseFrame(m.buffer);
    expect(f?.own).toBe(true);
    expect(f?.keyframe).toBe(true);
    expect(f?.micros).toBe(1_000_000);
    expect(Array.from(f?.data ?? [])).toEqual([0xaa]);
  });
});
