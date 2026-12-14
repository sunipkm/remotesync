// Settings → About: this version, checking, and installing a newer
// release (signed; see src-tauri/src/update.rs).

import { useEffect, useState } from "react";
import { PaperPlaneTiltIcon } from "@phosphor-icons/react";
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

  const install = async () => {
    try {
      await api.update.install();
    } catch (e) {
      shell.fail(e);
    }
  };
  const status = !u ? "" :
    u.busy === "checking" ? "Checking…"
    : u.busy === "downloading" ? `Downloading ${u.available}${u.progress != null ? ` · ${Math.round(u.progress * 100)}%` : "…"}`
    : u.busy === "installing" ? `Installing ${u.available}…`
    : u.error ? u.error
    : u.available ? `${u.available} is available`
    : u.checkedMs ? "Up to date"
    : "";

  return (
    <div className="hero" style={{ borderBottom: 0 }}>
      <div className="logo" style={{ width: 56, height: 56, borderRadius: 17, background: "var(--grad)", color: "#fff", display: "flex", alignItems: "center", justifyContent: "center" }}>
        <PaperPlaneTiltIcon size={26} weight="bold" />
      </div>
      <div className="nm">RemoteSync {u?.current ?? ""}</div>
      {u && <div className="faint selectable">{u.commit} · devices {u.deviceProtocol} · server {u.serverProtocol}</div>}
      {!u && error && <div className="faint">Couldn't check for updates: {error}</div>}
      {u && (
        <div className="banner" style={{ width: "100%", margin: "8px 0 0", background: u.available ? "var(--accent-soft)" : "var(--raised)" }}>
          <div className="grow" style={{ textAlign: "left" }}>
            <div style={{ fontWeight: 500 }}>{status || "Updates"}</div>
            {u.available && u.notes && !u.busy && <div className="faint" style={{ whiteSpace: "pre-wrap" }}>{u.notes}</div>}
          </div>
          {u.available && !u.busy
            ? <button className="btn small primary" onClick={install} title="Downloads it, checks its signature, installs it and restarts RemoteSync">Update</button>
            : <button className="btn small" disabled={u.busy !== null} onClick={() => api.update.check().then(setU).catch(shell.fail)}>Check</button>}
        </div>
      )}
    </div>
  );
}
