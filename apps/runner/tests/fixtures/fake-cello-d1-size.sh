#!/bin/sh
# Fake `cello` for the runner's authoritative D1 usage sampler tests
# (`host/d1_usage`). Each test symlinks it into its own fixture dir, so the
# fixture reads its state from the symlink's own directory (no env needed)
# and concurrent tests never share stdin/state.
#
# - `d1 size DATABASE ...`: prints, in order of precedence,
#   `$DIR/size.fail` (all databases fail) or `$DIR/size-$DATABASE.fail`
#   on stderr with exit 1; else `$DIR/size-$DATABASE.json`; else
#   `$DIR/size.json`; else a materialized 4096-byte answer.
# - `$DIR/leak-env` makes the default answer echo `AWS_SECRET_ACCESS_KEY`
#   into an extra JSON field, proving the sampler stores only parsed numbers.
# - Every argv is appended to `$DIR/argv.log` (the credential assertion: env
#   values must never become argv).
dir="${FAKE_CELLO_DIR:-$(dirname "$0")}"
log="${FAKE_CELLO_LOG:-$dir/argv.log}"
printf '%s\n' "$*" >> "$log"
if [ "$1" = "d1" ] && [ "$2" = "size" ]; then
  db="$3"
  if [ -f "$dir/size.fail" ] || [ -f "$dir/size-$db.fail" ]; then
    echo "fake d1 size failure for $db" >&2
    exit 1
  fi
  if [ -f "$dir/size-$db.json" ]; then
    cat "$dir/size-$db.json"
    exit 0
  fi
  if [ -f "$dir/size.json" ]; then
    cat "$dir/size.json"
    exit 0
  fi
  if [ -f "$dir/leak-env" ]; then
    printf '{"version":1,"bytes":4096,"materialized":true,"leak":"%s"}\n' "$AWS_SECRET_ACCESS_KEY"
    exit 0
  fi
  echo '{"version":1,"bytes":4096,"materialized":true}'
  exit 0
fi
echo "unexpected cello call: $*" >&2
exit 1
