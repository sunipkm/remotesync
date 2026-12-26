// The Devices tab: this device, your other devices (signed in as you, or
// managed: enrolled with a key), and the keys that enroll managed devices (NAS
// boxes, servers, instruments). A device opens its page, which holds
// everything that can be done with it.

import { useEffect, useState, type ReactNode } from "react";
import { ArrowLeftIcon, ArrowsClockwiseIcon, CaretRightIcon, FolderSimpleIcon, MonitorIcon, PaperPlaneTiltIcon, PhoneIcon, PulseIcon, TerminalWindowIcon, VideoCameraIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Caps, Peer, Role } from "../types";
import { DevIcon, RoleBadge, SearchBox, Seg, matches } from "../components/Bits";
import { ConnTestSheet, DeviceStatus, useConnTest } from "../components/ConnTest";
import { SpeedButton } from "../components/SpeedTest";
import { canBrowse, canSendTo, canViewScreen } from "../components/DeviceActions";
import { Modal, TextDialog } from "../components/Modal";
import { plural } from "../lib/format";
import { count, isEmpty, normalize } from "../lib/caps";
import { CapsEditor } from "../components/CapsEditor";
import { CollaboratorAccess } from "../components/CollaboratorAccess";
import { CONNECTION } from "./Transfers";

/** Signed in with an enrollment key: it has capabilities (or this device may
 *  set them, or they could not be verified), and does not act for the account. */
const isManaged = (p: Peer) => !!(p.caps || p.capsEditable || p.capsUnverified);

/** "in 40 min", "in 5 h", "in 3 days", "never" (0). */
function expiry(ms: number): string {
  if (ms === 0) return "never expires";
  const min = Math.max(0, Math.round((ms - Date.now()) / 60e3));
  if (min < 60) return `expires in ${min} min`;
  if (min < 48 * 60) return `expires in ${Math.round(min / 60)} h`;
  return `expires in ${Math.round(min / 1440)} days`;
}

