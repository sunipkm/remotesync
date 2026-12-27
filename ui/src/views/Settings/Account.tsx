// The Account page: the profile, and what the account belongs to.

import { useState } from "react";
import { BuildingsIcon, CaretRightIcon } from "@phosphor-icons/react";
import { api } from "../../api";
import type { Shell } from "../../App";
import { AdminBadge, isOwner } from "../../components/AdminBadge";
import { Avatar } from "../../components/Avatar";
import { Seg } from "../../components/Bits";
import { DndDialog, useUntil } from "../../components/Dnd";
import { busyUntil, clock } from "../../lib/presence";
import { Page, Row } from "./Page";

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

export function Account({ shell }: { shell: Shell }) {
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
