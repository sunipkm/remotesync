import { useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import type { IdentityPreview } from "../types";

const MIN = 8;

/** Export this device's identity to a passphrase-protected file. */
export function ExportIdentityDialog({ shell, close }: { shell: Shell; close: () => void }) {
  const { me } = shell.snap;
  const peers = shell.snap.peers.length;
  const [pass, setPass] = useState("");
  const [repeat, setRepeat] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const problem =
    pass.length > 0 && [...pass].length < MIN ? `At least ${MIN} characters`
    : repeat.length > 0 && repeat !== pass ? "Passphrases don't match"
    : null;
  const ready = [...pass].length >= MIN && pass === repeat && !busy;

  const run = async () => {
    if (!ready) return;
    const path = await api.saveIdentityPath(`${me.name}.remotesync-identity`);
    if (!path) return;
    setBusy(true);
    setError(null);
    try {
      await api.exportIdentity(path, pass);
      shell.toast("Identity exported");
      close();
    } catch (e) {
      setError(String(e));
      setBusy(false);
    }
  };

  return (
    <div className="backdrop" onMouseDown={(e) => e.target === e.currentTarget && !busy && close()}>
      <div className="modal" style={{ width: 440 }}>
        <h2>Export Identity</h2>
        <div className="body">
          <div className="dim">
            {me.name} ({me.shortId}) and its {peers} paired {peers === 1 ? "device" : "devices"}. Import the
            file on another install, e.g. the other OS of a dual-boot PC, to make it the same device.
          </div>
          <div className="warn" style={{ marginTop: 4 }}>Anyone with the file and passphrase can act as this device.</div>
          <label className="field">Passphrase
            <input type="password" autoFocus value={pass} onChange={(e) => setPass(e.target.value)} />
          </label>
          <label className="field">Repeat passphrase
            <input type="password" value={repeat} onChange={(e) => setRepeat(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && run()} />
          </label>
          <div className="danger" style={{ minHeight: 18 }}>{error ?? problem}</div>
        </div>
        <div className="actions">
          <button className="btn" disabled={busy} onClick={close}>Cancel</button>
          <button className="btn primary" disabled={!ready} onClick={run}>{busy ? "Exporting…" : "Export…"}</button>
        </div>
      </div>
    </div>
  );
}

/** Import an identity file: passphrase, preview, confirm, restart. */
export function ImportIdentityDialog({ shell, path, close }: { shell: Shell; path: string; close: () => void }) {
  const { me, transfers } = shell.snap;
  const [pass, setPass] = useState("");
  const [preview, setPreview] = useState<IdentityPreview | null>(null);
  const [busy, setBusy] = useState<null | "checking" | "importing">(null);
  const [error, setError] = useState<string | null>(null);
  const active = transfers.filter((t) => t.state === "running" || t.state === "waiting").length;
  const file = path.split(/[\\/]/).pop();

  const inspect = async () => {
    if (!pass || busy) return;
    setBusy("checking");
    setError(null);
    try {
      setPreview(await api.inspectIdentity(path, pass));
    } catch (e) {
      setError(String(e));
    }
    setBusy(null);
  };
  const run = async () => {
    setBusy("importing");
    setError(null);
    try {
      await api.importIdentity(path, pass);
      // The app restarts on its own.
    } catch (e) {
      setError(String(e));
      setBusy(null);
    }
  };

  return (
    <div className="backdrop" onMouseDown={(e) => e.target === e.currentTarget && !busy && close()}>
      <div className="modal" style={{ width: 440 }}>
        <h2>Import Identity</h2>
        <div className="body">
          <div className="dim truncate" title={path}>{file}</div>
          {!preview ? (
            <label className="field">Passphrase
              <input type="password" autoFocus value={pass} onChange={(e) => setPass(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && inspect()} />
            </label>
          ) : preview.current ? (
            <div>This device already uses this identity ({preview.shortId}).</div>
          ) : (
            <>
              <div className="kv">
                <span className="faint">Device</span><span>{preview.name} <span className="mono dim">{preview.shortId}</span></span>
                <span className="faint">Paired devices</span><span>{preview.peers}</span>
                <span className="faint">Replaces</span><span>{me.name} <span className="mono dim">{me.shortId}</span></span>
              </div>
              <div className="dim" style={{ marginTop: 6 }}>
                Devices paired only with {me.shortId} will need to pair again. The current identity is kept as a
                backup in the app's data folder. RemoteSync restarts to apply the change.
              </div>
              {active > 0 && <div className="warn">{active} transfer{active === 1 ? "" : "s"} in progress will be interrupted.</div>}
            </>
          )}
          <div className="danger" style={{ minHeight: 18 }}>{error}</div>
        </div>
        <div className="actions">
          <button className="btn" disabled={busy === "importing"} onClick={close}>{preview?.current ? "Close" : "Cancel"}</button>
          {!preview && <button className="btn primary" disabled={!pass || !!busy} onClick={inspect}>{busy ? "Checking…" : "Continue"}</button>}
          {preview && !preview.current && (
            <button className="btn primary" disabled={!!busy} onClick={run}>{busy ? "Restarting…" : "Import and Restart"}</button>
          )}
        </div>
      </div>
    </div>
  );
}
