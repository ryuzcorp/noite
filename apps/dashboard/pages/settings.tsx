import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { installApp, installReady, onInstallReady } from "./_shell/pwa.ts";
import { appBrand } from "./_shell/brand.ts";
import {
  applyThemeMode,
  storedThemeMode,
  THEME_STORAGE_KEY,
  type AppThemeMode,
} from "./_shell/theme.ts";

// Page chrome in StyleX (stack, page title); surfaces and controls are coatx.
const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  title: {
    margin: 0,
    fontSize: "1.5rem",
    lineHeight: 1.25,
    fontWeight: 700,
    letterSpacing: "-0.01em",
    color: colors.foreground,
  },
  aboutName: {
    margin: 0,
    fontSize: "1.125rem",
    fontWeight: 600,
    color: colors.foreground,
  },
});

const MODES: readonly { value: AppThemeMode; label: string }[] = [
  { value: "system", label: "System" },
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
];

// The appearance picker: a segmented control with one segment per mode,
// styled with the coatx segmented-control recipe. Controlled: the checked
// segment follows the `mode` atom, and picking a segment persists the choice
// and swaps the `theme()` classes on `<html>` (see `_shell/theme.ts`). The server
// renders the `system` default; the client restores the stored mode after
// hydration — same as every other atom-backed control.
function AppearanceControl() {
  const mode = atom<AppThemeMode>("system");
  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    mode.set(storedThemeMode());
    applyThemeMode(mode());
    const media = window.matchMedia?.("(prefers-color-scheme: dark)");
    const follow = () => {
      if (mode() === "system") {
        applyThemeMode("system");
      }
    };
    media?.addEventListener("change", follow);
    return () => media?.removeEventListener("change", follow);
  });

  function choose(next: AppThemeMode | null) {
    if (next !== "system" && next !== "light" && next !== "dark") {
      return;
    }
    mode.set(next);
    try {
      window.localStorage.setItem(THEME_STORAGE_KEY, next);
    } catch {
      // Persistence unavailable; the document theme still applies.
    }
    applyThemeMode(next);
  }

  return (
    <section aria-labelledby="appearance-heading" class={card()}>
      <div class={cardHeader()}>
        <h2 id="appearance-heading" class={cardTitle()}>
          Appearance
        </h2>
        <p class={cardDescription()}>
          System follows your phone or computer. Saved on this device.
        </p>
      </div>
      <div class={cardContent()}>
        <SegmentedControl
          aria-label="Theme"
          value={mode()}
          onValueChange={(next) => choose(next)}
          class={segmentedControl()}
        >
          {MODES.map((option) => (
            <SegmentedControlItem
              key={option.value}
              value={option.value}
              class={(state) => segmentedControlItem({ checked: state.checked })}
            >
              {option.label}
            </SegmentedControlItem>
          ))}
        </SegmentedControl>
      </div>
    </section>
  );
}

function InstallControl() {
  const ready = atom(false);
  const busy = atom(false);
  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    ready.set(installReady());
    return onInstallReady(() => ready.set(installReady()));
  });

  // Hidden until the browser offers an install: most desktops never fire
  // `beforeinstallprompt`, and an installed app fires `appinstalled`. The
  // whole section (card included) stays out until then.
  if (!ready()) {
    return null;
  }
  return (
    <section aria-labelledby="install-heading" class={card()}>
      <div class={cardHeader()}>
        <h2 id="install-heading" class={cardTitle()}>
          Install
        </h2>
        <p class={cardDescription()}>
          Adds {appBrand.name} to your home screen for offline starts.
        </p>
      </div>
      <div class={cardContent()}>
        <button
          type="button"
          disabled={busy()}
          onclick={async () => {
            busy.set(true);
            try {
              await installApp();
            } finally {
              busy.set(false);
            }
          }}
          class={button()}
        >
          {busy() ? "Installing…" : "Install app"}
        </button>
      </div>
    </section>
  );
}

export default function Settings() {
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <h1 class={stylex.attrs(styles.title).class}>Settings</h1>
      <AppearanceControl />
      <InstallControl />
      <section aria-labelledby="about-heading" class={card()}>
        <div class={cardHeader()}>
          <h2 id="about-heading" class={cardTitle()}>
            About
          </h2>
        </div>
        <div class={cardContent()}>
          <p class={stylex.attrs(styles.aboutName).class}>{appBrand.name}</p>
          <p class={cardDescription()}>{appBrand.description}</p>
        </div>
      </section>
    </div>
  );
}
