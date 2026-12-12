// Settings → Account: sign in to a RemoteSync server, approve new devices,
// contacts across accounts, and enrollment keys for terminal-only devices.

import { useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import type { AccountDevice } from "../types";

function ago(ms: number): string {
  if (!ms) return "never";
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} days ago`;
}

export function AccountSection({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const [server, setServer] = useState(a.server ?? "https://");
  const [invite, setInvite] = useState("");
  const [busy, setBusy] = useState<string | null>(null);

  const run = async (what: string, f: () => Promise<unknown>, done?: string) => {
    setBusy(what);
    try {
      await f();
      if (done) shell.toast(done);
    } catch (e) {
      shell.toast(String(e), false);
    } finally {
      setBusy(null);
    }
  };

  if (a.status === "signedOut" || a.status === "denied") {
    return (
      <>
        <div className="section">Account</div>
        <div className="faint" style={{ margin: "0 0 8px" }}>
          Sign in to reach your devices anywhere, not only on this network: no ports to open.
          {a.status === "denied" && a.detail && <div className="error">{a.detail}</div>}
        </div>
        <div className="form-row"><span>Server</span>
          <div className="hstack">
            <input value={server} style={{ width: 300 }} placeholder="https://sync.example.org" onChange={(e) => setServer(e.target.value)} />
            <button className="btn primary" disabled={busy !== null} onClick={() => run("signin", () => api.account.signIn(server))}>
              Sign in with GitHub
            </button>
          </div>
        </div>
      </>
    );
  }

  const others = a.devices.filter((d) => !d.isMe);
  const approve = (d: AccountDevice) =>
    run(d.key, () => api.account.approve(d.key), `${d.name} is now one of your devices`);
  const remove = (d: AccountDevice) => {
    if (!confirm(`Remove ${d.name} from your account? It loses access everywhere.`)) return;
    run(d.key, () => api.account.remove(d.key));
  };
  const rename = (d: AccountDevice) => {
    const name = prompt("New name", d.name);
    if (name && name !== d.name) run(d.key, () => api.account.rename(d.key, name));
  };

  return (
    <>
      <div className="section">Account</div>
      {a.status === "signIn" && (
        <div className="form-row"><span>Sign-in</span>
          <div className="hstack">
            <span>Finish signing in in your browser.</span>
            <button className="btn" onClick={() => run("open", () => api.account.openSignIn())}>Open again</button>
            <button className="btn" onClick={() => run("out", () => api.account.signOut())}>Cancel</button>
          </div>
        </div>
      )}
      {a.status !== "signIn" && (
        <div className="form-row"><span>Signed in</span>
          <div className="hstack">
            <span>
              {a.login ? `@${a.login}` : "…"} on {a.server}
              {a.org && <span className="faint"> · {a.org} only</span>}
              {a.status === "connecting" && <span className="faint"> · connecting…</span>}
              {a.status === "offline" && <span className="faint" title={a.detail ?? ""}> · server unreachable, retrying</span>}
            </span>
            <button className="btn" onClick={() => {
              if (confirm("Sign out? Devices paired so far stay paired on this network.")) run("out", () => api.account.signOut());
            }}>Sign out</button>
          </div>
        </div>
      )}
      {a.pending && (
        <div className="faint" style={{ margin: "4px 0 8px" }}>
          This device is waiting for approval. On one of your other devices, open Settings → Account and approve it; both screens
          then show the same code to confirm.
        </div>
      )}

      {others.length > 0 && (
        <table className="table" style={{ margin: "6px 0 12px" }}>
          <tbody>
            {others.map((d) => (
              <tr key={d.key}>
                <td><b>{d.name}</b> <span className="faint mono">{d.shortId}</span></td>
                <td className="faint">{d.platform}</td>
                <td className="faint">{d.online ? "online" : `seen ${ago(d.lastSeenMs)}`}</td>
                <td>
                  {d.pending ? <span>waiting for approval</span>
                    : d.trusted ? <span className="faint">trusted</span>
                    : <span className="error" title="Listed on your account but not approved by a device this one trusts. It has no access.">not trusted</span>}
                </td>
                <td className="hstack" style={{ justifyContent: "flex-end" }}>
                  {d.pending && !a.pending && (
                    <button className="btn primary" disabled={busy !== null} onClick={() => approve(d)}>
                      {busy === d.key ? "Compare the codes…" : "Approve"}
                    </button>
                  )}
                  <button className="btn" onClick={() => rename(d)}>Rename</button>
                  <button className="btn" onClick={() => remove(d)}>Remove</button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      <div className="form-row"><span>Contacts</span>
        <div className="hstack">
          <input value={invite} style={{ width: 200 }} placeholder="GitHub username" onChange={(e) => setInvite(e.target.value)} />
          <button className="btn" disabled={!invite.trim()} onClick={() => run("invite", () => api.account.invite(invite.trim()), `Invited @${invite.trim().replace(/^@/, "")}`).then(() => setInvite(""))}>
            Invite
          </button>
        </div>
      </div>
      {a.invitesIn.map((i) => (
        <div className="form-row" key={`in${i.accountId}`}><span />
          <div className="hstack">
            <span>@{i.login} wants to be your contact</span>
            <button className="btn primary" onClick={() => run("ans", () => api.account.answer(i.accountId, true))}>Accept</button>
            <button className="btn" onClick={() => run("ans", () => api.account.answer(i.accountId, false))}>Decline</button>
          </div>
        </div>
      ))}
      {a.contacts.map((c) => (
        <div className="form-row" key={`c${c.accountId}`}><span />
          <div className="hstack">
            <span>@{c.login} <span className="faint">· {c.devices} device(s), {c.online} online</span></span>
            <button className="btn" onClick={() => {
              if (confirm(`Stop being contacts with @${c.login}?`)) run("unc", () => api.account.uncontact(c.accountId));
            }}>Remove</button>
          </div>
        </div>
      ))}
      {a.invitesOut.map((i) => (
        <div className="form-row" key={`out${i.accountId}`}><span />
          <span className="faint">Invitation to @{i.login} not answered yet</span>
        </div>
      ))}

      {!a.pending && (
        <div className="form-row"><span>Terminal devices</span>
          <div>
            <div className="hstack">
              <button className="btn" onClick={() => {
                const label = prompt("What is the key for? (e.g. the device's name)", "lab-nas");
                if (label) run("key", () => api.account.createKey(label, 1, 24));
              }}>Create enrollment key</button>
              <span className="faint">For signing in devices without a browser (remotesync-cli). Single use, 24 h.</span>
            </div>
            {a.newKey && (
              <div style={{ marginTop: 6 }}>
                <div>Shown only now. On the device run:</div>
                <code className="mono" style={{ userSelect: "all", display: "block", margin: "4px 0" }}>
                  remotesync-cli login {a.server} --key {a.newKey}
                </code>
                <button className="btn" onClick={() => { navigator.clipboard?.writeText(a.newKey!); shell.toast("Copied"); }}>Copy key</button>{" "}
                <button className="btn" onClick={() => run("clr", () => api.account.clearNewKey())}>Done</button>
              </div>
            )}
            {a.keys.map((k) => (
              <div className="hstack" key={k.id} style={{ marginTop: 4 }}>
                <span className="mono faint">{k.id}</span><span>{k.label}</span>
                <span className="faint">{k.usesLeft} use(s) left · expires in {Math.max(0, Math.round((k.expiresMs - Date.now()) / 3600e3))} h</span>
                <button className="btn" onClick={() => run("rev", () => api.account.revokeKey(k.id))}>Revoke</button>
              </div>
            ))}
          </div>
        </div>
      )}
    </>
  );
}
