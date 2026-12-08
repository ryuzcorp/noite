// Shared scope picker options (sign-in + invites): wire name + one-line
// blurb. `project:read` is the base read scope and always stays checked.

export interface ScopeOption {
  scope: string;
  blurb: string;
  locked?: boolean;
}

export const SCOPES: readonly ScopeOption[] = [
  { blurb: "List projects, read status, logs, and metrics.", locked: true, scope: "project:read" },
  { blurb: "Create and manage previews.", scope: "project:preview" },
  { blurb: "Run Replay comparisons and read diffs.", scope: "project:replay" },
  { blurb: "Deploy and roll back production, edit env vars.", scope: "project:deploy" },
  { blurb: "Inspect D1, R2, and Durable Objects.", scope: "project:data:read" },
  { blurb: "Mutate D1, R2, and Durable Objects.", scope: "project:data:write" },
  { blurb: "Opt-in interactive workspace access (never implied).", scope: "project:sandbox" },
  { blurb: "Principals, grants, GitHub setup, ingress. Full control.", scope: "instance:admin" },
];
