// Console shell: sidebar (instance switcher, instance nav, projects), top bar
// (breadcrumb, command palette trigger) and the ⌘K command palette. Pure
// view code over `console.ts` + `store.ts`; layout.tsx composes it.

import { Link, useRouter } from "@ilha/void";
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandGroupLabel,
  CommandInput,
  CommandItem,
  CommandItemText,
  CommandList,
} from "@ilha/ui-sdk/command";
import { Dialog, DialogBackdrop, DialogContent, DialogTitle } from "@ilha/ui-sdk/dialog";
import { Menu, MenuContent, MenuItem, MenuTrigger } from "@ilha/ui-sdk/menu";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import {
  command,
  commandEmpty,
  commandGroup,
  commandGroupHeading,
  commandInput,
  commandInputWrapper,
  commandItem,
  commandList,
} from "coatx/command";
import { dialogBackdrop, dialogContent } from "coatx/dialog";
import { kbd } from "coatx/kbd";
import { menuContent, menuItem, menuLabel, menuSeparator } from "coatx/menu";
import {
  sidebarContent,
  sidebarFooter,
  sidebarGroup,
  sidebarGroupLabel,
  sidebarHeader,
  sidebarMenu,
  sidebarMenuButton,
  sidebarMenuItem,
} from "coatx/sidebar";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import { ChevronsUpDown, Menu as MenuIcon, Plus, Search, X } from "lucide";
import type { IconNode } from "lucide";

import { Dot } from "./_kit.tsx";
import type { ConsoleUser, InstanceSummary } from "./_lib/console.ts";
import { instanceHref, parseConsolePath, projectHref } from "./_lib/route.ts";
import type { Project } from "./_lib/api.ts";
import { initials } from "./_brand.ts";
import {
  INSTANCE_ADMIN_NAV,
  INSTANCE_NAV,
  NOITE_ID_NAV,
  PROJECT_LABS,
  PROJECT_TABS,
  type NavItem,
} from "./_nav.ts";
import { applyThemeMode, storedThemeMode, THEME_STORAGE_KEY, type AppThemeMode } from "./_theme.ts";

const palettePop = stylex.keyframes({
  from: { opacity: 0, transform: "translateX(-50%) translateY(-0.5rem) scale(0.98)" },
  to: { opacity: 1, transform: "translateX(-50%) translateY(0) scale(1)" },
});

