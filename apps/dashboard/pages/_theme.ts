// The theme in one place. coatx scopes its light/dark tokens with
// `theme(mode)` classes on `<html>` (see `void.config.ts`: `htmlAttrs` sets
// the light default and an inline script swaps before first paint, so there
// is no flash). This module keeps those classes in sync at runtime.
import { theme, themeStyle, type ThemeMode } from "coatx/themes.stylex";

import { appBrand } from "./_brand.ts";

export type AppThemeMode = "system" | "light" | "dark";

export const THEME_STORAGE_KEY = "vice-theme";

// The brand accent as the coatx `primary`/`ring` overrides, scoped on the
// layout root (see `layout.tsx`). The hex passes through verbatim —
// `color-mix` derives every hover, ring, and subtle fill from it — so
// rebranding stays a one-line `brand.json` edit.
export function brandThemeStyle(): string | undefined {
  return themeStyle({ colors: { primary: appBrand.accent, ring: appBrand.accent } });
}

// Resolve "system" to the OS mode; explicit modes pass through.
export function resolveThemeMode(mode: AppThemeMode): ThemeMode {
  if (mode !== "system") {
    return mode;
  }
  if (
    typeof window !== "undefined" &&
    window.matchMedia?.("(prefers-color-scheme: dark)").matches === true
  ) {
    return "dark";
  }
  return "light";
}

export function storedThemeMode(): AppThemeMode {
  try {
    const raw = window.localStorage.getItem(THEME_STORAGE_KEY);
    if (raw === "light" || raw === "dark" || raw === "system") {
      return raw;
    }
  } catch {
    // Storage unavailable (private mode); fall through to system.
  }
  return "system";
}

// Swap the `theme()` classes on `<html>`. Mirrors the no-flash inline script
// in `void.config.ts` — keep the classList logic identical. Also pins
// `color-scheme` so scrollbars and form controls follow the app mode, not
// just the OS.
export function applyThemeMode(mode: AppThemeMode): void {
  const resolved = resolveThemeMode(mode);
  const root = document.documentElement;
  root.classList.remove(...theme("light").split(" "), ...theme("dark").split(" "));
  root.classList.add(...theme(resolved).split(" ").filter(Boolean));
  root.style.colorScheme = resolved;
}
