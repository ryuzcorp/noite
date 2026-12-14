// Home: connect to a Noite runner via OAuth 2.1 Passkey, direct Operator Grant
// (for hosted /api/v1-only HTTPS or SSH tunnels), or headless Break-Glass pairing.
// Credentials live in module closure RAM only — never persisted to disk.

import { Link } from "@ilha/void";
import { Tabs, TabsList, TabsPanel, TabsTab } from "@ilha/ui-sdk/tabs";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import {
  collapsible,
  collapsibleChevron,
  collapsibleContent,
  collapsibleTrigger,
} from "coatx/collapsible";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { tabs, tabsList, tabsPanel, tabsTab } from "coatx/tabs";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { browserEnv, signOut, startInteractiveSignIn } from "./_lib/auth-flow.ts";
import {
  connectionChallenged,
  connectionCodeSubmitted,
  connectionFailed,
  connectionRunnerChanged,
  connectionStart,
  connectionSucceeded,
  type Connection,
} from "./_lib/machines.ts";
import { newVerifier, projectIdFromResource, s256Challenge } from "./_lib/oauth.ts";
import {
  forgetRunner,
  loadRememberedResource,
  loadRememberedRunner,
  loadRememberedScopes,
  rememberPairing,
} from "./_lib/remembered.ts";
import {
  approveCommand,
  connectOperatorGrant,
  exchangeCode,
  normalizeApiBase,
  runnerUrlError,
  RunnerError,
  unpair,
} from "./_lib/runner.ts";
import { SCOPES } from "./_lib/scopes.ts";
import { clearSession, getSession, sessionGrantLabel } from "./_lib/session.ts";
import { bumpSession, readSession } from "./_lib/store.ts";
import { BrandMark } from "./layout.tsx";
import { Mono, Note, PageHeader, Row, StatusBadge, Subtle } from "./_ui.tsx";

const styles = stylex.create({
  shell: {
    display: "flex",
    flexDirection: "column",
    gap: "1.25rem",
    maxWidth: "38rem",
    marginInlineStart: "auto",
    marginInlineEnd: "auto",
    paddingBlockStart: "1rem",
  },
  hero: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
  },
  heroTitleRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.75rem",
  },
  heroTitle: {
    margin: 0,
    fontSize: "1.5rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    color: colors.foreground,
  },
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.875rem",
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  list: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    margin: 0,
    padding: 0,
    listStyle: "none",
  },
  scopeRow: {
    display: "flex",
    alignItems: "flex-start",
    gap: "0.5rem",
  },
  scopeName: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    color: colors.foreground,
  },
  check: {
    width: "1rem",
    height: "1rem",
    marginTop: "0.18rem",
    flexShrink: 0,
    accentColor: colors.primary,
  },
  detailsCard: {
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.5rem",
    padding: "0.625rem 0.75rem",
    backgroundColor: colors.background,
  },
  summaryRow: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    listStyle: "none",
    cursor: "pointer",
    fontSize: "0.875rem",
    fontWeight: 500,
  },
  metaGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(12rem, 1fr))",
    gap: "0.75rem",
    padding: "0.75rem",
    borderRadius: "0.5rem",
    backgroundColor: colors.muted,
  },
  metaLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  metaValue: {
    fontSize: "0.875rem",
    fontWeight: 500,
    color: colors.foreground,
    wordBreak: "break-word",
  },
});

function resourceFor(projectId: string): string {
  const trimmed = projectId.trim();
  return trimmed === "" ? "noite:instance" : `noite:project:${trimmed}`;
}

type AuthTab = "passkey" | "operator" | "breakglass";