const styles = stylex.create({
  rail: {
    display: "flex",
    flexDirection: "column",
    width: "15rem",
    height: "100dvh",
    flexShrink: 0,
    position: "sticky",
    top: 0,
    backgroundColor: colors.card,
    borderInlineEndWidth: 1,
    borderInlineEndStyle: "solid",
    borderInlineEndColor: colors.border,
  },
  railHidden: {
    display: { default: "none", "@media (min-width: 64rem)": "flex" },
  },
  drawer: {
    position: "fixed",
    insetBlock: 0,
    insetInlineStart: 0,
    zIndex: 40,
    boxShadow: "0 10px 40px rgba(0,0,0,0.25)",
  },
  scrim: {
    position: "fixed",
    inset: 0,
    zIndex: 35,
    backgroundColor: "rgba(0,0,0,0.35)",
    borderWidth: 0,
  },
  switcher: {
    position: "relative",
  },
  switcherSummary: {
    display: "flex",
    alignItems: "center",
    gap: "0.625rem",
    width: "100%",
    paddingBlock: "0.5rem",
    paddingInline: "0.5rem",
    borderRadius: "0.5rem",
    cursor: "pointer",
    appearance: "none",
    borderWidth: 0,
    borderStyle: "none",
    boxSizing: "border-box",
    fontFamily: "inherit",
    textAlign: "start",
    color: colors.foreground,
    backgroundColor: { default: "transparent", ":hover": colors.accent },
  },
  mark: {
    display: "grid",
    placeItems: "center",
    width: "1.75rem",
    height: "1.75rem",
    borderRadius: "0.4rem",
    backgroundColor: colors.primary,
    color: colors.primaryForeground,
    fontSize: "0.75rem",
    fontWeight: 600,
    flexShrink: 0,
  },
  switcherText: {
    display: "flex",
    flexDirection: "column",
    minWidth: 0,
    flexGrow: 1,
    lineHeight: 1.25,
  },
  switcherName: {
    fontSize: "0.875rem",
    fontWeight: 600,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  switcherHost: {
    fontSize: "0.75rem",
    fontFamily: "var(--font-mono)",
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  switcherMenu: {
    zIndex: 45,
  },
  menuRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    textDecoration: "none",
    color: colors.foreground,
  },
  icon: {
    width: "1rem",
    height: "1rem",
    flexShrink: 0,
  },
  iconMuted: {
    color: colors.mutedForeground,
  },
  truncate: {
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  navLink: {
    textDecoration: "none",
  },
  projectItem: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
    textDecoration: "none",
  },
  more: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    textDecoration: "none",
    paddingInline: "0.5rem",
  },
  account: {
    display: "flex",
    alignItems: "center",
    gap: "0.625rem",
    padding: "0.5rem",
    borderRadius: "0.5rem",
    textDecoration: "none",
    color: colors.foreground,
    backgroundColor: { default: "transparent", ":hover": colors.accent },
  },
  themeToggle: {
    display: "flex",
    alignItems: "center",
    gap: "0.25rem",
    padding: "0.25rem",
    borderRadius: "0.5rem",
    backgroundColor: colors.muted,
  },
  themeButton: {
    flexGrow: 1,
    paddingBlock: "0.25rem",
    paddingInline: "0.5rem",
    borderRadius: "0.375rem",
    borderWidth: 0,
    borderStyle: "none",
    appearance: "none",
    fontFamily: "inherit",
    fontSize: "0.75rem",
    fontWeight: 500,
    cursor: "pointer",
  },
  themeButtonIdle: {
    color: colors.mutedForeground,
    backgroundColor: "transparent",
  },
  themeButtonActive: {
    color: colors.foreground,
    backgroundColor: colors.card,
    boxShadow: "0 1px 2px rgba(0,0,0,0.08)",
  },
  avatar: {
    display: "grid",
    placeItems: "center",
    width: "1.75rem",
    height: "1.75rem",
    borderRadius: "9999px",
    backgroundColor: colors.muted,
    color: colors.foreground,
    fontSize: "0.6875rem",
    fontWeight: 600,
    flexShrink: 0,
  },
  accountText: {
    display: "flex",
    flexDirection: "column",
    minWidth: 0,
    lineHeight: 1.25,
    fontSize: "0.8125rem",
  },
  accountEmail: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  topbar: {
    position: "sticky",
    top: 0,
    zIndex: 30,
    display: "flex",
    alignItems: "center",
    gap: "0.75rem",
    height: "3rem",
    paddingInline: { default: "0.75rem", "@media (min-width: 40rem)": "1.5rem" },
    backgroundColor: colors.background,
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  menuButton: {
    display: { default: "inline-flex", "@media (min-width: 64rem)": "none" },
  },
  crumbs: {
    display: "flex",
    alignItems: "center",
    gap: "0.375rem",
    minWidth: 0,
    flexGrow: 1,
    fontSize: "0.875rem",
    color: colors.mutedForeground,
  },
  crumb: {
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    textDecoration: "none",
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    maxWidth: "14rem",
  },
  crumbCurrent: {
    color: colors.foreground,
    fontWeight: 600,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  sep: {
    color: colors.border,
  },
  searchButton: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.5rem",
    height: "2rem",
    paddingInline: "0.625rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
    color: colors.mutedForeground,
    fontSize: "0.8125rem",
    cursor: "pointer",
    minWidth: { default: "2rem", "@media (min-width: 40rem)": "14rem" },
  },
  searchLabel: {
    display: { default: "none", "@media (min-width: 40rem)": "inline" },
    flexGrow: 1,
    textAlign: "start",
  },
  palette: {
    width: "min(40rem, calc(100vw - 2rem))",
    maxWidth: "min(40rem, calc(100vw - 2rem))",
    padding: 0,
    overflow: "hidden",
    boxSizing: "border-box",
    top: "14vh",
    transform: "translateX(-50%)",
    animationName: palettePop,
    animationDuration: "160ms",
    animationTimingFunction: "cubic-bezier(0.16, 1, 0.3, 1)",
  },
  paletteCommand: {
    borderWidth: 0,
    borderRadius: 0,
    backgroundColor: "transparent",
    height: "auto",
  },
  paletteInput: {
    boxSizing: "border-box",
  },
  paletteList: {
    maxHeight: "min(26rem, 60vh)",
  },
  srOnly: {
    position: "absolute",
    width: 1,
    height: 1,
    overflow: "hidden",
    clipPath: "inset(50%)",
    whiteSpace: "nowrap",
  },
});

type IconChildTag = "circle" | "ellipse" | "g" | "line" | "path" | "polygon" | "polyline" | "rect";

export function Icon({ icon, muted }: { icon: IconNode; muted?: boolean }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
      class={stylex.attrs(styles.icon, muted === true && styles.iconMuted).class}
    >
      {icon.map(([tag, attrs], i) => {
        const Tag = tag as IconChildTag;
        return <Tag key={i} {...(attrs as Record<string, string>)} />;
      })}
    </svg>
  );
}

