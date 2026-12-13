import path from "node:path";

import { defineConfig } from "vite-plus";

const root = import.meta.dirname;

export default defineConfig({
  resolve: {
    alias: {
      "cloudflare:workers": path.join(root, "cloudflare-workers-stub.ts"),
    },
  },
  ssr: {
    noExternal: true,
  },
  test: {
    setupFiles: ["./test-setup.ts"],
    deps: {
      inline: [/.*/u],
    },
  },
});
