// The whole window until this device is signed in: RemoteSync works
// through an account (every device signed in to it is one of yours).

import { useState } from "react";
import { PaperPlaneTiltIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";

export function SignIn({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const [server, setServer] = useState(a.server ?? "https://");
  const [busy, setBusy] = useState(false);
  const waiting = a.status === "signIn";
  const connecting = busy && a.status === "connecting";

  const go = async () => {
    setBusy(true);
    try {
      await api.account.signIn(server.trim());
    } catch (e) {
      shell.toast(String(e), false);
      setBusy(false);
    }
  };

  return (
    <div className="signin">
      <div className="signin-card">
        <div className="brand" style={{ fontSize: 20, marginBottom: 6 }}>
          <PaperPlaneTiltIcon size={22} weight="bold" /> RemoteSync
        </div>
        <div className="dim" style={{ marginBottom: 16 }}>
          Sign in to use this device with your others, anywhere, and with your collaborators.
        </div>
        {a.status === "denied" && a.detail && <div className="error" style={{ marginBottom: 10 }}>{a.detail}</div>}
        {a.status === "offline" && (
          <div className="error" style={{ marginBottom: 10 }}>{a.detail ?? "Can't reach the server"}</div>
        )}
        {waiting ? (
          <>
            <div style={{ marginBottom: 10 }}>Finish signing in in your browser.</div>
            <div className="hstack">
              <button className="btn" onClick={() => api.account.openSignIn().catch((e) => shell.toast(String(e), false))}>Open Again</button>
              <button className="btn" onClick={() => { setBusy(false); api.account.signOut(); }}>Cancel</button>
            </div>
            {a.detail && (
              <div style={{ marginTop: 16 }}>
                <div className="faint" style={{ marginBottom: 6 }}>
                  No browser opened? Open this link in any browser, on this device or another (a phone works too).
                  This device signs in as soon as you finish there.
                </div>
                <div className="signin-link mono" title={a.detail}>{a.detail}</div>
                <button className="btn" style={{ marginTop: 6 }} onClick={() => {
                  navigator.clipboard?.writeText(a.detail!).then(() => shell.toast("Link copied"), () => shell.toast("Couldn't copy: select the link instead", false));
                }}>Copy Link</button>
              </div>
            )}
          </>
        ) : (
          <>
            <input value={server} style={{ width: "100%" }} placeholder="https://sync.example.org"
              onChange={(e) => setServer(e.target.value)} onKeyDown={(e) => e.key === "Enter" && go()} />
            <div className="faint" style={{ margin: "4px 0 14px" }}>Your RemoteSync server</div>
            <button className="btn primary" style={{ width: "100%", justifyContent: "center" }} disabled={connecting || !/^https?:\/\/./.test(server.trim())} onClick={go}>
              {connecting ? "Connecting…" : "Sign in with GitHub"}
            </button>
          </>
        )}
      </div>
    </div>
  );
}
