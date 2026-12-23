// The call in progress, over the main window: with whom and how long, and
// Show Call, which brings the call window to the front (the call's controls
// are there).

import { useEffect, useState } from "react";
import { PhoneIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { CallState } from "../types";

function clock(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

/** How the call stands, in words: its time once connected. */
export function callStatus(call: CallState): string {
  switch (call.stage) {
    case "connected": return call.since === null ? "Connected" : clock(Date.now() - call.since);
    case "ringing": return "Ringing…";
    case "connecting": return "Connecting…";
    default: return "Calling…";
  }
}

export function CallBar({ call, fail }: { call: CallState; fail: (e: unknown) => void }) {
  const [, tick] = useState(0);
  useEffect(() => {
    const t = setInterval(() => tick((n) => n + 1), 1000);
    return () => clearInterval(t);
  }, []);
  return (
    <div className="call-bar" role="status">
      <PhoneIcon size={16} className="call-bar-icon" aria-hidden />
      <div className="grow truncate">
        <b>{call.peer}</b> · {callStatus(call)}{call.sharing ? (call.controlled ? " · Controlled" : " · Sharing") : ""}
      </div>
      <button className="btn small primary" onClick={() => api.calls.show().catch(fail)}>Show Call</button>
    </div>
  );
}
