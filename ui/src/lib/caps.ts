// Capabilities of command-line devices (docs/proposals/cli-devices.md): reading and
// writing port lists, and a short summary.

import type { Caps, Gets, Ports } from "../types";

export const ANY_PORT: Ports = [1, 65535];

/** "22, 8000-8100", "any", or "" (none). */
export function portsText(list: Ports[] | undefined): string {
  if (!list?.length) return "";
  if (list.some(([a, b]) => a <= 1 && b >= 65535)) return "any";
  return list.map(([a, b]) => (a === b ? `${a}` : `${a}-${b}`)).join(", ");
}

/** The list `text` names, or why it doesn't read. */
export function parsePorts(text: string): Ports[] | string {
  const t = text.trim().toLowerCase();
  if (t === "" || t === "none") return [];
  if (t === "any") return [ANY_PORT];
  const out: Ports[] = [];
  for (const part of t.split(/[\s,]+/).filter(Boolean)) {
    const m = /^(\d+)(?:-(\d+))?$/.exec(part);
    const a = m ? Number(m[1]) : NaN;
    const b = m ? Number(m[2] ?? m[1]) : NaN;
    if (!m || a < 1 || b > 65535 || a > b) return `Not a port or range: ${part}`;
    out.push([a, b]);
  }
  return out;
}

export function isEmpty(c: Caps): boolean {
  return !c.receive && !c.send && !c.browse
    && (c.ssh_out ?? "none") === "none"
    && !c.tunnel?.length && !c.listen?.length && !c.ssh_in?.length;
}

/** How many are given: "4", or "None". */
export function count(c: Caps): string {
  const n = [c.receive, c.send, c.browse, (c.ssh_out ?? "none") !== "none", !!c.tunnel?.length, !!c.listen?.length]
    .filter(Boolean).length;
  return n ? `${n}` : "None";
}

/** The ports in both lists. */
function intersect(a: Ports[] = [], b: Ports[] = []): Ports[] {
  const out: Ports[] = [];
  for (const [a0, a1] of a) for (const [b0, b1] of b) {
    const lo = Math.max(a0, b0), hi = Math.min(a1, b1);
    if (lo <= hi) out.push([lo, hi]);
  }
  return out;
}

/** What this device (one of `account`'s own) gets on a device with `caps`
 *  whose sponsor is `sponsor`; null if not accepted. Mirrors the Rust
 *  `Caps::granted`: only to offer what the device would allow. */
export function granted(caps: Caps, sponsor: string | null, account: string | null): Gets | null {
  const accept = caps.accept ?? "any";
  let g: Gets | null;
  if (accept === "any") g = sponsor !== null && sponsor === account ? { receive: true, send: true, browse: true, tunnel: [ANY_PORT], listen: [ANY_PORT] } : null;
  else g = accept.selection.find((e) => "person" in e.who && String(e.who.person) === account)?.gets ?? null;
  if (!g) return null;
  return {
    receive: !!g.receive && !!caps.receive,
    send: !!g.send && !!caps.send,
    browse: !!g.browse && !!caps.browse,
    tunnel: intersect(g.tunnel, caps.tunnel),
    listen: intersect(g.listen, caps.listen),
  };
}

/** `caps` as saved: an entry's parts the device itself lacks are dropped
 *  (they'd come back unasked if it got them later). */
export function normalize(caps: Caps): Caps {
  const accept = caps.accept ?? "any";
  if (accept === "any") return caps;
  return {
    ...caps,
    accept: {
      selection: accept.selection.map((e) => ({
        ...e,
        gets: {
          ...(e.gets.receive && caps.receive ? { receive: true } : {}),
          ...(e.gets.send && caps.send ? { send: true } : {}),
          ...(e.gets.browse && caps.browse ? { browse: true } : {}),
          ...(e.gets.tunnel?.length && caps.tunnel?.length ? { tunnel: e.gets.tunnel } : {}),
          ...(e.gets.listen?.length && caps.listen?.length ? { listen: e.gets.listen } : {}),
        },
      })),
    },
  };
}
