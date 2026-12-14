#!/usr/bin/env bash
# Install the HiveR agent on Ubuntu/Debian with systemd. Run as root.
#
#   sudo ./install-agent.sh --server-url https://hiver.example.com \
#        --binary ./hiver-agent --job-types echo \
#        --node-token-file ./node-token [--with-ai]
#
# --with-ai also installs llama-server (CPU build, pinned and checksummed) for chat and embeddings.
#
# Secrets come from files, never from the command line (they would show up in `ps`).
# Add --dry-run to print what would happen without changing anything.
set -euo pipefail

SERVER_URL="" BINARY="" JOB_TYPES="echo" TOKEN_FILE="" MAX_SLOTS="2" DRY=0 AI=0
LLAMA_TAG=b13267
LLAMA_SHA_x64=a90ce9079e39e85fda069ed8241b199837eccc8d5f6462f3a6ad73376cc55440
LLAMA_SHA_arm64=c1684fabd2328009d80d86237310ff24ae4dc6baf7ba2ea1f26b4caeb9a6f14c
SVC_SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/hiver-agent.service"

die() { echo "error: $*" >&2; exit 1; }
run() { if [ "$DRY" = 1 ]; then echo "+ $*"; else "$@"; fi; }

while [ $# -gt 0 ]; do
  case "$1" in
    --server-url) SERVER_URL="$2"; shift 2 ;;
    --binary) BINARY="$2"; shift 2 ;;
    --job-types) JOB_TYPES="$2"; shift 2 ;;
    --node-token-file) TOKEN_FILE="$2"; shift 2 ;;
    --max-slots) MAX_SLOTS="$2"; shift 2 ;;
    --with-ai) AI=1; shift ;;
    --dry-run) DRY=1; shift ;;
    *) die "unknown option: $1" ;;
  esac
done

[ "$DRY" = 1 ] || [ "$(id -u)" = 0 ] || die "run as root"
case "$SERVER_URL" in https://*|http://127.0.0.1:*) ;; *) die "--server-url must be https://..." ;; esac
[[ "$JOB_TYPES" =~ ^[a-z0-9_,-]+$ ]] || die "--job-types: letters, digits, _ - and commas only"
[[ "$MAX_SLOTS" =~ ^[0-9]+$ ]] || die "--max-slots must be a number"
[ -f "$BINARY" ] || die "--binary not found: $BINARY"
[ -f "$TOKEN_FILE" ] || die "--node-token-file not found"
[ -f "$SVC_SRC" ] || die "hiver-agent.service not found next to this script"
if [ "$DRY" = 0 ]; then
  command -v docker >/dev/null || die "docker is not installed (the agent runs every job in a container)"
  [ "$(uname -s)" = Linux ] || die "this script is for Linux"
fi
if [ "$AI" = 1 ]; then
  case "$(uname -m)" in
    x86_64) ARCH=x64 SHA=$LLAMA_SHA_x64 ;;
    aarch64|arm64) ARCH=arm64 SHA=$LLAMA_SHA_arm64 ;;
    *) die "--with-ai: no llama-server build for $(uname -m)" ;;
  esac
  [ "$DRY" = 1 ] || command -v curl >/dev/null || die "--with-ai needs curl"
fi

id hiver-agent >/dev/null 2>&1 || run useradd --system --home /var/lib/hiver --shell /usr/sbin/nologin hiver-agent
run install -d -m 0750 -o hiver-agent -g hiver-agent /var/lib/hiver /var/lib/hiver/work
run install -d -m 0750 -o root -g hiver-agent /etc/hiver
# The binary lives where the agent user can replace it: signed self-updates write here.
run install -d -m 0750 -o hiver-agent -g hiver-agent /var/lib/hiver/bin
run install -m 0755 -o hiver-agent -g hiver-agent "$BINARY" /var/lib/hiver/bin/hiver-agent
# Root helpers and the sudoers file for OS updates. Checked with visudo before they are put in place.
HERE="$(cd "$(dirname "$0")" && pwd)"
run install -d -m 0755 -o root -g root /usr/local/lib/hiver
run install -m 0755 -o root -g root "$HERE/os-update" /usr/local/lib/hiver/os-update
run install -m 0755 -o root -g root "$HERE/os-install" /usr/local/lib/hiver/os-install
if [ "$DRY" = 1 ]; then echo "+ visudo -cf $HERE/sudoers-hiver-agent"; else visudo -cf "$HERE/sudoers-hiver-agent" >/dev/null || die "sudoers file is invalid"; fi
run install -m 0440 -o root -g root "$HERE/sudoers-hiver-agent" /etc/sudoers.d/hiver-agent
run install -m 0600 -o hiver-agent -g hiver-agent "$TOKEN_FILE" /etc/hiver/node-token

ENV_TMP="$(mktemp)" DL="$(mktemp -d)"
trap 'rm -rf "$ENV_TMP" "$DL"' EXIT
if [ "$AI" = 1 ]; then
  run apt-get install -y libgomp1
  run curl -fsSL -o "$DL/llama.tgz" "https://github.com/ggml-org/llama.cpp/releases/download/$LLAMA_TAG/llama-$LLAMA_TAG-bin-ubuntu-$ARCH.tar.gz"
  if [ "$DRY" = 0 ]; then
    echo "$SHA  $DL/llama.tgz" | sha256sum -c - >/dev/null || die "llama-server download does not match its checksum"
  fi
  run install -d -m 0755 -o root -g root /usr/local/lib/hiver/llama
  run tar xzf "$DL/llama.tgz" -C /usr/local/lib/hiver/llama --strip-components=1 --no-same-owner
fi
cat > "$ENV_TMP" <<ENV
HIVER_SERVER_URL=$SERVER_URL
HIVER_NODE_TOKEN_FILE=/etc/hiver/node-token
HIVER_WORK_DIR=/var/lib/hiver/work
HIVER_JOB_TYPES=$JOB_TYPES
HIVER_MAX_SLOTS=$MAX_SLOTS
ENV
if [ "$AI" = 1 ]; then
  cat >> "$ENV_TMP" <<ENV
HIVER_LLAMA_BIN=/usr/local/lib/hiver/llama/llama-server
HIVER_MODEL_HOSTS=huggingface.co,us.aws.cdn.hf.co,cas-bridge.xethub.hf.co
ENV
fi
run install -m 0640 -o root -g hiver-agent "$ENV_TMP" /etc/hiver/agent.env
run install -m 0644 "$SVC_SRC" /etc/systemd/system/hiver-agent.service
run systemctl daemon-reload
run systemctl enable hiver-agent
run systemctl restart hiver-agent   # also picks up a new binary or token on a second run
echo "Installed. Watch it register:  journalctl -u hiver-agent -f"
echo "NOTE: the docker group is root-equivalent on this machine. See docs/node-setup.md."
