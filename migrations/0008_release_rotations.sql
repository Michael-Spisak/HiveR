-- Key rotation. The server only stores these. Each agent checks the chain itself, starting
-- from the public key built into its binary.
CREATE TABLE release_rotations (
  id          bigserial PRIMARY KEY,
  new_key     bytea NOT NULL CHECK (length(new_key) = 32),
  signature   bytea NOT NULL CHECK (length(signature) = 64),
  uploaded_by text NOT NULL,
  created_at  timestamptz NOT NULL DEFAULT now(),
  -- Not unique on the key alone: a forged entry must not block the real one.
  UNIQUE (new_key, signature)
);
