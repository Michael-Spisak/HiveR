#!/usr/bin/env bash
# Guided setup of a HiveR worker node (Debian 12+, Ubuntu 22.04+, also inside WSL2).
#
#   curl -fsSLo hiver-install.sh __SERVER_URL__/install.sh && sudo bash hiver-install.sh
#
# Safe to run again: it keeps the token if you press Enter and repairs a half-done install.
set -euo pipefail

DEFAULT_URL="__SERVER_URL__"
die() { echo "error: $*" >&2; exit 1; }
say() { printf '\n%s\n' "$*"; }
ask() { local a; read -rp "$1 [$2]: " a || die "no input"; echo "${a:-$2}"; }
yes_no() { case "$(ask "$1 (y/n)" "$2")" in [yY]*) return 0 ;; *) return 1 ;; esac; }

[ -n "${BASH_SOURCE[0]:-}" ] || die "download the script first, then run it (see the first lines)"
[ "$(id -u)" = 0 ] || die "run with sudo"
command -v apt-get >/dev/null || die "this needs Debian or Ubuntu"
command -v systemctl >/dev/null || die "this needs systemd"
case "$(uname -m)" in x86_64|aarch64) ;; *) die "unsupported processor: $(uname -m)" ;; esac
command -v curl >/dev/null || { apt-get update && apt-get install -y curl ca-certificates; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
chmod 700 "$WORK"

say "Question 1 of 2: the address of your HiveR server."
URL="$(ask "Server address" "$DEFAULT_URL")"
URL="${URL%/}"
case "$URL" in https://*|http://127.0.0.1:*) ;; *) die "the address must start with https://" ;; esac
curl -fsS -m 20 "$URL/healthz" >/dev/null || die "no HiveR server answers at $URL (check the address and this machine's internet)"

say "Question 2 of 2: the token of this machine."
echo "Get it on the HiveR server (the Proxmox container) with:  hiver-node-add <name for this machine>"
echo "It starts with hvr_node_ and is shown once. What you type here stays hidden."
OLD=/etc/hiver/node-token
[ -f "$OLD" ] && echo "This machine already has a token. Press Enter to keep it."
while :; do
  read -rsp "Node token: " TOKEN || die "no input"
  echo
  [ -n "$TOKEN" ] || { [ -f "$OLD" ] && TOKEN="$(cat "$OLD")"; }
  # Files, not command-line arguments: those are visible to every user in `ps`.
  (umask 077; printf '%s\n' "$TOKEN" >"$WORK/token"; printf 'authorization: Bearer %s\n' "$TOKEN" >"$WORK/auth")
  if NAME="$(curl -fsS -m 20 -H @"$WORK/auth" "$URL/v1/agent/me" | sed -n 's/.*"name":"\([^"]*\)".*/\1/p')" && [ -n "$NAME" ]; then
    break
  fi
  echo "The server does not accept this token. Check that you copied all of it."
done
unset TOKEN
echo "OK, this machine is \"$NAME\"."

say "What should it do?"
JOB_TYPES="$(ask "Job types (ocr needs 2 GB of free memory)" "echo,ocr")"
AI_FLAG=()
yes_no "Also run AI models (embeddings)? Needs about 1.5 GB more memory" y && AI_FLAG=(--with-ai)

say "Installing Docker (every job runs in a container)..."
command -v docker >/dev/null || { apt-get update && apt-get install -y docker.io; }
command -v visudo >/dev/null || { apt-get update && apt-get install -y sudo; }
systemctl enable --now docker

say "Downloading the HiveR agent..."
curl -fsS -m 600 -H @"$WORK/auth" -o "$WORK/bundle.tgz" "$URL/v1/agent/bundle" \
  || die "the server has no node bundle yet: run deploy/server/update.sh on the server"
mkdir "$WORK/bundle"
tar xzf "$WORK/bundle.tgz" -C "$WORK/bundle" --no-same-owner

bash "$WORK/bundle/install-agent.sh" --server-url "$URL" --binary "$WORK/bundle/hiver-agent" \
  --job-types "$JOB_TYPES" --node-token-file "$WORK/token" "${AI_FLAG[@]}"

# A laptop that sleeps is a node that is gone. WSL has no power settings of its own.
if ! grep -qi microsoft /proc/version 2>/dev/null; then
  if yes_no "Keep this machine awake, also with the lid closed (it should stay on mains power)?" y; then
    install -d /etc/systemd/logind.conf.d
    printf '[Login]\nHandleLidSwitch=ignore\nHandleLidSwitchExternalPower=ignore\nHandleLidSwitchDocked=ignore\n' \
      >/etc/systemd/logind.conf.d/hiver.conf
    systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target
    echo "The lid setting applies after the next restart."
  fi
fi

say "Waiting for the node to report to the server..."
for _ in $(seq 30); do
  SEEN="$(curl -fsS -m 10 -H @"$WORK/auth" "$URL/v1/agent/me" | sed -n 's/.*"seen_secs_ago":\([0-9]*\).*/\1/p' || true)"
  if [ -n "$SEEN" ] && [ "$SEEN" -lt 60 ]; then
    echo "Done. \"$NAME\" is online. It starts by itself when the machine starts."
    exit 0
  fi
  sleep 2
done
die "the agent did not report. Look at:  journalctl -u hiver-agent -n 50"
