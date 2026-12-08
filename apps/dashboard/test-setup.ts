import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { mock } from "bun:test";

// Interactive `ilha/test` mounts (`render`) need DOM globals; HTML-only
// assertions (`renderHtml`) do not. Registration is idempotent, so every
// test file can rely on the preload alone. The URL keeps client-side router
// reads (`useRouter().path`) working under the global window; without it
// they throw on `about:blank`.
await GlobalRegistrator.register({ url: "http://localhost/" });
// The PWA entry loads only in a real browser (`layout.tsx` gates it on
// `window`, which tests now define): stub the Vite-only virtual module it
// pulls in so the import resolves under `bun test`.
mock.module("virtual:pwa-register", () => ({ registerSW: () => {} }));

import * as stylex from "@stylexjs/stylex";

// `bun test` runs without the StyleX compiler, whose babel plugin normally
// turns `stylex.create()` into class maps at build time (see
// `vite.config.ts`). The published `@stylexjs/stylex` runtime throws on a
// raw `create()` call, so stub it to the identity: `attrs()` (real, kept via
// the spread) tolerates the raw objects without throwing, and tests assert
// markup — never the compiled class names. Real CSS only comes from
// `bun run dev` / `bun run build`.
mock.module("@stylexjs/stylex", () => ({
  ...stylex,
  create: (styles: Record<string, unknown>) => styles,
}));