export function hostOf(origin: string): string {
  try {
    return new URL(origin).host;
  } catch {
    return origin;
  }
}

function instanceLabel(instance: InstanceSummary): string {
  return instance.displayName || hostOf(instance.apiOrigin);
}

const THEME_MODES: readonly { value: AppThemeMode; label: string }[] = [
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
  { value: "system", label: "System" },
];

/** Persist a theme choice and apply it to the document. */
export function setThemeMode(mode: AppThemeMode): void {
  try {
    if (typeof window !== "undefined") {
      window.localStorage.setItem(THEME_STORAGE_KEY, mode);
    }
  } catch {
    // Storage unavailable; the document theme still applies.
  }
  if (typeof document !== "undefined") {
    applyThemeMode(mode);
  }
}

/** Light/Dark/System picker shared by the sidebar footer and Account. */
export function ThemeControl() {
  const mode = atom<AppThemeMode>("system");
  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    const stored = storedThemeMode();
    mode.set(stored);
    applyThemeMode(stored);
    const media = window.matchMedia?.("(prefers-color-scheme: dark)");
    const follow = () => {
      if (mode() === "system") {
        applyThemeMode("system");
      }
    };
    media?.addEventListener("change", follow);
    return () => media?.removeEventListener("change", follow);
  });

  function choose(next: AppThemeMode): void {
    mode.set(next);
    setThemeMode(next);
  }

  return (
    <div role="group" aria-label="Theme" class={stylex.attrs(styles.themeToggle).class}>
      {THEME_MODES.map((option) => {
        const active = mode() === option.value;
        return (
          <button
            key={option.value}
            type="button"
            aria-pressed={active}
            onclick={() => choose(option.value)}
            class={
              stylex.attrs(
                styles.themeButton,
                active ? styles.themeButtonActive : styles.themeButtonIdle,
              ).class
            }
          >
            {option.label}
          </button>
        );
      })}
    </div>
  );
}

/** Sidebar instance switcher: current instance, every other one, connect. */
export function InstanceSwitcher({
  current,
  instances,
}: {
  current: InstanceSummary | null;
  instances: readonly InstanceSummary[];
}) {
  const router = useRouter();
  return (
    <div class={stylex.attrs(styles.switcher).class}>
      <Menu>
        <MenuTrigger class={stylex.attrs(styles.switcherSummary).class}>
          <span class={stylex.attrs(styles.mark).class}>
            {current === null ? "N" : initials(instanceLabel(current))}
          </span>
          <span class={stylex.attrs(styles.switcherText).class}>
            <span class={stylex.attrs(styles.switcherName).class}>
              {current === null ? "No instance" : instanceLabel(current)}
            </span>
            <span class={stylex.attrs(styles.switcherHost).class}>
              {current === null ? "Connect one to start" : hostOf(current.apiOrigin)}
            </span>
          </span>
          <Icon icon={ChevronsUpDown} muted />
        </MenuTrigger>
        <MenuContent class={`${menuContent()} ${stylex.attrs(styles.switcherMenu).class}`}>
          <div class={menuLabel()}>Instances</div>
          {instances.map((instance) => (
            <MenuItem
              key={instance.id}
              value={instance.id}
              class={`${menuItem({ highlighted: current?.id === instance.id })} ${stylex.attrs(styles.menuRow).class}`}
              onSelect={() => router.visit(instanceHref(instance.id))}
            >
              <Dot status={instance.status} />
              <span class={stylex.attrs(styles.truncate).class}>{instanceLabel(instance)}</span>
            </MenuItem>
          ))}
          <div class={menuSeparator()} />
          <MenuItem
            value="/instances"
            class={`${menuItem()} ${stylex.attrs(styles.menuRow).class}`}
            onSelect={() => router.visit("/instances")}
          >
            <Icon icon={Plus} muted />
            Connect or manage instances
          </MenuItem>
        </MenuContent>
      </Menu>
    </div>
  );
}

