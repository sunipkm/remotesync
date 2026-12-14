// Renders the app's icons from Phosphor's PaperPlaneTilt, the plane the app
// shows (`node scripts/icons.mjs`):
//   - macOS menu bar: tray-template.png, a black template image macOS tints
//     to match the bar. (The macOS app icon, icon.icns, isn't made here.)
//   - Windows and Linux: a blue tile filling its square with a white plane
//     (their taskbars, docks and trays expect the square filled, unlike
//     macOS's inset icons): icon.ico, the PNGs the Linux packages and menu
//     entry use, and tray.png. The PNGs are copied to core/icons, which
//     the core crate embeds.
import { chromium } from "playwright";
import { copyFileSync, readFileSync, writeFileSync } from "node:fs";

const defs = readFileSync("node_modules/@phosphor-icons/react/dist/defs/PaperPlaneTilt.es.js", "utf8");
const plane = defs.slice(defs.indexOf('"fill"')).match(/d: "([^"]+)"/)[1];
const dir = "src-tauri/icons";

const template = (px) => `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" width="${px}" height="${px}">
  <path d="${plane}" fill="#000"/></svg>`;
const tile = (px) => `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" width="${px}" height="${px}">
  <defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#2f7ce6"/><stop offset="1" stop-color="#5aa2ff"/></linearGradient></defs>
  <rect width="256" height="256" rx="54" fill="url(#g)"/>
  <g transform="translate(43 43) scale(0.66)"><path d="${plane}" fill="#fff"/></g></svg>`;

const browser = await chromium.launch();
async function png(svg, px) {
  const page = await browser.newPage({ viewport: { width: px, height: px } });
  await page.setContent(`<html><body style="margin:0;background:transparent">${svg(px)}</body></html>`);
  const buf = await page.screenshot({ omitBackground: true });
  await page.close();
  return buf;
}

writeFileSync(`${dir}/tray-template.png`, await png(template, 64));
const files = [["32x32.png", 32], ["64x64.png", 64], ["128x128.png", 128], ["128x128@2x.png", 256], ["icon.png", 512], ["tray.png", 64]];
for (const [name, px] of files) writeFileSync(`${dir}/${name}`, await png(tile, px));
for (const [name] of files.filter(([n]) => n !== "tray.png")) copyFileSync(`${dir}/${name}`, `core/icons/${name}`);

// icon.ico: PNG-compressed images at the sizes Windows asks for.
const sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256];
const images = [];
for (const px of sizes) images.push(await png(tile, px));
const head = Buffer.alloc(6 + 16 * sizes.length);
head.writeUInt16LE(0, 0); head.writeUInt16LE(1, 2); head.writeUInt16LE(sizes.length, 4);
let offset = head.length;
sizes.forEach((px, i) => {
  const e = 6 + 16 * i;
  head.writeUInt8(px >= 256 ? 0 : px, e); head.writeUInt8(px >= 256 ? 0 : px, e + 1);
  head.writeUInt8(0, e + 2); head.writeUInt8(0, e + 3);
  head.writeUInt16LE(1, e + 4); head.writeUInt16LE(32, e + 6);
  head.writeUInt32LE(images[i].length, e + 8); head.writeUInt32LE(offset, e + 12);
  offset += images[i].length;
});
writeFileSync(`${dir}/icon.ico`, Buffer.concat([head, ...images]));
await browser.close();
console.log("wrote", ["tray-template.png", ...files.map(([n]) => n), "icon.ico"].join(", "));
