import { useState } from "react";
import { ArrowsClockwiseIcon, DotsThreeIcon, PaperPlaneTiltIcon, UsersIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Peer, Person, Target } from "../types";
import { Menu } from "../components/Menu";

export function Devices({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const [addr, setAddr] = useState("");
  const [pairing, setPairing] = useState<string[]>([]);
  const [editing, setEditing] = useState<Peer | null>(null);
  const [checking, setChecking] = useState(false);
  const own = snap.peers.filter((p) => !p.contact);
  const contacts = snap.peers.filter((p) => p.contact);
  const [grouping, setGrouping] = useState<Peer | null>(null);
  const [renaming, setRenaming] = useState<Person | null>(null);
  const personOf = (id: string) => snap.people.find((p) => p.devices.includes(id)) ?? null;
  const people = snap.people
    .map((person) => ({ person, devices: contacts.filter((c) => person.devices.includes(c.id)) }))
    .filter((g) => g.devices.length > 0);
  const loose = contacts.filter((c) => !personOf(c.id));

  const pair = async (target: Target, label: string, contact: boolean) => {
    setPairing((p) => [...p, label]);
    try {
      const name = await api.pair(target, contact);
      const now = (await api.state()).peers.find((p) => p.name === name);
      shell.toast(
        contact ? `${name} added as a contact`
        : now?.contact ? `${name} accepted as a contact only` : `Paired with ${name}`,
        !(now?.contact && !contact),
      );
    } catch (e) {
      shell.toast(`Pairing with ${label} failed: ${e}`, false);
    } finally {
      setPairing((p) => p.filter((x) => x !== label));
    }
  };

  return (
    <>
      <div className="view-header">
        <h1>Devices</h1>
        <button className="btn" disabled={checking}
          title="Contact every paired device now, including ones mDNS can't see, and sync contacts with your other devices. Runs every minute anyway."
          onClick={async () => {
            setChecking(true);
            try {
              const [ok, total] = await api.syncNow();
              shell.toast(`${ok} of ${total} paired devices reachable`);
            } catch (e) {
              shell.toast(String(e), false);
            } finally {
              setChecking(false);
            }
          }}>
          <ArrowsClockwiseIcon size={15} />{checking ? "Checking…" : "Check Devices"}
        </button>
        <button className="btn primary" onClick={() => shell.pickAndSend()}>
          <PaperPlaneTiltIcon size={15} />Send Files…
        </button>
      </div>
      <div className="scroll">
        {pairing.map((l) => (
          <div key={l} className="hstack dim" style={{ margin: "4px 0" }}><span className="spinner" />Pairing with {l}</div>
        ))}

        <div className="section">My devices <span>{own.length}</span></div>
        {own.length === 0 && <div className="empty">None paired. Pair your other computers to browse and sync them.</div>}
        {own.map((p) => (
          <PeerRow key={p.id} shell={shell} p={p} edit={() => setEditing(p)} />
        ))}

        <div className="section">Contacts <span>{contacts.length}</span></div>
        {contacts.length === 0 && <div className="empty">None. Add other people's devices to chat and send them files.</div>}
        {people.map(({ person, devices }) => (
          <div key={person.id}>
            <div className="row" style={{ borderBottom: 0, paddingBottom: 0 }}>
              <UsersIcon size={16} color="var(--accent)" />
              <div className="vstack grow">
                <span className="title">{person.name}</span>
                <span className="faint">{devices.length} {devices.length === 1 ? "device" : "devices"} · messages go to all of them</span>
              </div>
              <button className="btn" onClick={() => shell.openChat(`person:${person.id}`)}>Chat</button>
              <Menu button={<DotsThreeIcon size={18} />} items={[{ label: "Rename…", onClick: () => setRenaming(person) }]} />
            </div>
            <div style={{ paddingLeft: 26 }}>
              {devices.map((p) => (
                <PeerRow key={p.id} shell={shell} p={p} edit={() => setEditing(p)} person={person} group={() => setGrouping(p)} />
              ))}
            </div>
          </div>
        ))}
        {loose.map((p) => (
          <PeerRow key={p.id} shell={shell} p={p} edit={() => setEditing(p)} group={() => setGrouping(p)} />
        ))}

        <div className="section">Nearby <span>{snap.nearby.length}</span></div>
        {snap.nearby.length === 0 && <div className="empty">No other devices found on this network</div>}
        {snap.nearby.map((n) => (
          <div key={n.id} className="row">
            <span className="dot" />
            <div className="vstack grow">
              <span className="title">{n.name}</span>
              <span className="faint">{n.address} · {n.shortId}</span>
            </div>
            <button className="btn" onClick={() => shell.pickAndSend({ device: n.id })}>Send…</button>
            <button className="btn" title="Someone else's device: chat, and send files they accept" onClick={() => pair({ device: n.id }, n.name, true)}>Add Contact</button>
            <button className="btn" title="Your own device: browse, pull and sync each other's shared folders" onClick={() => pair({ device: n.id }, n.name, false)}>Pair My Device</button>
          </div>
        ))}

        <div className="section">Other networks</div>
        <div className="hstack">
          <input
            value={addr}
            placeholder="host or host:port"
            title="Devices not on this network: VPN peers, servers, the internet"
            style={{ width: 260 }}
            onChange={(e) => setAddr(e.target.value)}
          />
          <button className="btn" disabled={!addr.trim()} onClick={() => pair({ addr: addr.trim() }, addr.trim(), true)}>Add Contact</button>
          <button className="btn" disabled={!addr.trim()} onClick={() => pair({ addr: addr.trim() }, addr.trim(), false)}>Pair My Device</button>
          <button className="btn" disabled={!addr.trim()} onClick={() => shell.pickAndSend({ addr: addr.trim() })}>Send…</button>
        </div>
      </div>
      {editing && <AddressDialog peer={editing} close={() => setEditing(null)} />}
      {grouping && (
        <NameDialog
          title={`Group ${grouping.name} under a person`}
          hint="Their devices share one conversation; messages go to all of them. Only on this device."
          initial={personOf(grouping.id)?.name ?? ""}
          suggestions={snap.people.map((p) => p.name)}
          action="Group"
          close={() => setGrouping(null)}
          save={(name) => api.setPerson(grouping.id, name || null)}
        />
      )}
      {renaming && (
        <NameDialog
          title={`Rename ${renaming.name}`}
          initial={renaming.name}
          action="Rename"
          close={() => setRenaming(null)}
          save={(name) => api.renamePerson(renaming.id, name)}
        />
      )}
    </>
  );
}

function PeerRow({ shell, p, edit, person, group }: {
  shell: Shell; p: Peer; edit: () => void; person?: Person; group?: () => void;
}) {
  return (
    <div className="row">
      <span className={`dot ${p.online ? "ok" : p.manualAddr ? "warn" : ""}`} />
      <div className="vstack grow">
        <span className="title">{p.name}</span>
        <span className="faint">
          {p.online ? (p.address ?? "online anywhere") : p.address ? `last seen at ${p.address}` : "offline"} · {p.shortId}
          {p.viaAccount && <span title="Reachable through your account, on any network"> · anywhere</span>}
          {p.unverified && (
            <span className="error" title="Introduced by the account server; nobody compared a pairing code with it yet. Pair with it (Add Contact) to verify.">
              {" "}· unverified
            </span>
          )}
        </span>
      </div>
      <button className="btn" onClick={() => shell.pickAndSend({ device: p.id })}>Send…</button>
      {!person && <button className="btn" onClick={() => shell.openChat(p.id)}>Chat</button>}
      {!p.contact && <button className="btn" onClick={() => shell.browse(p.id)}>Browse</button>}
      <Menu
        button={<DotsThreeIcon size={18} />}
        items={[
          { label: "Set Address…", onClick: edit },
          ...(p.contact && group ? [{ label: person ? "Move to Another Person…" : "Group Under Person…", onClick: group }] : []),
          ...(person ? [{ label: `Remove from ${person.name}`, onClick: () => api.setPerson(p.id, null) }] : []),
          ...(p.contact ? [] : [{
            label: "Make Contact",
            onClick: async () => {
              const ok = await api.confirm(
                `${p.name} will no longer be able to browse or change files on this device. Pair again to undo.`,
                `Make ${p.name} a contact?`,
                "Make Contact",
              );
              if (ok) await api.makeContact(p.id);
            },
          }]),
          { label: p.contact ? "Remove Contact" : "Unpair", danger: true, onClick: () => api.unpair(p.id) },
        ]}
      />
    </div>
  );
}

function NameDialog({ title, hint, initial, suggestions = [], action, close, save }: {
  title: string; hint?: string; initial: string; suggestions?: string[]; action: string;
  close: () => void; save: (name: string) => Promise<void>;
}) {
  const [value, setValue] = useState(initial);
  const [error, setError] = useState<string | null>(null);
  const go = async () => {
    try { await save(value.trim()); close(); } catch (e) { setError(String(e)); }
  };
  return (
    <div className="backdrop" onMouseDown={(e) => e.target === e.currentTarget && close()}>
      <div className="modal" style={{ width: 380 }}>
        <h2>{title}</h2>
        {hint && <div className="faint">{hint}</div>}
        <input autoFocus value={value} list="people-names" placeholder="Name" style={{ marginTop: 8 }}
          onChange={(e) => setValue(e.target.value)} onKeyDown={(e) => e.key === "Enter" && go()} />
        <datalist id="people-names">{suggestions.map((n) => <option key={n} value={n} />)}</datalist>
        <div className="danger" style={{ minHeight: 18 }}>{error}</div>
        <div className="actions">
          <button className="btn" onClick={close}>Cancel</button>
          <button className="btn primary" disabled={!value.trim()} onClick={go}>{action}</button>
        </div>
      </div>
    </div>
  );
}

function AddressDialog({ peer, close }: { peer: Peer; close: () => void }) {
  const [value, setValue] = useState(peer.manualAddr ?? "");
  const save = async () => { await api.setAddress(peer.id, value); close(); };
  return (
    <div className="backdrop" onMouseDown={(e) => e.target === e.currentTarget && close()}>
      <div className="modal" style={{ width: 380 }}>
        <h2>Address for {peer.name}</h2>
        <div className="faint">Used when the device isn't on the local network</div>
        <input autoFocus value={value} placeholder="host or host:port" style={{ marginTop: 8 }}
          onChange={(e) => setValue(e.target.value)} onKeyDown={(e) => e.key === "Enter" && save()} />
        <div className="actions">
          <button className="btn" onClick={close}>Cancel</button>
          <button className="btn primary" onClick={save}>Save</button>
        </div>
      </div>
    </div>
  );
}
