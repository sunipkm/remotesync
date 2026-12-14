// Browsing one of your devices' shared folders, and downloading from them.
// Opened from a device (its page, its ⋯, or a conversation), as a page.

import { useState } from "react";
import { ArrowLeftIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import { RemoteBrowser } from "../components/RemoteBrowser";
import { canBrowse } from "../components/DeviceActions";
import { defaultView, type Row, type ViewOpts } from "../lib/arrange";
import { bytes, plural } from "../lib/format";

// Kept across visits (and across devices) for the session.
let savedView: ViewOpts = defaultView;

export function BrowsePage({ shell, peer }: { shell: Shell; peer: string | null }) {
  const { snap } = shell;
  const [opts, setOptsState] = useState<ViewOpts>(savedView);
  const setOpts = (o: ViewOpts) => { savedView = o; setOptsState(o); };
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [rows, setRows] = useState<Row[]>([]);
  const [mirror, setMirror] = useState(false);
  const [includeIgnored, setIncludeIgnored] = useState(false);
  const own = snap.peers.filter((p) => canBrowse(shell, p));
  const info = own.find((p) => p.id === peer) ?? own.find((p) => p.online) ?? own[0];

  const n = selected.size;
  const size = rows.filter((r) => selected.has(r.full)).reduce((s, r) => s + r.entry.size, 0);
  const download = async (dest: string) => {
    if (!info) return;
    try {
      await api.pull(info.id, [...selected], dest, mirror, includeIgnored);
      setSelected(new Set());
      shell.go("transfers");
    } catch (e) {
      shell.fail(e);
    }
  };

  return (
    <div className="main-col">
      <div className="pane-head" data-tauri-drag-region>
        <button className="btn round" title="Back" aria-label="Back" onClick={shell.back}><ArrowLeftIcon size={17} /></button>
        <h2 className="truncate">{info ? info.name : "Browse"}</h2>
        {own.length > 1 && (
          <select value={info?.id ?? ""} style={{ maxWidth: 180 }} aria-label="Device" onChange={(e) => shell.browse(e.target.value)}>
            {own.map((p) => <option key={p.id} value={p.id}>{p.name}{p.online ? "" : " (offline)"}</option>)}
          </select>
        )}
      </div>
      {!info ? (
        <div className="placeholder">
          {snap.me.role === "sender" ? "This device only sends files, so it can't download from your other devices."
            : "None of your other devices can be browsed."}
        </div>
      ) : (
        <>
          <div className="browse">
            <RemoteBrowser key={info.id} peer={info.id} peerName={info.name} mode="browse" opts={opts} setOpts={setOpts}
              selected={selected} setSelected={setSelected} onRows={setRows} />
          </div>
          <div className="actionbar">
            <span className="dim">
              {n === 0 ? "Select files or folders to download" : `${plural(n, "item")} selected${size ? ` · ${bytes(size)}+` : ""}`}
            </span>
            <label className="check" title="Delete local files that no longer exist on the remote (rsync --delete), within the downloaded folders">
              <input type="checkbox" checked={mirror} onChange={(e) => setMirror(e.target.checked)} />Mirror
            </label>
            <label className="check" title="Download files .gitignore excludes too, and let Mirror delete ignored files here">
              <input type="checkbox" checked={includeIgnored} onChange={(e) => setIncludeIgnored(e.target.checked)} />Include ignored
            </label>
            <span className="grow" />
            <button className="btn" disabled={!n} onClick={async () => {
              try {
                const d = await api.pickFolder(snap.settings.downloadDir);
                if (d) await download(d);
              } catch (e) {
                shell.fail(e);
              }
            }}>Download To…</button>
            <button className="btn primary" disabled={!n} title={`To ${snap.settings.downloadDir}`} onClick={() => download(snap.settings.downloadDir)}>Download</button>
          </div>
        </>
      )}
    </div>
  );
}
