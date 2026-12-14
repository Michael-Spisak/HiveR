-- Step 4: API keys, admin allow-list, node capabilities, blobs.

CREATE TABLE app_keys (
  id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  app_id     uuid NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
  prefix     text NOT NULL UNIQUE,
  key_hash   bytea NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz,
  revoked_at timestamptz
);
CREATE INDEX app_keys_app_idx ON app_keys (app_id);

CREATE TABLE admin_users (
  email      text PRIMARY KEY CHECK (email = lower(email)),
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE node_job_types (
  node_id  uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  job_type text NOT NULL,
  PRIMARY KEY (node_id, job_type)
);

CREATE TABLE blobs (
  id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  app_id     uuid NOT NULL REFERENCES apps(id),
  job_id     uuid REFERENCES jobs(id) ON DELETE SET NULL,   -- set for output blobs
  kind       text NOT NULL CHECK (kind IN ('input','output')),
  sha256     bytea NOT NULL,
  size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
  rel_path   text NOT NULL,                                -- server-generated, relative to the blob root
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL
);
CREATE INDEX blobs_job_idx ON blobs (job_id);
CREATE INDEX blobs_expiry_idx ON blobs (expires_at);

CREATE TABLE job_inputs (
  job_id  uuid NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  blob_id uuid NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
  PRIMARY KEY (job_id, blob_id)
);

-- Developers run agents on macOS too.
ALTER TABLE nodes DROP CONSTRAINT nodes_os_check;
ALTER TABLE nodes ADD CONSTRAINT nodes_os_check CHECK (os IN ('linux','windows','macos'));
