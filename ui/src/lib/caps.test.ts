import { describe, expect, it } from "vitest";
import type { Caps } from "../types";
import { count, granted, intersectNames, isEmpty, namesText, normalize, parseNames } from "./caps";

describe("names", () => {
  it("read and show", () => {
    expect(parseNames("")).toEqual({ names: "none" });
    expect(parseNames("Any")).toEqual({ names: "any" });
    expect(parseNames("gps/, temp/")).toEqual({ names: { only: ["gps/", "temp/"] } });
    expect("error" in parseNames("x".repeat(65))).toBe(true);
    expect(namesText({ only: ["gps/", "temp/"] })).toBe("gps/, temp/");
  });
  it("intersect as the Rust side does", () => {
    expect(intersectNames({ only: ["gps/"] }, { only: ["gps/fix", "temp/"] }, true)).toEqual({ only: ["gps/fix"] });
    expect(intersectNames("any", { only: ["a"] }, true)).toEqual({ only: ["a"] });
    expect(intersectNames({ only: ["nasd"] }, { only: ["nasd-link"] }, false)).toBe("none");
  });
});

describe("new capabilities", () => {
  it("count, and are granted within the device's", () => {
    expect(isEmpty({ manage: true })).toBe(false);
    expect(count({ stream_in: true, topics: "any" })).toBe("2");
    const g = granted({ stream_in: true, topics: { only: ["gps/"] } }, "1", "1")!;
    expect(g.stream_in).toBe(true);
    expect(g.topics).toEqual({ only: ["gps/"] });
    expect(g.commands).toBe("none");
  });
});

describe("fields of a later version", () => {
  it("are kept when saving", () => {
    const later = {
      receive: true,
      radio: { band: "L1" },
      accept: { selection: [{ who: { person: 2 }, gets: { receive: true, radio: true }, note: "x" }] },
    } as unknown as Caps;
    expect(normalize(later)).toEqual(later);
  });
});
