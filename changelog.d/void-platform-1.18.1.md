### Changed

- Noite's Void platform contract is now 1.18.1: `/.well-known/void-platform` advertises `platformVersion` `1.18.1`, so the stock `void@1.18.1` (and `void@latest`) CLI connects and deploys while the pinned `void@1.17.1` and `void@1.13.1` lanes stay supported.
- The pinned edge dispatch slice and ISR key vectors now track `@void/edge` and `@void/isr` 1.18.1, the void-compat matrix adds a pinned 1.18.1 lane, and the dashboard pins `void` 1.18.1. Static conformance deploys publish from a dedicated `site/` directory because Void 1.18 refuses to deploy the project root.
