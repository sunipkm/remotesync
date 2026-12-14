// Arranging screens (keyboard and mouse sharing), as a system's display
// settings do: a screen dropped near the others lands flush against one of
// them, sharing some of an edge, never overlapping any. Layout units: each
// screen's own size; this computer's screen at 0, 0.

export interface Rect { x: number; y: number; width: number; height: number }

const overlaps = (a: Rect, b: Rect) =>
  a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y;

const clamp = (v: number, lo: number, hi: number) => Math.min(Math.max(v, lo), hi);

/** Where a `width`×`height` screen dropped with its top-left at (x, y)
 *  goes: flush against the nearest side of one of `others`, sharing at
 *  least a little of it, aligned with that screen's edges or middle when
 *  close (within `align`), overlapping none. Null if nothing fits. */
export function snap(x: number, y: number, width: number, height: number, others: Rect[], align = 0): { x: number; y: number } | null {
  let best: { x: number; y: number; d: number } | null = null;
  for (const o of others) {
    // How much of the side two screens must share to cross between them.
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
    const candidates = [
      { x: o.x + o.width, y: alongY(y) },
      { x: o.x - width, y: alongY(y) },
      { x: alongX(x), y: o.y + o.height },
      { x: alongX(x), y: o.y - height },
    ];
    for (const c of candidates) {
      const r = { x: Math.round(c.x), y: Math.round(c.y), width, height };
      if (others.some((p) => overlaps(r, p))) continue;
      const d = Math.hypot(r.x - x, r.y - y);
      if (!best || d < best.d) best = { x: r.x, y: r.y, d };
    }
  }
  return best && { x: best.x, y: best.y };
}

/** A free spot for a newly added screen: right of the rightmost one, tops
 *  aligned. */
export function nextTo(width: number, height: number, others: Rect[]): { x: number; y: number } {
  const right = others.reduce((a, b) => (b.x + b.width > a.x + a.width ? b : a));
  return snap(right.x + right.width, right.y, width, height, others) ?? { x: right.x + right.width, y: right.y };
}

/** Whether two screens touch along an edge (the pointer can cross). */
export function touching(a: Rect, b: Rect, tolerance = 2): boolean {
  const overlapY = Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y) > 0;
  const overlapX = Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x) > 0;
  return (overlapY && (Math.abs(a.x + a.width - b.x) <= tolerance || Math.abs(b.x + b.width - a.x) <= tolerance))
    || (overlapX && (Math.abs(a.y + a.height - b.y) <= tolerance || Math.abs(b.y + b.height - a.y) <= tolerance));
}

/** Screens no chain of touching screens links to `me` (the pointer could
 *  never reach them), moved flush against the rest, nearest first.
 *  Returns only the ones that moved. */
export function reconnect<T extends Rect>(me: Rect, screens: T[]): T[] {
  const linked: Rect[] = [me];
  let left = [...screens];
  for (let grew = true; grew;) {
    grew = false;
    for (const s of left) {
      if (linked.some((l) => touching(l, s))) { linked.push(s); left = left.filter((x) => x !== s); grew = true; }
    }
  }
  const moved: T[] = [];
  // Nearest to the linked ones first.
  const dist = (s: Rect) => Math.min(...linked.map((l) => Math.hypot(s.x - l.x, s.y - l.y)));
  for (const s of left.sort((a, b) => dist(a) - dist(b))) {
    const to = snap(s.x, s.y, s.width, s.height, linked);
    if (!to) continue;
    const m = { ...s, ...to };
    linked.push(m);
    moved.push(m);
  }
  return moved;
}
