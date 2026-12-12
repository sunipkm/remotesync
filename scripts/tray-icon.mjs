// Renders the macOS menu bar (tray) icon: a template image, i.e. black on
// transparent, which macOS tints to match the menu bar. The glyph is
// Phosphor's PaperPlaneTilt (fill), the same plane as the app's sidebar.
//   node scripts/tray-icon.mjs  →  src-tauri/icons/tray-template.png
import { chromium } from "playwright";
import { readRemoteSync } from "node:fs";

const defs = readRemoteSync("node_modules/@phosphor-icons/react/dist/defs/PaperPlaneTilt.es.js", "utf8");
const fill = defs.slice(defs.indexOf('"fill"'));
const d = fill.match(/d: "([^"]+)"/)[1];
const px = 64;
const browser = await chromium.launch();
const page = await browser.newPage({ viewport: { width: px, height: px } });
await page.setContent(`<html><body style="margin:0;background:transparent">
  <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" width="${px}" height="${px}">
    <path d="${d}" fill="#000"/></svg></body></html>`);
await page.screenshot({ path: "src-tauri/icons/tray-template.png", omitBackground: true });
await browser.close();
console.log("wrote src-tauri/icons/tray-template.png");
