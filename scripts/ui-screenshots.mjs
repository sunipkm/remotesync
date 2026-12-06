// Renders every screen against the mock backend (ui/src/mock.ts) in
// headless Chromium and saves PNGs, for reviewing UI changes:
//   node scripts/ui-screenshots.mjs [outdir]
import { createServer } from "vite";
import { chromium } from "playwright";
import { mkdirSync } from "node:fs";

const out = process.argv[2] ?? "ui-screenshots";
mkdirSync(out, { recursive: true });
const server = await createServer({ configFile: "vite.config.ts", server: { port: 1421 }, logLevel: "error" });
await server.listen();
const browser = await chromium.launch();
const page = await browser.newPage({ viewport: { width: 1040, height: 700 }, deviceScaleFactor: 2 });

const shots = {
  devices: "?view=devices",
  chat: "?view=chat",
  browse: "?view=browse",
  transfers: "?view=transfers",
  settings: "?view=settings",
  "send-dialog": "?view=devices&dialog=send",
  "offer-prompt": "?view=devices&prompt=offer",
  "pair-prompt": "?view=devices&prompt=pair",
};
for (const [name, query] of Object.entries(shots)) {
  await page.goto(`http://localhost:1421/${query}`);
  await page.waitForTimeout(700);
  await page.screenshot({ path: `${out}/${name}.png` });
  console.log(`${out}/${name}.png`);
}
// Interactions: group Browse by kind; select the first device in Send.
await page.goto("http://localhost:1421/?view=browse");
await page.waitForTimeout(500);
await page.locator(".trow .name", { hasText: "Home" }).click();
await page.waitForTimeout(400);
await page.selectOption("select >> nth=1", "kind");
await page.waitForTimeout(300);
await page.screenshot({ path: `${out}/browse-grouped.png` });
await page.goto("http://localhost:1421/?view=devices&dialog=send");
await page.waitForTimeout(500);
await page.locator(".modal .row", { hasText: "bravo" }).click();
await page.waitForTimeout(300);
await page.screenshot({ path: `${out}/send-dialog-paired.png` });
console.log("done");
await browser.close();
await server.close();
