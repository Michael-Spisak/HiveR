#!/usr/bin/env bash
# First-time setup of the HiveR server in a Debian 13 container. Run as root from the source folder:
#   bash deploy/server/install.sh
# Safe to run again: existing secrets and settings are kept.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
die() { echo "error: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run as root"
command -v apt-get >/dev/null || die "this needs Debian"

apt-get update
apt-get install -y postgresql rustup build-essential cmake musl-tools pkg-config ca-certificates curl

id hiver >/dev/null 2>&1 || useradd --system --home /var/lib/hiver --shell /usr/sbin/nologin hiver
install -d -m 0750 -o hiver -g hiver /var/lib/hiver /var/lib/hiver/blobs
install -d -m 0700 -o hiver -g hiver /var/backups/hiver
install -d -m 0750 -o root -g hiver /etc/hiver

systemctl enable --now postgresql
psql() { runuser -u postgres -- psql -v ON_ERROR_STOP=1 -qtA "$@"; }
[ "$(psql -c "SELECT 1 FROM pg_roles WHERE rolname='hiver'")" = 1 ] || psql -c "CREATE ROLE hiver LOGIN"
[ "$(psql -c "SELECT 1 FROM pg_database WHERE datname='hiver'")" = 1 ] || psql -c "CREATE DATABASE hiver OWNER hiver"

# The server refuses secret files that anyone but their owner can read.
secret_file() { (umask 077; printf '%s\n' "$2" >"$1"); chown hiver:hiver "$1"; chmod 0600 "$1"; }
[ -s /etc/hiver/master-key ] || secret_file /etc/hiver/master-key "$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')"

if [ ! -s /etc/hiver/server.env ]; then
  echo
  echo "The public address of HiveR: the hostname you give the Cloudflare tunnel."
  read -rp "Public address (https://...): " URL
  case "$URL" in https://*) ;; *) die "the address must start with https://" ;; esac
  URL="${URL%/}"
  echo
  echo "The client secret of the app \"hiver\" in the SSO admin area (https://auth.michael-spisak.com)."
  echo "Create the app first if it does not exist: the values are in docs/server-setup.md."
  read -rsp "SSO client secret (hidden): " SECRET; echo
  [ -n "$SECRET" ] || die "the secret is required"
  secret_file /etc/hiver/sso-secret "$SECRET"
  unset SECRET
  cat >/etc/hiver/server.env <<ENV
HIVER_PUBLIC_URL=$URL
DATABASE_URL="postgres:///hiver?host=/var/run/postgresql&user=hiver"
HIVER_MASTER_KEY_FILE=/etc/hiver/master-key
HIVER_SSO_CLIENT_SECRET_FILE=/etc/hiver/sso-secret
HIVER_BLOB_DIR=/var/lib/hiver/blobs
HIVER_NODE_BUNDLE=/var/lib/hiver/node-bundle.tar.gz
ENV
  chown root:hiver /etc/hiver/server.env
  chmod 0640 /etc/hiver/server.env
fi

install -m 0644 "$HERE/hiver-server.service" "$HERE/hiver-backup.service" "$HERE/hiver-backup.timer" /etc/systemd/system/
install -m 0755 "$HERE/hiver-node-add" /usr/local/bin/hiver-node-add
systemctl daemon-reload
systemctl enable hiver-server
systemctl enable --now hiver-backup.timer

bash "$HERE/update.sh"

cat <<'DONE'

HiveR is running on 127.0.0.1:8080.
Now:
  1. Back up /etc/hiver/master-key somewhere safe. Without it, stored files and webhook secrets are lost.
  2. Point your Cloudflare tunnel's public hostname at http://127.0.0.1:8080.
  3. Add each worker machine:  hiver-node-add <name>
DONE
