//! Docker sandbox. Fixed flags, built in code. Job input never reaches argv or env.

use std::{collections::HashMap, path::Path, time::Duration};

use bollard::{
    Docker,
    models::{ContainerCreateBody, HostConfig},
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectImageOptions,
        ListContainersOptionsBuilder, LogsOptionsBuilder, RemoveContainerOptionsBuilder,
        WaitContainerOptionsBuilder,
    },
};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Label on every job container. Used to find leftovers after an agent crash.
pub const JOB_LABEL: &str = "hiver.job";
/// Which agent started a container. Orphan cleanup only touches the caller's own.
pub const OWNER_LABEL: &str = "hiver.owner";
const LOG_TAIL_BYTES: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("image is not pinned by digest: {0}")]
    UnpinnedImage(String),
    #[error("docker: {0}")]
    Docker(#[from] bollard::errors::Error),
}

#[derive(Debug)]
pub struct RunSpec<'a> {
    pub job_id: Uuid,
    pub attempt: i32,
    pub image: &'a str,
    pub in_dir: &'a Path,
    pub out_dir: &'a Path,
    pub mem_mb: i64,
    pub cpu_millis: i64,
    pub timeout: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Exited {
        code: i64,
        oom: bool,
        log_tail: String,
    },
    TimedOut,
    /// The caller asked to stop it (lost lease, cancel, drain, shutdown).
    Killed,
}

/// Only images pinned by content are allowed: `name@sha256:<64 hex>` or an image id `sha256:<64 hex>`.
pub fn is_pinned(image: &str) -> bool {
    let digest = image
        .rsplit_once("@sha256:")
        .map(|(_, d)| d)
        .or_else(|| image.strip_prefix("sha256:"));
    digest.is_some_and(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Clone)]
pub struct Sandbox {
    docker: Docker,
    owner: String,
}

impl Sandbox {
    pub fn connect(owner: &str) -> Result<Self, SandboxError> {
        Ok(Self {
            docker: Docker::connect_with_local_defaults()?,
            owner: owner.to_owned(),
        })
    }

    pub fn name_for(job_id: Uuid, attempt: i32) -> String {
        format!("hiver-job-{job_id}-{attempt}")
    }

    /// Run one job to the end. The container is always removed.
    pub async fn run(
        &self,
        spec: &RunSpec<'_>,
        stop: &CancellationToken,
    ) -> Result<RunOutcome, SandboxError> {
        if !is_pinned(spec.image) {
            return Err(SandboxError::UnpinnedImage(spec.image.to_owned()));
        }
        tokio::select! {
            r = self.ensure_image(spec.image) => r?,
            () = stop.cancelled() => return Ok(RunOutcome::Killed),
        }
        let name = Self::name_for(spec.job_id, spec.attempt);
        let mem = spec.mem_mb * 1024 * 1024;
        let host = HostConfig {
            binds: Some(vec![
                format!("{}:/in:ro", spec.in_dir.display()),
                format!("{}:/out:rw", spec.out_dir.display()),
            ]),
            readonly_rootfs: Some(true),
            network_mode: Some("none".into()),
            cap_drop: Some(vec!["ALL".into()]),
            security_opt: Some(vec!["no-new-privileges".into()]),
            pids_limit: Some(256),
            memory: Some(mem),
            memory_swap: Some(mem), // no swap
            nano_cpus: Some(spec.cpu_millis * 1_000_000),
            // Counts against the memory limit, and nothing of a job survives on the host disk.
            tmpfs: Some(HashMap::from([(
                "/tmp".to_owned(),
                format!("rw,noexec,nosuid,size={}m", (spec.mem_mb / 2).max(256)),
            )])),
            ..Default::default()
        };
        let body = ContainerCreateBody {
            image: Some(spec.image.to_owned()),
            user: Some("65534:65534".into()),
            network_disabled: Some(true),
            labels: Some(HashMap::from([
                (JOB_LABEL.to_owned(), spec.job_id.to_string()),
                (OWNER_LABEL.to_owned(), self.owner.clone()),
            ])),
            host_config: Some(host),
            ..Default::default()
        };
        self.docker
            .create_container(
                Some(CreateContainerOptionsBuilder::default().name(&name).build()),
                body,
            )
            .await?;

        let result = self.start_and_wait(&name, spec.timeout, stop).await;
        // Always clean up, whatever happened.
        let _ = self
            .docker
            .remove_container(
                &name,
                Some(RemoveContainerOptionsBuilder::default().force(true).build()),
            )
            .await;
        result
    }

