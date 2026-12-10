### Security

- Tenant and preview Cello fleets bind their app-serving listener to `127.0.0.1:<port>` instead of `0.0.0.0:<port>`; the token-guarded internal listener and the advertised node address were already loopback. Caddy is co-located and always dials `127.0.0.1`, and a single-node fleet has no remote peer, so no supported profile needed a wildcard. On a host-network install a `0.0.0.0` fleet port accepted packets addressed to the host's public IP — the kernel routes those via `lo` — while the tenant egress policy only rejects loopback destinations, letting one project's build or release reach another project's app past the edge. Replay side fleets use the same address builder and are loopback too.

### Operator action required

- None: the runner image update is the whole fix. No configuration, port allocation or database change.
