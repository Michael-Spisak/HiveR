-- Step 7: model catalog, placements, per-app AI switch.

CREATE TABLE models (
  id                 uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  name               text NOT NULL UNIQUE CHECK (name ~ '^[a-z0-9][a-z0-9._-]{1,63}$'),
  kind               text NOT NULL CHECK (kind IN ('chat','embed')),
  file_url           text NOT NULL CHECK (file_url LIKE 'https://%'),
  source_host        text NOT NULL,
  sha256             bytea NOT NULL CHECK (octet_length(sha256) = 32),
  size_bytes         bigint NOT NULL CHECK (size_bytes > 0),
  n_layers           int NOT NULL CHECK (n_layers BETWEEN 1 AND 256),
  kv_bytes_per_token bigint NOT NULL CHECK (kv_bytes_per_token >= 0),
  default_ctx        int NOT NULL DEFAULT 4096 CHECK (default_ctx BETWEEN 256 AND 131072),
  compute_buffer_mb  int NOT NULL DEFAULT 512 CHECK (compute_buffer_mb >= 0),
  license            text NOT NULL CHECK (license <> ''),
  enabled            boolean NOT NULL DEFAULT true,
  created_at         timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE model_placements (
  id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  model_id     uuid NOT NULL REFERENCES models(id),
  node_id      uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  ctx_size     int NOT NULL CHECK (ctx_size BETWEEN 256 AND 131072),
  gpu_layers   int NOT NULL DEFAULT 0 CHECK (gpu_layers >= 0),
  actual_state text NOT NULL DEFAULT 'pending'
               CHECK (actual_state IN ('pending','downloading','loading','loaded','error')),
  fit_verdict  text CHECK (fit_verdict IN ('fits','partial','no')),
  error        text,
  updated_at   timestamptz NOT NULL DEFAULT now(),
  UNIQUE (model_id, node_id)
);

-- Apps may call /v1/ai/* only when an admin turns this on.
ALTER TABLE apps ADD COLUMN ai_enabled boolean NOT NULL DEFAULT false;
