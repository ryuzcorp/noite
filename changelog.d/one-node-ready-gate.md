### Fixed

- Tenant fleets no longer wait on Cello's fleet-readiness gate (`CELLO_READY_FLEET_GATE_MS=0`): every app is a one-node fleet with no fleet capacity to wait for, and the gate withheld the health 200 until the node's own published capacity showed memory headroom — which a tight per-app cap never does, because the gate measures RSS against 76% of `memory.max`. Deploys of a capped app then timed out at their 120 s health gate while the fleet was actually serving.
