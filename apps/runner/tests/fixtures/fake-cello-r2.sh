#!/bin/sh
# Fake `cello` for the runner's R2 seam tests (`host/storage/r2.rs`). One
# committed copy serves every test: each test symlinks it into its own
# fixture dir, so the executed file is never freshly written (exec'ing a
# freshly-written file under parallel load spuriously fails with ETXTBSY).
# `$2` is the verb; fixtures live next to the symlink, never here.
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/invocations.log"
if [ -f "$dir/fail-next" ]; then cat "$dir/fail-next" >&2; rm "$dir/fail-next"; exit 1; fi
# A failing answer carried on stdout (`cello r2 head|get --json` prints the
# not_found object there with exit 1): no stderr, just the fixture's bytes.
if [ -f "$dir/fail-next-stdout" ]; then cat "$dir/fail-next-stdout"; rm "$dir/fail-next-stdout"; exit 1; fi
case "$2" in
  list) cat "$dir/list.json";;
  head) cat "$dir/head.json";;
  # A `hold` fifo makes one put/delete wait inside the backend verb: the fake
  # writes `held`, then blocks until the test writes a release line. A failed
  # read (EOF without the newline) fails the verb instead of silently
  # succeeding. Absent the fifo (every other seam test) the verb succeeds
  # immediately. `completed.log` marks the verb's success point.
  put|delete)
    if [ -p "$dir/hold" ]; then
      printf 'held\n' > "$dir/hold"
      read -r _ < "$dir/hold" || exit 1
    fi
    printf '%s ok\n' "$2" >> "$dir/completed.log"
    ;;
  # A `slow-get` file holds the number of seconds to stall mid-body: the
  # first 1500 bytes arrive at once (past the 1 KiB verdict window), then
  # nothing until the sleep ends — the download idle-deadline tests stall
  # the backend on purpose.
  get) if [ -f "$dir/slow-get" ]; then head -c 1500 "$dir/body.bin"; sleep "$(cat "$dir/slow-get")"; tail -c +1501 "$dir/body.bin"; else cat "$dir/body.bin"; fi;;
  *) echo "unexpected: $*" >&2; exit 1;;
esac
