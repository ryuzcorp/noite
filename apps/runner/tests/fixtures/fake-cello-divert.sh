#!/bin/sh
# Fake `cello` for divert-hold tests (`host/deploy.rs` boot restore and hold
# inheritance): `activate` records its pins and optionally fails,
# `versions --json` cats the fixture's pins. One committed copy serves every
# test: each test symlinks it into its own fixture dir, so the executed file
# is never freshly written (exec'ing a freshly-written file under parallel
# load spuriously fails with ETXTBSY). The dir is derived from the invoked
# path because the boot restore builds its own cello env and `exec` clears
# the rest (`FAKE_CELLO_*` would never arrive).
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/argv.log"
if [ "$1" = "activate" ]; then
  if [ -f "$dir/activate.fail" ]; then cat "$dir/activate.fail" >&2; exit 1; fi
  exit 0
elif [ "$1" = "versions" ]; then
  cat "$dir/versions.json"
else
  echo "unexpected cello call: $*" >&2; exit 1
fi
