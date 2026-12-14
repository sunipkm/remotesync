import { useEffect, useState } from "react";
import { FolderSimpleIcon, TrashIcon } from "@phosphor-icons/react";
import { api, isMac } from "../api";
import { bytes } from "../lib/format";
import { setTheme, storedTheme, type Theme } from "../lib/prefs";
import type { Shell } from "../App";
import type { Settings, Transport } from "../types";
import { AccountSection } from "../components/AccountSection";
import { UpdatesSection } from "../components/UpdatesSection";

type Tab = "general" | "account" | "chat" | "network" | "folders" | "about";
const TABS: [Tab, string][] = [
  ["general", "General"], ["account", "Account"], ["chat", "Chat"],
  ["network", "Network"], ["folders", "Shared Folders"], ["about", "About"],
];
const REPO = "https://github.com/sunipkm/remotesync";

/** "Applies right away", for settings that don't wait for Save. */
const Now = () => <span className="faint">Applies right away</span>;

/** How much space chat takes here: the history and received attachments. */
function ChatStorage() {
  const [use, setUse] = useState<{ messages: number; attachments: number } | null>(null);
  const [error, setError] = useState(false);
  useEffect(() => {
    api.chatStorage().then(setUse).catch(() => setError(true));
  }, []);
  if (!use && !error) return null;
  return (
    <div className="form-row"><span>Space used</span>
      {use ? (
        <span>
          {bytes(use.messages + use.attachments)}
          <span className="faint"> · messages {bytes(use.messages)}, received attachments {bytes(use.attachments)}</span>
        </span>
      ) : <span className="faint">Couldn't be measured</span>}
    </div>
  );
}

/** The server's version line, as it said when this device last connected. */
function serverVersion(b: { version: string; commit: string; protocol: string } | null, online: boolean): string {
  if (!b) return online ? "Unknown" : "Not connected";
  // Servers before protocol 1.1 don't say their version.
  const release = b.version ? `${b.version}${b.commit ? ` (${b.commit})` : ""} · ` : "";
  return `${release}protocol ${b.protocol}${online ? "" : " (when last connected)"}`;
}

export function SettingsView({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const [s, setS] = useState<Settings>(snap.settings);
  const [tab, setTab] = useState<Tab>("general");
  const [theme, setThemeState] = useState<Theme>(storedTheme());
  const [saving, setSaving] = useState(false);
  // Unsaved changes, in any tab.
  const dirty = JSON.stringify(s) !== JSON.stringify(snap.settings);
  const set = <K extends keyof Settings>(k: K, v: Settings[K]) => setS({ ...s, [k]: v });
  const isWindows = /Win/.test(navigator.platform);
  const integrationLabel = isMac ? "Finder Quick Action" : isWindows ? "Explorer menu" : "File manager menu";
  const portOk = Number.isInteger(s.port) && s.port >= 1 && s.port <= 65535;
  const nameOk = s.name.trim().length > 0;
  const valid = portOk && nameOk;

  // Leaving with unsaved changes asks first.
  useEffect(() => {
    shell.setLeaveGuard(dirty
      ? () => api.confirm("Your changes to settings haven't been saved.", "Discard changes?", "Discard")
      : null);
    return () => shell.setLeaveGuard(null);
  }, [dirty]); // eslint-disable-line react-hooks/exhaustive-deps

  const save = async () => {
    setSaving(true);
    try {
      await api.saveSettings({ ...s, name: s.name.trim() });
      shell.toast("Settings saved");
    } catch (e) {
      shell.fail(e);
    } finally {
      setSaving(false);
    }
  };
  const addShare = async () => {
    try {
      const dir = await api.pickFolder();
      if (!dir) return;
      const base = dir.split(/[\\/]/).filter(Boolean).pop() ?? "Shared";
      let name = base;
      for (let n = 2; s.shares.some((x) => x.name === name); n++) name = `${base} ${n}`;
      set("shares", [...s.shares, { name, path: dir, writable: true }]);
    } catch (e) {
      shell.fail(e);
    }
  };
  const integration = async (install: boolean) => {
    try {
      shell.toast(await api.setIntegration(install));
    } catch (e) {
      shell.fail(e);
    }
  };

  const editable = tab === "general" || tab === "chat" || tab === "network" || tab === "folders";
  return (
    <>
      <div className="view-header">
        <h1>Settings</h1>
        {editable && <>
          <button className="btn" disabled={!dirty || saving} onClick={() => setS(snap.settings)}>Revert</button>
          <button className="btn primary" disabled={!dirty || !valid || saving} onClick={save}
            title={!valid ? "Fix the highlighted settings first" : dirty ? "Save your changes" : "No changes"}>
            {saving ? "Saving…" : "Save"}
          </button>
        </>}
      </div>
      <div className="tabs" role="tablist">
        {TABS.map(([id, label]) => (
          <button key={id} role="tab" aria-selected={tab === id} className={`tab ${tab === id ? "active" : ""}`} onClick={() => setTab(id)}>{label}</button>
        ))}
        {dirty && <span className="faint" style={{ marginLeft: "auto", alignSelf: "center" }}>Unsaved changes</span>}
      </div>
      <div className="scroll">
        {tab === "general" && <>
        <div className="form-row"><span>Device name</span>
          <div className="hstack">
            <input value={s.name} style={{ width: 260 }} className={nameOk ? "" : "invalid"} aria-label="Device name"
              onChange={(e) => set("name", e.target.value)} />
            {!nameOk && <span className="faint">Required</span>}
          </div>
        </div>
        <div className="form-row">
          <span>Download folder</span>
          <div className="hstack">
            <input value={s.downloadDir} style={{ width: 340, minWidth: 0, flex: "0 1 auto" }} aria-label="Download folder"
              onChange={(e) => set("downloadDir", e.target.value)} />
            <button className="btn" onClick={async () => {
              try { const d = await api.pickFolder(s.downloadDir); if (d) set("downloadDir", d); } catch (e) { shell.fail(e); }
            }}>Choose…</button>
          </div>
        </div>
        <div className="form-row"><span>Appearance</span>
          <div className="hstack">
            <div className="segmented" role="group" aria-label="Appearance">
              {(["system", "light", "dark"] as Theme[]).map((t) => (
                <button key={t} className={theme === t ? "active" : ""} onClick={() => { setTheme(t); setThemeState(t); }}>
                  {t === "system" ? "System" : t === "light" ? "Light" : "Dark"}
                </button>
              ))}
            </div>
            <Now />
          </div>
        </div>
        <div className="form-row"><span>Ignored files</span>
          <label className="check" title="Files a folder's .gitignore excludes aren't sent or downloaded, and Mirror never deletes them. Send and Browse can include them for one transfer.">
            <input type="checkbox" checked={s.respectGitignore} onChange={(e) => set("respectGitignore", e.target.checked)} />Skip files listed in .gitignore
          </label>
        </div>
        <div className="form-row"><span>Startup</span>
          <div className="hstack">
            <label className="check" title="RemoteSync starts in the tray, without opening its window.">
              <input type="checkbox" checked={snap.autostart} onChange={async (e) => {
                try { shell.toast(await api.setAutostart(e.target.checked)); } catch (err) { shell.fail(err); }
              }} />Start RemoteSync when you log in
            </label>
            <Now />
          </div>
        </div>
        <div className="form-row"><span>Closing the window</span>
          <label className="check"><input type="checkbox" checked={s.closeToTray} onChange={(e) => set("closeToTray", e.target.checked)} />Keep running in the tray</label>
        </div>
        <div className="form-row"><span>{integrationLabel}</span>
          <div className="hstack">
            {snap.integrationInstalled
              ? <><span className="ok">Installed</span><button className="btn" onClick={() => integration(false)}>Remove</button></>
              : <button className="btn" onClick={() => integration(true)} title="Adds “Send with RemoteSync” to files and folders">Install</button>}
            <Now />
          </div>
        </div>

        </>}
        {tab === "account" && <AccountSection shell={shell} />}
        {tab === "chat" && <>
        <div className="form-row"><span>Read receipts</span>
          <label className="check" title="When off, the people you chat with don't see when you've read their messages.">
            <input type="checkbox" checked={s.readReceipts} onChange={(e) => set("readReceipts", e.target.checked)} />Let others see when you've read their messages
          </label>
        </div>
        <div className="form-row"><span>Keep messages</span>
          <div className="hstack">
            <select value={s.chatKeepDays} aria-label="Keep messages" onChange={(e) => set("chatKeepDays", Number(e.target.value))}
              title="Older messages are deleted on this device only (your other devices have their own setting).">
              <option value={0}>Forever</option>
              <option value={365}>For 1 year</option>
              <option value={90}>For 90 days</option>
              <option value={30}>For 30 days</option>
            </select>
            <span className="faint">on this device</span>
          </div>
        </div>
        <ChatStorage />

        </>}
        {tab === "network" && <>
        <div className="form-row"><span>Port</span>
          <div className="hstack">
            <input value={Number.isFinite(s.port) && s.port > 0 ? s.port : ""} style={{ width: 90 }} inputMode="numeric"
              className={portOk ? "" : "invalid"} aria-label="Port" title="TCP and UDP, on this network. Takes effect after RemoteSync restarts."
              onChange={(e) => set("port", Number(e.target.value.replace(/\D/g, "").slice(0, 5)))} />
            <span className="faint">{portOk ? "Takes effect after a restart" : "A number from 1 to 65535"}</span>
          </div>
        </div>
        <div className="form-row"><span>Connection</span>
          <select value={s.transport} style={{ width: 240 }} aria-label="Connection" onChange={(e) => set("transport", e.target.value as Transport)}>
            <option value="auto">Automatic (QUIC, then TCP)</option>
            <option value="quic">QUIC only</option>
            <option value="tcp">TCP only</option>
          </select>
        </div>

        </>}
        {tab === "folders" && <>
        <div className="faint" style={{ margin: "6px 0 2px" }}>
          Your other devices can browse these folders and download from them. Writable folders also accept files sent into them.
        </div>
        <div className="section">Shared folders <span>{s.shares.length}</span></div>
        {s.shares.length === 0 && <div className="empty">Nothing shared yet.</div>}
        {s.shares.map((sh, i) => (
          <div key={i} className="row" style={{ minHeight: 40 }}>
            <FolderSimpleIcon size={16} color="var(--accent)" />
            <input value={sh.name} style={{ width: 130 }} aria-label="Name shown to your other devices"
              onChange={(e) => set("shares", s.shares.map((x, j) => (j === i ? { ...x, name: e.target.value } : x)))} />
            <span className="mono dim grow truncate" title={sh.path}>{sh.path}</span>
            <label className="check" title="Your other devices can add and change files here"><input type="checkbox" checked={sh.writable}
              onChange={(e) => set("shares", s.shares.map((x, j) => (j === i ? { ...x, writable: e.target.checked } : x)))} />Writable</label>
            <button className="btn ghost icon" title="Stop sharing" aria-label={`Stop sharing ${sh.name}`}
              onClick={() => set("shares", s.shares.filter((_, j) => j !== i))}><TrashIcon size={15} /></button>
          </div>
        ))}
        <button className="btn" style={{ marginTop: 8 }} onClick={addShare}>Share a Folder…</button>

        </>}
        {tab === "about" && <>
          <UpdatesSection shell={shell} />
          <div className="section">Server</div>
          <div className="form-row"><span>Address</span>
            <span className="selectable wrap-anywhere">{snap.account.server?.replace(/^https?:\/\//, "") ?? "Not signed in"}</span></div>
          <div className="form-row"><span>Version</span>
            <span className="selectable">{serverVersion(snap.account.serverBuild, snap.account.status === "online")}</span></div>
          <div className="section">This device</div>
          <div className="form-row"><span>Device ID</span><span className="mono dim selectable wrap-anywhere">{snap.me.id}</span></div>
          <div className="section">RemoteSync</div>
          <div className="form-row"><span>Source code</span><a onClick={() => { api.openUrl(REPO).catch(shell.fail); }}>{REPO.replace("https://", "")}</a></div>
          <div className="form-row"><span>License</span><span>MIT</span></div>
        </>}
      </div>
    </>
  );
}