function SignInFlow() {
  const activeTab = atom<AuthTab>("passkey");
  const rememberedUrl = atom<string | null>(null);
  const urlInput = atom("");
  const urlProblem = atom<string | null>(null);
  const picked = atom<readonly string[]>(["project:read"]);
  const projectId = atom("");
  const working = atom(false);
  const notice = atom<string | null>(null);

  watch.once(() => {
    const remembered = loadRememberedRunner();
    if (remembered !== null) {
      rememberedUrl.set(remembered);
      urlInput.set(remembered);
      const scopes = loadRememberedScopes().filter((scope) =>
        SCOPES.some((option) => option.scope === scope),
      );
      if (scopes.length > 0) {
        picked.set([...new Set(["project:read", ...scopes])]);
      }
      projectId.set(projectIdFromResource(loadRememberedResource()));
    }
  });

  function toggleScope(scope: string, on: boolean): void {
    if (scope === "project:read") {
      return;
    }
    const next = picked().filter((item) => item !== scope);
    picked.set(on ? [...next, scope] : next);
  }

  async function signIn(): Promise<void> {
    const problem = runnerUrlError(urlInput());
    urlProblem.set(problem);
    if (problem !== null) {
      return;
    }
    const env = browserEnv();
    if (env === null) {
      return;
    }
    const runnerUrl = normalizeApiBase(urlInput());
    const scopes = [...picked()];
    notice.set(null);
    working.set(true);
    try {
      const resource = resourceFor(projectId());
      rememberPairing(runnerUrl, scopes, resource);
      await startInteractiveSignIn(env, { runnerUrl, scopes, resource });
    } catch (error) {
      notice.set(error instanceof Error ? error.message : String(error));
      working.set(false);
    }
  }

  async function leave(): Promise<void> {
    const session = getSession();
    if (session === null) {
      return;
    }
    const env = browserEnv();
    working.set(true);
    try {
      if (session.kind === "oauth" && env !== null) {
        await signOut(env);
      } else if (session.kind === "operator-bearer") {
        clearSession();
      } else {
        try {
          await unpair(session.runnerUrl);
        } catch {
          // Revocation is best-effort on the way out; the session drops either way.
        }
      }
    } finally {
      bumpSession();
      working.set(false);
    }
  }

  const session = readSession();

  if (session !== null) {
    const isOperatorBearer = session.kind === "operator-bearer";
    const pageTitle =
      session.kind === "oauth"
        ? "Runner connected"
        : isOperatorBearer
          ? "Connected with operator grant"
          : "Paired with a runner";
    const cardHeading =
      session.kind === "oauth"
        ? `Signed in to ${session.runnerUrl}`
        : isOperatorBearer
          ? `Connected to ${session.runnerUrl}`
          : `Paired with ${session.runnerUrl}`;
    const leaveLabel = isOperatorBearer
      ? working()
        ? "Disconnecting…"
        : "Disconnect (clear token)"
      : working()
        ? "Signing out…"
        : "Sign out (revoke token)";

    return (
      <div class={stylex.attrs(styles.shell).class}>
        <PageHeader
          title={pageTitle}
          description="Browser-direct connection to the runner's /api/v1 API — no proxy, no standing credentials."
        />
        <section aria-label="Signed in" class={card()}>
          <div class={cardHeader()}>
            <Row>
              <h2 class={cardTitle()}>{cardHeading}</h2>
              <StatusBadge status={session.scope === "" ? "no scopes" : "signed in"} />
            </Row>
            <p class={cardDescription()}>
              {sessionGrantLabel(session)}
              {session.expiresAt === null
                ? " · no expiry metadata"
                : ` · expires ${new Date(session.expiresAt).toLocaleString()}`}
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <div class={stylex.attrs(styles.metaGrid).class}>
                <div>
                  <div class={stylex.attrs(styles.metaLabel).class}>Runner origin</div>
                  <div class={stylex.attrs(styles.metaValue).class}>{session.runnerUrl}</div>
                </div>
                <div>
                  <div class={stylex.attrs(styles.metaLabel).class}>Scopes</div>
                  <div class={stylex.attrs(styles.metaValue).class}>
                    {session.scope === "" ? "no scopes" : session.scope}
                  </div>
                </div>
              </div>
              <Subtle>
                {isOperatorBearer
                  ? "The operator bearer lives in memory only and is never persisted — reloading clears it. Revoke the grant on the runner host when finished."
                  : "The access token lives in memory only — a reload signs back in silently, and only the runner URL is remembered on this device."}
              </Subtle>
              <Row>
                <Link href="/projects" class={button()}>
                  Open projects
                </Link>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void leave()}
                >
                  {leaveLabel}
                </button>
              </Row>
              {isOperatorBearer ? null : (
                <Row>
                  <a href={`${session.runnerUrl}/auth/account`}>Manage passkeys on the runner</a>
                </Row>
              )}
              {rememberedUrl() === null && loadRememberedRunner() === null ? null : (
                <Row>
                  <button
                    type="button"
                    class={button({ variant: "ghost", size: "sm" })}
                    onclick={() => {
                      forgetRunner();
                      rememberedUrl.set(null);
                    }}
                  >
                    Forget remembered URL
                  </button>
                </Row>
              )}
            </div>
          </div>
        </section>
      </div>
    );
  }

  return (
    <div class={stylex.attrs(styles.shell).class}>
      <div class={stylex.attrs(styles.hero).class}>
        <div class={stylex.attrs(styles.heroTitleRow).class}>
          <BrandMark />
          <h1 class={stylex.attrs(styles.heroTitle).class}>Connect to a Noite runner</h1>
        </div>
        <Subtle>
          Browser-direct control plane for Noite. Your token lives in memory only — no proxy, no
          standing credentials on this host.
        </Subtle>
      </div>

      <Tabs
        value={activeTab()}
        onValueChange={(next) => {
          if (next === "passkey" || next === "operator" || next === "breakglass") {
            activeTab.set(next);
          }
        }}
        class={tabs()}
      >
        <TabsList aria-label="Sign-in method" class={tabsList({ variant: "line" })}>
          <TabsTab
            value="passkey"
            class={(state) => tabsTab({ selected: state.selected, variant: "line" })}
          >
            Passkey
          </TabsTab>
          <TabsTab
            value="operator"
            class={(state) => tabsTab({ selected: state.selected, variant: "line" })}
          >
            Operator grant
          </TabsTab>
          <TabsTab
            value="breakglass"
            class={(state) => tabsTab({ selected: state.selected, variant: "line" })}
          >
            Break-glass
          </TabsTab>
        </TabsList>

        <TabsPanel value="passkey" class={tabsPanel()}>
          <section aria-label="Sign in" class={card()}>
            <div class={cardHeader()}>
              <h2 class={cardTitle()}>Runner API origin</h2>
              <p class={cardDescription()}>
                HTTPS required (plain HTTP is loopback-only). Uses OAuth 2.1 PKCE with passkeys on
                your runner.
              </p>
            </div>
            <div class={cardContent()}>
              <div class={stylex.attrs(styles.stack).class}>
                <div class={stylex.attrs(styles.field).class}>
                  <label class={label()} for="runner-url">
                    Runner API base URL
                  </label>
                  <input
                    id="runner-url"
                    class={input()}
                    type="text"
                    placeholder="https://api.noite.now"
                    autocomplete="off"
                    spellcheck={false}
                    value={urlInput()}
                    oninput={(event) => urlInput.set((event.target as HTMLInputElement).value)}
                  />
                </div>
                {urlProblem() === null ? null : (
                  <Note tone="destructive" title="Unusable runner URL">
                    {urlProblem()}
                  </Note>
                )}

                <details class={`${collapsible()} ${stylex.attrs(styles.detailsCard).class}`}>
                  <summary
                    class={`${collapsibleTrigger()} ${stylex.attrs(styles.summaryRow).class}`}
                  >
                    <span>Scopes &amp; project scope ({picked().length} selected)</span>
                    <span class={collapsibleChevron()} aria-hidden="true">
                      ▾
                    </span>
                  </summary>
                  <div class={`${collapsibleContent()} ${stylex.attrs(styles.stack).class}`}>
                    <ul class={stylex.attrs(styles.list).class}>
                      {SCOPES.map((option) => (
                        <li key={option.scope} class={stylex.attrs(styles.scopeRow).class}>
                          <input
                            id={`scope-${option.scope}`}
                            type="checkbox"
                            class={stylex.attrs(styles.check).class}
                            checked={picked().includes(option.scope)}
                            disabled={option.locked === true}
                            onchange={(event) =>
                              toggleScope(option.scope, (event.target as HTMLInputElement).checked)
                            }
                          />
                          <label for={`scope-${option.scope}`}>
                            <span class={stylex.attrs(styles.scopeName).class}>{option.scope}</span>
                            <Subtle>{option.blurb}</Subtle>
                          </label>
                        </li>
                      ))}
                    </ul>
                    <div class={stylex.attrs(styles.field).class}>
                      <label class={label()} for="signin-project">
                        Project (optional — leave empty for instance-wide)
                      </label>
                      <input
                        id="signin-project"
                        class={input()}
                        type="text"
                        placeholder="project id"
                        autocomplete="off"
                        spellcheck={false}
                        value={projectId()}
                        oninput={(event) => projectId.set((event.target as HTMLInputElement).value)}
                      />
                    </div>
                  </div>
                </details>

                {notice() === null ? null : (
                  <Note tone="destructive" title="Cannot reach the runner">
                    {notice()}
                  </Note>
                )}
                <Row>
                  <button
                    type="button"
                    class={button()}
                    disabled={working()}
                    onclick={() => void signIn()}
                  >
                    {working() ? "Contacting the runner…" : "Sign in with a passkey"}
                  </button>
                  {rememberedUrl() === null ? null : (
                    <button
                      type="button"
                      class={button({ variant: "ghost" })}
                      onclick={() => {
                        forgetRunner();
                        rememberedUrl.set(null);
                      }}
                    >
                      Forget remembered URL
                    </button>
                  )}
                </Row>
              </div>
            </div>
          </section>
        </TabsPanel>

        <TabsPanel value="operator" class={tabsPanel()}>
          <section aria-label="Operator bearer grant" class={card()}>
            <div class={cardHeader()}>
              <h2 class={cardTitle()}>Operator bearer grant</h2>
              <p class={cardDescription()}>
                Connect to a hosted runner over a /api/v1-only HTTPS tunnel or SSH loopback tunnel
                with a minted operator grant.
              </p>
            </div>
            <div class={cardContent()}>
              <OperatorGrant />
            </div>
          </section>
        </TabsPanel>

        <TabsPanel value="breakglass" class={tabsPanel()}>
          <section aria-label="Headless break-glass pairing" class={card()}>
            <div class={cardHeader()}>
              <h2 class={cardTitle()}>Headless break-glass pairing</h2>
              <p class={cardDescription()}>
                Host-approved PKCE challenge + one-use code when browser passkey pages are
                unreachable.
              </p>
            </div>
            <div class={cardContent()}>
              <BreakGlass runnerUrl={urlInput()} />
            </div>
          </section>
        </TabsPanel>
      </Tabs>
    </div>
  );
}

