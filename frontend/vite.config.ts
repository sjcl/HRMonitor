import { fileURLToPath, URL } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vitest/config";
import { appName } from "./build/brand.ts";
import { buildWorkersHeaders } from "./build/headers.ts";

/**
 * Emits `_headers` for Cloudflare Workers Static Assets (wrangler.jsonc).
 * Generated from config/security-headers.json on every build, so the headers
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

/**
 * Puts the service name from config/brand.json into index.html (`%APP_NAME%`)
 * while Vite transforms the page, in dev and build alike. The app reads the
 * same value through `__APP_NAME__` (`define` below, see src/lib/brand.ts).
 */
function brandHtml(name: string): Plugin {
  return {
    name: "hrmonitor-brand-html",
    transformIndexHtml: {
      order: "pre",
      handler: (html) => html.replaceAll("%APP_NAME%", name),
    },
  };
}

const APP_NAME = appName();

// In production a Cloudflare Worker serves `dist/` (wrangler.jsonc) and a
// Workers Route sends `/api/*` past it to the origin (nginx), so the browser
// only ever sees one origin and no build-time API base URL is needed. nginx
// can serve the same `dist/` too (docker compose, or the origin on its own). The dev proxy
// below reproduces that same-origin arrangement against locally running
// services, which keeps cookie behaviour identical between dev and prod.
export default defineConfig({
  plugins: [react(), tailwindcss(), workersHeaders(), brandHtml(APP_NAME)],
  define: {
    __APP_NAME__: JSON.stringify(APP_NAME),
  },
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
