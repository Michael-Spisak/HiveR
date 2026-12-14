-- Step 8: per-node work windows (local wall-clock time in nodes.tz). A window past midnight is two rows.
CREATE TABLE schedule_windows (
  id        uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  node_id   uuid NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  weekday   smallint NOT NULL CHECK (weekday BETWEEN 0 AND 6),   -- 0 = Monday
  start_min smallint NOT NULL CHECK (start_min BETWEEN 0 AND 1439),
  end_min   smallint NOT NULL CHECK (end_min BETWEEN 1 AND 1440),
  CHECK (end_min > start_min)
);
CREATE INDEX schedule_windows_node_idx ON schedule_windows (node_id);
