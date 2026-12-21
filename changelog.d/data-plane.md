### Changed

- Data workbenches (D1, KV, R2, Durable Objects) talk to each fleet over its HTTP admin API (`/_cello/admin/v1/...`, operator-bearer auth) instead of spawning a `cello` subprocess per call. Same wake semantics (parked or listener-less fleets bail before dialling), batching, deadlines, streaming and caps as before. Requires the bundled Cello 0.8 fleet image (the admin surface it dials does not exist on older fleets); fleets upgrade with the runner, so no operator action.
