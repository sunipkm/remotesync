// Do not disturb: the moon at the head of the chat list (struck through
// while it's on), its menu, and the card that turns it on: a duration and
// an optional reason. Others see you as busy meanwhile.
import { useEffect, useState } from "react";
import { MoonIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import { busyUntil, clock } from "../lib/presence";
import { ContextMenu } from "./Menu";
import { Modal } from "./Modal";

/** Re-renders when `until` passes (a Do not disturb ending). */
export function useUntil(until: number | null) {
  const [, tick] = useState(0);
  useEffect(() => {
    if (!until) return;
    const t = setTimeout(() => tick((n) => n + 1), Math.max(0, until - Date.now()) + 50);
    return () => clearTimeout(t);
  }, [until]);
}

export function DndButton({ shell }: { shell: Shell }) {
  const a = shell.snap.account;
  const until = busyUntil(a);
  useUntil(until);
  const [menu, setMenu] = useState<{ x: number; y: number } | null>(null);
  const [ask, setAsk] = useState(false);
  if (!a.dnd) return null;
  return (
    <>
      <button className={`btn round dnd ${until ? "on" : ""}`} aria-label="Do Not Disturb"
        title={until ? `Do Not Disturb until ${clock(until)}${a.busyReason ? ` · ${a.busyReason}` : ""}` : "Do Not Disturb"}
        onClick={(e) => {
          const r = e.currentTarget.getBoundingClientRect();
          setMenu({ x: Math.max(8, r.right - 210), y: r.bottom + 4 });
        }}>
        <MoonIcon size={18} />
        <svg className="dnd-slash" viewBox="0 0 24 24" aria-hidden="true">
          <line className="gap" x1="19" y1="5" x2="5" y2="19" />
          <line x1="19" y1="5" x2="5" y2="19" />
        </svg>
      </button>
      {menu && <ContextMenu at={menu} close={() => setMenu(null)} items={until
        ? [{ label: "Turn Off Do Not Disturb", onClick: () => { api.account.setBusy(null, null).catch(shell.fail); } }]
        : [{ label: "Do Not Disturb For…", onClick: () => setAsk(true) }]} />}
      {ask && <DndDialog shell={shell} close={() => setAsk(false)} />}
    </>
  );
}

export function DndDialog({ shell, close }: { shell: Shell; close: () => void }) {
  const [h, setH] = useState("1");
  const [m, setM] = useState("00");
  const [why, setWhy] = useState("");
  const mins = (Number(h) || 0) * 60 + (Number(m) || 0);
  const ok = mins > 0 && mins <= 24 * 60;
  const go = () => {
    if (!ok) return;
    api.account.setBusy(mins, why.trim() || null).then(close, shell.fail);
  };
  return (
    <Modal onClose={close} width={340}>
      <h2>Do Not Disturb</h2>
      <div className="field">
        <span>Duration</span>
        <div className="dnd-time">
          <input type="number" min={0} max={24} value={h} onChange={(e) => setH(e.target.value)} aria-label="Hours" />
          <span>:</span>
          <input type="number" min={0} max={59} value={m} onChange={(e) => setM(e.target.value.padStart(2, "0").slice(-2))} aria-label="Minutes" />
        </div>
        <span className="faint">{ok ? `Until ${clock(Date.now() + mins * 60e3)}` : "Up to 24 hours"}</span>
      </div>
      <div className="field">
        <span>Reason <span className="faint">(optional)</span></span>
        <input value={why} maxLength={60} placeholder="In a meeting" onChange={(e) => setWhy(e.target.value)}
          onKeyDown={(e) => { if (e.key === "Enter") go(); }} />
      </div>
      <div className="actions">
        <button className="btn" onClick={close}>Cancel</button>
        <button className="btn primary" disabled={!ok} onClick={go}>Turn On</button>
      </div>
    </Modal>
  );
}