const OPERATOR_MINT_SNIPPET = [
  "# Mint a scoped operator grant on the runner host:",
  "noite-runner admin grant create --principal <id> \\",
  "  --scope project:read --scope project:deploy --scope project:data:read \\",
  "  --scope instance:admin --instance --ttl-secs 3600",
].join("\n");

function OperatorGrant() {
  const urlInput = atom("");
  const urlProblem = atom<string | null>(null);
  const tokenInput = atom("");
  const notice = atom<string | null>(null);
  const working = atom(false);

  async function connect(): Promise<void> {
    const problem = runnerUrlError(urlInput());
    urlProblem.set(problem);
    if (problem !== null) {
      return;
    }
    const token = tokenInput().trim();
    if (token === "") {
      notice.set("Paste an operator bearer token.");
      return;
    }
    notice.set(null);
    working.set(true);
    try {
      await connectOperatorGrant({
        grant: token,
        runnerUrl: urlInput(),
      });
      tokenInput.set("");
      bumpSession();
    } catch (error) {
      notice.set(
        error instanceof RunnerError
          ? `${error.code}: ${error.message}`
          : error instanceof Error
            ? error.message
            : String(error),
      );
    } finally {
      working.set(false);
    }
  }

  return (
    <form
      class={stylex.attrs(styles.stack).class}
      onsubmit={(event) => {
        event.preventDefault();
        void connect();
      }}
    >
      <div class={stylex.attrs(styles.field).class}>
        <label class={label()} for="operator-url">
          Runner API base URL
        </label>
        <input
          id="operator-url"
          class={input()}
          type="text"
          placeholder="https://runner.example.com"
          autocomplete="off"
          spellcheck={false}
          value={urlInput()}
          oninput={(event) => urlInput.set((event.target as HTMLInputElement).value)}
        />
      </div>
      {urlProblem() === null ? null : (
        <Note tone="destructive" title="Unusable runner URL">
          {urlProblem()}
        </Note>
      )}
      <div class={stylex.attrs(styles.field).class}>
        <label class={label()} for="operator-grant">
          Operator bearer token
        </label>
        <input
          id="operator-grant"
          class={input()}
          type="password"
          placeholder="nt_…"
          autocomplete="off"
          spellcheck={false}
          value={tokenInput()}
          oninput={(event) => tokenInput.set((event.target as HTMLInputElement).value)}
        />
      </div>
      {notice() === null ? null : (
        <Note tone="destructive" title="Cannot connect">
          {notice()}
        </Note>
      )}
      <Row>
        <button type="submit" class={button()} disabled={working()}>
          {working() ? "Verifying grant…" : "Connect with grant"}
        </button>
      </Row>
      <details class={`${collapsible()} ${stylex.attrs(styles.detailsCard).class}`}>
        <summary class={`${collapsibleTrigger()} ${stylex.attrs(styles.summaryRow).class}`}>
          <span>How to mint an operator grant</span>
          <span class={collapsibleChevron()} aria-hidden="true">
            ▾
          </span>
        </summary>
        <div class={collapsibleContent()}>
          <Mono label="Mint an operator grant" text={OPERATOR_MINT_SNIPPET} />
        </div>
      </details>
    </form>
  );
}

