// The keyboard and mouse arrangement, as a system's display settings show
// monitors: this computer's screen and the account's other devices as
// rectangles their screens' size, dragged (mouse or touch) to where they
// are on the desk. A dropped screen lands flush against another; the
// pointer crosses wherever two touch.

import { useEffect, useLayoutEffect, useRef, useState, type PointerEvent } from "react";
import { DesktopIcon, PlusIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Peer } from "../types";
import { nextTo, reconnect, snap, type Rect } from "../lib/screens";
import { CONNECTION } from "../views/Transfers";

/** A screen whose size isn't known yet (as the engine assumes). */
const DEFAULT: [number, number] = [1920, 1080];
const HEIGHT = 260;
const PAD = 16;
/** Edges within this many pixels on screen line up. */
const ALIGN_PX = 10;

interface Drag {
  device: string;
  /** The pointer and the screen's position when the drag began. */
  px: number;
  py: number;
  x0: number;
  y0: number;
  /** Where it would land now. */
  x: number;
  y: number;
  /** The view, fixed while dragging. */
  view: View;
}

interface View { scale: number; ox: number; oy: number }

export function ScreenLayout({ shell }: { shell: Shell }) {
  const km = shell.snap.keyboardMouse;
  const mine = shell.snap.peers.filter((p) => !p.contact);
  const size = km.status.size ?? DEFAULT;
  const me: Rect = { x: 0, y: 0, width: size[0], height: size[1] };
  const placed = km.screens.filter((s) => mine.some((p) => p.id === s.device));
  const unplaced = mine.filter((p) => !placed.some((s) => s.device === p.id));

  const box = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(520);
  useLayoutEffect(() => {
    const el = box.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setWidth(el.clientWidth));
    ro.observe(el);
    setWidth(el.clientWidth);
    return () => ro.disconnect();
  }, []);
  const [drag, setDrag] = useState<Drag | null>(null);
  useEffect(() => { if (drag && !placed.some((s) => s.device === drag.device)) setDrag(null); }, [placed, drag]);

  // Everything fits, with room around to drag into.
  const fit = (): View => {
    const all = [me, ...placed];
    const x0 = Math.min(...all.map((r) => r.x)), y0 = Math.min(...all.map((r) => r.y));
    const x1 = Math.max(...all.map((r) => r.x + r.width)), y1 = Math.max(...all.map((r) => r.y + r.height));
    const margin = Math.max(x1 - x0, y1 - y0) * 0.12;
    const scale = Math.min((width - 2 * PAD) / (x1 - x0 + 2 * margin), (HEIGHT - 2 * PAD) / (y1 - y0 + 2 * margin));
    return { scale, ox: width / 2 - ((x0 + x1) / 2) * scale, oy: HEIGHT / 2 - ((y0 + y1) / 2) * scale };
  };
  const view = drag?.view ?? fit();
  const at = (r: Rect, v: View) => ({ left: v.ox + r.x * v.scale, top: v.oy + r.y * v.scale, width: r.width * v.scale, height: r.height * v.scale });

  const start = (e: PointerEvent, device: string, r: Rect) => {
    if ((e.target as HTMLElement).closest("button")) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    setDrag({ device, px: e.clientX, py: e.clientY, x0: r.x, y0: r.y, x: r.x, y: r.y, view: fit() });
  };
  const move = (e: PointerEvent) => {
    if (!drag) return;
    const s = placed.find((p) => p.device === drag.device);
    if (!s) return;
    const x = drag.x0 + (e.clientX - drag.px) / drag.view.scale;
    const y = drag.y0 + (e.clientY - drag.py) / drag.view.scale;
    const others = [me, ...placed.filter((p) => p.device !== drag.device)];
    const to = snap(x, y, s.width, s.height, others, ALIGN_PX / drag.view.scale) ?? { x: drag.x, y: drag.y };
    setDrag({ ...drag, ...to });
  };
  /** Saves `screens` as placed, and moves any left unreachable. */
  const save = (screens: typeof placed, changed: typeof placed) => {
    const all = [...changed, ...reconnect(me, screens)];
    Promise.all(all.map((s) => api.placeScreen(s.device, { x: s.x, y: s.y }))).catch(shell.fail);
  };
  const end = () => {
    if (!drag) return;
    const was = placed.find((p) => p.device === drag.device);
    if (was && (was.x !== drag.x || was.y !== drag.y)) {
      const now = { ...was, x: drag.x, y: drag.y };
      save(placed.map((p) => (p.device === drag.device ? now : p)), [now]);
    }
    setDrag(null);
  };

  const add = (p: Peer) => api.placeScreen(p.id, nextTo(DEFAULT[0], DEFAULT[1], [me, ...placed])).catch(shell.fail);
  const remove = (device: string) =>
    api.placeScreen(device, null).then(() => save(placed.filter((p) => p.device !== device), [])).catch(shell.fail);

  const linkText = (id: string) => {
    const link = km.status.links[id];
    if (km.status.controlling === id) return "In use";
    if (!link || link.state === "offline") return "Waiting";
    if (link.state === "connected") return CONNECTION[link.path] ?? link.path;
    if (link.state === "relayOnly") return "Relay only";
    return "Not allowed there";
  };

  return (
    <div className="screen-layout">
      <div className="layout-canvas" ref={box} style={{ height: HEIGHT }} onPointerMove={move} onPointerUp={end} onPointerCancel={end}>
        <div className="layout-screen me" style={at(me, view)}>
          <div className="truncate">{shell.snap.me.name}</div>
          <div className="sub">This computer</div>
        </div>
        {placed.map((s) => {
          const p = mine.find((x) => x.id === s.device)!;
          const r = drag?.device === s.device ? { ...s, x: drag.x, y: drag.y } : s;
          return (
            <div key={s.device} className={`layout-screen ${drag?.device === s.device ? "dragging" : ""}`} style={at(r, view)}
              onPointerDown={(e) => start(e, s.device, s)}>
              <button className="layout-x" title={`Take ${p.name} out`} aria-label={`Take ${p.name} out`} onClick={() => remove(s.device)}>
                <XIcon size={11} />
              </button>
              <div className="truncate">{p.name}</div>
              <div className="sub truncate">{linkText(s.device)}</div>
            </div>
          );
        })}
      </div>
      {unplaced.length > 0 && (
        <div className="layout-pool">
          {unplaced.map((p) => (
            <button key={p.id} className="layout-chip" onClick={() => add(p)}>
              <PlusIcon size={13} /><DesktopIcon size={15} />{p.name}
            </button>
          ))}
        </div>
      )}
      {mine.length === 0 && <div className="hint">Your other devices appear here once they're signed in.</div>}
    </div>
  );
}