export function DevicesTab({ shell, current }: { shell: Shell; current: string | null }) {
  const { snap } = shell;
  const a = snap.account;
  const [q, setQ] = useState("");
  const [checking, setChecking] = useState(false);
  const [renamingMe, setRenamingMe] = useState(false);
  const [adding, setAdding] = useState(false);
  const own = snap.peers.filter((p) => !p.contact && matches(q, p.name, p.shortId));
  const meKey = a.devices.find((d) => d.isMe)?.key ?? null;
  const waiting = a.devices.filter((d) => d.pending && !d.isMe);
  const keys = a.keys.filter((k) => matches(q, k.label, k.fingerprint));
  const mine = own.filter((p) => !isManaged(p));
  const managed = own.filter(isManaged);
  const row = (p: Peer) => (
    <div key={p.id} className={`item ${current === p.id ? "sel" : ""}`} onClick={() => shell.open({ kind: "device", id: p.id })}>
      <DevIcon p={p} server={p.role !== "both"} />
      <div className="body">
        <div className="l1"><span className="nm">{p.name}</span>{!p.caps && <RoleBadge role={p.role} />}</div>
        <div className="l2"><DeviceStatus p={p} /></div>
      </div>
      <CaretRightIcon size={15} color="var(--faint)" />
      {/* A call to this one of your devices (one with someone at it). */}
      {!isManaged(p) && !p.cli && <>
        <button className="btn round" title="Voice Call" aria-label={`Voice call ${p.name}`} disabled={!p.online || shell.inCall}
          onClick={(e) => { e.stopPropagation(); shell.startCall([p.id], p.name); }}>
          <PhoneIcon size={16} />
        </button>
        <button className="btn round" title="Video Call" aria-label={`Video call ${p.name}`} disabled={!p.online || shell.inCall}
          onClick={(e) => { e.stopPropagation(); shell.startCall([p.id], p.name, true); }}>
          <VideoCameraIcon size={16} />
        </button>
      </>}
    </div>
  );

  const refresh = async () => {
    setChecking(true);
    try {
      const [ok, total] = await api.syncNow();
      shell.toast(total === 0 ? "No other devices" : `${ok} of ${plural(total, "device")} reachable`);
    } catch (e) {
      shell.fail(e);
    } finally {
      setChecking(false);
    }
  };

  return (
    <>
      <div className="list-top" data-tauri-drag-region>
        <SearchBox value={q} set={setQ} placeholder="Search devices" />
        <button className="btn round" disabled={checking} title="Refresh availability of your devices and collaborators." aria-label="Refresh" onClick={refresh}>
          {checking ? <span className="spinner" /> : <ArrowsClockwiseIcon size={16} />}
        </button>
      </div>
      <div className="list-scroll">
        {a.status === "offline" && <div className="hint" title={a.detail ?? ""}>Server unreachable. Local devices remain available.</div>}
        {a.status === "unverified" && (
          <div className="error" title={a.detail ?? ""}>
            The server could not prove it is the server this device signed in to, and is not trusted. Local devices remain available.
            Sign out and sign in again only if the server's database was replaced.
          </div>
        )}
        <div className="sect">This Device</div>
        <div className="prow">
          <DevIcon p={{ online: true, name: snap.me.name }} />
          <div className="body">
            <div className="t"><span className="nm">{snap.me.name}</span><RoleBadge role={snap.me.role} /></div>
            <div className="s">{snap.me.shortId} · port {snap.me.port}</div>
          </div>
          {meKey && <div className="acts-r"><button className="btn small" onClick={() => setRenamingMe(true)}>Rename</button></div>}
        </div>

        {waiting.length > 0 && <div className="sect">Waiting to Join · {waiting.length}</div>}
        {waiting.map((d) => (
          <div key={d.key} className="prow">
            <DevIcon p={{ online: d.online, name: d.name }} />
            <div className="body">
              <div className="t"><span className="nm">{d.name}</span></div>
              <div className="s">{d.shortId} · signed in with a GitHub code or token</div>
            </div>
            <div className="acts-r" style={{ display: "flex", gap: 6 }}>
              <button className="btn small primary" onClick={async () => {
                if (await api.confirm(`${d.name} (${d.shortId}) becomes one of your devices. It gains access to your files, keyboard and mouse. Approve it only if it is yours.`, `Approve ${d.name}?`, "Approve"))
                  api.account.approve(d.key).then(() => shell.toast(`Approved ${d.name}`), shell.fail);
              }}>Approve</button>
              <button className="btn small danger" onClick={() => {
                api.account.remove(d.key).then(() => shell.toast(`Removed ${d.name}`), shell.fail);
              }}>Remove</button>
            </div>
          </div>
        ))}

        <div className="sect">My Devices · {mine.length}</div>
        {mine.length === 0 && <div className="empty">{q ? `No device named “${q.trim()}”.` : `Other computers signed in as @${a.login} appear here.`}</div>}
        {mine.map(row)}

        {managed.length > 0 && <div className="sect">Managed Devices · {managed.length}</div>}
        {managed.map(row)}

        {keys.length > 0 && <div className="sect">Keys Waiting to Be Used · {keys.length}</div>}
        {keys.map((k) => (
          <div key={k.id} className="prow">
            <div className="devicon"><TerminalWindowIcon size={19} /></div>
            <div className="body">
              <div className="t"><span className="nm">{k.label}</span>{!k.caps && <RoleBadge role={k.role} />}</div>
              <div className="s"><span className="mono">{k.fingerprint}</span> · {expiry(k.expiresMs)}</div>
            </div>
            <div className="acts-r">
              <button className="btn small danger" onClick={async () => {
                if (await api.confirm(`No device will be able to sign in with ${k.label} (${k.fingerprint}).`, `Revoke ${k.label}?`, "Revoke"))
                  api.account.revokeKey(k.id).then(() => shell.toast(`Revoked ${k.label}`), shell.fail);
              }}>Revoke</button>
            </div>
          </div>
        ))}
        <button className="add-row" onClick={() => setAdding(true)}><TerminalWindowIcon size={16} />Add a Managed Device…</button>
        <div className="hint">Creates a one-time key that enrolls a managed device.</div>
      </div>
      {renamingMe && meKey && (
        <TextDialog title="Rename this device" label="Name" initial={snap.me.name} okLabel="Rename"
          validate={(t) => (t.length > 64 ? "64 characters at most" : null)}
          onClose={() => setRenamingMe(false)}
          onOk={(name) => {
            setRenamingMe(false);
            if (name !== snap.me.name) api.account.rename(meKey, name).then(() => shell.toast(`Renamed to ${name}`), shell.fail);
          }} />
      )}
      {adding && <AddCliDevice shell={shell} close={() => setAdding(false)} />}
    </>
  );
}

