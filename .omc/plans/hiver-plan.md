# HiveR: distributed job-worker system — plan

Status: **PENDING APPROVAL**. No code has been written.
Date: 2026-12-12

---

## 1. Requirements summary

Apps (Dossier, TimeKeepr, 2ndBrain) send typed, long-running jobs over HTTPS. Agents on other machines pull jobs, run them in Docker sandboxes, and return results. The same agents host small GGUF models through llama.cpp. Admins manage everything from a dashboard.

Settled decisions (from the interview):

| Topic | Decision |
|---|---|
| Sandbox | Docker on every node. Windows 11 nodes use WSL2. |
| Files | Server-hosted blob store. Short-lived signed URLs. All traffic through the one tunnel hostname. |
| Node auth | Per-node Cloudflare Access service token **and** per-node revocable token. |
| Database | PostgreSQL on node 1, tuned small. Data and blobs on an added SSD. |
| Dashboard | Axum + Askama templates + htmx. Live updates over SSE. No JS build. |
| Webhooks | One URL per app, set by admin. Optional. 2ndBrain polls until it has a subdomain. |
| AI chat/embed | Synchronous proxy route. Agent keeps one outbound WebSocket. |
| Agent signing | Ed25519 offline key. Public key built into the agent. |
| Scale | Under 10k jobs/day. Keep 30 days. DLQ 90 days. At most 5 nodes. |
| CI | GitHub repo, no CI. Checks run locally with `just check` before each release. |

### Deviations and clarifications (read these)

1. **No CI means security checks are not enforced.** `cargo audit` and `cargo deny` become a local gate (`just check`). A free GitHub Actions workflow can be added later with no redesign.
2. **No automatic AI fallback to the queue.** When no node holds the model, the sync route returns `503` with `Retry-After`. The app may submit an async `ai.chat` job itself. This avoids hidden behavior changes. (Earlier I said "fall back to queue"; this is stricter.)
3. **`RETRYING` is a claimable state.** A `RETRYING` job is claimed when `run_at <= now()`. It is not a separate queue.
4. **Windows updates use the Windows Update Agent API**, not PSWindowsUpdate. No PowerShell module to install, and no script strings to build.
5. **Rootless Docker on Linux nodes.** Access to the Docker socket is root-equivalent. Rootless Docker for a dedicated `hiver-agent` user limits that.
6. **Three Cloudflare Access applications**, split by path, each with its own AUD tag. The server checks that the AUD matches the route group.
7. **Limits live in the database; schemas live in code.** Job type parameter and result schemas ship in `core`. Admin tunes limits (timeouts, memory, concurrency) at runtime.

---

## 2. Architecture

### 2.1 Topology

```
 Apps (Dossier, TimeKeepr, 2ndBrain) ──HTTPS──┐
 Admin browser / CLI ─────────────────────────┤
 Agents (node 2..5, any network) ──HTTPS/WSS──┤
                                              ▼
                          Cloudflare edge: hiver.michael-spisak.com
                          (Access: 3 apps, JWT on every request)
                                              │  outbound tunnel
                                              ▼
 NODE 1 (office PC, no inbound ports; UFW deny incoming)
 ┌──────────────────────────────────────────────────────────────┐
 │ cloudflared ──► hiver-server (127.0.0.1:8080)                │
 │                    │ sqlx                                    │
 │                    ▼                                         │
 │                PostgreSQL (Docker, internal network only)    │
 │ hiver-agent ──► Docker (rootless) ──► handler containers      │
 │             └─► llama-server (127.0.0.1:random, api-key)      │
 │ Blob store: /srv/hiver/blobs  (added SSD)                     │
 └──────────────────────────────────────────────────────────────┘
```

Node 1 runs the server, an agent, Postgres and cloudflared. Every other node runs only an agent.

The node-1 agent uses the public tunnel URL like any other agent. This keeps one code path. (Open question Q7.)

### 2.2 Pull model rules

- Agents only make outbound requests. The server never connects to an agent.
- Job pickup: `POST /v1/agent/claim` with long-poll (up to 25 s). Pickup is near-instant but still pull.
- Sync AI: the agent holds one outbound WebSocket (`/v1/agent/ws`). The server sends an AI request down that socket. The agent proxies it to local `llama-server` and streams tokens back. The agent still connects only outward.

### 2.3 Crate layout

```
HiveR/
  Cargo.toml              workspace, edition 2024
  rust-toolchain.toml     pinned stable
  deny.toml               cargo-deny policy
  justfile                `just check` = fmt, clippy -D warnings, test, audit, deny
  migrations/             sqlx migrations (0001_core.sql, ...)
  crates/
    core/                 NO I/O. Shared types, pure logic.
      src/job/state.rs      state machine: transition(state, event) -> Result<Transition>
      src/job/types.rs      job-type registry: param/result schemas, defaults
      src/api/              request/response DTOs (deny_unknown_fields)
      src/backoff.rs        exponential backoff + jitter
      src/schedule.rs       window evaluation (tz, DST, midnight split)
      src/fit.rs            model fit estimate (Fits / Partial / No)
      src/sign.rs           HMAC webhook sign/verify, Ed25519 verify
      src/ids.rs, error.rs
    server/
      src/main.rs, config.rs
      src/auth/             access_jwt, api_key, node_token, extractors (AppAuth, NodeAuth, AdminAuth)
      src/routes/           app.rs, agent.rs, admin.rs, ui.rs  (separate routers per role)
      src/queue/            claim.rs, reaper.rs, retry.rs, counters.rs
      src/webhook.rs        outbox worker + SSRF-safe client
      src/ai_proxy.rs       WebSocket hub, request routing to nodes
      src/blobs.rs          upload/download, signed URLs, purge
      src/retention.rs      nightly purge
      src/audit.rs
      templates/            Askama + htmx fragments
    agent/
      src/main.rs, config.rs, client.rs
      src/claim_loop.rs, lease.rs, drain.rs
      src/sandbox/docker.rs  bollard; fixed flags
      src/handlers/          one module per job type (in-process ones: ai.*)
      src/ai/                llama.rs (child process), models.rs (download+verify), ws.rs
      src/os/                mod.rs (trait OsOps), linux.rs, windows.rs
      src/update.rs          signed self-update
      src/service/           systemd.rs, windows.rs
    cli/                    `hiverctl`: admin tool over /v1/admin
  docs/                     api.md, threat-model.md, runbook.md
  deploy/                   compose.yml, cloudflared config, systemd units, sudoers, windows install.ps1
  handlers/                 non-Rust handler images (Dockerfile each); separate processes
```

`core` has no network, DB or filesystem code, so state machine, backoff, schedule and fit logic are unit-testable and shared by server, agent and CLI.

### 2.4 Crates beyond Tokio/Axum/SQLx (each with a reason)

| Crate | Reason |
|---|---|
| `serde`, `serde_json` | Serialization. `deny_unknown_fields` for API3. |
| `jsonschema` | Validate job params and results against per-type schemas (API3, API10). |
| `tower-http` | Body limit, CORS, security headers, tracing, timeouts. |
| `tower_governor` | Per-app rate limit. In-memory is enough: one server. |
| `jsonwebtoken` | Verify Cloudflare Access JWT (RS256 via JWKS). |
| `sha2`, `hmac`, `subtle` | API-key hashing, webhook HMAC, constant-time compare. |
| `chacha20poly1305` | Encrypt webhook secrets at rest (HMAC needs the raw secret). |
| `ed25519-dalek` | Verify signed agent binaries. |
| `reqwest` (rustls) | Webhooks, agent HTTP client, model download. No OpenSSL. |
| `tokio-tungstenite` (agent), Axum `ws` (server) | Agent WebSocket. |
| `bollard` | Docker API client. Avoids building `docker` CLI strings. |
| `sysinfo` | CPU, RAM, disk on Linux and Windows. |
| `nvml-wrapper` (optional) | VRAM. Falls back to `nvidia-smi` parse if absent. |
| `jiff` | Time zones and DST for schedules. (Replaces `chrono-tz`: `chrono` is flagged unmaintained, RUSTSEC-2026-0543. The server uses `time`.) |
| `askama` | Compile-time checked HTML templates. |
| `clap` | CLI and agent flags. |
| `tracing`, `tracing-subscriber` | Logs. |
| `thiserror`, `anyhow` | Errors. |
| `uuid` (v4) | Random IDs (API1). Not v7: time-ordered IDs are partly guessable. |
| `rand` | Jitter, key generation. |
| `windows-service`, `windows` | Windows service + WUA COM API. Windows target only. |
| `proptest` | State machine property tests. |