function NavGroup({
  label,
  items,
  instanceId,
  section,
  scopes,
  onnavigate,
}: {
  label?: string;
  items: readonly NavItem[];
  instanceId: string;
  section: string;
  scopes: readonly string[];
  onnavigate: () => void;
}) {
  const visible = items.filter((item) => item.scope === undefined || scopes.includes(item.scope));
  if (visible.length === 0) {
    return null;
  }
  return (
    <nav class={sidebarGroup()} aria-label={label ?? "Instance"}>
      {label === undefined ? null : <div class={sidebarGroupLabel()}>{label}</div>}
      <ul class={sidebarMenu()}>
        {visible.map((item) => {
          const active = section === item.segment;
          return (
            <li key={item.segment} class={sidebarMenuItem()}>
              <Link
                href={instanceHref(instanceId, item.segment)}
                aria-current={active ? "page" : undefined}
                onclick={onnavigate}
                class={`${sidebarMenuButton({ active })} ${stylex.attrs(styles.navLink).class} nav-link`}
              >
                <Icon icon={item.icon} />
                <span class={stylex.attrs(styles.truncate).class}>{item.label}</span>
              </Link>
            </li>
          );
        })}
      </ul>
    </nav>
  );
}

const SIDEBAR_PROJECTS = 8;

export function Sidebar({
  user,
  instances,
  current,
  projects,
  activeProjectRef,
  path,
  drawer,
  onnavigate,
}: {
  user: ConsoleUser | null;
  instances: readonly InstanceSummary[];
  current: InstanceSummary | null;
  projects: readonly Project[];
  activeProjectRef: string | null;
  path: string;
  drawer: boolean;
  onnavigate: () => void;
}) {
  const parsed = parseConsolePath(path);
  // Inside a project the project row is active; the instance-level groups
  // (primary, Noite ID, Instance) must not also match the project tab name.
  const instanceSection = parsed.projectRef === null ? parsed.section : "__project__";
  const scopes = current?.scopes ?? [];
  return (
    <aside
      class={stylex.attrs(styles.rail, drawer ? styles.drawer : styles.railHidden).class}
      aria-label="Console navigation"
    >
      <div class={sidebarHeader()}>
        <InstanceSwitcher current={current} instances={instances} />
      </div>
      <div class={sidebarContent()}>
        {current === null ? null : (
          <NavGroup
            items={INSTANCE_NAV}
            instanceId={current.id}
            section={instanceSection}
            scopes={scopes}
            onnavigate={onnavigate}
          />
        )}
        {current === null || projects.length === 0 ? null : (
          <nav class={sidebarGroup()} aria-label="Projects">
            <div class={sidebarGroupLabel()}>Projects</div>
            <ul class={sidebarMenu()}>
              {projects.slice(0, SIDEBAR_PROJECTS).map((project) => {
                const active = activeProjectRef === project.id || activeProjectRef === project.slug;
                return (
                  <li key={project.id} class={sidebarMenuItem()}>
                    <Link
                      href={projectHref(current.id, project.slug || project.id)}
                      aria-current={active ? "page" : undefined}
                      onclick={onnavigate}
                      class={`${sidebarMenuButton({ active, size: "sm" })} ${stylex.attrs(styles.projectItem).class} nav-link`}
                    >
                      <Dot status={project.status} />
                      <span class={stylex.attrs(styles.truncate).class}>
                        {project.name || project.slug}
                      </span>
                    </Link>
                  </li>
                );
              })}
            </ul>
            {projects.length > SIDEBAR_PROJECTS ? (
              <Link
                href={instanceHref(current.id, "projects")}
                onclick={onnavigate}
                class={stylex.attrs(styles.more).class}
              >
                All {projects.length} projects
              </Link>
            ) : null}
          </nav>
        )}
        {current === null ? null : (
          <NavGroup
            label="Noite ID"
            items={NOITE_ID_NAV}
            instanceId={current.id}
            section={instanceSection}
            scopes={scopes}
            onnavigate={onnavigate}
          />
        )}
        {current === null ? null : (
          <NavGroup
            label="Instance"
            items={INSTANCE_ADMIN_NAV}
            instanceId={current.id}
            section={instanceSection}
            scopes={scopes}
            onnavigate={onnavigate}
          />
        )}
      </div>
      <div class={sidebarFooter()}>
        <ThemeControl />
        <Link href="/account" onclick={onnavigate} class={stylex.attrs(styles.account).class}>
          <span class={stylex.attrs(styles.avatar).class}>
            {user === null ? "?" : initials(user.name || user.email || "")}
          </span>
          <span class={stylex.attrs(styles.accountText).class}>
            <span class={stylex.attrs(styles.truncate).class}>
              {user === null ? "Account" : user.name || "Account"}
            </span>
            {user === null || user.email === null ? null : (
              <span class={stylex.attrs(styles.accountEmail).class}>{user.email}</span>
            )}
          </span>
        </Link>
      </div>
    </aside>
  );
}

