// Reactive client-side stores for the active project and sidebar project list.
// The console session itself lives in `console.ts` (server-owned cookie).
import { atom, watch } from "ilha";

import type { Project } from "../_shared/runner/api.ts";

export interface ActiveProject {
  readonly id: string;
  readonly slug: string;
  readonly name: string;
  readonly status: string;
  readonly desiredState?: string;
  readonly servingSha?: string;
}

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

export function getActiveProject(): ActiveProject | null {
  return activeProject;
}

export function readActiveProject(): ActiveProject | null {
  subscribe(projectBumps);
  return activeProject;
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

export function setSidebarProjects(projects: readonly Project[], instanceKey: string): void {
  sidebarProjects = projects;
  sidebarLoadedFor = instanceKey;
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

export function clearActiveProject(): void {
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

export { atom, watch };
