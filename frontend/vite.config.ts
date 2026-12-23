import { fileURLToPath, URL } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vitest/config";
import { buildWorkersHeaders } from "./build/workers-headers.ts";

/**
 * Emits `_headers` for Cloudflare Workers Static Assets (wrangler.jsonc).
 * Generated from nginx/security-headers.conf on every build, so the headers
 * the Worker sends cannot drift from the ones nginx sends.
 */
function workersHeaders(): Plugin {
  return {
    name: "hrmonitor-workers-headers",
    apply: "build",
    generateBundle() {
      this.emitFile({
        type: "asset",
        fileName: "_headers",
        source: buildWorkersHeaders(
          fileURLToPath(new URL(".", import.meta.url)),
        ),
      });
    },
  };
}

// In production a Cloudflare Worker serves `dist/` (wrangler.jsonc) and a
// Workers Route sends `/api/*` past it to the origin (nginx), so the browser
// only ever sees one origin and no build-time API base URL is needed. nginx
// can serve the same `dist/` too (docker compose, or the origin on its own). The dev proxy
// below reproduces that same-origin arrangement against locally running
// services, which keeps cookie behaviour identical between dev and prod.
export default defineConfig({
  plugins: [react(), tailwindcss(), workersHeaders()],
  resolve: {
    alias: {
      "@": fileURLToPath(new URL("./src", import.meta.url)),
    },
  },
  server: {
    port: 3000,
    proxy: {
      // Order matters: the WebSocket gateway is a separate service and its
      // paths sit underneath /api, so it has to be matched first.
      "/api/ws": {
        target: "ws://localhost:3002",
        ws: true,
        changeOrigin: false,
      },
      "/api": {
        target: "http://localhost:3001",
        changeOrigin: false,
      },
      "/healthz": {
        target: "http://localhost:3001",
        changeOrigin: false,
      },
    },
  },
  build: {
    outDir: "dist",
    sourcemap: true,
  },
  test: {
    environment: "jsdom",
    globals: true,
    setupFiles: ["./src/test/setup.ts"],
    include: ["src/**/*.test.{ts,tsx}", "build/**/*.test.ts"],
  },
});
