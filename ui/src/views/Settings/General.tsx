// The General page.

import { useEffect, useState } from "react";
import { api, isMac } from "../../api";
import type { Shell } from "../../App";
import type { CliToolState, ServiceState } from "../../types";
import { Seg, Switch } from "../../components/Bits";
import { ACCENTS, setAccent, setTheme, storedAccent, storedTheme, type Theme } from "../../lib/prefs";
import { Page, useDraft, Row } from "./Page";

export function General({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const d = useDraft(shell, (s) => s.name.trim().length > 0);
  const [theme, setThemeState] = useState<Theme>(storedTheme());
  const [accent, setAccentState] = useState(storedAccent());
  const isWindows = /Win/.test(navigator.platform);
  const integrationLabel = isMac ? "Finder Quick Action" : isWindows ? "Explorer menu" : "File manager menu";
  const pickAccent = (c: string) => { setAccent(c); setAccentState(c); };
  const preset = ACCENTS.find(([, c]) => c.toLowerCase() === accent.toLowerCase());
  const [cliTool, setCliToolState] = useState<CliToolState | null>(null);
  useEffect(() => { api.cliToolState().then(setCliToolState).catch(() => setCliToolState(null)); }, []);
  const [service, setService] = useState<ServiceState | null>(null);
  useEffect(() => { api.serviceState().then(setService).catch(() => setService(null)); }, []);
  const cli = async (on: boolean) => {
    try {
      shell.toast(await api.setCliTool(on));
      setCliToolState(await api.cliToolState());
    } catch (e) { shell.fail(e); }
  };
  return (
    <Page shell={shell} title="General" edit={d}>
      <div className="set col">
        <div className="lbl">Device Name</div>
        <input value={d.s.name} className={d.s.name.trim() ? "" : "invalid"} aria-label="Device Name" onChange={(e) => d.set("name", e.target.value)} />
      </div>
      <div className="set col">
        <div className="lbl">Downloads</div>
        <div className="hstack">
          <input value={d.s.downloadDir} className="grow" aria-label="Download folder" onChange={(e) => d.set("downloadDir", e.target.value)} />
          <button className="btn" onClick={async () => {
            try { const p = await api.pickFolder(d.s.downloadDir); if (p) d.set("downloadDir", p); } catch (e) { shell.fail(e); }
          }}>Choose…</button>
        </div>
      </div>
      <Row label="Theme">
        <Seg value={theme} options={[["system", "Auto"], ["light", "Light"], ["dark", "Dark"]]} label="Theme"
          set={(t) => { setTheme(t); setThemeState(t); }} />
      </Row>
      <div className="set col">
        <div className="lbl">Accent Color <span className="faint">· {preset ? preset[0] : "Custom"}</span></div>
        <div className="swatches">
          {ACCENTS.map(([name, c]) => (
            <button key={c} className={`swatch ${preset?.[1] === c ? "on" : ""}`} style={{ background: c }} title={name} aria-label={name}
              aria-pressed={preset?.[1] === c} onClick={() => pickAccent(c)} />
          ))}
          <label className={`swatch custom ${preset ? "" : "on"}`} title="Custom color">
            <input type="color" value={accent} aria-label="Custom color" onChange={(e) => pickAccent(e.target.value)} />
          </label>
        </div>
      </div>
      <Row label="Skip files in .gitignore" hint="These files are neither read nor sent.">
        <Switch on={d.s.respectGitignore} set={(v) => d.set("respectGitignore", v)} label="Skip files in .gitignore" />
      </Row>
      <Row label="Start when you log in">
        <Switch on={snap.autostart} label="Start when you log in" set={async (v) => {
          try { shell.toast(await api.setAutostart(v)); } catch (e) { shell.fail(e); }
        }} />
      </Row>
      <Row label="Keep running in the tray" hint="Closing the window leaves RemoteSync running.">
        <Switch on={d.s.closeToTray} set={(v) => d.set("closeToTray", v)} label="Keep running in the tray" />
      </Row>
      {service?.available && (
        <Row label={service.label} hint={service.stale ? "The service requires an update to this version." : service.hint}>
          {service.stale && (
            <button className="btn small primary" onClick={async () => {
              try {
                shell.toast(await api.updateService());
                setService(await api.serviceState());
              } catch (e) { shell.fail(e); }
            }}>Update</button>
          )}
          <Switch on={service.enabled} label={service.label} set={async (v) => {
            try {
              shell.toast(await api.setService(v));
              setService(await api.serviceState());
            } catch (e) { shell.fail(e); }
          }} />
        </Row>
      )}
      <Row label={integrationLabel}>
        {snap.integrationInstalled
          ? <button className="btn small" onClick={() => api.setIntegration(false).then(shell.toast, shell.fail)}>Remove</button>
          : <button className="btn small primary" title="Adds “Send with RemoteSync” to files and folders"
              onClick={() => api.setIntegration(true).then(shell.toast, shell.fail)}>Install</button>}
      </Row>
      {cliTool?.available && (
        <Row label="Command Line" hint={cliTool.stale ? "The man pages of this version require linking." : "Completions and man pages."}>
          {cliTool.stale && <button className="btn small primary" onClick={() => cli(true)}>Update</button>}
          {cliTool.installed
            ? <button className="btn small" onClick={() => cli(false)}>Remove</button>
            : <button className="btn small primary" onClick={() => cli(true)}>Install</button>}
        </Row>
      )}
    </Page>
  );
}