export interface Crumb {
  label: string;
  href?: string;
}

/** Breadcrumb trail for a console path. */
export function crumbsFor(
  path: string,
  current: InstanceSummary | null,
  projectName: string | null,
): Crumb[] {
  const parsed = parseConsolePath(path);
  if (parsed.instanceId === null) {
    const page: Record<string, string> = {
      instances: "Instances",
      account: "Account",
      settings: "Settings",
      "": "Console",
    };
    return [{ label: page[parsed.section] ?? "Console" }];
  }
  const crumbs: Crumb[] = [
    {
      label: current === null ? parsed.instanceId : instanceLabel(current),
      href: instanceHref(parsed.instanceId),
    },
  ];
  if (parsed.projectRef !== null) {
    crumbs.push({
      label: projectName ?? parsed.projectRef,
      href: projectHref(parsed.instanceId, parsed.projectRef),
    });
    const tab = PROJECT_TABS.find((item) => item.segment === parsed.section);
    const lab = PROJECT_LABS.find((item) => item.segment === parsed.section);
    if (tab !== undefined && tab.segment !== "") {
      crumbs.push({ label: tab.label });
    } else if (lab !== undefined) {
      crumbs.push({ label: lab.label });
    } else if (parsed.section === "labs") {
      crumbs.push({ label: "Labs" });
    }
  } else if (parsed.section === "identity" || parsed.section.startsWith("identity/")) {
    crumbs.push({ label: "Noite ID", href: instanceHref(parsed.instanceId, "identity") });
    const child = parsed.section === "identity" ? "" : parsed.section.slice("identity/".length);
    const labels: Record<string, string> = {
      groups: "Groups",
      apps: "OIDC Apps",
      settings: "Settings",
    };
    if (child !== "") {
      const nested = NOITE_ID_NAV.find((entry) => entry.segment === parsed.section);
      crumbs.push({ label: labels[child] ?? nested?.label ?? child });
    }
  } else if (parsed.section === "members" || parsed.section === "tokens") {
    crumbs.push({ label: "Noite ID", href: instanceHref(parsed.instanceId, "identity") });
    const item = NOITE_ID_NAV.find((entry) => entry.segment === parsed.section);
    crumbs.push({ label: item?.label ?? parsed.section });
  } else {
    const item = [...INSTANCE_NAV, ...INSTANCE_ADMIN_NAV].find(
      (entry) => entry.segment === parsed.section,
    );
    if (item !== undefined && item.segment !== "") {
      crumbs.push({ label: item.label });
    }
  }
  const last = crumbs[crumbs.length - 1];
  if (last !== undefined) {
    delete last.href;
  }
  return crumbs;
}

