// The nav in one place: `layout.tsx` renders these links in the header,
// the desktop sidebar, and the phone tab bar. Sign-in state lives in memory
// (see pages/_lib/session.ts), so every page except Settings is useful only
// once signed in — each page explains that itself when signed out.
import {
  ChartColumn,
  Database,
  FlaskConical,
  GitBranch,
  History,
  House,
  KeyRound,
  Rocket,
  Settings,
  SlidersHorizontal,
  TerminalSquare,
  TriangleAlert,
  UserPlus,
} from "lucide"; // vice:nav-icons
import type { IconNode } from "lucide";

export interface NavItem {
  href: string;
  label: string;
  icon: IconNode;
}

export const NAV: readonly NavItem[] = [
  { href: "/", label: "Home", icon: House },
  { href: "/projects", label: "Projects", icon: GitBranch },
  { href: "/deploy", label: "Deploy", icon: TerminalSquare },
  { href: "/deployments", label: "Deployments", icon: Rocket },
  { href: "/replay", label: "Replay", icon: FlaskConical },
  { href: "/ci", label: "CI runs", icon: History },
  { href: "/metrics", label: "Metrics", icon: ChartColumn },
  { href: "/errors", label: "Errors", icon: TriangleAlert },
  { href: "/env", label: "Env", icon: KeyRound },
  { href: "/data", label: "Data", icon: Database },
  { href: "/project-settings", label: "Project", icon: SlidersHorizontal },
  { href: "/invites", label: "Invites", icon: UserPlus },
  // vice:nav-items — add_example inserts pages above this line
  { href: "/settings", label: "Settings", icon: Settings },
];