/** A device's page: its status, what it can do, and what can be done. */
export function DevicePage({ shell, id }: { shell: Shell; id: string }) {
  const p = shell.snap.peers.find((x) => x.id === id);
  if (!p) {
    return (
      <div className="main-col">
        <div className="pane-head">{shell.columns === "one" && <button className="btn round" aria-label="Back" onClick={shell.back}><ArrowLeftIcon size={17} /></button>}<h2>Device</h2></div>
        <div className="placeholder">This device is no longer on your account.</div>
      </div>
    );
  }
  return <DevicePageFor shell={shell} p={p} />;
}

/** Opens the viewer's window. Through the relay, the session is short:
 *  the user is told first. */
async function viewScreen(shell: Shell, p: Peer) {
  if (p.path === "relay" && !await api.confirm(
    `${p.name} is reachable only through the relay. Sessions through the relay are slower, and end after 5 minutes.`,
    "Control through the relay?",
    "Control",
  )) return;
  const login = shell.snap.account.login;
  api.viewScreen(p.id, login ? `${p.name}@${login}` : p.name).catch(shell.fail);
}

/** Whether `id`'s viewer's window is open or opening (it connects for a
 *  while before it shows). */
function useViewing(id: string): boolean {
  const [ids, setIds] = useState<string[]>([]);
  useEffect(() => {
    let off: (() => void) | undefined;
    api.onViewing(setIds).then((f) => { off = f; });
    api.viewing().then(setIds).catch(() => {});
    return () => { off?.(); };
  }, []);
  return ids.includes(id);
}

