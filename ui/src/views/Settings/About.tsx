// The About page.

import { useState } from "react";
import { api } from "../../api";
import type { Shell } from "../../App";
import { UpdatesSection } from "../../components/UpdatesSection";
import { PrivacySheet } from "../../components/PrivacyNotice";
import { setNoticeSeen } from "../../lib/notice";
import { Page } from "./Page";

const REPO = "https://github.com/sunipkm/remotesync";

/** The server's version line, as it said when this device last connected. */
function serverVersion(b: { version: string; commit: string; protocol: string } | null, online: boolean): string {
  if (!b) return online ? "Unknown" : "Not connected";
  const release = b.version ? `${b.version}${b.commit ? ` (${b.commit})` : ""} · ` : "";
  return `${release}protocol ${b.protocol}${online ? "" : " (when last connected)"}`;
}

export function About({ shell }: { shell: Shell }) {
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
