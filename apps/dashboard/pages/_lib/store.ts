// Reactive client-side stores for components. The bearer itself stays in
// `session.ts` (in-memory only); this module holds no atoms at all — ilha
// forbids primitives outside a component render (ILHA001). Each component
// calls `readSession()`, `readActiveProject()`, or `readSidebarProjects()`
// at the top level of its render: that creates one per-instance tick atom
// plus a `watch.once` listener, cleaned up on unmount.

import { atom, watch } from "ilha";

import { getSession, type Session } from "./session.ts";
import type { Project } from "./v2.ts";

export interface ActiveProject {
  readonly id: string;
  readonly slug: string;
  readonly name: string;
  readonly status: string;
  readonly desiredState?: string;
  readonly servingSha?: string;
}

const sessionBumps = new Set<() => void>();
const projectBumps = new Set<() => void>();
const listBumps = new Set<() => void>();

let activeProject: ActiveProject | null = null;
let sidebarProjects: readonly Project[] = [];
let sidebarLoadedFor: string | null = null;

function subscribe(set: Set<() => void>): void {
  const tick = atom(0);
  watch.once(() => {
    const bump = (): void => {
      tick.update((count) => count + 1);
    };
    set.add(bump);
    return () => {
      set.delete(bump);
    };
  });
  tick();
}

export function readSession(): Session | null {
  subscribe(sessionBumps);
  return getSession();
}

/** Wake every mounted `readSession` reader. Call after sign-in/exchange/sign-out. */
let lastSessionRunnerUrl: string | null = null;

export function bumpSession(): void {
  const currentUrl = getSession()?.runnerUrl ?? null;
  if (currentUrl === null || currentUrl !== lastSessionRunnerUrl) {
    lastSessionRunnerUrl = currentUrl;
    activeProject = null;
    sidebarProjects = [];
    sidebarLoadedFor = null;
    for (const bump of projectBumps) {
      bump();
    }
    for (const bump of listBumps) {
      bump();
    }
  }
  for (const bump of sessionBumps) {
    bump();
  }
}

export function getActiveProject(): ActiveProject | null {
  return activeProject;
}

export function readActiveProject(): ActiveProject | null {
  subscribe(projectBumps);
  return activeProject;
}

export function onSessionChange(listener: () => void): () => void {
  sessionBumps.add(listener);
  return () => {
    sessionBumps.delete(listener);
  };
}

export function setActiveProject(project: ActiveProject | Project | null): void {
  activeProject =
    project === null
      ? null
      : {
          desiredState: project.desiredState,
          id: project.id,
          name: project.name,
          servingSha: project.servingSha,
          slug: project.slug,
          status: project.status,
        };
  for (const bump of projectBumps) {
    bump();
  }
}

export function getSidebarProjects(): readonly Project[] {
  return sidebarProjects;
}

export function getSidebarLoadedFor(): string | null {
  return sidebarLoadedFor;
}

export function readSidebarProjects(): readonly Project[] {
  subscribe(listBumps);
  return sidebarProjects;
}

export function setSidebarProjects(projects: readonly Project[], runnerUrl: string): void {
  sidebarProjects = projects;
  sidebarLoadedFor = runnerUrl;
  if (activeProject !== null) {
    const updated = projects.find((item) => item.id === activeProject?.id);
    if (updated !== undefined) {
      activeProject = {
        desiredState: updated.desiredState,
        id: updated.id,
        name: updated.name,
        servingSha: updated.servingSha,
        slug: updated.slug,
        status: updated.status,
      };
      for (const bump of projectBumps) {
        bump();
      }
    }
  }
  for (const bump of listBumps) {
    bump();
  }
}
