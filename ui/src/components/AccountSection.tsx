// Settings → Account: who this device is signed in as, signing out, and
// enrollment keys for terminal-only devices.

import { Fragment, useEffect, useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Role } from "../types";
import { AdminBadge, isAdmin } from "./AdminBadge";

/** The server takes 1 hour to 30 days, or 0 (no expiry); names of at
 *  least 6 characters, unique among the account's keys. */
const MAX_HOURS = 24 * 30;
const NAME_MIN = 6;
/** How long a new key stays on screen (the backend forgets it then too). */
const SHOWN_MS = 10 * 60e3;
const PRESETS: [string, number][] = [["1 hour", 1], ["1 day", 24], ["7 days", 24 * 7], ["30 days", MAX_HOURS]];

/** "in 40 min", "in 5 h", "in 3 days", "never" (0). */
function expiry(ms: number): string {
  if (ms === 0) return "never";
  const min = Math.max(0, Math.round((ms - Date.now()) / 60e3));
  if (min < 60) return `in ${min} min`;
  if (min < 48 * 60) return `in ${Math.round(min / 60)} h`;
  return `in ${Math.round(min / 1440)} days`;
}

/** Creating an enrollment key: its name, and how long it lasts. Each key
 *  signs in one device. */
const ROLES: [Role, string][] = [["both", "Sends and receives"], ["sender", "Sends only"], ["receiver", "Receives only"]];
const ROLE_HINT: Record<Role, string> = {
  both: "Sends and receives files, like your other devices.",
  sender: "Can send files but never receive any: for instruments and sensors.",
  receiver: "Can receive files but never send any or be browsed: for backup and storage machines.",
};
export const roleLabel = (r: Role) => ROLES.find(([x]) => x === r)?.[1] ?? r;

