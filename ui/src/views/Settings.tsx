// The Settings tab: your profile (which opens Account), then the sections,
// each a page of its own.

import { Fragment, useEffect, useState, type ReactNode } from "react";
import {
  ArrowLeftIcon, BellIcon, BuildingsIcon, CaretRightIcon, ChatCircleIcon, DotsThreeIcon, FolderSimpleIcon, GearSixIcon, InfoIcon, MonitorIcon, MouseIcon, PhoneIcon, ShareNetworkIcon, TerminalWindowIcon, TrashIcon, WifiHighIcon,
} from "@phosphor-icons/react";
import { api, isMac } from "../api";
import type { Shell } from "../App";
import type { CallDevices, CliToolState, Desk, LoginScreenState, NotificationSettings, Org, OrgRole, ServiceState, Settings, Transport } from "../types";
import { conversations } from "../lib/convos";
import { mutedUntil } from "../components/Modal";
import { AdminBadge, isOwner } from "../components/AdminBadge";
import { Avatar } from "../components/Avatar";
import { CollaboratorAccess } from "../components/CollaboratorAccess";
import { Seg, Switch } from "../components/Bits";
import { ScreenLayout, deskLabel } from "../components/ScreenLayout";
import { TextDialog } from "../components/Modal";
import { Menu } from "../components/Menu";
import { CallDeviceLists } from "../components/CallDevices";
import { CameraTest } from "../components/CameraTest";
import { meter } from "../lib/callDevices";
import { UpdatesSection } from "../components/UpdatesSection";
import { bytes, plural } from "../lib/format";
import { PrivacySheet } from "../components/PrivacyNotice";
import { setNoticeSeen } from "../lib/notice";
import { DndDialog, useUntil } from "../components/Dnd";
import { busyUntil, clock } from "../lib/presence";
import { ACCENTS, setAccent, setTheme, storedAccent, storedTheme, type Theme } from "../lib/prefs";

export type SettingsPage = "account" | `org:${number}` | "general" | "notifications" | "calls" | "chat" | "network" | "remote" | "desktop" | "input" | "folders" | "managed" | "about";
const REPO = "https://github.com/sunipkm/remotesync";

