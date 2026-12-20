// Console route scheme. Every instance- and project-scoped page lives under
// `/i/:instance` and `/i/:instance/p/:project`; the URL is the only source of
// "which instance / which project" — no page asks the user to type an id.

import { useParams } from "@ilha/void";

export interface ConsoleRoute {
  /** Console instance id from `/i/:instance`. */
  instanceId: string;
  /** Runner project id or slug from `/p/:project` ("" outside a project). */
  projectRef: string;
  /** Same-origin proxy base for runner.ts calls: `/api/i/<instanceId>`. */
  runnerUrl: string;
}

export function runnerBase(instanceId: string): string {
  return `/api/i/${encodeURIComponent(instanceId)}`;
}

export function instanceHref(instanceId: string, rest = ""): string {
  return `/i/${encodeURIComponent(instanceId)}${rest === "" ? "" : `/${rest.replace(/^\/+/, "")}`}`;
}

export function projectHref(instanceId: string, projectRef: string, tab = ""): string {
  const base = `${instanceHref(instanceId)}/p/${encodeURIComponent(projectRef)}`;
  return tab === "" ? base : `${base}/${tab.replace(/^\/+/, "")}`;
}

export interface ParsedPath {
  instanceId: string | null;
  projectRef: string | null;
  /** First segment after the instance or project base ("" for its index). */
  section: string;
}

/** Parse a console pathname into its instance/project scope. */
export function parseConsolePath(pathname: string): ParsedPath {
  const parts = pathname.split("/").filter((part) => part !== "");
  if (parts[0] !== "i" || parts[1] === undefined) {
    return { instanceId: null, projectRef: null, section: parts[0] ?? "" };
  }
  const instanceId = decodeURIComponent(parts[1]);
  if (parts[2] === "p" && parts[3] !== undefined) {
    return {
      instanceId,
      projectRef: decodeURIComponent(parts[3]),
      section: parts[4] ?? "",
    };
  }
  const section = parts[2] ?? "";
  // Noite ID sub-pages live below `/identity/*`; preserve the full subpath so
  // navigation and breadcrumbs can tell users, groups, clients and settings apart.
  if (section === "identity" && parts[3] !== undefined && parts[3] !== "") {
    return {
      instanceId,
      projectRef: null,
      section: `identity/${decodeURIComponent(parts[3])}`,
    };
  }
  return { instanceId, projectRef: null, section };
}

/** Route params for pages under `/i/[instance]` (and `/p/[project]`). */
export function useConsoleRoute(): ConsoleRoute {
  const params = useParams<{ instance?: string; project?: string }>();
  const instanceId = params.instance ?? "";
  return {
    instanceId,
    projectRef: params.project ?? "",
    runnerUrl: runnerBase(instanceId),
  };
}
