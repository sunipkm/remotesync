import { useState } from "react";
import { GaugeIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Latency, Peer, SpeedTest } from "../types";
import { CONNECTION } from "../views/Transfers";
import { Modal } from "./Modal";

const AMOUNTS = [10, 100, 1000];

const ms = (l: Latency) => (l.samples ? `${l.medianMs < 10 ? l.medianMs.toFixed(1) : Math.round(l.medianMs)} ms` : "—");
const mbps = (v: number) => `${v < 10 ? v.toFixed(1) : Math.round(v)} Mbit/s`;

/** "Speed" on one of your devices: latency idle and under load, upload
 *  and download, with the amount chosen (10 MB unless changed). */
export function SpeedButton({ shell, p }: { shell: Shell; p: Peer }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button className="pill-act" disabled={!p.online} onClick={() => setOpen(true)}><GaugeIcon size={18} />Speed</button>
      {open && <SpeedSheet shell={shell} p={p} close={() => setOpen(false)} />}
    </>
  );
}

function SpeedSheet({ shell, p, close }: { shell: Shell; p: Peer; close: () => void }) {
  const [mb, setMb] = useState(10);
  const [running, setRunning] = useState(false);
  const [r, setR] = useState<SpeedTest | null>(null);
  const run = async () => {
    setRunning(true);
    setR(null);
    try {
      setR(await api.account.speedTest(p.id, mb));
    } catch (e) {
      shell.fail(e);
    } finally {
      setRunning(false);
    }
  };
  return (
    <Modal onClose={() => !running && close()} sheet>
      <h2>{p.name}</h2>
      <div className="set">
        <div className="lbl">Amount</div>
        <div className="val">
          <div className="seg">
            {AMOUNTS.map((a) => (
              <button key={a} className={a === mb ? "on" : ""} disabled={running} onClick={() => setMb(a)}>
                {a < 1000 ? `${a} MB` : "1 GB"}
              </button>
            ))}
          </div>
        </div>
      </div>
      {r && <>
        <div className="set"><div className="lbl">Path</div><div className="val">{CONNECTION[r.path] ?? r.path}</div></div>
        <div className="set"><div className="lbl">Latency</div><div className="val">{ms(r.idle)}</div></div>
        <div className="set"><div className="lbl">Upload</div><div className="val">{mbps(r.upMbps)} · {ms(r.upLoaded)} loaded</div></div>
        <div className="set"><div className="lbl">Download</div><div className="val">{mbps(r.downMbps)} · {ms(r.downLoaded)} loaded</div></div>
      </>}
      <div className="actions">
        <button className="btn" disabled={running} onClick={close}>Done</button>
        <button className="btn primary" disabled={running} onClick={run}>
          {running ? <><span className="spinner" />Testing…</> : r ? "Again" : "Start"}
        </button>
      </div>
    </Modal>
  );
}
