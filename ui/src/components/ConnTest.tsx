import { useEffect, useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import type { ConnTest, ConnWay, Peer } from "../types";
import { Modal } from "./Modal";
import { PATH, devicePresence } from "../lib/presence";

/** Seconds between tests of the same device (the backend refuses sooner). */
const COOLDOWN_S = 60;
/** When each device was last tested, and how it went: kept across views. */
const lastTest = new Map<string, number>();
const lastResult = new Map<string, ConnTest>();

/** The ways of reaching a device, as the app names them. */
export const WAY: Record<ConnWay, string> = {
  lanUdp: "Local",
  lanTcp: "Local",
  punched: "Internet",
  direct: "Internet",
  relay: "Relay",
};

const WAY_PATH: Record<ConnWay, "local" | "internet" | "relay"> = {
  lanUdp: "local", lanTcp: "local", punched: "internet", direct: "internet", relay: "relay",
};

/** How a device is reached: on this network, else the path last used
 *  with it, else what its last test found. */
export function pathOf(p: Peer): "local" | "internet" | "relay" | null {
  if (p.lan) return "local";
  if (p.path) return p.path;
  const best = lastResult.get(p.id)?.best;
  return best ? WAY_PATH[best] : null;
}

/** A device's status line as text: "Active · Local", "Sleeping". */
export function statusOf(p: Peer): string {
  const path = p.online ? pathOf(p) : null;
  return path ? `${devicePresence(p)} · ${PATH[path]}` : devicePresence(p);
}

/** A device's status line, the relay (slower) marked. */
export function DeviceStatus({ p }: { p: Peer }) {
  const path = p.online ? pathOf(p) : null;
  if (!path) return <>{devicePresence(p)}</>;
  return <>{devicePresence(p)} · <span className={path === "relay" ? "warn" : undefined} title={path === "relay" ? "Through the server: slower" : undefined}>{PATH[path]}</span></>;
}

function ms(v: number | null) {
  return v === null ? "" : v < 1000 ? `${v} ms` : `${(v / 1000).toFixed(1)} s`;
}

/** Runs a device's test: one per minute, the UI usable meanwhile. */
export function useConnTest(shell: Shell, p: Peer) {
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
      const r = await api.account.testConnection(p.id);
      lastResult.set(p.id, r);
      setResult(r);
    } catch (e) {
      shell.fail(e);
    } finally {
      setRunning(false);
    }
  };
  return { running, result, left, run, clear: () => setResult(null) };
}

/** "Test" on a device: a spinner while it runs, then the result. */
export function ConnTestButton({ shell, p }: { shell: Shell; p: Peer }) {
  const t = useConnTest(shell, p);
  const title = !p.online ? "Offline" : t.left > 0 && !t.running ? `Again in ${t.left} s` : undefined;
  return (
    <>
      <button className="btn small" disabled={t.running || t.left > 0 || !p.online} title={title}
        onClick={(e) => { e.stopPropagation(); t.run(); }}>
        {t.running ? <><span className="spinner" />Testing…</> : t.left > 0 ? `Test (${t.left} s)` : "Test"}
      </button>
      {t.result && <ConnTestSheet t={t.result} again={t.left > 0 ? null : t.run} close={t.clear} />}
    </>
  );
}

/** The result: the one way that works (or that none does). */
export function ConnTestSheet({ t, again, close }: { t: ConnTest; again: (() => void) | null; close: () => void }) {
  const best = t.steps.find((s) => s.way === t.best);
  return (
    <Modal onClose={close} sheet>
      <h2>{t.device}</h2>
      <div className="verdict" style={best ? undefined : { background: "var(--danger-soft)" }}>
        <span className={`dot ${best ? (t.best === "relay" ? "warn" : "ok") : "danger"}`} style={{ width: 11, height: 11 }} />
        <span className="w">{t.best ? WAY[t.best] : "Can't reach it"}</span>
        {best && <span className="faint">{ms(best.ms)}</span>}
      </div>
      <div className="actions">
        <button className="btn" disabled={!again} onClick={() => again?.()}>Test Again</button>
        <button className="btn primary" onClick={close}>Done</button>
      </div>
    </Modal>
  );
}
