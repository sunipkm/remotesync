// Settings → Updates: this version, checking, and installing a newer
// release (signed; see src-tauri/src/update.rs).

import { useEffect, useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import type { UpdateInfo } from "../types";

export function UpdatesSection({ shell }: { shell: Shell }) {
  const [u, setU] = useState<UpdateInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    api.update.state().then(setU).catch((e) => setError(String(e).replace(/^Error:\s*/, "")));
    const sub = api.onUpdate(setU);
    return () => { sub.then((un) => un()); };
  }, []);
  if (!u) {
    return error ? (
      <>
        <div className="section">Updates</div>
        <div className="form-row"><span>Version</span><span className="faint">Couldn't check for updates: {error}</span></div>
      </>
    ) : null;
  }

  const install = async () => {
    try {
      await api.update.install();
    } catch (e) {
      shell.fail(e);
    }
  };
  const status =
    u.busy === "checking" ? "Checking…"
    : u.busy === "downloading" ? `Downloading ${u.available}${u.progress != null ? ` · ${Math.round(u.progress * 100)}%` : "…"}`
    : u.busy === "installing" ? `Installing ${u.available}…`
    : u.error ? u.error
    : u.available ? `${u.available} is available`
    : u.checkedMs ? "Up to date"
    : "";

  return (
    <>
      <div className="section">Updates</div>
      <div className="form-row"><span>Version</span>
        <div className="hstack">
          <span className="selectable">{u.current} <span className="faint">({u.commit})</span>{status && <span className="faint"> · {status}</span>}</span>
          {u.available && !u.busy
            ? <button className="btn primary" onClick={install}
                title="Downloads it, checks its signature, installs it and restarts RemoteSync">Update and Restart</button>
            : <button className="btn" disabled={u.busy !== null} onClick={() => api.update.check().then(setU).catch(shell.fail)}>Check for Updates</button>}
        </div>
      </div>
      <div className="form-row"><span>Protocols</span>
        <span className="selectable">devices {u.deviceProtocol} <span className="faint">·</span> server {u.serverProtocol}</span>
      </div>
      {u.available && u.notes && !u.busy && <div className="form-row"><span /><div className="faint" style={{ whiteSpace: "pre-wrap", maxWidth: 520 }}>{u.notes}</div></div>}
    </>
  );
}
