//! The singleton periodic tasks, run by whichever worker holds the leader lease (`leader`): queuing the monthly
//! Peppol Reporting, the retention purge, the sandbox cleanup, refreshing cached revocation answers before they expire, comparing
//! our registrations with the SML's DNS, and housekeeping of the shared tables. Each task runs at most once per period: the run is recorded in the
//! transaction that checks the lease (fencing), so a worker that lost the lease (paused, partitioned) cannot run
//! a period again when it wakes up, and a new leader does not repeat a period the old one finished.

use std::time::Duration;

use tokio::time::Instant;

use crate::AppState;

pub const LEASE: &str = "periodic";

/// A periodic task: its name and how its periods are cut.
pub struct Task {
    pub name: &'static str,
    /// Period length in seconds; the period's key is the Unix time divided by it (daily tasks: the date).
    pub every: u64,
}

pub const TASKS: [Task; 7] = [
    Task { name: "peppol_reporting", every: 86_400 },
    Task { name: "retention_purge", every: 6 * 3600 },
    Task { name: "revocation_refresh", every: 300 },
    Task { name: "housekeeping", every: 3600 },
    Task { name: "partitions", every: 3600 },
    Task { name: "sandbox_cleanup", every: 3600 },
    // The last: it may take minutes.
    Task { name: "sml_check", every: 86_400 },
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
    let mut recorded = false;
    run_task_in(st, task, token, now, &mut recorded).await
}

/// Like [`run_task`], setting `*recorded = true` only while post-commit work for a newly recorded period is
/// running (cleared once it finishes or unrecords itself), so cancelling a later tick never deletes an earlier
/// completed run.
async fn run_task_in(st: &AppState, task: &Task, token: i64, now: u64, recorded: &mut bool) -> Result<bool, String> {
    let e = |e: sqlx::Error| e.to_string();
    let period = period(task, now);
    let mut tx = st.db.begin().await.map_err(e)?;
    if !crate::leader::begin_run(&mut tx, LEASE, &st.instance, token, task.name, &period).await.map_err(e)? {
        return Ok(false);
    }
    // Work that fits in the transaction is done in it (exactly once); the rest right after committing (once
    // at most, and harmless to repeat or skip). Mark ownership before awaiting COMMIT so cancellation while the
    // commit acknowledgement is in flight still unrecords an unfinished run (DELETE scoped by token is a no-op
    // if the commit rolled back).
    if task.name == "peppol_reporting" {
        crate::peppol_reporting::schedule_in(&mut tx, &st.cfg.peppol_reporting_receiver).await.map_err(e)?;
    } else {
        *recorded = true;
    }
    tx.commit().await.map_err(e)?;
    crate::metrics::inc(&st.metrics.singleton_runs);
    let work = async {
        match task.name {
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
            "sml_check" => crate::sml::check(st).await,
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
                    sqlx::query("DELETE FROM singleton_runs WHERE at < now() - interval '90 days'")
                        .execute(&st.db)
                        .await?;
                    crate::audit::seal(st).await
                }
                .await
            }
            _ => Ok(()),
        }
    };
    // (One that crashes has failed like any other: its period runs again, and the tasks behind it go on.)
    let done = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(work)).await;
    let done: Result<(), sqlx::Error> = done.unwrap_or_else(|_| Err(sqlx::Error::Protocol("it crashed".into())));
    if let Err(err) = done {
        tracing::error!(task = task.name, period, error = %err, "periodic task failed; it runs again at the next tick");
        unrecord(st, task, token, &period).await.map_err(e)?;
        *recorded = false;
        return Ok(false);
    }
    *recorded = false;
    tracing::info!(task = task.name, period, "periodic task ran");
    Ok(true)
}

/// The longest a periodic task may run: they work in batches, and what is left is for the next run.
const TASK_MAX: Duration = Duration::from_secs(3600);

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

