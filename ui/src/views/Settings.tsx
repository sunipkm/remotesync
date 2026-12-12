import { useEffect, useState } from "react";
import { FolderSimpleIcon, TrashIcon } from "@phosphor-icons/react";
import { api, isMac } from "../api";
import { bytes } from "../lib/format";
import type { Shell } from "../App";
import type { Settings, Transport } from "../types";
import { AccountSection } from "../components/AccountSection";
import { UpdatesSection } from "../components/UpdatesSection";

type Tab = "general" | "account" | "chat" | "network" | "folders" | "about";
const TABS: [Tab, string][] = [
  ["general", "General"], ["account", "Account"], ["chat", "Chat"],
  ["network", "Network"], ["folders", "Shared Folders"], ["about", "About"],
];

/** How much space chat takes here: the history and received attachments. */
function ChatStorage() {
  const [use, setUse] = useState<{ messages: number; attachments: number } | null>(null);
  useEffect(() => {
    api.chatStorage().then(setUse).catch(() => setUse(null));
  }, []);
  if (!use) return null;
  return (
    <div className="form-row"><span>Space used</span>
      <span>
        {bytes(use.messages + use.attachments)}
        <span className="faint"> · history {bytes(use.messages)}, received attachments {bytes(use.attachments)}</span>
      </span>
    </div>
  );
}

export function SettingsView({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const [s, setS] = useState<Settings>(snap.settings);
  const [tab, setTab] = useState<Tab>("general");
  // Unsaved changes, in any tab.
  const dirty = JSON.stringify(s) !== JSON.stringify(snap.settings);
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

  const editable = tab === "general" || tab === "chat" || tab === "network" || tab === "folders";
  return (
    <>
      <div className="view-header">
        <h1>Settings</h1>
        {editable && <>
          <button className="btn" disabled={!dirty} onClick={() => setS(snap.settings)}>Revert</button>
          <button className="btn primary" disabled={!dirty} onClick={save} title={dirty ? "Unsaved changes" : "No changes"}>Save</button>
        </>}
      </div>
      <div className="tabs">
        {TABS.map(([id, label]) => (
          <button key={id} className={`tab ${tab === id ? "active" : ""}`} onClick={() => setTab(id)}>{label}</button>
        ))}
        {dirty && <span className="faint" style={{ marginLeft: "auto", alignSelf: "center" }}>Unsaved changes</span>}
      </div>
      <div className="scroll">
        {tab === "general" && <>
        <div className="form-row"><span>Device name</span><input value={s.name} style={{ width: 260 }} onChange={(e) => set("name", e.target.value)} /></div>
        <div className="form-row">
          <span>Download folder</span>
          <div className="hstack">
            <input value={s.downloadDir} style={{ width: 340 }} onChange={(e) => set("downloadDir", e.target.value)} />
            <button className="btn" onClick={async () => { const d = await api.pickFolder(s.downloadDir); if (d) set("downloadDir", d); }}>Choose…</button>
          </div>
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
        <div className="form-row"><span>{integrationLabel}</span>
          <div className="hstack">
            {snap.integrationInstalled
              ? <><span className="ok">Installed</span><button className="btn" onClick={() => integration(false)}>Remove</button></>
              : <button className="btn" onClick={() => integration(true)}>Install</button>}
          </div>
        </div>

        </>}
        {tab === "account" && <AccountSection shell={shell} />}
        {tab === "chat" && <>
        <div className="form-row"><span>Read receipts</span>
          <label className="check" title="When off, the people you chat with don't see when you've read their messages.">
            <input type="checkbox" checked={s.readReceipts} onChange={(e) => set("readReceipts", e.target.checked)} />Send read receipts
          </label>
        </div>
        <div className="form-row"><span>Chat history</span>
          <div className="hstack">
            <select value={s.chatKeepDays} onChange={(e) => set("chatKeepDays", Number(e.target.value))}
              title="Older messages are deleted on this device only (your other devices have their own setting).">
              <option value={0}>Keep everything</option>
              <option value={365}>Keep 1 year</option>
              <option value={90}>Keep 90 days</option>
              <option value={30}>Keep 30 days</option>
            </select>
            <span className="faint">on this device</span>
          </div>
        </div>
        <ChatStorage />

        </>}
        {tab === "network" && <>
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

        </>}
        {tab === "folders" && <>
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

        </>}
        {tab === "about" && <>
          <UpdatesSection shell={shell} />
          <div className="section">This device</div>
        <div className="form-row"><span>Device ID</span><span className="mono dim selectable">{snap.me.id}</span></div>

        </>}
      </div>
    </>
  );
}
