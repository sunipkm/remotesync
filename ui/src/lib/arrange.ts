import type { DirEntry } from "../types";

export type SortKey = "name" | "kind" | "size" | "modified";
export type GroupBy = "none" | "kind" | "modified" | "size" | "name";

export interface ViewOpts {
  showHidden: boolean;
  sort: SortKey;
  ascending: boolean;
  group: GroupBy;
}

export const defaultView: ViewOpts = { showHidden: false, sort: "name", ascending: true, group: "none" };

export interface Row {
  /** Full remote path (selection key). */
  full: string;
  entry: DirEntry;
  /** Search results: folder it's in, relative to the browsed folder. */
  location?: string;
}

export type Kind = "folder" | "image" | "video" | "audio" | "document" | "archive" | "code" | "other";
const KIND_ORDER: Kind[] = ["folder", "image", "video", "audio", "document", "archive", "code", "other"];
const KIND_LABEL: Record<Kind, string> = {
  folder: "Folder", image: "Image", video: "Video", audio: "Audio",
  document: "Document", archive: "Archive", code: "Code", other: "File",
};
const KIND_GROUP: Record<Kind, string> = {
  folder: "Folders", image: "Images", video: "Videos", audio: "Audio",
  document: "Documents", archive: "Archives", code: "Code", other: "Other",
};
const EXT: Record<string, Kind> = {};
const add = (k: Kind, exts: string) => exts.split(" ").forEach((e) => (EXT[e] = k));
add("image", "png jpg jpeg gif webp bmp heic heif tif tiff svg raw cr2 nef dng psd ico");
add("video", "mp4 mov m4v mkv webm avi wmv flv mpg mpeg");
add("audio", "mp3 m4a aac wav flac ogg opus aiff aif wma");
add("document", "pdf doc docx xls xlsx ppt pptx odt ods odp txt md rtf csv pages numbers key epub tex");
add("archive", "zip tar gz tgz bz2 xz 7z rar zst dmg iso pkg deb rpm msi");
add("code", "rs c h cpp hpp cc py js ts tsx jsx go java kt swift rb php sh zsh ps1 toml yaml yml json xml html css sql lua cs");

export function kindOf(name: string, isDir: boolean): Kind {
  if (isDir) return "folder";
  const dot = name.lastIndexOf(".");
  if (dot <= 0) return "other";
  return EXT[name.slice(dot + 1).toLowerCase()] ?? "other";
}
export const kindLabel = (k: Kind) => KIND_LABEL[k];

const cmpName = (a: Row, b: Row) =>
  a.entry.name.toLowerCase().localeCompare(b.entry.name.toLowerCase());

/** Sorts, then splits into headed groups (one unnamed group when not
 *  grouping). Folders stay first except when sorting by kind. */
export function arrange(rows: Row[], o: ViewOpts, nowMs = Date.now()): { heading: string; rows: Row[] }[] {
  const sorted = [...rows].sort((a, b) => {
    let p: number;
    switch (o.sort) {
      case "kind":
        p = KIND_ORDER.indexOf(kindOf(a.entry.name, a.entry.isDir)) -
          KIND_ORDER.indexOf(kindOf(b.entry.name, b.entry.isDir)) || cmpName(a, b);
        break;
      case "size": p = a.entry.size - b.entry.size || cmpName(a, b); break;
      case "modified": p = a.entry.mtime - b.entry.mtime || cmpName(a, b); break;
      default: p = cmpName(a, b);
    }
    if (!o.ascending) p = -p;
    if (o.sort === "kind") return p;
    return Number(b.entry.isDir) - Number(a.entry.isDir) || p;
  });
  if (o.group === "none") return [{ heading: "", rows: sorted }];

  const now = nowMs / 1000;
  const startOfToday = new Date(new Date(nowMs).toDateString()).getTime() / 1000;
  const DAY = 86400;
  const MB = 1024 * 1024;
  const key = (r: Row): [number, string] => {
    const e = r.entry;
    switch (o.group) {
      case "kind": {
        const k = kindOf(e.name, e.isDir);
        return [KIND_ORDER.indexOf(k), KIND_GROUP[k]];
      }
      case "modified":
        if (e.mtime <= 0) return [6, "Unknown"];
        if (e.mtime >= startOfToday) return [0, "Today"];
        if (e.mtime >= startOfToday - DAY) return [1, "Yesterday"];
        if (now - e.mtime < 7 * DAY) return [2, "Previous 7 Days"];
        if (now - e.mtime < 30 * DAY) return [3, "Previous 30 Days"];
        if (now - e.mtime < 365 * DAY) return [4, "This Year"];
        return [5, "Older"];
      case "size":
        if (e.isDir) return [0, "Folders"];
        if (e.size === 0) return [1, "Empty"];
        if (e.size < MB) return [2, "Under 1 MiB"];
        if (e.size < 100 * MB) return [3, "1–100 MiB"];
        if (e.size < 1024 * MB) return [4, "100 MiB – 1 GiB"];
        return [5, "Over 1 GiB"];
      default: {
        const c = e.name[0] ?? "#";
        if (/\p{L}/u.test(c)) return [c.toUpperCase().codePointAt(0)! + 2, c.toUpperCase()];
        if (/[0-9]/.test(c)) return [0, "0–9"];
        return [1, "#"];
      }
    }
  };
  const groups = new Map<string, { rank: number; rows: Row[] }>();
  for (const r of sorted) {
    const [rank, heading] = key(r);
    const g = groups.get(heading) ?? { rank, rows: [] };
    g.rows.push(r);
    groups.set(heading, g);
  }
  // Date groups read newest-first; size groups smallest-first. Either
  // flips when sorting by that same column in the other direction.
  const flip =
    (o.group === "modified" && o.sort === "modified" && o.ascending) ||
    (o.group === "size" && o.sort === "size" && !o.ascending);
  return [...groups.entries()]
    .sort((a, b) => (flip ? b[1].rank - a[1].rank : a[1].rank - b[1].rank))
    .map(([heading, g]) => ({ heading, rows: g.rows }));
}
