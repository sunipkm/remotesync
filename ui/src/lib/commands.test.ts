import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { APP_COMMANDS } from "../api";

// Every command the app registers (src-tauri/src/app.rs) is called as itself,
// not through the engine: a command missing from APP_COMMANDS goes to the
// engine, which doesn't know it, and fails.
describe("app commands", () => {
  it("are all listed in APP_COMMANDS", () => {
    const app = readFileSync(new URL("../../../src-tauri/src/app.rs", import.meta.url), "utf8");
    const list = app.slice(app.indexOf("generate_handler!["), app.indexOf("])", app.indexOf("generate_handler![")));
    const registered = [...list.matchAll(/commands::(\w+)/g)].map((m) => m[1]).filter((c) => c !== "engine");
    expect(registered.length).toBeGreaterThan(10);
    const missing = registered.filter((c) => !APP_COMMANDS.has(c));
    expect(missing).toEqual([]);
  });
});
