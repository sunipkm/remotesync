// A person's picture: their GitHub avatar (by account ID, public; loading
// it contacts GitHub), else their initial, with an online dot on the corner.

import { useState } from "react";
import type { Presence } from "../lib/presence";

/** Service accounts' IDs start here (no GitHub account, no avatar). */
const SERVICE_BASE = 2 ** 52;

export function Avatar({ id, login, online, presence, size = 28 }: {
  /** The account's numeric ID, as a string. */
  id: string | null;
  login: string;
  /** Shows the status dot: green online, grey offline. `undefined`: none. */
  online?: boolean;
  /** Instead of `online`: green active, amber away, grey offline. */
  presence?: Presence;
  size?: number;
}) {
  const [failed, setFailed] = useState(false);
  const num = id === null ? NaN : Number(id);
  const github = Number.isFinite(num) && num > 0 && num < SERVICE_BASE && !failed;
  const initial = (login.replace(/^@/, "")[0] ?? "?").toUpperCase();
  return (
    <span className="avatar" style={{ width: size, height: size, fontSize: size * 0.45 }}>
      {github
        ? <img src={`https://avatars.githubusercontent.com/u/${num}?s=${size * 2}&v=4`} alt="" draggable={false}
            onError={() => setFailed(true)} />
        : <span aria-hidden="true">{initial}</span>}
      {presence !== undefined
        ? <span className={`avatar-dot ${presence === "active" ? "ok" : presence === "away" ? "warn" : ""}`} />
        : online !== undefined && <span className={`avatar-dot ${online ? "ok" : ""}`} />}
    </span>
  );
}