    /// Pull a registry image that is not on this machine yet. The digest pins what arrives.
    /// A bare image id (`sha256:...`) is a local build and cannot be pulled.
    async fn ensure_image(&self, image: &str) -> Result<(), SandboxError> {
        if !image.contains("@sha256:")
            || self
                .docker
                .inspect_image(image, None::<InspectImageOptions>)
                .await
                .is_ok()
        {
            return Ok(());
        }
        let opts = CreateImageOptionsBuilder::default()
            .from_image(image)
            .build();
        let mut pull = self.docker.create_image(Some(opts), None, None);
        while let Some(step) = pull.next().await {
            step?;
        }
        Ok(())
    }

    async fn start_and_wait(
        &self,
        name: &str,
        timeout: Duration,
        stop: &CancellationToken,
    ) -> Result<RunOutcome, SandboxError> {
        self.docker.start_container(name, None).await?;

        let wait_opts = WaitContainerOptionsBuilder::default()
            .condition("not-running")
            .build();
        let mut wait = Box::pin(self.docker.wait_container(name, Some(wait_opts)));

        let code = tokio::select! {
            r = wait.next() => match r {
                Some(Ok(w)) => w.status_code,
                Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. })) => code,
                Some(Err(e)) => return Err(e.into()),
                None => -1,
            },
            () = tokio::time::sleep(timeout) => {
                let _ = self.docker.kill_container(name, None).await;
                return Ok(RunOutcome::TimedOut);
            }
            () = stop.cancelled() => {
                let _ = self.docker.kill_container(name, None).await;
                return Ok(RunOutcome::Killed);
            }
        };

        let oom = self
            .docker
            .inspect_container(name, None)
            .await
            .ok()
            .and_then(|i| i.state)
            .and_then(|s| s.oom_killed)
            .unwrap_or(false);
        Ok(RunOutcome::Exited {
            code,
            oom,
            log_tail: self.log_tail(name).await,
        })
    }

    async fn log_tail(&self, name: &str) -> String {
        let opts = LogsOptionsBuilder::default()
            .stdout(true)
            .stderr(true)
            .tail("40")
            .build();
        let mut stream = self.docker.logs(name, Some(opts));
        let mut buf = Vec::new();
        while let Some(Ok(chunk)) = stream.next().await {
            buf.extend_from_slice(&chunk.into_bytes());
            if buf.len() > 64 * 1024 {
                break;
            }
        }
        let start = buf.len().saturating_sub(LOG_TAIL_BYTES);
        String::from_utf8_lossy(&buf[start..]).into_owned()
    }

    /// Remove job containers left by a crashed agent. Returns how many were removed.
    pub async fn remove_orphans(&self) -> Result<usize, SandboxError> {
        let owner = format!("{OWNER_LABEL}={}", self.owner);
        let filters = HashMap::from([("label", vec![JOB_LABEL, owner.as_str()])]);
        let list = self
            .docker
            .list_containers(Some(
                ListContainersOptionsBuilder::default()
                    .all(true)
                    .filters(&filters)
                    .build(),
            ))
            .await?;
        let mut n = 0;
        for c in list {
            if let Some(id) = c.id {
                let opts = RemoveContainerOptionsBuilder::default().force(true).build();
                if self.docker.remove_container(&id, Some(opts)).await.is_ok() {
                    n += 1;
                }
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_images() {
        let h = "a".repeat(64);
        assert!(is_pinned(&format!("sha256:{h}")));
        assert!(is_pinned(&format!("ghcr.io/me/pdf@sha256:{h}")));
        assert!(!is_pinned("alpine:3"));
        assert!(!is_pinned("alpine@sha256:abc"));
        assert!(!is_pinned(&format!("sha256:{}", "g".repeat(64))));
        assert!(!is_pinned("alpine:latest@sha256"));
    }
}
