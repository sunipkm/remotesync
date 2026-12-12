import { describe, expect, it } from "vitest";
import { arrange, defaultView, kindOf, type Row } from "./arrange";
import { splitLinks } from "./links";
import { bytes, duration } from "./format";

const row = (name: string, isDir: boolean, size: number, mtime: number): Row => ({
  full: name, entry: { name, isDir, size, mtime, hidden: false },
});
const names = (g: { rows: Row[] }) => g.rows.map((r) => r.entry.name);

describe("arrange", () => {
  const rows = [row("b.png", false, 300, 30), row("Zeta", true, 0, 10), row("a.pdf", false, 100, 20), row("c.mp4", false, 200, 40)];
  it("sorts by name with folders first", () => {
    expect(names(arrange(rows, defaultView)[0])).toEqual(["Zeta", "a.pdf", "b.png", "c.mp4"]);
  });
  it("sorts by size descending, folders still first", () => {
    expect(names(arrange(rows, { ...defaultView, sort: "size", ascending: false })[0]))
      .toEqual(["Zeta", "b.png", "c.mp4", "a.pdf"]);
  });
  it("groups by kind in kind order", () => {
    expect(arrange(rows, { ...defaultView, group: "kind" }).map((g) => g.heading))
      .toEqual(["Folders", "Images", "Videos", "Documents"]);
  });
  it("groups by date newest first", () => {
    const now = new Date(2026, 11, 5, 12).getTime();
    const s = now / 1000;
    const g = arrange([row("old", false, 1, s - 400 * 86400), row("new", false, 1, s - 60)], { ...defaultView, group: "modified" }, now);
    expect(g.map((x) => x.heading)).toEqual(["Today", "Older"]);
  });
  it("detects kinds", () => {
    expect(kindOf("Trip.JPG", false)).toBe("image");
    expect(kindOf(".bashrc", false)).toBe("other");
    expect(kindOf("a.tar.gz", false)).toBe("archive");
    expect(kindOf("src", true)).toBe("folder");
  });
});

describe("splitLinks", () => {
  it("finds links and trims punctuation", () => {
    expect(splitLinks("see https://example.com/a?b=1, and http://x.io.")).toEqual([
      { link: false, text: "see " }, { link: true, text: "https://example.com/a?b=1" },
      { link: false, text: ", and " }, { link: true, text: "http://x.io" }, { link: false, text: "." },
    ]);
    expect(splitLinks("no links")).toEqual([{ link: false, text: "no links" }]);
    expect(splitLinks("https://")).toEqual([{ link: false, text: "https://" }]);
  });
});

describe("format", () => {
  it("formats", () => {
    expect(bytes(512)).toBe("512 B");
    expect(bytes(1536)).toBe("1.5 KiB");
    expect(bytes(3 * 1024 ** 3)).toBe("3.0 GiB");
    expect(duration(4.2)).toBe("4.2s");
    expect(duration(187)).toBe("3:07");
  });
});
