//! Monthly range partitions of the append-only tables (migration 0005): created ahead, dropped whole once past
//! retention. Run by the leader (`periodic`, task "partitions") and by `fiscenvo-asp migrate`.
//!
//! DDL on a partitioned table needs a short exclusive lock on it; every statement here runs with a lock timeout,
//! so a long transaction elsewhere delays the maintenance (it is retried on the next run) instead of making
//! every insert queue up behind it.

use sqlx::PgPool;
use time::{Date, Month, OffsetDateTime};

/// Partitioned tables and their time column.
pub const TABLES: [(&str, &str); 4] = [
    ("document_events", "created_at"),
    ("transmissions", "at"),
    ("webhook_events", "created_at"),
    ("job_history", "done_at"),
];

/// Months created beyond the current one. The leader runs hourly, so a stopped leader has three months to come back
/// before inserts would find no partition (`asp_partitions_ahead_days` shows the margin).
pub const AHEAD_MONTHS: u8 = 3;

/// Finished jobs stay in the queue table this long (the window of `asp_jobs_dead`), then move to `job_history`.
pub const JOB_HISTORY_AFTER_DAYS: i32 = 7;

/// Everybody else waits behind a statement that waits for its lock. The leader tries again every few seconds while a long read
/// keeps the lock, so each try has to be short.
const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '500ms'";

fn month_start(d: Date) -> Date {
    d.replace_day(1).expect("day 1 exists")
}

fn next_month(d: Date) -> Date {
    let (y, m) =
        if d.month() == Month::December { (d.year() + 1, Month::January) } else { (d.year(), d.month().next()) };
    Date::from_calendar_date(y, m, 1).expect("day 1 exists")
}

fn bound(d: Date) -> String {
    format!("{d} 00:00:00+00")
}

/// Creates the missing monthly partitions from the newest existing one up to [`AHEAD_MONTHS`] after the current
/// month; returns their names. A table that is locked does not keep the others from theirs; it is the error in the end.
pub async fn ensure(db: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    ensure_at(db, OffsetDateTime::now_utc()).await
}

pub async fn ensure_at(db: &PgPool, now: OffsetDateTime) -> Result<Vec<String>, sqlx::Error> {
    let mut horizon = month_start(now.date());
    for _ in 0..=AHEAD_MONTHS {
        horizon = next_month(horizon);
    }
    let mut created = Vec::new();
    let mut failed = None;
    for (table, _) in TABLES {
        if let Err(e) = ensure_table(db, table, now, horizon, &mut created).await {
            failed.get_or_insert(e);
        }
    }
    failed.map_or(Ok(created), Err)
}

async fn ensure_table(
    db: &PgPool,
    table: &str,
    now: OffsetDateTime,
    horizon: Date,
    created: &mut Vec<String>,
) -> Result<(), sqlx::Error> {
    let newest: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT max(upper_bound) FROM asp_partitions WHERE parent = $1")
            .bind(table)
            .fetch_one(db)
            .await?;
    let mut from = newest.map(|t| t.to_offset(time::UtcOffset::UTC).date()).unwrap_or(month_start(now.date()));
    while from < horizon {
        let to = next_month(from);
        let name = format!("{table}_p{:04}{:02}", from.year(), from.month() as u8);
        let mut tx = db.begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        // Names and bounds come from the constants above and the calendar, never from input.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE IF NOT EXISTS {name} PARTITION OF {table} FOR VALUES FROM ('{}') TO ('{}')",
            bound(from),
            bound(to)
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        created.push(name);
        from = to;
    }
    Ok(())
}

/// Retention of each partitioned table: documents' records as long as the documents (`RETENTION_YEARS`),
/// operational records `RETENTION_OPERATIONAL_DAYS`.
pub fn keep_days(table: &str, retention_years: u32, operational_days: u32) -> i64 {
    match table {
        // The same arithmetic as a document's retain_until (366 days a year).
        "document_events" | "transmissions" => 366 * retention_years as i64,
        _ => operational_days as i64,
    }
}

