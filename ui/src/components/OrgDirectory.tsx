// An organization's section in People: its directory, searched with the
// People search box and fetched from the server page by page.

import { useEffect, useState } from "react";
import { CaretDownIcon, CaretRightIcon, ChatCircleIcon, UserPlusIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Member, Org } from "../types";
import { AdminBadge } from "./AdminBadge";
import { Avatar } from "./Avatar";

/** Shown next to an organization owner's username. */
function OwnerBadge() {
  return <span className="admin-badge" title="Owner of the organization">owner</span>;
}

export function OrgDirectory({ shell, org, query }: { shell: Shell; org: Org; query: string }) {
  const a = shell.snap.account;
  const [open, setOpen] = useState(false);
  const [members, setMembers] = useState<Member[]>([]);
  const [more, setMore] = useState(false);
  const [page, setPage] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const q = query.trim();
  const shown = open || q !== "";

  // The first page, again whenever the search changes (after a pause in typing).
  useEffect(() => {
    if (!shown) return;
    let live = true;
    const t = setTimeout(() => {
      setLoading(true);
      api.account.directory(org.id, q, 0).then((p) => {
        if (!live) return;
        setMembers(p.members); setMore(p.more); setPage(0); setError(null);
      }).catch((e) => { if (live) { setMembers([]); setMore(false); setError(String(e)); } })
        .finally(() => { if (live) setLoading(false); });
    }, q ? 300 : 0);
    return () => { live = false; clearTimeout(t); };
  }, [shown, org.id, q]);

  const next = async () => {
    try {
      const p = await api.account.directory(org.id, q, page + 1);
      setMembers((m) => [...m, ...p.members]); setMore(p.more); setPage(page + 1);
    } catch (e) { shell.fail(e); }
  };
  const run = async (f: () => Promise<unknown>, done: string) => {
    try { await f(); shell.toast(done); } catch (e) { shell.fail(e); }
  };
  const others = members.filter((m) => String(m.accountId) !== a.id);
  const collaborator = (id: number) => a.contacts.some((c) => c.accountId === id);
  const invited = (id: number) => a.invitesOut.some((c) => c.accountId === id) || a.invitesIn.some((c) => c.accountId === id);
  const message = async (m: Member) => {
    try {
      if (!collaborator(m.accountId)) await api.account.converse(m.accountId, org.id);
      shell.openChat(`person:${m.accountId}`);
    } catch (e) { shell.fail(e); }
  };

  return (
    <>
      <button className="sect sect-toggle" aria-expanded={shown} onClick={() => setOpen(!open)}>
        {shown ? <CaretDownIcon size={11} /> : <CaretRightIcon size={11} />}{org.login}
      </button>
      {shown && <>
        {error && <div className="empty">{error}</div>}
        {!error && !loading && others.length === 0 && (
          <div className="empty">{q ? `No member called “${q}”.` : "No other member has signed in yet."}</div>
        )}
        {others.map((m) => (
          <div key={m.accountId} className="prow">
            <Avatar id={String(m.accountId)} login={m.login} size={38} />
            <div className="body">
              <div className="t"><span className="nm">@{m.login}</span>{m.owner && <OwnerBadge />}{m.admin && <AdminBadge />}</div>
              {m.name && <div className="s">{m.name}</div>}
            </div>
            <div className="acts-r">
              {collaborator(m.accountId) || org.settings.directMessages
                ? <button className="btn round" title="Message" aria-label={`Message @${m.login}`} onClick={() => message(m)}><ChatCircleIcon size={17} /></button>
                : !invited(m.accountId) && (
                  <button className="btn round" title="Add Collaborator" aria-label={`Add @${m.login} as a collaborator`}
                    onClick={() => run(() => api.account.addCollaborator(m.login), `Asked @${m.login} to collaborate`)}><UserPlusIcon size={17} /></button>
                )}
            </div>
          </div>
        ))}
        {more && <div style={{ padding: "4px 16px" }}><button className="btn small" onClick={next}>Show More</button></div>}
      </>}
    </>
  );
}
