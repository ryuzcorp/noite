// Console navigation. Instance destinations live in the sidebar; project
// destinations are the tabs under the project header. `segment` is the path
// below `/i/:instance` or `/i/:instance/p/:project` ("" for the index).
import {
  Activity,
  ChartColumn,
  Clock,
  Database,
  Fingerprint,
  FlaskConical,
  Gauge,
  Globe,
  History,
  KeyRound,
  LayoutDashboard,
  LayoutGrid,
  Lock,
  Mail,
  Rocket,
  ScrollText,
  Server,
  Settings,
  ShieldCheck,
  SlidersHorizontal,
  TerminalSquare,
  TriangleAlert,
  Users,
} from "lucide";
import type { IconNode } from "lucide";

export interface NavItem {
  segment: string;
  label: string;
  icon: IconNode;
  /** Shown only when the instance grant carries this scope. */
  scope?: string;
}

export const INSTANCE_NAV: readonly NavItem[] = [
  { segment: "", label: "Overview", icon: LayoutDashboard },
  { segment: "projects", label: "Projects", icon: LayoutGrid },
  { segment: "activity", label: "Activity", icon: Activity },
  { segment: "usage", label: "Usage", icon: Gauge },
];

export const INSTANCE_ADMIN_NAV: readonly NavItem[] = [
  {
    segment: "identity",
    label: "Identity",
    icon: Fingerprint,
    scope: "instance:admin",
  },
  { segment: "members", label: "Members", icon: Users, scope: "instance:admin" },
  { segment: "tokens", label: "Tokens", icon: ShieldCheck, scope: "instance:admin" },
  { segment: "audit", label: "Audit log", icon: ScrollText },
  { segment: "settings", label: "Instance", icon: Server },
];

export const PROJECT_TABS: readonly NavItem[] = [
  { segment: "", label: "Overview", icon: LayoutDashboard },
  { segment: "deployments", label: "Deployments", icon: Rocket },
  { segment: "logs", label: "Logs", icon: TerminalSquare },
  { segment: "analytics", label: "Analytics", icon: ChartColumn },
  { segment: "errors", label: "Errors", icon: TriangleAlert },
  { segment: "data", label: "Data", icon: Database },
  { segment: "env", label: "Environment", icon: KeyRound },
  { segment: "access", label: "Access", icon: Lock },
  { segment: "domains", label: "Domains", icon: Globe },
  { segment: "email", label: "Email", icon: Mail },
  { segment: "triggers", label: "Triggers", icon: Clock },
  { segment: "ci", label: "CI", icon: History },
  { segment: "settings", label: "Settings", icon: SlidersHorizontal },
];

export const PROJECT_LABS: readonly NavItem[] = [
  { segment: "labs/replay", label: "Replay", icon: FlaskConical },
];

export const ACCOUNT_NAV: readonly NavItem[] = [
  { segment: "account", label: "Account", icon: Settings },
];
