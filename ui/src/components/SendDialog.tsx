import { useEffect, useState } from "react";
import { CheckIcon, FileIcon, FolderSimpleIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import { LocalPicker } from "./LocalPicker";
import type { Shell } from "../App";
import type { Target } from "../types";
import { defaultView, type ViewOpts } from "../lib/arrange";
import { RemoteBrowser } from "./RemoteBrowser";

const sameTarget = (a?: Target, b?: Target) =>
  !!a && !!b && ("device" in a ? "device" in b && a.device === b.device : "addr" in b && a.addr === b.addr);
const baseName = (p: string) => p.split(/[\\/]/).filter(Boolean).pop() ?? p;

export function SendDialog(props: {
  shell: Shell;
  paths: string[];
  target?: Target;
  /** Open the built-in picker straight away ("Send Files…" without an OS panel). */
  pickFirst?: boolean;
  setPaths: (p: string[]) => void;
  close: () => void;
  started: () => void;
}) {
  const { snap } = props.shell;
  const [target, setTarget] = useState<Target | undefined>(props.target);
  const [addr, setAddr] = useState("");
  const [dest, setDest] = useState<string | null>(null);
  const [picking, setPicking] = useState(false);
  const [localPick, setLocalPick] = useState(!!props.pickFirst);
  const addItems = (paths: string[]) => props.setPaths([...new Set([...props.paths, ...paths])]);
  const add = async () => {
    const paths = await api.pickItems();
    if (paths === null) setLocalPick(true);
    else addItems(paths);
  };
  const [pickPath, setPickPath] = useState("");
  const [pickOpts, setPickOpts] = useState<ViewOpts>(defaultView);
  const [mirror, setMirror] = useState(false);
  const [includeIgnored, setIncludeIgnored] = useState(false);
  const [dirs, setDirs] = useState<Record<string, boolean>>({});
  useEffect(() => {
    api.pathsInfo(props.paths).then((r) => setDirs(Object.fromEntries(props.paths.map((p, i) => [p, r[i]]))));
  }, [props.paths]);

  const anyFolder = Object.values(dirs).some(Boolean);
  const choose = (t: Target) => { setTarget(t); setDest(null); setPicking(false); setMirror(false); };
  // Only the user's own devices get a destination folder; contacts (and
  // unpaired devices) choose where things go when they accept.
  const paired = target && "device" in target
    ? snap.peers.find((p) => p.id === target.device && !p.contact)
    : undefined;

  const options: { target: Target; name: string; sub: string; online: boolean }[] = [
    ...snap.peers.map((p) => ({
      target: { device: p.id }, name: p.name, online: p.online,
      sub: [p.contact ? "contact" : "", p.online ? p.address ?? "" : "offline"].filter(Boolean).join(" · "),
    })),
    ...snap.nearby.map((n) => ({ target: { device: n.id }, name: n.name, sub: `${n.address} · not paired`, online: false })),
  ];
  if (target && "addr" in target && !options.some((o) => sameTarget(o.target, target)))
    options.push({ target, name: target.addr, sub: "address", online: false });

  const go = async () => {
    if (!target) return;
    await api.sendFiles(target, props.paths, paired ? dest : null, mirror, includeIgnored);
    props.started();
  };

  return (
    <div className="backdrop" onMouseDown={(e) => e.target === e.currentTarget && props.close()}>
      <div className="modal" style={{ width: 560 }}>
        <h2>Send</h2>
        <div className="body">
          <div className="section">Items <span>{props.paths.length}</span></div>
          <div style={{ maxHeight: 130, overflowY: "auto" }}>
            {props.paths.map((p) => (
              <div key={p} className="row" style={{ minHeight: 30 }} title={p}>
                {dirs[p] ? <FolderSimpleIcon size={15} color="var(--accent)" /> : <FileIcon size={15} color="var(--faint)" />}
                <span className="grow truncate">{baseName(p)}</span>
                <button className="btn ghost icon" onClick={() => props.setPaths(props.paths.filter((x) => x !== p))}><XIcon size={13} /></button>
              </div>
            ))}
          </div>
          <div className="hstack" style={{ marginTop: 6 }}>
            <button className="btn" onClick={add}>Add Files or Folders…</button>
          </div>

          <div className="section">To</div>
          <div style={{ maxHeight: 170, overflowY: "auto" }}>
            {options.length === 0 && <div className="empty">No devices found. Enter an address below.</div>}
            {options.map((o) => {
              const sel = sameTarget(o.target, target);
              return (
                <div key={JSON.stringify(o.target)} className={`row clickable ${sel ? "selected" : ""}`} style={{ minHeight: 34 }} onClick={() => choose(o.target)}>
                  <span className={`dot ${o.online ? "ok" : ""}`} />
                  <span style={{ fontWeight: 500 }}>{o.name}</span>
                  <span className="faint grow truncate">{o.sub}</span>
                  {sel && <CheckIcon size={15} color="var(--accent)" />}
                </div>
              );
            })}
          </div>
          <div className="hstack" style={{ marginTop: 6 }}>
            <input value={addr} placeholder="host or host:port" style={{ width: 220 }} onChange={(e) => setAddr(e.target.value)} />
            <button className="btn" disabled={!addr.trim()} onClick={() => choose({ addr: addr.trim() })}>Use</button>
          </div>

          {target && !paired && (
            <>
              <div className="section">Destination</div>
              <div className="dim">Chosen by the recipient when they accept</div>
            </>
          )}
          {paired && (
            <>
              <div className="section">Destination</div>
              <div className="hstack">
                <FolderSimpleIcon size={16} color="var(--accent)" />
                <span>{dest ?? "Downloads"}</span>
                {!dest && <span className="faint">default</span>}
                <span className="grow" />
                {dest && <button className="btn ghost" onClick={() => { setDest(null); setMirror(false); }}>Reset</button>}
                {!picking && <button className="btn" onClick={() => setPicking(true)}>Choose…</button>}
              </div>
              {picking && (
                <div className="picker" style={{ height: 240, display: "flex", flexDirection: "column" }}>
                  <RemoteBrowser peer={paired.id} peerName={paired.name} mode="pick" opts={pickOpts} setOpts={setPickOpts} onPath={setPickPath} />
                  <div className="hstack" style={{ justifyContent: "flex-end", marginTop: 6 }}>
                    <button className="btn" onClick={() => setPicking(false)}>Cancel</button>
                    <button className="btn primary" disabled={!pickPath} onClick={() => { setDest(pickPath); setPicking(false); }}>Use This Folder</button>
                  </div>
                </div>
              )}
              {dest && (
                <label className="check" style={{ marginTop: 6 }} title="Delete files at the destination that aren't in the source (rsync --delete), within the folders being sent">
                  <input type="checkbox" checked={mirror} onChange={(e) => setMirror(e.target.checked)} />Mirror
                </label>
              )}
            </>
          )}
        </div>
        <div className="actions">
          {anyFolder && snap.settings.respectGitignore && (
            <label className="check" style={{ marginRight: "auto" }} title="Override .gitignore rules: send ignored files too, and let Mirror delete ignored files at the destination">
              <input type="checkbox" checked={includeIgnored} onChange={(e) => setIncludeIgnored(e.target.checked)} />Include ignored files
            </label>
          )}
          <button className="btn" onClick={props.close}>Cancel</button>
          <button className="btn primary" disabled={!target || props.paths.length === 0} onClick={go}>Send</button>
        </div>
      </div>
      {localPick && (
        <LocalPicker
          close={() => { setLocalPick(false); if (props.pickFirst && props.paths.length === 0) props.close(); }}
          pick={(paths) => { setLocalPick(false); addItems(paths); }}
        />
      )}
    </div>
  );
}
