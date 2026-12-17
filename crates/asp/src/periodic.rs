//! The singleton periodic tasks, run by whichever worker holds the leader lease (`leader`): queuing the monthly
//! Peppol Reporting, the retention purge, the sandbox cleanup, refreshing cached revocation answers before they expire, and
//! housekeeping of the shared tables. Each task runs at most once per period: the run is recorded in the
//! transaction that checks the lease (fencing), so a worker that lost the lease (paused, partitioned) cannot run
//! a period again when it wakes up, and a new leader does not repeat a period the old one finished.

use std::time::Duration;

use crate::AppState;

pub const LEASE: &str = "periodic";

/// A periodic task: its name and how its periods are cut.
pub struct Task {
    pub name: &'static str,
    /// Period length in seconds; the period's key is the Unix time divided by it (daily tasks: the date).
    pub every: u64,
}

pub const TASKS: [Task; 6] = [
    Task { name: "peppol_reporting", every: 86_400 },
    Task { name: "retention_purge", every: 6 * 3600 },
    Task { name: "revocation_refresh", every: 300 },
    Task { name: "housekeeping", every: 3600 },
    Task { name: "partitions", every: 3600 },
    Task { name: "sandbox_cleanup", every: 3600 },
];

pub fn period(task: &Task, now: u64) -> String {
    if task.every == 86_400 {
        let d = time::OffsetDateTime::from_unix_timestamp(now as i64).map(|t| t.date()).unwrap_or(time::Date::MIN);
        return d.to_string();
    }
    (now / task.every).to_string()
}

/// Runs the task's period if this holder still leads with `token` and the period has not run; true if it ran.
/// Work that fails after the period was recorded clears the record, so the period runs again at the next tick.
pub async fn run_task(st: &AppState, task: &Task, token: i64, now: u64) -> Result<bool, String> {
    let e = |e: sqlx::Error| e.to_string();
    let period = period(task, now);
    let mut tx = st.db.begin().await.map_err(e)?;
    if !crate::leader::begin_run(&mut tx, LEASE, &st.instance, token, task.name, &period).await.map_err(e)? {
        return Ok(false);
    }
    // Work that fits in the transaction is done in it (exactly once); the rest right after committing (once
    // at most, and harmless to repeat or skip).
    if task.name == "peppol_reporting" {
        crate::peppol_reporting::schedule_in(&mut tx).await.map_err(e)?;
    }
    tx.commit().await.map_err(e)?;
    crate::metrics::inc(&st.metrics.singleton_runs);
    let done: Result<(), sqlx::Error> = match task.name {
        "peppol_reporting" => {
            st.wake.notify_one();
            Ok(())
        }
        "retention_purge" => crate::archive::purge_expired(st).await.map(|n| {
            if n > 0 {
                tracing::info!(n, "expired documents purged")
            }
        }),
        "sandbox_cleanup" => crate::sandbox::cleanup(st).await.map(|n| {
            if n > 0 {
                tracing::info!(n, "expired sandbox documents removed")
            }
        }),
        "revocation_refresh" => crate::revocation::refresh_due(st).await.map(|n| {
            if n > 0 {
                tracing::info!(n, "revocation answers refreshed")
            }
        }),
        "partitions" => {
            async {
                let created = crate::partitions::ensure(&st.db).await?;
                let moved = crate::partitions::move_finished_jobs(&st.db).await?;
                tracing::info!(?created, moved, "partitions ahead; finished jobs moved to history");
                Ok(())
            }
            .await
        }
        "housekeeping" => {
            async {
                crate::cache::Cache::purge_expired(&st.db).await?;
                crate::limits::purge_expired(st).await?;
                sqlx::query("DELETE FROM singleton_runs WHERE at < now() - interval '90 days'").execute(&st.db).await?;
                Ok(())
            }
            .await
        }
        _ => Ok(()),
    };
    if let Err(err) = done {
        tracing::error!(task = task.name, period, error = %err, "periodic task failed; it runs again at the next tick");
        unrecord(st, task, token, &period).await.map_err(e)?;
        return Ok(false);
    }
    tracing::info!(task = task.name, period, "periodic task ran");
    Ok(true)
}

