#!/usr/bin/env bash
# Noite CLI installer: downloads the `noite` release binary and installs it.
#
#   curl -fsSL https://noite.now/run.sh | bash -s install
#   curl -fsSL https://noite.now/run.sh | bash -s install --version 0.3.0-beta.13
#
# This only installs the `noite` binary. It does not install Docker, write
# /opt/noite, create a server configuration or start anything. On a fresh
# server, install the CLI and then run `noite up` to provision and start Noite.
#
# Environment:
#   NOITE_VERSION   release tag to install (same as --version; leading v optional)
#   NOITE_BIN_DIR   install directory override
set -euo pipefail

usage() {
  cat <<'EOF'
usage: curl -fsSL https://noite.now/run.sh | bash -s install [--version <tag>] [--pre]

Installs the noite CLI binary from the ryuzcorp/noite GitHub release for this
platform. Does not install or start the Noite server; run `noite up` after.

Options:
  --version <tag>  install a specific release tag (leading v optional)
  --pre            accept the newest published release, pre-releases included
                   (the default already selects the newest release)
  -h, --help       show this help

Environment:
  NOITE_VERSION    release tag to install (same as --version)
  NOITE_BIN_DIR    install directory (default: /usr/local/bin as root,
                   else ${XDG_BIN_HOME:-$HOME/.local/bin})

To stop or remove a server install, use `noite down` or `noite uninstall`.
EOF
}

[[ "${1:-}" != "-s" ]] || shift

name="${1:-}"
case "$name" in
  install)
    shift
    ;;
  -h | --help | help | "")
    usage
    [[ -n "$name" || "${1:-}" == "-h" || "${1:-}" == "--help" || "${1:-}" == "help" ]] || exit 1
    exit 0
    ;;
  uninstall)
    echo "error: run.sh only installs the noite CLI; remove a server with 'noite uninstall'" >&2
    exit 1
    ;;
  *)
    usage >&2
    echo "error: unknown command '$name' (expected install)" >&2
    exit 1
    ;;
esac

version_input="${NOITE_VERSION:-}"
while (($# > 0)); do
  case "$1" in
    --version)
      (($# >= 2)) || { echo "error: --version requires a value" >&2; exit 2; }
      version_input="$2"
      shift 2
      ;;
    --version=*)
      version_input="${1#--version=}"
      shift
      ;;
    --pre)
      # Accepted for compatibility: the default already selects the newest
      # published release, pre-releases included.
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      echo "error: unknown option '$1'" >&2
      exit 2
      ;;
  esac
done

need() {
  command -v "$1" >/dev/null 2>&1 || { echo "error: required command '$1' not found" >&2; exit 1; }
}
need curl
need tar
need mktemp
need install

# OS and architecture. Only Linux and macOS hosts are supported.
raw_os=$(uname -s)
case "$raw_os" in
  Linux) os=linux ;;
  Darwin) os=darwin ;;
  *)
    echo "error: unsupported operating system '$raw_os' (supported: Linux, Darwin)" >&2
    exit 1
    ;;
esac
raw_arch=$(uname -m)
case "$raw_arch" in
  x86_64 | amd64) arch=amd64 ;;
  arm64 | aarch64) arch=arm64 ;;
  *)
    echo "error: unsupported architecture '$raw_arch' (supported: x86_64/amd64, arm64/aarch64)" >&2
    exit 1
    ;;
esac

normalize_version() {
  local v="$1"
  v="${v#v}"
  [[ "$v" =~ ^[0-9A-Za-z._+-]+$ ]] || { echo "error: invalid release version '$1'" >&2; exit 1; }
  printf '%s' "$v"
}

if [[ -n "$version_input" ]]; then
  version=$(normalize_version "$version_input")
