//! Copy the code registry into the `job_types` table. Existing rows keep their admin-tuned limits.

use hiver_core::job::types::registry;
use sqlx::PgPool;

pub async fn sync(pool: &PgPool) -> Result<(), sqlx::Error> {
    for d in registry().all() {
        sqlx::query(
            "INSERT INTO job_types (name, timeout_secs, mem_mb, cpu_millis, slots, max_attempts) \
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (name) DO NOTHING",
        )
        .bind(d.name)
        .bind(d.defaults.timeout_secs)
        .bind(d.defaults.mem_mb)
        .bind(d.defaults.cpu_millis)
        .bind(d.defaults.slots)
        .bind(d.defaults.max_attempts)
        .execute(pool)
        .await?;
    }
    Ok(())
}