/** Platform-appropriate palette shortcut label; SSR renders the Apple hint. */
export function paletteShortcutLabel(): string {
  if (typeof navigator === "undefined") {
    return "⌘K";
  }
  const platform = `${navigator.platform ?? ""} ${navigator.userAgent ?? ""}`;
  return /Mac|iPhone|iPad|iPod/i.test(platform) ? "⌘K" : "Ctrl K";
}

export function Topbar({
  crumbs,
  onmenu,
  onsearch,
}: {
  crumbs: readonly Crumb[];
  onmenu: () => void;
  onsearch: () => void;
}) {
  const shortcut = atom("⌘K");
  watch.once(() => {
    if (typeof window !== "undefined") {
      shortcut.set(paletteShortcutLabel());
    }
  });
  return (
    <header class={stylex.attrs(styles.topbar).class}>
      <button
        type="button"
        aria-label="Open navigation"
        onclick={onmenu}
        class={`${button({ variant: "ghost", size: "icon" })} ${stylex.attrs(styles.menuButton).class}`}
      >
        <Icon icon={MenuIcon} />
      </button>
      <nav aria-label="Breadcrumb" class={stylex.attrs(styles.crumbs).class}>
        {crumbs.map((crumb, index) => [
          index === 0 ? null : (
            <span key={`sep${index}`} aria-hidden="true" class={stylex.attrs(styles.sep).class}>
              /
            </span>
          ),
          crumb.href === undefined ? (
            <span
              key={`c${index}`}
              aria-current="page"
              class={stylex.attrs(styles.crumbCurrent).class}
            >
              {crumb.label}
            </span>
          ) : (
            <Link key={`c${index}`} href={crumb.href} class={stylex.attrs(styles.crumb).class}>
              {crumb.label}
            </Link>
          ),
        ])}
      </nav>
      <button type="button" onclick={onsearch} class={stylex.attrs(styles.searchButton).class}>
        <Icon icon={Search} muted />
        <span class={stylex.attrs(styles.searchLabel).class}>Search or jump to…</span>
        <kbd class={kbd()}>{shortcut()}</kbd>
      </button>
    </header>
  );
}

export function Scrim({ onclose }: { onclose: () => void }) {
  return (
    <button
      type="button"
      aria-label="Close navigation"
      onclick={onclose}
      class={stylex.attrs(styles.scrim).class}
    >
      <span class={stylex.attrs(styles.srOnly).class}>
        <Icon icon={X} />
      </span>
    </button>
  );
}

export interface PaletteEntry {
  value: string;
  label: string;
  group: string;
  keywords?: string[];
}

/** Every palette destination for the current console state. Pure; tested. */
export function paletteEntries(
  instances: readonly InstanceSummary[],
  current: InstanceSummary | null,
  projects: readonly Project[],
  projectRef: string | null,
): PaletteEntry[] {
  const entries: PaletteEntry[] = [];
  if (current !== null) {
    for (const project of projects) {
      const ref = project.slug || project.id;
      entries.push({
        value: projectHref(current.id, ref),
        label: project.name || project.slug,
        group: "Projects",
        keywords: [project.slug, project.id],
      });
    }
    if (projectRef !== null) {
      for (const tab of PROJECT_TABS) {
        entries.push({
          value: projectHref(current.id, projectRef, tab.segment),
          label: `${tab.label}`,
          group: "This project",
        });
      }
      for (const lab of PROJECT_LABS) {
        entries.push({
          value: projectHref(current.id, projectRef, lab.segment),
          label: lab.label,
          group: "This project",
        });
      }
    }
    const addNav = (items: readonly NavItem[], group: string): void => {
      for (const item of items) {
        if (item.scope !== undefined && !current.scopes.includes(item.scope)) {
          continue;
        }
        entries.push({
          value: instanceHref(current.id, item.segment),
          label: item.label,
          group,
        });
      }
    };
    addNav([...INSTANCE_NAV, ...INSTANCE_ADMIN_NAV], "Instance");
    addNav(NOITE_ID_NAV, "Noite ID");
  }
  for (const instance of instances) {
    if (instance.id === current?.id) {
      continue;
    }
    entries.push({
      value: instanceHref(instance.id),
      label: `Switch to ${instanceLabel(instance)}`,
      group: "Instances",
      keywords: [hostOf(instance.apiOrigin)],
    });
  }
  entries.push(
    {
      value: "theme:light",
      label: "Light",
      group: "Appearance",
      keywords: ["theme", "appearance", "light"],
    },
    {
      value: "theme:dark",
      label: "Dark",
      group: "Appearance",
      keywords: ["theme", "appearance", "dark"],
    },
    {
      value: "theme:system",
      label: "System",
      group: "Appearance",
      keywords: ["theme", "appearance", "system"],
    },
    { value: "/instances", label: "Connect an instance", group: "Actions" },
    { value: "/account", label: "Account", group: "Actions" },
  );
  return entries;
}

