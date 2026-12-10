import { useEffect, useState } from "react";
import { ArrowUpIcon, CheckSquareIcon, FileIcon, FolderSimpleIcon, SquareIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { LocalListing } from "../types";
import { bytes } from "../lib/format";

/** Picks any mix of files and folders on this computer, from several
 *  folders if needed. `pick` gets the selection (the caller closes it);
 *  `close` means cancelled. Used where the OS's own picker can't mix files and
 *  folders (Windows, Linux); macOS uses its native panel. */
export function LocalPicker({ close, pick }: { close: () => void; pick: (paths: string[]) => void }) {
  const [listing, setListing] = useState<LocalListing | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [selected, setSelected] = useState<string[]>([]);
  const [hidden, setHidden] = useState(false);

  const open = (path: string | null) =>
    api.listLocal(path).then((l) => { setListing(l); setError(null); }).catch((e) => setError(String(e)));
  useEffect(() => { open(null); }, []);

  const join = (dir: string, name: string) => {
    const sep = dir.includes("\\") && !dir.includes("/") ? "\\" : "/";
    return dir.endsWith(sep) ? dir + name : dir + sep + name;
  };
  const toggle = (p: string) => setSelected((s) => (s.includes(p) ? s.filter((x) => x !== p) : [...s, p]));
  const entries = (listing?.entries ?? [])
    .filter((e) => hidden || !e.hidden)
    .sort((a, b) => Number(b.isDir) - Number(a.isDir) || a.name.localeCompare(b.name));

  return (
    <div className="backdrop" onMouseDown={(e) => e.target === e.currentTarget && close()}>
      <div className="modal" style={{ width: 720, height: "80vh" }}>
        <h2>Add Files or Folders</h2>
        <div className="picker-layout">
          <div className="places">
            {listing?.places.map((p) => (
              <a key={p.path} className={listing.path === p.path ? "selected" : ""} onClick={() => open(p.path)}>{p.name}</a>
            ))}
          </div>
          <div className="vstack grow" style={{ minWidth: 0 }}>
            <div className="hstack">
              <button className="btn ghost icon" disabled={!listing?.parent} title="Up" onClick={() => listing?.parent && open(listing.parent)}>
                <ArrowUpIcon size={15} />
              </button>
              <span className="mono dim truncate grow" title={listing?.path}>{listing?.path}</span>
              <label className="check"><input type="checkbox" checked={hidden} onChange={(e) => setHidden(e.target.checked)} />Hidden</label>
            </div>
            <div className="picker-list">
              {error && <div className="danger">{error}</div>}
              {entries.map((e) => {
                const full = join(listing!.path, e.name);
                const on = selected.includes(full);
                return (
                  <div key={e.name} className={`row clickable ${on ? "selected" : ""}`} style={{ minHeight: 34 }}
                    onClick={() => toggle(full)} onDoubleClick={() => e.isDir && open(full)}>
                    {on ? <CheckSquareIcon size={16} color="var(--accent)" /> : <SquareIcon size={16} color="var(--faint)" />}
                    {e.isDir ? <FolderSimpleIcon size={16} color="var(--accent)" /> : <FileIcon size={16} color="var(--faint)" />}
                    <span className="grow truncate">{e.name}</span>
                    {e.isDir
                      ? <a onClick={(ev) => { ev.stopPropagation(); open(full); }}>Open</a>
                      : <span className="faint">{bytes(e.size)}</span>}
                  </div>
                );
              })}
            </div>
          </div>
        </div>
        <div className="actions">
          <span className="dim grow" style={{ alignSelf: "center" }}>
            {selected.length === 0 ? "Tick files and folders; double-click a folder to open it" : `${selected.length} selected`}
          </span>
          <button className="btn" onClick={close}>Cancel</button>
          <button className="btn primary" disabled={!selected.length} onClick={() => pick(selected)}>Add</button>
        </div>
      </div>
    </div>
  );
}