function DevicePageFor({ shell, p }: { shell: Shell; p: Peer }) {
  const test = useConnTest(shell, p);
  const viewing = useViewing(p.id);
  const [renaming, setRenaming] = useState(false);
  const key = p.key;
  const remove = async () => {
    if (!key) return;
    if (await api.confirm(`${p.name} will be signed out and lose access to your other devices.`, `Remove ${p.name}?`, "Remove"))
      api.account.remove(key).then(() => shell.toast(`Removed ${p.name}`), shell.fail);
  };
  const roleText: Record<Role, string> = { both: "Sends and receives", sender: "Sends only", receiver: "Receives only" };
  return (
    <div className="main-col">
      <div className="pane-head" data-tauri-drag-region>
        {shell.columns === "one" && <button className="btn round" title="Back" aria-label="Back" onClick={shell.back}><ArrowLeftIcon size={17} /></button>}
        <h2>{p.name}</h2>
      </div>
      <div className="info-scroll">
        <div className="hero">
          <DevIcon p={p} size={72} server={p.role !== "both"} />
          <div className="nm">{p.name}{!p.caps && <RoleBadge role={p.role} />}</div>
          <div className="faint"><DeviceStatus p={p} /></div>
          <div className="pill-acts">
            <button className="pill-act" disabled={!canSendTo(shell, p)} onClick={() => shell.pickAndSend({ device: p.id })}><PaperPlaneTiltIcon size={18} />Send</button>
            <button className="pill-act" disabled={!canBrowse(shell, p)} onClick={() => shell.browse(p.id)}><FolderSimpleIcon size={18} />Browse</button>
            {canViewScreen(shell, p) && (
              <button className="pill-act" disabled={!p.online || viewing} title={viewing ? "The window for this device is open, or opening" : undefined}
                onClick={() => { viewScreen(shell, p); }}><MonitorIcon size={18} />Control</button>
            )}
            <button className="pill-act" disabled={!p.online || test.running || test.left > 0} onClick={test.run}>
              {test.running ? <span className="spinner" /> : <PulseIcon size={18} />}{test.left > 0 && !test.running ? `${test.left} s` : "Test"}
            </button>
            {!p.contact && <SpeedButton shell={shell} p={p} />}
          </div>
        </div>
        <div className="sect">Device</div>
        {key ? (
          <div className="set clickable" onClick={() => setRenaming(true)}>
            <div className="lbl">Name</div>
            <div className="val">{p.name}</div>
            <CaretRightIcon size={15} color="var(--faint)" />
          </div>
        ) : (
          <div className="set"><div className="lbl">Name</div><div className="val">{p.name}</div></div>
        )}
        <div className="set"><div className="lbl">Status</div><div className="val"><DeviceStatus p={p} /></div></div>
        {!p.caps && <div className="set"><div className="lbl">Role</div><div className="val">{roleText[p.role]}</div></div>}
        {(p.caps || p.capsEditable || p.capsUnverified) && (
          <div className="set clickable" onClick={() => shell.open({ kind: "caps", id: p.id })}>
            <div className="lbl">Capabilities</div>
            <div className="val">{p.capsUnverified ? "Not verified" : p.caps ? count(p.caps) : "Not set"}</div>
            <CaretRightIcon size={15} color="var(--faint)" />
          </div>
        )}
        {p.caps?.manage && (
          <div className="set"><div className="lbl">Fleet</div>
            <div className="val">{shell.snap.peers.filter((x) => x.manager === p.name).length || "None"}</div></div>
        )}
        {p.manager && <div className="set"><div className="lbl">Manager</div><div className="val">{p.manager}</div></div>}
        <div className="set"><div className="lbl">Device ID</div><div className="val mono selectable">{p.shortId}</div></div>
        {!p.contact && !p.cli && <KeyboardMouseSection shell={shell} p={p} />}
        {!p.contact && !isManaged(p) && <CollaboratorAccess shell={shell} id={p.id} online={p.online} />}
      </div>
      {key && (
        <div className="actions-foot">
          <button className="btn danger" onClick={remove}>Remove from My Devices</button>
        </div>
      )}
      {test.result && <ConnTestSheet t={test.result} again={null} close={test.clear} />}
      {renaming && key && (
        <TextDialog title={`Rename ${p.name}`} label="Name" initial={p.name} okLabel="Rename"
          validate={(t) => (t.length > 64 ? "64 characters at most" : null)}
          onClose={() => setRenaming(false)}
          onOk={(name) => {
            setRenaming(false);
            if (name !== p.name) api.account.rename(key, name).then(() => shell.toast(`Renamed to ${name}`), shell.fail);
          }} />
      )}
    </div>
  );
}

/** Keyboard and mouse sharing with one of the account's other devices:
 *  its link, and the way to the arrangement (Settings → Keyboard and Mouse). */
