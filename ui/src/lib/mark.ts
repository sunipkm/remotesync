// The app's mark: Phosphor's Devices (a monitor on its stand, and a phone)
// with an ArrowsLeftRight badge on the monitor's bottom-left corner, white on a
// tile in the accent. Used by scripts/icons.mjs for the installed icons (in
// the default violet) and by the app for its logos and the Windows/Linux
// tray icon (in the chosen accent). Plain TypeScript, no imports: Node runs
// it as is.

/** Phosphor's Devices and ArrowsLeftRight (bold), MIT licensed. */
const DEVICES = ["M224,72H212V64a28,28,0,0,0-28-28H40A28,28,0,0,0,12,64v88a28,28,0,0,0,28,28h96v12a28,28,0,0,0,28,28h60a28,28,0,0,0,28-28V100A28,28,0,0,0,224,72ZM40,156a4,4,0,0,1-4-4V64a4,4,0,0,1,4-4H184a4,4,0,0,1,4,4v8H164a28,28,0,0,0-28,28v56Zm188,36a4,4,0,0,1-4,4H164a4,4,0,0,1-4-4V100a4,4,0,0,1,4-4h60a4,4,0,0,1,4,4ZM124,208a12,12,0,0,1-12,12H88a12,12,0,0,1,0-24h24A12,12,0,0,1,124,208Zm88-84a12,12,0,0,1-12,12H188a12,12,0,0,1,0-24h12A12,12,0,0,1,212,124Z"];
const ARROWS = ["M216.49,184.49l-32,32a12,12,0,0,1-17-17L179,188H48a12,12,0,0,1,0-24H179l-11.52-11.51a12,12,0,0,1,17-17l32,32A12,12,0,0,1,216.49,184.49Zm-145-64a12,12,0,0,0,17-17L77,92H208a12,12,0,0,0,0-24H77L88.49,56.49a12,12,0,0,0-17-17l-32,32a12,12,0,0,0,0,17Z"];

/** In a 256 box: Devices at translate(36 30) scale(0.72); the badge on the
 *  monitor's bottom-left corner, clear of the stand. */
const B = { cx: 53, cy: 151, ring: 34, disc: 28, glyph: 40 };

export const DEFAULT_ACCENT = "#7c3aed";

function rgb(hex: string): [number, number, number] {
  const n = parseInt(hex.slice(1), 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}
/** `a` mixed with `b` (0: all a, 1: all b), as #rrggbb. */
function mix(a: string, b: string, t: number): string {
  const [x, y] = [rgb(a), rgb(b)];
  return "#" + x.map((v, i) => Math.round(v + (y[i] - v) * t).toString(16).padStart(2, "0")).join("");
}

const paths = (ds: string[], fill: string) => ds.map((d) => `<path d="${d}" fill="${fill}"/>`).join("");
const devicesG = (fill: string) => `<g transform="translate(36 30) scale(0.72)">${paths(DEVICES, fill)}</g>`;
const arrowsG = (fill: string) =>
  `<g transform="translate(${B.cx - B.glyph / 2} ${B.cy - B.glyph / 2}) scale(${B.glyph / 256})">${paths(ARROWS, fill)}</g>`;

/** The mark on its tile, in a 256 box (no <svg> around it). */
export function markArt(accent: string = DEFAULT_ACCENT, id = "g"): string {
  const from = mix(accent, "#000000", 0.08);
  const to = mix(accent, "#ffffff", 0.3);
  const ring = mix(from, to, 0.35);
  return `<defs><linearGradient id="${id}" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="${from}"/><stop offset="1" stop-color="${to}"/></linearGradient></defs>
  <rect width="256" height="256" rx="54" fill="url(#${id})"/>
  ${devicesG("#fff")}
  <circle cx="${B.cx}" cy="${B.cy}" r="${B.ring}" fill="${ring}"/>
  <circle cx="${B.cx}" cy="${B.cy}" r="${B.disc}" fill="#fff"/>
  ${arrowsG(from)}`;
}

/** The tile filling its square (Windows, Linux, the tray, the app's logos). */
export function markSvg(px: number, accent: string = DEFAULT_ACCENT): string {
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" width="${px}" height="${px}">${markArt(accent)}</svg>`;
}

/** macOS: the tile at 824/1024 of the canvas, centred (Apple's icon grid). */
export function macSvg(px: number, accent: string = DEFAULT_ACCENT): string {
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="${px}" height="${px}">
  <g transform="translate(100 100) scale(${824 / 256})">${markArt(accent)}</g></svg>`;
}

/** macOS menu bar: black on transparent (macOS tints it); the badge's ring
 *  and arrows cut out, so they read in one colour. */
export function templateSvg(px: number): string {
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="20 20 216 216" width="${px}" height="${px}">
  <defs><mask id="m"><rect width="256" height="256" fill="#fff"/><circle cx="${B.cx}" cy="${B.cy}" r="${B.ring}" fill="#000"/></mask>
  <mask id="d"><rect width="256" height="256" fill="#fff"/>${arrowsG("#000")}</mask></defs>
  <g mask="url(#m)">${devicesG("#000")}</g>
  <circle cx="${B.cx}" cy="${B.cy}" r="${B.disc}" fill="#000" mask="url(#d)"/></svg>`;
}
