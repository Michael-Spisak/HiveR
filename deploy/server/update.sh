#!/usr/bin/env bash
# Build HiveR from this source folder and restart the server. Also builds what new nodes download.
#   bash deploy/server/update.sh
set -euo pipefail

SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
die() { echo "error: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run as root"
[ -s /etc/hiver/server.env ] || die "run deploy/server/install.sh first"

cd "$SRC"
export CARGO_TARGET_DIR=/var/cache/hiver-build
# Static agent: runs on any node, whatever its C library version.
MUSL="$(uname -m)-unknown-linux-musl"
rustup toolchain install stable --profile minimal --target "$MUSL"
rustup default stable
cargo build --release --locked -p hiver-server
cargo build --release --locked -p hiver-agent --target "$MUSL"

# The web app. Debian's own Node is too old for Angular, so a pinned official build is used.
NODE_VERSION=24.22.0
case "$(uname -m)" in
  x86_64) NODE_ARCH=x64 NODE_SHA=28ea0a438de9a13bd7891fd758eee6c7819ee8af5442dfd8d45bd65e56d4228c ;;
  aarch64) NODE_ARCH=arm64 NODE_SHA=b7e7991d5407815adfa74a2a9cd4db683552c8ce32ff4a295c22e972849c3f5d ;;
  *) die "no Node build for $(uname -m)" ;;
esac
NODE_DIR="/var/cache/hiver-node/node-v$NODE_VERSION-linux-$NODE_ARCH"
if [ ! -x "$NODE_DIR/bin/node" ]; then
  mkdir -p /var/cache/hiver-node
  TARBALL="$NODE_DIR.tar.gz"
  curl -fsSL -o "$TARBALL" "https://nodejs.org/dist/v$NODE_VERSION/${TARBALL##*/}"
  echo "$NODE_SHA  $TARBALL" | sha256sum -c -
  tar xzf "$TARBALL" -C /var/cache/hiver-node
  rm "$TARBALL"
fi
(cd web && PATH="$NODE_DIR/bin:$PATH" npm ci --no-audit --no-fund && PATH="$NODE_DIR/bin:$PATH" npm run build)

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
cp "$CARGO_TARGET_DIR/$MUSL/release/hiver-agent" deploy/linux/install-agent.sh deploy/linux/hiver-agent.service \
  deploy/linux/os-install deploy/linux/os-update deploy/linux/sudoers-hiver-agent "$STAGE/"
tar czf /var/lib/hiver/node-bundle.tar.gz.new -C "$STAGE" .
chmod 0640 /var/lib/hiver/node-bundle.tar.gz.new
chgrp hiver /var/lib/hiver/node-bundle.tar.gz.new
mv /var/lib/hiver/node-bundle.tar.gz.new /var/lib/hiver/node-bundle.tar.gz

# Migrations run at start and cannot be undone: keep a dump from just before.
DUMP="/var/backups/hiver/pre-update-$(date +%F-%H%M%S).dump"
runuser -u hiver -- pg_dump -Fc -f "$DUMP" hiver
[ -x /usr/local/bin/hiver-server ] && cp -p /usr/local/bin/hiver-server /usr/local/bin/hiver-server.prev
install -m 0755 "$CARGO_TARGET_DIR/release/hiver-server" /usr/local/bin/hiver-server
install -d -m 0755 /usr/local/share/hiver
rm -rf /usr/local/share/hiver/web.new /usr/local/share/hiver/web.old
cp -r web/dist/web/browser /usr/local/share/hiver/web.new
chmod -R a+rX /usr/local/share/hiver/web.new
[ -d /usr/local/share/hiver/web ] && mv /usr/local/share/hiver/web /usr/local/share/hiver/web.old
mv /usr/local/share/hiver/web.new /usr/local/share/hiver/web
systemctl restart hiver-server

for _ in $(seq 30); do
  curl -fsS -m 2 http://127.0.0.1:8080/healthz >/dev/null 2>&1 && { echo "HiveR is up."; exit 0; }
  sleep 1
done
journalctl -u hiver-server -n 30 --no-pager || true
die "the server did not come up. Old binary: /usr/local/bin/hiver-server.prev, database before the update: $DUMP"
