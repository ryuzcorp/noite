// Shared project workspace chrome modeled on the retired apps/noite detail
// header: project avatar, title/slug, semantic status badge, truncated
// serving SHA with click-to-copy, quick Deploy link, and a horizontal
// coatx/tabs bar across every project-scoped view.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { avatar, avatarFallback } from "coatx/avatar";
import { button } from "coatx/button";
import { nativeSelect } from "coatx/native-select";
import { tabsList, tabsTab } from "coatx/tabs";
import { colors } from "coatx/tokens.stylex";

import { initials } from "./_brand.ts";
import { PROJECT_TABS } from "./_nav.ts";
import {
  readActiveProject,
  readSidebarProjects,
  setActiveProject,
  type ActiveProject,
} from "./_lib/store.ts";
import { LucideIcon } from "./layout.tsx";
import { CopyChip, Row, StatusBadge } from "./_ui.tsx";

const styles = stylex.create({
  shell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.875rem",
    paddingBottom: "0.25rem",
  },
  topRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
  },
  identity: {
    display: "flex",
    alignItems: "center",
    gap: "0.75rem",
    minWidth: 0,
  },
  identityCopy: {
    display: "flex",
    flexDirection: "column",
    gap: "0.2rem",
    minWidth: 0,
  },
  titleRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  name: {
    margin: 0,
    fontSize: "1.375rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    color: colors.foreground,
  },
  metaRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  slug: {
    fontFamily: "var(--font-mono)",
  },
  tabScroll: {
    overflowX: "auto",
    maxWidth: "100%",
  },
  tabRow: {
    display: "flex",
    width: "100%",
    minWidth: "max-content",
  },
  tabLink: {
    textDecoration: "none",
  },
  pickerBar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    padding: "0.625rem 0.75rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
  },
  pickerLabel: {
    fontSize: "0.8125rem",
    fontWeight: 500,
    color: colors.mutedForeground,
  },
  pickerSelect: {
    minWidth: "14rem",
    width: "auto",
  },
});

const SHA_CHARS = 7;

export function shortSha(sha: string | null | undefined): string | null {
  if (sha === null || sha === undefined || sha.trim() === "") {
    return null;
  }
  return sha.slice(0, SHA_CHARS);
}

/** Read `?project=<id>` from the browser location, if present. */
export function queryProjectId(): string | null {
  if (typeof window === "undefined") {
    return null;
  }
  const value = new URLSearchParams(window.location.search).get("project");
  const trimmed = value?.trim() ?? "";
  return trimmed === "" ? null : trimmed;
}

export function ProjectWorkspaceHeader({
  activeHref,
  projectOverride,
  onClear,
}: {
  activeHref: string;
  projectOverride?: ActiveProject | null;
  onClear?: () => void;
}) {
  const active = projectOverride ?? readActiveProject();
  const projects = readSidebarProjects();

  if (active === null) {
    if (projects.length === 0) {
      return null;
    }
    return (
      <div class={stylex.attrs(styles.pickerBar).class}>
        <label class={stylex.attrs(styles.pickerLabel).class} for="workspace-project-picker">
          Project
        </label>
        <select
          id="workspace-project-picker"
          class={`${nativeSelect()} ${stylex.attrs(styles.pickerSelect).class}`}
          value=""
          onchange={(event) => {
            const id = (event.target as HTMLSelectElement).value;
            const match = projects.find((item) => item.id === id);
            if (match !== undefined) {
              setActiveProject(match);
            }
          }}
        >
          <option value="">Select a project…</option>
          {projects.map((item) => (
            <option key={`pick:${item.id}`} value={item.id}>
              {item.name || item.slug} ({item.slug})
            </option>
          ))}
        </select>
        <Link href="/projects" class={button({ variant: "ghost", size: "sm" })}>
          Browse all
        </Link>
      </div>
    );
  }

  const sha = shortSha(active.servingSha);
  return (
    <div class={stylex.attrs(styles.shell).class}>
      <div class={stylex.attrs(styles.topRow).class}>
        <div class={stylex.attrs(styles.identity).class}>
          <span class={avatar({ size: "lg" })} aria-hidden="true">
            <span class={avatarFallback()}>{initials(active.name || active.slug)}</span>
          </span>
          <div class={stylex.attrs(styles.identityCopy).class}>
            <div class={stylex.attrs(styles.titleRow).class}>
              <h1 class={stylex.attrs(styles.name).class}>{active.name || active.slug}</h1>
              <StatusBadge status={active.status} />
            </div>
            <div class={stylex.attrs(styles.metaRow).class}>
              <span class={stylex.attrs(styles.slug).class}>{active.slug}</span>
              <CopyChip
                value={active.id}
                display={active.id.slice(0, 8)}
                title={`Project ID: ${active.id}`}
              />
              {sha === null ? null : (
                <CopyChip
                  value={active.servingSha ?? sha}
                  display={`@${sha}`}
                  title={`Serving SHA: ${active.servingSha}`}
                />
              )}
            </div>
          </div>
        </div>
        <Row>
          {projects.length > 1 ? (
            <select
              aria-label="Switch project"
              class={`${nativeSelect()} ${stylex.attrs(styles.pickerSelect).class}`}
              value={active.id}
              onchange={(event) => {
                const id = (event.target as HTMLSelectElement).value;
                const match = projects.find((item) => item.id === id);
                if (match !== undefined) {
                  setActiveProject(match);
                }
              }}
            >
              {projects.map((item) => (
                <option key={`sw:${item.id}`} value={item.id}>
                  {item.name || item.slug}
                </option>
              ))}
            </select>
          ) : null}
          <Link href="/deploy" class={button({ size: "sm" })}>
            Deploy
          </Link>
          <Link
            href="/projects"
            class={button({ variant: "outline", size: "sm" })}
            onclick={() => {
              setActiveProject(null);
              onClear?.();
            }}
          >
            All projects
          </Link>
        </Row>
      </div>

      <nav aria-label="Project sections" class={stylex.attrs(styles.tabScroll).class}>
        <div class={`${tabsList({ variant: "line" })} ${stylex.attrs(styles.tabRow).class}`}>
          {PROJECT_TABS.map(({ href, label, icon }) => {
            const selected = activeHref === href;
            return (
              <Link
                key={`ptab:${href}`}
                href={href}
                aria-current={selected ? "page" : undefined}
                class={`${tabsTab({ selected, variant: "line" })} ${stylex.attrs(styles.tabLink).class} nav-link`}
              >
                <LucideIcon icon={icon} />
                {label}
              </Link>
            );
          })}
        </div>
      </nav>
    </div>
  );
}
