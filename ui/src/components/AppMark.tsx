// The app's mark in the chosen accent (sign-in, About), and the app's icons
// redrawn to match it: tray, window and shortcuts (Windows), tray and window
// (Linux), Dock (macOS; its menu bar icon is a template macOS tints).

import { useEffect } from "react";
import { api, inTauri, isMac, isWindows } from "../api";
import { DEFAULT_ACCENT, macSvg, markSvg } from "../lib/mark";
import { useAccent } from "../lib/prefs";

export function AppMark({ size }: { size: number }) {
  const accent = useAccent();
  return <span className="app-mark" style={{ width: size, height: size }} aria-hidden="true"
    dangerouslySetInnerHTML={{ __html: markSvg(size, accent) }} />;
}

/** An SVG as PNG bytes, `px` square. */
async function png(svg: string, px: number): Promise<number[]> {
  const img = new Image();
  img.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
  await img.decode();
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = px;
  canvas.getContext("2d")!.drawImage(img, 0, 0, px, px);
  const blob = await new Promise<Blob | null>((r) => canvas.toBlob(r, "image/png"));
  if (!blob) throw new Error("no PNG");
  return [...new Uint8Array(await blob.arrayBuffer())];
}

/** The sizes in the app's icon.ico (scripts/icons.mjs). */
const ICO_SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256];

/** Keeps the app's icons in the accent. For the default accent the
 *  shortcuts and Dock go back to the installed icon. */
export function useTrayAccent() {
  const accent = useAccent();
  useEffect(() => {
    if (!inTauri) return;
    const custom = accent.toLowerCase() !== DEFAULT_ACCENT;
    const mark = (px: number) => png(markSvg(px, accent), px);
    (async () => {
      if (isMac) {
        const dock = custom ? [await png(macSvg(512, accent), 512)] : [];
        return api.setAppIcons(accent, [], [], dock);
      }
      // Windows draws the window's icons at its large icon size (32 px,
      // scaled with the display), sharp rather than shrunk; Linux docks
      // scale a big one.
      const windowPx = isWindows ? Math.round(32 * devicePixelRatio) : 256;
      const ico = isWindows && custom ? await Promise.all(ICO_SIZES.map(mark)) : [];
      return api.setAppIcons(accent, await mark(64), await mark(windowPx), ico);
    })().catch(() => {});
  }, [accent]);
}
