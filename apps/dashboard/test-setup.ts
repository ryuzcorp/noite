import { mock } from "bun:test";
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
