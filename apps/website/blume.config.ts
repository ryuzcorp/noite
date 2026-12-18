import { defineConfig } from "blume";
import { posthog } from "blume/analytics";

const INTER = {
  name: "Inter",
  variants: [
    {
      src: "./node_modules/@fontsource-variable/inter/files/inter-latin-wght-normal.woff2",
      style: "normal",
      weight: "100..900",
    },
  ],
} as const;

const PLEX_MONO = "./node_modules/@fontsource/ibm-plex-mono/files";

export default defineConfig({
  // PostHog, injected by Blume in production builds only (`blume dev` stays
  // clean). The project key is public and write-only.
  analytics: [
    posthog({
      defaults: "2026-05-30",
      host: "https://eu.i.posthog.com",
      key: "phc_tK7beVmX5qMx6tsBxVQdWATWMQcPpEV4iSYGu8nrNHyG",
    }),
  ],
  deployment: {
    site: "https://noite.now",
  },
  description:
    "Self-host Workers on Cello. Deploy with Git or Void, preview branches in isolation and compare two commits with Noite Replay.",
  // Header GitHub icon and "Edit on GitHub" page links.
  github: { dir: "apps/website", owner: "ryuzcorp", repo: "noite" },
  // currentColor mark (public/logo.svg): Blume inlines it, so it follows
  // the theme and the transparent header.
  logo: { image: "/logo.svg", text: "Noite" },
  navigation: {
    actions: [
      { href: "/introduction", label: "Docs" },
      { href: "/apps/replay", label: "Replay" },
      { href: "/reference/mcp", label: "MCP" },
    ],
    cta: { href: "https://app.noite.now", label: "Console" },
  },
  theme: {
    accent: {
      dark: "oklch(91% 0.096 180.426)",
      light: "oklch(51% 0.096 186.391)",
    },
    background: { dark: "#060d19" },
    // Blume's defaults (Inter, IBM Plex Mono), but from Fontsource packages
    // instead of Google Fonts, so the build never fetches fonts over the
    // network (fonts.gstatic.com flakes in CI).
    fonts: {
      body: INTER,
      display: INTER,
      mono: {
        name: "IBM Plex Mono",
        variants: [400, 500, 600].map((weight) => ({
          src: `${PLEX_MONO}/ibm-plex-mono-latin-${weight}-normal.woff2`,
          weight,
        })),
      },
    },
  },
  title: "Noite",
});
