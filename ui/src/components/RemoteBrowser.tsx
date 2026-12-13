import { useCallback, useEffect, useMemo, useState } from "react";
import {
  ArrowUpIcon, ArrowsClockwiseIcon, CaretRightIcon, FileArchiveIcon, FileCodeIcon, FileIcon, FileTextIcon,
  FilmStripIcon, FolderSimpleIcon, HardDrivesIcon, ImageIcon, MagnifyingGlassIcon, MusicNotesIcon, XIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import type { DirEntry, SearchResult } from "../types";
import { arrange, kindLabel, kindOf, type GroupBy, type Kind, type Row, type SortKey, type ViewOpts } from "../lib/arrange";
import { bytes, modified, plural } from "../lib/format";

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

export function RemoteBrowser(p: RemoteBrowserProps) {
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
            title="Type to filter this folder; press Enter to search its subfolders too"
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
        <div className="thead">
          <span />
          <span />
          <button className={p.opts.sort === "name" ? "active" : ""} onClick={() => sortBy("name")}>NAME{arrow("name")}</button>
          <button className={p.opts.sort === "kind" ? "active" : ""} onClick={() => sortBy("kind")}>KIND{arrow("kind")}</button>
          <button className={p.opts.sort === "size" ? "active" : ""} onClick={() => sortBy("size")}>SIZE{arrow("size")}</button>
          <button className={p.opts.sort === "modified" ? "active" : ""} onClick={() => sortBy("modified")}>MODIFIED{arrow("modified")}</button>
        </div>
      )}
      <div className="scroll">
        {rows.state === "loading" && <div className="empty hstack"><span className="spinner" />Loading…</div>}
        {rows.state === "error" && <div className="empty danger">{rows.error}</div>}
        {rows.state === "ok" && rows.data.length === 0 && (
          <div className="empty">{search || filter ? "Nothing matches" : atRoot ? `${p.peerName} doesn't share any folders yet.` : "This folder is empty"}</div>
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
                  <div key={r.full} className={`trow ${r.location ? "tall" : ""}`} style={picking ? { gridTemplateColumns: "22px minmax(0,1fr)" } : undefined}>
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
                        onClick={() => r.entry.isDir && cd(r.full)}
                      >
                        {r.entry.name}
                      </span>
                      {r.location && <span className="faint truncate">{r.location}</span>}
                    </div>
                    {!picking && <>
                      <span className="meta">{atRoot ? "Shared folder" : kindLabel(kind)}</span>
                      <span className="meta">{r.entry.isDir ? "—" : bytes(r.entry.size)}</span>
                      <span className="meta">{atRoot ? "" : modified(r.entry.mtime)}</span>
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
