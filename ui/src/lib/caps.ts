// Capabilities of command-line devices (docs/cli-devices.md): reading and
// writing port lists, and a short summary.

import type { Caps, Ports } from "../types";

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
  return !c.receive && !c.send && !c.browse && !c.ssh_in
    && (c.ssh_out ?? "none") === "none"
    && !c.tunnel?.length && !c.listen?.length;
}

/** How many are given: "4", or "None". */
export function count(c: Caps): string {
  const n = [c.receive, c.send, c.browse, c.ssh_in, (c.ssh_out ?? "none") !== "none", !!c.tunnel?.length, !!c.listen?.length, !!c.from]
    .filter(Boolean).length;
  return n ? `${n}` : "None";
}

/** "Receive · Browse · SSH in · Listening ports 8080". */
export function summary(c: Caps, name: (id: string) => string): string {
  const out: string[] = [];
  if (c.receive) out.push("Receive");
  if (c.send) out.push("Send");
  if (c.browse) out.push("Browse");
  if (c.ssh_in) out.push("SSH in");
  const so = c.ssh_out ?? "none";
  if (so === "any") out.push("SSH out");
  else if (so !== "none") out.push(`SSH out to ${so.only.map(name).join(", ")}`);
  if (c.tunnel?.length) out.push(`Listening ports ${portsText(c.tunnel)}`);
  if (c.listen?.length) out.push(`Incoming ports ${portsText(c.listen)}`);
  if (c.from) out.push(`Only from ${c.from.map(name).join(", ") || "no one"}`);
  return out.length ? out.join(" · ") : "None";
}
