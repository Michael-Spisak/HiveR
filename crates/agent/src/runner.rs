//! Claim loop, heartbeat loop, and the per-job runner.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use hiver_core::{
    api::agent::{
        ActiveJob, ClaimRequest, ClaimedJob, CompleteRequest, FailRequest, HeartbeatRequest,
        NodeMetrics,
    },
    job::FailKind,
};
use tokio::{sync::Notify, task::JoinSet};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    client::{Client, ClientError},
    config::Config,
    sandbox::{RunOutcome, RunSpec, Sandbox},
};

const MAX_RESULT_BYTES: u64 = 1024 * 1024;

/// Why a running job was stopped by the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Running,
    /// Server dropped the lease, or we lost contact. Report nothing.
    LeaseLost,
    /// An app asked to cancel.
    Cancel,
    /// Agent is shutting down. Give the attempt back.
    Drain,
}

#[derive(Clone)]
struct Active {
    lease_token: Uuid,
    stop: CancellationToken,
    reason: Arc<Mutex<StopReason>>,
}

impl Active {
    fn stop_with(&self, why: StopReason) {
        let mut r = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if *r == StopReason::Running {
            *r = why;
        }
        self.stop.cancel();
    }
    fn reason(&self) -> StopReason {
        *self.reason.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Agent {
    cfg: Config,
    client: Client,
    sandbox: Sandbox,
    ai: Option<Arc<crate::ai::Manager>>,
    active: Mutex<HashMap<Uuid, Active>>,
    slot_freed: Notify,
    /// Last schedule the server sent. Decides locally, so a node still drains when the server is out of reach.
    sched: Mutex<Option<hiver_core::schedule::Spec>>,
    closed_since: Mutex<Option<Instant>>,
    hold: Arc<std::sync::atomic::AtomicBool>,
    exec: std::sync::OnceLock<Arc<crate::commands::Executor>>,
    revoked: std::sync::atomic::AtomicBool,
}

enum Report {
    Complete {
        result: serde_json::Value,
        blobs: Vec<Uuid>,
    },
    Fail {
        kind: FailKind,
        retryable: bool,
        exit_code: Option<i32>,
        message: String,
    },
    Nothing,
}

impl Agent {
    pub fn new(
        cfg: Config,
        client: Client,
        sandbox: Sandbox,
        ai: Option<Arc<crate::ai::Manager>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            client,
            sandbox,
            ai,
            active: Mutex::new(HashMap::new()),
            slot_freed: Notify::new(),
            sched: Mutex::new(None),
            closed_since: Mutex::new(None),
            hold: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            exec: std::sync::OnceLock::new(),
            revoked: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Set by the command executor while a self-update waits for the node to go idle.
    pub fn hold_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.hold.clone()
    }

    pub fn is_idle(&self) -> bool {
        self.active_map().is_empty()
    }

    pub fn set_executor(&self, e: Arc<crate::commands::Executor>) {
        let _ = self.exec.set(e);
    }

    /// May this node claim work now? No schedule yet = open (the server's gate still applies).
    /// A schedule that cannot be evaluated counts as closed.
    fn open_now(&self) -> bool {
        let spec = self.sched.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(spec) = spec else { return true };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
        hiver_core::schedule::evaluate(&spec, now).is_ok_and(|s| s.allows_work())
    }

    fn off_hours(&self) -> bool {
        !self.open_now()
    }

    /// Window closed: stop claiming (claim loop), unload models now, and after the grace period
    /// send the jobs back without costing them an attempt. Window open again: undo.
    fn apply_schedule(&self) {
        let open = self.open_now();
        if let Some(ai) = &self.ai {
            ai.set_off(!open);
        }
        let mut since = self.closed_since.lock().unwrap_or_else(|e| e.into_inner());
        if open {
            *since = None;
            return;
        }
        let t0 = *since.get_or_insert_with(Instant::now);
        if t0.elapsed() >= self.cfg.drain_grace {
            for a in self.active_map().values() {
                if a.reason() == StopReason::Running {
                    tracing::info!("window closed and grace is over; sending job back");
                }
                a.stop_with(StopReason::Drain);
            }
        }
    }

    /// True if the server rejected this node's credentials. The process should exit and stay down.
    pub fn revoked(&self) -> bool {
        self.revoked.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Credentials were revoked: kill every job now (their leases are void) and stop.
    fn on_revoked(&self, shutdown: &CancellationToken) {
        tracing::error!("server rejected our credentials; stopping all jobs and exiting");
        self.revoked
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for a in self.active_map().values() {
            a.stop_with(StopReason::LeaseLost);
        }
        shutdown.cancel();
    }

    fn active_map(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Active>> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run until `shutdown` fires. On shutdown running jobs are killed and returned to the queue.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) {
        match self.sandbox.remove_orphans().await {
            Ok(0) => {}
            Ok(n) => tracing::warn!(
                count = n,
                "removed orphan job containers from a previous run"
            ),
            Err(e) => tracing::error!(error = %e, "orphan cleanup failed"),
        }

        let hb = tokio::spawn(self.clone().heartbeat_loop(shutdown.clone()));
        let mut jobs = JoinSet::new();
        self.clone().claim_loop(&shutdown, &mut jobs).await;

        // Shutdown: stop everything and give the attempts back.
        for a in self.active_map().values() {
            a.stop_with(StopReason::Drain);
        }
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while jobs.join_next().await.is_some() {}
        })
        .await;
        hb.abort();
    }

    async fn claim_loop(self: Arc<Self>, shutdown: &CancellationToken, jobs: &mut JoinSet<()>) {
        let mut err_delay = Duration::from_secs(1);
        loop {
            if shutdown.is_cancelled() {
                return;
            }
            if !self.open_now() || self.hold.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                    () = shutdown.cancelled() => return,
                }
                continue;
            }
            let free =
                self.cfg.max_slots - i32::try_from(self.active_map().len()).unwrap_or(i32::MAX);
            if free <= 0 {
                tokio::select! {
                    () = self.slot_freed.notified() => {}
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                    () = shutdown.cancelled() => return,
                }
                continue;
            }
            let req = ClaimRequest {
                free_slots: free,
                job_types: self.cfg.job_types.clone(),
                wait_secs: self.cfg.claim_wait_secs,
            };
            let resp = tokio::select! {
                r = self.client.claim(&req) => r,
                () = shutdown.cancelled() => return,
            };
            match resp {
                Ok(r) => {
                    err_delay = Duration::from_secs(1);
                    let idle = r.jobs.is_empty();
                    for job in r.jobs {
                        let active = Active {
                            lease_token: job.lease_token,
                            stop: CancellationToken::new(),
                            reason: Arc::new(Mutex::new(StopReason::Running)),
                        };
                        // Register before spawning so the next heartbeat already lists it.
                        self.active_map().insert(job.id, active.clone());
                        jobs.spawn(self.clone().run_job(job, active));
                    }
                    if idle && self.cfg.claim_wait_secs == 0 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
                Err(ClientError::Unauthorized) => {
                    self.on_revoked(shutdown);
                    return;
                }
                Err(e) => {
                    tracing::warn!(error = %e, retry_in = ?err_delay, "claim failed");
                    tokio::select! {
                        () = tokio::time::sleep(err_delay) => {}
                        () = shutdown.cancelled() => return,
                    }
                    err_delay = (err_delay * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    async fn heartbeat_loop(self: Arc<Self>, shutdown: CancellationToken) {
        // Stop jobs before the server's lease can expire, so a requeued job never runs twice.
        let fence_after = self.cfg.lease.mul_f64(0.8);
        let mut last_ok = Instant::now();
        let mut tick = tokio::time::interval(self.cfg.heartbeat);
        let mut sys = sysinfo::System::new().ok();
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = shutdown.cancelled() => return,
            }
            self.apply_schedule();
            let snapshot: Vec<(Uuid, Active)> = self
                .active_map()
                .iter()
                .map(|(k, v)| (*k, v.clone()))
                .collect();
            let req = HeartbeatRequest {
                active_jobs: snapshot
                    .iter()
                    .map(|(id, a)| ActiveJob {
                        id: *id,
                        lease_token: a.lease_token,
                    })
                    .collect(),
                metrics: sys.as_mut().map(sample_metrics),
                off_hours: self.off_hours(),
                models: self.ai.as_ref().map(|a| a.statuses()).unwrap_or_default(),
            };
            match self.client.heartbeat(&req).await {
                Ok(r) => {
                    last_ok = Instant::now();
                    if let Some(x) = self.exec.get() {
                        x.handle(r.commands);
                    }
                    if let Some(sp) = r.schedule {
                        *self.sched.lock().unwrap_or_else(|e| e.into_inner()) = Some(sp);
                    }
                    if let Some(ai) = &self.ai {
                        ai.reconcile(&r.placements);
                    }
                    for (id, a) in &snapshot {
                        if r.lost.contains(id) {
                            tracing::warn!(job = %id, "lease lost; killing job");
                            a.stop_with(StopReason::LeaseLost);
                        } else if r.cancel.contains(id) {
                            tracing::info!(job = %id, "cancel requested; killing job");
                            a.stop_with(StopReason::Cancel);
                        }
                    }
                }
                Err(ClientError::Unauthorized) => {
                    self.on_revoked(&shutdown);
                    return;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "heartbeat failed");
                    if last_ok.elapsed() >= fence_after && !snapshot.is_empty() {
                        tracing::error!("no contact with server; fencing all jobs");
                        for (_, a) in &snapshot {
                            a.stop_with(StopReason::LeaseLost);
                        }
                    }
                }
            }
        }
    }

    async fn run_job(self: Arc<Self>, job: ClaimedJob, active: Active) {
        let id = job.id;
        let report = self.execute(&job, &active).await;
        self.active_map().remove(&id);
        self.slot_freed.notify_one();

        let report = match (active.reason(), report) {
            (StopReason::LeaseLost, _) => Report::Nothing,
            (StopReason::Cancel, _) => Report::Fail {
                kind: FailKind::Canceled,
                retryable: false,
                exit_code: None,
                message: "canceled".into(),
            },
            (StopReason::Drain, _) => Report::Fail {
                kind: FailKind::DrainRequeue,
                retryable: true,
                exit_code: None,
                message: "agent shutting down".into(),
            },
            (StopReason::Running, r) => r,
        };

        let sent = match report {
            Report::Nothing => {
                tracing::info!(job = %id, "discarded output (lease lost)");
                return;
            }
            Report::Complete { result, blobs } => self
                .client
                .complete(
                    id,
                    &CompleteRequest {
                        lease_token: job.lease_token,
                        result: Some(result),
                        output_blobs: blobs,
                    },
                )
                .await
                .map(|()| "DONE".to_owned()),
            Report::Fail {
                kind,
                retryable,
                exit_code,
                message,
            } => self
                .client
                .fail(
                    id,
                    &FailRequest {
                        lease_token: job.lease_token,
                        kind,
                        exit_code,
                        message,
                        retryable,
                    },
                )
                .await
                .map(|r| r.state),
        };
        match sent {
            Ok(state) => tracing::info!(job = %id, %state, "reported"),
            Err(ClientError::LeaseLost) => {
                tracing::warn!(job = %id, "server rejected result: lease lost")
            }
            Err(e) => tracing::error!(job = %id, error = %e, "could not report result"),
        }
    }

    /// Run the handler. The wall-clock timer starts at claim time, so slow setup counts too.
    async fn execute(&self, job: &ClaimedJob, active: &Active) -> Report {
        let internal = |m: String| Report::Fail {
            kind: FailKind::Internal,
            retryable: false,
            exit_code: None,
            message: m,
        };
        let Some(image) = job.image.as_deref() else {
            return internal(format!("job type {} has no image", job.job_type));
        };

        let dir = self
            .cfg
            .work_dir
            .join(format!("{}-{}", job.id, job.attempt));
        let (in_dir, out_dir) = (dir.join("in"), dir.join("out"));
        let prep = async {
            tokio::fs::create_dir_all(&in_dir).await?;
            tokio::fs::create_dir_all(&out_dir).await?;
            tokio::fs::write(
                in_dir.join("params.json"),
                serde_json::to_vec(&job.params).unwrap_or_default(),
            )
            .await?;
            set_modes(&in_dir, &out_dir).await
        };
        if let Err(e) = prep.await {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return internal(format!("could not prepare work dir: {e}"));
        }
        // Inputs go in /in/<blob id>. Hash and size are checked before the handler sees them.
        for blob in &job.inputs {
            let dest = in_dir.join(blob.blob_id.to_string());
            let got = self
                .client
                .download_input(job.id, job.lease_token, blob, &dest)
                .await;
            let chmod = async { set_file_mode(&dest).await };
            if let Err(e) = got {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return match e {
                    ClientError::LeaseLost => Report::Nothing,
                    e => Report::Fail {
                        kind: FailKind::Internal,
                        retryable: true,
                        exit_code: None,
                        message: format!("input download failed: {e}"),
                    },
                };
            }
            let _ = chmod.await;
        }

        let spec = RunSpec {
            job_id: job.id,
            attempt: job.attempt,
            image,
            in_dir: &in_dir,
            out_dir: &out_dir,
            mem_mb: i64::from(job.mem_mb),
            cpu_millis: i64::from(job.cpu_millis),
            timeout: Duration::from_secs(u64::try_from(job.timeout_secs).unwrap_or(60)),
        };
        let outcome = self.sandbox.run(&spec, &active.stop).await;

        let report = match outcome {
            // Docker or the registry had a problem: another attempt or node may succeed.
            Err(e) => Report::Fail {
                kind: FailKind::Internal,
                retryable: true,
                exit_code: None,
                message: e.to_string(),
            },
            Ok(RunOutcome::TimedOut) => Report::Fail {
                kind: FailKind::Timeout,
                retryable: true,
                exit_code: None,
                message: format!("timed out after {}s", job.timeout_secs),
            },
            Ok(RunOutcome::Killed) => Report::Nothing, // caller maps by stop reason
            Ok(RunOutcome::Exited {
                oom: true,
                log_tail,
                ..
            }) => Report::Fail {
                kind: FailKind::Oom,
                retryable: true,
                exit_code: None,
                message: format!("out of memory ({} MB limit)\n{log_tail}", job.mem_mb),
            },
            Ok(RunOutcome::Exited { code, log_tail, .. }) if code != 0 => Report::Fail {
                kind: FailKind::ExitCode,
                retryable: true,
                exit_code: i32::try_from(code).ok(),
                message: log_tail,
            },
            Ok(RunOutcome::Exited { .. }) => match read_result(&out_dir).await {
                Report::Complete { result, .. } => self.upload_outputs(job, &out_dir, result).await,
                other => other,
            },
        };
        let _ = tokio::fs::remove_dir_all(&dir).await;
        report
    }
}

impl Agent {
    /// Upload every regular file in `/out` except `result.json`. Symlinks and folders are ignored,
    /// so a handler cannot point the agent at a host file.
    async fn upload_outputs(
        &self,
        job: &ClaimedJob,
        out_dir: &std::path::Path,
        result: serde_json::Value,
    ) -> Report {
        let bad = |m: String| Report::Fail {
            kind: FailKind::Internal,
            retryable: true,
            exit_code: None,
            message: m,
        };
        let mut blobs = Vec::new();
        let Ok(mut rd) = tokio::fs::read_dir(out_dir).await else {
            return bad("cannot list output dir".into());
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            if entry.file_name() == "result.json" {
                continue;
            }
            let Ok(meta) = tokio::fs::symlink_metadata(entry.path()).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if blobs.len() >= MAX_OUTPUT_FILES {
                return bad(format!("more than {MAX_OUTPUT_FILES} output files"));
            }
            match self
                .client
                .upload_output(job.id, job.lease_token, &entry.path(), meta.len())
                .await
            {
                Ok(b) => blobs.push(b.id),
                Err(ClientError::LeaseLost) => return Report::Nothing,
                Err(e) => return bad(format!("output upload failed: {e}")),
            }
        }
        Report::Complete { result, blobs }
    }
}

fn sample_metrics(sys: &mut sysinfo::System) -> NodeMetrics {
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    let mb = |b: u64| i32::try_from(b / 1_048_576).unwrap_or(i32::MAX);
    let disks = sysinfo::Disks::new_with_refreshed_list().ok();
    NodeMetrics {
        cpu_pct: sys.global_cpu_usage().clamp(0.0, 100.0),
        ram_total_mb: mb(sys.total_memory()),
        ram_free_mb: mb(sys.available_memory()),
        disk_free_mb: disks
            .iter()
            .flat_map(|d| d.iter())
            .map(|d| i64::try_from(d.available_space() / 1_048_576).unwrap_or(0))
            .max()
            .unwrap_or(0),
    }
}

/// A crash can leave job folders, with the job's files in them. Remove them at startup.
pub async fn remove_leftovers(work_dir: &std::path::Path) {
    let Ok(mut rd) = tokio::fs::read_dir(work_dir).await else {
        return;
    };
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name();
        let is_job = name
            .to_str()
            .and_then(|n| n.get(..36))
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        if is_job && let Err(err) = tokio::fs::remove_dir_all(e.path()).await {
            tracing::warn!(dir = %e.path().display(), error = %err, "could not remove old job folder");
        }
    }
}

async fn read_result(out_dir: &std::path::Path) -> Report {
    let bad = |m: &str| Report::Fail {
        kind: FailKind::Internal,
        retryable: true,
        exit_code: None,
        message: m.into(),
    };
    let path = out_dir.join("result.json");
    match tokio::fs::metadata(&path).await {
        Ok(m) if m.len() > MAX_RESULT_BYTES => return bad("result.json is larger than 1 MiB"),
        Ok(_) => {}
        Err(_) => return bad("handler exited 0 but wrote no result.json"),
    }
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return bad("cannot read result.json");
    };
    match serde_json::from_slice(&bytes) {
        Ok(result) => Report::Complete {
            result,
            blobs: Vec::new(),
        },
        Err(_) => bad("result.json is not valid JSON"),
    }
}

const MAX_OUTPUT_FILES: usize = 8;

#[cfg(unix)]
async fn set_file_mode(p: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).await
}

#[cfg(not(unix))]
async fn set_file_mode(_: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
async fn set_modes(in_dir: &std::path::Path, out_dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // The container runs as uid 65534: it reads /in and must write /out.
    tokio::fs::set_permissions(in_dir, std::fs::Permissions::from_mode(0o755)).await?;
    tokio::fs::set_permissions(
        in_dir.join("params.json"),
        std::fs::Permissions::from_mode(0o644),
    )
    .await?;
    tokio::fs::set_permissions(out_dir, std::fs::Permissions::from_mode(0o777)).await
}

#[cfg(not(unix))]
async fn set_modes(_: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}
