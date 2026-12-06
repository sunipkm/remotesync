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

  const pair = async (target: Target, label: string) => {
    setPairing((p) => [...p, label]);
    try {
      const name = await api.pair(target);
      shell.toast(`Paired with ${name}`);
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

        <div className="section">Paired <span>{snap.peers.length}</span></div>
        {snap.peers.length === 0 && <div className="empty">None</div>}
        {snap.peers.map((p) => (
          <div key={p.id} className="row">
            <span className={`dot ${p.online ? "ok" : p.manualAddr ? "warn" : ""}`} />
            <div className="vstack grow">
              <span className="title">{p.name}</span>
              <span className="faint">{p.online ? p.address : p.address ? `last seen at ${p.address}` : "offline"} · {p.shortId}</span>
            </div>
            <button className="btn" onClick={() => shell.pickAndSend({ device: p.id })}>Send…</button>
            <button className="btn" onClick={() => shell.openChat(p.id)}>Chat</button>
            <button className="btn" onClick={() => shell.browse(p.id)}>Browse</button>
            <Menu
              button={<DotsThreeIcon size={18} />}
              items={[
                { label: "Set Address…", onClick: () => setEditing(p) },
                { label: "Unpair", danger: true, onClick: () => api.unpair(p.id) },
              ]}
            />
          </div>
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
            <button className="btn" onClick={() => pair({ device: n.id }, n.name)}>Pair</button>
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
          <button className="btn" disabled={!addr.trim()} onClick={() => pair({ addr: addr.trim() }, addr.trim())}>Pair</button>
          <button className="btn" disabled={!addr.trim()} onClick={() => shell.pickAndSend({ addr: addr.trim() })}>Send…</button>
        </div>
      </div>
      {editing && <AddressDialog peer={editing} close={() => setEditing(null)} />}
    </>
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
