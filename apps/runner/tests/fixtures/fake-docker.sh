#!/bin/sh
# Minimal fake container CLI for the CI builder-stage tests: just enough of
# the ryuz_workflow contract to create/start a "container", copy the worktree
# in, run a step (exit code from the `step-exit` file next to this script),
# and copy `dist/` back out. No sleeps, no docker, deterministic.
DIR=$(dirname "$0")
cmd=$1
shift
case "$cmd" in
  ps) exit 0;;
  create) echo "fake-container-id"; exit 0;;
  start|kill) exit 0;;
  rm) exit 0;;
  cp)
    case "$1" in
      *:/work/*) mkdir -p "$2" && printf 'fake\n' > "$2/from-ci.txt"; exit 0;;
      *) exit 0;;
    esac;;
  exec)
    case "$*" in
      *"chown -R"*) exit 0;;
    esac
    if [ -e "$DIR/step-exit" ]; then exit "$(cat "$DIR/step-exit")"; fi
    exit 0;;
  *) echo "unexpected: $cmd" >&2; exit 99;;
esac
