// The sharing control: a small window that stays on top while this device
// shares a screen or a window in a call, with the share's time and Stop
// Sharing. The app opens it when sharing starts and closes it when sharing
// ends, so that sharing can be stopped while the app's window is hidden or
// covered.

import { useEffect, useState } from "react";
import { MonitorArrowUpIcon } from "@phosphor-icons/react";
import { api } from "../api";

function clock(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

export function ShareControl() {
  const [since] = useState(Date.now());
  const [, tick] = useState(0);
  const [stopping, setStopping] = useState(false);
  const [controlled, setControlled] = useState(false);
  useEffect(() => {
    const t = setInterval(() => tick((n) => n + 1), 1000);
    return () => clearInterval(t);
  }, []);
  // Whether the other device controls the shared screen.
  useEffect(() => {
    let off: (() => void) | undefined;
    api.onCall((c) => { if (c.state === "controlled") setControlled(c.on); }).then((f) => { off = f; });
    return () => off?.();
  }, []);
  return (
    <div className="share-control" data-tauri-drag-region role="status">
      <MonitorArrowUpIcon size={16} className="share-dot" aria-hidden />
      <span className="grow" data-tauri-drag-region>{controlled ? "Controlled" : "Sharing"} · {clock(Date.now() - since)}</span>
      {controlled ? (
        <button className="btn small danger-fill" onClick={() => api.calls.takeBack().catch(() => {})}>
          Take Back Control
        </button>
      ) : (
        <button className="btn small danger-fill" disabled={stopping}
          onClick={() => { setStopping(true); api.calls.stopSharing().catch(() => setStopping(false)); }}>
          Stop Sharing
        </button>
      )}
    </div>
  );
}
