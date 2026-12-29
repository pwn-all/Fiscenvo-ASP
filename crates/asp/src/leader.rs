//! Leader election for the singleton periodic tasks (Peppol Reporting scheduling, retention purge, revocation
//! refresh, housekeeping), run inside the workers instead of a separate process. The lease is a row: the
//! holder renews it; when it stops renewing (crash, partition, shutdown) another worker takes it over after it
//! expires, and the row's `token` grows. Each run of a task for a period is recorded in the same transaction
//! that checks the holder still has the lease with that token (`FOR SHARE`, so a takeover waits for the
//! transaction): a stale leader can neither run a period again nor act after it lost the lease. No session
//! state (advisory locks) is used, so this works through a transaction-pooling PgBouncer.

use std::time::Duration;

use sqlx::PgPool;

/// Takes or renews the lease `name` for `holder`; returns the fencing token while `holder` has it.
pub async fn acquire(db: &PgPool, name: &str, holder: &str, ttl: Duration) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO leader_leases AS l (name, holder, token, expires_at) VALUES ($1, $2, 1, now() + make_interval(secs => $3))
         ON CONFLICT (name) DO UPDATE SET
           token = CASE WHEN l.holder = EXCLUDED.holder AND l.expires_at > now() THEN l.token ELSE l.token + 1 END,
           holder = EXCLUDED.holder, expires_at = EXCLUDED.expires_at
         WHERE l.holder = EXCLUDED.holder OR l.expires_at <= now()
         RETURNING token",
    )
    .bind(name)
    .bind(holder)
    .bind(ttl.as_secs_f64())
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| r.0))
}

/// Gives the lease up at once (on shutdown), so another worker need not wait for it to expire. False: somebody else has it.
pub async fn release(db: &PgPool, name: &str, holder: &str, token: i64) -> Result<bool, sqlx::Error> {
    let r = sqlx::query("UPDATE leader_leases SET expires_at = now() WHERE name = $1 AND holder = $2 AND token = $3")
        .bind(name)
        .bind(holder)
        .bind(token)
        .execute(db)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// Starts the run of `task` for `period` in `tx` when `holder` still has lease `name` with `token` and the
/// period has not run yet; false otherwise. The caller does the work in the same transaction (or right after
/// committing, for work that cannot be in a transaction and is harmless to skip once).
pub async fn begin_run(
    tx: &mut sqlx::PgConnection,
    name: &str,
    holder: &str,
    token: i64,
    task: &str,
    period: &str,
) -> Result<bool, sqlx::Error> {
    let current: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM leader_leases WHERE name = $1 AND holder = $2 AND token = $3 AND expires_at > now() FOR SHARE",
    )
    .bind(name)
    .bind(holder)
    .bind(token)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none() {
        return Ok(false);
    }
    let fresh = sqlx::query(
        "INSERT INTO singleton_runs (task, period, holder, token) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(task)
    .bind(period)
    .bind(holder)
    .bind(token)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(fresh == 1)
}
