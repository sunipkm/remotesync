import { useCallback, useEffect, useMemo, useRef, useState, type CSSProperties, type PointerEvent as ReactPointerEvent } from "react";
import {
  ArrowUpIcon, ArrowsClockwiseIcon, CaretRightIcon, FileArchiveIcon, FileCodeIcon, FileIcon, FileTextIcon,
  FilmStripIcon, FolderSimpleIcon, HardDrivesIcon, ImageIcon, MagnifyingGlassIcon, MusicNotesIcon, XIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import type { DirEntry, SearchResult } from "../types";
import { arrange, kindLabel, kindOf, type GroupBy, type Kind, type Row, type SortKey, type ViewOpts } from "../lib/arrange";
import { bytes, modified, plural } from "../lib/format";
import { useStored } from "../lib/prefs";

const KIND_ICON: Record<Kind, typeof FileIcon> = {
  folder: FolderSimpleIcon, image: ImageIcon, video: FilmStripIcon, audio: MusicNotesIcon,
  document: FileTextIcon, archive: FileArchiveIcon, code: FileCodeIcon, other: FileIcon,
};

export interface RemoteBrowserProps {
  peer: string;
  peerName: string;
  /** "browse": selectable files and folders; "pick": folders only, for choosing a destination. */
  mode: "browse" | "pick";
  opts: ViewOpts;
  setOpts: (o: ViewOpts) => void;
  selected?: Set<string>;
  setSelected?: (s: Set<string>) => void;
  /** Sizes of selected entries, for the action bar. */
  onRows?: (rows: Row[]) => void;
  onPath?: (path: string) => void;
}

type Load<T> = { state: "loading" } | { state: "error"; error: string } | { state: "ok"; data: T };

/** The columns after the name, in pixels: kind, size, modified. */
type Widths = [number, number, number];
const WIDTHS: Widths = [90, 84, 132];
const MIN_WIDTH = 48;
const MAX_WIDTH = 420;

/** A column's resize handle, on its left edge: dragging it left widens the
 *  column (the name gives the room), right narrows it. */
function ResizeHandle({ widths, index, set }: { widths: Widths; index: number; set: (w: Widths) => void }) {
  const drag = useRef<{ x: number; width: number } | null>(null);
  const down = (e: ReactPointerEvent<HTMLSpanElement>) => {
    e.preventDefault();
    e.stopPropagation();
    e.currentTarget.setPointerCapture(e.pointerId);
    drag.current = { x: e.clientX, width: widths[index] };
  };
  const move = (e: ReactPointerEvent<HTMLSpanElement>) => {
    if (!drag.current) return;
    const width = Math.round(Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, drag.current.width - (e.clientX - drag.current.x))));
    if (width !== widths[index]) {
      const next = [...widths] as Widths;
      next[index] = width;
      set(next);
    }
  };
  const up = () => { drag.current = null; };
  return (
    <span className="col-resize" role="separator" aria-orientation="vertical" title="Drag to resize. Double-click to restore the default width."
      onPointerDown={down} onPointerMove={move} onPointerUp={up} onPointerCancel={up}
      onDoubleClick={() => { const next = [...widths] as Widths; next[index] = WIDTHS[index]; set(next); }}
      onClick={(e) => e.stopPropagation()} />
  );
}