/// Drops the partitions wholly past retention; returns their names. Document events and transmissions (the
/// documents' records) only with `records` (PURGE_EXPIRED); webhook events and job history always. A month of
/// document events is dropped only when none of its documents is left (documents are purged by their own
/// retention date first), so an event outlives its document by at most a month and never the other way round.
pub async fn drop_expired(
    db: &PgPool,
    retention_years: u32,
    operational_days: u32,
    records: bool,
) -> Result<Vec<String>, sqlx::Error> {
    let mut dropped = Vec::new();
    for (table, _) in TABLES {
        if !records && matches!(table, "document_events" | "transmissions") {
            continue;
        }
        let days = keep_days(table, retention_years, operational_days);
        let due: Vec<String> = sqlx::query_scalar(
            "SELECT partition FROM asp_partitions WHERE parent = $1 AND upper_bound <= now() - make_interval(days => $2)
             ORDER BY upper_bound",
        )
        .bind(table)
        .bind(days as i32)
        .fetch_all(db)
        .await?;
        for p in due {
            if table == "document_events" {
                let held: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT EXISTS (SELECT 1 FROM {p} e JOIN documents d ON d.id = e.document_id)"
                )))
                .fetch_one(db)
                .await?;
                if held {
                    tracing::info!(partition = %p, "kept: some of its documents are still retained");
                    continue;
                }
            }
            let mut tx = db.begin().await?;
            sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
            sqlx::query(sqlx::AssertSqlSafe(format!("ALTER TABLE {table} DETACH PARTITION {p}")))
                .execute(&mut *tx)
                .await?;
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {p}"))).execute(&mut *tx).await?;
            tx.commit().await?;
            dropped.push(p);
        }
    }
    Ok(dropped)
}

/// Moves jobs finished more than [`JOB_HISTORY_AFTER_DAYS`] ago from the queue to `job_history`, in batches;
/// returns how many moved. A job older than every partition left (its month was dropped past retention before it
/// moved, e.g. with RETENTION_OPERATIONAL_DAYS close to a week, or a leader down for a while) just goes: it would
/// fail the insert for ever, and its month's history is gone anyway.
pub async fn move_finished_jobs(db: &PgPool) -> Result<u64, sqlx::Error> {
    let mut moved = 0;
    loop {
        // Counted by what left the queue: a batch of jobs older than the history moves none of them.
        let (deleted, n): (i64, i64) = sqlx::query_as(
            "WITH done AS (
               DELETE FROM jobs WHERE id IN (
                 SELECT id FROM jobs WHERE done_at < now() - make_interval(days => $1) ORDER BY done_at LIMIT 5000)
               RETURNING id, kind, ref_id, client_id, priority, attempts, max_attempts, reclaims, last_error, traceparent,
                         run_at, created_at, done_at, peer_refused)
             , ins AS (
             INSERT INTO job_history (id, kind, ref_id, client_id, priority, attempts, max_attempts, reclaims, last_error,
                                      traceparent, run_at, created_at, done_at, peer_refused)
             SELECT * FROM done
             WHERE done_at >= (SELECT CASE WHEN bool_or(lower_bound IS NULL) THEN '-infinity'::timestamptz
                                           ELSE coalesce(min(lower_bound), 'infinity') END
                               FROM asp_partitions WHERE parent = 'job_history')
             RETURNING 1)
             SELECT (SELECT count(*) FROM done), (SELECT count(*) FROM ins)",
        )
        .bind(JOB_HISTORY_AFTER_DAYS)
        .fetch_one(db)
        .await?;
        moved += n as u64;
        if deleted < 5000 {
            return Ok(moved);
        }
    }
}

#[cfg(test)]
mod tests {
    use time::macros::date;

    #[test]
    fn months() {
        assert_eq!(super::next_month(date!(2026 - 12 - 01)), date!(2027 - 01 - 01));
        assert_eq!(super::next_month(date!(2027 - 01 - 01)), date!(2027 - 02 - 01));
        assert_eq!(super::month_start(date!(2026 - 02 - 28)), date!(2026 - 02 - 01));
        assert_eq!(super::bound(date!(2027 - 03 - 01)), "2027-03-01 00:00:00+00");
        assert_eq!(super::keep_days("transmissions", 5, 90), 1830);
        assert_eq!(super::keep_days("webhook_events", 5, 90), 90);
    }
}
