// The app's mark in the chosen accent (sign-in, About), and the tray icon
// redrawn to match it (Windows, Linux).

import { useEffect } from "react";
import { api, inTauri, isMac } from "../api";
import { markSvg } from "../lib/mark";
import { useAccent } from "../lib/prefs";

export function AppMark({ size }: { size: number }) {
  const accent = useAccent();
  return <span className="app-mark" style={{ width: size, height: size }} aria-hidden="true"
    dangerouslySetInnerHTML={{ __html: markSvg(size, accent) }} />;
}

/** The mark as PNG bytes, `px` square. */
async function markPng(accent: string, px: number): Promise<number[]> {
  const img = new Image();
  img.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(markSvg(px, accent))}`;
  await img.decode();
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = px;
  canvas.getContext("2d")!.drawImage(img, 0, 0, px, px);
  const blob = await new Promise<Blob | null>((r) => canvas.toBlob(r, "image/png"));
  return blob ? [...new Uint8Array(await blob.arrayBuffer())] : [];
}

/** Keeps the tray icon in the accent (not on macOS: its menu bar icon is a
 *  template macOS tints). */
export function useTrayAccent() {
  const accent = useAccent();
  useEffect(() => {
    if (!inTauri || isMac) return;
    markPng(accent, 64).then((png) => { if (png.length) return api.setTrayIcon(png); }).catch(() => {});
  }, [accent]);
}
