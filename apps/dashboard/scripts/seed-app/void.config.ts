import { defineConfig } from "void/config";

export default defineConfig({
  cloudflare: {
    name: "__APP_SLUG__",
  },
  database: { dialect: "sqlite" },
  inference: {
    build: "vp build",
    bindings: {
      db: true,
      storage: "FILES",
    },
  },
  worker: { compatibility_date: "2026-09-01" },
});
