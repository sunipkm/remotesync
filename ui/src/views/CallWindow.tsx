// The call window: the call in progress in a window of its own, as in other
// call programs. It shows with whom, how long, both microphones, the share,
// the other device's request to control the shared screen, and Mute, Share
// Screen and Hang Up. The app opens it when a call starts and closes it when
// the call ends; closing it hangs up.

import { useEffect, useState } from "react";
import {
  HandPointingIcon, MicrophoneIcon, MicrophoneSlashIcon, MonitorArrowUpIcon, PhoneDisconnectIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import type { CallState } from "../types";
import { callStatus } from "../components/CallBar";

export function CallWindow() {
  const [call, setCall] = useState<CallState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [, tick] = useState(0);
  useEffect(() => {
    let off: (() => void) | undefined;
    api.onCallState(setCall).then((f) => { off = f; });
    api.calls.state().then(setCall).catch(() => {});
    const t = setInterval(() => tick((n) => n + 1), 1000);
    return () => { off?.(); clearInterval(t); };
  }, []);
  const fail = (e: unknown) => setError(String(e));

  if (!call) return <div className="call-window" />;
  const connected = call.stage === "connected";
  return (
    <div className="call-window">
      <div className="call-stage">
        <span className="call-portrait" aria-hidden="true">{(call.peer.replace(/^@/, "")[0] ?? "?").toUpperCase()}</span>
        <div className="call-name truncate">{call.peer}</div>
        <div className="call-status" role="status">
          {callStatus(call)}
          {call.peerMuted && <> · <MicrophoneSlashIcon size={13} aria-hidden /> Muted</>}
        </div>
      </div>

      {call.controlRequested && (
        <div className="call-notice" role="alert">
          <HandPointingIcon size={18} aria-hidden />
          <div className="grow">
            {call.peer} asks to control your shared screen.
            Take Back Control ends it at any time.
          </div>
          <div className="call-notice-actions">
            <button className="btn small primary" onClick={() => api.calls.answerControl(true).catch(fail)}>Allow</button>
            <button className="btn small" onClick={() => api.calls.answerControl(false).catch(fail)}>Decline</button>
          </div>
        </div>
      )}
      {call.sharing && !call.controlRequested && (
        <div className="call-notice">
          <MonitorArrowUpIcon size={18} className="share-dot" aria-hidden />
          <div className="grow">{call.controlled ? `${call.peer} controls your shared screen.` : "You are sharing."}</div>
          {call.controlled && (
            <button className="btn small danger-fill" onClick={() => api.calls.takeBack().catch(fail)}>Take Back Control</button>
          )}
        </div>
      )}
      {error && <div className="call-error" role="alert">{error}</div>}

      <div className="call-controls">
        <button className={`call-control ${call.muted ? "on" : ""}`} aria-pressed={call.muted} disabled={!connected}
          onClick={() => api.calls.mute(!call.muted).catch(fail)}>
          <span className="call-control-icon">{call.muted ? <MicrophoneSlashIcon size={22} /> : <MicrophoneIcon size={22} />}</span>
          {call.muted ? "Unmute" : "Mute"}
        </button>
        <button className={`call-control ${call.sharing ? "on" : ""}`} aria-pressed={call.sharing} disabled={!connected}
          onClick={() => { setError(null); (call.sharing ? api.calls.stopSharing() : api.calls.share()).catch(fail); }}>
          <span className="call-control-icon"><MonitorArrowUpIcon size={22} /></span>
          {call.sharing ? "Stop Sharing" : "Share Screen"}
        </button>
        <button className="call-control hang-up" onClick={() => api.calls.hangUp().catch(fail)}>
          <span className="call-control-icon"><PhoneDisconnectIcon size={22} /></span>
          Hang Up
        </button>
      </div>
    </div>
  );
}
