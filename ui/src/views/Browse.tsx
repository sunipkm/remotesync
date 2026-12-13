import { useEffect, useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import { RemoteBrowser } from "../components/RemoteBrowser";
import { defaultView, type Row, type ViewOpts } from "../lib/arrange";
import { bytes, plural } from "../lib/format";

// Kept across visits to the tab (and across devices) for the session.
let savedView: ViewOpts = defaultView;

export function Browse({ shell, peer, setPeer }: { shell: Shell; peer: string | null; setPeer: (p: string) => void }) {
  const { snap } = shell;
  const [opts, setOptsState] = useState<ViewOpts>(savedView);
  const setOpts = (o: ViewOpts) => { savedView = o; setOptsState(o); };
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [rows, setRows] = useState<Row[]>([]);
  const [mirror, setMirror] = useState(false);
  const [includeIgnored, setIncludeIgnored] = useState(false);

  // Only the user's own devices can be browsed (contacts can't), and only
  // those that give files out (not receive-only ones); this device must be
  // able to receive. Default to the first, preferring one that's online.
  const mine = snap.peers.filter((p) => !p.contact);
  const own = mine.filter((p) => p.role !== "receiver");
  const iReceive = snap.me.role !== "sender";
  const current = peer && own.some((p) => p.id === peer)
    ? peer
    : (own.find((p) => p.online) ?? own[0])?.id ?? null;
  useEffect(() => { if (current && current !== peer) setPeer(current); }, [current, peer, setPeer]);
  const info = own.find((p) => p.id === current);

  const n = selected.size;
  const size = rows.filter((r) => selected.has(r.full)).reduce((s, r) => s + r.entry.size, 0);
  const download = async (dest: string) => {
    if (!current) return;
    try {
      await api.pull(current, [...selected], dest, mirror, includeIgnored);
      setSelected(new Set());
      shell.go("transfers");
    } catch (e) {
      shell.fail(e);
    }
  };

  return (
    <>
      <div className="view-header">
        <h1>Browse</h1>
        {own.length > 0 && iReceive && (
          <select value={current ?? ""} style={{ width: 200 }} aria-label="Device" onChange={(e) => setPeer(e.target.value)}>
            {own.map((p) => <option key={p.id} value={p.id}>{p.name}{p.online ? "" : " (offline)"}</option>)}
          </select>
        )}
      </div>
      {!iReceive && <div className="empty">This device only sends files, so it can't download from your other devices.</div>}
      {iReceive && !info && (
        <div className="empty">
          {mine.length === 0
            ? `Sign in to RemoteSync on your other computers as @${snap.account.login} to browse their shared folders here.`
            : "None of your other devices can be browsed: they only receive files."}
        </div>
      )}
      {iReceive && info && (
        <>
          <RemoteBrowser
            key={info.id}
            peer={info.id}
            peerName={info.name}
            mode="browse"
            opts={opts}
            setOpts={setOpts}
            selected={selected}
            setSelected={setSelected}
            onRows={setRows}
          />
          <div className="actionbar">
            <span className="dim">
              {n === 0 ? "Select files or folders to download" : `${plural(n, "item")} selected${size ? ` · ${bytes(size)}+` : ""}`}
            </span>
            <label className="check" title="Delete local files that no longer exist on the remote (rsync --delete), within the downloaded folders">
              <input type="checkbox" checked={mirror} onChange={(e) => setMirror(e.target.checked)} />Mirror
            </label>
            <label className="check" title="Override .gitignore rules on both devices: download ignored files too, and let Mirror delete ignored files here">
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
            <button className="btn primary" disabled={!n} title={`To ${snap.settings.downloadDir}`}
              onClick={() => download(snap.settings.downloadDir)}>Download</button>
          </div>
        </>
      )}
    </>
  );
}
