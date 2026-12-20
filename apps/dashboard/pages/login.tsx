// Console sign-in through the Noite instance you run: post the instance
// origin, then follow the instance OAuth/Noite ID passkey flow. The last
// instance is remembered in localStorage for the next visit.
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { connectErrorMessage } from "./_console/connect-errors.ts";
import { consoleFetch } from "./_console/console.ts";
import { Note } from "./_shared/ui/ui.tsx";
import { BrandMark } from "./layout.tsx";

export const LAST_INSTANCE_KEY = "noite.lastInstance";
const DOCS_INSTALL_URL = "https://noite.now/self-hosting/install/";

const SIGN_IN_STEPS = [
  { title: "Enter your instance domain", detail: "The Noite instance you run." },
  { title: "Approve with your passkey", detail: "Confirm the sign-in on that instance." },
  { title: "Deploy with Git or Void CLI", detail: "Your console is ready to use." },
] as const;

/** Same-origin console path, else `fallback`. Mirrors the server check so an
 * absent or unsafe `next` falls back to "/" (which opens your instance). */
function sanitizeReturnTo(raw: string | null | undefined, fallback: string): string {
  if (typeof raw !== "string" || raw === "" || !raw.startsWith("/")) {
    return fallback;
  }
  if (raw.startsWith("//") || raw.startsWith("/\\")) {
    return fallback;
  }
  try {
    const parsed = new URL(raw, "https://console.invalid");
    if (parsed.origin !== "https://console.invalid") {
      return fallback;
    }
    const normalized = `${parsed.pathname}${parsed.search}${parsed.hash}`;
    if (normalized.startsWith("//") || normalized.startsWith("/\\")) {
      return fallback;
    }
    return normalized;
  } catch {
    return fallback;
  }
}

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1.5rem",
  },
  brand: {
    width: "2.25rem",
    height: "2rem",
  },
  heading: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  title: {
    margin: 0,
    fontSize: "1.5rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    color: colors.foreground,
  },
  lead: {
    margin: 0,
    fontSize: "0.875rem",
    lineHeight: 1.5,
    color: colors.mutedForeground,
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  action: {
    width: "100%",
    height: "2.75rem",
    gap: "0.5rem",
  },
  foot: {
    margin: 0,
    paddingTop: "1rem",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: colors.border,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  link: {
    color: colors.foreground,
  },
  steps: {
    display: "flex",
    flexDirection: "column",
    gap: "0.625rem",
    margin: 0,
    padding: 0,
    listStyle: "none",
  },
  step: {
    display: "flex",
    alignItems: "flex-start",
    gap: "0.625rem",
  },
  stepNumber: {
    display: "inline-flex",
    alignItems: "center",
    justifyContent: "center",
    width: "1.375rem",
    height: "1.375rem",
    flexShrink: 0,
    borderRadius: "9999px",
    backgroundColor: colors.muted,
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    fontSize: "0.75rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  stepCopy: {
    display: "flex",
    flexDirection: "column",
    gap: "0.1rem",
    minWidth: 0,
  },
  stepTitle: {
    fontSize: "0.8125rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  stepDetail: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
});

export default function Login() {
  const instance = atom("");
  const next = atom<string | null>(null);
  const working = atom(false);
  const problem = atom<string | null>(null);

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    try {
      const saved = window.localStorage.getItem(LAST_INSTANCE_KEY);
      if (saved !== null && saved !== "") {
        instance.set(saved);
      }
    } catch {
      // Storage unavailable; the field stays empty.
    }
    const query = new URLSearchParams(window.location.search);
    const error = query.get("connect_error");
    if (error !== null) {
      problem.set(connectErrorMessage(error));
    }
    const rawNext = query.get("next");
    if (rawNext !== null && rawNext !== "") {
      next.set(rawNext);
    }
  });

  async function signIn(): Promise<void> {
    problem.set(null);
    const rawUrl = instance().trim();
    if (rawUrl === "") {
      problem.set("Enter the instance address.");
      return;
    }
    working.set(true);
    try {
      const response = await consoleFetch("/api/auth/signin", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          instanceUrl: rawUrl,
          next: sanitizeReturnTo(next(), "/"),
        }),
      });
      if (!response.ok) {
        let code = "connect_failed";
        try {
          const body = (await response.json()) as { code?: unknown };
          if (typeof body.code === "string" && body.code !== "") {
            code = body.code;
          }
        } catch {
          // Keep the fallback code for non-JSON errors.
        }
        problem.set(connectErrorMessage(code));
        return;
      }
      const data = (await response.json()) as { authorizeUrl?: unknown };
      if (typeof data.authorizeUrl !== "string" || data.authorizeUrl === "") {
        problem.set("Sign-in could not start.");
        return;
      }
      try {
        window.localStorage.setItem(LAST_INSTANCE_KEY, rawUrl);
      } catch {
        // Persistence unavailable; sign-in still proceeds.
      }
      window.location.assign(data.authorizeUrl);
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Sign-in could not start.");
    } finally {
      working.set(false);
    }
  }

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <BrandMark class={stylex.attrs(styles.brand).class} />
      <div class={stylex.attrs(styles.heading).class}>
        <h1 class={stylex.attrs(styles.title).class}>Welcome to Noite</h1>
        <p class={stylex.attrs(styles.lead).class}>
          Sign in with the Noite instance you run. Your passkey on that instance is all you need.
        </p>
      </div>
      <ol class={stylex.attrs(styles.steps).class} aria-label="How sign-in works">
        {SIGN_IN_STEPS.map((step, index) => (
          <li key={step.title} class={stylex.attrs(styles.step).class}>
            <span class={stylex.attrs(styles.stepNumber).class} aria-hidden="true">
              {index + 1}
            </span>
            <span class={stylex.attrs(styles.stepCopy).class}>
              <span class={stylex.attrs(styles.stepTitle).class}>{step.title}</span>
              <span class={stylex.attrs(styles.stepDetail).class}>{step.detail}</span>
            </span>
          </li>
        ))}
      </ol>
      {problem() === null ? null : (
        <Note tone="destructive" title="Sign-in failed">
          {problem()}
        </Note>
      )}
      <div class={stylex.attrs(styles.field).class}>
        <label class={label()} for="instance">
          Instance domain
        </label>
        <input
          id="instance"
          class={input()}
          type="text"
          autocomplete="off"
          spellcheck={false}
          placeholder="noite.example.com"
          value={instance()}
          disabled={working()}
          oninput={(event) => instance.set((event.target as HTMLInputElement).value)}
          onkeydown={(event) => {
            if ((event as KeyboardEvent).key === "Enter") {
              event.preventDefault();
              void signIn();
            }
          }}
        />
      </div>
      <button
        type="button"
        class={`${button({ size: "lg" })} ${stylex.attrs(styles.action).class}`}
        disabled={working()}
        onclick={() => void signIn()}
      >
        {working() ? "Connecting…" : "Continue with passkey"}
      </button>
      <p class={stylex.attrs(styles.foot).class}>
        No instance yet?{" "}
        <a href={DOCS_INSTALL_URL} class={stylex.attrs(styles.link).class}>
          Install Noite
        </a>
      </p>
    </div>
  );
}
