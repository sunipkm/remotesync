// The keyboard and mouse arrangement, as a system's display settings show
// monitors: this computer and the account's other devices, each drawn as
// its displays (monitors) laid out as its system has them, dragged as one
// piece (mouse or touch) to where it is on the desk. A dropped device lands
// with one of its displays flush against another's; the pointer crosses
// wherever two displays of different computers touch.

import { useEffect, useLayoutEffect, useRef, useState, type PointerEvent, type ReactNode } from "react";
import { ArrowsOutIcon, DesktopIcon, PlusIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Desk, Peer, Rect, Screen, Snapshot } from "../types";
import { nextTo, placed as placedRects, reconnect, snapGroup } from "../lib/screens";
import { CONNECTION } from "../views/Transfers";

/** A display whose size isn't known yet (as the engine assumes). */
const DEFAULT: Rect[] = [{ x: 0, y: 0, width: 1920, height: 1080 }];
/** Narrower than this, the arrangement is only shown, and arranged in a
 *  window of its own (`popOut`). */
const COMPACT_BELOW = 460;
/** Back to the full drawing only this much wider than that: wider than a
 *  scrollbar, whose coming and going (the full drawing is taller) would
 *  otherwise switch it back and forth. */
const COMPACT_SLACK = 32;
const PAD = 16;
/** Edges within this many pixels on screen line up. */
const ALIGN_PX = 10;

