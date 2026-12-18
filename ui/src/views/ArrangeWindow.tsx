// The keyboard and mouse arrangement in a window of its own (opened from
// Settings → Keyboard and Mouse when the app's window is too narrow to drag
// screens around in). It follows the app's state like the main window.

import { useEffect, useState } from "react";
import { api, inTauri } from "../api";
import { ScreenLayout, deskLabel } from "../components/ScreenLayout";
import type { Snapshot } from "../types";

export function ArrangeWindow() {
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [error, setError] = useState<string | null>(null);
  // The canvas takes the window's height, less the Done row and padding.
  const [height, setHeight] = useState(window.innerHeight);
  useEffect(() => {
    const on = () => setHeight(window.innerHeight);
    window.addEventListener("resize", on);
    return () => window.removeEventListener("resize", on);
  }, []);
  // The desk arranged: the one asked for, else the one in use.
  const [desk, setDesk] = useState<string | null>(new URLSearchParams(location.search).get("desk"));
  useEffect(() => {
    api.state().then(setSnap).catch((e) => setError(String(e)));
    const off = api.onState(setSnap);
    const offDesk = api.onArrangeDesk(setDesk);
    return () => { off.then((f) => f()); offDesk.then((f) => f()); };
  }, []);
  const shown = snap?.keyboardMouse.desks?.find((d) => d.id === desk) ?? snap?.keyboardMouse.desks?.find((d) => d.active);
  const close = async () => {
    if (!inTauri) return window.close();
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await getCurrentWindow().close();
  };
  return (
    <div className="arrange-window">
      {snap && shown && <h2 className="arrange-title">{deskLabel(shown, snap.peers)}</h2>}
      {snap ? <ScreenLayout snap={snap} desk={shown?.id} fail={(e) => setError(String(e))} height={Math.max(240, height - 152)} /> : <div className="placeholder">{error ?? "Loading…"}</div>}
      {error && snap && <div className="hint" style={{ padding: "0 16px" }}>{error}</div>}
      <div className="foot"><button className="btn primary" onClick={() => close().catch((e) => setError(String(e)))}>Done</button></div>
    </div>
  );
}
