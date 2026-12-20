// Shared Noite ID console chrome: header with the issuer and sign-in link,
// path sub-tabs, group multi-select, and the one-time secret field.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { tabsList, tabsTab } from "coatx/tabs";
import { colors } from "coatx/tokens.stylex";
import type { View } from "ilha";

import { useInstanceInfo } from "../_instance/ui.tsx";
import { Muted, CopyChip, NeedsScope, PageHeader } from "../_shared/ui/ui.tsx";
import type { IdentityGroup } from "./identity.ts";
import { instanceHref } from "../_console/route.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
    minWidth: 0,
  },
  navScroll: {
    overflowX: "auto",
    marginBlockEnd: "0.25rem",
  },
  navRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.25rem",
    minWidth: "max-content",
  },
  navLink: {
    textDecoration: "none",
    whiteSpace: "nowrap",
  },
  issuer: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  checkList: {
    display: "flex",
    flexDirection: "column",
    gap: "0.35rem",
    margin: 0,
    padding: 0,
    listStyle: "none",
  },
  checkRow: {
    display: "flex",
    alignItems: "flex-start",
    gap: "0.5rem",
  },
  check: {
    width: "1rem",
    height: "1rem",
    marginTop: "0.1rem",
    accentColor: colors.primary,
    flexShrink: 0,
  },
  checkName: {
    fontSize: "0.8125rem",
    color: colors.foreground,
  },
  checkMeta: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  secretRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  secretInput: {
    flexGrow: 1,
    flexShrink: 1,
    flexBasis: 0,
    minWidth: 0,
    width: "auto",
  },
  monoInput: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
  },
  hint: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
});

export type IdentityTab = "users" | "groups" | "clients" | "settings";

export const IDENTITY_TABS: readonly {
  key: IdentityTab;
  label: string;
  segment: string;
}[] = [
  { key: "users", label: "Users", segment: "identity" },
  { key: "groups", label: "Groups", segment: "identity/groups" },
  { key: "clients", label: "OIDC clients", segment: "identity/clients" },
  { key: "settings", label: "ID settings", segment: "identity/settings" },
];

function IdentityNav({ instanceId, active }: { instanceId: string; active: IdentityTab }) {
  return (
    <nav aria-label="Identity sections" class={stylex.attrs(styles.navScroll).class}>
      <div class={`${tabsList({ variant: "line" })} ${stylex.attrs(styles.navRow).class}`}>
        {IDENTITY_TABS.map((tab) => {
          const selected = tab.key === active;
          return (
            <Link
              key={tab.key}
              href={instanceHref(instanceId, tab.segment)}
              aria-current={selected ? "page" : undefined}
              class={`${tabsTab({ selected, variant: "line" })} ${stylex.attrs(styles.navLink).class} nav-link`}
            >
              {tab.label}
            </Link>
          );
        })}
      </div>
    </nav>
  );
}

export function IdentityShell({
  instanceId,
  runnerUrl,
  tab,
  canAdmin,
  children,
}: {
  instanceId: string;
  runnerUrl: string;
  tab: IdentityTab;
  canAdmin: boolean;
  children?: View;
}) {
  const instanceInfo = useInstanceInfo(runnerUrl);
  const issuer = instanceInfo.info()?.identity?.issuer ?? "";
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Noite ID"
        description="Passkey sign-in for the projects on this instance."
        actions={
          issuer === "" ? undefined : (
            <>
              <span class={stylex.attrs(styles.issuer).class}>{issuer}</span>
              <CopyChip value={issuer} display="Copy" />
              <a
                href={issuer}
                target="_blank"
                rel="noopener"
                class={button({ variant: "outline", size: "sm" })}
              >
                Open sign-in page
              </a>
            </>
          )
        }
      />
      {canAdmin ? (
        <>
          <IdentityNav instanceId={instanceId} active={tab} />
          {children}
        </>
      ) : (
        <NeedsScope
          status={403}
          code="forbidden"
          message="Identity management requires the instance:admin scope."
          scope="instance:admin"
        />
      )}
    </div>
  );
}

export function GroupPicker({
  idPrefix,
  groups,
  selected,
  disabled,
  onToggle,
}: {
  idPrefix: string;
  groups: readonly IdentityGroup[];
  selected: readonly string[];
  disabled?: boolean;
  onToggle: (id: string, on: boolean) => void;
}) {
  if (groups.length === 0) {
    return <Muted>No groups yet.</Muted>;
  }
  return (
    <ul class={stylex.attrs(styles.checkList).class}>
      {groups.map((group) => {
        const id = `${idPrefix}-${group.id}`;
        return (
          <li key={group.id} class={stylex.attrs(styles.checkRow).class}>
            <input
              id={id}
              type="checkbox"
              class={stylex.attrs(styles.check).class}
              checked={selected.includes(group.id)}
              disabled={disabled === true}
              onchange={(event) => onToggle(group.id, (event.target as HTMLInputElement).checked)}
            />
            <label for={id}>
              <span class={stylex.attrs(styles.checkName).class}>{group.name}</span>
              <span class={stylex.attrs(styles.checkMeta).class}>
                {" "}
                · {group.memberCount} member{group.memberCount === 1 ? "" : "s"}
              </span>
            </label>
          </li>
        );
      })}
    </ul>
  );
}

/** Read-only mono field for a secret shown exactly once. */
export function SecretOnceField({ value, label }: { value: string; label: string }) {
  return (
    <div>
      <div class={stylex.attrs(styles.secretRow).class}>
        <input
          aria-label={label}
          class={`${input()} ${stylex.attrs(styles.secretInput, styles.monoInput).class}`}
          type="text"
          readonly
          value={value}
          onfocus={(event) => (event.target as HTMLInputElement).select()}
        />
        <CopyChip value={value} display="Copy" />
      </div>
      <p class={stylex.attrs(styles.hint).class}>Copy it now. It won't be shown again.</p>
    </div>
  );
}
