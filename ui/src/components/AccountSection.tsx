// Settings → Account: who this device is signed in as, signing out, and
// enrollment keys for terminal-only devices.

import { useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";

/** The server takes 1 hour to 30 days (or no expiry: 0), and 1 to 20 uses. */
const MAX_HOURS = 24 * 30;
const MAX_USES = 20;
const PRESETS: [string, number][] = [["1 hour", 1], ["1 day", 24], ["7 days", 24 * 7], ["30 days", MAX_HOURS]];

/** "expires in 40 min", "… in 5 h", "… in 3 days", "never expires" (0). */
function expiry(ms: number): string {
  if (ms === 0) return "never expires";
  return `expires ${expiresIn(ms)}`;
}

function expiresIn(ms: number): string {
  const min = Math.max(0, Math.round((ms - Date.now()) / 60e3));
  if (min < 60) return `in ${min} min`;
  if (min < 48 * 60) return `in ${Math.round(min / 60)} h`;
  return `in ${Math.round(min / 1440)} days`;
}

/** Creating an enrollment key: what it's for, how long it lasts, how many
 *  devices it may sign in. */
function NewKeyForm({ done, run }: { done: () => void; run: (f: () => Promise<unknown>) => Promise<void> }) {
  const [label, setLabel] = useState("");
  const [preset, setPreset] = useState<string>("24");
  const [amount, setAmount] = useState(3);
  const [unit, setUnit] = useState<"hours" | "days">("days");
  const [uses, setUses] = useState(1);
  // 0: no expiry.
  const hours = preset === "custom" ? amount * (unit === "days" ? 24 : 1) : Number(preset);
  const hoursOk = preset === "0" || (hours >= 1 && hours <= MAX_HOURS);
  const valid = label.trim() !== "" && hoursOk && uses >= 1 && uses <= MAX_USES;
  const create = () => valid && run(() => api.account.createKey(label.trim(), uses, hours)).then(done);
  const num = (v: string) => Math.max(0, Math.floor(Number(v.replace(/\D/g, "")) || 0));

  return (
    <div className="vstack" style={{ gap: 6, marginTop: 6 }}>
      <div className="hstack">
        <span className="faint" style={{ width: 64 }}>For</span>
        <input autoFocus value={label} placeholder="the device's name, e.g. lab-nas" style={{ width: 260 }}
          onChange={(e) => setLabel(e.target.value)} onKeyDown={(e) => e.key === "Enter" && create()} />
      </div>
      <div className="hstack">
        <span className="faint" style={{ width: 64 }}>Expires</span>
        <select value={preset} onChange={(e) => setPreset(e.target.value)}>
          {PRESETS.map(([name, h]) => <option key={h} value={String(h)}>in {name}</option>)}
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
          </>
        )}
      </div>
      <div className="hstack">
        <span className="faint" style={{ width: 64 }}>Uses</span>
        <input value={uses} style={{ width: 56 }} onChange={(e) => setUses(num(e.target.value))} />
        <span className="faint">device{uses === 1 ? "" : "s"} can sign in with it</span>
      </div>
      {preset === "0" && (
        <span className="faint">Works until it's used up or you revoke it.</span>
      )}
      {!valid && label.trim() !== "" && (
        <span className="faint">Up to 30 days (or never), and 1 to {MAX_USES} uses.</span>
      )}
      <div className="hstack">
        <button className="btn primary" disabled={!valid} onClick={create}>Create Key</button>
        <button className="btn" onClick={done}>Cancel</button>
      </div>
    </div>
  );
}

export function AccountSection({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const [creating, setCreating] = useState(false);
  const run = async (f: () => Promise<unknown>, done?: string) => {
    try {
      await f();
      if (done) shell.toast(done);
    } catch (e) {
      shell.toast(String(e), false);
    }
  };

  return (
    <>
      <div className="section">Account</div>
      <div className="form-row"><span>Signed in</span>
        <div className="hstack">
          <span>
            @{a.login} on {a.server}
            {a.org && <span className="faint"> · {a.org} only</span>}
            {a.status === "connecting" && <span className="faint"> · connecting…</span>}
            {a.status === "offline" && <span className="faint" title={a.detail ?? ""}> · server unreachable, retrying</span>}
          </span>
          <button className="btn" onClick={async () => {
            if (await api.confirm("This device leaves your account and forgets your devices and collaborators.", "Sign out?", "Sign Out"))
              run(() => api.account.signOut());
          }}>Sign Out</button>
        </div>
      </div>

      <div className="form-row"><span>Terminal devices</span>
        <div>
          <div className="hstack">
            <button className="btn" disabled={creating} onClick={() => setCreating(true)}>Create Enrollment Key</button>
            <span className="faint">Signs in a device without a browser (remotesync-cli).</span>
          </div>
          {creating && <NewKeyForm done={() => setCreating(false)} run={run} />}
          {a.newKey && (
            <div style={{ marginTop: 6 }}>
              <div>Shown only now. On the device run:</div>
              <code className="mono" style={{ userSelect: "all", display: "block", margin: "4px 0" }}>
                remotesync-cli login {a.server} --key {a.newKey}
              </code>
              <button className="btn" onClick={() => { navigator.clipboard?.writeText(a.newKey!); shell.toast("Copied"); }}>Copy Key</button>{" "}
              <button className="btn" onClick={() => run(() => api.account.clearNewKey())}>Done</button>
            </div>
          )}
          {a.keys.map((k) => (
            <div className="hstack" key={k.id} style={{ marginTop: 4 }}>
              <span className="mono faint">{k.id}</span><span>{k.label}</span>
              <span className="faint">{k.usesLeft} use{k.usesLeft === 1 ? "" : "s"} left · {expiry(k.expiresMs)}</span>
              <button className="btn" onClick={() => run(() => api.account.revokeKey(k.id))}>Revoke</button>
            </div>
          ))}
        </div>
      </div>
    </>
  );
}
