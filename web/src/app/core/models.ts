export interface Overview {
  health: {
    reaper_lag: number;
    webhook_pending: number;
    webhook_failed: number;
    oldest_pending: number;
  };
  totals: {
    pending: number;
    running: number;
    retrying: number;
    done: number;
    dead: number;
    canceled: number;
    today_created: number;
    today_done: number;
    today_failed: number;
    today_dead: number;
  };
  queues: { job_type: string; pending: number; running: number; retrying: number }[];
  running: {
    id: string;
    job_type: string;
    attempt: number;
    max_attempts: number;
    node: string | null;
    running_secs: number | null;
  }[];
}

export interface Job {
  id: string;
  app: string;
  job_type: string;
  state: string;
  attempt: number;
  max_attempts: number;
  error_code: string | null;
  error_message: string | null;
  age_secs: number;
}

export interface Dead {
  job_id: string;
  app: string;
  job_type: string;
  attempt: number;
  last_error: string;
  age_secs: number;
}

export interface Window {
  /** 0 = Monday. */
  weekday: number;
  start_min: number;
  end_min: number;
}

export interface Node {
  id: string;
  name: string;
  os: string | null;
  arch: string | null;
  agent_version: string | null;
  active_jobs: number;
  cpu_pct: number | null;
  ram_total_mb: number | null;
  ram_free_mb: number | null;
  disk_free_mb: number | null;
  vram_total_mb: number | null;
  draining: boolean;
  enabled: boolean;
  online: boolean;
  seen_secs_ago: number | null;
  schedule: { mode: 'auto' | 'paused' | 'forced'; tz: string; windows: Window[] } | null;
  state: {
    state: string;
    ends_at?: number;
    next_open?: number | null;
    until?: number | null;
  } | null;
}

export interface App {
  id: string;
  name: string;
  sso_client_id: string;
  allowed_job_types: string[];
  webhook_url: string | null;
  max_queued: number;
  max_jobs_per_day: number;
  max_attempts_cap: number;
  rate_per_sec: number;
  enabled: boolean;
  ai_enabled: boolean;
}

export interface JobType {
  name: string;
  image: string | null;
  enabled: boolean;
  timeout_secs: number;
  mem_mb: number;
}

export interface Model {
  id: string;
  name: string;
  kind: 'chat' | 'embed';
  size_bytes: number;
  default_ctx: number;
  license: string;
  enabled: boolean;
}

export interface Placement {
  id: string;
  model: string;
  node: string;
  ctx_size: number;
  gpu_layers: number;
  state: string;
  fit_verdict: string | null;
  error: string | null;
}

export interface Fit {
  verdict: 'fits' | 'partial' | 'no';
  ram_needed_mb: number;
  ram_available_mb: number;
}

export interface OsRun {
  id: string;
  node_id: string;
  state: string;
  packages: { name: string; from: string; to: string }[];
  approved_packages: string[];
  log_tail: string | null;
  created_at: string;
}

export interface Release {
  version: string;
  os: string;
  arch: string;
  sha256: string;
  created_at: string;
}

export interface Audit {
  id: number;
  ts: string;
  actor_type: string;
  actor_id: string;
  action: string;
  target_type: string | null;
  target_id: string | null;
}
