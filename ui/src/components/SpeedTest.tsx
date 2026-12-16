import { useEffect, useState } from "react";
import { GaugeIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Latency, Peer, SpeedProgress, SpeedTest } from "../types";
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
  const [prog, setProg] = useState<SpeedProgress | null>(null);
  const [cancelled, setCancelled] = useState(false);
  useEffect(() => {
    if (!running) return;
    const t = setInterval(() => { api.account.speedProgress(p.id).then(setProg, () => {}); }, 250);
    return () => clearInterval(t);
  }, [running, p.id]);
  const run = async () => {
    setRunning(true);
    setCancelled(false);
    setProg(null);
    setR(null);
    try {
      setR(await api.account.speedTest(p.id, mb));
    } catch (e) {
      if (String(e) !== "cancelled") shell.fail(e);
    } finally {
      setRunning(false);
      setProg(null);
    }
  };
  const cancel = () => {
    setCancelled(true);
    api.account.speedCancel(p.id).catch(() => {});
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
      {running && <Running prog={prog} />}
      <div className="actions">
        <button className="btn" disabled={running} onClick={close}>Done</button>
        {running
          ? <button className="btn" disabled={cancelled} onClick={cancel}>Cancel</button>
          : <button className="btn primary" onClick={run}>{r ? "Again" : "Start"}</button>}
      </div>
    </Modal>
  );
}

const STEP = { latency: "Latency", upload: "Upload", download: "Download" } as const;

/** The step under way: a full-width bar, and below it the speed so far
 *  (upload, download) and the last round trip. */
function Running({ prog }: { prog: SpeedProgress | null }) {
  const f = prog && prog.total ? prog.done / prog.total : 0;
  const lat = prog?.latencyMs != null ? `${prog.latencyMs < 10 ? prog.latencyMs.toFixed(1) : Math.round(prog.latencyMs)} ms` : null;
  return (
    <div className="set col speed-run">
      <div className="speed-head">
        <span>{prog ? STEP[prog.step] : "Connecting"}</span>
        {prog && prog.step !== "latency" && <span className="faint">{Math.round(f * 100)}%</span>}
      </div>
      <div className="bar"><div style={{ width: `${f * 100}%` }} /></div>
      <div className="speed-nums faint">
        <span>{prog && prog.step !== "latency" ? mbps(prog.mbps) : ""}</span>
        <span>{lat ?? ""}</span>
      </div>
    </div>
  );
}
