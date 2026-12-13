import { defineConfig } from "vite-plus";

export default defineConfig({
  test: {
    include: [
      "docker/**/*.test.ts",
      "e2e/specs/**/*.test.ts",
      ".github/scripts/**/*.test.ts",
    ],
  },
});
