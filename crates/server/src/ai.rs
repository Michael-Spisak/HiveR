//! Model catalog queries and the fit check for a (model, node) pair.

use hiver_core::fit::{self, Fit, ModelSpec, NodeCaps};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ModelRow {
    pub id: Uuid,
    pub name: String,
    pub kind: String,
    pub file_url: String,
    pub sha256: Vec<u8>,
    pub size_bytes: i64,
    pub n_layers: i32,
    pub kv_bytes_per_token: i64,
    pub default_ctx: i32,
    pub compute_buffer_mb: i32,
    pub license: String,
    pub enabled: bool,
}

#[macro_export]
macro_rules! model_cols {
    () => {
        "id, name, kind, file_url, sha256, size_bytes, n_layers, kv_bytes_per_token, default_ctx, compute_buffer_mb, license, enabled"
    };
}

impl ModelRow {
    pub fn spec(&self) -> ModelSpec {
        ModelSpec {
            size_bytes: u64::try_from(self.size_bytes).unwrap_or(0),
            n_layers: u32::try_from(self.n_layers).unwrap_or(1),
            kv_bytes_per_token: u64::try_from(self.kv_bytes_per_token).unwrap_or(0),
            compute_buffer_mb: u32::try_from(self.compute_buffer_mb).unwrap_or(0),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FitError {
    #[error("unknown node")]
    NoNode,
    #[error("node has not reported memory yet")]
    NoMetrics,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// RAM one placement takes, without the margin (the margin is counted once per fit).
fn placement_ram_mb(m: &ModelRow, ctx: i32, gpu_layers: i32) -> i64 {
    let spec = m.spec();
    let layers = f64::from(spec.n_layers.max(1));
    let size_mb = spec.size_bytes as f64 / 1_048_576.0;
    let cpu = size_mb - f64::from(gpu_layers.max(0)).min(layers) * size_mb / layers;
    let kv = spec.kv_bytes_per_token as f64 * f64::from(ctx.max(0)) / 1_048_576.0;
    (cpu + kv).ceil() as i64 + i64::from(spec.compute_buffer_mb)
}

/// Fit of `model` on `node` with context `ctx`, counting what is already placed there.
pub async fn fit_for(
    pool: &PgPool,
    model: &ModelRow,
    node_id: Uuid,
    ctx: i32,
) -> Result<Fit, FitError> {
    let node: Option<(Option<i32>, Option<i32>, Option<i64>)> =
        sqlx::query_as("SELECT ram_free_mb, vram_free_mb, disk_free_mb FROM nodes WHERE id = $1 AND revoked_at IS NULL")
            .bind(node_id)
            .fetch_optional(pool)
            .await?;
    let (ram, vram, disk) = node.ok_or(FitError::NoNode)?;
    let ram = ram.ok_or(FitError::NoMetrics)?;

    let (workers,): (i64,) = sqlx::query_as(
        "SELECT COALESCE(sum(t.mem_mb), 0)::bigint FROM jobs j JOIN job_types t ON t.name = j.job_type \
         WHERE j.node_id = $1 AND j.state = 'RUNNING'",
    )
    .bind(node_id)
    .fetch_one(pool)
    .await?;

    let others: Vec<(ModelRow, i32, i32)> = {
        #[derive(sqlx::FromRow)]
        struct PlRow {
            #[sqlx(flatten)]
            m: ModelRow,
            ctx_size: i32,
            gpu_layers: i32,
        }
        let rows: Vec<PlRow> = sqlx::query_as(
            "SELECT m.id, m.name, m.kind, m.file_url, m.sha256, m.size_bytes, m.n_layers, m.kv_bytes_per_token, m.default_ctx, \
                    m.compute_buffer_mb, m.license, m.enabled, p.ctx_size, p.gpu_layers \
             FROM model_placements p JOIN models m ON m.id = p.model_id WHERE p.node_id = $1 AND p.model_id <> $2",
        )
        .bind(node_id)
        .bind(model.id)
        .fetch_all(pool)
        .await?;
        rows.into_iter()
            .map(|r| (r.m, r.ctx_size, r.gpu_layers))
            .collect()
    };
    let other_models_mb = others
        .iter()
        .map(|(m, c, g)| placement_ram_mb(m, *c, *g))
        .sum();

    let (present,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM model_placements WHERE node_id = $1 AND model_id = $2)",
    )
    .bind(node_id)
    .bind(model.id)
    .fetch_one(pool)
    .await?;

    let caps = NodeCaps {
        ram_free_mb: i64::from(ram),
        vram_free_mb: vram.map(i64::from),
        disk_free_mb: disk.unwrap_or(0),
        reserved_workers_mb: workers,
        other_models_mb,
        file_present: present,
    };
    Ok(fit::estimate(
        &model.spec(),
        u32::try_from(ctx).unwrap_or(4096),
        &caps,
    ))
}
