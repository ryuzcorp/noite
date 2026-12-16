// Console shell: sidebar (instance switcher, instance nav, projects), top bar
// (breadcrumb, command palette trigger) and the ⌘K command palette. Pure
// view code over `console.ts` + `store.ts`; layout.tsx composes it.

import { Link, useRouter } from "@ilha/void";
import { Command, CommandEmpty, CommandInput, CommandList } from "@ilha/ui-sdk/command";
import { Dialog, DialogBackdrop, DialogContent, DialogTitle } from "@ilha/ui-sdk/dialog";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import {
  command,
  commandEmpty,
  commandInput,
  commandInputWrapper,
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
import { INSTANCE_ADMIN_NAV, INSTANCE_NAV, PROJECT_TABS, type NavItem } from "./_nav.ts";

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
    zIndex: 60,
    boxShadow: "0 10px 40px rgba(0,0,0,0.25)",
  },
  scrim: {
    position: "fixed",
    inset: 0,
    zIndex: 55,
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
    listStyle: "none",
    color: colors.foreground,
    backgroundColor: { default: "transparent", ":hover": colors.accent },
    "::-webkit-details-marker": { display: "none" },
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
    position: "absolute",
    insetInline: 0,
    top: "calc(100% + 0.25rem)",
    zIndex: 70,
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
    zIndex: 40,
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
    padding: 0,
    overflow: "hidden",
    top: "12vh",
    transform: "translateX(-50%)",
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

/** Sidebar instance switcher: current instance, every other one, connect. */
function InstanceSwitcher({
  current,
  instances,
}: {
  current: InstanceSummary | null;
  instances: readonly InstanceSummary[];
}) {
  const close = (event: Event): void => {
    const details = (event.currentTarget as HTMLElement).closest("details");
    details?.removeAttribute("open");
  };
  return (
    <details class={stylex.attrs(styles.switcher).class}>
      <summary class={stylex.attrs(styles.switcherSummary).class}>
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
      </summary>
      <div class={`${menuContent()} ${stylex.attrs(styles.switcherMenu).class}`} role="menu">
        <div class={menuLabel()}>Instances</div>
        {instances.map((instance) => (
          <Link
            key={instance.id}
            href={instanceHref(instance.id)}
            role="menuitem"
            onclick={close}
            class={`${menuItem({ highlighted: current?.id === instance.id })} ${stylex.attrs(styles.menuRow).class}`}
          >
            <Dot status={instance.status} />
            <span class={stylex.attrs(styles.truncate).class}>{instanceLabel(instance)}</span>
          </Link>
        ))}
        <div class={menuSeparator()} />
        <Link
          href="/instances"
          role="menuitem"
          onclick={close}
          class={`${menuItem()} ${stylex.attrs(styles.menuRow).class}`}
        >
          <Icon icon={Plus} muted />
          Connect or manage instances
        </Link>
      </div>
    </details>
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
  const instanceSection = parsed.projectRef === null ? parsed.section : "projects";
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
    if (tab !== undefined && tab.segment !== "") {
      crumbs.push({ label: tab.label });
    } else if (parsed.section === "labs") {
      crumbs.push({ label: "Labs" });
    }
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

export function Topbar({
  crumbs,
  onmenu,
  onsearch,
}: {
  crumbs: readonly Crumb[];
  onmenu: () => void;
  onsearch: () => void;
}) {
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
        <kbd class={kbd()}>⌘K</kbd>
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
    }
    for (const item of [...INSTANCE_NAV, ...INSTANCE_ADMIN_NAV]) {
      if (item.scope !== undefined && !current.scopes.includes(item.scope)) {
        continue;
      }
      entries.push({
        value: instanceHref(current.id, item.segment),
        label: item.label,
        group: "Instance",
      });
    }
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
    type: "group" as const,
    label: group,
    items: (byGroup.get(group) ?? []).map((entry) => ({
      value: entry.value,
      label: entry.label,
      keywords: entry.keywords,
    })),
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
          class={command()}
          items={groupEntries(entries)}
          query={query()}
          onQueryChange={(next: string) => query.set(next)}
          onAction={(value: string) => {
            query.set("");
            onclose();
            router.visit(value);
          }}
        >
          <div class={commandInputWrapper()}>
            <Icon icon={Search} muted />
            <CommandInput
              class={commandInput()}
              aria-label="Search or jump to"
              placeholder="Search projects, pages and actions…"
            />
          </div>
          <CommandList class={`${commandList()} ${stylex.attrs(styles.paletteList).class}`} />
          <CommandEmpty class={commandEmpty()}>No matches.</CommandEmpty>
        </Command>
      </DialogContent>
    </Dialog>
  );
}

/** Global ⌘K / Ctrl+K listener; returns its cleanup. */
export function bindPaletteShortcut(open: () => void): () => void {
  const onKey = (event: KeyboardEvent): void => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
      event.preventDefault();
      open();
    }
  };
  window.addEventListener("keydown", onKey);
  return () => window.removeEventListener("keydown", onKey);
}

export { watch };
