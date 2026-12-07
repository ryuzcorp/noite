// The nav in one place: `layout.tsx` renders these links in the header,
// the desktop sidebar, and the phone tab bar. Pairing state lives in memory
// (see pages/_lib/session.ts), so every page except Settings is useful only
// once paired — each page explains that itself when unpaired.
import { GitBranch, History, House, FlaskConical, Settings, TerminalSquare } from "lucide"; // vice:nav-icons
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
  { href: "/replay", label: "Replay", icon: FlaskConical },
  { href: "/ci", label: "CI runs", icon: History },
  // vice:nav-items — add_example inserts pages above this line
  { href: "/settings", label: "Settings", icon: Settings },
];