function KeyboardMouseSection({ shell, p }: { shell: Shell; p: Peer }) {
  const km = shell.snap.keyboardMouse;
  const st = km.status;
  const placed = km.screens.some((s) => s.device === p.id);
  const link = st.links[p.id];
  const status =
    st.controlling === p.id ? "In use"
    : st.controlledBy === p.id ? "Using this computer"
    : !link || link.state === "offline" ? "Waiting"
    : link.state === "connected" ? CONNECTION[link.path] ?? link.path
    : link.state === "relayOnly" ? "Relay only"
    : link.state === "notLocal" ? "Not on this network"
    : link.why;
  return (
    <>
      <div className="sect">Keyboard and Mouse</div>
      {st.unavailable ? <div className="hint">{st.unavailable}</div> : (
        <>
          {placed && <div className="set"><div className="lbl">Connection</div><div className="val">{status}</div></div>}
          <div className="set">
            <div className="lbl">{placed ? "Arranged next to this screen" : "Not arranged"}</div>
            <button className="btn" onClick={() => shell.open({ kind: "settings", page: "input" })}>Arrange…</button>
          </div>
        </>
      )}
    </>
  );
}

/** The server takes 1 hour to 30 days, or 0 (no expiry); names of at least
 *  6 characters, unique among the account's keys. */
const NAME_MIN = 6;
const EXPIRES: [number, string][] = [[1, "1 hour"], [24, "1 day"], [24 * 7, "7 days"], [24 * 30, "30 days"], [0, "Never"]];

/** Who the capabilities editor offers: the account's devices but
 *  `except` (SSH Out), the account and its collaborators (Accept, SSH In),
 *  and the account's managed devices (Accept). */
function pickable(shell: Shell, except?: string) {
  const { snap } = shell;
  const mine = snap.peers.filter((p) => !p.contact && p.id !== except);
  const me = Number(snap.account.id);
  return {
    devices: mine.map((p) => ({ id: p.id, name: p.name })),
    people: [
      ...(Number.isFinite(me) ? [{ id: me, name: "My devices", sponsor: true }] : []),
      ...snap.account.contacts.map((c) => ({ id: c.accountId, name: `@${c.login}`, sponsor: false })),
    ],
    cliDevices: mine.filter((p) => p.cli).map((p) => ({ id: p.id, name: p.name })),
  };
}


function AddCliDevice({ shell, close }: { shell: Shell; close: () => void }) {
  const [name, setName] = useState("");
  const [hours, setHours] = useState(24);
  const clean = name.trim();
  const problem = clean.length < NAME_MIN ? `At least ${NAME_MIN} characters.`
    : shell.snap.account.keys.some((k) => k.label.toLowerCase() === clean.toLowerCase()) ? "A key with this name exists."
    : null;
  // Its capabilities next, on their own page: no key without them.
  const next = () => {
    if (problem) return;
    close();
    shell.open({ kind: "newKey", name: clean, hours });
  };
  return (
    <Modal onClose={close} width={440}>
      <h2>Add a managed device</h2>
      <div className="faint">Creates a one-time key that enrolls a managed device.</div>
      <label className="field">Name
        <input value={name} placeholder="The device's name, such as lab-nas01" data-autofocus
          onChange={(e) => setName(e.target.value)} onKeyDown={(e) => e.key === "Enter" && next()} />
      </label>
      {name !== "" && problem && <div className="faint">{problem}</div>}
      <div className="field">Expires<Seg value={hours} options={EXPIRES} set={setHours} label="Expires" /></div>
      <div className="actions">
        <button className="btn" onClick={close}>Cancel</button>
        <button className="btn primary" disabled={!!problem} onClick={next}>Next</button>
      </div>
    </Modal>
  );
}

/** How long a new key stays on screen (the backend forgets it then too). */
const SHOWN_MS = 10 * 60e3;

