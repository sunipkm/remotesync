// Collaborators who may connect to one of your user devices, over SSH, to
// ports, or both. The list is that device's: read from it, and changed on
// it, while it's online. (A managed device's capabilities do this.)

import { useEffect, useState } from "react";
import { DotsThreeIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Guest } from "../types";
import { accessText, portsProblem } from "../lib/access";
import { Switch } from "./Bits";
import { Menu } from "./Menu";
import { Modal } from "./Modal";

export function CollaboratorAccess({ shell, id, online }: { shell: Shell; id: string; online: boolean }) {
  const contacts = shell.snap.account.contacts;
  const [guests, setGuests] = useState<Guest[] | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [dialog, setDialog] = useState<{ guest: Guest | null } | null>(null);
  useEffect(() => {
    let gone = false;
    setGuests(null);
    setProblem(null);
    if (online) {
      api.deviceGuests(id).then((g) => { if (!gone) setGuests(g); }, (e) => { if (!gone) setProblem(String(e)); });
    }
    return () => { gone = true; };
  }, [id, online, contacts.length]);
  // No one to let in.
  if (!contacts.length && !guests?.length) return null;
  const others = contacts.filter((c) => !guests?.some((g) => g.account === c.accountId));
  const remove = async (g: Guest) => {
    if (await api.confirm(`@${g.login}'s open connections to this device are closed.`, "Remove Access?", "Remove"))
      api.removeAccess(id, g.account).then(setGuests, shell.fail);
  };
  return (
    <>
      <div className="sect">Collaborator Access</div>
      {!online && <div className="hint">Available while the device is online.</div>}
      {problem && <div className="hint">{problem}</div>}
      {guests?.map((g) => (
        <div key={g.account} className="set">
          <div className="lbl truncate">@{g.login}</div>
          <div className="desk-actions">
            <span className="faint">{accessText(g)}</span>
            <Menu label={`More for @${g.login}`} button={<DotsThreeIcon size={18} />} items={[
              { label: "Edit…", onClick: () => setDialog({ guest: g }) },
              { label: "Remove", onClick: () => { remove(g); }, danger: true },
            ]} />
          </div>
        </div>
      ))}
      {guests && (
        <div className="set">
          <div className="lbl">{guests.length ? "" : "None"}</div>
          <button className="btn" disabled={!others.length} title={others.length ? undefined : "All your collaborators have access"}
            onClick={() => setDialog({ guest: null })}>Give Access…</button>
        </div>
      )}
      {dialog && (
        <AccessDialog guest={dialog.guest} people={others.map((c) => ({ account: c.accountId, login: c.login }))}
          close={() => setDialog(null)}
          save={async (account, ssh, ports) => { setGuests(await api.giveAccess(id, account, ssh, ports)); setDialog(null); }} />
      )}
    </>
  );
}

function AccessDialog({ guest, people, save, close }: {
  /** Whose access is edited, or null to give someone access. */
  guest: Guest | null;
  people: { account: number; login: string }[];
  save: (account: number, ssh: boolean, ports: string) => Promise<void>;
  close: () => void;
}) {
  const [account, setAccount] = useState<number | null>(guest?.account ?? (people.length === 1 ? people[0].account : null));
  const [ssh, setSsh] = useState(guest?.ssh ?? true);
  const [ports, setPorts] = useState(guest?.ports.join(", ") ?? "");
  const [failed, setFailed] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const wrong = portsProblem(ports);
  const ready = account !== null && !wrong && (ssh || ports.replace(/[\s,]/g, "") !== "") && !busy;
  const ok = () => {
    if (!ready || account === null) return;
    setBusy(true);
    setFailed(null);
    save(account, ssh, ports).catch((e) => { setFailed(String(e)); setBusy(false); });
  };
  return (
    <Modal onClose={close} width={420}>
      <h2>{guest ? `Access for @${guest.login}` : "Give Access"}</h2>
      {!guest && (
        <div className="field">Collaborator
          <div className="chips">
            {people.map((p) => (
              <button key={p.account} type="button" className={`chip ${account === p.account ? "on" : ""}`} aria-pressed={account === p.account}
                onClick={() => setAccount(p.account)}>@{p.login}</button>
            ))}
          </div>
        </div>
      )}
      <div className="set" style={{ padding: "11px 0" }}>
        <div className="lbl">SSH</div>
        <Switch on={ssh} set={setSsh} label="SSH" />
      </div>
      <label className="field" style={{ marginTop: 0 }}>Ports
        <input value={ports} placeholder="5432, 8000-8100, udp/53" className={wrong ? "invalid" : ""}
          onChange={(e) => setPorts(e.target.value)} onKeyDown={(e) => { if (e.key === "Enter") ok(); }} />
        <span className="faint">{wrong ?? "Services on these ports may not require sign-in."}</span>
      </label>
      {failed && <div className="hint" role="alert">{failed}</div>}
      <div className="actions">
        <button className="btn" onClick={close}>Cancel</button>
        <button className="btn primary" disabled={!ready} onClick={ok}>{guest ? "Save" : "Give Access"}</button>
      </div>
    </Modal>
  );
}