---

## 3. Job lifecycle

### 3.1 States and transitions

States: `PENDING`, `RUNNING`, `RETRYING`, `DONE`, `DEAD`, `CANCELED`.

| From | Event | To | Effects |
|---|---|---|---|
| PENDING | Claim | RUNNING | `attempt += 1`, set lease, `started_at` |
| RETRYING | Claim (`run_at <= now`) | RUNNING | same |
| RUNNING | Complete (valid lease) | DONE | clear lease, outbox webhook, counters |
| RUNNING | Fail, retryable, `attempt < max` | RETRYING | `run_at = now + backoff`, store error |
| RUNNING | Fail, non-retryable or `attempt >= max` | DEAD | write `dead_letters`, webhook, counters |
| RUNNING | LeaseExpired, `attempt < max` | PENDING | `run_at = now`, clear lease |
| RUNNING | LeaseExpired, `attempt >= max` | DEAD | as above |
| RUNNING | DrainRequeue | PENDING | `attempt -= 1` (drain is not the job's fault) |
| PENDING / RETRYING | Cancel | CANCELED | webhook |
| RUNNING | Cancel | RUNNING + `cancel_requested` | agent sees it in heartbeat, kills job, then `fail(kind=canceled)` → CANCELED |
| DEAD | Replay (admin) | PENDING | `attempt = 0`, audit entry |

`DONE` and `CANCELED` are terminal. `DEAD` is terminal until an admin replays it.

The state machine is one pure function in `core`. The SQL in `server` applies the result inside one transaction. Illegal transitions return an error and never reach SQL.

### 3.2 Lease and heartbeat

- Lease TTL: 60 s. Agent heartbeat every 15 s.
- One **node-level** heartbeat extends all leases the agent lists (`active_jobs[{id, lease_token}]`). Fewer calls than per-job heartbeats.
- The server never extends a lease past `started_at + timeout_secs`. This is a hard deadline enforced server-side, in addition to the agent killing the container.
- Reaper (every 5 s):
  `UPDATE jobs ... WHERE state='RUNNING' AND lease_expires_at < now() FOR UPDATE SKIP LOCKED`. Applies the LeaseExpired row above.
- **Late results rejected.** `complete` and `fail` run:
  `... WHERE id=$1 AND state='RUNNING' AND lease_token=$2 AND lease_expires_at > now()`.
  Zero rows → `409 lease_lost`. The agent discards its output.
- `lease_token` is a fresh random UUID per claim. An old agent cannot reuse it.

### 3.3 Retry and backoff

- `delay = rand(0.5, 1.0) × min(cap, base × 2^(attempt-1))` ("equal jitter").
- Defaults: `base 10 s`, `cap 1 h`, `max_attempts 5`. Per job type, capped by the app's `max_attempts_cap`.
- Stored in `run_at`. No timers in memory. A server restart loses nothing.

### 3.4 Dead-letter queue

`DEAD` jobs get a `dead_letters` row: last error, full error history, timestamps. Admin can inspect, replay (resets the same job to `PENDING`, keeps its ID), or discard. Replay writes an audit entry.

### 3.5 Idempotency

- Required header `Idempotency-Key` (1–128 chars) on `POST /v1/jobs`.
- `UNIQUE (app_id, idempotency_key)`. Server stores `request_hash` (SHA-256 of the canonical body).
- Same key, same body → `200` with the existing job. Same key, different body → `409 idempotency_conflict`.
- Handlers must be idempotent. The registry marks each type's idempotency contract in `docs/api.md`.

### 3.6 Concurrency, time and capacity limits

- Per job type: `max_concurrency` (global), `timeout_secs`, `mem_mb`, `cpu_millis`, `slots` (weight against node capacity).
- **Claim race.** `SKIP LOCKED` alone cannot enforce a global concurrency cap. The claim transaction first locks the `job_types` row (`SELECT ... FOR UPDATE`) for each requested type, counts `RUNNING`, then selects candidates with `SKIP LOCKED`. This serializes claims per type only. At this scale it costs nothing.
- Fairness across apps is out of scope for v1. Order is `priority DESC, run_at ASC`.

### 3.7 The claim query (shape)

Run in one transaction, once per requested job type:

```sql
-- 1. serialize this type
SELECT max_concurrency, slots FROM job_types WHERE name = $type FOR UPDATE;

-- 2. pick candidates (limit = min(free slots / slots, max_concurrency - running))
WITH picked AS (
  SELECT id FROM jobs
  WHERE job_type = $type
    AND state IN ('PENDING','RETRYING')
    AND run_at <= now()
    AND NOT cancel_requested
  ORDER BY priority DESC, run_at
  FOR UPDATE SKIP LOCKED
  LIMIT $n
)
UPDATE jobs j SET
  state = 'RUNNING', attempt = attempt + 1,
  node_id = $node, lease_token = gen_random_uuid(),
  lease_expires_at = now() + interval '60 seconds',
  started_at = now(), updated_at = now()
FROM picked WHERE j.id = picked.id
RETURNING j.*;
```

Before running it, the server checks the node gates (section 3.8). It also inserts a `job_attempts` row per claimed job.

### 3.8 Claim gates (server decides, in order)

1. Node exists, not revoked, `enabled`.
2. Node mode and schedule allow work (`paused` → no; `forced` → yes; `auto` → inside a window).
3. Node not draining.
4. Job type is in `node_job_types` and enabled.
5. `requires_model` types: node reports that model loaded.
6. Node has `free_slots` and `free_mem_mb` for the type's `slots` and `mem_mb`.

---

## 4. PostgreSQL schema

Conventions: `text` + `CHECK` instead of Postgres enums (easier to migrate). `timestamptz` everywhere. All IDs `uuid` from `gen_random_uuid()`. Parameterized SQL only. Static SQL strings with bind parameters (sqlx 0.9 rejects dynamic SQL); integration tests check them against real Postgres.

```sql
-- ============ identities ============
CREATE TABLE apps (
  id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  name             text NOT NULL UNIQUE CHECK (name ~ '^[a-z0-9-]{2,32}$'),
  access_client_id text NOT NULL UNIQUE,          -- Cloudflare service token client id
  webhook_url      text,                          -- https only; validated by SSRF rules
  webhook_secret_enc bytea,                       -- XChaCha20-Poly1305, master key outside DB
  allowed_job_types text[] NOT NULL DEFAULT '{}',
  max_queued       int NOT NULL DEFAULT 1000,
  max_jobs_per_day int NOT NULL DEFAULT 10000,
  max_attempts_cap int NOT NULL DEFAULT 5 CHECK (max_attempts_cap BETWEEN 1 AND 10),
  rate_per_sec     int NOT NULL DEFAULT 10,
  enabled          boolean NOT NULL DEFAULT true,
  created_at       timestamptz NOT NULL DEFAULT now(),
  updated_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE app_keys (                            -- rotation: two live keys may overlap
  id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  app_id     uuid NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
  prefix     text NOT NULL UNIQUE,                 -- lookup; format hvr_app_<prefix>_<secret>
  key_hash   bytea NOT NULL,                       -- SHA-256 of a 256-bit random secret
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz,
  revoked_at timestamptz
);

CREATE TABLE admin_users (                          -- allow-list; identity comes from Access JWT email
  email      text PRIMARY KEY,
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE nodes (
  id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  name             text NOT NULL UNIQUE CHECK (name ~ '^[a-z0-9-]{2,32}$'),
  access_client_id text NOT NULL UNIQUE,
  token_prefix     text NOT NULL UNIQUE,           -- hvr_node_<prefix>_<secret>
  token_hash       bytea NOT NULL,
  -- reported at register
  os               text CHECK (os IN ('linux','windows')),
  arch             text,
  agent_version    text,
  cpu_cores        int,
  ram_total_mb     int,
  vram_total_mb    int,
  gpu_name         text,
  disk_total_mb    bigint,
  max_slots        int NOT NULL DEFAULT 2,
  -- live, updated by heartbeat
  cpu_pct          real,
  ram_free_mb      int,
  vram_free_mb     int,
  disk_free_mb     bigint,
  active_jobs      int NOT NULL DEFAULT 0,
  off_hours        boolean NOT NULL DEFAULT false,
  draining         boolean NOT NULL DEFAULT false,
  reboot_required  boolean NOT NULL DEFAULT false,
  upgradable_count int,
  last_seen_at     timestamptz,
  -- control
  mode             text NOT NULL DEFAULT 'auto' CHECK (mode IN ('auto','paused','forced')),
  mode_until       timestamptz,
  tz               text NOT NULL DEFAULT 'UTC',
  enabled          boolean NOT NULL DEFAULT true,
  revoked_at       timestamptz,
  created_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE node_job_types (
  node_id  uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  job_type text NOT NULL,
  PRIMARY KEY (node_id, job_type)
);

CREATE TABLE node_metrics (                        -- 1 row/min/node, purged after 24 h
  node_id uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  ts      timestamptz NOT NULL,
  cpu_pct real, ram_free_mb int, vram_free_mb int, disk_free_mb bigint, active_jobs int,
  PRIMARY KEY (node_id, ts)
);

CREATE TABLE schedule_windows (                    -- local time in nodes.tz
  id        uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  node_id   uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  weekday   smallint NOT NULL CHECK (weekday BETWEEN 0 AND 6),   -- 0 = Monday
  start_min smallint NOT NULL CHECK (start_min BETWEEN 0 AND 1439),
  end_min   smallint NOT NULL CHECK (end_min BETWEEN 1 AND 1440),
  CHECK (end_min > start_min)                      -- windows past midnight are stored as two rows
);

-- ============ jobs ============
CREATE TABLE job_types (                           -- limits only; schemas live in core
  name              text PRIMARY KEY,
  schema_version    int NOT NULL,
  image             text,                          -- digest-pinned; NULL = in-process (ai.*)
  timeout_secs      int NOT NULL CHECK (timeout_secs BETWEEN 1 AND 86400),
  mem_mb            int NOT NULL,
  cpu_millis        int NOT NULL,
  slots             int NOT NULL DEFAULT 1,
  max_concurrency   int,                           -- NULL = unlimited
  max_attempts      int NOT NULL DEFAULT 5 CHECK (max_attempts BETWEEN 1 AND 10),
  backoff_base_secs int NOT NULL DEFAULT 10,
  backoff_cap_secs  int NOT NULL DEFAULT 3600,
  network           boolean NOT NULL DEFAULT false,
  requires_model    boolean NOT NULL DEFAULT false,
  enabled           boolean NOT NULL DEFAULT true
);

CREATE TABLE jobs (
  id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  app_id           uuid NOT NULL REFERENCES apps(id),
  job_type         text NOT NULL REFERENCES job_types(name),
  params           jsonb NOT NULL,
  idempotency_key  text NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 128),
  request_hash     bytea NOT NULL,
  state            text NOT NULL DEFAULT 'PENDING'
                   CHECK (state IN ('PENDING','RUNNING','RETRYING','DONE','DEAD','CANCELED')),
  priority         smallint NOT NULL DEFAULT 5 CHECK (priority BETWEEN 0 AND 9),
  attempt          int NOT NULL DEFAULT 0,
  max_attempts     int NOT NULL,
  run_at           timestamptz NOT NULL DEFAULT now(),
  node_id          uuid REFERENCES nodes(id),
  lease_token      uuid,
  lease_expires_at timestamptz,
  started_at       timestamptz,
  finished_at      timestamptz,
  cancel_requested boolean NOT NULL DEFAULT false,
  result           jsonb,                           -- validated, size-capped (1 MiB)
  error_code       text,
  error_message    text,                            -- truncated to 4 KiB
  parent_job_id    uuid REFERENCES jobs(id),        -- reserved for chunked jobs
  chunk_index      int,
  created_at       timestamptz NOT NULL DEFAULT now(),
  updated_at       timestamptz NOT NULL DEFAULT now(),
  UNIQUE (app_id, idempotency_key),
  CHECK (state <> 'RUNNING' OR (lease_token IS NOT NULL AND lease_expires_at IS NOT NULL AND node_id IS NOT NULL))
);
CREATE INDEX jobs_claim_idx ON jobs (job_type, priority DESC, run_at)
  WHERE state IN ('PENDING','RETRYING');
CREATE INDEX jobs_lease_idx ON jobs (lease_expires_at) WHERE state = 'RUNNING';
CREATE INDEX jobs_app_idx   ON jobs (app_id, created_at DESC);
CREATE INDEX jobs_state_idx ON jobs (state, updated_at DESC);

CREATE TABLE job_attempts (
  id         bigserial PRIMARY KEY,
  job_id     uuid NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  attempt_no int NOT NULL,
  node_id    uuid NOT NULL REFERENCES nodes(id),
  lease_token uuid NOT NULL,
  started_at timestamptz NOT NULL DEFAULT now(),
  ended_at   timestamptz,
  outcome    text CHECK (outcome IN ('done','failed','timeout','oom','lease_expired','drained','canceled')),
  exit_code  int,
  error      text,
  UNIQUE (job_id, attempt_no)
);

CREATE TABLE dead_letters (
  job_id        uuid PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
  died_at       timestamptz NOT NULL DEFAULT now(),
  last_error    text NOT NULL,
  error_history jsonb NOT NULL DEFAULT '[]',
  replayed_at   timestamptz,
  replayed_by   text,
  discarded_at  timestamptz
);

CREATE TABLE job_counters (                        -- survive the 30-day purge
  day      date NOT NULL,
  app_id   uuid NOT NULL REFERENCES apps(id),
  job_type text NOT NULL,
  created  bigint NOT NULL DEFAULT 0,
  done     bigint NOT NULL DEFAULT 0,
  failed   bigint NOT NULL DEFAULT 0,              -- attempt failures
  dead     bigint NOT NULL DEFAULT 0,
  PRIMARY KEY (day, app_id, job_type)
);

CREATE TABLE blobs (
  id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  app_id     uuid NOT NULL REFERENCES apps(id),
  job_id     uuid REFERENCES jobs(id) ON DELETE SET NULL,
  kind       text NOT NULL CHECK (kind IN ('input','output')),
  sha256     bytea NOT NULL,
  size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
  rel_path   text NOT NULL,                        -- relative to blob root; never user-controlled
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL
);

CREATE TABLE webhook_outbox (                      -- written in the same tx as the state change
  id              bigserial PRIMARY KEY,
  job_id          uuid NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  app_id          uuid NOT NULL REFERENCES apps(id),
  event           text NOT NULL CHECK (event IN ('job.done','job.dead','job.canceled')),
  state           text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','sent','failed')),
  attempts        int NOT NULL DEFAULT 0,
  next_attempt_at timestamptz NOT NULL DEFAULT now(),
  last_status     int,
  last_error      text,
  created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX webhook_due_idx ON webhook_outbox (next_attempt_at) WHERE state = 'pending';

-- ============ AI ============
CREATE TABLE models (                              -- catalog
  id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  name              text NOT NULL UNIQUE,          -- what apps put in "model"
  kind              text NOT NULL CHECK (kind IN ('chat','embed')),
  file_url          text NOT NULL,                 -- https only
  source_host       text NOT NULL,                 -- must match file_url host
  sha256            bytea NOT NULL,
  size_bytes        bigint NOT NULL,
  n_layers          int NOT NULL,
  kv_bytes_per_token bigint NOT NULL,              -- KV cache growth per context token
  default_ctx       int NOT NULL DEFAULT 4096,
  compute_buffer_mb int NOT NULL DEFAULT 512,
  license           text NOT NULL,
  enabled           boolean NOT NULL DEFAULT true
);

CREATE TABLE model_placements (
  id            uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  model_id      uuid NOT NULL REFERENCES models(id),
  node_id       uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  ctx_size      int NOT NULL,
  gpu_layers    int NOT NULL DEFAULT 0,
  desired_state text NOT NULL DEFAULT 'loaded' CHECK (desired_state IN ('loaded','unloaded')),
  actual_state  text NOT NULL DEFAULT 'pending'
                CHECK (actual_state IN ('pending','downloading','ready','loading','loaded','unloading','error')),
  fit_verdict   text CHECK (fit_verdict IN ('fits','partial','no')),
  error         text,
  updated_at    timestamptz NOT NULL DEFAULT now(),
  UNIQUE (model_id, node_id)
);

-- ============ control plane (pull model) ============
CREATE TABLE node_commands (                       -- admin → agent, delivered in heartbeat response
  id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  node_id    uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  kind       text NOT NULL CHECK (kind IN
             ('drain','resume','load_model','unload_model','os_check','os_install','reboot','agent_update')),
  payload    jsonb NOT NULL DEFAULT '{}',
  state      text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued','sent','acked','failed','expired')),
  result     jsonb,
  created_by text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL
);

CREATE TABLE os_update_runs (
  id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  node_id      uuid NOT NULL REFERENCES nodes(id),
  state        text NOT NULL CHECK (state IN
               ('CHECKING','AWAITING_APPROVAL','APPROVED','DRAINING','INSTALLING',
                'REBOOT_REQUIRED','REBOOTING','DONE','FAILED')),
  packages     jsonb NOT NULL DEFAULT '[]',
  reboot_required boolean NOT NULL DEFAULT false,
  approved_by  text,
  approved_at  timestamptz,
  log_tail     text,                               -- last 8 KiB only
  created_at   timestamptz NOT NULL DEFAULT now(),
  finished_at  timestamptz
);
-- one machine at a time, fleet-wide:
CREATE UNIQUE INDEX one_active_update ON os_update_runs ((true))
  WHERE state IN ('APPROVED','DRAINING','INSTALLING','REBOOTING');

CREATE TABLE agent_releases (
  version    text NOT NULL,
  os         text NOT NULL,
  arch       text NOT NULL,
  sha256     bytea NOT NULL,
  signature  bytea NOT NULL,                       -- Ed25519 over sha256||version||os||arch
  rel_path   text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (version, os, arch)
);

-- ============ audit ============
CREATE TABLE audit_log (
  id          bigserial PRIMARY KEY,
  ts          timestamptz NOT NULL DEFAULT now(),
  actor_type  text NOT NULL CHECK (actor_type IN ('admin','app','node','system')),
  actor_id    text NOT NULL,
  action      text NOT NULL,
  target_type text,
  target_id   text,
  details     jsonb NOT NULL DEFAULT '{}',
  ip          inet,
  request_id  uuid
);
-- append-only: the server's DB role gets INSERT and SELECT only.
REVOKE UPDATE, DELETE, TRUNCATE ON audit_log FROM hiver_server;
```

Notes:
- Audit rows are never purged by the 30-day job. Keep 1 year (separate admin-only prune).
- Retention job (nightly): delete `DONE`/`CANCELED` jobs older than 30 days, `DEAD` older than 90 days, expired blobs (file + row), `node_metrics` older than 24 h, sent outbox rows older than 7 days.
- Postgres tuning for node 1: `shared_buffers=256MB`, `max_connections=30`, `work_mem=4MB`, SQLx pool = 10. Expected total about 0.5 GB RAM.

---

## 5. API contract

### 5.1 Conventions

- Base path `/v1`. JSON. UTF-8. Timestamps RFC 3339 UTC.
- Every request carries the Cloudflare header `Cf-Access-Jwt-Assertion`. The server verifies signature (JWKS, cached), `iss`, `exp`, and **`aud` matches the route group**.
- Errors use RFC 9457 `application/problem+json`:
  `{"type":"…","title":"…","status":409,"code":"lease_lost","detail":"…","request_id":"…"}`.
- Unknown JSON fields → `422`. Every request body has a hard size limit (1 MiB JSON, blob routes set their own).
- Another app's object returns `404`, never `403`. No enumeration.
- Server binds `127.0.0.1` only. No CORS for app/agent routes. CORS is off by default for the whole API (strict allow-list empty).
- Security headers on all responses: `Strict-Transport-Security`, `X-Content-Type-Options: nosniff`, `Content-Security-Policy` (UI: `default-src 'self'`), `Referrer-Policy: no-referrer`, `Cache-Control: no-store` on API.

### 5.2 Access applications and roles (API2, API5)

| Access app | Path | Cloudflare policy | Second credential | Role |
|---|---|---|---|---|
| `hiver-api` | `/v1/jobs*`, `/v1/blobs*`, `/v1/job-types`, `/v1/ai/*` | Service token (one per app) | `Authorization: Bearer hvr_app_…` | `app` |
| `hiver-agent` | `/v1/agent/*` | Service token (one per node) | `Authorization: Bearer hvr_node_…` | `worker` |
| `hiver-admin` | `/ui/*`, `/v1/admin/*` | Login policy (your email) | email must be in `admin_users` | `admin` |

The service token `common_name` (client id) and the bearer key must resolve to the **same** app or node. Mismatch → `401`. Rust types `AppAuth`, `NodeAuth`, `AdminAuth` are separate Axum extractors. Each router group is mounted with exactly one. A handler cannot compile against the wrong role.

Keys are 256-bit random secrets, shown once, stored as SHA-256 hash, compared in constant time. Revoke = set `revoked_at`. Rotate = add new key, then revoke old.

### 5.3 App routes (role `app`)

**`POST /v1/jobs`**
Headers: `Idempotency-Key` (required).
```json
{ "job_type": "pdf.extract_text",
  "params": { "blob_id": "uuid", "pages": "1-20" },
  "priority": 5 }
```
`201`:
```json
{ "id": "uuid", "job_type": "pdf.extract_text", "state": "PENDING", "created_at": "…" }
```
Replay with same key and body → `200` same body. Different body → `409 idempotency_conflict`. Errors: `422 invalid_params` (schema failure, lists paths), `403 job_type_not_allowed`, `429 queue_full` / `daily_cap_reached` / rate limit (with `Retry-After`).

**`GET /v1/jobs/{id}`**
```json
{ "id":"uuid","job_type":"…","state":"DONE","attempt":1,"max_attempts":5,
  "created_at":"…","started_at":"…","finished_at":"…",
  "result": { … }, "output_blobs":[{"id":"uuid","size":123,"sha256":"hex"}],
  "error": null }
```
On `DEAD`/`RETRYING`: `"error":{"code":"timeout","message":"…"}`. Node IDs, lease tokens and internal fields are never returned (API3).

**`GET /v1/jobs?state=&job_type=&cursor=&limit=`** — own jobs only. Keyset pagination, `limit ≤ 100`.

**`POST /v1/jobs/{id}/cancel`** → `202 {"state":"…"}`. Idempotent.

**`POST /v1/blobs`** — raw body upload. Required `Content-Length`, `Content-Type`. Cap 256 MiB (configurable). Streams to disk, hashes while writing.
`201 {"id":"uuid","size":123,"sha256":"hex"}`. Unused input blobs expire in 24 h.

**`GET /v1/blobs/{id}`** — output blob download. Owner check. Streams.

**`GET /v1/job-types`** — types the app may use, with param JSON Schema and limits.

**`POST /v1/ai/chat/completions`**, **`POST /v1/ai/embeddings`** — OpenAI-compatible bodies. `model` = catalog name. `stream: true` returns SSE. Server picks a node whose socket is up and holds the model, honoring the schedule gate.
Errors: `503 no_node_for_model` (+`Retry-After`), `504 node_timeout`, `429` per-app concurrent AI cap (default 4).
Request bodies are validated (size cap 256 KiB, `max_tokens` cap, `n` = 1). Unknown fields rejected.

### 5.4 Webhook (server → app)

`POST <app.webhook_url>`. Headers:
`X-HiveR-Event`, `X-HiveR-Delivery` (uuid), `X-HiveR-Signature: t=<unix>,v1=<hex>` where `v1 = HMAC-SHA256(secret, t + "." + body)`.
```json
{ "event":"job.done", "job_id":"uuid", "job_type":"…", "state":"DONE", "finished_at":"…" }
```
No result payload. The app fetches it with `GET /v1/jobs/{id}`. Receivers must reject `|now − t| > 5 min`. Retries: 8 attempts, exponential backoff up to 1 h. 2xx = success. Delivery uses the SSRF-safe client (section 7).

### 5.5 Agent routes (role `worker`)

**`POST /v1/agent/register`**
```json
{ "agent_version":"0.1.0","os":"linux","arch":"x86_64",
  "hardware":{"cpu_cores":4,"ram_total_mb":16000,"vram_total_mb":2048,"gpu_name":"GT 1030","disk_total_mb":240000},
  "job_types":["pdf.extract_text","ocr.image"],
  "docker":{"version":"27.1","rootless":true} }
```
→ `{"node_id":"uuid","heartbeat_secs":15,"lease_secs":60,"server_time":"…"}`. The node row is created earlier by the admin (`hiverctl node create`). Register fills in hardware. Job types not in the registry are ignored and reported.

**`POST /v1/agent/heartbeat`**
```json
{ "metrics":{"cpu_pct":12.5,"ram_free_mb":9000,"vram_free_mb":1500,"disk_free_mb":80000},
  "active_jobs":[{"id":"uuid","lease_token":"uuid"}],
  "loaded_models":[{"name":"qwen2.5-1.5b-q4","ctx":4096,"state":"loaded"}],
  "off_hours":false, "draining":false,
  "os":{"reboot_required":false,"upgradable_count":3} }
```
→
```json
{ "extended":["uuid"], "lost":["uuid"], "cancel":["uuid"],
  "schedule":{"state":"open|closed|paused|forced|draining","window_ends_at":"…"},
  "commands":[{"id":"uuid","kind":"load_model","payload":{…}}] }
```
`lost` = leases the server no longer recognizes. The agent must kill those jobs and discard output.

**`POST /v1/agent/claim`**
```json
{ "free_slots":2,"free_mem_mb":6000,"job_types":["pdf.extract_text"],
  "loaded_models":["qwen2.5-1.5b-q4"],"wait_secs":25 }
```
→ `200`:
```json
{ "jobs":[{ "id":"uuid","job_type":"…","params":{…},"attempt":1,
   "lease_token":"uuid","lease_expires_at":"…","timeout_secs":600,
   "limits":{"mem_mb":1024,"cpu_millis":2000},
   "inputs":[{"blob_id":"uuid","url":"/v1/agent/blobs/uuid","sha256":"hex"}] }] }
```
or `204` after the wait. The server applies the gates in section 3.8.

**`POST /v1/agent/jobs/{id}/complete`**
```json
{ "lease_token":"uuid","exit_code":0,"result":{…},"output_blobs":["uuid"] }
```
→ `200`, or `409 lease_lost`. The server validates `result` against the type's result schema and checks blob size and SHA-256. Invalid → treated as a retryable failure with `error_code=invalid_result`.

**`POST /v1/agent/jobs/{id}/fail`**
```json
{ "lease_token":"uuid","kind":"exit_code|timeout|oom|internal|canceled|drain_requeue",
  "exit_code":1,"message":"…(≤4 KiB)","retryable":true }
```
→ `200 {"state":"RETRYING|DEAD|PENDING|CANCELED"}` or `409 lease_lost`.

**`PUT /v1/agent/blobs/{id}`** — upload output. Header `X-Lease-Token`. Server checks the lease on the owning job.
**`GET /v1/agent/blobs/{id}`** — download input. Allowed only while the agent holds a lease on a job that references the blob.

**`POST /v1/agent/commands/{id}/ack`** — `{"state":"acked|failed","result":{…}}`.
**`GET /v1/agent/release/latest?os=&arch=`** — `{"version","sha256","signature","url"}`.

**`GET /v1/agent/ws`** — WebSocket upgrade. Auth on the upgrade request (both credentials). One socket per node.
Frames (JSON text, ≤ 1 MiB each):
- server → agent: `{"type":"ai.request","req_id":"uuid","path":"/v1/chat/completions","body":{…},"stream":true}`
- agent → server: `{"type":"ai.chunk","req_id":"…","data":"…"}`, `{"type":"ai.end","req_id":"…"}`, `{"type":"ai.error","req_id":"…","code":"…"}`
- ping/pong every 20 s. No pong in 45 s → server drops the socket and fails in-flight requests with `504`.

### 5.6 Admin routes (role `admin`, under `/v1/admin`)

Used by the CLI. The dashboard calls the same service layer through `/ui/*`.

| Area | Routes |
|---|---|
| Apps | `POST/GET /apps`, `GET/PATCH /apps/{id}` (limits, webhook URL, allowed types, enabled), `POST /apps/{id}/keys` (rotate; key shown once), `DELETE /apps/{id}/keys/{kid}`, `POST /apps/{id}/webhook-secret/rotate` |
| Nodes | `POST /nodes` (returns node token once), `GET /nodes`, `GET /nodes/{id}`, `POST /nodes/{id}/token` (rotate), `POST /nodes/{id}/revoke` |
| Schedule | `PUT /nodes/{id}/schedule` `{tz, windows:[{weekday,start,end}]}`, `POST /nodes/{id}/mode` `{mode:"auto|paused|forced", until?}`, `POST /nodes/{id}/drain` |
| Job types | `GET /job-types`, `PATCH /job-types/{name}` (limits, enabled) |
| Jobs | `GET /jobs?state=&type=&app=&cursor=`, `GET /jobs/{id}` (with attempts), `POST /jobs/{id}/cancel` |
| DLQ | `GET /dlq`, `GET /dlq/{id}`, `POST /dlq/{id}/replay`, `POST /dlq/{id}/discard` |
| Models | `GET/POST/PATCH /models`, `GET /models/{id}/fit?node_id=`, `POST /placements` `{model_id,node_id,ctx_size}`, `DELETE /placements/{id}` |
| OS updates | `POST /nodes/{id}/updates/check`, `GET /nodes/{id}/updates`, `POST /updates/{run}/approve`, `POST /updates/{run}/reboot` `{confirm:"<node name>"}` |
| Releases | `POST /releases` (binary + signature), `POST /nodes/{id}/agent-update` |
| Observe | `GET /stats`, `GET /audit?cursor=` |
| Ops | `GET /healthz` (unauthenticated, returns only `ok`) |

Dashboard (`/ui/*`) is server-rendered. State-changing requests need a CSRF token (HMAC of the Access JWT subject and `iat`, embedded in the page, sent as an htmx header) plus an `Origin` check. No debug or metrics routes in production builds. Swagger/OpenAPI is generated into `docs/api.md` at release time, never served.

### 5.7 `GET /v1/admin/models/{id}/fit?node_id=` response

```json
{ "verdict":"fits|partial|no", "label":"estimate",
  "gpu_layers":28, "n_layers":28,
  "estimate_mb":{"model":1100,"kv_cache":448,"compute_buffer":512,"margin":1024,"total":3084},
  "available_mb":{"ram_free":9000,"minus_workers":1024,"minus_other_models":0,"net":7976},
  "missing_mb":0,
  "disk":{"needed_mb":1100,"free_mb":80000,"ok":true} }
```

Estimate algorithm (pure function in `core/fit.rs`):

1. `layer_mb = size_bytes / n_layers`.
2. `gpu_layers = clamp(floor((vram_free_mb − 256) / layer_mb), 0, n_layers)`. Zero if no usable GPU.
3. `cpu_part = size_bytes − gpu_layers × layer_mb`.
4. `kv = kv_bytes_per_token × ctx_size`.
5. `ram_needed = cpu_part + kv + compute_buffer_mb + 1024` (margin). (KV for GPU layers lives in VRAM; the estimate keeps it in RAM as a conservative bound.)
6. `ram_available = ram_free − Σ(mem_mb of running jobs and reserved worker slots) − Σ(ram_needed of other placements)`.
7. Verdict:
   - `no` if `ram_needed > ram_available`. `missing = ram_needed − ram_available`.
   - `partial` if a GPU exists and `gpu_layers < n_layers` (some layers on CPU, slower).
   - `fits` otherwise (all layers on GPU, or CPU-only node where CPU is the baseline).
8. Disk check: `size_bytes ≤ disk_free − 5 GB reserve`, skipped if the file is already present.

The UI always shows "Estimate". Accuracy is checked against real `llama-server` memory use in build step 7.

---

## 6. Components in detail

### 6.1 Agent

- Native service. Linux: systemd unit (user `hiver-agent`, `Restart=always`, `NoNewPrivileges`, `ProtectSystem=strict`). Windows: service as SYSTEM through `windows-service`.
- Config file: server URL, node token path, Access client id and secret path, allowed model hosts, work dir. Secrets files `0600` (Linux) / ACL to SYSTEM+Administrators (Windows). Never in Git, never on the command line.
- Loops: heartbeat (15 s), claim (long-poll, only if `free_slots > 0` and schedule open), WebSocket (reconnect with jittered backoff), command executor.
- Job run: create container with fixed flags → mount input read-only → wait → read `/out/result.json` → upload → `complete`/`fail`. Container is always removed. A wall-clock timer kills at `timeout_secs`.
- If heartbeat shows a lease in `lost` or `cancel`, the agent kills that container at once and discards output.
- If the server is unreachable, running jobs continue until the lease would expire (60 s), then the agent kills them. This prevents a duplicate run after the server reaps and requeues.

### 6.2 Sandbox (fixed flags, built in code, no input interpolation)

```
read_only=true  network_mode=none  user=65534:65534  cap_drop=[ALL]
security_opt=[no-new-privileges, default seccomp]  pids_limit=256
memory=<mem_mb>  memory_swap=<mem_mb>  nano_cpus=<cpu_millis×1e6>
tmpfs /tmp:size=256m,noexec,nosuid
bind /work/<job>/in  → /in   (ro)
bind /work/<job>/out → /out  (rw, size-checked after run)
no docker socket, no host mounts, no env from params
image = job_types.image (digest-pinned, admin-set; agent refuses unpinned)
```

Params reach the handler as `/in/params.json`. Never argv, never env, never a shell. The handler entrypoint is fixed in the image.

`network = true` is allowed only if the job type row says so. None of the first handlers need it.

Handler contract: exit 0 = success and `/out/result.json` is valid JSON. Non-zero = failure. Timeout and OOM are detected by the agent and reported as `kind=timeout` / `oom`.

### 6.3 AI runtime

- Agent runs `llama-server` per model: `--host 127.0.0.1 --port <random> --api-key <random per start> -m <file> -c <ctx> -ngl <gpu_layers>`. One process per model. Child of the agent. Killed with the agent.
- Port and key never leave the agent. The server never reaches `llama-server`; it talks only to the agent socket.
- Download: only when a `load_model` command arrives. Agent checks the host is in its **local** `allowed_model_hosts` (a compromised server cannot point it elsewhere), downloads to a temp file, verifies SHA-256 and size, then renames atomically. A mismatch deletes the file and fails the command.
- Unload: on drain, on `unload_model`, on schedule end.
- GT 1030 note: the GPU is Pascal (compute 6.1). CUDA 13 dropped Pascal, so the CUDA build must use CUDA 12.x. A Vulkan build is the fallback. Decide in the build-step 7 spike (Q4).
- `ai.summarize` and `ai.classify` are handler-side prompt templates over a loaded model. Apps send text and options, never a raw prompt.

### 6.4 Schedules

- Evaluated in `core/schedule.rs`: `is_open(windows, tz, now) -> {Open{ends_at} | Closed{next_open}}`. Handles DST (via `chrono-tz`). Windows past midnight are stored as two rows.
- **Server is authoritative** at claim time and for the AI route. The agent also evaluates locally so it drains even when it cannot reach the server.
- Modes: `auto` (windows), `paused` (never), `forced` (always, optional `until`).
- Drain at window end: stop claiming → wait for running jobs up to a grace period (default 10 min) → remaining jobs get `fail(kind=drain_requeue)` and return to `PENDING` without using an attempt → unload models → `off_hours=true`.
- The sync AI route refuses nodes that are draining or closed.

### 6.5 OS updates

One trait in `agent/src/os/mod.rs`:

```rust
#[async_trait]
pub trait OsOps: Send + Sync {
    async fn list_updates(&self) -> Result<UpdateList>;           // includes reboot_required
    async fn install_updates(&self, approved: &[PackageRef]) -> Result<InstallReport>;
    async fn reboot(&self) -> Result<()>;
}
```

Linux (`linux.rs`), fixed argument vectors, no shell:
- list: `apt-get update`, then `apt-get -s upgrade` (parse `Inst` lines). Reboot flag: `/var/run/reboot-required`.
- install: `apt-get -y -o Dpkg::Options::=--force-confold upgrade`, `DEBIAN_FRONTEND=noninteractive`.
- reboot: `systemctl reboot`.
- Sudoers file `/etc/sudoers.d/hiver-agent` lists these **exact** command lines with `NOPASSWD`. No wildcards.

Windows (`windows.rs`): WUA COM API (`IUpdateSearcher`, `IUpdateDownloader`, `IUpdateInstaller`) from the SYSTEM service. Active hours set from the node schedule (Windows allows a maximum 18-hour active range, so the mapping picks the longest daily window and warns if it does not fit). Reboot only through our flow.

Flow (state in `os_update_runs`): `CHECKING → AWAITING_APPROVAL → APPROVED → DRAINING → INSTALLING → REBOOT_REQUIRED → REBOOTING → DONE`.
- Only `admin` can approve. Approval lists the package set; the agent installs only that set.
- Reboot needs a second step: admin types the node name (`confirm`). The agent drains first.
- One machine at a time, fleet-wide (unique index). Every step writes an audit row.

### 6.6 Signed agent updates

- Release file signed offline on your Mac: Ed25519 over `sha256(binary) || version || os || arch`. Private key never touches the server.
- Agent embeds the public key. Download → check SHA-256 → verify signature → check `version > current` (blocks rollback) → install.
- Linux: write temp file, atomic rename, exit so systemd restarts. Windows: rename running exe to `.old`, write new, restart through the service manager. Keep previous binary for manual rollback.
- Key rotation: a new public key is accepted only if signed by the old key.

### 6.7 Webhooks and SSRF (API7)

- Outbox worker polls `webhook_outbox WHERE state='pending' AND next_attempt_at <= now() FOR UPDATE SKIP LOCKED`.
- URL rules: `https` only, port 443, no userinfo, host must be in the app's registered URL. Admin sets it. Jobs cannot carry callback URLs.
- At send time: resolve DNS, reject loopback, private (RFC 1918), link-local (incl. `169.254.169.254`), CGNAT `100.64/10`, ULA `fc00::/7`, multicast, unspecified. **Connect to the checked IP** (pin it) so DNS cannot change between check and use. No redirects. 10 s timeout. Response body ignored.
- Same client and rules for any other outbound fetch by the server (there are none planned).

### 6.8 Resource limits (API4, API6)

| Limit | Default |
|---|---|
| JSON body | 1 MiB |
| Blob upload | 256 MiB (per type override) |
| Result JSON | 1 MiB; larger results go to an output blob |
| Rate per app | 10 req/s, burst 20 (job create) |
| Queued jobs per app | 1000 |
| Jobs created per app per day | 10000 |
| Max attempts | type default 5, hard cap 10 |
| AI concurrent per app | 4 |
| WebSocket frame | 1 MiB |
| Container | memory, CPU, pids, tmpfs size, timeout (all per type) |

### 6.9 Secrets and deployment hygiene

- Server config `/etc/hiver/server.toml` mode `0640` owner `root:hiver`. Secrets (DB password, master key, Access team domain and AUD tags) in files under `/etc/hiver/secrets/` mode `0400`, loaded via systemd `LoadCredential`. Nothing in Git. `.gitignore` covers `*.env`, `secrets/`, `*.key`.
- Server runs as non-root user `hiver`. systemd hardening: `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `ReadWritePaths=/srv/hiver`.
- Postgres in Docker on an internal network only. No published port. App DB role has no `SUPERUSER`, no DDL at runtime (migrations use a separate role).
- Node 1 firewall: deny all incoming. cloudflared dials out only.
- `cargo audit` and `cargo deny check` (advisories, licenses, bans, sources) in `just check`. Release builds use `--locked`.

---

## 7. OWASP API Top 10 (2023) mapping

| Risk | Control | Where |
|---|---|---|
| API1 BOLA | Random UUID v4. `WHERE app_id = $auth_app` on every job and blob query. Foreign IDs → `404`. | `server/queue`, `blobs` |
| API2 Broken auth | Access service token + hashed rotatable API key. Access JWT verified in the API (JWKS, `aud`, `exp`). Admin through Access login + `admin_users`. | `server/auth` |
| API3 Property-level | DTOs in `core/api` with `deny_unknown_fields`. Separate response structs. No DB row types returned. | `core/api` |
| API4 Resource use | Body limits, rate limit, timeouts, container limits, queue cap, blob cap. | `tower-http`, `sandbox` |
| API5 Function-level | Three extractors, three routers. A role never shares a route. Integration test hits every route with every role. | `server/routes` |
| API6 Business flows | Per-app daily job cap, queue cap, attempt cap. Replay is admin-only and audited. | `queue`, `admin` |
| API7 SSRF | No user URLs. Webhook URL set by admin, validated, pinned-IP connect, private ranges blocked. Agent downloads only from local allow-list. | `webhook`, `agent/ai` |
| API8 Misconfiguration | No debug routes. Strict (empty) CORS. Security headers. Non-root. Loopback bind. Secrets files `0400`. | `main.rs`, `deploy/` |
| API9 Inventory | Everything under `/v1`. `docs/api.md` generated and checked against the router in a test. Old routes deleted, not kept. | `docs`, tests |
| API10 Unsafe consumption | Result schema check, size caps, blob SHA-256 check, error text truncated, agent-supplied strings HTML-escaped by Askama. | `routes/agent` |

Also: HMAC webhooks with timestamp, parameterized SQL only (SQLx), no shell strings (fixed argv, Docker API), per-node revocable tokens (revoke also closes the WebSocket), append-only audit log.

---

## 8. Build order, with done-when criteria

Each step ends with `just check` green and a demo.

**Step 0 — Skeleton.** Workspace, `justfile`, `deny.toml`, `.gitignore`, empty crates, `docs/threat-model.md` stub.
Done when: `just check` runs fmt, clippy `-D warnings`, test, `cargo audit`, `cargo deny` with no failures.

**Step 1 — Job table and claim query.** Migrations for `apps`, `job_types`, `jobs`, `job_attempts`, counters. `core` state machine. Claim, complete, fail as SQLx functions (no HTTP yet).
Done when:
- Property test: random event sequences never reach an illegal state.
- 8 concurrent claimers on 1000 jobs: every job claimed exactly once.
- Type with `max_concurrency=3`: never more than 3 `RUNNING` under 16 claimers.
- Duplicate idempotency key returns the existing job.

**Step 2 — One agent with lease and heartbeat.** Minimal HTTP (no real auth yet, dev token), agent claim loop, heartbeat, a fake `echo` handler in a container.
Done when:
- Kill the agent mid-job: job returns to `PENDING` within 70 s and another claim succeeds.
- A `complete` from the old lease returns `409 lease_lost` and changes nothing.
- Job past `timeout_secs` is killed and marked failed.
- Added: the agent fences itself (kills jobs) after 0.8 × lease without a good heartbeat; a lost lease kills the container and discards output; a restarted agent removes orphan containers; the server stops extending a lease at `timeout + 15 s`.

**Step 3 — Retry, backoff, DLQ. DONE.** (Reaper and retry backoff were pulled into Step 2.) Replay, discard, cancel, webhook outbox, audit log; the HTTP webhook sender is Step 4 (the worker takes a `Sender` trait and is not started by `main` yet). `dead_letters`, replay, counters, webhook outbox (sender can be stubbed).
Done when:
- Always-failing job goes `RETRYING` 4 times then `DEAD` at `max_attempts=5`. `run_at` gaps follow the backoff formula within the jitter range.
- Replay returns it to `PENDING` with `attempt=0` and writes an audit row.
- Restarting the server mid-backoff loses nothing.

**Step 4 — API and authentication. DONE (retention purge added after: `maintenance.rs`).** Full app and agent routes. Access JWT verification, API keys, node tokens, three extractors, rate and body limits, security headers, blobs, signed webhooks with SSRF client, audit log, `hiverctl` for apps and nodes.
Done when:
- Route × role matrix test: every route rejects every wrong role (no `200`).
- App A cannot read, cancel or download App B's job or blob (`404`).
- Missing/invalid/expired Access JWT, wrong `aud`, mismatched key and client id → `401`.
- Unknown JSON field → `422`. 2 MiB body → `413`.
- Webhook to `127.0.0.1`, `10.0.0.1`, `169.254.169.254` and to a host that resolves to a private IP is refused and logged.
- Revoked key and revoked node token fail on the next request.

**Step 5 — Dashboard. DONE (htmx 2.0.4 vendored in crates/server/assets, sha256 e209dda5c8235479f3166defc7750e1dbcd5a5c1808b7792fc2e6733768fb447).** Askama + htmx pages: nodes (CPU/RAM, online), workers active, totals (done/failed/dead), queue per type, job list with state/attempts/errors, DLQ with replay. SSE for live updates. CSRF.
Done when:
- Every item in your dashboard list that does not depend on later steps is visible with live data.
- POST without CSRF token or with wrong `Origin` is rejected.
- Server idle RSS under 100 MB (measured, reported).

**Step 6 — Second node. PARTLY DONE (code, two-node test, install script, Windows decision written; real laptop and Windows spike still need the user's hardware).** Real Ubuntu laptop. Install script, register, appear in dashboard. Windows 11 spike: decide the Docker approach (Q2).
Done when:
- Node 2 appears in under 1 minute after install with correct hardware.
- Jobs run on both nodes. Revoking node 2's token stops it within one heartbeat.
- Written decision for the Windows sandbox path.

**Step 7 — AI runtime and capability check. PARTLY DONE (code and tests pass with a fake llama-server; real llama.cpp, real-model RSS measurement, wss and GT 1030 spike still need hardware: see docs/ai-fit-measurements.md).** Model catalog, download + verify, `llama-server` child, WebSocket, sync routes, fit estimate.
Done when:
- Tampered model file (wrong SHA-256) is rejected and deleted.
- Download URL outside the agent's allow-list is refused.
- Fit verdicts match a hand-computed table for at least 6 cases (fits, partial, no, disk too small, CPU-only, other model loaded).
- Estimate vs measured RSS for 2 real models is recorded in `docs/` (error margin stated).
- Sync chat streams tokens end to end through the tunnel. Node socket down → `503 no_node_for_model`.

**Step 8 — Schedules. DONE (code and tests; DST checked for America/New_York only).** Windows table, tz and DST logic, modes, drain, off-hours flag, server-side gate.
Done when:
- Table-driven tests: midnight-crossing window, DST start and end days, `paused`, `forced`, `forced until`.
- At window end the agent stops claiming, requeues leftovers without using an attempt, unloads the model, and heartbeat shows `off_hours`.
- Claim outside window returns `204` even with a full queue.

**Step 9 — OS updates and signed agent updates. (PARTLY DONE: Linux built and tested with fakes; Windows WUA written but never run on Windows; key rotation, stuck-run timeouts, dashboard panels added; real apt, `sudo -l` and systemd not run. See docs/updates.md.)** Linux first, then Windows. Sudoers file. Approval, drain, reboot confirm, one-at-a-time, audit. Agent self-update with signature check.
Done when:
- Non-admin cannot start an update (`403`).
- Second concurrent update is refused.
- Reboot without the typed confirm is refused. Reboot only runs after drain.
- Tampered or unsigned agent binary and a downgrade are rejected.
- Sudoers allows only the listed commands (`sudo -l` output saved).
- Windows node installs one update through WUA and reports reboot-required.

---

## 9. Test plan

| Level | What |
|---|---|
| Unit (`core`) | State machine (proptest), backoff bounds, schedule/DST, fit estimate, HMAC sign/verify, SSRF IP classifier. |
| Integration (server + real Postgres) | Claim concurrency, lease expiry, late result, idempotency, retention purge, role × route matrix, BOLA, webhook outbox. Uses `sqlx::test` against a local Postgres. |
| Agent integration | Real Docker: sandbox flags actually applied (inspect container: read-only rootfs, no network, caps dropped, uid 65534), OOM and timeout kills. |
| Chaos (manual script) | Kill agent, kill server, drop network mid-job, clock skew on the agent. |
| E2E | App → tunnel → server → agent → result → webhook, on the real two-node setup. |
| Observability | `tracing` with `request_id`, job ID, node ID on every span. Dashboard shows reaper lag and webhook backlog. Alerts are manual in v1. |
| Security (manual, per release) | `just check`, replay the OWASP table by hand, `nmap` node 1 from the LAN (expect no open ports). |

---

## 10. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| No CI | Audit/deny checks skipped | `just check` is a release gate. Add Actions later (cheap). |
| Docker socket access is root-equivalent | Agent compromise → host compromise | Rootless Docker for `hiver-agent`. Agent has no shell-from-input path. |
| Windows 11 Docker model unclear (SYSTEM service + Docker Desktop/WSL2) | Windows nodes cannot sandbox | Spike in step 6 before committing. Fallback: Windows nodes run only AI and OS tasks until solved. |
| Node 1 RAM pressure (16 GB: Postgres + server + models + workers) | OOM kills | Postgres tuned small, fit check subtracts workers, memory limits on every container, `ram_free` gate in claim. |
| 128 GB boot SSD fills (models, blobs, Docker images) | Outage | Blobs, Postgres and models on the added SSD. Disk check before download. Retention job. Dashboard shows disk. |
| GT 1030 not supported by newest CUDA | No GPU offload | Use CUDA 12.x or Vulkan build. Verify in step 7 spike. |
| Cloudflare Tunnel down | No access for apps and agents | Agents back off and retry. Leases expire, jobs requeue. Running jobs are killed after 60 s without server contact. Documented. |
| Webhook secret needs raw value | Secret leak if DB dumped | Encrypted with master key kept outside DB and Git. |
| Duplicate execution after lease loss | Double side effects | Agent self-kills at lease expiry; handlers must be idempotent (stated per type). |
| Single server, single Postgres | No HA | Accepted for v1. Nightly `pg_dump` to a second disk (a `backup` job type later). |
| Websocket through Access/Cloudflare idle timeouts | AI route drops | Ping every 20 s; reconnect with jitter. Test in step 7. |
| Added scope: sync AI breaks pure-queue guarantees | Retries/lease do not apply to AI | AI route has its own per-request timeout and no automatic retry; documented. |

---

## 11. Open questions (with my default)

Reply with numbers to change a default. Otherwise I use the default.

1. **Subdomain.** Default: `hiver.michael-spisak.com`.
2. **Windows Docker.** Docker Desktop (pipe `docker_engine`) needs a logged-in user session, which is poor for a headless SYSTEM service. Docker Engine inside a WSL2 distro started at boot is better but needs a safe socket path. Default: spike in step 6, decide then. Which Windows edition (Home/Pro)?
3. **CLI admin auth.** Default: `hiverctl` uses `cloudflared access login` user token. Alternative: a dedicated admin service token plus admin API key.
4. **GPU backend for the GT 1030.** Default: try CUDA 12.x build, fall back to Vulkan. Or CPU-only in v1?
5. **First handler set.** Default order: `echo` (test), `pdf.extract_text` (poppler), `ocr.image` (tesseract), `file.convert` (libreoffice/ffmpeg later), then AI types. Anything you need first?
6. **Handler image registry.** Default: private GHCR repo, images pinned by digest. Agents need a read-only pull token. Alternative: build images locally on each node from `handlers/`.
7. **Node 1 agent path.** Default: through the public tunnel URL like every other agent. Alternative: loopback with node token only (skips Access).
8. **Rootless Docker on Ubuntu.** Needs cgroup v2 delegation (Ubuntu 22.04+). Are all Linux nodes 22.04 or newer?
9. **Defaults for limits** in section 6.8, and drain grace period (10 min). Change any?
10. **Retention of audit log.** Default: 1 year.
11. **Chunked long jobs.** Default: `parent_job_id` and `chunk_index` columns exist, but no fan-out engine in v1. Apps split work themselves or a later `*.plan` handler does it.
12. **Backups.** Default: nightly `pg_dump` plus blob rsync to a second local disk, outside v1 scope but listed in the runbook.

---

## 12. Decision record (ADR-lite)

**Decision.** Rust workspace of four crates; PostgreSQL queue with leases; pull-only agents; Docker sandbox; WebSocket for sync AI; Access + API key/node token auth; Askama/htmx dashboard.

**Drivers.** Low RAM on node 1. Security mandate (OWASP API Top 10, no inbound ports). Heterogeneous nodes (Linux, Windows) on different networks.

**Alternatives considered.**
- *SQLite first:* no `SKIP LOCKED`; claim logic would be rewritten. Rejected.
- *SPA dashboard:* richer, but adds a Node build and supply chain. Rejected for v1.
- *Per-job callback URLs:* more SSRF surface. Rejected.
- *Server pushes to agents / opens ports:* violates the model. Rejected.
- *Sync AI through the queue only:* simpler, but poor chat latency. Rejected by you.
- *Agent in a container with the Docker socket mounted:* easier install, weaker isolation. Rejected.

**Consequences.** One Postgres is a single point of failure. Sync AI needs a separate path with its own limits. Windows sandboxing is the largest unknown. No CI means discipline is manual.

**Follow-ups.** Add GitHub Actions. Add `pg_dump` job type. Per-app fair scheduling. Fan-out for chunked jobs. mTLS for agents if the threat model grows.

---

## 13. What happens next

1. You review this plan and answer the open questions (or accept the defaults).
2. You approve. Then I start at Step 0.
3. No code is written before that approval.
