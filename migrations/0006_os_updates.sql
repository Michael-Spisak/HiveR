-- Step 9: admin commands to nodes, OS update runs, signed agent releases.

CREATE TABLE node_commands (
  id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  node_id    uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  run_id     uuid,
  kind       text NOT NULL CHECK (kind IN ('os_check','os_install','reboot','agent_update')),
  payload    jsonb NOT NULL DEFAULT '{}',
  state      text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued','sent','acked','failed','expired')),
  result     jsonb,
  created_by text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL DEFAULT now() + interval '1 hour'
);
CREATE INDEX node_commands_open_idx ON node_commands (node_id) WHERE state IN ('queued','sent');

CREATE TABLE os_update_runs (
  id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  node_id           uuid NOT NULL REFERENCES nodes(id),
  state             text NOT NULL CHECK (state IN
                    ('CHECKING','AWAITING_APPROVAL','APPROVED','DRAINING','INSTALLING',
                     'REBOOT_REQUIRED','REBOOTING','DONE','FAILED')),
  packages          jsonb NOT NULL DEFAULT '[]',   -- what the check found
  approved_packages jsonb NOT NULL DEFAULT '[]',   -- the only set the agent may install
  reboot_required   boolean NOT NULL DEFAULT false,
  started_by        text NOT NULL,
  approved_by       text,
  approved_at       timestamptz,
  log_tail          text,
  created_at        timestamptz NOT NULL DEFAULT now(),
  finished_at       timestamptz
);
-- One machine changes at a time, fleet-wide. REBOOT_REQUIRED still holds the slot until the reboot is done.
CREATE UNIQUE INDEX one_active_update ON os_update_runs ((true))
  WHERE state IN ('APPROVED','DRAINING','INSTALLING','REBOOT_REQUIRED','REBOOTING');
CREATE UNIQUE INDEX one_open_run_per_node ON os_update_runs (node_id)
  WHERE state NOT IN ('DONE','FAILED');

CREATE TABLE agent_releases (
  version    text NOT NULL,
  os         text NOT NULL,
  arch       text NOT NULL,
  sha256     bytea NOT NULL CHECK (octet_length(sha256) = 32),
  signature  bytea NOT NULL CHECK (octet_length(signature) = 64),
  file       bytea NOT NULL,
  uploaded_by text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (version, os, arch)
);
