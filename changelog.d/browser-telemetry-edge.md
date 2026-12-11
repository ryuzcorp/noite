### Added

- Hosted external ingress with a signed authorization hook can collect browser errors and single-page navigations. Set `browserTelemetry` to `false` in project settings to stop collection. Ordinary self-hosted installs keep their own HTML and routes, including `/_outer/c.js` and `/_outer/b`.
