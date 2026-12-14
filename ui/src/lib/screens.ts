// Arranging screens (keyboard and mouse sharing), as a system's display
// settings do. Each computer is a group of displays (monitors), kept as its
// system has them, moved as one: dropped near the others, it lands with one
// of its displays flush against one of theirs, sharing at least a little of
// an edge, overlapping none. Units: pointer units; this computer's desktop
// box at 0, 0.

export interface Rect { x: number; y: number; width: number; height: number }

/** A computer in the arrangement: where its desktop box is, and its
 *  displays relative to that box. */
export interface Group { x: number; y: number; displays: Rect[] }

export const placed = (g: Group): Rect[] => g.displays.map((d) => ({ ...d, x: d.x + g.x, y: d.y + g.y }));

const overlaps = (a: Rect, b: Rect) =>
  a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y;

const clamp = (v: number, lo: number, hi: number) => Math.min(Math.max(v, lo), hi);

/** Where a `width`×`height` display near (x, y) would sit flush against
 *  each side of `o`, sharing some of that side, aligned with `o`'s edges or
 *  middle when within `align`. */
function sides(x: number, y: number, width: number, height: number, o: Rect, align: number): { x: number; y: number }[] {
  // How much of the side two displays must share to cross between them.
  const share = (a: number, b: number) => Math.max(1, Math.min(100, Math.min(a, b) / 4));
  const sy = share(height, o.height);
  const sx = share(width, o.width);
  const alongY = (v: number) => {
    v = clamp(v, o.y - height + sy, o.y + o.height - sy);
    for (const a of [o.y, o.y + o.height - height, o.y + (o.height - height) / 2]) if (Math.abs(v - a) <= align) return a;
    return v;
  };
  const alongX = (v: number) => {
    v = clamp(v, o.x - width + sx, o.x + o.width - sx);
    for (const a of [o.x, o.x + o.width - width, o.x + (o.width - width) / 2]) if (Math.abs(v - a) <= align) return a;
    return v;
  };
  return [
    { x: o.x + o.width, y: alongY(y) },
    { x: o.x - width, y: alongY(y) },
    { x: alongX(x), y: o.y + o.height },
    { x: alongX(x), y: o.y - height },
  ];
}

/** Where a group with `displays` (relative to its box) dropped with its box
 *  at (x, y) goes: one of its displays flush against one of `others`,
 *  nearest first, none overlapping. Null if nothing fits. */
export function snapGroup(x: number, y: number, displays: Rect[], others: Rect[], align = 0): { x: number; y: number } | null {
  let best: { x: number; y: number; d: number } | null = null;
  for (const d of displays) {
    for (const o of others) {
      for (const c of sides(x + d.x, y + d.y, d.width, d.height, o, align)) {
        const g = { x: Math.round(c.x - d.x), y: Math.round(c.y - d.y), displays };
        if (placed(g).some((p) => others.some((q) => overlaps(p, q)))) continue;
        const dist = Math.hypot(g.x - x, g.y - y);
        if (!best || dist < best.d) best = { x: g.x, y: g.y, d: dist };
      }
    }
  }
  return best && { x: best.x, y: best.y };
}

/** One display's version of [`snapGroup`]. */
export const snap = (x: number, y: number, width: number, height: number, others: Rect[], align = 0) =>
  snapGroup(x, y, [{ x: 0, y: 0, width, height }], others, align);

/** A free spot for a newly added group: right of the rightmost display,
 *  tops aligned. */
export function nextTo(displays: Rect[], others: Rect[]): { x: number; y: number } {
  const right = others.reduce((a, b) => (b.x + b.width > a.x + a.width ? b : a));
  return snapGroup(right.x + right.width, right.y, displays, others) ?? { x: right.x + right.width, y: right.y };
}

/** Whether two displays touch along an edge (the pointer can cross). */
export function touching(a: Rect, b: Rect, tolerance = 2): boolean {
  const overlapY = Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y) > 0;
  const overlapX = Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x) > 0;
  return (overlapY && (Math.abs(a.x + a.width - b.x) <= tolerance || Math.abs(b.x + b.width - a.x) <= tolerance))
    || (overlapX && (Math.abs(a.y + a.height - b.y) <= tolerance || Math.abs(b.y + b.height - a.y) <= tolerance));
}

/** Groups no chain of touching displays links to this computer's (`me`,
 *  placed) — the pointer could never reach them — moved flush against the
 *  rest, nearest first. Returns only the ones that moved. */
export function reconnect<T extends Group>(me: Rect[], groups: T[]): T[] {
  const linked: Rect[] = [...me];
  let left = [...groups];
  for (let grew = true; grew;) {
    grew = false;
    for (const g of left) {
      if (placed(g).some((d) => linked.some((l) => touching(l, d)))) {
        linked.push(...placed(g));
        left = left.filter((x) => x !== g);
        grew = true;
      }
    }
  }
  const moved: T[] = [];
  const dist = (g: Group) => Math.min(...linked.map((l) => Math.hypot(g.x - l.x, g.y - l.y)));
  for (const g of left.sort((a, b) => dist(a) - dist(b))) {
    const to = snapGroup(g.x, g.y, g.displays, linked);
    if (!to) continue;
    const m = { ...g, ...to };
    linked.push(...placed(m));
    moved.push(m);
  }
  return moved;
}
