import type { CallDevice } from "../types";

/** The devices to choose from: the connected ones, and the one chosen even
 *  while it is not connected. */
export function deviceOptions(chosen: CallDevice | undefined, connected: CallDevice[]): (CallDevice & { connected: boolean })[] {
  const all = connected.map((d) => ({ ...d, connected: true }));
  return chosen && !connected.some((d) => d.id === chosen.id) ? [...all, { ...chosen, connected: false }] : all;
}

/** The meter's bar (0 to 1) for a loudest sample (0 to 1): 60 dB, evenly. */
export function meter(level: number): number {
  return level <= 0 ? 0 : Math.min(1, Math.max(0, 1 + (20 * Math.log10(level)) / 60));
}
