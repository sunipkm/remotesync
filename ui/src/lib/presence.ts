// Who's at their computer: a person is active if any of their online
// devices is in use, away if they're all idle (or only terminal-only
// devices are on), offline if none is online.

import type { Peer } from "../types";

export type Presence = "active" | "away" | "offline";

export const PRESENCE: Record<Presence, string> = { active: "Active", away: "Away", offline: "Offline" };

/** How a device is reached; the relay is the slow one. */
export const PATH: Record<string, string> = { local: "Local", internet: "Internet", relay: "Relay" };

export function presenceOf(devices: Peer[]): Presence {
  const on = devices.filter((d) => d.online);
  if (on.length === 0) return "offline";
  return on.some((d) => !d.away && !d.cli) ? "active" : "away";
}

/** One device: active, away, or just online (terminal-only). */
export function devicePresence(p: Peer): string {
  if (!p.online) return p.asleep ? "Sleeping" : "Offline";
  return p.cli ? "Online" : p.away ? "Away" : "Active";
}
