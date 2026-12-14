-- When the run entered its current state. Used to fail runs that are stuck.
ALTER TABLE os_update_runs ADD COLUMN state_since timestamptz NOT NULL DEFAULT now();