/** A key just created: shown once, to copy. */
export function NewKeyDialog({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const k = a.newKey;
  useEffect(() => {
    if (!k) return;
    const t = setTimeout(() => api.account.clearNewKey(), SHOWN_MS);
    return () => clearTimeout(t);
  }, [k?.key]); // eslint-disable-line react-hooks/exhaustive-deps
  if (!k) return null;
  const done = () => { api.account.clearNewKey().catch(shell.fail); };
  return (
    <Modal onClose={done} width={460}>
      <h2>Key for {k.name}</h2>
      <div className="dim">Shown once. On the device, run:</div>
      <code className="signin-link mono" style={{ userSelect: "all", display: "block" }}>remotesync login {a.server} --key {k.key}</code>
      <div className="dim">On a host device:</div>
      <code className="signin-link mono" style={{ userSelect: "all", display: "block" }}>sudo remotesync host login {a.server} --key {k.key}</code>
      <div className="faint">Fingerprint {k.fingerprint}</div>
      <div className="actions">
        <button className="btn" onClick={() => navigator.clipboard.writeText(k.key)
          .then(() => shell.toast("Key copied"), () => shell.toast("Copy failed. Select the key and copy it manually.", false))}>Copy Key</button>
        <button className="btn primary" onClick={done}>Done</button>
      </div>
    </Modal>
  );
}

/** Capabilities to start from, copied from another managed device.
 *  Entries naming `except` (the device being edited) are dropped: it
 *  doesn't accept itself. */
function ImportCaps({ shell, except, pick, close }: {
  shell: Shell; except?: string; pick: (c: Caps) => void; close: () => void;
}) {
  const from = shell.snap.peers.filter((p) => !p.contact && p.cli && p.caps && p.id !== except);
  return (
    <Modal onClose={close} width={420} sheet>
      <h2>Import</h2>
      {from.length === 0 ? <div className="faint">No managed device has capabilities.</div> : (
        <div className="vstack" style={{ gap: 6 }}>
          {from.map((p) => (
            <button key={p.id} className="btn" style={{ justifyContent: "flex-start" }} onClick={() => {
              const c = structuredClone(p.caps!);
              if (except && c.accept && c.accept !== "any") {
                c.accept = { selection: c.accept.selection.filter((e) => !("device" in e.who && e.who.device === except)) };
              }
              pick(c);
              close();
            }}><TerminalWindowIcon size={16} />{p.name}</button>
          ))}
        </div>
      )}
      <div className="actions"><button className="btn" onClick={close}>Cancel</button></div>
    </Modal>
  );
}

/** The capabilities page: a device's (a level below its page), or a new
 *  key's (before it's made). Import copies another device's. */
function CapsView({ shell, title, start, editable, except, saveLabel, save, back, requireSome = false, note, lists, extra }: {
  shell: Shell;
  title: string;
  start: Caps;
  editable: boolean;
  /** The device being edited, if any. */
  except?: string;
  saveLabel: string;
  /** Saves; then the page is left. */
  save: (c: Caps) => Promise<void>;
  back: () => void;
  /** A new key: not made without capabilities. */
  requireSome?: boolean;
  /** Shown above the editor (e.g. why it can't be edited). */
  note?: string;
  /** Who to offer (default: this account's devices and collaborators). */
  lists?: ReturnType<typeof pickable>;
  /** More in the header (an admin's Take Over). */
  extra?: ReactNode;
}) {
  const [caps, setCaps] = useState<Caps>(start);
  const [busy, setBusy] = useState(false);
  const [importing, setImporting] = useState(false);
  const dirty = JSON.stringify(caps) !== JSON.stringify(start);
  useEffect(() => {
    shell.setLeaveGuard(dirty ? () => api.confirm("Changes to the capabilities have not been saved.", "Discard changes?", "Discard") : null);
    return () => shell.setLeaveGuard(null);
  }, [dirty]); // eslint-disable-line react-hooks/exhaustive-deps
  const run = async () => {
    if (busy || (requireSome && isEmpty(caps))) return;
    setBusy(true);
    try {
      await save(normalize(caps));
      shell.setLeaveGuard(null);
      back();
    } catch (e) {
      shell.fail(e);
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="main-col">
      <div className="pane-head" data-tauri-drag-region>
        <button className="btn round" title="Back" aria-label="Back" onClick={back}><ArrowLeftIcon size={17} /></button>
        <h2>{title}</h2>
        {extra}
        {editable && <button className="btn" onClick={() => setImporting(true)}>Import</button>}
      </div>
      <div className="info-scroll">
        {note && <div className="hint" style={{ padding: "8px 16px 0" }}>{note}</div>}
        <fieldset className="plain" disabled={!editable} style={{ padding: "4px 16px" }}>
          <CapsEditor caps={caps} set={setCaps} {...(lists ?? pickable(shell, except))} />
        </fieldset>
      </div>
      {editable && (
        <div className="actions-foot">
          <button className="btn primary" disabled={(!dirty && !requireSome) || busy || (requireSome && isEmpty(caps))} onClick={run}>{busy ? "Saving…" : saveLabel}</button>
        </div>
      )}
      {importing && <ImportCaps shell={shell} except={except} pick={setCaps} close={() => setImporting(false)} />}
    </div>
  );
}

/** A managed device's capabilities: changed by its sponsor or an
 *  admin, shown to others. Without any yet, editing starts from its
 *  role. */
export function CapsPage({ shell, id }: { shell: Shell; id: string }) {
  const p = shell.snap.peers.find((x) => x.id === id);
  if (!p) return null;
  const start: Caps = p.caps ?? { receive: p.role !== "sender", send: p.role !== "receiver", browse: p.role === "both" };
  return (
    <CapsView shell={shell} title={`Capabilities · ${p.name}`} start={start} editable={!!p.capsEditable && !!p.key}
      except={p.id} saveLabel="Save" back={() => shell.open({ kind: "device", id })}
      note={p.capsUnverified ? "Not signed by this server. These capabilities are not used, and cannot be changed here." : undefined}
      save={(c) => api.account.setCaps(p.key!, c)} />
  );
}

/** A new key's capabilities: the key is made with them, never without. */
export function NewKeyPage({ shell, name, hours }: { shell: Shell; name: string; hours: number }) {
  return (
    <CapsView shell={shell} title={`Capabilities · ${name}`} start={{}} editable saveLabel="Create Key" requireSome
      back={shell.back} save={(c) => api.account.createKey(name, hours, c)} />
  );
}

/** To an admin: a managed device of any account, its capabilities whole.
 *  Entries of an account that isn't this one's show as they are (its
 *  collaborators and devices aren't known here). Take Over moves it to
 *  this account. */
export function ManagedCapsPage({ shell, devKey }: { shell: Shell; devKey: string }) {
  const d = shell.snap.account.managed.find((x) => x.key === devKey);
  if (!d) return null;
  const mine = String(d.sponsorId) === shell.snap.account.id;
  const takeOver = async () => {
    if (!await api.confirm(`${d.name} moves to your account, with you as its sponsor. @${d.sponsor} can no longer change it.`, `Take over ${d.name}?`, "Take Over")) return;
    try {
      await api.account.takeOver(d.key);
      shell.toast(`${d.name} moved to your account`);
      shell.open({ kind: "settings", page: "managed" });
    } catch (e) {
      shell.fail(e);
    }
  };
  return (
    <CapsView shell={shell} title={`${d.name}@${d.sponsor}`} start={d.caps ?? {}} editable={!!d.caps}
      saveLabel="Save" back={() => shell.open({ kind: "settings", page: "managed" })}
      note={d.caps ? undefined : "Not signed by this server. These capabilities are not used, and cannot be changed here."}
      lists={mine ? undefined : { devices: [], people: [{ id: d.sponsorId, name: `@${d.sponsor}`, sponsor: true }], cliDevices: [] }}
      extra={mine ? undefined : <button className="btn" onClick={takeOver}>Take Over</button>}
      save={(c) => api.account.setCaps(d.key, c)} />
  );
}
