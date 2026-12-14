-- Step 3: webhook outbox, audit log, app webhook settings.

ALTER TABLE apps
  ADD COLUMN webhook_url text CHECK (webhook_url IS NULL OR webhook_url ~ '^https://[^/@ ]+(/.*)?$'),
  ADD COLUMN webhook_secret_enc bytea;

-- Written in the same transaction as the job state change. At-least-once delivery.
CREATE TABLE webhook_outbox (
  id              bigserial PRIMARY KEY,
  delivery_id     uuid NOT NULL UNIQUE DEFAULT gen_random_uuid(),  -- receivers dedupe on this
  job_id          uuid NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  app_id          uuid NOT NULL REFERENCES apps(id),
  event           text NOT NULL CHECK (event IN ('job.done','job.dead','job.canceled')),
  state           text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','sent','failed')),
  attempts        int NOT NULL DEFAULT 0,
  next_attempt_at timestamptz NOT NULL DEFAULT now(),
  last_status     int,
  last_error      text,
  created_at      timestamptz NOT NULL DEFAULT now(),
  sent_at         timestamptz
);
CREATE INDEX webhook_due_idx ON webhook_outbox (next_attempt_at) WHERE state = 'pending';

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
CREATE INDEX audit_log_ts_idx ON audit_log (ts DESC);

-- Append-only. The yearly prune sets `hiver.audit_prune = 'on'` inside its own transaction.
CREATE FUNCTION audit_log_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'DELETE' AND current_setting('hiver.audit_prune', true) = 'on' THEN
    RETURN OLD;
  END IF;
  RAISE EXCEPTION 'audit_log is append-only';
END $$;
CREATE TRIGGER audit_log_no_change BEFORE UPDATE OR DELETE ON audit_log
  FOR EACH ROW EXECUTE FUNCTION audit_log_guard();
CREATE TRIGGER audit_log_no_truncate BEFORE TRUNCATE ON audit_log
  FOR EACH STATEMENT EXECUTE FUNCTION audit_log_guard();
