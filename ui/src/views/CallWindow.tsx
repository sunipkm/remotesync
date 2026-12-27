// The call window: the call in progress in a window of its own, as in other
// call programs. It shows with whom, how long, both microphones, the other
// side's video and this side's preview, the share, the other device's
// request to control the shared screen, the devices in use, and Mute, Start
// Video, Share Screen, Devices and Hang Up. The app opens it when a call starts and closes it when the
// call ends; closing it hangs up.

import { useEffect, useRef, useState } from "react";
import {
  GearSixIcon, HandPointingIcon, MicrophoneIcon, MicrophoneSlashIcon, MonitorArrowUpIcon, PhoneDisconnectIcon, SpeakerSlashIcon,
  VideoCameraIcon, VideoCameraSlashIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import type { CallChoice, CallState } from "../types";
import { CallDeviceLists } from "../components/CallDevices";
import { CameraDeclined } from "../components/CameraDeclined";
import { callStatus } from "../components/CallBar";
import { VideoPlayer, parseFrame } from "../lib/video";

export function CallWindow() {
  const [call, setCall] = useState<CallState | null>(null);
  const [error, setError] = useState<string | null>(null);
  // The camera was declined to RemoteSync, as the last attempt found.
  const [declined, setDeclined] = useState(false);
  const [, tick] = useState(0);
  // The devices chosen, while their list is open.
  const [choice, setChoice] = useState<CallChoice | null>(null);
  // Whether each side's picture was drawn (until then, the portrait).
  const [remoteDrawn, setRemoteDrawn] = useState(false);
  const [ownDrawn, setOwnDrawn] = useState(false);
  const remoteCanvas = useRef<HTMLCanvasElement>(null);
  const ownCanvas = useRef<HTMLCanvasElement>(null);
  const players = useRef<{ remote: VideoPlayer; own: VideoPlayer } | null>(null);

  useEffect(() => {
    let off: (() => void) | undefined;
    let offFailed: (() => void) | undefined;
    api.onCallState(setCall).then((f) => { off = f; });
    api.onCameraFailed((f) => { if (f.declined) setDeclined(true); else setError(f.why); }).then((f) => { offFailed = f; });
    api.calls.state().then(setCall).catch(() => {});
    const t = setInterval(() => tick((n) => n + 1), 1000);
    return () => { off?.(); offFailed?.(); clearInterval(t); };
  }, []);

  // The frames, decoded by the web view.
  useEffect(() => {
    if (!VideoPlayer.supported() || !remoteCanvas.current || !ownCanvas.current) return;
    const ask = () => { api.calls.keyframes().catch(() => {}); };
    const remote = new VideoPlayer(remoteCanvas.current, ask, () => setRemoteDrawn(true));
    const own = new VideoPlayer(ownCanvas.current, ask, () => setOwnDrawn(true));
    players.current = { remote, own };
    api.calls.video((message) => {
      const f = parseFrame(message);
      if (f) (f.own ? own : remote).push(f.keyframe, f.micros, f.data);
    }).catch(() => {});
    return () => { remote.close(); own.close(); players.current = null; };
  }, []);

  // A picture that stopped is cleared.
  const peerVideo = !!call?.peerVideo;
  const camera = !!call?.camera;
  useEffect(() => {
    if (!peerVideo) { players.current?.remote.clear(); setRemoteDrawn(false); }
  }, [peerVideo]);
  useEffect(() => {
    if (!camera) { players.current?.own.clear(); setOwnDrawn(false); }
  }, [camera]);

  const fail = (e: unknown) => setError(String(e));
  const connected = call?.stage === "connected";
  const devices = call?.devices ?? null;
  const noMicrophone = devices !== null && devices.microphone === null;
  const noSpeakers = devices !== null && devices.speaker === null;
  const noCamera = devices !== null && devices.cameras.length === 0 && !camera;
  const loadChoice = () => { api.state().then((s) => setChoice(s.calls ?? {})).catch(fail); };
  const showRemote = peerVideo && remoteDrawn;
  const showOwn = camera && ownDrawn;
  return (
    <div className="call-window">
      <div className={`call-stage ${showRemote ? "video" : ""}`}>
        <canvas ref={remoteCanvas} className="call-video" hidden={!showRemote} aria-label={call ? `${call.peer}'s video` : undefined} />
        {call && !showRemote && (
          <>
            <span className="call-portrait" aria-hidden="true">{(call.peer.replace(/^@/, "")[0] ?? "?").toUpperCase()}</span>
            <div className="call-name truncate">{call.peer}</div>
          </>
        )}
        {call && (
          <div className={showRemote ? "call-caption" : "call-status"} role="status">
            {showRemote && <b className="truncate">{call.peer}</b>}
            {showRemote && " · "}
            {callStatus(call)}
            {call.peerSound.muted && <> · <MicrophoneSlashIcon size={13} aria-hidden /> {call.peerSound.noMicrophone ? "No Microphone" : "Muted"}</>}
            {call.peerSound.noSpeakers && <> · <SpeakerSlashIcon size={13} aria-hidden /> No Speakers</>}
          </div>
        )}
        <canvas ref={ownCanvas} className="call-preview" hidden={!showOwn} aria-label="Your video" />
      </div>

      {call?.controlRequested && (
        <div className="call-notice" role="alert">
          <HandPointingIcon size={18} aria-hidden />
          <div className="grow">
            {call.peer} requests control of your shared screen.
            Take Back Control ends it at any time.
          </div>
          <div className="call-notice-actions">
            <button className="btn small primary" onClick={() => api.calls.answerControl(true).catch(fail)}>Allow</button>
            <button className="btn small" onClick={() => api.calls.answerControl(false).catch(fail)}>Decline</button>
          </div>
        </div>
      )}
      {call?.sharing && !call.controlRequested && (
        <div className="call-notice">
          <MonitorArrowUpIcon size={18} className="share-dot" aria-hidden />
          <div className="grow">{call.controlled ? `${call.peer} controls your shared screen.` : "You are sharing."}</div>
          {call.controlled && (
            <button className="btn small danger-fill" onClick={() => api.calls.takeBack().catch(fail)}>Take Back Control</button>
          )}
        </div>
      )}
      {connected && (noMicrophone || noSpeakers) && (
        <div className="call-notice" role="status">
          {noSpeakers ? <SpeakerSlashIcon size={18} aria-hidden /> : <MicrophoneSlashIcon size={18} aria-hidden />}
          <div className="grow">
            {noMicrophone && noSpeakers ? "No microphone and no speakers. You and the other person cannot hear each other."
              : noMicrophone ? "No microphone. The other person cannot hear you."
              : "No speakers. You cannot hear the other person."}
          </div>
        </div>
      )}
      {declined && <CameraDeclined fail={fail} />}
      {choice && devices && (
        <div className="call-notice call-devices" role="group" aria-label="Devices">
          <CallDeviceLists choice={choice} devices={devices} changed={loadChoice} fail={fail}
            row={(label, control) => <label key={label}><span>{label}</span>{control}</label>} />
        </div>
      )}
      {error && <div className="call-error" role="alert">{error}</div>}

      {call && (
        <div className="call-controls">
          <button className={`call-control ${call.muted ? "on" : ""}`} aria-pressed={call.muted} disabled={!connected || noMicrophone}
            onClick={() => api.calls.mute(!call.muted).catch(fail)}>
            <span className="call-control-icon">{call.muted || noMicrophone ? <MicrophoneSlashIcon size={22} /> : <MicrophoneIcon size={22} />}</span>
            {noMicrophone ? "No Microphone" : call.muted ? "Unmute" : "Mute"}
          </button>
          <button className={`call-control ${call.camera ? "on" : ""}`} aria-pressed={call.camera} disabled={!connected || noCamera}
            onClick={() => { setError(null); setDeclined(false); api.calls.camera(!call.camera).catch(fail); }}>
            <span className="call-control-icon">{call.camera ? <VideoCameraIcon size={22} /> : <VideoCameraSlashIcon size={22} />}</span>
            {noCamera ? "No Camera" : call.camera ? "Stop Video" : "Start Video"}
          </button>
          <button className={`call-control ${call.sharing ? "on" : ""}`} aria-pressed={call.sharing} disabled={!connected}
            onClick={() => { setError(null); (call.sharing ? api.calls.stopSharing() : api.calls.share()).catch(fail); }}>
            <span className="call-control-icon"><MonitorArrowUpIcon size={22} /></span>
            {call.sharing ? "Stop Sharing" : "Share Screen"}
          </button>
          <button className={`call-control ${choice ? "on" : ""}`} aria-expanded={!!choice} disabled={!connected || !devices}
            onClick={() => { if (choice) setChoice(null); else loadChoice(); }}>
            <span className="call-control-icon"><GearSixIcon size={22} /></span>
            Devices
          </button>
          <button className="call-control hang-up" onClick={() => api.calls.hangUp().catch(fail)}>
            <span className="call-control-icon"><PhoneDisconnectIcon size={22} /></span>
            Hang Up
          </button>
        </div>
      )}
    </div>
  );
}
