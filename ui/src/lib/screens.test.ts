import { describe, expect, it } from "vitest";
import { nextTo, reconnect, snap, snapGroup } from "./screens";

const me = { x: 0, y: 0, width: 2560, height: 1440 };

describe("snap", () => {
  it("lands flush against the nearest side", () => {
    expect(snap(2600, 300, 1512, 982, [me])).toEqual({ x: 2560, y: 300 });
    expect(snap(-1600, 100, 1512, 982, [me])).toEqual({ x: -1512, y: 100 });
    expect(snap(500, -1100, 1512, 982, [me])).toEqual({ x: 500, y: -982 });
  });
  it("keeps some of the side shared", () => {
    // Dropped far below the screen's bottom-right corner: under it, slid
    // left so 100 of its top still meets the bottom side (nearer than
    // beside it, slid up).
    expect(snap(2600, 5000, 1512, 982, [me])).toEqual({ x: 2460, y: 1440 });
    // Dropped far right of that corner: beside it, slid up instead.
    expect(snap(5000, 1500, 1512, 982, [me])).toEqual({ x: 2560, y: 1340 });
  });
  it("aligns with edges and middles when close", () => {
    expect(snap(2580, 20, 1512, 982, [me], 40)).toEqual({ x: 2560, y: 0 });
    expect(snap(2580, 1440 - 982 - 30, 1512, 982, [me], 40)).toEqual({ x: 2560, y: 1440 - 982 });
  });
  it("never overlaps another screen", () => {
    const laptop = { x: 2560, y: 0, width: 1512, height: 982 };
    const r = snap(2600, 100, 1920, 1080, [me, laptop])!;
    const overlaps = (a: typeof laptop, b: typeof laptop) =>
      a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y;
    for (const o of [me, laptop]) expect(overlaps({ ...r, width: 1920, height: 1080 }, o)).toBe(false);
  });
});

describe("snapGroup", () => {
  it("lands a two-monitor computer by whichever monitor is nearest", () => {
    // A 1920×1080 display and a taller 1440×2560 one to its right.
    const two = [{ x: 0, y: 0, width: 1920, height: 1080 }, { x: 1920, y: 0, width: 1440, height: 2560 }];
    // Dropped just left of this screen: its tall right monitor lands flush
    // against this screen's left edge.
    expect(snapGroup(-3400, 100, two, [me])).toEqual({ x: -3360, y: 100 });
    // Dropped below: its wide monitor's top meets this screen's bottom.
    expect(snapGroup(200, 1500, two, [me])).toEqual({ x: 200, y: 1440 });
  });
});

describe("nextTo", () => {
  it("goes right of the rightmost display", () => {
    const one = [{ x: 0, y: 0, width: 1920, height: 1080 }];
    expect(nextTo(one, [me])).toEqual({ x: 2560, y: 0 });
    expect(nextTo(one, [me, { x: 2560, y: 0, width: 1512, height: 982 }])).toEqual({ x: 4072, y: 0 });
  });
});

describe("reconnect", () => {
  const d = (width: number, height: number) => [{ x: 0, y: 0, width, height }];
  it("pulls in a computer left stranded", () => {
    // atlas was against bravo; bravo moved to the left side.
    const bravo = { device: "bravo", x: -1512, y: 0, displays: d(1512, 982) };
    const atlas = { device: "atlas", x: 4072, y: 0, displays: d(1920, 1080) };
    const moved = reconnect([me], [bravo, atlas]);
    expect(moved.map((m) => m.device)).toEqual(["atlas"]);
    expect(moved[0].x).toBe(2560);
  });
  it("leaves a linked chain alone", () => {
    const bravo = { device: "bravo", x: 2560, y: 0, displays: d(1512, 982) };
    const atlas = { device: "atlas", x: 4072, y: 0, displays: d(1920, 1080) };
    expect(reconnect([me], [bravo, atlas])).toEqual([]);
  });
});
