// The call in progress, over the window: with whom, how long, the other
// side's microphone, and Mute and Hang Up.

import { useEffect, useState } from "react";
import { MicrophoneIcon, MicrophoneSlashIcon, PhoneDisconnectIcon } from "@phosphor-icons/react";
import { api } from "../api";

export interface CallView {
  peer: string;
  state: "calling" | "ringing" | "connected";
  /** When it connected (ms). */
  since: number | null;
  muted: boolean;
  peerMuted: boolean;
}

function clock(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

export function CallBar({ call, setMuted, fail }: { call: CallView; setMuted: (m: boolean) => void; fail: (e: unknown) => void }) {
  const [, tick] = useState(0);
  useEffect(() => {
    const t = setInterval(() => tick((n) => n + 1), 1000);
    return () => clearInterval(t);
  }, []);
  const status = call.state === "connected" && call.since !== null
    ? clock(Date.now() - call.since)
    : call.state === "ringing" ? "Ringing…" : "Calling…";
  return (
    <div className="call-bar" role="status">
      <div className="grow truncate">
        <b>{call.peer}</b> · {status}{call.peerMuted ? " · muted" : ""}
      </div>
      <button className={`btn round ${call.muted ? "on" : ""}`} title={call.muted ? "Unmute" : "Mute"} aria-label={call.muted ? "Unmute" : "Mute"}
        aria-pressed={call.muted} disabled={call.state !== "connected"}
        onClick={() => { const m = !call.muted; setMuted(m); api.calls.mute(m).catch(fail); }}>
        {call.muted ? <MicrophoneSlashIcon size={17} /> : <MicrophoneIcon size={17} />}
      </button>
      <button className="btn round danger-fill" title="Hang Up" aria-label="Hang up" onClick={() => api.calls.hangUp().catch(fail)}>
        <PhoneDisconnectIcon size={17} />
      </button>
    </div>
  );
}
