import { useState } from "react";
import { FolderSimpleIcon, TrashIcon } from "@phosphor-icons/react";
import { api, isMac } from "../api";
import type { Shell } from "../App";
import type { Settings, Transport } from "../types";
import { ExportIdentityDialog, ImportIdentityDialog } from "../components/IdentityDialog";
import { AccountSection } from "../components/AccountSection";

export function SettingsView({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const [s, setS] = useState<Settings>(snap.settings);
  const [identity, setIdentity] = useState<null | { mode: "export" } | { mode: "import"; path: string }>(null);
  const set = <K extends keyof Settings>(k: K, v: Settings[K]) => setS({ ...s, [k]: v });
  const isWindows = /Win/.test(navigator.platform);
  const integrationLabel = isMac ? "Finder Quick Action" : isWindows ? "Explorer menu" : "File manager menu";

  const save = async () => {
    try {
      await api.saveSettings(s);
      shell.toast("Saved");
    } catch (e) {
      shell.toast(String(e), false);
    }
  };
  const addShare = async () => {
    const dir = await api.pickFolder();
    if (!dir) return;
    const base = dir.split(/[\\/]/).filter(Boolean).pop() ?? "Share";
    let name = base;
    for (let n = 2; s.shares.some((x) => x.name === name); n++) name = `${base} ${n}`;
    set("shares", [...s.shares, { name, path: dir, writable: true }]);
  };
  const integration = async (install: boolean) => {
    try {
      shell.toast(await api.setIntegration(install));
    } catch (e) {
      shell.toast(String(e), false);
    }
  };

  return (
    <>
      <div className="view-header">
        <h1>Settings</h1>
        <button className="btn" onClick={() => setS(snap.settings)}>Revert</button>
        <button className="btn primary" onClick={save}>Save</button>
      </div>
      <div className="scroll">
        <AccountSection shell={shell} />
        <div className="section">General</div>
        <div className="form-row"><span>Device name</span><input value={s.name} style={{ width: 260 }} onChange={(e) => set("name", e.target.value)} /></div>
        <div className="form-row">
          <span>Download folder</span>
          <div className="hstack">
            <input value={s.downloadDir} style={{ width: 340 }} onChange={(e) => set("downloadDir", e.target.value)} />
            <button className="btn" onClick={async () => { const d = await api.pickFolder(s.downloadDir); if (d) set("downloadDir", d); }}>Choose…</button>
          </div>
        </div>
        <div className="form-row"><span>Unpaired devices</span>
          <label className="check"><input type="checkbox" checked={s.acceptUnpaired} onChange={(e) => set("acceptUnpaired", e.target.checked)} />Allow offers (asks each time)</label>
        </div>
        <div className="form-row"><span>Ignore rules</span>
          <label className="check" title="Like rsync --filter=':- .gitignore'. Mirror never deletes ignored files either. Send and Browse can override this per transfer.">
            <input type="checkbox" checked={s.respectGitignore} onChange={(e) => set("respectGitignore", e.target.checked)} />Skip files matched by .gitignore
          </label>
        </div>
        <div className="form-row"><span>Startup</span>
          <label className="check" title="Applies right away. RemoteSync starts in the tray, without its window.">
            <input type="checkbox" checked={snap.autostart} onChange={async (e) => {
              try { shell.toast(await api.setAutostart(e.target.checked)); } catch (err) { shell.toast(String(err), false); }
            }} />Start at login
          </label>
        </div>
        <div className="form-row"><span>Window</span>
          <label className="check"><input type="checkbox" checked={s.closeToTray} onChange={(e) => set("closeToTray", e.target.checked)} />Keep running in the tray when closed</label>
        </div>

        <div className="section">Network</div>
        <div className="form-row"><span>Port</span>
          <input value={s.port} style={{ width: 80 }} title="TCP and UDP. Applies after restart."
            onChange={(e) => set("port", Number(e.target.value.replace(/\D/g, "")) || 0)} />
        </div>
        <div className="form-row"><span>Transport</span>
          <select value={s.transport} style={{ width: 220 }} onChange={(e) => set("transport", e.target.value as Transport)}>
            <option value="auto">QUIC, fall back to TCP</option>
            <option value="quic">QUIC only</option>
            <option value="tcp">TCP only</option>
          </select>
        </div>

        <div className="section">Shared folders <span>{s.shares.length}</span></div>
        {s.shares.map((sh, i) => (
          <div key={i} className="row" style={{ minHeight: 40 }}>
            <FolderSimpleIcon size={16} color="var(--accent)" />
            <input value={sh.name} style={{ width: 130 }}
              onChange={(e) => set("shares", s.shares.map((x, j) => (j === i ? { ...x, name: e.target.value } : x)))} />
            <span className="mono dim grow truncate" title={sh.path}>{sh.path}</span>
            <label className="check"><input type="checkbox" checked={sh.writable}
              onChange={(e) => set("shares", s.shares.map((x, j) => (j === i ? { ...x, writable: e.target.checked } : x)))} />Writable</label>
            <button className="btn ghost icon" title="Remove" onClick={() => set("shares", s.shares.filter((_, j) => j !== i))}><TrashIcon size={15} /></button>
          </div>
        ))}
        <button className="btn" style={{ marginTop: 8 }} onClick={addShare}>Add Folder…</button>

        <div className="section">Integration</div>
        <div className="form-row"><span>{integrationLabel}</span>
          <div className="hstack">
            {snap.integrationInstalled
              ? <><span className="ok">Installed</span><button className="btn" onClick={() => integration(false)}>Remove</button></>
              : <button className="btn" onClick={() => integration(true)}>Install</button>}
          </div>
        </div>

        <div className="section">Identity</div>
        <div className="form-row"><span>Device ID</span><span className="mono dim selectable">{snap.me.id}</span></div>
        <div className="form-row"><span>Move to another install</span>
          <div className="hstack">
            <button className="btn" onClick={() => setIdentity({ mode: "export" })}>Export…</button>
            <button className="btn" onClick={async () => { const path = await api.pickIdentityFile(); if (path) setIdentity({ mode: "import", path }); }}>Import…</button>
          </div>
        </div>

        <div className="section">About</div>
        <div className="form-row"><span>Version</span><span className="dim">0.0.1</span></div>
      </div>
      {identity?.mode === "export" && <ExportIdentityDialog shell={shell} close={() => setIdentity(null)} />}
      {identity?.mode === "import" && <ImportIdentityDialog shell={shell} path={identity.path} close={() => setIdentity(null)} />}
    </>
  );
}
