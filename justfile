# Release gate. Run before every release. No CI enforces this.
export DATABASE_URL := "postgres://hiver:hiver@127.0.0.1:55433/hiver"

# Start the throwaway test Postgres (idempotent). Data lives in tmpfs.
db-up:
    @docker start hiver-test-pg >/dev/null 2>&1 || docker run -d --name hiver-test-pg -p 127.0.0.1:55433:5432 -e POSTGRES_USER=hiver -e POSTGRES_PASSWORD=hiver -e POSTGRES_DB=hiver --tmpfs /var/lib/postgresql/data postgres:17-alpine -c shared_buffers=128MB -c max_connections=200 >/dev/null
    @until docker exec hiver-test-pg pg_isready -U hiver -q; do sleep 1; done

# Build the echo test handler image.
handler-build:
    docker build -q -t hiver-handler-echo:dev handlers/echo
    docker build -q -t hiver-ocr:dev handlers/ocr

# Lint, test and build the dashboard.
web-check:
    cd web && npm ci --no-audit --no-fund && npm run lint && npm run test:ci && npm run build && npm audit --omit=dev

check: db-up handler-build web-check
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked
    cargo audit
    cargo deny check

# Run the server locally with the dashboard login off. Open http://127.0.0.1:8099/
# The API routes need real SSO tokens and will refuse every call, which is fine for a look.
dev: db-up
    cd web && npm ci --no-audit --no-fund && npm run build
    HIVER_WEB_DIR=web/dist/web/browser HIVER_PUBLIC_URL=http://127.0.0.1:8099 HIVER_MASTER_KEY=$(printf '11%.0s' $(seq 32)) \
    HIVER_BLOB_DIR=/tmp/hiver-dev-blobs HIVER_UI_AUTH=none HIVER_BIND=127.0.0.1:8099 \
    cargo run -p hiver-server