/// Runs `task` while the lease keeps being renewed every third of its length, counted from the term's last
/// renewal (`renewed`, kept across tasks: a run of short tasks renews as one long one would). The renewal runs
/// beside the task, never instead of it: the task may hold the lease row (`leader::begin_run`) until it commits.
/// None when the lease was lost meanwhile, expired while a renewal hung, or `stop` came: the task is cancelled
/// there (an open transaction rolls back), so a stale leader does not go on with unfenced work (deleting objects,
/// partition DDL) while another leader starts, and a stopping one hands the lease back at once.
async fn leading(
    st: &AppState,
    task: &Task,
    token: i64,
    now: u64,
    ttl: Duration,
    renewed: &mut Instant,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    recorded: &mut bool,
) -> Option<Result<bool, String>> {
    let work = run_task_in(st, task, token, now, recorded);
    tokio::pin!(work);
    // Its statement may wait for a database host that is gone, while the lease is renewed at the next one.
    let too_long = tokio::time::sleep(TASK_MAX);
    tokio::pin!(too_long);
    let mut due = *renewed + ttl / 3;
    loop {
        let deadline = *renewed + ttl;
        let renew = async move {
            tokio::time::sleep_until(due).await;
            let at = Instant::now();
            (at, crate::leader::acquire(&st.db, LEASE, &st.instance, ttl).await)
        };
        tokio::pin!(renew);
        tokio::select! {
            biased;
            Ok(_) = stop.wait_for(|stopping| *stopping) => return None,
            // Hard bound: prioritize stop and lease deadline before polling work so an executor pause across
            // expiry or a hung renewal query never lets unfenced work continue past the lease TTL.
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!("leader lease expired before renewal finished");
                return None;
            }
            _ = &mut too_long => {
                tracing::warn!(task = task.name, "a periodic task did not end; leadership given up");
                return None;
            }
            r = &mut work => return Some(r),
            (at, r) = &mut renew => match r {
                Ok(Some(t)) if t == token => {
                    *renewed = at;
                    due = at + ttl / 3;
                }
                Ok(_) => return None,
                // The lease may still hold: until it would have expired.
                Err(e) if renewed.elapsed() < ttl => {
                    tracing::warn!(error = %e, "leader lease renewal");
                    due = Instant::now() + ttl / 10;
                }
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
    // When the last attempt to take or renew the lease started: the lease runs `ttl` from then at most.
    let mut renewed = Instant::now();
    while !*stop.borrow() {
        let attempt = Instant::now();
        let acquired = if held.is_some() {
            tokio::select! {
                biased;
                Ok(_) = stop.wait_for(|stopping| *stopping) => None,
                _ = tokio::time::sleep_until(renewed + ttl) => {
                    tracing::warn!("leader lease expired before renewal finished");
                    held = None;
                    st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
                    None
                }
                r = crate::leader::acquire(&st.db, LEASE, &st.instance, ttl) => Some(r),
            }
        } else {
            tokio::select! {
                biased;
                Ok(_) = stop.wait_for(|stopping| *stopping) => None,
                r = crate::answered(ttl, crate::leader::acquire(&st.db, LEASE, &st.instance, ttl)) => Some(r),
            }
        };
        match acquired {
            Some(Ok(Some(token))) => {
                renewed = attempt;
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
                    let mut recorded = false;
                    match leading(&st, task, token, now, ttl, &mut renewed, &mut stop, &mut recorded).await {
                        Some(Ok(_)) => {}
                        Some(Err(e)) => tracing::error!(task = task.name, error = %e, "periodic task"),
                        None => {
                            if *stop.borrow() {
                                tracing::info!(task = task.name, "stopping; task cancelled");
                            } else {
                                tracing::warn!(task = task.name, "leader lease lost during a task; task cancelled");
                                held = None;
                                st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
                            }
                            if recorded {
                                let bound = (ttl / 3).max(Duration::from_millis(200)).min(Duration::from_secs(5));
                                let _ =
                                    tokio::time::timeout(bound, unrecord(&st, task, token, &period(task, now))).await;
                            }
                            break;
                        }
                    }
                }
            }
            Some(Ok(None)) => {
                if held.take().is_some() {
                    tracing::warn!("leader lease lost");
                }
                st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
            }
            Some(Err(e)) => {
                tracing::warn!(error = %e, "leader lease");
                if held.is_some() && renewed.elapsed() >= ttl {
                    tracing::warn!("leader lease not renewed for a whole lease");
                    held = None;
                    st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
                }
            }
            None => {}
        }
        if *stop.borrow() {
            break;
        }
        // While leading, a third of the lease after the last renewal (capped at the lease deadline so
        // leadership clears immediately at expiry); never at once (a database that does not answer is not asked in
        // a loop).
        let next = match held {
            Some(_) => (renewed + ttl / 3).max(Instant::now() + ttl / 10).min(renewed + ttl),
            None => Instant::now() + ttl / 3,
        };
        tokio::select! {
            biased;
            _ = stop.changed() => {}
            _ = tokio::time::sleep_until(next) => {
                if held.is_some() && Instant::now() >= renewed + ttl {
                    tracing::warn!("leader lease expired");
                    held = None;
                    st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
    }
    if let Some(token) = held {
        let released = crate::leader::release(&st.db, LEASE, &st.instance, token);
        let released = tokio::time::timeout(Duration::from_secs(5), released).await;
        st.metrics.is_leader.store(0, std::sync::atomic::Ordering::Relaxed);
        match released {
            Ok(Ok(true)) => tracing::info!("leader lease handed back"),
            _ => tracing::warn!("leader lease not handed back: the next leader takes over once it has expired"),
        }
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
