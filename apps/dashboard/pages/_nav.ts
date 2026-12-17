// Console navigation. Instance destinations live in the sidebar; project
// destinations are the tabs under the project header. `segment` is the path
// below `/i/:instance` or `/i/:instance/p/:project` ("" for the index).
import {
  Activity,
  AppWindow,
  Database,
  Fingerprint,
  FlaskConical,
  Gauge,
  Globe,
  KeyRound,
  LayoutDashboard,
  LayoutGrid,
  Rocket,
  ScrollText,
  Server,
  Settings,
  ShieldCheck,
  SlidersHorizontal,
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

export const NOITE_ID_NAV: readonly NavItem[] = [
  { segment: "identity", label: "Users", icon: Fingerprint, scope: "instance:admin" },
  { segment: "members", label: "Operators", icon: Users, scope: "instance:admin" },
  { segment: "identity/groups", label: "Groups", icon: Users, scope: "instance:admin" },
  { segment: "identity/apps", label: "OIDC Apps", icon: AppWindow, scope: "instance:admin" },
  { segment: "tokens", label: "CI Trust & Tokens", icon: ShieldCheck, scope: "instance:admin" },
  {
    segment: "identity/settings",
    label: "ID Settings",
    icon: SlidersHorizontal,
    scope: "instance:admin",
  },
];

export const INSTANCE_ADMIN_NAV: readonly NavItem[] = [
  { segment: "audit", label: "Audit log", icon: ScrollText },
  { segment: "settings", label: "Settings", icon: Server },
];

export const PROJECT_TABS: readonly NavItem[] = [
  { segment: "", label: "Overview", icon: LayoutDashboard },
  { segment: "deployments", label: "Deployments", icon: Rocket },
  { segment: "logs", label: "Observability", icon: Activity },
  { segment: "data", label: "Data", icon: Database },
  { segment: "env", label: "Environment", icon: KeyRound },
  { segment: "domains", label: "Domains", icon: Globe },
  { segment: "settings", label: "Settings", icon: SlidersHorizontal },
];

export const PROJECT_LABS: readonly NavItem[] = [
  { segment: "labs/replay", label: "Replay", icon: FlaskConical },
];

export const ACCOUNT_NAV: readonly NavItem[] = [
  { segment: "account", label: "Account", icon: Settings },
];
