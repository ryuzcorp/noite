### Fixed

- Tunnel loopback trust is scoped to the tunnel listener (`servers 127.0.0.1:<tunnel port>`): the public `:80`/`:443` listeners keep only the operator's `NOITE_TRUSTED_PROXIES` ranges, so a local process can no longer set forwarding headers on public traffic. A loopback sidecar pointed at the tunnel port (e.g. `tailscale serve`) keeps working — its `X-Forwarded-For` arrives from loopback and counts as the visitor — but anything able to reach the loopback port can claim any visitor address there, so keep the tunnel listener reachable only from the host itself.
