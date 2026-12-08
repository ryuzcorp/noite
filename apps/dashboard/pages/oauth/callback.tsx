// OAuth callback: the runner redirects here with `?code=&state=` (or
// `?error=`). The page validates the reply against the sessionStorage
// round-trip, exchanges the code for the bearer (memory only), and navigates
// to the stored return route through the Void Router — a full document load
// here would wipe the in-memory session, so the return trip never reloads.
// Errors show a Sign-in button, never a retry loop: `login_required` and
// `consent_required` mean the runner needs the human again.

import { Link, useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { atom, watch } from "ilha";

import { browserEnv, finishCallback } from "../_lib/auth-flow.ts";
import { callbackDescriptionFor, callbackTitleFor } from "../_lib/oauth.ts";
import { Note, PageHeader, Row } from "../_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
});

// Error copy lives in `_lib/oauth.ts` (pure, unit-tested): the page only
// renders it. `invalid_scope`/`invalid_target` name the Project-field fix
// instead of echoing the wire error.

type Status =
  | { readonly state: "working" }
  | { readonly state: "failed"; readonly error: string; readonly description: string };

export default function OAuthCallback() {
  const status = atom<Status>({ state: "working" });
  const router = useRouter();

  watch.once(() => {
    const env = browserEnv();
    if (env === null) {
      status.set({
        state: "failed",
        error: "no_browser",
        description: "Sign-in finishes in the browser. Start again from Sign in.",
      });
      return;
    }
    void finishCallback(env, new URLSearchParams(location.search)).then((result) => {
      if (result.ok) {
        void router.visit(result.returnTo, { replace: true });
        return;
      }
      status.set({ state: "failed", error: result.error, description: result.description });
    });
  });

  const current = status();
  if (current.state === "working") {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Signing in" description="Finishing the sign-in with the runner…" />
        <section aria-label="Signing in" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Contacting the runner</h2>
            <p class={cardDescription()}>Exchanging the authorization code for a token.</p>
          </div>
        </section>
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader title="Sign-in failed" description="The runner did not complete sign-in." />
      <section aria-label="Sign-in failed" class={card()}>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <Note tone="destructive" title={callbackTitleFor(current.error)}>
              {callbackDescriptionFor(current.error, current.description)}
            </Note>
            <Row>
              <Link href="/" class={button()}>
                Sign in again
              </Link>
            </Row>
          </div>
        </div>
      </section>
    </div>
  );
}
