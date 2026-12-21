import { basisPlugins, basisPreset, basisTest } from "@basis/ui/preset";
import { defineConfig } from "vite-plus";

/* The FastAPI backend runs beside Vite (scripts/dev.sh starts both). Basis UI's preset answers /api from fixtures
 * unless BASIS_API_URL is set, and removes the /api prefix when it is. This app's FastAPI routes keep the prefix, in
 * development and in a release alike, so BASIS_API_URL is always set here and the proxy below replaces the preset's. */
const backend = (process.env["BASIS_API_URL"] ??= "http://127.0.0.1:8000");

export default defineConfig({
  ...basisPreset(),
  plugins: basisPlugins(),
  server: {
    host: "0.0.0.0",
    port: 5173,
    strictPort: true,
    proxy: { "/api": { target: backend } },
  },
  test: await basisTest({ browser: false }),
});
