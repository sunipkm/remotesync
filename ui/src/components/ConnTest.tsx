import { useEffect, useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import type { ConnStep, ConnTest, ConnWay, Peer } from "../types";

/** Seconds between tests of the same device (the backend refuses sooner). */
const COOLDOWN_S = 60;
/** When each device was last tested: kept across views. */
const lastTest = new Map<string, number>();

const LABEL: Record<ConnWay, string> = {
  lanUdp: "This network · UDP",
  lanTcp: "This network · TCP",
  direct: "Internet · direct",
  relay: "Internet · relay",
};

/** The headline for the way that works (or none). */
const BEST: Record<ConnWay | "none", [string, string, string]> = {
  lanUdp: ["Direct on this network", "UDP (QUIC): the fastest way.", "ok"],
  lanTcp: ["Direct on this network, over TCP", "UDP is blocked on this network; TCP works, a little slower.", "ok"],
  direct: ["Direct through the internet", "Hole-punched: the two networks let the devices reach each other.", "ok"],
  relay: ["Relay only", "Through your server's relay: it works, but slower. The networks didn't allow a direct path.", "warn"],
  none: ["Can't reach it", "Neither on this network nor through the server.", "danger"],
};

/** "Test" on a device row: a spinner while it runs (the UI stays usable),
 *  then the result; one test per device per minute. */
export function ConnTestButton({ shell, p }: { shell: Shell; p: Peer }) {
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<ConnTest | null>(null);
  const [now, setNow] = useState(Date.now());
  const left = Math.max(0, Math.ceil(((lastTest.get(p.id) ?? 0) + COOLDOWN_S * 1000 - now) / 1000));
  useEffect(() => {
    if (left === 0) return;
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [left]);
  const run = async () => {
    lastTest.set(p.id, Date.now());
    setNow(Date.now());
    setRunning(true);
    try {
      setResult(await api.account.testConnection(p.id));
    } catch (e) {
      shell.toast(String(e), false);
    } finally {
      setRunning(false);
    }
  };
  const title = !p.online ? "Offline" : left > 0 && !running ? `Tested a moment ago: again in ${left} s` : "Which ways this device can reach it";
  return (
    <>
      <button className="btn" disabled={running || left > 0 || !p.online} title={title} onClick={run}>
        {running ? <><span className="spinner" />Testing…</> : left > 0 ? `Test (${left} s)` : "Test"}
      </button>
      {result && <ConnTestDialog t={result} close={() => setResult(null)} />}
    </>
  );
}

function ms(v: number | null) {
  return v === null ? "" : v < 1000 ? `${v} ms` : `${(v / 1000).toFixed(1)} s`;
}

function StepRow({ s }: { s: ConnStep }) {
  const [dot, text] =
    s.outcome === "works" ? ["ok", s.way === "direct" ? `works · direct after ${ms(s.ms)}` : `works · ${ms(s.ms)}`]
    : s.outcome === "failed" ? ["danger", "no"]
    : s.outcome === "notNeeded" ? ["", "not needed"]
    : ["", s.detail];
  const detail = s.outcome === "works" || s.outcome === "failed" ? s.detail : "";
  return (
    <div className={`conn-row ${s.outcome === "notNeeded" || s.outcome === "unavailable" ? "muted" : ""}`}>
      <span className={`dot ${dot}`} />
      <span className="conn-label">{LABEL[s.way]}</span>
      <span>{text}</span>
      {detail && <span className="faint mono conn-detail" title={detail}>{detail}</span>}
    </div>
  );
}

export function ConnTestDialog({ t, close }: { t: ConnTest; close: () => void }) {
  const [title, sub, cls] = BEST[t.best ?? "none"];
  return (
    <div className="backdrop" onMouseDown={(e) => e.target === e.currentTarget && close()}>
      <div className="modal" style={{ width: 520 }}>
        <h2>Connection to {t.device}</h2>
        <div className={`conn-verdict ${cls}`}>
          <span className={`dot ${cls}`} />
          <div className="vstack">
            <span className="title">{title}</span>
            <span className="faint">{sub}</span>
          </div>
        </div>
        <div className="faint" style={{ fontSize: 11, marginBottom: 4 }}>Tried in order, stopping at the first that works:</div>
        <div className="conn-rows">
          {t.steps.map((s) => <StepRow key={s.way} s={s} />)}
        </div>
        <div className="hstack" style={{ justifyContent: "flex-end", marginTop: 14 }}>
          <button className="btn primary" onClick={close}>Done</button>
        </div>
      </div>
    </div>
  );
}
