import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";

// The frontend lives in ui/; Tauri loads ui/dist (see src-tauri/tauri.conf.json).
// public/ only holds the mock backend's sample media: dev and screenshots only.
export default defineConfig(({ command }) => ({
  root: "ui",
  publicDir: command === "serve" ? "public" : false,
  plugins: [react()],
  clearScreen: false,
  server: { port: 1420, strictPort: true, watch: { ignored: ["**/src-tauri/**", "**/core/**", "**/target/**"] } },
  build: { outDir: "dist", emptyOutDir: true, target: "es2022" },
  test: { include: ["src/**/*.test.ts"] },
}));
