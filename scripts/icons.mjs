// Renders the installed icons from the app's mark (ui/src/lib/mark.ts), in
// the default violet (`node scripts/icons.mjs`):
//   - Windows and Linux: the tile filling its square (their taskbars, docks
//     and trays expect that): icon.ico, the PNGs the Linux packages, menu
//     entry and notifications use (copied to core/icons, which the core
//     crate embeds), and tray.png (the app redraws it in the chosen accent).
//   - macOS: icon.icns, the tile inset in Apple's icon grid; and the menu bar
//     icon tray-template.png, the mark in black for macOS to tint.
//   - The server's pages: server/src/site/icons/mark.svg.
import { chromium } from "playwright";
import { copyFileSync, writeFileSync } from "node:fs";
import { DEFAULT_ACCENT, macSvg, markArt, markSvg, templateSvg } from "../ui/src/lib/mark.ts";

const dir = "src-tauri/icons";
const browser = await chromium.launch();
async function png(svg, px) {
  const page = await browser.newPage({ viewport: { width: px, height: px } });
  await page.setContent(`<html><body style="margin:0;background:transparent">${svg(px)}</body></html>`);
  const buf = await page.screenshot({ omitBackground: true });
  await page.close();
  return buf;
}

writeFileSync(`${dir}/tray-template.png`, await png(templateSvg, 64));
const files = [["32x32.png", 32], ["64x64.png", 64], ["128x128.png", 128], ["128x128@2x.png", 256], ["icon.png", 512], ["tray.png", 64]];
for (const [name, px] of files) writeFileSync(`${dir}/${name}`, await png(markSvg, px));
for (const [name] of files.filter(([n]) => n !== "tray.png")) copyFileSync(`${dir}/${name}`, `core/icons/${name}`);

// icon.ico: PNG-compressed images at the sizes Windows asks for.
const sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256];
const images = [];
for (const px of sizes) images.push(await png(markSvg, px));
const head = Buffer.alloc(6 + 16 * sizes.length);
head.writeUInt16LE(0, 0); head.writeUInt16LE(1, 2); head.writeUInt16LE(sizes.length, 4);
let offset = head.length;
sizes.forEach((px, i) => {
  const e = 6 + 16 * i;
  head.writeUInt8(px >= 256 ? 0 : px, e); head.writeUInt8(px >= 256 ? 0 : px, e + 1);
  head.writeUInt16LE(1, e + 4); head.writeUInt16LE(32, e + 6);
  head.writeUInt32LE(images[i].length, e + 8); head.writeUInt32LE(offset, e + 12);
  offset += images[i].length;
});
writeFileSync(`${dir}/icon.ico`, Buffer.concat([head, ...images]));

// icon.icns: PNG entries by type (icp4 16, icp5 32, ic12 32@2x, ic07 128,
// ic13 128@2x, ic08 256, ic14 256@2x, ic09 512, ic10 512@2x).
const icns = [["icp4", 16], ["icp5", 32], ["ic12", 64], ["ic07", 128], ["ic13", 256], ["ic08", 256], ["ic14", 512], ["ic09", 512], ["ic10", 1024]];
const parts = [];
for (const [type, px] of icns) {
  const data = await png(macSvg, px);
  const h = Buffer.alloc(8);
  h.write(type, 0, "ascii"); h.writeUInt32BE(data.length + 8, 4);
  parts.push(h, data);
}
const body = Buffer.concat(parts);
const top = Buffer.alloc(8);
top.write("icns", 0, "ascii"); top.writeUInt32BE(body.length + 8, 4);
writeFileSync(`${dir}/icon.icns`, Buffer.concat([top, body]));

await browser.close();

// The server's pages show the mark inline (they load nothing).
writeFileSync("server/src/site/icons/mark.svg",
  `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">${markArt(DEFAULT_ACCENT, "rs-mark")}</svg>\n`);

console.log("wrote", ["tray-template.png", ...files.map(([n]) => n), "icon.ico", "icon.icns", "mark.svg"].join(", "));
