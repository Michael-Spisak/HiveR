//! Copy the code registry into the `job_types` table. Existing rows keep what an admin set.

use hiver_core::job::types::registry;
use sqlx::PgPool;

pub async fn sync(pool: &PgPool) -> Result<(), sqlx::Error> {
    for d in registry().all() {
        sqlx::query(
            "INSERT INTO job_types (name, timeout_secs, mem_mb, cpu_millis, slots, max_attempts, image) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (name) DO UPDATE SET image = COALESCE(job_types.image, EXCLUDED.image)",
        )
        .bind(d.name)
        .bind(d.defaults.timeout_secs)
        .bind(d.defaults.mem_mb)
        .bind(d.defaults.cpu_millis)
        .bind(d.defaults.slots)
        .bind(d.defaults.max_attempts)
        .bind(d.image)
        .execute(pool)
        .await?;
    }
    Ok(())
}
