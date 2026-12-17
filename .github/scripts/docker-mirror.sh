#!/bin/sh
# Point CI's container engines at a Docker Hub pull-through mirror so
# GitHub-hosted runners never pull docker.io images anonymously (Docker Hub
# rate-limited us on 2026-12-16: HTTP 429, ~75 min of red runs).
#
# Docker daemon: merges `registry-mirrors` into /etc/docker/daemon.json and
# restarts dockerd. Applies to `docker pull`, `docker build` (BuildKit in the
# daemon), compose `up`, job runtime pulls and sandbox image builds. The
# daemon falls back to Docker Hub when the mirror misses or is unreachable.
# Dockerfile builds through a separate buildx container driver do not read
# this file: their builder needs `[registry."docker.io"] mirrors = [...]` in
# buildkitd config too.
#
# Podman: writes the docker.io mirror to
# /etc/containers/registries.conf.d/ (rootful podman, which the
# sandbox-podman lane starts after installing it). Call `podman` after
# installing podman, before starting the service.
#
# Job `services:` containers start before any step, so they cannot wait for
# this script; their image ref must name the mirror explicitly.
#
# Usage: sh .github/scripts/docker-mirror.sh [docker|podman|both]

set -eu

host="${CI_DOCKERHUB_MIRROR:-mirror.gcr.io}"
case "$host" in
  http://* | https://*) host="${host#*://}" ;;
esac
url="https://${host}"

configure_docker() {
  sudo mkdir -p /etc/docker
  sudo python3 - "$url" <<'PY'
import json
import pathlib
import sys

url = sys.argv[1]
path = pathlib.Path("/etc/docker/daemon.json")
if path.exists():
    try:
        config = json.loads(path.read_text())
    except json.JSONDecodeError as error:
        raise SystemExit(f"error: /etc/docker/daemon.json is not valid JSON: {error}")
else:
    config = {}

mirrors = config.get("registry-mirrors", [])
if not isinstance(mirrors, list):
    raise SystemExit("error: registry-mirrors in /etc/docker/daemon.json is not a list")
if url not in mirrors:
    mirrors = [url, *mirrors]
config["registry-mirrors"] = mirrors
path.write_text(json.dumps(config, indent=2) + "\n")
PY

  if ! (command -v systemctl >/dev/null 2>&1 && sudo systemctl restart docker); then
    sudo service docker restart
  fi

  attempts=0
  until docker info >/dev/null 2>&1; do
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 60 ]; then
      echo "::error::docker daemon did not come back after restart" >&2
      exit 1
    fi
    sleep 1
  done

  mirrors="$(docker info --format '{{json .RegistryConfig.Mirrors}}')"
  echo "docker registry mirrors: $mirrors"
  case "$mirrors" in
    *"$url"*) ;;
    *)
      echo "::error::docker daemon did not pick up registry mirror $url (got $mirrors)" >&2
      exit 1
      ;;
  esac
}

configure_podman() {
  sudo mkdir -p /etc/containers/registries.conf.d
  tmp="$(mktemp)"
  cat >"$tmp" <<EOF
# Noite CI: pull Docker Hub images through the pull-through mirror.
[[registry]]
location = "docker.io"
[[registry.mirror]]
location = "$host"
EOF
  sudo install -m 644 "$tmp" /etc/containers/registries.conf.d/10-noite-dockerhub-mirror.conf
  rm -f "$tmp"
  echo "podman docker.io mirror: $host"
  sed -n '1,20p' /etc/containers/registries.conf.d/10-noite-dockerhub-mirror.conf
}

mode="${1:-both}"
case "$mode" in
  docker) configure_docker ;;
  podman) configure_podman ;;
  both)
    configure_docker
    if command -v podman >/dev/null 2>&1; then
      configure_podman
    fi
    ;;
  -h | --help)
    echo "usage: sh .github/scripts/docker-mirror.sh [docker|podman|both]"
    ;;
  *)
    echo "error: unknown mode: $mode" >&2
    echo "usage: sh .github/scripts/docker-mirror.sh [docker|podman|both]" >&2
    exit 2
    ;;
esac
