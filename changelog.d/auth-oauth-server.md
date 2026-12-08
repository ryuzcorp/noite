### Added

- The runner is now its own OAuth 2.1 authorization server: sign in once with a passkey and consent per app, with PKCE, refresh-token rotation, and revocation that takes effect on the next request. The Void CLI logs in through the browser consent page, and MCP clients discover auth via the standard 401 resource-metadata challenge.