function NewKeyForm({ taken, done, run }: {
  taken: string[];
  done: () => void;
  run: (f: () => Promise<unknown>) => Promise<boolean>;
}) {
  const [name, setName] = useState("");
  const [preset, setPreset] = useState<string>("24");
  const [amount, setAmount] = useState(3);
  const [unit, setUnit] = useState<"hours" | "days">("days");
  const [role, setRole] = useState<Role>("both");
  // 0: no expiry.
  const hours = preset === "custom" ? amount * (unit === "days" ? 24 : 1) : Number(preset);
  const clean = name.trim();
  const nameProblem =
    clean.length < NAME_MIN ? `Use at least ${NAME_MIN} characters.`
    : taken.some((t) => t.toLowerCase() === clean.toLowerCase()) ? "You already have a key with this name."
    : null;
  const hoursOk = preset === "0" || (hours >= 1 && hours <= MAX_HOURS);
  const valid = nameProblem === null && hoursOk;
  const create = () => valid && run(() => api.account.createKey(clean, hours, role)).then((ok) => { if (ok) done(); });
  const num = (v: string) => Math.max(0, Math.floor(Number(v.replace(/\D/g, "")) || 0));

  return (
    <div className="vstack" style={{ gap: 6, marginTop: 6 }}>
      <div className="hstack">
        <span className="faint" style={{ width: 64 }}>Name</span>
        <input autoFocus value={name} placeholder="Usually the device's name, e.g. lab-nas01" style={{ width: 260 }} aria-label="Key name"
          onChange={(e) => setName(e.target.value)} onKeyDown={(e) => e.key === "Enter" && create()} />
        {name !== "" && nameProblem && <span className="faint">{nameProblem}</span>}
      </div>
      <div className="hstack">
        <span className="faint" style={{ width: 64 }}>Expires</span>
        <select value={preset} onChange={(e) => setPreset(e.target.value)}>
          {PRESETS.map(([label, h]) => <option key={h} value={String(h)}>in {label}</option>)}
          <option value="custom">Custom…</option>
          <option value="0">Never</option>
        </select>
        {preset === "custom" && (
          <>
            <input value={amount} style={{ width: 56 }} onChange={(e) => setAmount(num(e.target.value))} />
            <select value={unit} onChange={(e) => setUnit(e.target.value as "hours" | "days")}>
              <option value="hours">hours</option>
              <option value="days">days</option>
            </select>
            {!hoursOk && <span className="faint">Between 1 hour and 30 days.</span>}
          </>
        )}
        {preset === "0" && <span className="faint">Valid until it's used or you revoke it.</span>}
      </div>
      <div className="hstack">
        <span className="faint" style={{ width: 64 }}>Role</span>
        <select value={role} onChange={(e) => setRole(e.target.value as Role)}>
          {ROLES.map(([r, label]) => <option key={r} value={r}>{label}</option>)}
        </select>
        <span className="faint">{ROLE_HINT[role]}</span>
      </div>
      <div className="hstack">
        <button className="btn primary" disabled={!valid} onClick={create}>Create Key</button>
        <button className="btn" onClick={done}>Cancel</button>
        <span className="faint">Each key signs in one device, once.</span>
      </div>
    </div>
  );
}

export function AccountSection({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const [creating, setCreating] = useState(false);
  // The new key leaves the screen after ten minutes (the backend forgets
  // it then too), even if nothing else changes.
  const shown = a.newKey?.key;
  useEffect(() => {
    if (!shown) return;
    const t = setTimeout(() => api.account.clearNewKey(), SHOWN_MS);
    return () => clearTimeout(t);
  }, [shown]);
  /** Runs an action; true if it worked (failures are reported). */
  const run = async (f: () => Promise<unknown>, done?: string) => {
    try {
      await f();
      if (done) shell.toast(done);
      return true;
    } catch (e) {
      shell.fail(e);
      return false;
    }
  };
  const copyKey = (key: string) =>
    navigator.clipboard.writeText(key).then(() => shell.toast("Key copied"), () => shell.toast("Couldn't copy: select the key and copy it", false));

  return (
    <>
      <div className="section">Account</div>
      <div className="form-row"><span>Signed in</span>
        <div className="hstack">
          <span>
            @{a.login}{a.id !== null && isAdmin(a, Number(a.id)) && <AdminBadge />} on {a.server}
            {a.org && <span className="faint"> · {a.org} only</span>}
            {a.status === "connecting" && <span className="faint"> · connecting…</span>}
            {a.status === "offline" && <span className="faint" title={a.detail ?? ""}> · can't reach the server, retrying</span>}
          </span>
          <button className="btn" onClick={async () => {
            if (await api.confirm("This device leaves your account. Your other devices and collaborators won't be able to reach it until you sign in again.", "Sign out?", "Sign Out"))
              run(() => api.account.signOut());
          }}>Sign Out</button>
        </div>
      </div>

      {a.admins.length > 0 && (
        <div className="form-row top"><span>Server Admins</span>
          <div className="vstack" style={{ gap: 6 }}>
            {a.admins.map((x) => {
              const known = a.contacts.some((c) => c.accountId === x.accountId)
                || a.invitesOut.some((c) => c.accountId === x.accountId)
                || String(x.accountId) === a.id;
              return (
                <div key={x.accountId} className="hstack">
                  <span>@{x.login}</span>
                  {!known && (
                    <button className="btn" onClick={() => run(() => api.account.addCollaborator(x.login), `Asked @${x.login} to collaborate`)}>
                      Add Collaborator
                    </button>
                  )}
                </div>
              );
            })}
            <span className="faint">Contact them about anything to do with this server.</span>
          </div>
        </div>
      )}

      <div className="form-row top"><span>CLI Endpoints</span>
        <div>
          <div className="hstack">
            <button className="btn" disabled={creating} onClick={() => setCreating(true)}>Create Enrollment Key</button>
            <span className="faint">For machines without a browser, like servers or a NAS running remotesync-cli.</span>
          </div>
          {creating && <NewKeyForm taken={a.keys.map((k) => k.label)} done={() => setCreating(false)} run={run} />}
          {a.newKey && (
            <div style={{ marginTop: 6 }}>
              <div>
                Key <b>{a.newKey.name}</b> <span className="mono faint">{a.newKey.fingerprint}</span> is ready.
                Copy it now: it's shown for ten minutes and never stored. On the device, run:
              </div>
              <code className="mono" style={{ userSelect: "all", display: "block", margin: "4px 0" }}>
                remotesync-cli login {a.server} --key {a.newKey.key}
              </code>
              <button className="btn" onClick={() => copyKey(a.newKey!.key)}>Copy Key</button>{" "}
              <button className="btn" onClick={() => run(() => api.account.clearNewKey())}>Done</button>
            </div>
          )}
          {a.keys.length > 0 && (
            <div className="keys">
              <span className="head" title="The key's fingerprint: its start, after rsk_">Fingerprint</span>
              <span className="head">Name</span>
              <span className="head">Role</span>
              <span className="head">Expires</span>
              <span className="head" />
              {a.keys.map((k) => (
                <Fragment key={k.id}>
                  <span className="mono faint">{k.fingerprint}</span>
                  <span className="truncate">{k.label}</span>
                  <span className="faint">{roleLabel(k.role)}</span>
                  <span className="faint">{expiry(k.expiresMs)}</span>
                  <span className="end">
                    <button className="btn" onClick={async () => {
                      if (await api.confirm(`No device will be able to sign in with ${k.label} (${k.fingerprint}).`, `Revoke ${k.label}?`, "Revoke"))
                        run(() => api.account.revokeKey(k.id), `Revoked ${k.label}`);
                    }}>Revoke</button>
                  </span>
                </Fragment>
              ))}
            </div>
          )}
        </div>
      </div>
    </>
  );
}