export function RemoteBrowser(p: RemoteBrowserProps) {
  const [widths, setWidths] = useStored<Widths>("ui.browserColumns", WIDTHS);
  /** The table's columns, with the widths set by dragging. */
  const columns = { "--cols": `24px 22px minmax(0, 1fr) ${widths[0]}px ${widths[1]}px ${widths[2]}px`, "--cols-narrow": `24px 22px minmax(0, 1fr) ${widths[0]}px` } as CSSProperties;
  const [path, setPath] = useState("");
  const [listing, setListing] = useState<Load<DirEntry[]>>({ state: "loading" });
  const [filter, setFilter] = useState("");
  const [search, setSearch] = useState<{ query: string; result: Load<SearchResult> } | null>(null);
  const picking = p.mode === "pick";

  const load = useCallback(async (peer: string, path: string) => {
    setListing({ state: "loading" });
    try {
      setListing({ state: "ok", data: await api.listDir(peer, path) });
    } catch (e) {
      setListing({ state: "error", error: String(e) });
    }
  }, []);

  const cd = (next: string) => {
    setPath(next);
    setFilter("");
    setSearch(null);
    p.setSelected?.(new Set());
    p.onPath?.(next);
  };

  useEffect(() => { cd(""); }, [p.peer]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => { load(p.peer, path); }, [p.peer, path, load]);

  const runSearch = async () => {
    const query = filter.trim();
    if (!query) return setSearch(null);
    setSearch({ query, result: { state: "loading" } });
    p.setSelected?.(new Set());
    try {
      const r = await api.search(p.peer, path, query, p.opts.showHidden);
      setSearch({ query, result: { state: "ok", data: r } });
    } catch (e) {
      setSearch({ query, result: { state: "error", error: String(e) } });
    }
  };

  const join = (name: string) => (path ? `${path}/${name}` : name);
  const rows: Load<Row[]> = useMemo(() => {
    const keep = (r: Row) => (p.opts.showHidden || !r.entry.hidden) && (!picking || r.entry.isDir);
    if (search) {
      if (search.result.state !== "ok") return search.result;
      return {
        state: "ok",
        data: search.result.data.hits
          .map((h) => {
            const parent = h.path.includes("/") ? h.path.slice(0, h.path.lastIndexOf("/")) : "";
            const rel = path && parent.startsWith(path) ? parent.slice(path.length).replace(/^\//, "") : parent;
            return { full: h.path, entry: h.entry, location: rel || "." };
          })
          .filter(keep),
      };
    }
    if (listing.state !== "ok") return listing;
    const q = filter.trim().toLowerCase();
    return {
      state: "ok",
      data: listing.data
        .filter((e) => !q || e.name.toLowerCase().includes(q))
        .map((entry) => ({ full: join(entry.name), entry }))
        .filter(keep),
    };
  }, [listing, search, filter, p.opts.showHidden, picking, path]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => { if (rows.state === "ok") p.onRows?.(rows.data); }, [rows]); // eslint-disable-line react-hooks/exhaustive-deps

  const atRoot = path === "" && !search;
  const sortBy = (key: SortKey) =>
    p.setOpts(p.opts.sort === key
      ? { ...p.opts, ascending: !p.opts.ascending }
      : { ...p.opts, sort: key, ascending: key === "name" || key === "kind" });
  const arrow = (key: SortKey) => (p.opts.sort === key ? (p.opts.ascending ? " ▲" : " ▼") : "");
  const crumbs = path ? path.split("/") : [];

  return (
    <div style={{ display: "flex", flexDirection: "column", minHeight: 0, flex: 1 }}>
      <div className="crumbs">
        <button className="btn ghost icon" disabled={!path} title="Up" aria-label="Up one folder" onClick={() => cd(path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : "")}>
          <ArrowUpIcon size={15} />
        </button>
        <button className="btn ghost" onClick={() => cd("")}>{p.peerName}</button>
        {crumbs.map((c, i) => (
          <span key={i} className="hstack" style={{ gap: 2 }}>
            <CaretRightIcon size={11} className="sep" />
            <button className="btn ghost" onClick={() => cd(crumbs.slice(0, i + 1).join("/"))}>{c}</button>
          </span>
        ))}
        <span className="grow" />
        {listing.state === "loading" && <span className="spinner" />}
        <button className="btn ghost icon" title="Refresh" aria-label="Refresh" onClick={() => load(p.peer, path)}><ArrowsClockwiseIcon size={15} /></button>
      </div>

      {!picking && (
        <div className="toolbar">
          <MagnifyingGlassIcon size={15} color="var(--faint)" />
          <input
            value={filter}
            placeholder="Filter this folder"
            title="Press Enter to search subfolders."
            aria-label="Filter"
            style={{ width: 260 }}
            onChange={(e) => { setFilter(e.target.value); if (search) setSearch(null); }}
            onKeyDown={(e) => e.key === "Enter" && runSearch()}
          />
          <button className="btn" disabled={!filter.trim()} onClick={runSearch}>Search Subfolders</button>
          {filter && <button className="btn ghost icon" title="Clear" aria-label="Clear filter" onClick={() => { setFilter(""); setSearch(null); }}><XIcon size={14} /></button>}
          <span className="grow" />
          <span className="dim">Group by</span>
          <select value={p.opts.group} onChange={(e) => p.setOpts({ ...p.opts, group: e.target.value as GroupBy })}>
            <option value="none">None</option>
            <option value="kind">Kind</option>
            <option value="modified">Date Modified</option>
            <option value="size">Size</option>
            <option value="name">Name</option>
          </select>
          <label className="check"><input type="checkbox" checked={p.opts.showHidden} onChange={(e) => p.setOpts({ ...p.opts, showHidden: e.target.checked })} />Hidden Files</label>
        </div>
      )}
      {search && (
        <div className="dim" style={{ margin: "0 0 6px" }}>
          {search.result.state === "loading" && <span className="hstack"><span className="spinner" />Searching for “{search.query}”</span>}
          {search.result.state === "ok" && <>
            {plural(search.result.data.hits.length, "result")} for “{search.query}” in {path || "all shared folders"}
            {search.result.data.truncated && " (showing the first matches)"}
          </>}
        </div>
      )}

      {!picking && (
        <div className="thead" style={columns}>
          <span />
          <span />
          <button className={p.opts.sort === "name" ? "active" : ""} onClick={() => sortBy("name")}>NAME{arrow("name")}</button>
          <span className="col">
            <ResizeHandle widths={widths} index={0} set={setWidths} />
            <button className={p.opts.sort === "kind" ? "active" : ""} onClick={() => sortBy("kind")}>KIND{arrow("kind")}</button>
          </span>
          <span className="col">
            <ResizeHandle widths={widths} index={1} set={setWidths} />
            <button className={p.opts.sort === "size" ? "active" : ""} onClick={() => sortBy("size")}>SIZE{arrow("size")}</button>
          </span>
          <span className="col">
            <ResizeHandle widths={widths} index={2} set={setWidths} />
            <button className={p.opts.sort === "modified" ? "active" : ""} onClick={() => sortBy("modified")}>MODIFIED{arrow("modified")}</button>
          </span>
        </div>
      )}
      <div className="scroll">
        {rows.state === "loading" && <div className="empty hstack"><span className="spinner" />Loading…</div>}
        {rows.state === "error" && <div className="empty danger">{rows.error}</div>}
        {rows.state === "ok" && rows.data.length === 0 && (
          <div className="empty">{search || filter ? "Nothing matches" : atRoot ? `${p.peerName} does not share any folders.` : "This folder is empty"}</div>
        )}
        {rows.state === "ok" &&
          arrange(rows.data, p.opts).map((g) => (
            <div key={g.heading}>
              {g.heading && <div className="section">{g.heading} <span>{g.rows.length}</span></div>}
              {g.rows.map((r) => {
                const kind = kindOf(r.entry.name, r.entry.isDir);
                const Icon = atRoot ? HardDrivesIcon : KIND_ICON[kind];
                const sel = p.selected?.has(r.full) ?? false;
                return (
                  <div key={r.full} className={`trow ${r.location ? "tall" : ""}`} style={picking ? { gridTemplateColumns: "22px minmax(0,1fr)" } : columns}>
                    {!picking && (
                      <input type="checkbox" checked={sel} onChange={() => {
                        const s = new Set(p.selected);
                        if (sel) s.delete(r.full); else s.add(r.full);
                        p.setSelected?.(s);
                      }} />
                    )}
                    <Icon size={16} className={r.entry.isDir ? "dir" : "file"} />
                    <div className="vstack">
                      <span
                        className={`name truncate ${r.entry.isDir ? "dir" : ""} ${r.entry.hidden ? "hidden-entry" : ""}`}
                        title={r.entry.name}
                        onClick={() => r.entry.isDir && cd(r.full)}
                      >
                        {r.entry.name}
                      </span>
                      {r.location && <span className="faint truncate" title={r.location}>{r.location}</span>}
                    </div>
                    {!picking && <>
                      <span className="meta truncate" title={atRoot ? "Shared folder" : kindLabel(kind)}>{atRoot ? "Shared folder" : kindLabel(kind)}</span>
                      <span className="meta truncate" title={r.entry.isDir ? undefined : `${bytes(r.entry.size)} (${r.entry.size.toLocaleString()} bytes)`}>{r.entry.isDir ? "—" : bytes(r.entry.size)}</span>
                      <span className="meta truncate" title={atRoot || r.entry.mtime <= 0 ? undefined : new Date(r.entry.mtime * 1000).toLocaleString()}>{atRoot ? "" : modified(r.entry.mtime)}</span>
                    </>}
                  </div>
                );
              })}
            </div>
          ))}
      </div>
    </div>
  );
}
