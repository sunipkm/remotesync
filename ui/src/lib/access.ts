// A collaborator's access to a user device: SSH, and ports named one by
// one or as ranges (the engine checks the same, core/src/guests.rs).

import type { Guest } from "../types";

/** What's wrong with ports as typed (`5432, 8000-8100, udp/53`), or null. */
export function portsProblem(text: string): string | null {
  for (const part of text.split(",").map((p) => p.trim()).filter(Boolean)) {
    const m = /^(?:(?:udp|tcp)\/)?(\d+)(?:\s*-\s*(\d+))?$/.exec(part);
    const from = m ? Number(m[1]) : NaN;
    const to = m ? Number(m[2] ?? m[1]) : NaN;
    if (!m || from < 1 || to > 65535 || from > to) return `Not a port or range: ${part}`;
  }
  return null;
}

export const accessText = (g: Guest) => [...(g.ssh ? ["SSH"] : []), ...g.ports].join(", ");
