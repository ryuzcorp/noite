export const GITHUB_URL = "https://github.com/ryuzcorp/noite";

export const INSTALL_COMMAND =
  "curl -fsSL https://noite.now/run.sh | bash -s install --pre";

export const CLI_INSTALL_COMMAND =
  "mise use -g 'github:ryuzcorp/noite[prerelease=true]'";

export const INSTALL_METHODS = [
  { command: INSTALL_COMMAND, id: "curl", label: "curl" },
  { command: CLI_INSTALL_COMMAND, id: "mise", label: "mise" },
] as const;

export const FEATURES = [
  {
    body: "Push to a Git remote, connect a GitHub repository or run void deploy from your project. Follow each build in the Console.",
    href: "/apps/deploy",
    icon: "M4 5l7 7-7 7m9 0h8",
    title: "Git and Void CLI",
  },
  {
    body: "Run Workers on Cello with Durable Objects, D1, R2, KV and Queues. Check which bindings your app can bring across.",
    href: "https://cello.ryuzcorp.com/reference/cloudflare-compat",
    icon: "M4 6c0-5 16-5 16 0S4 11 4 6v12c0 5 16 5 16 0V6M4 12c0 5 16 5 16 0",
    title: "Stateful Workers",
  },
  {
    body: "Let a coding agent inspect logs, create previews or run Replay over MCP. Keep production deploys behind a separate permission.",
    href: "/reference/mcp",
    icon: "M8 4H5a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h3m8-16h3a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2h-3M8 12h8m-4-4v8",
    title: "Scoped agent access",
  },
  {
    body: "Sign in to the Console with a passkey on your instance. Give your own apps the same sign-in through OpenID Connect.",
    href: "/self-hosting/noite-id",
    icon: "M14 13a6 6 0 1 1-3-3l7-7h4v4l-2 2h-3v3h-2zM7 17h.01",
    title: "Noite ID",
  },
  {
    body: "Follow requests, latency and errors across deployments. Start a Replay scenario directly from a captured error.",
    href: "/apps/observe",
    icon: "M2 12h5l3-9 4 18 3-9h5",
    title: "Logs and metrics",
  },
  {
    body: "Manage multiple instances from one Console, or run headless. Use the same runner API from your terminal and CI.",
    href: "/self-hosting/console",
    icon: "M3 4h18v13H3zM8 21h8m-4-4v4M3 8h18M9 8v9",
    title: "Optional Console",
  },
];

export const LINKS = {
  Developers: [
    ["Documentation", "/introduction"],
    ["CLI", "/reference/cli"],
    ["HTTP API", "/reference/api"],
    ["MCP", "/reference/mcp"],
  ],
  "Self-hosting": [
    ["Install", "/self-hosting/install"],
    ["Storage", "/self-hosting/storage"],
    ["Operations", "/self-hosting/operations"],
    ["Known limits", "/self-hosting/known-limits"],
  ],
  Community: [
    ["GitHub", GITHUB_URL],
    ["Releases", `${GITHUB_URL}/releases`],
    ["Discord", "https://discord.gg/WnVTMCTz74"],
    ["Cello", "https://cello.ryuzcorp.com/"],
  ],
};
