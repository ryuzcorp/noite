// Navigation definitions: top-level control-plane destinations stay concise
// (Projects, Invites, Settings, Runner), while per-project surfaces live in
// `PROJECT_TABS` so the sidebar and mobile bar stay uncluttered like the
// original Noite control plane.
import {
  ChartColumn,
  Database,
  FlaskConical,
  GitBranch,
  History,
  KeyRound,
  LayoutGrid,
  Plug,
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
  adminOnly?: boolean;
}

/** Primary top-level routes rendered in the sidebar and mobile bar. */
export const NAV: readonly NavItem[] = [
  { href: "/projects", label: "Projects", icon: LayoutGrid },
  { href: "/invites", label: "Invites", icon: UserPlus, adminOnly: true },
  // vice:nav-items — add_example inserts pages above this line
  { href: "/instances", label: "Instances", icon: Plug },
  { href: "/settings", label: "Settings", icon: Settings },
  { href: "/account", label: "Account", icon: KeyRound },
];

/** Project-scoped workspace tabs rendered under the active project header
 * and as quick links under the active project in the sidebar. */
export const PROJECT_TABS: readonly NavItem[] = [
  { href: "/projects", label: "Overview", icon: GitBranch },
  { href: "/deployments", label: "Deployments", icon: Rocket },
  { href: "/deploy", label: "Deploy", icon: TerminalSquare },
  { href: "/metrics", label: "Metrics & Logs", icon: ChartColumn },
  { href: "/errors", label: "Errors", icon: TriangleAlert },
  { href: "/data", label: "Data", icon: Database },
  { href: "/env", label: "Env", icon: KeyRound },
  { href: "/ci", label: "CI", icon: History },
  { href: "/replay", label: "Replay", icon: FlaskConical },
  { href: "/project-settings", label: "Settings", icon: SlidersHorizontal },
];