function BreakGlass({ runnerUrl }: { runnerUrl: string }) {
  const connection = atom<Connection>(connectionStart(""));
  const urlInput = atom(runnerUrl);
  const urlProblem = atom<string | null>(null);
  const codeInput = atom("");
  const notice = atom<string | null>(null);
  const working = atom(false);

  watch.once(() => {
    const remembered = loadRememberedRunner();
    if (remembered !== null && urlInput() === "") {
      urlInput.set(remembered);
    }
  });

  function chooseRunner(): void {
    const problem = runnerUrlError(urlInput());
    urlProblem.set(problem);
    if (problem !== null) {
      return;
    }
    connection.set(connectionRunnerChanged(connection(), normalizeApiBase(urlInput())));
    notice.set(null);
  }

  async function makeChallenge(): Promise<void> {
    const state = connection();
    if (state._tag !== "Disconnected" && state._tag !== "Failed") {
      return;
    }
    notice.set(null);
    working.set(true);
    try {
      const verifier = newVerifier();
      const challenge = await s256Challenge(verifier);
      connection.set(connectionChallenged(state, verifier, challenge));
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      connection.set(
        connectionFailed(
          state,
          `This page needs WebCrypto (serve over https or http://localhost): ${message}`,
        ),
      );
    } finally {
      working.set(false);
    }
  }

  async function submitCode(): Promise<void> {
    const state = connection();
    if (state._tag !== "Challenged") {
      return;
    }
    const code = codeInput().trim();
    if (code === "") {
      notice.set("Paste the one-use pairing code.");
      return;
    }
    notice.set(null);
    working.set(true);
    connection.set(connectionCodeSubmitted(state));
    try {
      await exchangeCode({ code, runnerUrl: state.runnerUrl, verifier: state.verifier });
      connection.set(connectionSucceeded(connection()));
      codeInput.set("");
      bumpSession();
    } catch (error) {
      const message =
        error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error);
      const back = connection();
      connection.set(connectionFailed(back._tag === "Exchanging" ? back : state, message));
    } finally {
      working.set(false);
    }
  }

  const state = connection();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <div class={stylex.attrs(styles.field).class}>
        <label class={label()} for="breakglass-url">
          Runner API base URL
        </label>
        <input
          id="breakglass-url"
          class={input()}
          type="text"
          placeholder="https://api.noite.now"
          autocomplete="off"
          spellcheck={false}
          value={urlInput()}
          oninput={(event) => urlInput.set((event.target as HTMLInputElement).value)}
        />
      </div>
      {urlProblem() === null ? null : (
        <Note tone="destructive" title="Unusable runner URL">
          {urlProblem()}
        </Note>
      )}
      <Row>
        <button type="button" class={button({ variant: "outline" })} onclick={() => chooseRunner()}>
          Use this runner
        </button>
        {state.runnerUrl === null ? null : <Subtle>Runner: {state.runnerUrl}</Subtle>}
      </Row>
      {state._tag === "Challenged" ? (
        <div class={stylex.attrs(styles.stack).class}>
          <Subtle>
            Run this on the runner host (admin socket), then paste the one-use code below.
          </Subtle>
          <Mono
            label="Approve command"
            text={approveCommand(state.challenge, ["project:read"], undefined)}
          />
          <div class={stylex.attrs(styles.field).class}>
            <label class={label()} for="pair-code">
              One-use pairing code
            </label>
            <input
              id="pair-code"
              class={input()}
              type="password"
              autocomplete="off"
              spellcheck={false}
              value={codeInput()}
              oninput={(event) => codeInput.set((event.target as HTMLInputElement).value)}
            />
          </div>
          {notice() === null ? null : (
            <Note tone="destructive" title="Cannot exchange">
              {notice()}
            </Note>
          )}
          <Row>
            <button
              type="button"
              class={button()}
              disabled={working()}
              onclick={() => void submitCode()}
            >
              {working() ? "Exchanging…" : "Exchange code for grant"}
            </button>
          </Row>
        </div>
      ) : (
        <Row>
          <button
            type="button"
            class={button({ variant: "outline" })}
            disabled={working()}
            onclick={() => void makeChallenge()}
          >
            {working() ? "Working…" : "Generate challenge"}
          </button>
        </Row>
      )}
      {state._tag === "Failed" ? (
        <Note tone="destructive" title="Pairing failed">
          {state.error}
        </Note>
      ) : null}
    </div>
  );
}

export default function Home() {
  return <SignInFlow />;
}
