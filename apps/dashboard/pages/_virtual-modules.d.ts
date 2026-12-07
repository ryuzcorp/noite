// Ambient types for Vite virtual modules. `virtual:stylex:runtime` is the
// unplugin's dev-only runtime (see `vite.config.ts` `devMode: "full"` and
// the dev-only import in `layout.tsx`); it exists only under `vite dev`,
// so this shorthand keeps `tsc --noEmit` green without a real declaration.
declare module "virtual:stylex:runtime";
