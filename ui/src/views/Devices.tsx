import { useState } from "react";
import { DotsThreeIcon, PaperPlaneTiltIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Peer, Target } from "../types";
import { Menu } from "../components/Menu";

export function Devices({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const [addr, setAddr] = useState("");
  const [pairing, setPairing] = useState<string[]>([]);
  const [editing, setEditing] = useState<Peer | null>(null);
  const own = snap.peers.filter((p) => !p.contact);
  const contacts = snap.peers.filter((p) => p.contact);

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
        {contacts.map((p) => (
          <PeerRow key={p.id} shell={shell} p={p} edit={() => setEditing(p)} />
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
    </>
  );
}

function PeerRow({ shell, p, edit }: { shell: Shell; p: Peer; edit: () => void }) {
  return (
    <div className="row">
      <span className={`dot ${p.online ? "ok" : p.manualAddr ? "warn" : ""}`} />
      <div className="vstack grow">
        <span className="title">{p.name}</span>
        <span className="faint">{p.online ? p.address : p.address ? `last seen at ${p.address}` : "offline"} · {p.shortId}</span>
      </div>
      <button className="btn" onClick={() => shell.pickAndSend({ device: p.id })}>Send…</button>
      <button className="btn" onClick={() => shell.openChat(p.id)}>Chat</button>
      {!p.contact && <button className="btn" onClick={() => shell.browse(p.id)}>Browse</button>}
      <Menu
        button={<DotsThreeIcon size={18} />}
        items={[
          { label: "Set Address…", onClick: edit },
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
