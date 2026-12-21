### Fixed

- D1 verify stray sweeps are scoped to the owning runner: scratch nodes are tagged with a work-dir-derived instance token plus the operation id, and the sweep matches only that tag. A sibling runner (or a concurrent test) sharing the pid namespace and the scratch prefix no longer gets its nodes SIGTERMed by another runner's reap.