function groupEntries(entries: readonly PaletteEntry[]) {
  const order: string[] = [];
  const byGroup = new Map<string, PaletteEntry[]>();
  for (const entry of entries) {
    if (!byGroup.has(entry.group)) {
      byGroup.set(entry.group, []);
      order.push(entry.group);
    }
    byGroup.get(entry.group)?.push(entry);
  }
  return order.map((group) => ({
    label: group,
    items: byGroup.get(group) ?? [],
  }));
}

export function CommandPalette({
  open,
  entries,
  onclose,
}: {
  open: boolean;
  entries: readonly PaletteEntry[];
  onclose: () => void;
}) {
  const router = useRouter();
  const query = atom("");
  return (
    <Dialog
      open={open}
      onOpenChange={(next: boolean) => {
        if (!next) {
          query.set("");
          onclose();
        }
      }}
    >
      <DialogBackdrop class={dialogBackdrop()} />
      <DialogContent class={`${dialogContent()} ${stylex.attrs(styles.palette).class}`}>
        <DialogTitle class={stylex.attrs(styles.srOnly).class}>Search or jump to</DialogTitle>
        <Command
          class={`${command()} ${stylex.attrs(styles.paletteCommand).class}`}
          query={query()}
          onQueryChange={(next: string) => query.set(next)}
          onAction={(value: string) => {
            query.set("");
            onclose();
            if (value.startsWith("theme:")) {
              const next = value.slice("theme:".length);
              if (next === "light" || next === "dark" || next === "system") {
                setThemeMode(next);
              }
              return;
            }
            router.visit(value);
          }}
        >
          <div class={commandInputWrapper()}>
            <Icon icon={Search} muted />
            <CommandInput
              class={`${commandInput()} ${stylex.attrs(styles.paletteInput).class}`}
              aria-label="Search or jump to"
              placeholder="Search projects, pages and actions…"
            />
          </div>
          <CommandList class={`${commandList()} ${stylex.attrs(styles.paletteList).class}`}>
            {groupEntries(entries).map((group) => (
              <CommandGroup key={group.label} class={commandGroup()}>
                <CommandGroupLabel class={commandGroupHeading()}>{group.label}</CommandGroupLabel>
                {group.items.map((entry) => (
                  <CommandItem
                    key={entry.value}
                    value={entry.value}
                    label={entry.label}
                    keywords={entry.keywords}
                    class={(state) => commandItem({ highlighted: state.highlighted })}
                  >
                    <CommandItemText>{entry.label}</CommandItemText>
                  </CommandItem>
                ))}
              </CommandGroup>
            ))}
          </CommandList>
          <CommandEmpty class={commandEmpty()}>No matches.</CommandEmpty>
        </Command>
      </DialogContent>
    </Dialog>
  );
}

/** Global ⌘K / Ctrl+K listener; toggles the palette and returns its cleanup. */
export function bindPaletteShortcut(toggle: () => void): () => void {
  const onKey = (event: KeyboardEvent): void => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
      event.preventDefault();
      toggle();
    }
  };
  window.addEventListener("keydown", onKey);
  return () => window.removeEventListener("keydown", onKey);
}

export { watch };