else
  # The newest published release, pre-releases included. GitHub's list order is
  # not "newest first": a release marked Latest can precede newer pre-releases,
  # so sort by published_at. Drafts have no published_at; skip them explicitly.
  releases=$(curl -fsSL --max-time 20 \
    -H 'Accept: application/vnd.github+json' \
    "https://api.github.com/repos/ryuzcorp/noite/releases?per_page=30") || {
    echo "error: could not fetch the Noite release list from GitHub" >&2
    exit 1
  }
  tag=$(printf '%s\n' "$releases" |
    awk '
      /"tag_name"[[:space:]]*:/ {
        line = $0
        sub(/^.*"tag_name"[[:space:]]*:[[:space:]]*"/, "", line)
        sub(/".*$/, "", line)
        tag = line
      }
      /"published_at"[[:space:]]*:/ {
        line = $0
        sub(/^.*"published_at"[[:space:]]*:[[:space:]]*"/, "", line)
        sub(/".*$/, "", line)
        if (tag != "" && line != "" && line != "null") print line "\t" tag
        tag = ""
      }
      /"draft"[[:space:]]*:[[:space:]]*true/ { tag = "" }
    ' | sort -r | awk -F'\t' 'NR == 1 { print $2 }') || tag=""
  [[ -n "$tag" ]] || {
    echo "error: could not find a published Noite release on GitHub" >&2
    exit 1
  }
  version=$(normalize_version "$tag")
fi

asset="noite-${version}-${os}-${arch}.tar.gz"
base_url="https://github.com/ryuzcorp/noite/releases/download/v${version}"

tmp=$(mktemp -d)
cleanup() { rm -rf "$tmp"; }
trap cleanup EXIT

download() {
  local url="$1" dest="$2" what="$3"
  if ! curl -fsSL --retry 2 --max-time 300 -o "$dest" "$url"; then
    echo "error: could not download ${what} from ${url} (is v${version} a published release with ${os}-${arch} binaries?)" >&2
    exit 1
  fi
}

download "${base_url}/${asset}" "$tmp/$asset" "$asset"
download "${base_url}/SHA256SUMS" "$tmp/SHA256SUMS" "SHA256SUMS"

expected=$(awk -v f="$asset" '
  {
    name = $2
    sub(/^\*/, "", name)
    sub(/^\.\//, "", name)
    if (name == f) { print tolower($1); found = 1; exit }
  }
  END { if (!found) exit 1 }
' "$tmp/SHA256SUMS") || {
  echo "error: SHA256SUMS has no entry for ${asset}" >&2
  exit 1
}
[[ "$expected" =~ ^[0-9a-f]{64}$ ]] || {
  echo "error: malformed SHA256SUMS entry for ${asset}" >&2
  exit 1
}

if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$tmp/$asset" | awk '{ print $1 }')
elif command -v shasum >/dev/null 2>&1; then
  actual=$(shasum -a 256 "$tmp/$asset" | awk '{ print $1 }')
else
  echo "error: need sha256sum or shasum to verify the download" >&2
  exit 1
fi
actual=$(printf '%s' "$actual" | tr 'A-F' 'a-f')
if [[ "$actual" != "$expected" ]]; then
  echo "error: checksum mismatch for ${asset}" >&2
  echo "  expected: ${expected}" >&2
  echo "  actual:   ${actual}" >&2
  exit 1
fi

mkdir -p "$tmp/extract"
tar -xzf "$tmp/$asset" -C "$tmp/extract"
[[ -f "$tmp/extract/noite" ]] || {
  echo "error: archive ${asset} does not contain the noite binary" >&2
  exit 1
}

if [[ -n "${NOITE_BIN_DIR:-}" ]]; then
  bin_dir="$NOITE_BIN_DIR"
elif [[ "$(id -u)" -eq 0 ]]; then
  bin_dir=/usr/local/bin
else
  bin_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
fi

mkdir -p "$bin_dir" || { echo "error: could not create ${bin_dir}" >&2; exit 1; }
install -m 0755 "$tmp/extract/noite" "$bin_dir/noite" || {
  echo "error: could not install noite into ${bin_dir}" >&2
  exit 1
}

case ":${PATH:-}:" in
  *":${bin_dir}:"*) ;;
  *)
    echo "note: ${bin_dir} is not on PATH; add it, for example:" >&2
    echo "  export PATH=\"${bin_dir}:\$PATH\"" >&2
    ;;
esac

echo "Installed noite ${version} (${os}-${arch}) to ${bin_dir}/noite" >&2
echo "Next: run 'noite up' on your server to provision and start Noite (requires root/sudo)." >&2
