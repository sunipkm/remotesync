// The page of one of the account's organizations.

import { useState } from "react";
import { DotsThreeIcon } from "@phosphor-icons/react";
import { api } from "../../api";
import type { Shell } from "../../App";
import type { Org, OrgRole } from "../../types";
import { Avatar } from "../../components/Avatar";
import { Seg } from "../../components/Bits";
import { TextDialog } from "../../components/Modal";
import { Menu } from "../../components/Menu";
import { Page, Row } from "./Page";

/** One of the account's organizations (from the account page): an Admin
 *  changes its settings and roles here. */
export function Organization({ shell, id }: { shell: Shell; id: number }) {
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