/// Clears this term's record of a period whose work did not finish, so the period runs again (here or under the
/// next leader).
async fn unrecord(st: &AppState, task: &Task, token: i64, period: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM singleton_runs WHERE task = $1 AND period = $2 AND token = $3")
        .bind(task.name)
        .bind(period)
        .bind(token)
        .execute(&st.db)
        .await
        .map(|_| ())
}

/// Runs `task` while renewing the lease every third of its length (a purge or a slow revocation fetch can outlast
/// the lease). None when the lease was lost meanwhile: the task is cancelled there (an open transaction rolls
/// back), so a stale leader does not go on with unfenced work (deleting objects, partition DDL) while another
/// leader starts.
async fn leading(st: &AppState, task: &Task, token: i64, now: u64, ttl: Duration) -> Option<Result<bool, String>> {
    let work = run_task(st, task, token, now);
    tokio::pin!(work);
    let mut renewed = tokio::time::Instant::now();
    loop {
        tokio::select! {
            r = &mut work => return Some(r),
            _ = tokio::time::sleep(ttl / 3) => match crate::leader::acquire(&st.db, LEASE, &st.instance, ttl).await {
                Ok(Some(t)) if t == token => renewed = tokio::time::Instant::now(),
                Ok(_) => return None,
                // The lease may still hold: until it would have expired.
                Err(e) if renewed.elapsed() < ttl => tracing::warn!(error = %e, "leader lease renewal"),
                Err(e) => {
                    tracing::warn!(error = %e, "leader lease not renewed for a whole lease");
                    return None;
                }
            },
        }
    }
}

/// Competes for the leader lease until `stop`; while leading, renews it every third of its length (during tasks
/// too) and runs the tasks whose period has not run yet. On stop the lease is handed back so another worker takes
/// over at once.
pub async fn leader(st: AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    let ttl = st.cfg.cluster.leader_lease;
    let mut held: Option<i64> = None;
    while !*stop.borrow() {
        match crate::leader::acquire(&st.db, LEASE, &st.instance, ttl).await {
            Ok(Some(token)) => {
                if held != Some(token) {
                    crate::metrics::inc(&st.metrics.leader_terms);
                    tracing::info!(token, instance = %st.instance, "leader lease taken");
                }
                held = Some(token);
                st.metrics.is_leader.store(1, std::sync::atomic::Ordering::Relaxed);
                let now = crate::now_secs();
                for task in &TASKS {
                    if *stop.borrow() {
                        break;
                    }
                    match leading(&st, task, token, now, ttl).await {
                        Some(Ok(_)) => {}
                        Some(Err(e)) => tracing::error!(task = task.name, error = %e, "periodic task"),
                        None => {
                            tracing::warn!(task = task.name, "leader lease lost during a task; task cancelled");
                            let _ = unrecord(&st, task, token, &period(task, now)).await;
                            held = None;
                            st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
            Ok(None) => {
                if held.take().is_some() {
                    tracing::warn!("leader lease lost");
                }
                st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) => tracing::warn!(error = %e, "leader lease"),
        }
        tokio::select! {
            _ = stop.changed() => {}
            _ = tokio::time::sleep(ttl / 3) => {}
        }
    }
    if let Some(token) = held {
        let _ = crate::leader::release(&st.db, LEASE, &st.instance, token).await;
        st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
        tracing::info!("leader lease handed back");
    }
}

/// How long a follower may wait before it takes over from a leader that died: one lease plus one renewal tick.
pub fn failover_bound(lease: Duration) -> Duration {
    lease + lease / 3
}

#[cfg(test)]
mod tests {
    #[test]
    fn periods() {
        let t = &super::TASKS[0];
        assert_eq!(super::period(t, 1_765_843_200), "2025-12-16");
        assert_eq!(super::period(&super::TASKS[2], 600), "2");
        assert_eq!(super::failover_bound(std::time::Duration::from_secs(30)).as_secs(), 40);
    }
}