interface Drag {
  device: string;
  /** The pointer and the device's position when the drag began. */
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

/** The display a computer's name goes on: its largest. */
const largest = (ds: Rect[]) => ds.reduce((a, b) => (b.width * b.height > a.width * a.height ? b : a));

/** A desk's name; an unnamed desk's, its devices' names. */
export function deskLabel(d: Desk, peers: Peer[]): string {
  const names = new Map(peers.map((p) => [p.id, p.name]));
  return d.name || d.devices.map((id) => names.get(id) ?? id).join(", ");
}

/** An arrangement being edited, not yet saved: its screens, and setting
 *  them. */
export interface Draft {
  screens: Screen[];
  set: (screens: Screen[]) => void;
}

export function ScreenLayout({ snap: state, desk: deskId, fail, height = 260, popOut, actions, readOnly = false, draft }: {
  snap: Snapshot;
  /** The desk shown and edited (none: the desk in use). */
  desk?: string;
  /** Buttons at the right of the row under the arrangement. */
  actions?: ReactNode;
  /** Shown only (arranged in the Arrange window). */
  readOnly?: boolean;
  /** Edits go to this draft, saved by its owner; without one, each edit is
   *  saved at once. */
  draft?: Draft;
  fail: (e: unknown) => void;
  height?: number;
  /** Opens the arrangement in a window of its own (Arrange…, always shown;
   *  the only way to arrange when this one is too narrow to drag in). */
  popOut?: () => void;
}) {
  const km = state.keyboardMouse;
  // Headless devices have no screen.
  const mine = state.peers.filter((p) => !p.contact && !p.cli);
  const meDisplays = km.status.displays.length ? km.status.displays : DEFAULT;
  // The desk shown and edited: the one asked for, else the one in use.
  const desks = km.desks ?? [];
  const desk = desks.find((d) => d.id === deskId) ?? desks.find((d) => d.active);
  const away = !!desk && !desk.active;
  const groups: Screen[] = (draft ? draft.screens : desk ? desk.screens : km.screens)
    .filter((s) => mine.some((p) => p.id === s.device));
  // Only devices here join this desk: found on this network, connected
  // over a local path (networks that block multicast hide devices from
  // discovery), or already linked.
  const here = (p: Peer) =>
    p.lan || p.path === "local" || ["connected", "refused"].includes(km.status.links[p.id]?.state ?? "");
  // A desk not in use: every device may be arranged in it (it is
  // arranged for another place, or another time).
  const unplaced = mine.filter((p) => !groups.some((s) => s.device === p.id) && (away || here(p)));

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
  const [narrow, setNarrow] = useState(false);
  useEffect(() => {
    if (width < COMPACT_BELOW) setNarrow(true);
    else if (width >= COMPACT_BELOW + COMPACT_SLACK) setNarrow(false);
  }, [width]);
  const compact = readOnly || (!!popOut && narrow);
  const HEIGHT = !!popOut && narrow ? 170 : height;
  useEffect(() => { if (drag && !groups.some((s) => s.device === drag.device)) setDrag(null); }, [groups, drag]);

  // A group where it's drawn now (its dragged position while dragging).
  const shown = (g: Screen): Screen => (drag?.device === g.device ? { ...g, x: drag.x, y: drag.y } : g);
  const allRects = (except?: string) => [
    ...meDisplays,
    ...groups.filter((g) => g.device !== except).flatMap((g) => placedRects(g)),
  ];

  // Everything fits, with room around to drag into.
  const fit = (): View => {
    const all = allRects();
    const x0 = Math.min(...all.map((r) => r.x)), y0 = Math.min(...all.map((r) => r.y));
    const x1 = Math.max(...all.map((r) => r.x + r.width)), y1 = Math.max(...all.map((r) => r.y + r.height));
    const margin = Math.max(x1 - x0, y1 - y0) * 0.12;
    const scale = Math.min((width - 2 * PAD) / (x1 - x0 + 2 * margin), (HEIGHT - 2 * PAD) / (y1 - y0 + 2 * margin));
    return { scale, ox: width / 2 - ((x0 + x1) / 2) * scale, oy: HEIGHT / 2 - ((y0 + y1) / 2) * scale };
  };
  const view = drag?.view ?? fit();
  const at = (r: Rect) => ({ left: view.ox + r.x * view.scale, top: view.oy + r.y * view.scale, width: r.width * view.scale, height: r.height * view.scale });

  const start = (e: PointerEvent, g: Screen) => {
    if (compact || (e.target as HTMLElement).closest("button")) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    setDrag({ device: g.device, px: e.clientX, py: e.clientY, x0: g.x, y0: g.y, x: g.x, y: g.y, view: fit() });
  };
  const move = (e: PointerEvent) => {
    if (!drag) return;
    const g = groups.find((s) => s.device === drag.device);
    if (!g) return;
    const x = drag.x0 + (e.clientX - drag.px) / drag.view.scale;
    const y = drag.y0 + (e.clientY - drag.py) / drag.view.scale;
    const to = snapGroup(x, y, g.displays, allRects(g.device), ALIGN_PX / drag.view.scale) ?? { x: drag.x, y: drag.y };
    setDrag({ ...drag, ...to });
  };
  /** Saves the groups that changed, and moves any left unreachable (into
  *  the draft, with one). */
  const save = (now: Screen[], changed: Screen[]) => {
    const all = [...changed, ...reconnect(meDisplays, now)];
    if (draft) {
      draft.set(now.map((g) => all.find((s) => s.device === g.device) ?? g));
      return;
    }
    Promise.all(all.map((s) => api.placeScreen(s.device, { x: s.x, y: s.y }, desk?.id))).catch(fail);
  };
  // A device's displays as a desk knows them (the placeholder if none).
  const displaysOf = (device: string) =>
    desks.flatMap((d) => d.screens).find((s) => s.device === device)?.displays ?? DEFAULT;
  const end = () => {
    if (!drag) return;
    const was = groups.find((g) => g.device === drag.device);
    if (was && (was.x !== drag.x || was.y !== drag.y)) {
      const now = { ...was, x: drag.x, y: drag.y };
      save(groups.map((g) => (g.device === drag.device ? now : g)), [now]);
    }
    setDrag(null);
  };

  const add = (p: Peer) => {
    if (draft) {
      const displays = displaysOf(p.id);
      draft.set([...groups, { device: p.id, ...nextTo(displays, allRects()), displays }]);
      return;
    }
    api.placeScreen(p.id, nextTo(DEFAULT, allRects()), desk?.id).catch(fail);
  };
  const remove = (device: string) => {
    const rest = groups.filter((g) => g.device !== device);
    if (draft) return save(rest, []);
    api.placeScreen(device, null, desk?.id).then(() => save(rest, [])).catch(fail);
  };

  const linkText = (id: string) => {
    if (away) return "";
    const link = km.status.links[id];
    if (km.status.controlling === id) return "In use";
    if (!link || link.state === "offline") return "Waiting";
    if (link.state === "connected") return CONNECTION[link.path] ?? link.path;
    if (link.state === "relayOnly") return "Relay only";
    if (link.state === "notLocal") return "Not on this network";
    return link.why;
  };

  const big = largest(meDisplays);
  return (
    <div className="screen-layout">
      <div className="layout-canvas" ref={box} style={{ height: HEIGHT }} onPointerMove={move} onPointerUp={end} onPointerCancel={end}>
        {meDisplays.map((d, i) => (
          <div key={`me${i}`} className="layout-screen me" style={at(d)}>
            {d === big && <><div className="truncate">{state.me.name}</div><div className="sub">This computer</div></>}
          </div>
        ))}
        {groups.map((g) => {
          const p = mine.find((x) => x.id === g.device)!;
          const s = shown(g);
          const main = largest(g.displays);
          const dragging = drag?.device === g.device;
          return g.displays.map((d, i) => (
            <div key={`${g.device}${i}`} className={`layout-screen ${dragging ? "dragging" : ""} ${compact ? "still" : ""}`} style={at({ ...d, x: d.x + s.x, y: d.y + s.y })}
              onPointerDown={(e) => start(e, g)}>
              {d === main && (
                <>
                  {!compact && <button className="layout-x" title={`Remove ${p.name} from the desk`} aria-label={`Remove ${p.name} from the desk`} onClick={() => remove(g.device)}>
                    <XIcon size={11} />
                  </button>}
                  <div className="truncate">{p.name}</div>
                  <div className="sub truncate">{linkText(g.device)}</div>
                </>
              )}
            </div>
          ));
        })}
      </div>
      {(popOut || actions) && (
        <div className="layout-actions">
          {popOut && <button className="btn" onClick={popOut}><ArrowsOutIcon size={15} />Arrange…</button>}
          {actions && <div className="desk-actions" style={{ marginLeft: "auto" }}>{actions}</div>}
        </div>
      )}
      {!compact && unplaced.length > 0 && (
        <div className="layout-pool">
          {unplaced.map((p) => (
            <button key={p.id} className="layout-chip" onClick={() => add(p)}>
              <PlusIcon size={13} /><DesktopIcon size={15} />{p.name}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
