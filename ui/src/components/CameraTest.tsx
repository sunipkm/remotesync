// The camera's test under Settings → Calls: the picture a call would send,
// shown on this device alone. It also makes macOS ask for the camera before
// the first call.

import { useEffect, useRef, useState, type ReactNode } from "react";
import { api } from "../api";
import { VideoPlayer, parseFrame } from "../lib/video";
import { CameraDeclined } from "./CameraDeclined";

/** How long the picture is shown, unless stopped before. */
const SHOWN_FOR = 30000;

export function CameraTest({ none, fail, row }: {
  /** No camera is connected. */
  none: boolean;
  fail: (e: unknown) => void;
  row: (control: ReactNode) => ReactNode;
}) {
  const [testing, setTesting] = useState(false);
  const [drawn, setDrawn] = useState(false);
  const [declined, setDeclined] = useState(false);
  const canvas = useRef<HTMLCanvasElement>(null);
  // The camera closes with the page.
  useEffect(() => {
    if (!testing || !canvas.current) return;
    let over = false;
    const player = new VideoPlayer(canvas.current, () => { api.calls.keyframes().catch(() => {}); }, () => setDrawn(true));
    const end = (e: unknown) => { if (!over) { fail(e); setTesting(false); } };
    api.calls.testCamera((message) => {
      const f = over ? null : parseFrame(message);
      if (f) player.push(f.keyframe, f.micros, f.data);
    }, (f) => {
      if (over) return;
      if (f.declined) { setDeclined(true); setTesting(false); } else end(f.why);
    }).catch(end);
    return () => { over = true; player.close(); setDrawn(false); api.calls.stopCameraTest().catch(() => {}); };
  }, [testing]); // eslint-disable-line react-hooks/exhaustive-deps
  // Counted from the first picture: macOS may ask for the camera before it.
  useEffect(() => {
    if (!drawn) return;
    const t = setTimeout(() => setTesting(false), SHOWN_FOR);
    return () => clearTimeout(t);
  }, [drawn]);
  return (
    <>
      {row(
        <button className="btn" disabled={(none && !testing) || !VideoPlayer.supported()}
          onClick={() => { setDeclined(false); setTesting(!testing); }}>{testing ? "Stop" : "Test"}</button>,
      )}
      {testing && <canvas ref={canvas} className="camera-test" hidden={!drawn} aria-label="Your video" />}
      {declined && <CameraDeclined fail={fail} />}
    </>
  );
}
