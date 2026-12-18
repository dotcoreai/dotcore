import { fileURLToPath, URL } from "node:url";

import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { configDefaults, defineConfig } from "vitest/config";

import { TEST_TIMEOUT_MS } from "./src/test/deadlines";
import { getDevServerConfig } from "./tools/vite-dev-server";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      "@": fileURLToPath(new URL("./src", import.meta.url)),
    },
  },
  server: getDevServerConfig(),
  test: {
    environment: "jsdom",
    pool: "threads",
    // One environment per worker instead of one per file: setting it up was a third of the
    // suite's time. Shared setup and the restore options below clear what a test leaves behind.
    isolate: false,
    unstubEnvs: true,
    unstubGlobals: true,
    restoreMocks: true,

    // Vitest's default fake list minus `setInterval`, which no test needs faked: repeating work is
    // driven with chained `setTimeout`. The shared setup resets jsdom's rendering scheduler, which
    // times animation frames with `setTimeout`, so frames requested under fake timers don't stall.
    fakeTimers: {
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setImmediate",
        "clearImmediate",
        "Date",
        "requestAnimationFrame",
        "cancelAnimationFrame",
        "requestIdleCallback",
        "cancelIdleCallback",
        "hrtime",
        "performance",
      ],
    },

    exclude: [...configDefaults.exclude, "tools/**/*.test.mjs"],
    setupFiles: ["./src/test/setup.ts"],
    // One deadline policy for tests: this limit and the lookup limit in the shared setup.
    testTimeout: TEST_TIMEOUT_MS,
    coverage: {
      provider: "v8",
      reporter: ["text", "html"],
    },
  },
});
