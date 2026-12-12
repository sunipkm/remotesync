// Settings → Account: who this device is signed in as, signing out, and
// enrollment keys for terminal-only devices.

import { api } from "../api";
import type { Shell } from "../App";

export function AccountSection({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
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
            <button className="btn" onClick={() => {
              const label = prompt("What is the key for? (e.g. the device's name)", "lab-nas");
              if (label) run(() => api.account.createKey(label, 1, 24));
            }}>Create Enrollment Key</button>
            <span className="faint">Signs in a device without a browser (remotesync-cli). Single use, 24 h.</span>
          </div>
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
              <span className="faint">{k.usesLeft} use(s) left · expires in {Math.max(0, Math.round((k.expiresMs - Date.now()) / 3600e3))} h</span>
              <button className="btn" onClick={() => run(() => api.account.revokeKey(k.id))}>Revoke</button>
            </div>
          ))}
        </div>
      </div>
    </>
  );
}
