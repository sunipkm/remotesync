// The People tab: collaborators, who's waiting for an answer, the
// directories of the account's organizations, and who's blocked. Opening someone opens your chat with them.

import { useState } from "react";
import { DotsThreeIcon, EnvelopeSimpleIcon, UserPlusIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import { AdminBadge, isAdmin, isOwner } from "../components/AdminBadge";
import { InviteMemberDialog } from "../components/InviteMember";
import { Avatar } from "../components/Avatar";
import { SearchBox, matches } from "../components/Bits";
import { Menu } from "../components/Menu";
import { OrgDirectory } from "../components/OrgDirectory";
import { PRESENCE, presenceOf } from "../lib/presence";
import { bytes, plural } from "../lib/format";

export function People({ shell, current }: { shell: Shell; current: string | null }) {
  const { snap } = shell;
  const a = snap.account;
  const [q, setQ] = useState("");
  const collaborators = snap.people.filter((p) => p.id !== a.id && (matches(q, p.name) || (!!p.displayName && matches(q, p.displayName))));
  const devicesOf = (ids: string[]) => snap.peers.filter((d) => ids.includes(d.id));
  const putOff = snap.prompts.filter((p) => shell.later.has(p.id));
  const invitesIn = a.invitesIn.filter((i) => matches(q, i.login));
  const invitesOut = a.invitesOut.filter((i) => matches(q, i.login));
  const blocked = a.blocked.filter((b) => matches(q, b.login));
  const run = async (f: () => Promise<unknown>, done?: string) => {
    try { await f(); if (done) shell.toast(done); } catch (e) { shell.fail(e); }
  };
  const toDecide = a.requests.toDecide;
  const mine = a.requests.mine.filter((r) => matches(q, r.invitee));
  const waiting = invitesIn.length + invitesOut.length + putOff.length;
  const [inviting, setInviting] = useState(false);
  /** A server with organizations: people meet within them. */
  const orgServer = a.orgs.length > 0;
  const canInvite = a.orgs.some((o) => o.invites);
  /** The organization a collaboration began through, if it did. */
  const org = (id: string) => a.contacts.find((c) => String(c.accountId) === id)?.org;

  return (
    <>
      <div className="list-top" data-tauri-drag-region>
        <SearchBox value={q} set={setQ} placeholder="Search people" />
      </div>
      <div className="list-scroll">
        {!orgServer && <button className="add-row" onClick={shell.addCollaborator}><UserPlusIcon size={16} />Add a Collaborator</button>}
        {orgServer && canInvite && <button className="add-row" onClick={() => setInviting(true)}><EnvelopeSimpleIcon size={16} />Invite a Member</button>}
        {inviting && <InviteMemberDialog shell={shell} close={() => setInviting(false)} />}

        {toDecide.length > 0 && <div className="sect">Requests · {toDecide.length}</div>}
        {toDecide.map((r) => (
          <div key={`r${r.id}`} className="prow">
            <Avatar id={String(r.from.accountId)} login={r.from.login} size={38} />
            <div className="body">
              <div className="t"><span className="nm">@{r.from.login}</span></div>
              <div className="s">Asks to invite {r.invitee} to {r.org}</div>
            </div>
            <div className="acts-r">
              <button className="btn small primary" onClick={() => run(() => api.account.decide(r.id, true), `GitHub sent ${r.invitee} an invitation`)}>Approve</button>
              <button className="btn round" title="Decline" aria-label={`Decline inviting ${r.invitee}`} onClick={() => run(() => api.account.decide(r.id, false), `Declined`)}><XIcon size={15} /></button>
            </div>
          </div>
        ))}

        {waiting > 0 && <div className="sect">Waiting for you</div>}
        {putOff.map((p) => (
          <div key={`p${p.id}`} className="prow">
            <Avatar id={null} login={p.peerName} size={38} />
            <div className="body">
              <div className="t"><span className="nm">{p.peerName}</span></div>
              <div className="s">Wants to send you {plural(p.totalFiles, "file")} · {bytes(p.totalBytes)}</div>
            </div>
            <div className="acts-r"><button className="btn small primary" onClick={() => shell.reviewPrompt(p.id)}>Review</button></div>
          </div>
        ))}
        {invitesIn.map((i) => (
          <div key={`in${i.accountId}`} className="prow">
            <Avatar id={String(i.accountId)} login={i.login} size={38} />
            <div className="body">
              <div className="t"><span className="nm">@{i.login}</span>{isAdmin(a, i.accountId) && <AdminBadge />}</div>
              <div className="s">Wants to collaborate</div>
            </div>
            <div className="acts-r">
              <button className="btn small primary" onClick={() => run(() => api.account.answer(i.accountId, true), `You're now collaborating with @${i.login}`)}>Accept</button>
              <Menu label={`More for @${i.login}`} button={<DotsThreeIcon size={18} />} items={[
                { label: "Decline", onClick: () => run(() => api.account.answer(i.accountId, false)) },
                ...(isOwner(a, i.accountId) ? [] : [{
                  label: "Block", danger: true,
                  onClick: async () => {
                    if (await api.confirm(`Invitations from @${i.login} will be ignored from now on. They won't be told.`, `Block @${i.login}?`, "Block"))
                      run(() => api.account.block(i.accountId), `Blocked @${i.login}`);
                  },
                }]),
              ]} />
            </div>
          </div>
        ))}
        {invitesOut.map((i) => (
          <div key={`out${i.accountId}`} className="prow">
            <Avatar id={String(i.accountId)} login={i.login} size={38} />
            <div className="body">
              <div className="t"><span className="nm">@{i.login}</span>{isAdmin(a, i.accountId) && <AdminBadge />}</div>
              <div className="s">You invited them · waiting</div>
            </div>
          </div>
        ))}

        <div className="sect">Collaborators · {collaborators.length}</div>
        {collaborators.length === 0 && (
          <div className="empty">{q ? `No one called “${q.trim()}”.` : "Invite a collaborator by their GitHub username."}</div>
        )}
        {collaborators.map((person) => {
          const devices = devicesOf(person.devices);
          const presence = presenceOf(devices, person);
          const key = `person:${person.id}`;
          return (
            <div key={person.id} className={`item ${current === key ? "sel" : ""}`} onClick={() => shell.openChat(key)}>
              <Avatar id={person.id} login={person.name} presence={presence} size={42} />
              <div className="body">
                <div className="l1"><span className="nm">{person.displayName ?? `@${person.name}`}</span>{isAdmin(a, Number(person.id)) && <AdminBadge />}</div>
                <div className="l2">{presence === "busy"
                  ? <><span className="st-busy-text">Busy</span>{person.busyReason ? ` · ${person.busyReason}` : ""}</>
                  : <>{person.displayName ? `@${person.name} · ` : ""}{PRESENCE[presence]} · {plural(devices.length, "device")}{org(person.id) ? ` · ${org(person.id)}` : ""}</>}</div>
              </div>
            </div>
          );
        })}

        {a.orgs.map((o) => <OrgDirectory key={o.id} shell={shell} org={o} query={q} />)}

        {mine.length > 0 && <>
          <div className="sect">Your Invitations</div>
          {mine.map((r) => (
            <div key={`m${r.id}`} className="prow">
              <div className="body">
                <div className="t"><span className="nm">{r.invitee}</span></div>
                <div className="s">{r.org} · {
                  r.state === "pending" ? "waiting for approval"
                    : r.state === "sent" ? `approved by @${r.by}, sent`
                      : r.state === "declined" ? `declined by @${r.by}`
                        : r.state === "failed" ? `approved by @${r.by}, but ${r.why}`
                          : "expired"}</div>
              </div>
            </div>
          ))}
        </>}

        {blocked.length > 0 && <>
          <div className="sect">Blocked · {blocked.length}</div>
          {blocked.map((b) => (
            <div key={`b${b.accountId}`} className="prow">
              <div className="body"><div className="s">@{b.login}</div></div>
              <div className="acts-r"><button className="btn small" onClick={() => run(() => api.account.unblock(b.accountId), `Unblocked @${b.login}`)}>Unblock</button></div>
            </div>
          ))}
        </>}
      </div>
    </>
  );
}
