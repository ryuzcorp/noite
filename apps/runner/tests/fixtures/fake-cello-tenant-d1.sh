#!/bin/sh
# Fake `cello` for the runner's tenant D1 migrate and pre-migration snapshot
# tests (`host/deploy.rs` tenant-D1 sequencing). One committed copy serves
# every test: each test symlinks it into its own fixture dir, so the executed
# file is never freshly written (exec'ing a freshly-written file under
# parallel load spuriously fails with ETXTBSY).
#
# - `d1 execute ...`: prints canned `--json` rows, unless
#   `$FAKE_CELLO_DIR/execute.fail` exists (a missing database), in which
#   case its content goes to stderr and the call fails. The first `execute`
#   call in the log prints `$FAKE_CELLO_DIR/execute-before`, later calls print
#   `execute-after` — the bookkeeping-table diff the deploy logs.
# - `d1 export ...`: writes a canned SQL dump to the `--output` path (or
#   `$FAKE_CELLO_EXPORT_SQL` when set), unless
#   `$FAKE_CELLO_DIR/export.fail` exists, in which case its content goes to
#   stderr and the call fails — an unreachable database failing the snapshot.
n=0
if [ -f "$FAKE_CELLO_LOG" ]; then n=$(wc -l < "$FAKE_CELLO_LOG"); fi
printf '%s\n' "$*" >> "$FAKE_CELLO_LOG"
if [ "$1" = "d1" ] && [ "$2" = "execute" ]; then
  if [ -f "$FAKE_CELLO_DIR/execute.fail" ]; then cat "$FAKE_CELLO_DIR/execute.fail" >&2; exit 1; fi
  count=$(grep -c "d1 execute" "$FAKE_CELLO_LOG" 2>/dev/null || echo 1)
  if [ "$count" -le 1 ]; then
    cat "$FAKE_CELLO_DIR/execute-before" 2>/dev/null || true
  else
    cat "$FAKE_CELLO_DIR/execute-after" 2>/dev/null || true
  fi
  exit 0
fi
if [ "$1" = "d1" ] && [ "$2" = "export" ]; then
  out=""
  prev=""
  for arg in "$@"; do
    if [ "$prev" = "--output" ]; then out="$arg"; fi
    prev="$arg"
  done
  if [ -z "$out" ]; then echo "export needs --output" >&2; exit 1; fi
  if [ -f "$FAKE_CELLO_DIR/export.fail" ]; then cat "$FAKE_CELLO_DIR/export.fail" >&2; exit 1; fi
  if [ -n "$FAKE_CELLO_EXPORT_SQL" ] && [ -f "$FAKE_CELLO_EXPORT_SQL" ]; then cat "$FAKE_CELLO_EXPORT_SQL" > "$out"; else printf 'CREATE TABLE _snapshot (id INTEGER);\n' > "$out"; fi
  exit 0
fi
if [ "$1" = "d1" ] && [ "$2" = "migrations" ] && [ "$3" = "apply" ]; then
  if [ -f "$FAKE_CELLO_DIR/apply.fail" ]; then cat "$FAKE_CELLO_DIR/apply.fail" >&2; exit 1; fi
  exit 0
fi
echo "unexpected cello call: $*" >&2
exit 1
