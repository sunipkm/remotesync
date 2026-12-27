import { describe, expect, it } from "vitest";
import { APP_COMMANDS } from "../api";
// The app's command list, as text (Vite's raw import).
import app from "../../../src-tauri/src/app/mod.rs?raw";

// Every command the app registers (src-tauri/src/app/mod.rs) is called as itself,
// not through the engine: a command missing from APP_COMMANDS goes to the
// engine, which doesn't know it, and fails.
describe("app commands", () => {
  it("are all listed in APP_COMMANDS", () => {
    const start = app.indexOf("generate_handler![");
    const list = app.slice(start, app.indexOf("])", start));
    const registered = [...list.matchAll(/commands::(\w+)/g)].map((m) => m[1]).filter((c) => c !== "engine");
    expect(registered.length).toBeGreaterThan(10);
    expect(registered.filter((c) => !APP_COMMANDS.has(c))).toEqual([]);
  });
});
