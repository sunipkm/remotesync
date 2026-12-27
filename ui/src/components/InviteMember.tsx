// "Invite a Member": an invitation to one of the account's organizations
// on GitHub, by username or email address. In a vetted organization, a
// member's invitation waits for an Admin's or Inviter's approval.

import { useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import { Modal } from "./Modal";

const LOGIN = /^@?[A-Za-z0-9-]{1,39}$/;
const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

export function InviteMemberDialog({ shell, close }: { shell: Shell; close: () => void }) {
  const orgs = shell.snap.account.orgs.filter((o) => o.invites);
  const [org, setOrg] = useState(orgs[0]?.id ?? 0);
  const [who, setWho] = useState("");
  const [busy, setBusy] = useState(false);
  const o = orgs.find((x) => x.id === org);
  const text = who.trim();
  const valid = LOGIN.test(text) || EMAIL.test(text);
  const vetted = !!o && o.settings.vetted && !o.admin && !o.inviter;
  const send = async () => {
    if (!o || !valid || busy) return;
    setBusy(true);
    try {
      const invitee = text.replace(/^@/, "");
      const pending = await api.account.inviteMember(o.id, invitee);
      shell.toast(pending ? `Requested an invitation for ${invitee}. An Admin or Inviter of ${o.login} approves it first.` : `GitHub sent ${invitee} an invitation to ${o.login}`);
      close();
    } catch (e) {
      shell.fail(e);
      setBusy(false);
    }
  };
  return (
    <Modal onClose={close} width={420}>
      <h2>Invite a Member</h2>
      {orgs.length > 1 && (
        <label className="field">
          Organization
          <select value={org} onChange={(e) => setOrg(Number(e.target.value))}>
            {orgs.map((x) => <option key={x.id} value={x.id}>{x.login}</option>)}
          </select>
        </label>
      )}
      <label className="field">
        GitHub username or email address
        <input value={who} onChange={(e) => setWho(e.target.value)} data-autofocus onKeyDown={(e) => e.key === "Enter" && send()} />
      </label>
      {text !== "" && !valid && <div className="faint">A GitHub username (letters, digits and dashes) or an email address</div>}
      <div className="faint">
        {o ? `GitHub sends an invitation to ${o.login}. After accepting it, the invitee may sign in.` : ""}
        {vetted ? " An Admin or Inviter approves the invitation first." : ""}
      </div>
      <div className="actions">
        <button className="btn" onClick={close}>Cancel</button>
        <button className="btn primary" disabled={!valid || !o || busy} onClick={send}>{vetted ? "Request Invitation" : "Invite"}</button>
      </div>
    </Modal>
  );
}
