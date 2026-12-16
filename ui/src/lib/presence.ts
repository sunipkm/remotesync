// Who's at their computer: a person is active if any of their online
// devices is in use, away if they're all idle (or only terminal-only
// devices are on), offline if none is online; and busy, while online,
// if they asked not to be disturbed.

import type { Peer, Person } from "../types";

export type Presence = "active" | "away" | "busy" | "offline";

export const PRESENCE: Record<Presence, string> = { active: "Active", away: "Away", busy: "Busy", offline: "Offline" };

/** The status colours (`.st-*` in styles.css). */
export const TONE: Record<Presence, string> = { active: "st-active", away: "st-away", busy: "st-busy", offline: "st-offline" };

/** A Do not disturb that hasn't ended. */
export function busyUntil(p: { busyUntilMs?: number | null } | null | undefined, now = Date.now()): number | null {
  return p?.busyUntilMs && p.busyUntilMs > now ? p.busyUntilMs : null;
}

/** "3:02 PM". */
export const clock = (ms: number) => new Date(ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });

/** A person's status line: "Busy until 3:00 PM · In a meeting", "Active". */
export function personStatus(person: Person, presence: Presence, until = false): string {
  if (presence !== "busy") return PRESENCE[presence];
  const end = busyUntil(person);
  const parts = ["Busy" + (until && end ? ` until ${clock(end)}` : "")];
  if (person.busyReason) parts.push(person.busyReason);
  return parts.join(" · ");
}

/** How a device is reached; the relay is the slow one. */
export const PATH: Record<string, string> = { local: "Local", internet: "Internet", relay: "Relay" };

export function presenceOf(devices: Peer[], person?: Person | null): Presence {
  const on = devices.filter((d) => d.online);
  if (on.length === 0) return "offline";
  if (busyUntil(person)) return "busy";
  return on.some((d) => !d.away && !d.cli) ? "active" : "away";
}

/** One device: active, away, or just online (terminal-only). */
export function devicePresence(p: Peer): string {
  if (!p.online) return p.asleep ? "Sleeping" : "Offline";
  return p.cli ? "Online" : p.away ? "Away" : "Active";
}
