import { vi } from "vite-plus/test";

// The PWA entry loads only in a real browser (`layout.tsx` gates it on
// `window`, which happy-dom defines): stub the Vite-only virtual module it
// pulls in so the import resolves under `vp test`.
vi.mock("virtual:pwa-register", () => ({ registerSW: () => {} }));

// Vitest runs tests without the StyleX build plugin (see `vite.config.ts`),
// whose transform normally turns `stylex.create()` into compiled class maps.
// Stub `create()` to the identity so `attrs()` tolerates raw style objects
// and tests assert markup cleanly; real CSS comes from `vp dev` / `vp build`.
vi.mock("@stylexjs/stylex", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@stylexjs/stylex")>();
  return {
    ...actual,
    create: (styles: Record<string, unknown>) => styles,
    keyframes: () => "stylex-keyframes",
  };
});
