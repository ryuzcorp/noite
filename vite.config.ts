import { defineConfig } from "vite-plus";

export default defineConfig({
  test: {
    include: [
      "scripts/**/*.test.ts",
      "e2e/specs/**/*.test.ts",
      ".github/scripts/**/*.test.ts",
    ],
  },
});