export function SettingsList({ shell, current }: { shell: Shell; current: SettingsPage | null }) {
  const { snap } = shell;
  const a = snap.account;
  const online = a.status === "online";
  const sections: [SettingsPage, string, string, ReactNode][] = [
    ["general", "General", "Name, downloads, theme", <GearSixIcon size={18} />],
    ["notifications", "Notifications", notificationsSummary(snap.settings.notifications), <BellIcon size={18} />],
    ...(snap.calls ? [["calls", "Calls", "Microphone, speakers, camera", <PhoneIcon size={18} />] as [SettingsPage, string, string, ReactNode]] : []),
    ["chat", "Chat", "Read receipts, history", <ChatCircleIcon size={18} />],
    ["network", "Network", "Port, connection", <WifiHighIcon size={18} />],
    ["remote", "Remote Access", "Control, SSH and tunnels", <ShareNetworkIcon size={18} />],
    // Macs only view for now.
    ...(snap.remoteDesktop ? [["desktop", "Remote Desktop", "Control, bitrates, frame rate", <MonitorIcon size={18} />] as [SettingsPage, string, string, ReactNode]] : []),
    ["input", "Keyboard and Mouse", "Shared with your devices", <MouseIcon size={18} />],
    ["folders", "Shared Folders", plural(snap.settings.shares.length, "folder") + " shared", <FolderSimpleIcon size={18} />],
    ...(a.id !== null && isOwner(a, Number(a.id)) ? [["managed", "Managed Devices", plural(a.managed.length, "device"), <TerminalWindowIcon size={18} />] as [SettingsPage, string, string, ReactNode]] : []),
    ["about", "About", "Version, server", <InfoIcon size={18} />],
  ];
  return (
    <>
      <div className="list-top" data-tauri-drag-region><h1>Settings</h1></div>
      <div className="list-scroll">
        <div className={`profile-card ${current === "account" || current?.startsWith("org:") ? "sel" : ""}`}
          onClick={() => shell.open({ kind: "settings", page: "account" })}>
          <Avatar id={a.id} login={a.login ?? "?"} online={online} size={52} />
          <div className="grow">
            <div style={{ fontWeight: 600 }}>{a.name ?? (a.login ? `@${a.login}` : snap.me.name)}</div>
            <div className="faint truncate">@{a.login} · {online ? "online" : a.status === "connecting" ? "connecting" : "offline"} · {a.server?.replace(/^https?:\/\//, "")}</div>
          </div>
          <CaretRightIcon size={15} color="var(--faint)" />
        </div>
        {sections.map(([id, label, desc, icon]) => (
          <div key={id} className={`set clickable ${current === id ? "sel" : ""}`} style={current === id ? { background: "var(--accent-soft)" } : undefined}
            onClick={() => shell.open({ kind: "settings", page: id })}>
            <span className="ico">{icon}</span>
            <div className="lbl"><div style={{ fontWeight: 500 }}>{label}</div><div className="faint">{desc}</div></div>
            <CaretRightIcon size={15} color="var(--faint)" />
          </div>
        ))}
      </div>
    </>
  );
}

/** A page's frame: ← (one column), its title, and Save/Revert while edited. */
function Page({ shell, title, children, edit }: { shell: Shell; title: string; children: ReactNode; edit?: ReturnType<typeof useDraft> }) {
  return (
    <div className="main-col">
      <div className="pane-head" data-tauri-drag-region>
        {shell.columns === "one" && <button className="btn round" title="Back" aria-label="Back" onClick={shell.back}><ArrowLeftIcon size={17} /></button>}
        <h2>{title}</h2>
        {edit?.dirty && (
          <div className="save-bar">
            <button className="btn" disabled={edit.saving} onClick={edit.revert}>Revert</button>
            <button className="btn primary" disabled={!edit.valid || edit.saving} onClick={edit.save}>{edit.saving ? "Saving…" : "Save"}</button>
          </div>
        )}
      </div>
      <div className="info-scroll" style={{ paddingBottom: 18 }}>{children}</div>
    </div>
  );
}

/** Settings edited on a page: saved together, and asked about on leaving. */
function useDraft(shell: Shell, valid: (s: Settings) => boolean = () => true) {
  const { snap } = shell;
  const [s, setS] = useState<Settings>(snap.settings);
  const [saving, setSaving] = useState(false);
  const dirty = JSON.stringify(s) !== JSON.stringify(snap.settings);
  useEffect(() => {
    shell.setLeaveGuard(dirty ? () => api.confirm("Changes to settings have not been saved.", "Discard changes?", "Discard") : null);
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
  return {
    s, dirty, saving, valid: valid(s), save,
    set: <K extends keyof Settings>(k: K, v: Settings[K]) => setS({ ...s, [k]: v }),
    revert: () => setS(snap.settings),
    setAll: setS,
  };
}

const Row = ({ label, children, hint }: { label: ReactNode; children: ReactNode; hint?: ReactNode }) => (
  <>
    <div className="set"><div className="lbl">{label}</div>{children}</div>
    {hint && <div className="hint" style={{ marginTop: -6 }}>{hint}</div>}
  </>
);

export function SettingsPageView({ shell, page }: { shell: Shell; page: SettingsPage }) {
  if (page.startsWith("org:")) return <Organization shell={shell} id={Number(page.slice(4))} />;
  switch (page) {
    case "general": return <General shell={shell} />;
    case "account": return <Account shell={shell} />;
    case "notifications": return <Notifications shell={shell} />;
    case "calls": return <Calls shell={shell} />;
    case "chat": return <Chat shell={shell} />;
    case "network": return <Network shell={shell} />;
    case "remote": return <RemoteAccess shell={shell} />;
    case "desktop": return <RemoteDesktop shell={shell} />;
    case "input": return <KeyboardMouse shell={shell} />;
    case "folders": return <Folders shell={shell} />;
    case "managed": return <ManagedDevices shell={shell} />;
    case "about": return <About shell={shell} />;
  }
}

/** To an admin: every managed device on the server, as name@sponsor. */
function ManagedDevices({ shell }: { shell: Shell }) {
  const list = shell.snap.account.managed;
  return (
    <Page shell={shell} title="Managed Devices">
      {list.length === 0 ? <div className="hint">None</div> : list.map((d) => (
        <div key={d.key} className="set clickable" onClick={() => shell.open({ kind: "managedCaps", key: d.key })}>
          <TerminalWindowIcon size={18} />
          <div className="lbl">{d.name}<span className="faint">@{d.sponsor}</span></div>
          <div className="val">{d.online ? "Online" : "Offline"}</div>
          <CaretRightIcon size={15} color="var(--faint)" />
        </div>
      ))}
    </Page>
  );
}

function General({ shell }: { shell: Shell }) {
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

/** Do not disturb: when it ends and why, and turning it on or off. */
function DndRow({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const until = busyUntil(a);
  useUntil(until);
  const [ask, setAsk] = useState(false);
  return (
    <Row label="Do Not Disturb" hint={until ? `Until ${clock(until)}${a.busyReason ? ` · ${a.busyReason}` : ""}` : undefined}>
      {until
        ? <button className="btn" onClick={() => api.account.setBusy(null, null).catch(shell.fail)}>Disable</button>
        : <button className="btn" onClick={() => setAsk(true)}>Enable…</button>}
      {ask && <DndDialog shell={shell} close={() => setAsk(false)} />}
    </Row>
  );
}

/** The display name: set here, shown to collaborators and organizations
 *  with the username. Saved on its own (the account server keeps it). */
function DisplayName({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const [text, setText] = useState(a.displayName ?? "");
  const [saving, setSaving] = useState(false);
  const changed = text.trim() !== (a.displayName ?? "");
  const save = async () => {
    if (!changed || saving) return;
    setSaving(true);
    try {
      await api.account.setName(text.trim() || null);
      shell.toast(text.trim() ? `Display name set to ${text.trim()}` : "Display name cleared");
    } catch (e) { shell.fail(e); }
    setSaving(false);
  };
  const fallback = a.githubName ? `the GitHub name, ${a.githubName},` : `the username, @${a.login},`;
  return (
    <>
      <div className="set col">
        <div className="lbl">Display Name</div>
        <div className="hstack">
          <input value={text} className="grow" maxLength={64} placeholder={a.githubName ?? (a.login ? `@${a.login}` : "")} aria-label="Display Name"
            onChange={(e) => setText(e.target.value)} onKeyDown={(e) => { if (e.key === "Enter") save(); }} />
          {changed && <button className="btn primary" disabled={saving} onClick={save}>{saving ? "Saving…" : "Save"}</button>}
        </div>
      </div>
      <div className="hint" style={{ marginTop: -6 }}>Shown to collaborators and organization members with the username. When empty, {fallback} is shown.</div>
    </>
  );
}

/** The away times offered (minutes). */
const AWAY = [2, 5, 10, 15, 30];

function Account({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const run = async (f: () => Promise<unknown>, done?: string) => {
    try { await f(); if (done) shell.toast(done); } catch (e) { shell.fail(e); }
  };
  return (
    <Page shell={shell} title="Account">
      <div className="prow">
        <Avatar id={a.id} login={a.login ?? "?"} online={a.status === "online"} size={46} />
        <div className="body">
          <div className="t"><span className="nm">{a.name ?? `@${a.login}`}</span>{a.id !== null && (isOwner(a, Number(a.id)) || a.orgs.some((o) => o.admin)) && <AdminBadge />}</div>
          <div className="s">{a.name ? `@${a.login} · ` : ""}{a.server?.replace(/^https?:\/\//, "")}{a.org ? ` · ${a.org}` : ""}
            {a.status === "connecting" ? " · connecting…" : a.status === "offline" ? " · server unreachable, retrying" : ""}</div>
        </div>
      </div>
      <div className="sect">Profile</div>
      {a.names && <DisplayName shell={shell} />}
      {a.dnd && <DndRow shell={shell} />}
      {a.awayMinutes != null && (
        <Row label="Away after">
          <Seg value={a.awayMinutes} label="Away after"
            options={AWAY.map((m) => [m, `${m} min`] as [number, string])}
            set={(m) => run(() => api.account.setAwayMinutes(m))} />
        </Row>
      )}
      {a.orgs.length > 0 && <>
        <div className="sect">Organizations</div>
        {a.orgs.map((o) => (
          <div key={o.id} className="set clickable" onClick={() => shell.open({ kind: "settings", page: `org:${o.id}` })}>
            <span className="ico"><BuildingsIcon size={18} /></span>
            <div className="lbl"><div style={{ fontWeight: 500 }}>{o.login}</div><div className="faint">{o.admin ? "Admin" : o.inviter ? "Inviter" : "Member"}</div></div>
            <CaretRightIcon size={15} color="var(--faint)" />
          </div>
        ))}
      </>}
      {a.owners.length > 0 && <>
        <div className="sect">Server Owners</div>
        {a.owners.map((x) => {
          const known = a.contacts.some((c) => c.accountId === x.accountId) || a.invitesOut.some((c) => c.accountId === x.accountId) || String(x.accountId) === a.id;
          return (
            <div key={x.accountId} className="prow">
              <Avatar id={String(x.accountId)} login={x.login} size={32} />
              <div className="body"><div className="t"><span className="nm">@{x.login}</span></div></div>
              {!known && (
                <div className="acts-r">
                  <button className="btn small" onClick={() => run(() => api.account.addCollaborator(x.login), `Invitation sent to @${x.login}`)}>Add Collaborator</button>
                </div>
              )}
            </div>
          );
        })}
      </>}
      <div style={{ padding: "8px 16px" }}>
        <button className="btn big danger" onClick={async () => {
          if (await api.confirm("This device disconnects from the account. The account's other devices and collaborators cannot reach it until it signs in again.", "Sign out?", "Sign Out"))
            run(() => api.account.signOut());
        }}>Sign Out</button>
      </div>
    </Page>
  );
}

/** One of the account's organizations (from the account page): an Admin
 *  changes its settings and roles here. */
function Organization({ shell, id }: { shell: Shell; id: number }) {
  const orgs = shell.snap.account.orgs.filter((o) => o.id === id);
  const [appoint, setAppoint] = useState<{ org: Org; role: OrgRole } | null>(null);
  const run = async (f: () => Promise<unknown>, done: string) => {
    try { await f(); shell.toast(done); } catch (e) { shell.fail(e); }
  };
  const set = (o: Org, change: Partial<Org["settings"]>) =>
    run(() => api.account.setOrgSettings(o.id, { ...o.settings, ...change }), `${o.login} updated`);
  /** Appoints a member, found by login in the directory. */
  const appointMember = async (o: Org, role: OrgRole, login: string) => {
    const name = login.replace(/^@/, "");
    try {
      const page = await api.account.directory(o.id, name, 0);
      const m = page.members.find((x) => x.login.toLowerCase() === name.toLowerCase());
      if (!m) throw new Error(`No member @${name} of ${o.login} has signed in`);
      await api.account.setRole(o.id, m.accountId, role);
      shell.toast(`@${m.login} is now ${role === "admin" ? "an Admin" : "an Inviter"} of ${o.login}`);
    } catch (e) { shell.fail(e); }
  };
  const roleOf = (o: Org) => o.admin ? "Admin" : o.inviter ? "Inviter" : "Member";
  const shown = (v: boolean, yes: string, no: string) => <div className="val">{v ? yes : no}</div>;
  return (
    <Page shell={shell} title={orgs[0]?.login ?? "Organization"}>
      {orgs.length === 0 && <div className="empty">This account is no longer a member of this organization.</div>}
      {orgs.map((o) => (
        <div key={o.id}>
          <div className="sect">Settings</div>
          <Row label="Your Role"><div className="val">{roleOf(o)}</div></Row>
          <Row label="Direct Messages" hint={o.admin ? "Whether members message each other without being collaborators first." : undefined}>
            {o.admin
              ? <Seg value={o.settings.directMessages ? "on" : "invitation"} label="Direct messages"
                  options={[["on", "On"], ["invitation", "By Invitation"]]}
                  set={(v) => set(o, { directMessages: v === "on" })} />
              : shown(o.settings.directMessages, "On", "By invitation")}
          </Row>
          <Row label="Who Sees the Directory">
            {o.admin
              ? <Seg value={o.settings.directoryForAdmins ? "admins" : "members"} label="Who sees the directory"
                  options={[["members", "Members"], ["admins", "Admins"]]}
                  set={(v) => set(o, { directoryForAdmins: v === "admins" })} />
              : shown(o.settings.directoryForAdmins, "Admins", "Members")}
          </Row>
          {o.invites && (
            <Row label="Invitations" hint={o.admin ? "Vetted: a member's invitation waits for an Admin or Inviter to approve it. Open: it is sent at once." : undefined}>
              {o.admin
                ? <Seg value={o.settings.vetted ? "vetted" : "open"} label="Invitations"
                    options={[["vetted", "Vetted"], ["open", "Open"]]}
                    set={(v) => set(o, { vetted: v === "vetted" })} />
                : shown(o.settings.vetted, "Vetted", "Open")}
            </Row>
          )}
          {o.admin && <>
            <div className="sect">Admins and Inviters</div>
            {o.staff.map((m) => (
              <div key={m.accountId} className="prow">
                <Avatar id={String(m.accountId)} login={m.login} size={32} />
                <div className="body">
                  <div className="t"><span className="nm">@{m.login}</span></div>
                  <div className="s">{m.admin ? "Admin" : "Inviter"}</div>
                </div>
                {String(m.accountId) !== shell.snap.account.id && (
                  <div className="acts-r">
                    <Menu label={`Role of @${m.login}`} button={<DotsThreeIcon size={18} />} items={[
                      m.admin
                        ? { label: "Make Inviter", onClick: () => run(() => api.account.setRole(o.id, m.accountId, "inviter"), `@${m.login} is now an Inviter`) }
                        : { label: "Make Admin", onClick: () => run(() => api.account.setRole(o.id, m.accountId, "admin"), `@${m.login} is now an Admin`) },
                      { label: "Remove Role", danger: true, onClick: () => run(() => api.account.setRole(o.id, m.accountId, null), `@${m.login} no longer has a role`) },
                    ]} />
                  </div>
                )}
              </div>
            ))}
            <div className="hint">The organization's owners on GitHub are always Admins.</div>
            <div style={{ padding: "0 16px 8px", display: "flex", gap: 8 }}>
              <button className="btn small" onClick={() => setAppoint({ org: o, role: "admin" })}>Add Admin…</button>
              <button className="btn small" onClick={() => setAppoint({ org: o, role: "inviter" })}>Add Inviter…</button>
            </div>
          </>}
        </div>
      ))}
      {appoint && (
        <TextDialog title={appoint.role === "admin" ? `Add an Admin of ${appoint.org.login}` : `Add an Inviter of ${appoint.org.login}`}
          label="GitHub username of a member who has signed in" initial="" okLabel="Add"
          validate={(t) => (/^@?[A-Za-z0-9-]{1,39}$/.test(t) ? null : "A GitHub username consists of letters, digits and dashes.")}
          onClose={() => setAppoint(null)}
          onOk={(login) => { const { org, role } = appoint; setAppoint(null); appointMember(org, role, login); }} />
      )}
    </Page>
  );
}

function ChatStorage() {
  const [use, setUse] = useState<{ messages: number; attachments: number } | null>(null);
  const [error, setError] = useState(false);
  useEffect(() => { api.chatStorage().then(setUse).catch(() => setError(true)); }, []);
  if (!use && !error) return null;
  return (
    <Row label="Space Used" hint={use ? `Messages ${bytes(use.messages)} · received attachments ${bytes(use.attachments)}` : undefined}>
      <div className="val">{use ? bytes(use.messages + use.attachments) : "Could not be measured"}</div>
    </Row>
  );
}

/** The Notifications card's line: on or off, and what stays when off. */
function notificationsSummary(n: NotificationSettings): string {
  if (!n.enabled) return "Off · calls, file offers and new devices only";
  const parts = ["On", ...(n.sound ? [] : ["sound off"]), ...(n.ring ? [] : ["calls do not ring here"])];
  return parts.join(" · ");
}

function Notifications({ shell }: { shell: Shell }) {
  const d = useDraft(shell);
  const n = d.s.notifications;
  const set = (key: keyof NotificationSettings) => (v: boolean) => d.set("notifications", { ...n, [key]: v });
  const sw = (key: keyof NotificationSettings, label: string, hint?: string) => (
    <Row label={label} hint={hint}>
      <Switch on={n[key]} set={set(key)} label={label} />
    </Row>
  );
  const { snap } = shell;
  const orgs = snap.account.orgs;
  const names = new Map(conversations(snap).map((c) => [c.key, c.name]));
  const muted = Object.entries(snap.muted ?? {});
  return (
    <Page shell={shell} title="Notifications" edit={d}>
      <div className="sect">On This Device</div>
      {sw("enabled", "Notifications", "When disabled, only calls, file offers and new devices on the account notify.")}
      {sw("showText", "Show Message Text", "When disabled, notifications show the sender without the message text.")}
      {sw("sound", "Sound", "Notifications play the system's notification sound.")}
      {sw("inFront", "When the App Is in Front", "System notifications are also shown while the window is in front.")}
      <div className="sect">Messages</div>
      {sw("people", "People")}
      {sw("myDevices", "My Devices")}
      {muted.length > 0 && <>
        <div className="sect">Muted Chats</div>
        {muted.map(([key, until]) => (
          <Row key={key} label={names.get(key) ?? key} hint={mutedUntil(until)}>
            <button className="btn small" onClick={() => api.mute(key, null).catch(shell.fail)}>Unmute</button>
          </Row>
        ))}
      </>}
      <div className="sect">Calls</div>
      {sw("ring", "Ring on This Device", "When disabled, calls ring only the account's other devices.")}
      <div className="sect">Files</div>
      {sw("transfers", "Finished Transfers", "File offers always notify. They expire after two minutes.")}
      <div className="sect">People and Organizations</div>
      {sw("collaboratorRequests", "Collaborator Requests")}
      {/* Approvers: an organization's Admins and Inviters, or the server's Owners. */}
      {(orgs.some((o) => o.admin || o.inviter) || (snap.account.id !== null && isOwner(snap.account, Number(snap.account.id))))
        && sw("invitationsToApprove", "Invitations to Approve")}
      {orgs.length > 0 && sw("invitationDecisions", "Decisions on Invitation Requests")}
      <div className="sect">Security</div>
      <div className="hint">Devices waiting to join the account and new sign-ins always notify.</div>
    </Page>
  );
}

/** What calls use on this device, and tests of the microphone and the camera. */
function Calls({ shell }: { shell: Shell }) {
  const [devices, setDevices] = useState<CallDevices | null>(null);
  const [testing, setTesting] = useState(false);
  const [level, setLevel] = useState(0);
  // Devices come and go while the page is open.
  useEffect(() => {
    let gone = false;
    const load = () => { api.calls.devices().then((d) => { if (!gone) setDevices(d); }).catch(() => {}); };
    load();
    const t = setInterval(load, 3000);
    return () => { gone = true; clearInterval(t); };
  }, []);
  // The microphone closes with the page, and after half a minute.
  useEffect(() => {
    if (!testing) return;
    api.calls.testMicrophone(setLevel).catch((e) => { shell.fail(e); setTesting(false); });
    const t = setTimeout(() => setTesting(false), 30000);
    return () => { clearTimeout(t); setLevel(0); api.calls.stopTest().catch(() => {}); };
  }, [testing]); // eslint-disable-line react-hooks/exhaustive-deps
  const none = devices !== null && devices.microphones.length === 0;
  return (
    <Page shell={shell} title="Calls">
      {devices && (
        <CallDeviceLists choice={shell.snap.calls ?? {}} devices={devices} fail={shell.fail}
          row={(label, control, kind) => (
            <Fragment key={kind}>
              <Row label={label} hint={devices[({ microphone: "microphones", speakers: "speakers", camera: "cameras" } as const)[kind]].length === 0 ? "No device is connected." : undefined}>{control}</Row>
              {kind === "microphone" && (
                <Row label="Microphone Test" hint="The bar shows the level of the microphone.">
                  {testing && <div className="call-meter" role="meter" aria-label="Microphone Level" aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(meter(level) * 100)}>
                    <div style={{ width: `${meter(level) * 100}%` }} />
                  </div>}
                  <button className="btn" disabled={none && !testing} onClick={() => setTesting(!testing)}>{testing ? "Stop" : "Test"}</button>
                </Row>
              )}
              {kind === "camera" && (
                <CameraTest none={devices.cameras.length === 0} fail={shell.fail}
                  row={(button) => <Row label="Camera Test" hint="The picture is shown on this device only.">{button}</Row>} />
              )}
            </Fragment>
          )} />
      )}
      <div className="hint">While a chosen device is not connected, calls use the system's default.</div>
    </Page>
  );
}

function Chat({ shell }: { shell: Shell }) {
  const d = useDraft(shell);
  return (
    <Page shell={shell} title="Chat" edit={d}>
      <Row label="Read Receipts">
        <Switch on={d.s.readReceipts} set={(v) => d.set("readReceipts", v)} label="Read Receipts" />
      </Row>
      <Row label="Keep messages" hint="Older messages are deleted on this device only.">
        <select value={d.s.chatKeepDays} aria-label="Keep messages" onChange={(e) => d.set("chatKeepDays", Number(e.target.value))}>
          <option value={0}>Forever</option>
          <option value={365}>1 year</option>
          <option value={90}>90 days</option>
          <option value={30}>30 days</option>
        </select>
      </Row>
      <ChatStorage />
    </Page>
  );
}

/** New Desk…: an empty desk, named, then arranged in the Arrange window. */
function NewDesk({ shell }: { shell: Shell }) {
  const [open, setOpen] = useState(false);
  const desks = shell.snap.keyboardMouse.desks ?? [];
  const taken = (name: string) =>
    desks.some((d) => d.name.toLowerCase() === name.toLowerCase()) ? "A desk with this name exists" : null;
  return (
    <>
      <button className="btn" onClick={() => setOpen(true)}>New Desk…</button>
      {open && (
        <TextDialog title="New Desk" label="Name" initial="" okLabel="Create" validate={taken}
          onOk={(t) => { setOpen(false); api.newDesk(t).then((id) => api.openArrangeWindow(id)).catch(shell.fail); }}
          onClose={() => setOpen(false)} />
      )}
    </>
  );
}

/** The desks: each one's state, and choosing, naming and deleting them
 *  (on all of a desk's devices). */
function Desks({ shell }: { shell: Shell }) {
  const desks = shell.snap.keyboardMouse.desks ?? [];
  const [dialog, setDialog] = useState<{ kind: "rename"; desk: Desk } | null>(null);
  const label = (d: Desk) => deskLabel(d, shell.snap.peers);
  const taken = (name: string, except?: string) =>
    desks.some((d) => d.id !== except && d.name.toLowerCase() === name.toLowerCase()) ? "A desk with this name exists" : null;
  if (!desks.length) return null;
  const remove = async (d: Desk) => {
    if (await api.confirm(`${label(d)} is deleted on all its devices.`, "Delete Desk?", "Delete")) {
      api.deleteDesk(d.id).catch(shell.fail);
    }
  };
  return (
    <>
      <div className="sect">Desks</div>
      {shell.snap.keyboardMouse.desksDisconnected && (
        <div className="hint">Disconnected until a device of another desk connects or the network changes.</div>
      )}
      {desks.map((d) => (
        <div key={d.id} className="set">
          <div className="lbl truncate">{label(d)}</div>
          <div className="desk-actions">
            {d.active
              ? <>
                  <span className="desk-tag">In Use</span>
                  <button className="btn small" onClick={() => api.disconnectDesks().catch(shell.fail)}>Disconnect</button>
                </>
              : <button className="btn small" disabled={!d.available} title={d.available ? undefined : "Not all of its devices are reachable"}
                  onClick={() => api.useDesk(d.id).catch(shell.fail)}>Use</button>}
            <Menu label={`More for ${label(d)}`} button={<DotsThreeIcon size={18} />} items={[
              { label: "Arrange…", onClick: () => api.openArrangeWindow(d.id).catch(shell.fail) },
              { label: "Rename…", onClick: () => setDialog({ kind: "rename", desk: d }) },
              { label: "Delete", onClick: () => { remove(d); }, danger: true },
            ]} />
          </div>
        </div>
      ))}
      {dialog?.kind === "rename" && (
        <TextDialog title="Rename Desk" label="Name" initial={dialog.desk.name} okLabel="Rename"
          validate={(t) => taken(t, dialog.desk.id)}
          onOk={(t) => { const id = dialog.desk.id; setDialog(null); api.renameDesk(id, t).catch(shell.fail); }}
          onClose={() => setDialog(null)} />
      )}
    </>
  );
}

/** Keyboard and mouse sharing: whether others may use this computer, and
 *  how scrolling goes to them. Where each device is: on its own page. */
function KeyboardMouse({ shell }: { shell: Shell }) {
  const km = shell.snap.keyboardMouse;
  const st = km.status;
  const set = (allow: boolean, mouse: boolean, trackpad: boolean) => api.setKeyboardMouse(allow, mouse, trackpad).catch(shell.fail);
  return (
    <Page shell={shell} title="Keyboard and Mouse">
      {st.unavailable && <div className="hint">{st.unavailable}</div>}
      {!st.unavailable && (
        <ScreenLayout snap={shell.snap} fail={shell.fail} popOut={() => api.openArrangeWindow().catch(shell.fail)}
          actions={<NewDesk shell={shell} />} readOnly />
      )}
      {!st.unavailable && <Desks shell={shell} />}
      <Row label="Allow control from the account's devices" hint={st.controlledBy ? "Changeable only on this computer." : undefined}>
        <Switch on={km.allowControl} disabled={!!st.controlledBy} label="Allow control from the account's devices"
          set={(v) => set(v, km.naturalScrollingMouse, km.naturalScrollingTrackpad)} />
      </Row>
      <Row label="Keep screens on while this desk is in use">
        <Switch on={km.keepScreensOn ?? true} set={(v) => api.setKeepScreensOn(v).catch(shell.fail)} label="Keep screens on while this desk is in use" />
      </Row>
      <div className="sect">Natural Scrolling on Other Devices</div>
      <Row label="Mouse">
        <Switch on={km.naturalScrollingMouse} set={(v) => set(km.allowControl, v, km.naturalScrollingTrackpad)} label="Natural scrolling, mouse" />
      </Row>
      <Row label="Trackpad" hint={isMac ? undefined : /Win/.test(navigator.platform) ? "Functions as mouse." : "Functions as mouse."}>
        <Switch on={km.naturalScrollingTrackpad} set={(v) => set(km.allowControl, km.naturalScrollingMouse, v)} label="Natural scrolling, trackpad" />
      </Row>
      {!st.unavailable && (!st.canCapture || !st.canInject) && (
        <Row label="Permission" hint={!st.canCapture
          ? (isMac ? "Requires Accessibility and Input Monitoring, and a restart of RemoteSync." : "Permits RemoteSync to capture input. Requested once.")
          : (isMac ? "Requires Accessibility, and a restart of RemoteSync." : "Permits RemoteSync to control this computer. Requested once.")}>
          <button className="btn" onClick={() => api.requestInputAccess().catch(shell.fail)}>Allow…</button>
        </Row>
      )}
    </Page>
  );
}

function Network({ shell }: { shell: Shell }) {
  const portOk = (p: number) => Number.isInteger(p) && p >= 1 && p <= 65535;
  const d = useDraft(shell, (s) => portOk(s.port));
  return (
    <Page shell={shell} title="Network" edit={d}>
      <Row label="Port" hint={portOk(d.s.port) ? "Takes effect after a restart." : "A number from 1 to 65535."}>
        <input value={Number.isFinite(d.s.port) && d.s.port > 0 ? d.s.port : ""} style={{ width: 96 }} inputMode="numeric"
          className={portOk(d.s.port) ? "" : "invalid"} aria-label="Port"
          onChange={(e) => d.set("port", Number(e.target.value.replace(/\D/g, "").slice(0, 5)))} />
      </Row>
      <Row label="Local Connection">
        <Seg<Transport> value={d.s.transport} options={[["auto", "Automatic"], ["quic", "UDP only"], ["tcp", "TCP only"]]} label="Local Connection"
          set={(v) => d.set("transport", v)} />
      </Row>
      <Row label="Server">
        <div className="val">{shell.snap.account.status === "online" ? <><span className="ok">●</span> Connected</> : shell.snap.account.status === "connecting" ? "Connecting…" : "Unreachable"}</div>
      </Row>
    </Page>
  );
}

/** Other devices reaching this one: ssh and tunnels, collaborators, and
 *  the login screen. */
function RemoteAccess({ shell }: { shell: Shell }) {
  const t = shell.snap.tunnel;
  const [login, setLogin] = useState<LoginScreenState | null>(null);
  useEffect(() => { api.loginScreenState().then(setLogin).catch(() => setLogin(null)); }, []);
  return (
    <Page shell={shell} title="Remote Access">
      <div className="sect">SSH and Tunnels</div>
      <Row label="SSH and Tunnels" hint={t.allow ? undefined : "Permits your devices to access this device over SSH."}>
        <Switch on={t.allow} label="SSH and Tunnels" set={(v) => api.setTunnelAllow(v).catch(shell.fail)} />
      </Row>
      {t.allow && <>
        <Row label="Listening Ports" hint="Your devices may connect to services on these ports.">
          <PortList shell={shell} listen={false} now={t.connect} />
        </Row>
        <Row label="Incoming Ports" hint="Access services on a remote device bound to an incoming port.">
          <PortList shell={shell} listen now={t.listen} />
        </Row>
      </>}
      <Row label="SSH Entries" hint="Devices configured as SSH hosts with <name>.rs.internal.">
        <button className="btn" onClick={async () => {
          try { shell.toast(await api.writeSshConfig()); } catch (e) { shell.fail(e); }
        }}>Set Up</button>
      </Row>
      <CollaboratorAccess shell={shell} id={shell.snap.me.id} online />
      {login && (login.available || login.on) && <>
        <div className="sect">Login Screen</div>
          <Row label="Type at the login screen" hint={login.on && !login.mine
            ? `Enabled by ${login.owner}. Only ${login.owner} may disable it.`
            : "The account's other devices may type at the login screen before any user logs in."}>
            <Switch on={login.on} disabled={login.on && !login.mine} label="Type at the login screen" set={async (v) => {
              try {
                shell.toast(await api.setLoginScreen(v));
                setLogin(await api.loginScreenState());
              } catch (e) { shell.fail(e); }
            }} />
          </Row>
      </>}
    </Page>
  );
}

/** The bitrates offered, with the one set (in config.toml) if it's another. */
function bitrates(offered: number[], now: number, text: (kbps: number) => string): [number, string][] {
  const all = offered.includes(now) ? offered : [...offered, now].sort((a, b) => a - b);
  return all.map((k) => [k, text(k)]);
}

/** This screen, viewed and controlled from the account's other devices, and
 *  what this device asks of the ones it controls. */
function RemoteDesktop({ shell }: { shell: Shell }) {
  const r = shell.snap.remoteDesktop ?? { allow: true, lockOnDisconnect: true };
  const set = (allow: boolean, lock: boolean) => { api.setRemoteDesktop(allow, lock).catch(shell.fail); };
  const bitrate = (video: number, audio: number) => { api.setRemoteDesktopBitrates(video, audio).catch(shell.fail); };
  return (
    <Page shell={shell} title="Remote Desktop">
      <div className="sect">This Screen</div>
      <Row label="Allow Remote Desktop" hint="The account's other devices may view and control this screen.">
        <Switch on={r.allow} label="Allow Remote Desktop" set={(v) => set(v, r.lockOnDisconnect)} />
      </Row>
      {r.allow && (
        <Row label="Lock on Disconnect" hint="The screen locks when remote control ends.">
          <Switch on={r.lockOnDisconnect} label="Lock on Disconnect" set={(v) => set(r.allow, v)} />
        </Row>
      )}
      {r.allow && r.permitted === false && (
        <Row label="Permission" hint="Requires Screen Recording and Accessibility, and a restart of RemoteSync.">
          <button className="btn" onClick={() => api.requestRemoteDesktopAccess().catch(shell.fail)}>Allow…</button>
        </Row>
      )}
      {r.videoKbps !== undefined && r.audioKbps !== undefined && <>
        <div className="sect">Control of Other Devices</div>
        <Row label="Video Bitrate" hint="In Mbit/s. Takes effect with the next session.">
          <Seg<number> value={r.videoKbps} label="Video Bitrate" options={bitrates([5000, 10000, 20000, 50000], r.videoKbps, (k) => String(k / 1000))}
            set={(v) => bitrate(v, r.audioKbps ?? 128)} />
        </Row>
        {r.fps !== undefined && (
          <Row label="Frame Rate" hint="In frames per second. Takes effect with the next session.">
            <Seg<number> value={r.fps} label="Frame Rate" options={bitrates([30, 60, 120], r.fps, String)}
              set={(v) => api.setRemoteDesktopFrameRate(v).catch(shell.fail)} />
          </Row>
        )}
        <Row label="Sound Bitrate" hint="In kbit/s. Windows devices send uncompressed sound over direct connections.">
          <Seg<number> value={r.audioKbps} label="Sound Bitrate" options={bitrates([64, 128, 256], r.audioKbps, String)}
            set={(v) => bitrate(r.videoKbps ?? 20000, v)} />
        </Row>
      </>}
    </Page>
  );
}

/** A port list: None, Any, or ports and ranges ("22, 5432, 8000-8100",
 *  udp/53 for UDP), saved as it's set. */
function PortList({ shell, listen, now }: { shell: Shell; listen: boolean; now: string[] }) {
  const mode = now.length === 0 ? "none" : now.length === 1 && now[0] === "any" ? "any" : "list";
  const [chosen, setChosen] = useState<"none" | "any" | "list">(mode);
  const [text, setText] = useState(mode === "list" ? now.join(", ") : "");
  useEffect(() => {
    setChosen(mode);
    if (mode === "list") setText(now.join(", "));
  }, [mode, now.join(",")]); // eslint-disable-line react-hooks/exhaustive-deps
  const save = (v: string) => api.setTunnelPorts(listen, v).catch(shell.fail);
  return (
    <div className="vstack" style={{ gap: 6, alignItems: "flex-end" }}>
      <Seg<"none" | "any" | "list"> value={chosen} label={listen ? "Incoming Ports" : "Listening Ports"}
        options={[["none", "None"], ["any", "Any"], ["list", "Selection"]]}
        set={(v) => { setChosen(v); if (v !== "list") save(v); else if (text.trim()) save(text); }} />
      {chosen === "list" && (
        <input value={text} placeholder="22, 5432, 8000-8100" style={{ width: 200 }}
          aria-label={listen ? "Incoming Ports" : "Listening Ports"}
          onChange={(e) => setText(e.target.value)}
          onBlur={() => { if (text.trim()) save(text); }}
          onKeyDown={(e) => { if (e.key === "Enter") (e.target as HTMLInputElement).blur(); }} />
      )}
    </div>
  );
}

function Folders({ shell }: { shell: Shell }) {
  const d = useDraft(shell);
  const shares = d.s.shares;
  const add = async () => {
    try {
      const dir = await api.pickFolder();
      if (!dir) return;
      const base = dir.split(/[\\/]/).filter(Boolean).pop() ?? "Shared";
      let name = base;
      for (let n = 2; shares.some((x) => x.name === name); n++) name = `${base} ${n}`;
      d.set("shares", [...shares, { name, path: dir, writable: true }]);
    } catch (e) {
      shell.fail(e);
    }
  };
  const edit = (i: number, patch: Partial<Settings["shares"][number]>) => d.set("shares", shares.map((x, j) => (j === i ? { ...x, ...patch } : x)));
  return (
    <Page shell={shell} title="Shared Folders" edit={d}>
      <div className="hint" style={{ paddingTop: 12 }}>Shared with the account's devices only.</div>
      {shares.length === 0 && <div className="empty">No shared folders.</div>}
      {shares.map((sh, i) => (
        <div key={i} className="prow" style={{ alignItems: "flex-start" }}>
          <span className="set" style={{ padding: 0, minHeight: 0 }}><span className="ico"><FolderSimpleIcon size={18} /></span></span>
          <div className="body vstack" style={{ gap: 6 }}>
            <input value={sh.name} aria-label="Name shown to your other devices" onChange={(e) => edit(i, { name: e.target.value })} />
            <span className="faint mono truncate" title={sh.path}>{sh.path}</span>
            <label className="check faint"><input type="checkbox" checked={sh.writable} onChange={(e) => edit(i, { writable: e.target.checked })} />Writable: the account's other devices may add and change files</label>
          </div>
          <button className="btn round" title="Stop sharing" aria-label={`Stop sharing ${sh.name}`} onClick={() => d.set("shares", shares.filter((_, j) => j !== i))}>
            <TrashIcon size={15} />
          </button>
        </div>
      ))}
      <button className="add-row" onClick={add}><FolderSimpleIcon size={16} />Share a Folder…</button>
    </Page>
  );
}

/** The server's version line, as it said when this device last connected. */
function serverVersion(b: { version: string; commit: string; protocol: string } | null, online: boolean): string {
  if (!b) return online ? "Unknown" : "Not connected";
  const release = b.version ? `${b.version}${b.commit ? ` (${b.commit})` : ""} · ` : "";
  return `${release}protocol ${b.protocol}${online ? "" : " (when last connected)"}`;
}

function About({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const [notice, setNotice] = useState(false);
  return (
    <Page shell={shell} title="About">
      <UpdatesSection shell={shell} />
      <div className="set"><div className="lbl">Privacy & Security</div><div className="val"><button className="btn" onClick={() => setNotice(true)}>Show</button></div></div>
      {notice && <PrivacySheet system={snap.me.system} close={() => setNotice(false)} accept={() => { setNoticeSeen(); setNotice(false); }} />}
      <div className="sect">Server</div>
      <div className="set"><div className="lbl">Address</div><div className="val selectable">{snap.account.server?.replace(/^https?:\/\//, "") ?? "Not signed in"}</div></div>
      <div className="set"><div className="lbl">Version</div><div className="val selectable">{serverVersion(snap.account.serverBuild, snap.account.status === "online")}</div></div>
      <div className="sect">This Device</div>
      <div className="set col"><div className="lbl">Device ID</div><div className="mono selectable wrap-anywhere dim" style={{ fontSize: 11.5 }}>{snap.me.id}</div></div>
      <div className="set"><div className="lbl">Source Code</div><div className="val"><a onClick={() => { api.openUrl(REPO).catch(shell.fail); }}>{REPO.replace("https://", "")}</a></div></div>
      <div className="set"><div className="lbl">License</div><div className="val">MIT</div></div>
    </Page>
  );
}
