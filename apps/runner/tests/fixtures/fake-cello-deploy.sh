#!/bin/sh
# Fake `cello` for the workload-identity record tests
# (`deploy::oidc_identity::record_if_oidc`). One committed copy serves every
# test: each test symlinks it into its own fixture dir, so the executed file
# is never freshly written (exec'ing a freshly-written file under parallel
# load spuriously fails with ETXTBSY). The canned `cello deploy --dry-run
# --json` row lives in `$dir/row.json` next to the symlink, never here.
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/invocations.log"
if [ -f "$dir/fail-next" ]; then cat "$dir/fail-next" >&2; rm "$dir/fail-next"; exit 1; fi
if [ "$1" = "deploy" ] && [ -f "$dir/row.json" ]; then cat "$dir/row.json"; exit 0; fi
echo "unexpected: $*" >&2; exit 1
