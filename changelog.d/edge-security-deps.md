### Security

- Update the edge module's transitive Go dependencies to close Dependabot alerts: `github.com/klauspost/compress` to 1.20.2 (zstd two-block frame panic), the OpenTelemetry set to 1.47.0, and Smallstep's `certificates`/`crypto`/`cli-utils` to releases on `go-jose/v4`, removing the unpatched `github.com/go-jose/go-jose/v3` dependency. Caddy remains at 2.11.9.
