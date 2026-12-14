-- Step 1: queue core. See .omc/plans/hiver-plan.md section 4.

CREATE TABLE apps (
  id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  name             text NOT NULL UNIQUE CHECK (name ~ '^[a-z0-9-]{2,32}$'),
  access_client_id text NOT NULL UNIQUE,
  allowed_job_types text[] NOT NULL DEFAULT '{}',
  max_queued       int NOT NULL DEFAULT 1000,
  max_jobs_per_day int NOT NULL DEFAULT 10000,
  max_attempts_cap int NOT NULL DEFAULT 5 CHECK (max_attempts_cap BETWEEN 1 AND 10),
  rate_per_sec     int NOT NULL DEFAULT 10,
  enabled          boolean NOT NULL DEFAULT true,
  created_at       timestamptz NOT NULL DEFAULT now(),
  updated_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE nodes (
  id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  name             text NOT NULL UNIQUE CHECK (name ~ '^[a-z0-9-]{2,32}$'),
  access_client_id text NOT NULL UNIQUE,
  token_prefix     text NOT NULL UNIQUE,
  token_hash       bytea NOT NULL,
  os               text CHECK (os IN ('linux','windows')),
  arch             text,
  agent_version    text,
  cpu_cores        int,
  ram_total_mb     int,
  vram_total_mb    int,
  gpu_name         text,
  disk_total_mb    bigint,
  max_slots        int NOT NULL DEFAULT 2,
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
  mode             text NOT NULL DEFAULT 'auto' CHECK (mode IN ('auto','paused','forced')),
  mode_until       timestamptz,
  tz               text NOT NULL DEFAULT 'UTC',
  enabled          boolean NOT NULL DEFAULT true,
  revoked_at       timestamptz,
  created_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE job_types (
  name              text PRIMARY KEY,
  schema_version    int NOT NULL DEFAULT 1,
  image             text,
  timeout_secs      int NOT NULL CHECK (timeout_secs BETWEEN 1 AND 86400),
  mem_mb            int NOT NULL,
  cpu_millis        int NOT NULL,
  slots             int NOT NULL DEFAULT 1 CHECK (slots >= 1),
  max_concurrency   int CHECK (max_concurrency IS NULL OR max_concurrency >= 1),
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
  attempt          int NOT NULL DEFAULT 0 CHECK (attempt >= 0),
  max_attempts     int NOT NULL CHECK (max_attempts >= 1),
  run_at           timestamptz NOT NULL DEFAULT now(),
  node_id          uuid REFERENCES nodes(id),
  lease_token      uuid,
  lease_expires_at timestamptz,
  started_at       timestamptz,
  finished_at      timestamptz,
  cancel_requested boolean NOT NULL DEFAULT false,
  result           jsonb,
  error_code       text,
  error_message    text,
  parent_job_id    uuid REFERENCES jobs(id),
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

-- One row per claim. Keyed by lease_token (a replayed job restarts attempt numbering).
CREATE TABLE job_attempts (
  id          bigserial PRIMARY KEY,
  job_id      uuid NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  attempt_no  int NOT NULL,
  node_id     uuid NOT NULL REFERENCES nodes(id),
  lease_token uuid NOT NULL UNIQUE,
  started_at  timestamptz NOT NULL DEFAULT now(),
  ended_at    timestamptz,
  outcome     text CHECK (outcome IN ('done','failed','timeout','oom','lease_expired','drained','canceled')),
  exit_code   int,
  error       text
);
CREATE INDEX job_attempts_job_idx ON job_attempts (job_id);

CREATE TABLE dead_letters (
  job_id        uuid PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
  died_at       timestamptz NOT NULL DEFAULT now(),
  last_error    text NOT NULL,
  error_history jsonb NOT NULL DEFAULT '[]',
  replayed_at   timestamptz,
  replayed_by   text,
  discarded_at  timestamptz
);

CREATE TABLE job_counters (
  day      date NOT NULL,
  app_id   uuid NOT NULL REFERENCES apps(id),
  job_type text NOT NULL,
  created  bigint NOT NULL DEFAULT 0,
  done     bigint NOT NULL DEFAULT 0,
  failed   bigint NOT NULL DEFAULT 0,
  dead     bigint NOT NULL DEFAULT 0,
  PRIMARY KEY (day, app_id, job_type)
);
