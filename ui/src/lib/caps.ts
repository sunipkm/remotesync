// Capabilities of managed devices (docs/CAPABILITIES.md): reading and
// writing port lists, and a short summary.

import type { Caps, Desktop, Gets, Names, Ports } from "../types";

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

const some = (n: Names | undefined) => (n ?? "none") !== "none";

const LEVELS: Desktop[] = ["none", "view", "control"];

/** The lesser of two Remote Desktop levels (mirrors the Rust `min`). */
export function lesserDesktop(a: Desktop | undefined, b: Desktop | undefined): Desktop {
  return LEVELS[Math.min(LEVELS.indexOf(a ?? "none"), LEVELS.indexOf(b ?? "none"))] ?? "none";
}

const hasDesktop = (d: Desktop | undefined) => (d ?? "none") !== "none";

export function isEmpty(c: Caps): boolean {
  return !c.receive && !c.send && !c.browse
    && (c.ssh_out ?? "none") === "none"
    && !c.tunnel?.length && !c.listen?.length && !c.ssh_in?.length
    && !c.stream_in && !some(c.services) && !some(c.topics) && !some(c.commands) && !c.manage
    && !hasDesktop(c.desktop);
}

/** How many are given: "4", or "None". */
export function count(c: Caps): string {
  const n = [c.receive, c.send, c.browse, (c.ssh_out ?? "none") !== "none", !!c.tunnel?.length, !!c.listen?.length,
    c.stream_in, some(c.services), some(c.topics), some(c.commands), c.manage, hasDesktop(c.desktop)]
    .filter(Boolean).length;
  return n ? `${n}` : "None";
}

/** "gps/, temp/", "any", or "" (none). */
export function namesText(n: Names | undefined): string {
  if (!n || n === "none") return "";
  if (n === "any") return "any";
  return n.only.join(", ");
}

/** The names `text` lists, or why it doesn't read. */
export function parseNames(text: string): { names: Names } | { error: string } {
  const t = text.trim();
  if (t === "" || t.toLowerCase() === "none") return { names: "none" };
  if (t.toLowerCase() === "any") return { names: "any" };
  const only = t.split(/[\s,]+/).filter(Boolean);
  const bad = only.find((x) => x.length > 64);
  return bad ? { error: `Too long: ${bad}` } : { names: { only } };
}

/** What both allow (mirrors the Rust `Names::intersect`). */
export function intersectNames(a: Names | undefined, b: Names | undefined, prefix: boolean): Names {
  if (!a || !b || a === "none" || b === "none") return "none";
  if (a === "any") return b;
  if (b === "any") return a;
  const within = (x: string, of: string[]) => of.some((y) => (prefix ? x.startsWith(y) : x === y));
  const out = [...a.only.filter((x) => within(x, b.only))];
  for (const y of b.only) if (within(y, a.only) && !out.includes(y)) out.push(y);
  return out.length ? { only: out } : "none";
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
  if (accept === "any") g = sponsor !== null && sponsor === account
    ? { receive: true, send: true, browse: true, tunnel: [ANY_PORT], listen: [ANY_PORT], stream_in: true, services: "any", topics: "any", commands: "any", desktop: "control" }
    : null;
  else g = accept.selection.find((e) => "person" in e.who && String(e.who.person) === account)?.gets ?? null;
  if (!g) return null;
  return {
    receive: !!g.receive && !!caps.receive,
    send: !!g.send && !!caps.send,
    browse: !!g.browse && !!caps.browse,
    tunnel: intersect(g.tunnel, caps.tunnel),
    listen: intersect(g.listen, caps.listen),
    stream_in: !!g.stream_in && !!caps.stream_in,
    services: intersectNames(g.services, caps.services, false),
    topics: intersectNames(g.topics, caps.topics, true),
    commands: intersectNames(g.commands, caps.commands, true),
    desktop: lesserDesktop(g.desktop, caps.desktop),
  };
}

/** `caps` as saved: an entry's parts the device itself lacks are dropped
 *  (they'd come back unasked if it got them later). */
/** The fields of an entry's part that this version knows; any other is a
 * later version's, kept as it is. */
const KNOWN_GETS = ["receive", "send", "browse", "tunnel", "listen", "stream_in", "services", "topics", "commands", "desktop"];

function later(gets: Gets): Partial<Gets> {
  return Object.fromEntries(Object.entries(gets).filter(([k]) => !KNOWN_GETS.includes(k)));
}

export function normalize(caps: Caps): Caps {
  const accept = caps.accept ?? "any";
  if (accept === "any") return caps;
  return {
    ...caps,
    accept: {
      selection: accept.selection.map((e) => ({
        ...e,
        gets: {
          ...later(e.gets),
          ...(e.gets.receive && caps.receive ? { receive: true } : {}),
          ...(e.gets.send && caps.send ? { send: true } : {}),
          ...(e.gets.browse && caps.browse ? { browse: true } : {}),
          ...(e.gets.tunnel?.length && caps.tunnel?.length ? { tunnel: e.gets.tunnel } : {}),
          ...(e.gets.listen?.length && caps.listen?.length ? { listen: e.gets.listen } : {}),
          ...(e.gets.stream_in && caps.stream_in ? { stream_in: true } : {}),
          ...(some(e.gets.services) && some(caps.services) ? { services: e.gets.services } : {}),
          ...(some(e.gets.topics) && some(caps.topics) ? { topics: e.gets.topics } : {}),
          ...(some(e.gets.commands) && some(caps.commands) ? { commands: e.gets.commands } : {}),
          ...(hasDesktop(lesserDesktop(e.gets.desktop, caps.desktop)) ? { desktop: lesserDesktop(e.gets.desktop, caps.desktop) } : {}),
        },
      })),
    },
  };
}
