//! The job worker. Jobs live in PostgreSQL and any number of workers share them: a claim (`FOR UPDATE SKIP
//! LOCKED`) gives a job a lease — a fencing token and an expiry the worker's heartbeat keeps extending. A worker
//! that dies stops renewing; once the lease expires another worker takes the job over (at-least-once). Effects
//! are idempotent on the wire (stable AS4 MessageIds and SBDH ids, so a receiver drops a repeat) and recorded
//! only by the holder of the current lease, in the transaction that checks it and ends the job, so a document is
//! recorded as sent and reported exactly once whatever the number of workers, crashes and lost answers. Claims are fair: every
//! (priority, client) lane gets a share of each claim, so one client's flood does not starve the others.
//! Failures are retried with exponential backoff (30 s, an MLS 3 minutes, doubling to 6 h, with jitter) until the
//! kind's attempt budget is spent (a poison message stops there: its document gets its final failed state and the job
//! stays as a dead letter with its last error); status messages and reports to a tax authority are tried until they
//! arrive.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use peppol::mls::{self, Code, Issue, Mls};
use peppol::sbdh::{self, Header, Id};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::blob::unless_large;
use crate::corner5::{self, Authority};
use crate::directory::{self, untold};
use crate::failure::{self, Failure, Reason};
use crate::iras::Verdict;
use crate::national_smp::{self, Trouble};
use crate::pipeline::{self, Conn, correction, refused_at_the_door, report_absent, transition_in};
use crate::tdd;
use crate::transport::{self, SendError};
use crate::ubl;
use crate::{AppState, answered};

pub enum Outcome {
    Done,
    /// A failed attempt: another one after a wait that doubles each time.
    Retry(String),
    /// The same, because `who` does not answer or is busy: not before the time they ask for (`Retry-After`), and as soon as
    /// they answer another job ([`answers`]).
    Unanswered {
        who: String,
        why: String,
        after: Duration,
    },
    Fail(String),
    /// The same, for a reason that a document's client is told.
    FailFor(String, Failure),
    /// Not this worker's turn: run again after this long, no attempt counted.
    Defer(Duration),
    /// The same, in this line, because the receiver has as many of our messages in hand as it may (`limits::Lines`). So it is
    /// known, and what the job waited for before is over.
    Busy(String),
    /// The other side answered properly: not yet. Run again after this long; a row of failures before it is over (the
    /// attempts start again), or what waits for weeks would fail of passing errors.
    NotYet(Duration),
    /// Another worker holds the job now (this worker's lease expired): record nothing.
    LeaseLost,
}

/// A key that this worker does not have yet (they are being rotated) is a retry; damaged data stays damaged.
impl From<crate::crypto::VaultError> for Outcome {
    fn from(e: crate::crypto::VaultError) -> Self {
        match e {
            crate::crypto::VaultError::UnknownKey => Outcome::Retry(e.to_string()),
            crate::crypto::VaultError::Damaged => Outcome::Fail(e.to_string()),
        }
    }
}

impl From<SendError> for Outcome {
    fn from(e: SendError) -> Self {
        match e {
            SendError::Transient(m) => Outcome::Retry(m),
            SendError::Silent { who, why } => Outcome::Unanswered { who, why, after: Duration::ZERO },
            SendError::Lapsed(why) => {
                Outcome::Unanswered { who: transport::CERTIFICATE.into(), why, after: Duration::ZERO }
            }
            SendError::Permanent(m) => Outcome::FailFor(m, Failure::receiver_unreachable()),
            SendError::Unregistered(m) | SendError::Unsupported(m) => {
                Outcome::FailFor(m, Failure::receiver_not_on_peppol())
            }
            SendError::Refused { why, said } => Outcome::FailFor(why, Failure::refused_by_access_point(said)),
            SendError::Busy(line) => Outcome::Busy(line),
            SendError::Duplicate(_) => Outcome::Fail(e.to_string()),
        }
    }
}

/// This worker has as many large documents in hand as it has room for ([`AppState::room`]): in some seconds, on any worker.
/// shortcut: every waiting job is taken up in vain each 5 to 10 s, have the claim look at the size when thousands wait at once.
fn no_room() -> Outcome {
    Outcome::Defer(Duration::from_millis(5000 + 20 * u64::from(crate::crypto::random_bytes::<1>()[0])))
}

/// A job that was queued so many seconds ago stands in line for its room.
const IN_LINE_AFTER: f64 = 60.0;

/// Room for a job's document ([`AppState::room`]), of `bytes` as its row says, or the job is put back. For a large one
/// that would go on for ever while smaller ones come that fit. So after a while it waits here, and gets all that is
/// given back from then on: one job of a worker at a time, the others are put back meanwhile.
pub(crate) async fn room(
    st: &AppState,
    job: &Job,
    bytes: Option<i32>,
) -> Result<tokio::sync::OwnedSemaphorePermit, Outcome> {
    let bytes = st.size_of(job.ref_id, bytes).await;
    if let Some(room) = st.room(bytes) {
        return Ok(room);
    }
    let line = (job.age > IN_LINE_AFTER).then(|| st.line.try_lock().ok()).flatten();
    if line.is_none() {
        return Err(no_room());
    }
    job.in_line.store(true, Ordering::Relaxed);
    let room = st.wait_for_room(bytes).await;
    job.in_line.store(false, Ordering::Relaxed);
    room.ok_or_else(no_room)
}

/// The lookup of a tax authority's corner 5 or of OpenPeppol, which exist: what the network does not show, or names wrongly,
/// passes.
pub(crate) fn unfound(e: SendError) -> Outcome {
    match e {
        SendError::Permanent(m) | SendError::Unregistered(m) | SendError::Unsupported(m) => Outcome::Retry(m),
        e => e.into(),
    }
}

/// What `post_with_preflight` hears of a dispatch that was to be recorded; false: the message is not wanted any more.
fn goes(recorded: Result<bool, sqlx::Error>) -> Result<(), transport::PostError> {
    match recorded {
        Ok(true) => Ok(()),
        Ok(false) => Err(transport::PostError::Aborted),
        Err(sqlx::Error::RowNotFound) => Err(transport::PostError::LeaseLost),
        Err(e) => {
            tracing::error!(error = %e, "job database error");
            Err(transport::PostError::Send(SendError::Transient("database unavailable".into())))
        }
    }
}

/// Reconciles an AS4 send result against durable acceptance (`peer_acceptances`) and refusal (`peer_refusals`)
/// markers for `key` (the transmission, as its MessageId is made).
/// * When `peer_acceptances` already holds a verified signed Receipt for `key`, that receipt and its metadata
///   take precedence over a subsequent signed EBMS:4001 DuplicateDetected or signed permanent error.
/// * A signed EBMS:4001 DuplicateDetected answer with no prior acceptance counts as delivered when the receiver
///   never refused it (our earlier attempt's receipt was lost on the way), and is final when it had refused it.
/// * Unknown (the database does not answer or stored acceptance cannot be opened): retried, never taken as
///   delivered or permanently failed.
pub(crate) async fn duplicate(
    st: &AppState,
    key: (Uuid, &str),
    r: Result<transport::Delivered, SendError>,
) -> Result<transport::Delivered, SendError> {
    match r {
        Err(SendError::Duplicate(mut d)) => {
            match transport::accepted(st, key).await {
                Ok(Some(accepted)) => return Ok(accepted),
                Ok(None) => {}
                Err(e) => {
                    tracing::error!(error = %e, "job database error");
                    return Err(SendError::Transient("database unavailable".into()));
                }
            }
            let refused: Result<bool, sqlx::Error> = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM peer_refusals WHERE ref_id = $1 AND transmission = $2)",
            )
            .bind(key.0)
            .bind(key.1)
            .fetch_one(&st.db)
            .await;
            match refused {
                Ok(false) => {
                    match transport::record_acceptance(st, key, &d).await {
                        Ok(accepted_at) => d.accepted_at = Some(accepted_at),
                        Err(e) => {
                            tracing::error!(error = %e, "job database error persisting duplicate acceptance");
                            return Err(SendError::Transient("database unavailable".into()));
                        }
                    }
                    Ok(*d)
                }
                Ok(true) => match transport::record_refusal(st, key, Uuid::new_v4()).await {
                    Ok(()) => Err(SendError::Refused {
                        why: "the receiving access point refused our earlier attempt and now refuses the repeat as a duplicate (EBMS:4001): it does not have the document; ask its operator".into(),
                        said: Reason::new(Some("EBMS:4001"), "it has refused this message before, and refuses its repeat"),
                    }),
                    Err(e) => {
                        tracing::error!(error = %e, "job database error");
                        Err(SendError::Transient("database unavailable".into()))
                    }
                },
                Err(e) => {
                    tracing::error!(error = %e, "job database error");
                    Err(SendError::Transient("database unavailable".into()))
                }
            }
        }
        Err(e @ (SendError::Permanent(_) | SendError::Refused { .. })) => match transport::accepted(st, key).await {
            Ok(Some(accepted)) => Ok(accepted),
            Ok(None) => Err(e),
            Err(e) => {
                tracing::error!(error = %e, "job database error");
                Err(SendError::Transient("database unavailable".into()))
            }
        },
        other => other,
    }
}

/// A database error: retried; the details stay in our log (they end up in events and webhooks otherwise).
/// A lost lease (see [`fence`]) is not an error.
pub(crate) fn db<E: std::fmt::Display + 'static>(e: E) -> Outcome {
    if let Some(sqlx::Error::RowNotFound) = (&e as &dyn std::any::Any).downcast_ref::<sqlx::Error>() {
        return Outcome::LeaseLost;
    }
    tracing::error!(error = %e, "job database error");
    Outcome::Retry("database unavailable".into())
}

fn backoff(kind: &str, attempt: i32) -> Duration {
    let base = shortest(kind, attempt);
    let jitter = u64::from(crate::crypto::random_bytes::<2>()[0]) * base / 1024;
    Duration::from_secs(base + jitter)
}

/// [`backoff`] without its jitter. For an MLS "an initial delay of no less than 3 minutes" (Service Provider
/// Operational Guideline on MLS 1.0.0, 8).
fn shortest(kind: &str, attempt: i32) -> u64 {
    let first = if kind == "mls" { 180 } else { 30 };
    (first << attempt.clamp(0, 20)).min(6 * 3600)
}

/// A claimed job: `lease` is the fencing token of this claim.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub kind: String,
    pub ref_id: Uuid,
    pub attempts: i32,
    pub max: i32,
    pub lease: Uuid,
    pub traceparent: Option<String>,
    /// Who did not answer its last attempt ([`answers`]).
    pub waits_for: Option<String>,
    /// When it was first tried; now, when this is the first attempt.
    pub first_attempt: time::OffsetDateTime,
    /// How many seconds ago it was queued.
    pub age: f64,
    /// It waits for its turn ([`room`]), which does not count against the time that it may take.
    pub in_line: Arc<AtomicBool>,
    /// The job's client is a sandbox account: it runs on the simulated network (`sandbox::run`), out of reach of
    /// the real one (`net::sandboxed`).
    pub sandbox: bool,
}

/// An open job, for a statement that looks it up by its id or its object: in words from which PostgreSQL cannot prove
/// that an index of the open jobs would do. With the statistics of an empty queue, or a plan kept from one, it takes
/// such an index for the shortest way, and reads every open job.
macro_rules! open_job {
    () => {
        "coalesce(done_at, 'infinity') = 'infinity'"
    };
}
pub(crate) use open_job;

/// The job `$1` as long as the claim `$2` holds it (one that is done keeps its last lease).
macro_rules! held {
    () => {
        concat!("id = $1 AND lease = $2 AND ", open_job!())
    };
}

/// Begins the transaction of a statement that takes jobs in the order of an index. Where it may not sort, PostgreSQL
/// has to use that index, whatever its statistics or a plan kept from an empty queue say. (Before PostgreSQL 18 a sort
/// that cannot be avoided then counts as so expensive that it would compile the plan first, for half a second.)
const IN_INDEX_ORDER: &str = "BEGIN; SET LOCAL enable_sort = off; SET LOCAL jit = off";

/// Checks, in the transaction that records a job's effects, that this claim still holds the job (and keeps
/// the row locked until commit). `RowNotFound` when another worker took it over: the caller records nothing.
pub async fn fence(conn: &mut Conn, job: &Job) -> Result<(), sqlx::Error> {
    let held: Option<(i64,)> = sqlx::query_as(concat!("SELECT id FROM jobs WHERE ", held!(), " FOR UPDATE"))
        .bind(job.id)
        .bind(job.lease)
        .fetch_optional(conn)
        .await?;
    held.map(|_| ()).ok_or(sqlx::Error::RowNotFound)
}

/// [`fence`] for the transaction that records a job's effects, marking the job done in it: the effects and the
/// completion commit together, so a worker that dies after committing (or a COMMIT whose answer is lost) leaves
/// no job to run again, to give up on, or to hand back.
pub async fn fence_done(conn: &mut Conn, job: &Job) -> Result<(), sqlx::Error> {
    let done =
        sqlx::query(concat!("UPDATE jobs SET done_at = now(), locked_until = NULL, last_error = NULL WHERE ", held!()))
            .bind(job.id)
            .bind(job.lease)
            .execute(conn)
            .await?;
    if done.rows_affected() == 1 { Ok(()) } else { Err(sqlx::Error::RowNotFound) }
}

/// All job kinds handled by this binary; [`claim`] and [`abandoned`] filter by this list ([`job_kinds`]) so an older worker
/// during a rolling upgrade never claims or dead-letters a job kind introduced by a newer release.
pub const KNOWN_JOB_KINDS: &[&str] = &[
    "send",
    "delay",
    "clear",
    "report",
    "iras",
    "report_withdraw",
    "mls",
    "webhook",
    "smp_register",
    "smp_delete",
    "directory",
    "peppol_report",
    "sim_mls",
    "sim_fta",
];

/// Those of them this worker takes: with no tax authority to report to (a rollout that is turning one on) the reports
/// wait for a worker that knows it, and so do MyInvois's clearances and IRAS's submissions. One that does not reach the object
/// store leaves to the others what needs a document's payload; a status message, due within minutes, does not. (Nor does a
/// cancellation at MyInvois: a clearance may be one.)
fn job_kinds(st: &AppState) -> Vec<&'static str> {
    let reports = st.cfg.reports();
    let store_away = st.metrics.store_away.load(Ordering::Relaxed);
    let taken = |k: &&str| match *k {
        "send" | "report" | "report_withdraw" | "iras" if store_away => false,
        "clear" => st.cfg.myinvois.is_some(),
        "iras" => st.cfg.iras.is_some(),
        k => reports || !k.starts_with("report"),
    };
    KNOWN_JOB_KINDS.iter().copied().filter(taken).collect()
}

/// Claims up to `n` due jobs: lanes (priority, client) in priority order and by their oldest due job, each lane
/// at most its share of `n`; locked rows are skipped, so concurrent workers never claim the same job. A job
/// whose lease expired (its worker died) is due again and counted in `reclaims`.
pub async fn claim(st: &AppState, n: i64) -> Result<Vec<Job>, sqlx::Error> {
    let mut tx = st.db.begin_with(IN_INDEX_ORDER).await?;
    let rows: Vec<(
        i64,
        String,
        Uuid,
        i32,
        i32,
        Uuid,
        Option<String>,
        Option<String>,
        time::OffsetDateTime,
        f64,
        bool,
        bool,
    )> = sqlx::query_as(
        "WITH RECURSIVE lanes(priority, client_id) AS (
             (SELECT priority, client_id FROM jobs WHERE done_at IS NULL AND kind = ANY($3) ORDER BY priority, client_id LIMIT 1)
           UNION ALL
             SELECT nx.priority, nx.client_id FROM lanes l
             CROSS JOIN LATERAL (SELECT priority, client_id FROM jobs
                 WHERE done_at IS NULL AND kind = ANY($3) AND (priority, client_id) > (l.priority, l.client_id)
                 ORDER BY priority, client_id LIMIT 1) nx
         ),
         heads AS (
             SELECT l.priority, l.client_id, h.run_at FROM lanes l
             CROSS JOIN LATERAL (SELECT run_at FROM jobs
                 WHERE priority = l.priority AND client_id = l.client_id AND done_at IS NULL AND kind = ANY($3)
                   AND run_at <= now() AND attempts < max_attempts AND (locked_until IS NULL OR locked_until < now())
                 ORDER BY run_at LIMIT 1) h
             ORDER BY l.priority, h.run_at LIMIT $1
         ),
         quota AS (SELECT priority, client_id, ceil($1::numeric / count(*) OVER ())::int AS n FROM heads),
         picked AS (
             SELECT j.id, j.expired FROM quota q
             CROSS JOIN LATERAL (SELECT id, locked_until IS NOT NULL AS expired FROM jobs
                 WHERE priority = q.priority AND client_id = q.client_id AND done_at IS NULL AND kind = ANY($3)
                   AND run_at <= now() AND attempts < max_attempts AND (locked_until IS NULL OR locked_until < now())
                 ORDER BY run_at LIMIT q.n FOR UPDATE SKIP LOCKED) j
             LIMIT $1
         )
         UPDATE jobs SET lease = gen_random_uuid(), locked_until = now() + make_interval(secs => $2),
                attempts = attempts + 1, reclaims = reclaims + picked.expired::int,
                first_attempt_at = coalesce(first_attempt_at, now())
         FROM picked WHERE jobs.id = picked.id
         RETURNING jobs.id, jobs.kind, jobs.ref_id, jobs.attempts, jobs.max_attempts, jobs.lease, jobs.traceparent, jobs.waits_for,
                   jobs.first_attempt_at, extract(epoch FROM now() - jobs.created_at)::float8, picked.expired,
                   coalesce((SELECT c.sandbox FROM clients c WHERE c.id = jobs.client_id), false)",
    )
    .bind(n)
    .bind(st.cfg.cluster.job_lease.as_secs_f64())
    .bind(job_kinds(st))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, ref_id, attempts, max, lease, traceparent, waits_for, first_attempt, age, late, sandbox)| {
            if late {
                crate::metrics::inc(&st.metrics.lease_expiries);
                tracing::warn!(job = id, kind, "lease expired (its worker stopped); taken over");
            }
            let in_line = Default::default();
            Job { id, kind, ref_id, attempts, max, lease, traceparent, waits_for, first_attempt, age, in_line, sandbox }
        })
        .collect())
}

/// A worker that died during a job's last attempt left it with no attempts left: once the lease expires, jobs
/// without a durable peer acceptance get their final failed state in the transaction that ends the job, while
/// jobs whose transmission was already accepted by a verified signed Receipt stay open and are rescheduled at
/// once so a worker reconciles their receipt evidence and monthly reporting through the normal completion path.
async fn abandoned(st: &AppState) -> Result<(), sqlx::Error> {
    let mut tx = st.db.begin().await?;
    let rows: Vec<(i64, String, Uuid, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, ref_id, waits_for FROM jobs
          WHERE done_at IS NULL AND kind = ANY($1) AND attempts >= max_attempts AND locked_until < now()
          LIMIT 16 FOR UPDATE SKIP LOCKED",
    )
    .bind(job_kinds(st))
    .fetch_all(&mut *tx)
    .await?;
    let mut woke = false;
    for (id, kind, ref_id, waits_for) in rows {
        if needs_acceptance_reconciliation(&mut tx, &kind, ref_id).await? {
            tracing::warn!(
                job = id,
                kind,
                "job abandoned after durable peer acceptance; rescheduling for evidence reconciliation"
            );
            sqlx::query(
                "UPDATE jobs
                    SET locked_until = NULL,
                        run_at = now(),
                        attempts = greatest(max_attempts - 1, 0),
                        last_error = coalesce(last_error || '; ', '') || 'accepted by peer; pending evidence reconciliation'
                  WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            woke = true;
        } else {
            tracing::warn!(job = id, kind, "job abandoned during its last attempt; failed for good");
            sqlx::query(
                "UPDATE jobs
                    SET done_at = now(),
                        locked_until = NULL,
                        last_error = coalesce(last_error || '; ', '') || 'the last attempt did not finish'
                  WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            let failure = Failure::unsent(waits_for.as_deref());
            if give_up(&mut tx, st, id, &kind, ref_id, "the last attempt did not finish", failure).await? {
                woke = true;
            }
        }
    }
    tx.commit().await?;
    if woke {
        st.wake.notify_one();
    }
    Ok(())
}

/// Somebody whom a job waits for and who may answer, if there is one: among the jobs that [`answers`] would wake, and
/// in the order of their index (`jobs_to_wake`), or PostgreSQL would read every open job to find that there is none.
pub const SOMEBODY_WAITS: &str = "SELECT waits_for FROM jobs WHERE done_at IS NULL AND run_at > wake_from
    AND waits_for NOT IN ('certificate', 'registration') AND waits_for NOT LIKE '% (HTTP 413)'
    ORDER BY waits_for, run_at LIMIT 1";

/// Between the claims: ends what [`abandoned`] finds, and asks whether any job waits for somebody who may answer, so that
/// [`answers`] looks for them only then.
async fn housekeeping(st: &AppState) -> Result<(), sqlx::Error> {
    abandoned(st).await?;
    let mut tx = st.db.begin_with(IN_INDEX_ORDER).await?;
    let somebody = sqlx::query(SOMEBODY_WAITS).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    st.metrics.nobody_waits.store(somebody.is_none(), Ordering::Relaxed);
    Ok(())
}

/// Aborts a spawned task when dropped (a job whose runner is cancelled must not keep running unseen).
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs one claimed job to its result: the heartbeat renews the lease every third of its length; when the
/// lease turns out to be lost the job is cancelled and nothing is recorded. False: the result could not be written down.
pub async fn run_one(st: &AppState, job: Job) -> bool {
    let ctx = crate::trace::Context::continue_from(job.traceparent.as_deref());
    let started = Instant::now();
    let (st2, j2) = (st.clone(), job.clone());
    let span = crate::trace::in_span(
        ctx,
        format!("job {}", job.kind),
        crate::trace::INTERNAL,
        vec![("asp.job.kind", json!(job.kind)), ("asp.job.attempt", json!(job.attempts))],
        async move { if j2.sandbox { crate::net::sandboxed(run(&st2, &j2)).await } else { run(&st2, &j2).await } },
    );
    let mut task = tokio::spawn(span);
    let _guard = AbortOnDrop(task.abort_handle());
    let lease = st.cfg.cluster.job_lease;
    // Its statements may wait for a database host that is gone, while its lease is renewed at the next one: more time than
    // any job needs for its calls, then another attempt.
    let limit = 5 * lease.max(st.cfg.http_timeout);
    let too_long = tokio::time::sleep(limit);
    tokio::pin!(too_long);
    let outcome = loop {
        tokio::select! {
            r = &mut task => break r.unwrap_or_else(|e| {
                // A panic in a job is a failed attempt, never a job left without a result.
                tracing::error!(job = job.id, error = %e, "job panicked");
                Outcome::Retry("internal error".into())
            }),
            _ = &mut too_long => {
                task.abort();
                break Outcome::Retry(format!("not finished after {} s", limit.as_secs()));
            }
            _ = tokio::time::sleep(lease / 3) => {
                if job.in_line.load(Ordering::Relaxed) {
                    too_long.as_mut().reset(tokio::time::Instant::now() + limit);
                }
                let renewal = sqlx::query(concat!(
                    "UPDATE jobs SET locked_until = now() + make_interval(secs => $3) WHERE ",
                    held!()
                ))
                .bind(job.id)
                .bind(job.lease)
                .bind(lease.as_secs_f64())
                .execute(&st.db);
                match answered(lease / 3, renewal).await {
                    Ok(r) if r.rows_affected() == 1 => crate::delay::watch(st, &job, false).await,
                    Ok(_) => {
                        task.abort();
                        break Outcome::LeaseLost;
                    }
                    // The lease may run out; whatever happens next is fenced.
                    Err(e) => tracing::warn!(job = job.id, error = %e, "lease renewal failed"),
                }
            }
        }
    };
    st.metrics.job(&job.kind).observe(started.elapsed().as_secs_f64());
    let recorded = answered(lease, finish(st, &job, outcome)).await;
    if let Err(e) = &recorded {
        tracing::error!(error = %e, job = job.id, "recording a job result");
    }
    recorded.is_ok()
}

/// The jobs that a worker has taken and that have no result yet, each with its lease (it may have the next one before it has done
/// with the last), and whether they were begun.
type Held = Arc<Mutex<HashMap<(i64, Uuid), bool>>>;

/// [`hand_back`] of these of them, all at once: one may have to wait for what its own job was writing. What did not get through
/// stays among them.
async fn hand_back_all(st: &AppState, held: &Held, jobs: Vec<(i64, Uuid)>) {
    futures_util::future::join_all(jobs.into_iter().map(|job| async move {
        let begun = held.lock().expect("lease set").get(&job).copied();
        if let Some(begun) = begun
            && hand_back(st, job.0, job.1, begun).await
        {
            held.lock().expect("lease set").remove(&job);
        }
    }))
    .await;
}

/// Looks every ten seconds whether this worker reaches the object store: until it has, and as long as it does not, it takes no
/// job that needs a document ([`job_kinds`]). It would fail sooner than the others are done, take more than its share, and have
/// all that tried again later. (Beside the jobs, and with some patience: a store that takes its time is there, and only while it says
/// nothing the next documents wait. Then somebody else is asked: this connection may be the only one that is silent.)
async fn watch_store(st: AppState) {
    let crate::blob::Blobs::S3(store) = &st.blobs else { return };
    let mut told = false;
    loop {
        let look = store.unreachable();
        tokio::pin!(look);
        let why = match tokio::time::timeout(Duration::from_secs(4), &mut look).await {
            Ok(why) => why,
            Err(_) => {
                st.metrics.store_away.store(true, Ordering::Relaxed);
                let look = tokio::time::timeout(Duration::from_secs(10), look).await;
                look.unwrap_or_else(|_| Some("no answer in 14 s".into()))
            }
        };
        match &why {
            Some(why) if !told => {
                tracing::warn!(
                    error = why,
                    "the object store cannot be reached from here: this worker takes no documents until it can"
                );
            }
            None if told => tracing::info!("the object store can be reached again"),
            _ => {}
        }
        told = why.is_some();
        if st.metrics.store_away.swap(told, Ordering::Relaxed) && !told {
            st.wake.notify_one();
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Gives a job back to whoever claims next: this attempt does not count, and one that was not `begun` is as if nobody had taken it.
/// False: that is not in the database.
async fn hand_back(st: &AppState, id: i64, lease: Uuid, begun: bool) -> bool {
    // (One whose result was written down in the last moment is no longer locked.)
    let back = sqlx::query(concat!(
        "UPDATE jobs SET locked_until = NULL, attempts = greatest(attempts - 1, 0),
                first_attempt_at = CASE WHEN $3 OR attempts + woken > 1 THEN first_attempt_at END
          WHERE locked_until IS NOT NULL AND ",
        held!()
    ))
    .bind(id)
    .bind(lease)
    .bind(begun)
    .execute(&st.db);
    let back = answered(Duration::from_millis(1400), back).await;
    if back.as_ref().is_ok_and(|back| back.rows_affected() == 1) {
        crate::metrics::inc(&st.metrics.leases_released);
        tracing::info!(job = id, "job handed back at shutdown");
    }
    back.is_ok()
}

/// Runs until `stop` turns true, keeping up to WORKER_CONCURRENCY jobs running and claiming more as they
/// finish. On stop: begins nothing more, lets running jobs finish within SHUTDOWN_DRAIN_SECS, then cancels the
/// rest and hands their leases back (the attempt is not counted) so another worker takes them at once. It does not
/// wait for the database first, which may take longer than that (a lock).
pub async fn worker(st: AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    // (That time runs from the signal on.)
    let mut told = stop.clone();
    let told = tokio::spawn(async move {
        let _ = told.wait_for(|stop| *stop).await;
        Instant::now()
    });
    let _told = AbortOnDrop(told.abort_handle());
    st.metrics.store_away.store(matches!(st.blobs, crate::blob::Blobs::S3(_)), Ordering::Relaxed);
    let _looks = AbortOnDrop(tokio::spawn(watch_store(st.clone())).abort_handle());
    let c = st.cfg.cluster.clone();
    let slots = Arc::new(tokio::sync::Semaphore::new(c.worker_concurrency));
    let held = Held::default();
    let mut running = tokio::task::JoinSet::new();
    let mut kept = Instant::now() - Duration::from_secs(3600);
    while !*stop.borrow() {
        while running.try_join_next().is_some() {}
        if kept.elapsed() > Duration::from_secs(10) {
            kept = Instant::now();
            tokio::select! {
                done = answered(c.job_lease, housekeeping(&st)) => {
                    if let Err(e) = done {
                        tracing::error!(error = %e, "job queue");
                    }
                }
                Ok(()) = stop.changed() => break,
            }
        }
        let want = (slots.available_permits() as i64).min(c.worker_batch);
        let mut got = 0;
        if want > 0 {
            let (claimer, limit) = (st.clone(), c.job_lease);
            let mut claiming = tokio::spawn(async move { answered(limit, claim(&claimer, want)).await });
            let guard = AbortOnDrop(claiming.abort_handle());
            let claimed = tokio::select! {
                claimed = &mut claiming => claimed.unwrap_or_else(|e| Err(sqlx::Error::Io(std::io::Error::other(e)))),
                Ok(()) = stop.changed() => {
                    // It may go through all the same: what it has taken goes back. (When the time is over it is given up, or it
                    // would take what the running jobs give back then.)
                    let (st, held) = (st.clone(), held.clone());
                    running.spawn(async move {
                        let _guard = guard;
                        let late = claiming.await.ok().and_then(Result::ok).unwrap_or_default();
                        let late: Vec<_> = late.iter().map(|job| (job.id, job.lease)).collect();
                        held.lock().expect("lease set").extend(late.iter().map(|job| (*job, false)));
                        hand_back_all(&st, &held, late).await;
                    });
                    break;
                }
            };
            match claimed {
                Ok(jobs) => {
                    got = jobs.len() as i64;
                    for job in jobs {
                        let Ok(permit) = slots.clone().acquire_owned().await else { break };
                        let taken = (job.id, job.lease);
                        held.lock().expect("lease set").insert(taken, false);
                        let (st, held, stopped) = (st.clone(), held.clone(), stop.clone());
                        running.spawn(async move {
                            // (The signal may have come by now.)
                            if *stopped.borrow() {
                                return hand_back_all(&st, &held, vec![taken]).await;
                            }
                            held.lock().expect("lease set").insert(taken, true);
                            // (While this worker runs, one whose result could not be written down waits for the end of its lease.)
                            if run_one(&st, job).await || !*stopped.borrow() {
                                held.lock().expect("lease set").remove(&taken);
                            }
                            drop(permit);
                        });
                    }
                }
                Err(e) => tracing::error!(error = %e, "job queue"),
            }
        }
        if want == 0 || got < want {
            tokio::select! {
                _ = st.wake.notified() => {}
                _ = stop.changed() => {}
                _ = tokio::time::sleep(c.worker_poll) => {}
                Some(_) = running.join_next(), if !running.is_empty() => {}
            }
        }
    }
    let left = c.shutdown_drain.saturating_sub(told.await.map_or(Duration::ZERO, |told| told.elapsed()));
    let drained = tokio::time::timeout(left, async { while running.join_next().await.is_some() {} }).await;
    if drained.is_err() {
        running.abort_all();
        while running.join_next().await.is_some() {}
    }
    // (The process has 5 s for this: time for three goes, as a connection may break or say nothing.)
    let since = Instant::now();
    loop {
        let left: Vec<_> = held.lock().expect("lease set").keys().copied().collect();
        if left.is_empty() {
            return;
        }
        if since.elapsed() > Duration::from_secs(3) {
            return tracing::warn!(
                jobs = left.len(),
                "not handed back: others take them over once their leases are over"
            );
        }
        hand_back_all(&st, &held, left).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Claims and runs one batch to the end (tests and tools); returns how many jobs ran.
pub async fn run_due(st: &AppState) -> Result<usize, sqlx::Error> {
    housekeeping(st).await?;
    let jobs = claim(st, st.cfg.cluster.worker_batch).await?;
    let n = jobs.len();
    let mut set = tokio::task::JoinSet::new();
    for job in jobs {
        let st = st.clone();
        set.spawn(async move { run_one(&st, job).await });
    }
    while set.join_next().await.is_some() {}
    Ok(n)
}

/// Records a job's result, only while this claim holds its lease (fencing) and the job is open: a job whose
/// effects were recorded is done already (see [`fence_done`]), whatever this worker heard back.
async fn finish(st: &AppState, job: &Job, outcome: Outcome) -> Result<(), sqlx::Error> {
    let (id, kind) = (job.id, job.kind.as_str());
    let (who, asked) = match &outcome {
        Outcome::Unanswered { who, after, .. } => (Some(who.clone()), *after),
        _ => (None, Duration::ZERO),
    };
    let failure = match &outcome {
        Outcome::FailFor(_, failure) => failure.clone(),
        _ => Failure::unsent(who.as_deref()),
    };
    // It had waited for the SML or an SMP and has got past them, perhaps with what the cache kept of their answer to another job.
    let past = job.waits_for.as_deref().filter(|waited| transport::is_lookup(waited)).filter(|_| match &outcome {
        Outcome::Done | Outcome::Busy(_) => true,
        Outcome::Unanswered { who, .. } => !transport::is_lookup(who),
        _ => false,
    });
    match outcome {
        Outcome::LeaseLost => {
            crate::metrics::inc(&st.metrics.leases_lost);
            tracing::warn!(job = id, kind, "lease lost to another worker; nothing recorded");
        }
        Outcome::Done => {
            sqlx::query(concat!(
                "UPDATE jobs SET done_at = now(), locked_until = NULL, last_error = NULL WHERE ",
                held!()
            ))
            .bind(id)
            .bind(job.lease)
            .execute(&st.db)
            .await?;
            crate::metrics::inc(&st.metrics.jobs_done);
        }
        Outcome::Defer(_) | Outcome::NotYet(_) | Outcome::Busy(_) => {
            crate::metrics::inc(&st.metrics.jobs_deferred);
            let (after, line) = match &outcome {
                Outcome::Defer(after) | Outcome::NotYet(after) => (*after, None),
                Outcome::Busy(line) => (st.lines.turn(line, st.cfg.cluster.peer_send_max_concurrent), Some(line)),
                _ => unreachable!("the three of this arm"),
            };
            let not_yet = matches!(outcome, Outcome::NotYet(_));
            // After "not yet", or in line, the earlier failures are no reason any more why it waits (`ops` shows it).
            let over = !matches!(outcome, Outcome::Defer(_));
            let long: Option<bool> = sqlx::query_scalar(concat!(
                "UPDATE jobs SET run_at = now() + make_interval(secs => $3), locked_until = NULL,
                        wake_from = 'infinity', attempts = $4,
                        first_attempt_at = CASE WHEN $4 + woken > 0 THEN first_attempt_at END,
                        last_error = CASE WHEN NOT $5 THEN last_error END, waits_for = CASE WHEN NOT $5 THEN waits_for END
                  WHERE ",
                held!(),
                " RETURNING run_at > created_at + make_interval(secs => $6)"
            ))
            .bind(id)
            .bind(job.lease)
            .bind(after.as_secs_f64())
            .bind(if not_yet { 0 } else { (job.attempts - 1).max(0) })
            .bind(over)
            .bind(crate::delay::WATCHED_FROM.as_secs_f64())
            .fetch_optional(&st.db)
            .await?;
            if let (Some(_), Some(line)) = (long, line) {
                st.lines.join(line, id);
            }
            if long == Some(true) {
                crate::delay::watch(st, job, false).await;
            }
        }
        Outcome::Retry(msg) | Outcome::Unanswered { why: msg, .. } if job.attempts < job.max => {
            crate::metrics::inc(&st.metrics.jobs_failed);
            crate::metrics::inc(&st.metrics.jobs_retried);
            tracing::warn!(job = id, kind, attempts = job.attempts, error = %msg, "job will be retried");
            let waits = who.is_some();
            let tried: Option<(time::OffsetDateTime, i32)> = sqlx::query_as(concat!(
                "UPDATE jobs SET run_at = now() + make_interval(secs => $3), locked_until = NULL, last_error = $4, waits_for = $5,
                        wake_from = now() + make_interval(secs => greatest($6, $7 * power(2, least(woken, 10))))
                  WHERE ",
                held!(),
                " RETURNING first_attempt_at, attempts + woken"
            ))
            .bind(id)
            .bind(job.lease)
            .bind(backoff(kind, job.attempts - 1).max(asked).as_secs_f64())
            .bind(&msg)
            .bind(who)
            .bind(asked.as_secs_f64())
            .bind(shortest(kind, 0) as f64)
            .fetch_optional(&st.db)
            .await?;
            if waits {
                st.metrics.nobody_waits.store(false, Ordering::Relaxed);
            }
            if let Some(tried) = tried {
                not_arrived(st, job, tried, true, &msg).await;
                crate::delay::watch(st, job, true).await;
            }
        }
        Outcome::Retry(msg) | Outcome::Unanswered { why: msg, .. } | Outcome::Fail(msg) | Outcome::FailFor(msg, _) => {
            crate::metrics::inc(&st.metrics.jobs_failed);
            let mut tx = st.db.begin().await?;
            let held: Option<(time::OffsetDateTime, i32)> = sqlx::query_as(concat!(
                "SELECT coalesce(first_attempt_at, now()), attempts + woken FROM jobs WHERE ",
                held!(),
                " FOR UPDATE"
            ))
            .bind(id)
            .bind(job.lease)
            .fetch_optional(&mut *tx)
            .await?;
            let mut given_up = None;
            if let Some(tried) = held {
                if needs_acceptance_reconciliation(&mut tx, kind, job.ref_id).await? {
                    crate::metrics::inc(&st.metrics.jobs_retried);
                    tracing::warn!(
                        job = id,
                        kind,
                        attempts = job.attempts,
                        error = %msg,
                        "job reached final attempt after durable peer acceptance; rescheduling for evidence reconciliation"
                    );
                    let delay = backoff(kind, job.attempts - 1).as_secs_f64();
                    sqlx::query(concat!(
                        "UPDATE jobs
                            SET run_at = now() + make_interval(secs => $3),
                                locked_until = NULL,
                                attempts = greatest(max_attempts - 1, 0),
                                last_error = $4
                          WHERE ",
                        held!()
                    ))
                    .bind(id)
                    .bind(job.lease)
                    .bind(delay)
                    .bind(&msg)
                    .execute(&mut *tx)
                    .await?;
                } else {
                    tracing::warn!(job = id, kind, attempts = job.attempts, error = %msg, "job failed for good");
                    sqlx::query(concat!(
                        "UPDATE jobs SET done_at = now(), locked_until = NULL, last_error = $3, waits_for = $4 WHERE ",
                        held!()
                    ))
                    .bind(id)
                    .bind(job.lease)
                    .bind(&msg)
                    .bind(who)
                    .execute(&mut *tx)
                    .await?;
                    let reopened = give_up(&mut tx, st, id, kind, job.ref_id, &msg, failure).await?;
                    given_up = (!reopened).then_some(tried);
                }
            }
            tx.commit().await?;
            st.wake.notify_one();
            if let Some(tried) = given_up {
                not_arrived(st, job, tried, false, &msg).await;
            }
        }
    }
    if let Some(who) = past {
        answers(st, who).await;
    }
    Ok(())
}

/// The log's record of a failed attempt to deliver a status message or a report, with what the Service Provider
/// Operational Guideline on MLS 1.0.0 (5.5, 8) asks for. After a day the operator has to talk to the other side's,
/// and at once when there will be no other attempt (`again`).
async fn not_arrived(st: &AppState, job: &Job, (first, attempts): (time::OffsetDateTime, i32), again: bool, why: &str) {
    if !matches!(job.kind.as_str(), "mls" | "report" | "report_withdraw" | "iras") {
        return;
    }
    // (An MLS has no id yet as long as its receiver was not found, a report none before it is stored. The document may show an
    // earlier attempt by now: `pipeline::settled_in`.)
    let ids: Result<(String, Option<String>, Option<String>), sqlx::Error> = sqlx::query_as(
        "SELECT sbdh_instance_id,
                CASE $2 WHEN 'mls' THEN mls_instance_id
                        ELSE (SELECT instance_id FROM tdd_attempts a WHERE a.document_id = d.id AND (a.kind = 'W') = ($2 = 'report_withdraw')
                                 AND a.attempt_no = CASE $2 WHEN 'report_withdraw' THEN d.tdd_withdraw_attempt ELSE d.tdd_attempt END) END,
                CASE $2 WHEN 'mls' THEN peer_ap END
           FROM documents d WHERE id = $1",
    )
    .bind(job.ref_id)
    .bind(&job.kind)
    .fetch_one(&st.db)
    .await;
    // The attempt itself is in the log already.
    let Ok((document_instance, message_instance, access_point)) = ids else { return };
    let now = time::OffsetDateTime::now_utc();
    tracing::warn!(
        kind = job.kind,
        document = %job.ref_id,
        document_instance,
        message_instance,
        access_point,
        first_attempt = crate::rfc3339(first),
        last_attempt = crate::rfc3339(now),
        attempts,
        error = why,
        "{}",
        if !again {
            "not delivered, and not tried again: docs/OPERATIONS.md, Incidents"
        } else if now - first < time::Duration::DAY {
            "not delivered yet"
        } else {
            "not delivered for more than a day: whom to call is in docs/OPERATIONS.md, Incidents"
        }
    );
}

/// `who` answers: the next two jobs that wait for them are due, and each that gets through brings two more, so a backlog drains
/// within moments and a receiver that comes back weak is not knocked over by all of it at once. It is an extra attempt, which
/// costs a job none of its own; after a failure the next one is not before 30 s, a minute, two and so on have passed (of an
/// MLS not before 3 minutes, six; `wake_from`; infinity: it is on its way already): the trouble may be the document's.
pub(crate) async fn answers(st: &AppState, who: &str) {
    if st.metrics.nobody_waits.load(Ordering::Relaxed) {
        return;
    }
    let woken = async {
        let mut tx = st.db.begin_with(IN_INDEX_ORDER).await?;
        let woken = sqlx::query(
            "WITH picked AS (
                 SELECT id FROM jobs WHERE waits_for = $1 AND done_at IS NULL AND run_at > now() AND run_at > wake_from
                  ORDER BY run_at LIMIT 2 FOR UPDATE SKIP LOCKED
             )
             UPDATE jobs SET run_at = greatest(now(), wake_from), wake_from = 'infinity', woken = woken + 1,
                    attempts = greatest(attempts - 1, 0)
               FROM picked WHERE jobs.id = picked.id",
        )
        .bind(who)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(woken.rows_affected())
    };
    match woken.await {
        Ok(n) if n > 0 => st.wake.notify_one(),
        Ok(_) => {}
        // They have their own time.
        Err(e) => tracing::warn!(error = %e, who, "waking the jobs that wait"),
    }
}

/// A place at an access point has become free: it is for the job that has waited longest for one (`limits::Lines`).
pub(crate) async fn next_in_line(st: &AppState, line: &str) {
    // (Some are not in line any more: another worker has taken them. One that has failed there waits for its next attempt, and
    // one that is due later than anybody in line was put aside by the operator.)
    for _ in 0..100 {
        let Some(job) = st.lines.next(line) else { return };
        let due = sqlx::query(concat!(
            "UPDATE jobs SET run_at = now() WHERE id = $1 AND locked_until IS NULL
                AND run_at > now() AND run_at <= now() + make_interval(secs => $2)
                AND wake_from = 'infinity' AND last_error IS NULL AND ",
            open_job!()
        ))
        .bind(job)
        .bind(crate::limits::LONGEST_TURN.as_secs_f64())
        .execute(&st.db);
        match answered(Duration::from_secs(10), due).await {
            Ok(there) if there.rows_affected() == 0 => {}
            Ok(_) => return st.wake.notify_one(),
            // It has a time of its own.
            Err(e) => return tracing::warn!(error = %e, line, "waking the job that is next"),
        }
    }
}

/// Whether a verified signed Receipt was already durably recorded for `(ref_id, transmission)` in `conn`.
async fn accepted_in(conn: &mut Conn, ref_id: Uuid, transmission: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = $1 AND transmission = $2)")
        .bind(ref_id)
        .bind(transmission)
        .fetch_one(&mut *conn)
        .await
}

/// Transmission key for a document of ours (`"document"`, `"document-<n>"` when it was sent anew: `send_no`).
pub(crate) fn document_transmission(no: i32) -> String {
    if no == 0 { "document".into() } else { format!("document-{no}") }
}

/// [`document_transmission`] of the present one of the document `d`, in SQL.
macro_rules! present_transmission {
    () => {
        "CASE d.send_no WHEN 0 THEN 'document' ELSE 'document-' || d.send_no END"
    };
}
pub(crate) use present_transmission;

/// Writes down where a document of ours went last (`$from`: its row, and a condition), before it goes elsewhere.
macro_rules! keep_transmission {
    ($from:literal) => {
        concat!(
            "INSERT INTO earlier_transmissions (document_id, send_no, peer_ap, instance_id, sent_at)
             SELECT id, send_no, peer_ap, sbdh_instance_id, as4_timestamp FROM ",
            $from,
            " ON CONFLICT (document_id, send_no, peer_ap)
              DO UPDATE SET sent_at = least(earlier_transmissions.sent_at, excluded.sent_at)"
        )
    };
}
pub(crate) use keep_transmission;

/// Transmission key for a document's TDD submission (`"tdd"` for attempt 0, `"tdd-r-<n>"` for resubmissions).
pub(crate) fn tdd_transmission(attempt: i32) -> String {
    if attempt == 0 { "tdd".into() } else { format!("tdd-r-{attempt}") }
}

/// Transmission key for a document's Withdraw TDD (`"tdd-w"` for attempt 0, `"tdd-w-<n>"` for retries).
pub(crate) fn tdd_withdraw_transmission(attempt: i32) -> String {
    if attempt == 0 { "tdd-w".into() } else { format!("tdd-w-{attempt}") }
}

/// Whether `kind` / `ref_id` has a durable peer acceptance whose receipt evidence and monthly reporting still
/// need to be reconciled through the normal fenced completion transaction.
pub(crate) async fn needs_acceptance_reconciliation(
    conn: &mut Conn,
    kind: &str,
    ref_id: Uuid,
) -> Result<bool, sqlx::Error> {
    match kind {
        "send" => {
            sqlx::query_scalar(concat!(
                "SELECT EXISTS (
                     SELECT 1
                       FROM peer_acceptances pa
                       JOIN documents d ON d.id = pa.ref_id
                      WHERE pa.ref_id = $1
                        AND pa.transmission = ",
                present_transmission!(),
                "
                        AND d.direction = 'outbound'
                        AND d.receipt IS NULL
                        AND d.state NOT IN ('received', 'rejected')
                 )"
            ))
            .bind(ref_id)
            .fetch_one(&mut *conn)
            .await
        }
        "report" => {
            sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1
                       FROM peer_acceptances pa
                       JOIN documents d ON d.id = pa.ref_id
                      WHERE pa.ref_id = $1
                        AND pa.transmission = CASE WHEN d.tdd_attempt = 0 THEN 'tdd' ELSE 'tdd-r-' || d.tdd_attempt END
                        AND d.tdd_receipt IS NULL
                        AND d.fta_state NOT IN ('not_required', 'withdrawn')
                        AND NOT (d.direction = 'outbound' AND d.state = 'rejected')
                 )",
            )
            .bind(ref_id)
            .fetch_one(&mut *conn)
            .await
        }
        "report_withdraw" => {
            sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1
                       FROM peer_acceptances pa
                       JOIN documents d ON d.id = pa.ref_id
                      WHERE pa.ref_id = $1
                        AND pa.transmission = CASE WHEN d.tdd_withdraw_attempt = 0 THEN 'tdd-w' ELSE 'tdd-w-' || d.tdd_withdraw_attempt END
                        AND d.tdd_withdraw_receipt IS NULL
                 )",
            )
            .bind(ref_id)
            .fetch_one(&mut *conn)
            .await
        }
        "mls" => {
            sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1
                       FROM peer_acceptances pa
                       JOIN documents d ON d.id = pa.ref_id
                      WHERE pa.ref_id = $1
                        AND d.direction = 'inbound'
                        AND d.mls_sent_at IS NULL
                        AND pa.transmission LIKE 'mls-%'
                 )",
            )
            .bind(ref_id)
            .fetch_one(&mut *conn)
            .await
        }
        _ => Ok(false),
    }
}

/// Re-opens a job that was marked done in the current transaction when a late durable acceptance is discovered.
async fn reopen_for_reconciliation(conn: &mut Conn, job_id: i64, note: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE jobs
            SET done_at = NULL,
                locked_until = NULL,
                run_at = now(),
                attempts = greatest(max_attempts - 1, 0),
                last_error = coalesce(last_error || '; ', '') || $2
          WHERE id = $1",
    )
    .bind(job_id)
    .bind(note)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Loads a previously persisted verified signed AS4 Receipt for `key` so recovery reconciles without resending.
async fn load_acceptance(st: &AppState, key: (Uuid, &str)) -> Result<Option<transport::Delivered>, Outcome> {
    transport::accepted(st, key).await.map_err(|e| match e {
        transport::AcceptanceError::Db(e) => db(e),
        transport::AcceptanceError::Vault(e) => {
            tracing::error!(error = %e, ref_id = %key.0, transmission = key.1, "could not open stored receipt acceptance");
            Outcome::Retry("stored receipt acceptance cannot be opened".into())
        }
    })
}

/// The final state when a job cannot succeed. Never flips a document or FTA report to `failed` when
/// `peer_acceptances` already proves a verified signed AS4 Receipt was received for that transmission, and
/// re-opens the job if an acceptance committed before closure completed. Returns `true` when the job was
/// re-opened for reconciliation.
async fn give_up(
    conn: &mut Conn,
    st: &AppState,
    job_id: i64,
    kind: &str,
    ref_id: Uuid,
    msg: &str,
    failure: Failure,
) -> Result<bool, sqlx::Error> {
    match kind {
        "send" => {
            if needs_acceptance_reconciliation(conn, kind, ref_id).await? {
                reopen_for_reconciliation(conn, job_id, "accepted by peer; pending evidence reconciliation").await?;
                return Ok(true);
            }
            let row: Option<(i32, bool)> = sqlx::query_as(
                "SELECT send_no, state = 'delivered' AND receipt IS NULL FROM documents WHERE id = $1 FOR UPDATE",
            )
            .bind(ref_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((send_no, confirmed)) = row else { return Ok(false) };
            if accepted_in(conn, ref_id, &document_transmission(send_no)).await? {
                return Ok(false);
            }
            if confirmed {
                let note = format!("the receiver has confirmed it; no receipt could be had any more: {msg}");
                transition_in(conn, st, ref_id, None, None, Some(&note)).await?;
                settle_in(conn, st, ref_id, None).await?;
                return Ok(false);
            }
            failure::keep_in(conn, st, ref_id, &failure).await?;
            transition_in(conn, st, ref_id, Some("failed"), None, Some(msg)).await?;
            pipeline::unsent_in(conn, st, ref_id, pipeline::Unsent::Undelivered).await?;
            Ok(false)
        }
        "report" => {
            if needs_acceptance_reconciliation(conn, kind, ref_id).await? {
                reopen_for_reconciliation(conn, job_id, "accepted by peer; pending evidence reconciliation").await?;
                return Ok(true);
            }
            let row: Option<(i32, String, bool, String)> = sqlx::query_as(
                "SELECT tdd_attempt, fta_state, fta_mls_rejected, CASE direction WHEN 'outbound' THEN sender ELSE receiver END
                   FROM documents WHERE id = $1 FOR UPDATE",
            )
            .bind(ref_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((attempt, cur_fta, fta_mls_rejected, reporter)) = row else {
                return Ok(false);
            };
            // Corner 5 may have answered the attempt that this one repeats while it was on its way.
            let answer = pipeline::settled_in(conn, ref_id).await?;
            let tx_key = tdd_transmission(attempt);
            if accepted_in(conn, ref_id, &tx_key).await? {
                return Ok(false);
            }
            if fta_mls_rejected || matches!(cur_fta.as_str(), "accepted" | "rejected" | "withdrawn") {
                return Ok(false);
            }
            match answer {
                Some(code) => pipeline::answered_in(conn, st, ref_id, &code, ANSWERED_BEFORE).await?,
                None => {
                    failure::keep_of_report_in(conn, st, ref_id, &failure.of_report(&reporter)).await?;
                    transition_in(conn, st, ref_id, None, Some("failed"), Some(msg)).await?;
                }
            }
            Ok(false)
        }
        "report_withdraw" => {
            if needs_acceptance_reconciliation(conn, kind, ref_id).await? {
                reopen_for_reconciliation(conn, job_id, "accepted by peer; pending evidence reconciliation").await?;
                return Ok(true);
            }
            let row: Option<(i32, String, bool)> = sqlx::query_as(
                "SELECT tdd_withdraw_attempt, fta_state, tdd_withdraw_mls_rejected FROM documents WHERE id = $1 FOR UPDATE",
            )
            .bind(ref_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((w_attempt, cur_fta, tdd_withdraw_mls_rejected)) = row else {
                return Ok(false);
            };
            pipeline::withdrawal_settled_in(conn, ref_id).await?;
            let w_key = tdd_withdraw_transmission(w_attempt);
            let settled = tdd_withdraw_mls_rejected || cur_fta == "withdrawn";
            if !settled && !accepted_in(conn, ref_id, &w_key).await? {
                // Leave fta_state unchanged (whether accepted, reported, rejected, or pending after a retry) so an
                // undelivered withdrawal never misreports C5's state; document-retry (withdraw_failed) still recovers it.
                let detail = format!("Withdraw Tax Data Document delivery failed after retries: {msg}");
                pipeline::record_event_in(conn, st, ref_id, "note", Some(&detail)).await?;
            }
            pipeline::arrived_after_all_in(conn, st, ref_id).await?;
            Ok(false)
        }
        "clear" => crate::myinvois::give_up(conn, st, ref_id, msg, failure).await.map(|()| false),
        "iras" => {
            failure::keep_of_report_in(conn, st, ref_id, &failure.of_report(IRAS)).await?;
            transition_in(conn, st, ref_id, None, Some("failed"), Some(msg)).await.map(|()| false)
        }
        "mls" => {
            if needs_acceptance_reconciliation(conn, kind, ref_id).await? {
                reopen_for_reconciliation(conn, job_id, "accepted by peer; pending evidence reconciliation").await?;
                return Ok(true);
            }
            transition_in(conn, st, ref_id, None, None, Some(&format!("MLS could not be sent: {msg}"))).await?;
            Ok(false)
        }
        "smp_register" | "smp_delete" => {
            let (from, to) = if kind == "smp_register" { ("pending", "failed") } else { ("deleting", "delete_failed") };
            let failed: Option<(Uuid, String)> = sqlx::query_as("UPDATE participants SET status = $3, status_detail = $2, updated_at = now() WHERE id = $1 AND status = $4 RETURNING client_id, value")
                .bind(ref_id)
                .bind(msg)
                .bind(to)
                .bind(from)
                .fetch_optional(&mut *conn)
                .await?;
            match failed {
                Some((client, value)) if kind == "smp_register" => {
                    crate::partner::participant_event_in(conn, st, client, ref_id, &value, "participant.failed", None)
                        .await?;
                    Ok(false)
                }
                _ => Ok(false),
            }
        }
        _ => Ok(false),
    }
}

async fn run(st: &AppState, job: &Job) -> Outcome {
    if job.sandbox {
        return crate::sandbox::run(st, job).await;
    }
    let ref_id = job.ref_id;
    match job.kind.as_str() {
        "send" => send(st, job).await,
        "delay" => crate::delay::run(st, job).await,
        "clear" => crate::myinvois::run(st, job).await,
        "report" => report(st, job).await,
        "report_withdraw" => report_withdraw(st, job).await,
        "iras" => report_to_iras(st, job).await,
        "mls" => send_mls(st, job).await,
        "webhook" => crate::webhooks::run(st, ref_id).await,
        "smp_register" | "smp_delete" => smp(st, job, job.kind == "smp_register").await,
        "directory" => directory(st, job).await,
        "peppol_report" => crate::peppol_reporting::send(st, job).await,
        other => Outcome::Fail(format!("unknown job kind {other}")),
    }
}

struct Doc {
    direction: String,
    state: String,
    fta_state: String,
    report_only: bool,
    mls_rejected: bool,
    kind: String,
    sender: String,
    sender_country: Option<String>,
    receiver: String,
    doctype: String,
    process: String,
    /// Of its present transmission (`send_no`).
    sbdh_instance_id: String,
    send_no: i32,
    /// The document and its reports as they are stored, without the large ones (`blob::unless_large`): opened (`blob`)
    /// by the job that needs one, which takes [`room`] for as long as it works on it.
    payload: Vec<u8>,
    envelope_bytes: Option<i32>,
    tdd: Option<Vec<u8>>,
    tdd_instance_id: Option<String>,
    tdd_attempt: i32,
    tdd_kind: Option<String>,
    tdd_uuid: Option<Uuid>,
    tdd_report_no: i32,
    /// The present attempt at its report has gone out, and corner 5's access point has not refused it each time.
    report_there: bool,
    tdd_withdraw: Option<Vec<u8>>,
    tdd_withdraw_instance_id: Option<String>,
    tdd_withdraw_attempt: i32,
    /// When it was stored (received, for an inbound document) and when its receiver acknowledged it: the times
    /// its MLS states, the same on every attempt.
    created_at: time::OffsetDateTime,
    acknowledged_at: Option<time::OffsetDateTime>,
    /// The receiving AP's (corner 5's) receipt is recorded: the transmission is done.
    has_receipt: bool,
    has_tdd_receipt: bool,
    has_tdd_withdraw_receipt: bool,
    /// Its clearance was cancelled at the tax authority.
    cancelled: bool,
    peer_ap: Option<String>,
    mls_type: Option<String>,
    mls_to: Option<String>,
    mls_sent_at: Option<time::OffsetDateTime>,
    mls_ended: bool,
    mls_outcome: Option<String>,
    mls_target: Option<String>,
    mls_instance_id: Option<String>,
    errors: Value,
}

impl Doc {
    /// As `correction!` has it.
    fn is_correction(&self) -> bool {
        self.tdd_uuid.is_some() && self.tdd_report_no == 0
    }
}

/// A Singaporean sale whose data IRAS does not have yet: nothing else of that country is ever `pending`.
fn owed_to_iras(fta_state: &str, sender: &str) -> bool {
    fta_state == "pending" && sender.starts_with("0195:")
}

#[derive(sqlx::FromRow)]
struct Row {
    direction: String,
    state: String,
    report_only: bool,
    mls_rejected: bool,
    kind: String,
    sender: String,
    sender_country: Option<String>,
    receiver: String,
    doctype: String,
    process: String,
    sbdh_instance_id: String,
    send_no: i32,
    payload: Vec<u8>,
    envelope_bytes: Option<i32>,
    tdd: Option<Vec<u8>>,
    tdd_instance_id: Option<String>,
    tdd_attempt: i32,
    tdd_kind: Option<String>,
    tdd_uuid: Option<Uuid>,
    tdd_report_no: i32,
    report_there: bool,
    tdd_withdraw: Option<Vec<u8>>,
    tdd_withdraw_instance_id: Option<String>,
    tdd_withdraw_attempt: i32,
    acknowledged_at: Option<time::OffsetDateTime>,
    created_at: time::OffsetDateTime,
    peer_ap: Option<String>,
    mls_type: Option<String>,
    mls_to: Option<String>,
    mls_sent_at: Option<time::OffsetDateTime>,
    mls_ended: bool,
    mls_outcome: Option<String>,
    mls_target: Option<String>,
    mls_instance_id: Option<String>,
    errors: Option<Vec<u8>>,
    fta_state: String,
    has_receipt: bool,
    has_tdd_receipt: bool,
    has_tdd_withdraw_receipt: bool,
    cancelled: bool,
}

async fn load(st: &AppState, id: Uuid) -> Result<Doc, Outcome> {
    let row: Option<Row> = sqlx::query_as(concat!(
        "SELECT direction, state, report_only, mls_rejected, kind, sender, sender_country, receiver, doctype, process,
                sbdh_instance_id, send_no, envelope_bytes, ",
        unless_large!("payload"),
        ", ",
        unless_large!("tdd"),
        ", ",
        unless_large!("tdd_withdraw"),
        ", tdd_instance_id, tdd_attempt, tdd_kind, tdd_uuid, tdd_report_no, NOT ",
        report_absent!(),
        " AS report_there,
                tdd_withdraw_instance_id, tdd_withdraw_attempt, acknowledged_at, created_at, peer_ap, mls_type,
                mls_to, mls_sent_at, mls_ended_at IS NOT NULL AS mls_ended, mls_outcome, mls_target, mls_instance_id,
                errors, fta_state,
                receipt IS NOT NULL AS has_receipt,
                tdd_receipt IS NOT NULL AS has_tdd_receipt,
                tdd_withdraw_receipt IS NOT NULL AS has_tdd_withdraw_receipt,
                EXISTS (SELECT 1 FROM clearances WHERE document_id = $1 AND state = 'cancelled') AS cancelled
         FROM documents d WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&st.db)
    .await
    .map_err(db)?;
    let Some(r) = row else {
        return Err(Outcome::Fail("document no longer exists".into()));
    };
    let open = |field: &str, b: &[u8]| st.vault.open_string(&format!("doc:{id}:{field}"), b).map_err(Outcome::from);
    Ok(Doc {
        errors: match &r.errors {
            Some(e) => serde_json::from_str(&open("errors", e)?).unwrap_or(Value::Null),
            None => Value::Array(vec![]),
        },
        direction: r.direction,
        state: r.state,
        fta_state: r.fta_state,
        report_only: r.report_only,
        mls_rejected: r.mls_rejected,
        kind: r.kind,
        sender: r.sender,
        sender_country: r.sender_country,
        receiver: r.receiver,
        doctype: r.doctype,
        process: r.process,
        sbdh_instance_id: r.sbdh_instance_id,
        send_no: r.send_no,
        payload: r.payload,
        envelope_bytes: r.envelope_bytes,
        tdd: r.tdd,
        tdd_instance_id: r.tdd_instance_id,
        tdd_attempt: r.tdd_attempt,
        tdd_kind: r.tdd_kind,
        tdd_uuid: r.tdd_uuid,
        tdd_report_no: r.tdd_report_no,
        report_there: r.report_there,
        tdd_withdraw: r.tdd_withdraw,
        tdd_withdraw_instance_id: r.tdd_withdraw_instance_id,
        tdd_withdraw_attempt: r.tdd_withdraw_attempt,
        created_at: r.created_at,
        acknowledged_at: r.acknowledged_at,
        has_receipt: r.has_receipt,
        has_tdd_receipt: r.has_tdd_receipt,
        has_tdd_withdraw_receipt: r.has_tdd_withdraw_receipt,
        cancelled: r.cancelled,
        peer_ap: r.peer_ap,
        mls_type: r.mls_type,
        mls_to: r.mls_to,
        mls_sent_at: r.mls_sent_at,
        mls_ended: r.mls_ended,
        mls_outcome: r.mls_outcome,
        mls_target: r.mls_target,
        mls_instance_id: r.mls_instance_id,
    })
}

/// A document's payload, or its TDD with this SBDH id, from wherever it is kept: a store without an answer or without
/// the object and a key this worker does not have yet are retried, damaged data is final.
async fn blob(st: &AppState, id: Uuid, field: &str, instance: Option<&str>, column: &[u8]) -> Result<String, Outcome> {
    let column = crate::blob::whole(&st.db, id, field, instance, column).await.map_err(db)?;
    st.blobs.get_string(&st.vault, &format!("doc:{id}:{field}"), &column).await.map_err(|e| match e {
        crate::blob::BlobError::Unavailable(m) => Outcome::Retry(m),
        crate::blob::BlobError::Corrupt(m) => Outcome::Fail(m),
    })
}

/// Stores a sealed value; an unreachable store is retried.
async fn put_blob(st: &AppState, id: Uuid, field: &str, plain: &[u8]) -> Result<Vec<u8>, Outcome> {
    st.blobs.put(&st.vault, &format!("doc:{id}:{field}"), plain).await.map_err(|e| Outcome::Retry(e.to_string()))
}

fn now_parts() -> (String, String, String) {
    parts(time::OffsetDateTime::now_utc())
}

/// A time as RFC 3339, its UTC date and its UTC time of day (`hh:mm:ssZ`).
fn parts(t: time::OffsetDateTime) -> (String, String, String) {
    let t = t.to_offset(time::UtcOffset::UTC);
    (
        t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
        t.format(time::macros::format_description!("[year]-[month]-[day]")).unwrap_or_default(),
        t.format(time::macros::format_description!("[hour]:[minute]:[second]Z")).unwrap_or_default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn header(
    sender: &str,
    receiver: &str,
    doctype: &Id,
    process: &Id,
    instance: &str,
    standard: &str,
    type_version: &str,
    root: &str,
    country: &str,
    mls_type: Option<&str>,
) -> Header {
    Header {
        sender: Id::participant(sender),
        receiver: Id::participant(receiver),
        document_type: doctype.clone(),
        process: process.clone(),
        instance_id: instance.into(),
        standard: standard.into(),
        type_version: type_version.into(),
        doc_type: root.into(),
        created: now_parts().0,
        country_c1: Some(country.into()),
        mls_to: None,
        mls_type: mls_type.map(str::to_string),
    }
}

/// The envelope of an outbound document.
fn document_header(st: &AppState, d: &Doc, doctype: &Id, process: &Id, country: &str) -> Header {
    let (ns, root) =
        if d.kind == "credit_note" { (ubl::CREDIT_NOTE_NS, "CreditNote") } else { (ubl::INVOICE_NS, "Invoice") };
    let partner = d.peer_ap.as_deref().is_some_and(crate::edelivery::is_peer);
    let mls_type = (!partner).then(|| d.mls_type.as_deref().unwrap_or(&st.cfg.mls_type));
    let mut h =
        header(&d.sender, &d.receiver, doctype, process, &d.sbdh_instance_id, ns, "2.1", root, country, mls_type);
    // Written twice, and the same both times: IRAS gets what the receiver got.
    if owed_to_iras(&d.fta_state, &d.sender) {
        h.created = parts(d.created_at).0;
    }
    h
}

async fn send(st: &AppState, job: &Job) -> Outcome {
    let id = job.ref_id;
    let d = match load(st, id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    // Done once the receipt is recorded. Not before, even when the receiver's MLS already moved the document
    // on: a worker that died after sending left no receipt (the evidence) and no transmission record.
    if d.direction != pipeline::OUTBOUND || d.has_receipt || matches!(d.state.as_str(), "received" | "rejected") {
        return Outcome::Done;
    }
    let (Some(doctype), Some(process)) = (Id::parse(&d.doctype), Id::parse(&d.process)) else {
        return Outcome::Fail("stored identifiers are unreadable".into());
    };
    // A database error is a retry, never a guess (the country goes into the envelope and the Peppol statistics).
    let country = match &d.sender_country {
        Some(country) => country.clone(),
        // Submitted before migration 0035: the verified participant (one at most: participants_value), never an
        // unverified claim or a sandbox one.
        None => {
            match sqlx::query_scalar("SELECT country FROM participants WHERE lower(value) = lower($1) AND status NOT IN ('deleted', 'unverified', 'sandbox')")
                .bind(&d.sender)
                .fetch_optional(&st.db)
                .await
            {
                Ok(country) => country.unwrap_or_else(|| "AE".into()),
                Err(e) => return db(e),
            }
        }
    };
    // Stored for an access point outside Peppol (`pipeline::submit`).
    let partner = d.peer_ap.as_deref().filter(|p| crate::edelivery::is_peer(p));
    let transmission = document_transmission(d.send_no);
    let delivered = match load_acceptance(st, (id, &transmission)).await {
        Ok(Some(delivered)) => delivered,
        Ok(None) if d.cancelled => {
            let why = "cancelled at the tax authority before it was sent";
            return Outcome::FailFor(why.into(), Failure::cancelled_at_the_authority());
        }
        Ok(None) => {
            let h = document_header(st, &d, &doctype, &process, &country);
            let ep = match partner {
                Some(peer) => match crate::edelivery::endpoint(st, peer, &d.receiver) {
                    Ok(ep) => Ok(ep),
                    // The operator's to mend, however long that takes.
                    Err(why) => {
                        tracing::warn!(%id, "{why}; the document waits");
                        return match told_that_it_waits(st, job, &why).await {
                            Ok(()) => Outcome::Defer(Duration::from_secs(600)),
                            Err(e) => db(e),
                        };
                    }
                },
                None => transport::resolve(st, &h.receiver, &doctype, &process).await,
            };
            let ep = match ep {
                Ok(ep) => ep,
                // (Not one that has gone out before: its receiver may have it. `peer_ap`: where this one went.)
                Err(SendError::Unregistered(why))
                    if d.peer_ap.is_none()
                        && d.fta_state != "not_required"
                        && corner5::of(&d.sender).is_some_and(|a| a.country == "SK") =>
                {
                    return reported_only(st, job, &why).await;
                }
                Err(e) => return e.into(),
            };
            if matches!(d.state.as_str(), "delivered" | "failed")
                && partner.is_none()
                && ep.cert.common_name() != d.peer_ap
            {
                // Its receiver has taken or refused it and only the receipt is missing: another access point would take the
                // document for a new one.
                return Outcome::Fail("the receiver has moved to another access point".into());
            }
            let bare = ep.partner.as_ref().is_some_and(|p| p.bare);
            let room = &mut match room(st, job, d.envelope_bytes).await {
                Ok(room) => room,
                Err(o) => return o,
            };
            let sbd = match blob(st, id, "payload", None, &d.payload).await {
                Ok(text) => if bare { text } else { sbdh::wrap(&h, &text) }.into_bytes(),
                Err(o) => return o,
            };
            let bytes = sbd.len();
            // Recorded after preflight and quota admission, right before HTTP POST: the receiver's MLS may
            // arrive before this job has recorded the receipt, and only that access point may answer.
            let send_no = d.send_no;
            let sent = match transport::post_with_preflight(
                st,
                (id, &transmission),
                &ep,
                &h.sender,
                &h.receiver,
                &doctype,
                &process,
                sbd,
                |going| async move {
                    AppState::on_its_way(room);
                    goes(record_dispatch(st, job, send_no, &going, bytes).await)
                },
            )
            .await
            {
                Ok(d) => Ok(d),
                Err(transport::PostError::Send(e)) => Err(e),
                Err(transport::PostError::LeaseLost) => return Outcome::LeaseLost,
                // Being cancelled at the tax authority: looked at again once that is over.
                Err(transport::PostError::Aborted) => return Outcome::Defer(Duration::from_secs(60)),
            };
            match duplicate(st, (id, &transmission), sent).await {
                Ok(delivered) => delivered,
                Err(e) => return e.into(),
            }
        }
        Err(o) => return o,
    };
    let sealed = match put_blob(st, id, "receipt", delivered.receipt.as_bytes()).await {
        Ok(s) => s,
        Err(o) => return o,
    };
    let ref_digests = transport::digests_json(&delivered.ref_digests);
    let mut committing = false;
    let mut updated = 0u64;
    let recorded = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        // (With the transmission that the receipt is about: a status message may have named an earlier one meanwhile, and
        // then that access point has the document too. The time of that answer is not this one's.)
        let cur: Option<(String, bool, Option<Vec<String>>)> = sqlx::query_as(
            "UPDATE documents SET as4_message_id = $2, receipt = $3, peer_ap = $4,
                    mls_received_at = CASE WHEN peer_ap = $4 THEN mls_received_at END,
                    sent_ref_digests = coalesce(sent_ref_digests, $5), send_no = $6, sbdh_instance_id = $7
              WHERE id = $1 AND receipt IS NULL
              RETURNING state, (mls_rejected OR report_stands) AND NOT undelivered,
                        CASE WHEN sent_at IS NULL THEN ARRAY(SELECT e.peer_ap FROM earlier_transmissions e
                            WHERE e.document_id = $1 AND e.confirmed_at IS NOT NULL AND e.peer_ap <> $4) END",
        )
        .bind(id)
        .bind(&delivered.message_id)
        .bind(&sealed)
        .bind(&delivered.peer)
        .bind(&ref_digests)
        .bind(d.send_no)
        .bind(&d.sbdh_instance_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((cur_state, refused, others)) = cur {
            updated = 1;
            for other in others.into_iter().flatten() {
                count_in(&mut tx, &other, &d.doctype, &d.process, &d.sender, &country).await?;
            }
            let detail = if delivered.duplicate {
                format!(
                    "access point {} already had it (signed EBMS:4001 notice; the first receipt was lost)",
                    delivered.peer
                )
            } else {
                format!("signed AS4 receipt from access point {}", delivered.peer)
            };
            if cur_state == "failed" && !refused {
                // Late acceptance superseded an exhausted transport failure; never override a receiver MLS rejection.
                sqlx::query("UPDATE documents SET state = 'validated', updated_at = now() WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            if cur_state == "delivered" {
                pipeline::record_event_in(&mut tx, st, id, "sent", Some(&detail)).await?;
            } else {
                pipeline::transition_in(&mut tx, st, id, Some("sent"), None, Some(&detail)).await?;
            }
            pipeline::arrived_after_all_in(&mut tx, st, id).await?;
            settle_in(&mut tx, st, id, delivered.accepted_at).await?;
        }
        committing = true;
        tx.commit().await
    };
    match recorded.await {
        Ok(()) => {
            if updated == 0 {
                let _ = st.blobs.delete(&sealed).await;
            }
            Outcome::Done
        }
        Err(e) => {
            // After an error from COMMIT the receipt may be recorded (the answer lost): it stays.
            if !committing {
                let _ = st.blobs.delete(&sealed).await;
            }
            db(e)
        }
    }
}

/// One event for each reason a document waits for (kept in `last_error` until then), not one at every look.
async fn told_that_it_waits(st: &AppState, job: &Job, why: &str) -> Result<(), sqlx::Error> {
    let mut tx = st.db.begin().await?;
    fence(&mut tx, job).await?;
    let new = sqlx::query("UPDATE jobs SET last_error = $2 WHERE id = $1 AND last_error IS DISTINCT FROM $2")
        .bind(job.id)
        .bind(why)
        .execute(&mut *tx)
        .await?;
    if new.rows_affected() == 1 {
        let note = format!("{why}: the document waits until the operator has mended it");
        transition_in(&mut tx, st, job.ref_id, None, None, Some(&note)).await?;
    }
    tx.commit().await
}

/// What is owed once the receiver's access point has a document: Peppol's statistics and, for a Singaporean sale, its
/// submission to IRAS. Once per document (`sent_at`): with the receipt, or after the attempts to get one ran out, with a
/// positive MLS.
pub(crate) async fn settle_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    at: Option<time::OffsetDateTime>,
) -> Result<(), sqlx::Error> {
    let row: Option<(String, String, String, String, String, String)> = sqlx::query_as(
        "UPDATE documents d SET sent_at = coalesce($2, now()) WHERE id = $1 AND sent_at IS NULL
         RETURNING sender, doctype, process, fta_state, coalesce(peer_ap, ''),
                   coalesce(sender_country, (SELECT country FROM participants WHERE lower(value) = lower(d.sender)
                                                AND status NOT IN ('deleted', 'unverified', 'sandbox')), 'AE')",
    )
    .bind(id)
    .bind(at)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((sender, doctype, process, fta_state, peer, country)) = row else { return Ok(()) };
    count_in(conn, &peer, &doctype, &process, &sender, &country).await?;
    if !owed_to_iras(&fta_state, &sender) {
        return Ok(());
    }
    if st.cfg.iras.is_some() {
        return pipeline::enqueue_in(conn, pipeline::JOB_IRAS, id, 0).await;
    }
    let note = "not submitted to IRAS: IRAS_REPORTING is off";
    failure::keep_of_report_in(conn, st, id, &Failure::unsent(None).of_report(&sender)).await?;
    transition_in(conn, st, id, None, Some("failed"), Some(note)).await
}

/// A document that `peer` has received from us, in Peppol's statistics.
async fn count_in(
    conn: &mut Conn,
    peer: &str,
    doctype: &str,
    process: &str,
    sender: &str,
    country: &str,
) -> Result<(), sqlx::Error> {
    let (Some(doctype), Some(process)) = (Id::parse(doctype), Id::parse(process)) else { return Ok(()) };
    if crate::edelivery::is_peer(peer) {
        return Ok(());
    }
    let end_user = Some((sender, country));
    crate::peppol_reporting::record_tx_in(conn, peer, &doctype, &process, Some(country), end_user).await
}

/// `peer` confirms a transmission of a document of ours (its SBDH id) that is not the last one, or went to another
/// access point after it. The receiver has the document: that transmission is the one that counts from now on, and
/// nobody else gets the document any more, unless the last one has its receipt already; then two access points have it.
/// False: it never went there.
pub(crate) async fn confirmed_earlier_in(
    conn: &mut Conn,
    id: Uuid,
    instance: &str,
    peer: &str,
) -> Result<bool, sqlx::Error> {
    let first: Option<bool> = sqlx::query_scalar(
        "SELECT confirmed_at IS NULL FROM earlier_transmissions WHERE document_id = $1 AND instance_id = $2 AND peer_ap = $3",
    )
    .bind(id)
    .bind(instance)
    .bind(peer)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(first) = first else { return Ok(false) };
    sqlx::query(
        "UPDATE earlier_transmissions SET confirmed_at = now()
          WHERE document_id = $1 AND instance_id = $2 AND peer_ap = $3 AND confirmed_at IS NULL",
    )
    .bind(id)
    .bind(instance)
    .bind(peer)
    .execute(&mut *conn)
    .await?;
    let counts = sqlx::query(concat!(
        "WITH kept AS (",
        keep_transmission!("documents WHERE id = $1 AND receipt IS NULL AND peer_ap IS NOT NULL"),
        ")
         UPDATE documents d SET send_no = e.send_no, sbdh_instance_id = e.instance_id, peer_ap = e.peer_ap, as4_timestamp = e.sent_at
           FROM earlier_transmissions e
          WHERE d.id = $1 AND d.receipt IS NULL AND e.document_id = d.id AND e.instance_id = $2 AND e.peer_ap = $3"
    ))
    .bind(id)
    .bind(instance)
    .bind(peer)
    .execute(&mut *conn)
    .await?;
    if counts.rows_affected() == 0 && first {
        let (sender, doctype, process, country): (String, String, String, String) = sqlx::query_as(
            "SELECT sender, doctype, process, coalesce(sender_country, 'AE') FROM documents WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        count_in(conn, peer, &doctype, &process, &sender, &country).await?;
    }
    Ok(true)
}

/// As [`answers`] knows it.
pub(crate) const IRAS: &str = "iras";

/// Singapore: whether IRAS takes a sale `d` from here. Technical playbook, access point services 5.8 and 5.9: at every
/// submission. (`exempt`: `myinvois::EXEMPT`. One that is to leave does so when its last sales have gone: [`owes_iras`].)
macro_rules! for_iras {
    () => {
        "EXISTS (SELECT 1 FROM participants p
                  WHERE p.client_id = d.client_id AND lower(p.value) = lower(d.sender)
                    AND p.status IN ('registered', 'deleting', 'delete_failed') AND p.tax_id <> 'exempt'
                    AND p.country = 'SG' AND 'pint-sg' = ANY(p.specifications))"
    };
}
pub(crate) use for_iras;

/// Singapore: IRAS gets the envelope that the receiver's access point has signed for or confirmed by its MLS (`iras`).
async fn report_to_iras(st: &AppState, job: &Job) -> Outcome {
    let id = job.ref_id;
    if let Err(e) = crate::sandbox::guard(st, id).await {
        return e.into();
    }
    let d = match load(st, id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    if !owed_to_iras(&d.fta_state, &d.sender) || !(d.has_receipt || d.state == "delivered") {
        return Outcome::Done;
    }
    let (Some(to), Some(doctype), Some(process)) = (&st.cfg.iras, Id::parse(&d.doctype), Id::parse(&d.process)) else {
        return Outcome::Fail("IRAS_REPORTING is off, or the stored identifiers are unreadable".into());
    };
    let activated = concat!("SELECT EXISTS (SELECT 1 FROM documents d WHERE d.id = $1 AND ", for_iras!(), ")");
    let activated: Result<bool, sqlx::Error> = sqlx::query_scalar(activated).bind(id).fetch_one(&st.db).await;
    match activated {
        Ok(true) => {}
        Ok(false) => {
            return Outcome::Fail(format!(
                "nothing sent to IRAS: {} is not registered here any more, or no longer for IRAS (its tax_id)",
                d.sender
            ));
        }
        Err(e) => return db(e),
    }
    let h = document_header(st, &d, &doctype, &process, d.sender_country.as_deref().unwrap_or("SG"));
    let room = &mut match room(st, job, d.envelope_bytes).await {
        Ok(room) => room,
        Err(o) => return o,
    };
    let envelope = match blob(st, id, "payload", None, &d.payload).await {
        Ok(text) => sbdh::wrap(&h, &text),
        Err(o) => return o,
    };
    AppState::on_its_way(room);
    let mut refused = None;
    let (fta, detail) = match crate::iras::submit(st, to, &d.sender, &d.sbdh_instance_id, envelope).await {
        Ok(Verdict::Accepted(acknowledgement)) => ("accepted", format!("acknowledged by IRAS: {acknowledgement}")),
        Ok(Verdict::Rejected(why)) => {
            refused = Some(Failure::report_refused(&d.sender).because([Reason::new(None, &why)]));
            ("rejected", format!("refused by IRAS: {why}"))
        }
        Err((why, after)) => return Outcome::Unanswered { who: IRAS.into(), why, after: after.unwrap_or_default() },
    };
    let recorded = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        if let Some(refused) = &refused {
            failure::keep_of_report_in(&mut tx, st, id, refused).await?;
        }
        pipeline::transition_in(&mut tx, st, id, None, Some(fta), Some(&detail)).await?;
        tx.commit().await
    };
    match recorded.await {
        Ok(()) => Outcome::Done,
        Err(e) => db(e),
    }
}

/// Slovakia (SA 1.2.2 §5.5): an invoice whose buyer is not on Peppol is reported all the same (by its `report` job, which
/// waits for nothing here), and nothing is sent. For good, so not at one word of a DNS that has a bad moment: the lookup
/// has to say so [`LOOKS`] times in a row, and the job's last error counts them.
async fn reported_only(st: &AppState, job: &Job, why: &str) -> Outcome {
    let look = |n: u32| format!("{why} (look {n} of {LOOKS})");
    let last: Option<String> =
        match sqlx::query_scalar("SELECT last_error FROM jobs WHERE id = $1").bind(job.id).fetch_one(&st.db).await {
            Ok(last) => last,
            Err(e) => return db(e),
        };
    let looks = (1..LOOKS).find(|n| last.as_deref() == Some(&look(*n))).unwrap_or(0) + 1;
    if looks < LOOKS {
        // Nothing has failed: the job looks again. (All of it at once: whoever takes over from this worker waits too.)
        let counted = sqlx::query(concat!(
            "UPDATE jobs SET last_error = $3, run_at = now() + make_interval(secs => $4), wake_from = 'infinity', attempts = attempts - 1,
                    waits_for = $5
              WHERE ",
            held!()
        ))
        .bind(job.id)
        .bind(job.lease)
        .bind(look(looks))
        .bind(BETWEEN_LOOKS.as_secs_f64())
        .bind(transport::REGISTRATION)
        .execute(&st.db);
        return match counted.await {
            Ok(_) => Outcome::Defer(BETWEEN_LOOKS),
            Err(e) => db(e),
        };
    }
    let done = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        sqlx::query("UPDATE documents SET report_only = true WHERE id = $1").bind(job.ref_id).execute(&mut *tx).await?;
        let note = format!("{why}: only reported; the invoice has to reach the buyer another way");
        pipeline::transition_in(&mut tx, st, job.ref_id, None, None, Some(&note)).await?;
        tx.commit().await
    };
    match done.await {
        Ok(()) => Outcome::Done,
        Err(e) => db(e),
    }
}

const LOOKS: u32 = 3;
/// Every name server on the way keeps "no such name" for 15 minutes (the SML zone's SOA record): each look is past them.
const BETWEEN_LOOKS: Duration = Duration::from_secs(20 * 60);

/// The clock of the answer to a message that goes out at `$at`, by the job `$job` (`levels`). The time of its first
/// transmission stays, as the other side may have that one, and only its receipt was lost. What the operator has sent
/// again has a job, and a clock, of its own, unless the other side has answered (`$answered`) before it goes out.
macro_rules! clock {
    ($answered:literal, $at:literal, $job:literal) => {
        concat!(
            "as4_timestamp = CASE WHEN ",
            $answered,
            " IS NOT NULL OR as4_job = ",
            $job,
            " AND as4_timestamp IS NOT NULL THEN as4_timestamp ELSE ",
            $at,
            " END, as4_job = ",
            $job
        )
    };
}

/// Records the access point a document goes to, only while this claim holds the job: a worker that lost its lease
/// (stalled, partitioned) must not overwrite what the current holder recorded, or the MLS from the access point that has
/// the document would be ignored. False, and nothing is recorded, when its cancellation at the tax authority was asked
/// for (`myinvois::request_cancel` holds the same row). With what the service levels are measured from (`levels`,
/// as in [`clock!`]). The access point that the receiver has left since the last attempt is kept with the time of its own:
/// it may have the document, and say so yet. The next one has a clock of its own too.
async fn record_dispatch(
    st: &AppState,
    job: &Job,
    send_no: i32,
    going: &transport::Dispatch,
    bytes: usize,
) -> Result<bool, sqlx::Error> {
    let mut tx = st.db.begin().await?;
    fence(&mut tx, job).await?;
    // Confirmed or refused by another one since this job looked for the receiver: `send` looks again. (A worker of release
    // 2.1.0 does not count that a document goes out, but writes down when it did. Unless it was refused since, one that
    // did has no answer.)
    let recorded = sqlx::query(concat!(
        "WITH before AS (SELECT id, send_no, peer_ap, sbdh_instance_id, as4_timestamp FROM documents
                          WHERE id = $1 AND send_no = $7 AND (state NOT IN ('delivered', 'failed') OR peer_ap = $2) FOR UPDATE),
              kept AS (",
        keep_transmission!("before WHERE peer_ap <> $2"),
        ")
         UPDATE documents SET peer_ap = $2, send_tried_at = $3,
                as4_timestamp = CASE WHEN mls_received_at IS NOT NULL OR as4_job = $6 AND as4_timestamp IS NOT NULL AND peer_ap = $2
                                     THEN as4_timestamp ELSE $4 END, as4_job = $6,
                envelope_bytes = CASE WHEN envelope_bytes IS NOT NULL THEN $5 END,
                send_unanswered = 1 + greatest(send_unanswered, (send_refusal IS NULL AND (as4_timestamp IS NOT NULL
                    OR send_unanswered IS NULL AND peer_ap IS NOT NULL AND NOT starts_with(peer_ap, 'edelivery:')))::int)
          WHERE id = (SELECT id FROM before)"
    ))
    .bind(job.ref_id)
    .bind(&going.peer)
    .bind(job.first_attempt)
    .bind(going.timestamp)
    .bind(bytes as i32)
    .bind(job.id)
    .bind(send_no)
    .execute(&mut *tx)
    .await?;
    if recorded.rows_affected() == 0 {
        return Ok(false);
    }
    let cancelled: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM clearances WHERE document_id = $1 AND (state = 'cancelled' OR cancel_reason IS NOT NULL))",
    )
    .bind(job.ref_id)
    .fetch_one(&mut *tx)
    .await?;
    if !cancelled {
        tx.commit().await?;
    }
    Ok(!cancelled)
}

/// Whether a document is sent to an eDelivery partner, and there without an SBDH: then a report has no transport header to
/// name.
fn of_partner(st: &AppState, d: &Doc) -> (bool, bool) {
    let peer = d.peer_ap.as_deref().filter(|p| d.direction == pipeline::OUTBOUND && crate::edelivery::is_peer(p));
    (peer.is_some(), peer.is_some_and(|p| crate::edelivery::bare(st, p)))
}

/// The authority's corner 5 as a Peppol participant and its SPID value.
fn c5(st: &AppState, a: &Authority) -> Result<(String, String), Outcome> {
    let p = st.cfg.c5.get(a.country).ok_or_else(|| {
        // Only the test stage starts without the UAE's: nobody will know it later. In production this is a worker for
        // another country alone, while the settings are rolled out.
        if a.country == "AE" && st.cfg.stage == crate::config::Stage::Test {
            return Outcome::Fail(format!("{} is not configured", a.setting));
        }
        // Not a failure of the report: during a rollout another worker knows the authority already.
        tracing::warn!(setting = a.setting, "a report waits for a worker with this setting");
        Outcome::Defer(Duration::from_secs(60))
    })?;
    let spid =
        p.strip_prefix("0242:").ok_or_else(|| Outcome::Fail(format!("{} must be 0242:<SPID>", a.setting)))?.to_string();
    Ok((p.clone(), spid))
}

/// Corner 5's access point refused a report for good. One that replaces an earlier document's is still owed
/// (`Refused::owes_report`), unless corner 5 has an earlier attempt at it, or may have one.
async fn still_owed(st: &AppState, job: &Job) -> Result<(), Outcome> {
    let undone = async {
        let mut tx = st.db.begin().await?;
        fence(&mut tx, job).await?;
        sqlx::query("SELECT 1 FROM documents WHERE id = $1 FOR UPDATE").bind(job.ref_id).execute(&mut *tx).await?;
        sqlx::query(concat!(
            "UPDATE documents d SET tdd_dispatched_at = NULL WHERE id = $1 AND tdd_receipt IS NULL AND ",
            correction!(),
            " AND NOT EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = d.id AND a.report_no = d.tdd_report_no AND a.kind <> 'W'
                                 AND (a.mls_code IN ('AP', 'AB') OR a.dispatched_at IS NOT NULL AND NOT ",
            refused_at_the_door!(),
            "))"
        ))
        .bind(job.ref_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    };
    undone.await.map_err(db)
}

pub(crate) const ANSWERED_BEFORE: &str = "the tax authority has answered an earlier attempt at this report";

/// The end of a report that does not go out (any more). When corner 5 has answered an earlier attempt at it the document says so
/// already (`ap::on_mls`), unless release 2.0.0 took that answer.
async fn not_repeated(st: &AppState, job: &Job) -> Outcome {
    let over = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        let open: bool = sqlx::query_scalar(
            "SELECT fta_state = 'pending' AND NOT mls_rejected AND NOT (direction = 'outbound' AND state = 'rejected')
               FROM documents WHERE id = $1 FOR UPDATE",
        )
        .bind(job.ref_id)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(code) = pipeline::settled_in(&mut tx, job.ref_id).await?.filter(|_| open) {
            pipeline::answered_in(&mut tx, st, job.ref_id, &code, ANSWERED_BEFORE).await?;
        }
        tx.commit().await
    };
    over.await.map_or_else(db, |()| Outcome::Done)
}

/// The authority a report goes to.
fn authority(reporter: &str) -> Result<&'static Authority, Outcome> {
    corner5::of(reporter).ok_or_else(|| Outcome::Fail(format!("no tax authority gets reports from {reporter}")))
}

async fn report(st: &AppState, job: &Job) -> Outcome {
    let id = job.ref_id;
    // The corner-5 sender never acts for a sandbox document, however it got here.
    if let Err(e) = crate::sandbox::guard(st, id).await {
        return e.into();
    }
    let d = match load(st, id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    let outbound = d.direction == pipeline::OUTBOUND;
    // Reported already (a retry after the transition), or nothing to report.
    // Done once corner 5's receipt is recorded (its confirmation may come first, when a worker died after
    // sending), or when there is nothing to report.
    if d.has_tdd_receipt
        || matches!(d.fta_state.as_str(), "not_required" | "withdrawn")
        || (outbound && d.state == "rejected")
    {
        return Outcome::Done;
    }
    let reporter = if outbound { &d.sender } else { &d.receiver };
    let a = match authority(reporter) {
        Ok(a) => a,
        Err(o) => return o,
    };
    let doctype = Id::new(tdd::DOCUMENT_TYPE_SCHEME, a.document_type);
    let process = Id::new("cenbii-procid-ubl", tdd::PROFILE_ID);
    let transmission = tdd_transmission(d.tdd_attempt);
    let delivered = match load_acceptance(st, (id, &transmission)).await {
        Ok(Some(delivered)) => delivered,
        Ok(None) => {
            // Only skip submitting when C3 rejected (or the issuer cancelled) before any of it can have arrived. After
            // an attempt without an answer C5 may already hold this TDD (lost-receipt crash window): finish/reconcile
            // with C5 (receipt or signed EBMS:4001) so report_withdraw runs reliably. A correction's report goes out
            // all the same: it stands for the refused document's, which corner 5 has, and its withdrawal follows.
            // (Corner 5 may have answered the attempt that this one repeats before it goes out.)
            let answered = matches!(d.fta_state.as_str(), "accepted" | "rejected");
            let dropped = outbound && d.mls_rejected && !d.is_correction();
            if !d.report_there && (answered || dropped) {
                return not_repeated(st, job).await;
            }
            let (c5_participant, c5_spid) = match c5(st, a) {
                Ok(v) => v,
                Err(o) => return o,
            };
            let room = &mut match room(st, job, d.envelope_bytes).await {
                Ok(room) => room,
                Err(o) => return o,
            };
            // Build once per attempt; retries resend the same report (same SBDH instance id, so C5 can drop duplicates).
            let (xml, instance) = match (&d.tdd, d.tdd_instance_id.clone()) {
                (Some(stored), Some(i)) => match blob(st, id, "tdd", Some(&i), stored).await {
                    Ok(x) => (x, i),
                    Err(o) => return o,
                },
                _ => {
                    let failed = !outbound && d.state == "rejected";
                    let type_code = pipeline::report_kind(d.tdd_kind.as_deref(), d.tdd_attempt, failed);
                    let (partner, bare) = of_partner(st, &d);
                    let scope = a.scope(outbound, d.report_only, partner, &d.receiver);
                    let (_, date, time) = now_parts();
                    let (_, received_on, received_at) = parts(d.created_at);
                    let uuid = d.tdd_uuid.unwrap_or(id);
                    let reporter = if outbound { d.sender.clone() } else { d.receiver.clone() };
                    let (sbdh_id, spid, c5) = (d.sbdh_instance_id.clone(), st.spid.clone(), c5_spid.clone());
                    let payload = match blob(st, id, "payload", None, &d.payload).await {
                        Ok(text) => text,
                        Err(o) => return o,
                    };
                    // Reading and copying a large invoice is CPU work, and takes many times its size: in turns.
                    let built = st.compute(move || {
                        let (ubl, source) = ubl::for_report(&payload).map_err(|_| {
                            "the received document is not XML; no Tax Data Document can carry it".to_string()
                        })?;
                        if type_code == "R" && a.country == "AE" {
                            let Some(u) = ubl.as_ref() else {
                                return Err(
                                    "cannot build Resubmit TDD (TDT-006=R): document is not valid UBL XML".to_string(),
                                );
                            };
                            if let Err(missing) = tdd::validate_reported_document(u, &source) {
                                return Err(format!(
                                    "cannot build Resubmit TDD (TDT-006=R): source invoice is missing required reporting fields: {}",
                                    missing.join(", ")
                                ));
                            }
                        }
                        let r = tdd::Reporting {
                            role: if outbound { tdd::Role::Sender } else { tdd::Role::Receiver },
                            type_code,
                            scope,
                            reporter: &reporter,
                            c5_id: &c5,
                            representative_id: &spid,
                            transport_header_id: (!bare).then_some(sbdh_id.as_str()),
                            date: &date,
                            time: &time,
                        };
                        a.report(&r, uuid, (&received_on, &received_at), ubl.as_ref(), &source)
                    })
                    .await;
                    let xml = match built {
                        Ok(Ok(xml)) => xml,
                        Ok(Err(msg)) => return Outcome::Fail(msg),
                        Err(e) => {
                            tracing::error!(%id, error = %e, "building a Tax Data Document");
                            return Outcome::Retry("internal error".into());
                        }
                    };
                    let instance = Uuid::new_v4().to_string();
                    let sealed = match put_blob(st, id, "tdd", xml.as_bytes()).await {
                        Ok(s) => s,
                        Err(o) => return o,
                    };
                    // One report per document attempt: store on documents and in immutable tdd_attempts atomically.
                    let stored = async {
                        let mut tx = st.db.begin().await?;
                        let rows = sqlx::query(concat!(
                            "UPDATE documents SET tdd = $2, tdd_instance_id = $3
                              WHERE id = $1 AND tdd IS NULL AND tdd_attempt = $4
                                AND fta_state NOT IN ('not_required', 'withdrawn')
                                AND NOT (direction = 'outbound' AND (state = 'rejected' OR mls_rejected AND NOT ",
                            correction!(),
                            "))"
                        ))
                        .bind(id)
                        .bind(&sealed)
                        .bind(&instance)
                        .bind(d.tdd_attempt)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                        if rows == 1 {
                            sqlx::query(
                                "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, xml, report_no)
                                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                                 ON CONFLICT (document_id, transmission_key) DO NOTHING",
                            )
                            .bind(id)
                            .bind(d.tdd_attempt)
                            .bind(type_code)
                            .bind(&transmission)
                            .bind(&instance)
                            .bind(&sealed)
                            .bind(d.tdd_report_no)
                            .execute(&mut *tx)
                            .await?;
                        }
                        tx.commit().await?;
                        Ok::<u64, sqlx::Error>(rows)
                    }
                    .await;
                    match stored {
                        Ok(1) => (xml, instance),
                        Ok(_) => {
                            let _ = st.blobs.delete(&sealed).await;
                            let skip: Result<bool, _> = sqlx::query_scalar(concat!(
                                "SELECT fta_state IN ('not_required', 'withdrawn')
                                     OR (direction = 'outbound' AND (state = 'rejected' OR mls_rejected AND NOT ",
                                correction!(),
                                "))
                                   FROM documents WHERE id = $1"
                            ))
                            .bind(id)
                            .fetch_one(&st.db)
                            .await;
                            return match skip {
                                Ok(true) => Outcome::Done,
                                Ok(false) => Outcome::Retry("another worker built the Tax Data Document first".into()),
                                Err(e) => db(e),
                            };
                        }
                        Err(e) => {
                            if pipeline::surely_unwritten(&e) {
                                let _ = st.blobs.delete(&sealed).await;
                            }
                            return db(e);
                        }
                    }
                }
            };
            // Per UAE DCTCE SA 1.0.5 (§3.2, §4.2, §5.2, §7.2, §15.5) and EIA 1.0.0 (§4.1), and the architectures of
            // Oman and Slovakia, every TDD/TDS sent to C5 MUST use TypeVersion=1.0 and MLS_TYPE=ALWAYS_SEND.
            let h = header(
                reporter,
                &c5_participant,
                &doctype,
                &process,
                &instance,
                a.namespace,
                "1.0",
                "TaxData",
                a.country,
                Some("ALWAYS_SEND"),
            );
            let ep = match transport::resolve(st, &h.receiver, &doctype, &process).await {
                Ok(ep) => ep,
                Err(e) => return unfound(e),
            };
            let sbd = sbdh::wrap(&h, &xml).into_bytes();
            let bytes = sbd.len();
            let (tx_key_ref, instance_ref) = (transmission.as_str(), instance.as_str());
            // Persist dispatch intent AFTER preflight and quota admission, immediately before HTTP POST,
            // with a final locked rejection check so a busy quota deferral never creates a false marker.
            let sent = match transport::post_with_preflight(
                st,
                (id, tx_key_ref),
                &ep,
                &h.sender,
                &h.receiver,
                &doctype,
                &process,
                sbd,
                |transport::Dispatch { peer, timestamp }| async move {
                    AppState::on_its_way(room);
                    let mut tx = match st.db.begin().await {
                        Ok(t) => t,
                        Err(e) => {
                            tracing::error!(error = %e, "job database error");
                            return Err(transport::PostError::Send(SendError::Transient("database unavailable".into())));
                        }
                    };
                    if let Err(e) = fence(&mut tx, job).await {
                        return Err(if matches!(e, sqlx::Error::RowNotFound) {
                            transport::PostError::LeaseLost
                        } else {
                            tracing::error!(error = %e, "job database error");
                            transport::PostError::Send(SendError::Transient("database unavailable".into()))
                        });
                    }
                    // `rejected` after it was sent: a corrected document has taken its place. Or corner 5 has answered the attempt
                    // that this one repeats (`pipeline::settled_in`).
                    let unwanted = async {
                        let unwanted: bool = sqlx::query_scalar(concat!(
                            "SELECT tdd_receipt IS NOT NULL OR tdd_instance_id IS DISTINCT FROM $2 OR ",
                            report_absent!(),
                            " AND (fta_state IN ('accepted', 'rejected')
                                   OR direction = 'outbound' AND (state = 'rejected' OR mls_rejected AND NOT ",
                            correction!(),
                            ")) FROM documents d WHERE id = $1 FOR UPDATE"
                        ))
                        .bind(id)
                        .bind(instance_ref)
                        .fetch_one(&mut *tx)
                        .await?;
                        let answer = pipeline::answer_in(&mut tx, id).await?;
                        Ok::<_, sqlx::Error>(unwanted || answer.is_some_and(|(_, about)| about != instance_ref))
                    };
                    match unwanted.await {
                        Ok(false) => {}
                        Ok(true) => return Err(transport::PostError::Aborted),
                        Err(e) => {
                            tracing::error!(error = %e, "job database error");
                            return Err(transport::PostError::Send(SendError::Transient("database unavailable".into())));
                        }
                    }
                    let marked = async {
                        sqlx::query(
                            "UPDATE documents SET tdd_peer_ap = $2, tdd_dispatched_at = coalesce(tdd_dispatched_at, now())
                              WHERE id = $1",
                        )
                        .bind(id)
                        .bind(&peer)
                        .execute(&mut *tx)
                        .await?;
                        // The last time it may have reached corner 5: `report_unanswered` counts from there.
                        sqlx::query(concat!(
                            "UPDATE tdd_attempts SET peer_ap = $2, dispatched_at = now(),
                                    unanswered = coalesce(unanswered, (dispatched_at IS NOT NULL)::int) + 1, ",
                            clock!("mls_at", "$4", "$6"),
                            ", envelope_bytes = $5
                              WHERE document_id = $1 AND transmission_key = $3",
                        ))
                        .bind(id)
                        .bind(&peer)
                        .bind(tx_key_ref)
                        .bind(timestamp)
                        .bind(bytes as i32)
                        .bind(job.id)
                        .execute(&mut *tx)
                        .await?;
                        tx.commit().await
                    }
                    .await;
                    match marked {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            tracing::error!(error = %e, "job database error");
                            Err(transport::PostError::Send(SendError::Transient("database unavailable".into())))
                        }
                    }
                },
            )
            .await
            {
                Ok(d) => Ok(d),
                Err(transport::PostError::Send(e)) => Err(e),
                Err(transport::PostError::LeaseLost) => return Outcome::LeaseLost,
                Err(transport::PostError::Aborted) => return not_repeated(st, job).await,
            };
            match duplicate(st, (id, &transmission), sent).await {
                Ok(delivered) => delivered,
                Err(e) => {
                    if matches!(e, SendError::Permanent(_) | SendError::Refused { .. })
                        && let Err(o) = still_owed(st, job).await
                    {
                        return o;
                    }
                    return e.into();
                }
            }
        }
        Err(o) => return o,
    };
    let sealed = match put_blob(st, id, "tdd_receipt", delivered.receipt.as_bytes()).await {
        Ok(s) => s,
        Err(o) => return o,
    };
    let ref_digests = transport::digests_json(&delivered.ref_digests);
    let mut committing = false;
    let mut updated = 0u64;
    let mut queued_withdraw = false;
    let recorded = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        let cur: Option<(String, bool, bool)> = sqlx::query_as(
            "UPDATE documents SET tdd_receipt = $2, tdd_peer_ap = $3, tdd_as4_message_id = $5,
                    tdd_ref_digests = coalesce(tdd_ref_digests, $6), tdd_sent_at = coalesce(tdd_sent_at, $7, now())
              WHERE id = $1 AND tdd_receipt IS NULL AND tdd_attempt = $4
              RETURNING fta_state, fta_mls_rejected, mls_rejected",
        )
        .bind(id)
        .bind(&sealed)
        .bind(&delivered.peer)
        .bind(d.tdd_attempt)
        .bind(&delivered.message_id)
        .bind(&ref_digests)
        .bind(delivered.accepted_at)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((cur_fta, fta_mls_rejected, cur_mls_rejected)) = cur {
            updated = 1;
            sqlx::query(
                "UPDATE tdd_attempts
                    SET receipt = $2,
                        peer_ap = $3,
                        as4_message_id = coalesce(as4_message_id, $5),
                        ref_digests = coalesce(ref_digests, $6),
                        sent_at = coalesce(sent_at, $7, now())
                  WHERE document_id = $1 AND transmission_key = $4",
            )
            .bind(id)
            .bind(&sealed)
            .bind(&delivered.peer)
            .bind(&transmission)
            .bind(&delivered.message_id)
            .bind(&ref_digests)
            .bind(delivered.accepted_at)
            .execute(&mut *tx)
            .await?;
            crate::peppol_reporting::record_tx_in(
                &mut tx,
                &delivered.peer,
                &doctype,
                &process,
                Some(a.country),
                Some((reporter, a.country)),
            )
            .await?;
            let resubmitted = d.tdd_attempt > 0 && d.tdd_kind.is_none();
            let kind_note = if resubmitted { "Resubmitted Tax Data Document (TDT-006=R)" } else { "Tax Data Document" };
            let (fta, detail) = match st.cfg.cluster.c5_confirmation {
                crate::config::C5Confirmation::Mls => {
                    ("reported", format!("{kind_note} delivered to the {}'s corner 5 ({})", a.name, delivered.peer))
                }
                crate::config::C5Confirmation::Receipt => (
                    "accepted",
                    format!(
                        "{kind_note} delivered to the {}'s corner 5 ({}); its signed receipt is the confirmation",
                        a.name, delivered.peer
                    ),
                ),
            };
            if cur_fta == "failed" && !fta_mls_rejected {
                // Late acceptance superseded an exhausted transport failure; never override an FTA MLS rejection.
                sqlx::query("UPDATE documents SET fta_state = 'pending', updated_at = now() WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            if !fta_mls_rejected && !matches!(cur_fta.as_str(), "rejected" | "withdrawn") {
                if cur_fta == "accepted" && fta == "reported" {
                    pipeline::record_event_in(&mut tx, st, id, "fta_reported", Some(&detail)).await?;
                } else {
                    pipeline::transition_in(&mut tx, st, id, None, Some(fta), Some(&detail)).await?;
                }
            }
            if outbound && cur_mls_rejected && cur_fta != "withdrawn" {
                pipeline::request_withdrawal_in(&mut tx, st, id).await?;
                queued_withdraw = true;
            }
        }
        committing = true;
        tx.commit().await
    };
    match recorded.await {
        Ok(()) => {
            if updated == 1 {
                crate::metrics::inc(&st.metrics.tdd_reported);
            } else {
                let _ = st.blobs.delete(&sealed).await;
            }
            if queued_withdraw {
                st.wake.notify_one();
            }
            Outcome::Done
        }
        Err(e) => {
            if !committing {
                let _ = st.blobs.delete(&sealed).await;
            }
            db(e)
        }
    }
}

const REFUSED_TOO: &str =
    "the document did not reach its receiver, and corner 5 has not taken its Tax Data Document; nothing to withdraw";

/// What corner 5 may have of a document's present report and of its withdrawal, as far as we know.
#[derive(sqlx::FromRow)]
struct AtCorner5 {
    /// The report may have arrived, also when its receipt was lost.
    sent: bool,
    /// It has refused each attempt at it, by a status message where that is the end of it (`Authority::withdraws_refused`), or
    /// at the door, or was never reached.
    refused: bool,
    /// The withdrawal in progress has gone out.
    withdrawing: bool,
    /// Corner 5's access point has signed for it, and that is still to be recorded with the document.
    signed_for: bool,
    /// Corner 5 has accepted another attempt at the withdrawal than the present one.
    taken_back: bool,
    withdrawn: bool,
    report_open: bool,
}

impl AtCorner5 {
    /// Why the withdrawal in progress is not sent, if there is nothing for it to take back. Not a report that corner 5 has
    /// refused (UAE SA 1.0.5, table 16.3 row 6), unless it stands for an earlier document's as well (Slovakia).
    fn nothing_to_withdraw(&self) -> Option<&'static str> {
        if self.signed_for || self.withdrawn && self.withdrawing && !self.taken_back {
            None
        } else if self.withdrawn || self.taken_back {
            Some("corner 5 has taken it back already")
        } else if self.refused {
            Some(REFUSED_TOO)
        } else if !self.sent {
            Some("the document did not reach its receiver, and no Tax Data Document had gone out; nothing to withdraw")
        } else {
            None
        }
    }
}

/// Locks the document: an answer of corner 5 may be coming in.
async fn at_corner_5(conn: &mut Conn, id: Uuid) -> Result<AtCorner5, sqlx::Error> {
    let sender: String = sqlx::query_scalar("SELECT sender FROM documents WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    sqlx::query_as(concat!(
        "SELECT ",
        correction!(),
        " OR tdd_receipt IS NOT NULL OR tdd_peer_ap IS NOT NULL OR tdd_dispatched_at IS NOT NULL
                OR fta_state IN ('reported', 'accepted', 'rejected', 'withdrawn')
                OR EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND tdd_report_no = 0
                            AND (transmission = 'tdd' OR transmission LIKE 'tdd-r-%'))
                OR EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = d.id AND a.report_no = d.tdd_report_no AND a.kind <> 'W'
                            AND (a.receipt IS NOT NULL OR a.dispatched_at IS NOT NULL OR a.mls_code IS NOT NULL)) AS sent,
                NOT ",
        correction!(),
        " AND coalesce((SELECT bool_and($2 AND a.mls_code IS NOT DISTINCT FROM 'RE' OR a.mls_code IS NULL AND ",
        refused_at_the_door!(),
        ")
                                  FROM tdd_attempts a WHERE a.document_id = d.id AND a.report_no = d.tdd_report_no AND a.kind <> 'W'
                                   AND (a.dispatched_at IS NOT NULL OR a.mls_code IS NOT NULL)), false) AS refused,
                tdd_withdraw_peer_ap IS NOT NULL OR tdd_withdraw_dispatched_at IS NOT NULL AS withdrawing,
                EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission =
                            CASE tdd_withdraw_attempt WHEN 0 THEN 'tdd-w' ELSE 'tdd-w-' || tdd_withdraw_attempt END) AS signed_for,
                EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = d.id AND a.report_no = d.tdd_report_no AND a.kind = 'W'
                            AND a.mls_code <> 'RE' AND a.instance_id IS DISTINCT FROM d.tdd_withdraw_instance_id) AS taken_back,
                fta_state = 'withdrawn' AS withdrawn,
                EXISTS (SELECT 1 FROM jobs WHERE kind = 'report' AND ref_id = d.id AND done_at IS NULL) AS report_open
           FROM documents d WHERE id = $1"
    ))
    .bind(id)
    .bind(corner5::of(&sender).is_some_and(|a| a.withdraws_refused))
    .fetch_one(conn)
    .await
}

async fn not_required_in(conn: &mut Conn, st: &AppState, id: Uuid, why: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE documents SET tdd_withdraw_requested_at = NULL WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    transition_in(conn, st, id, None, Some("not_required"), Some(why)).await
}

/// Corner 5 has refused the report after its withdrawal had gone out, or that too: there is nothing to take back, whatever it says to
/// the withdrawal, and if it never says anything (UAE SA 1.0.5, table 16.3 row 6). An open job of the withdrawal finds that
/// out itself.
pub(crate) async fn nothing_left_in(conn: &mut Conn, st: &AppState, id: Uuid) -> Result<(), sqlx::Error> {
    let c5 = at_corner_5(conn, id).await?;
    if !c5.refused || c5.withdrawn || c5.taken_back || pipeline::withdrawal_in_hand(conn, id).await? {
        return Ok(());
    }
    not_required_in(conn, st, id, REFUSED_TOO).await
}

/// Sends a Withdraw Tax Data Document (`TDT-006 = "W"`) to corner 5 after C3 rejects an outbound document via
/// negative MLS (`RE`), it could not be delivered, or its issuer has given it up, per UAE DCTCE SA 1.0.5 (§3.1.1–3.1.3,
/// §4.1.1–4.1.3). Waits if the initial `report` job is still in flight; if no TDD was ever delivered to corner 5,
/// marks `fta_state = 'not_required'` and skips.
async fn report_withdraw(st: &AppState, job: &Job) -> Outcome {
    let id = job.ref_id;
    if let Err(e) = crate::sandbox::guard(st, id).await {
        return e.into();
    }
    let d = match load(st, id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    // Do not return Done on `fta_state == "withdrawn"` when `tdd_withdraw_receipt` is still NULL: an early
    // C5 MLS AP can advance `fta_state` to `withdrawn` before receipt evidence and reporting commit.
    if d.direction != pipeline::OUTBOUND
        || !d.mls_rejected
        || d.has_tdd_withdraw_receipt
        || d.fta_state == "not_required"
    {
        let over = async {
            let mut tx = st.db.begin().await?;
            fence_done(&mut tx, job).await?;
            pipeline::arrived_after_all_in(&mut tx, st, id).await?;
            tx.commit().await
        };
        return over.await.map_or_else(db, |()| Outcome::Done);
    }
    // Wait for any in-flight `report` job to complete before deciding whether a Withdraw TDD is needed. (Corner 5 may
    // be away for days: a report that waits for it is looked at once a minute.)
    let report_open: Option<f64> = match sqlx::query_scalar(concat!(
        "SELECT least(greatest(extract(epoch FROM run_at - now()), 2), 60)::float8 FROM jobs
          WHERE kind = 'report' AND ref_id = $1 AND ",
        open_job!()
    ))
    .bind(id)
    .fetch_optional(&st.db)
    .await
    {
        Ok(v) => v,
        Err(e) => return db(e),
    };
    if let Some(look_again) = report_open {
        return Outcome::Defer(Duration::from_secs_f64(look_again));
    }
    if corner5::of(&d.sender).is_some_and(|a| a.country != "AE") {
        // As it is now: `d` was read before the report job was seen to be over.
        let now = async {
            let mut conn = st.db.acquire().await?;
            let owes: bool = sqlx::query_scalar(concat!(
                "SELECT ",
                correction!(),
                " AND tdd_dispatched_at IS NULL AND tdd_receipt IS NULL FROM documents WHERE id = $1"
            ))
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
            Ok::<_, sqlx::Error>((owes, pipeline::report_unanswered(&mut conn, st, id).await?))
        };
        match now.await {
            Ok((true, _)) => {
                return Outcome::Fail(
                    "the report that replaces the earlier document's never went out, and this one takes it back; document-retry sends both".into(),
                );
            }
            Ok((_, true)) => return Outcome::Defer(Duration::from_secs(15)),
            Ok(_) => {}
            Err(e) => return db(e),
        }
    }
    // A report that may have reached corner 5, also one whose receipt was lost, is taken back.
    let nothing_there: Result<Option<Outcome>, sqlx::Error> = async {
        let mut tx = st.db.begin().await?;
        fence(&mut tx, job).await?;
        let c5 = at_corner_5(&mut tx, id).await?;
        if c5.report_open {
            return Ok(Some(Outcome::Defer(Duration::from_secs(2))));
        }
        let Some(why) = c5.nothing_to_withdraw() else { return Ok(None) };
        fence_done(&mut tx, job).await?;
        if c5.withdrawn || c5.taken_back {
            // Corner 5 has accepted an earlier attempt at it after all. (`ap::on_mls` writes that down, release 2.0.0 did not when
            // corner 5 had refused a later one before.)
            pipeline::withdrawal_settled_in(&mut tx, id).await?;
            pipeline::transition_in(&mut tx, st, id, None, Some("withdrawn"), Some(why)).await?;
        } else {
            not_required_in(&mut tx, st, id, why).await?;
        }
        pipeline::arrived_after_all_in(&mut tx, st, id).await?;
        tx.commit().await?;
        Ok(Some(Outcome::Done))
    }
    .await;
    match nothing_there {
        Ok(Some(outcome)) => return outcome,
        Ok(None) => {}
        Err(e) => return db(e),
    }
    let reporter = &d.sender;
    let a = match authority(reporter) {
        Ok(a) => a,
        Err(o) => return o,
    };
    let doctype = Id::new(tdd::DOCUMENT_TYPE_SCHEME, a.document_type);
    let process = Id::new("cenbii-procid-ubl", tdd::PROFILE_ID);
    let w_transmission = tdd_withdraw_transmission(d.tdd_withdraw_attempt);
    let delivered = match load_acceptance(st, (id, &w_transmission)).await {
        Ok(Some(delivered)) => delivered,
        Ok(None) => {
            let (c5_participant, c5_spid) = match c5(st, a) {
                Ok(v) => v,
                Err(o) => return o,
            };
            let room = &mut match room(st, job, d.envelope_bytes).await {
                Ok(room) => room,
                Err(o) => return o,
            };
            let (xml, instance) = match (&d.tdd_withdraw, d.tdd_withdraw_instance_id.clone()) {
                (Some(stored), Some(i)) => match blob(st, id, "tdd_withdraw", Some(&i), stored).await {
                    Ok(x) => (x, i),
                    Err(o) => return o,
                },
                _ => {
                    let (partner, bare) = of_partner(st, &d);
                    let scope = a.scope(true, d.report_only, partner, &d.receiver);
                    let (_, date, time) = now_parts();
                    let (_, received_on, received_at) = parts(d.created_at);
                    let uuid = d.tdd_uuid.unwrap_or(id);
                    let (reporter_owned, sbdh_id, spid, c5) =
                        (d.sender.clone(), d.sbdh_instance_id.clone(), st.spid.clone(), c5_spid.clone());
                    let payload = match blob(st, id, "payload", None, &d.payload).await {
                        Ok(text) => text,
                        Err(o) => return o,
                    };
                    let build = move || {
                        let (ubl, source) = ubl::for_report(&payload)
                            .map_err(|_| "the document is not XML; no Withdraw TDD can carry it".to_string())?;
                        let r = tdd::Reporting {
                            role: tdd::Role::Sender,
                            type_code: "W",
                            scope,
                            reporter: &reporter_owned,
                            c5_id: &c5,
                            representative_id: &spid,
                            transport_header_id: (!bare).then_some(sbdh_id.as_str()),
                            date: &date,
                            time: &time,
                        };
                        a.report(&r, uuid, (&received_on, &received_at), ubl.as_ref(), &source)
                    };
                    let xml = match st.compute(build).await {
                        Ok(Ok(xml)) => xml,
                        Ok(Err(msg)) => return Outcome::Fail(msg),
                        Err(e) => {
                            tracing::error!(%id, error = %e, "building a Withdraw Tax Data Document");
                            return Outcome::Retry("internal error".into());
                        }
                    };
                    let instance = Uuid::new_v4().to_string();
                    let sealed = match put_blob(st, id, "tdd_withdraw", xml.as_bytes()).await {
                        Ok(s) => s,
                        Err(o) => return o,
                    };
                    let stored = async {
                        let mut tx = st.db.begin().await?;
                        let rows = sqlx::query(
                            "UPDATE documents SET tdd_withdraw = $2, tdd_withdraw_instance_id = $3
                              WHERE id = $1 AND tdd_withdraw IS NULL AND tdd_withdraw_attempt = $4",
                        )
                        .bind(id)
                        .bind(&sealed)
                        .bind(&instance)
                        .bind(d.tdd_withdraw_attempt)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                        if rows == 1 {
                            sqlx::query(
                                "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, xml, report_no)
                                 VALUES ($1, $2, 'W', $3, $4, $5, $6)
                                 ON CONFLICT (document_id, transmission_key) DO NOTHING",
                            )
                            .bind(id)
                            .bind(d.tdd_withdraw_attempt)
                            .bind(&w_transmission)
                            .bind(&instance)
                            .bind(&sealed)
                            .bind(d.tdd_report_no)
                            .execute(&mut *tx)
                            .await?;
                        }
                        tx.commit().await?;
                        Ok::<u64, sqlx::Error>(rows)
                    }
                    .await;
                    match stored {
                        Ok(1) => (xml, instance),
                        Ok(_) => {
                            let _ = st.blobs.delete(&sealed).await;
                            return Outcome::Retry("another worker built the Withdraw Tax Data Document first".into());
                        }
                        Err(e) => {
                            if pipeline::surely_unwritten(&e) {
                                let _ = st.blobs.delete(&sealed).await;
                            }
                            return db(e);
                        }
                    }
                }
            };
            let h = header(
                reporter,
                &c5_participant,
                &doctype,
                &process,
                &instance,
                a.namespace,
                "1.0",
                "TaxData",
                a.country,
                Some("ALWAYS_SEND"),
            );
            let ep = match transport::resolve(st, &h.receiver, &doctype, &process).await {
                Ok(ep) => ep,
                Err(e) => return unfound(e),
            };
            let sbd = sbdh::wrap(&h, &xml).into_bytes();
            let bytes = sbd.len();
            let (w_tx_ref, instance_ref) = (w_transmission.as_str(), instance.as_str());
            let sent = match transport::post_with_preflight(
                st,
                (id, w_tx_ref),
                &ep,
                &h.sender,
                &h.receiver,
                &doctype,
                &process,
                sbd,
                |transport::Dispatch { peer, timestamp }| async move {
                    AppState::on_its_way(room);
                    let marked = async {
                        let mut tx = st.db.begin().await?;
                        fence(&mut tx, job).await?;
                        // Answered since that was looked at, or the attempt that this one repeats.
                        let nothing = at_corner_5(&mut tx, id).await?.nothing_to_withdraw().is_some();
                        let settled: bool = sqlx::query_scalar(
                            "SELECT tdd_withdraw_receipt IS NOT NULL OR tdd_withdraw_instance_id IS DISTINCT FROM $2
                               FROM documents WHERE id = $1",
                        )
                        .bind(id)
                        .bind(instance_ref)
                        .fetch_one(&mut *tx)
                        .await?;
                        if nothing || settled {
                            return Ok(false);
                        }
                        sqlx::query(
                            "UPDATE documents
                                SET tdd_withdraw_peer_ap = $2,
                                    tdd_withdraw_dispatched_at = coalesce(tdd_withdraw_dispatched_at, now())
                              WHERE id = $1",
                        )
                        .bind(id)
                        .bind(&peer)
                        .execute(&mut *tx)
                        .await?;
                        sqlx::query(concat!(
                            "UPDATE tdd_attempts SET peer_ap = $2, dispatched_at = coalesce(dispatched_at, now()),
                                    unanswered = coalesce(unanswered, (dispatched_at IS NOT NULL)::int) + 1, ",
                            clock!("mls_at", "$4", "$6"),
                            ", envelope_bytes = $5
                              WHERE document_id = $1 AND transmission_key = $3",
                        ))
                        .bind(id)
                        .bind(&peer)
                        .bind(w_tx_ref)
                        .bind(timestamp)
                        .bind(bytes as i32)
                        .bind(job.id)
                        .execute(&mut *tx)
                        .await?;
                        tx.commit().await?;
                        Ok(true)
                    };
                    goes(marked.await)
                },
            )
            .await
            {
                Ok(d) => Ok(d),
                Err(transport::PostError::Send(e)) => Err(e),
                Err(transport::PostError::LeaseLost) => return Outcome::LeaseLost,
                Err(transport::PostError::Aborted) => return Outcome::Defer(Duration::ZERO),
            };
            match duplicate(st, (id, &w_transmission), sent).await {
                Ok(delivered) => delivered,
                Err(e) => return e.into(),
            }
        }
        Err(o) => return o,
    };
    let sealed = match put_blob(st, id, "tdd_withdraw_receipt", delivered.receipt.as_bytes()).await {
        Ok(s) => s,
        Err(o) => return o,
    };
    let ref_digests = transport::digests_json(&delivered.ref_digests);
    let mut committing = false;
    let mut updated = 0u64;
    let recorded = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        let cur: Option<(String, bool)> = sqlx::query_as(
            "UPDATE documents SET tdd_withdraw_receipt = $2, tdd_withdraw_peer_ap = $3, tdd_withdraw_as4_message_id = $5,
                    tdd_withdraw_ref_digests = coalesce(tdd_withdraw_ref_digests, $6), tdd_withdraw_sent_at = coalesce(tdd_withdraw_sent_at, $7, now())
              WHERE id = $1 AND tdd_withdraw_receipt IS NULL AND tdd_withdraw_attempt = $4
              RETURNING fta_state, tdd_withdraw_mls_rejected",
        )
        .bind(id)
        .bind(&sealed)
        .bind(&delivered.peer)
        .bind(d.tdd_withdraw_attempt)
        .bind(&delivered.message_id)
        .bind(&ref_digests)
        .bind(delivered.accepted_at)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((cur_fta, tdd_withdraw_mls_rejected)) = cur {
            updated = 1;
            sqlx::query(
                "UPDATE tdd_attempts
                    SET receipt = $2,
                        peer_ap = $3,
                        as4_message_id = coalesce(as4_message_id, $5),
                        ref_digests = coalesce(ref_digests, $6),
                        sent_at = coalesce(sent_at, $7, now())
                  WHERE document_id = $1 AND transmission_key = $4",
            )
            .bind(id)
            .bind(&sealed)
            .bind(&delivered.peer)
            .bind(&w_transmission)
            .bind(&delivered.message_id)
            .bind(&ref_digests)
            .bind(delivered.accepted_at)
            .execute(&mut *tx)
            .await?;
            crate::peppol_reporting::record_tx_in(
                &mut tx,
                &delivered.peer,
                &doctype,
                &process,
                Some(a.country),
                Some((reporter, a.country)),
            )
            .await?;
            match st.cfg.cluster.c5_confirmation {
                crate::config::C5Confirmation::Receipt => {
                    let detail = format!(
                        "Withdraw Tax Data Document (TDT-006={}) delivered to the {}'s corner 5 ({}); its signed receipt is the confirmation",
                        a.withdraw, a.name, delivered.peer
                    );
                    if tdd_withdraw_mls_rejected {
                        pipeline::record_event_in(&mut tx, st, id, "fta_withdraw_reported", Some(&detail)).await?;
                    } else {
                        pipeline::transition_in(&mut tx, st, id, None, Some("withdrawn"), Some(&detail)).await?;
                    }
                }
                crate::config::C5Confirmation::Mls => {
                    let detail = format!(
                        "Withdraw Tax Data Document (TDT-006={}) delivered to the {}'s corner 5 ({})",
                        a.withdraw, a.name, delivered.peer
                    );
                    if !tdd_withdraw_mls_rejected && cur_fta != "withdrawn" {
                        sqlx::query("UPDATE documents SET fta_state = 'reported', updated_at = now() WHERE id = $1")
                            .bind(id)
                            .execute(&mut *tx)
                            .await?;
                    }
                    pipeline::record_event_in(&mut tx, st, id, "fta_withdraw_reported", Some(&detail)).await?;
                }
            }
        }
        // Corner 5 may have answered before this.
        nothing_left_in(&mut tx, st, id).await?;
        pipeline::arrived_after_all_in(&mut tx, st, id).await?;
        committing = true;
        tx.commit().await
    };
    match recorded.await {
        Ok(()) => {
            if updated == 1 {
                crate::metrics::inc(&st.metrics.tdd_reported);
            } else {
                let _ = st.blobs.delete(&sealed).await;
            }
            Outcome::Done
        }
        Err(e) => {
            if !committing {
                let _ = st.blobs.delete(&sealed).await;
            }
            db(e)
        }
    }
}

async fn send_mls(st: &AppState, job: &Job) -> Outcome {
    let id = job.ref_id;
    // The real MLS sender never acts for a sandbox document, however it got here.
    if let Err(e) = crate::sandbox::guard(st, id).await {
        return e.into();
    }
    let d = match load(st, id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    if d.direction != pipeline::INBOUND || d.mls_sent_at.is_some() {
        return Outcome::Done;
    }
    // Single-outcome durability (SPOG MLS / crash safety): if ANY prior MLS transmission was already
    // accepted by C2 in peer_acceptances (e.g. AB accepted before crash, then C4 acknowledged before retry),
    // reconcile that exact outcome rather than sending a second AP!
    let prior_accepted_tx: Option<String> = match sqlx::query_scalar(
        "SELECT transmission FROM peer_acceptances
          WHERE ref_id = $1 AND transmission LIKE 'mls-%'
          ORDER BY accepted_at LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&st.db)
    .await
    {
        Ok(v) => v,
        Err(e) => return db(e),
    };
    let locked_code = prior_accepted_tx.as_deref().and_then(|tx| tx.strip_prefix("mls-")).or(d.mls_outcome.as_deref());
    let (code, description, issues) = match locked_code {
        Some("RE") => {
            let issues: Vec<Issue> = mls_issues(&d.errors);
            (Code::Rejected, Some("The document was rejected because it failed validation".to_string()), issues)
        }
        Some("AP") => (Code::Accepted, None, vec![]),
        Some("AB") => {
            (Code::AcknowledgedOnly, Some("The document was made available to the receiver.".to_string()), vec![])
        }
        _ => {
            if d.state == "rejected" {
                let issues: Vec<Issue> = mls_issues(&d.errors);
                (Code::Rejected, Some("The document was rejected because it failed validation".to_string()), issues)
            } else if d.acknowledged_at.is_some() {
                (Code::Accepted, None, vec![])
            } else {
                (Code::AcknowledgedOnly, Some("The document was made available to the receiver.".to_string()), vec![])
            }
        }
    };
    let transmission = format!("mls-{}", code.as_str());
    let delivered = match load_acceptance(st, (id, &transmission)).await {
        Ok(Some(delivered)) => delivered,
        // Ended while its job was in hand, or just before another one was queued.
        Ok(None) if d.mls_ended => return Outcome::Done,
        Ok(None) => {
            let peer_cn = d.peer_ap.as_deref().unwrap_or("");
            let c2_spid = pipeline::spid_from_cn(peer_cn);
            if !pipeline::is_valid_spid(&c2_spid) {
                return Outcome::Fail(format!(
                    "cannot route MLS: sender certificate CN {peer_cn:?} does not yield a valid 6-digit SPID"
                ));
            }
            let default_c2 = format!("0242:{c2_spid}");
            let requested_c2 = d
                .mls_target
                .clone()
                .or_else(|| pipeline::validated_mls_to_value(d.mls_to.as_deref(), peer_cn))
                .unwrap_or_else(|| default_c2.clone());
            let mls_dt = mls::document_type();
            let mls_proc = mls::process();
            // Per SPOG on MLS 1.0.0 §5.1, §5.4 & §5.5:
            // - If a non-default MLS_TO is not registered in the SMP (and not yet locked), fall back to
            //   the sender's default SPIS Main ID (0242:<c2_spid>).
            // - If the default SPID lookup returns Permanent (e.g. temporary SMP registration gap),
            //   queue and retry with backoff up to the job retry budget rather than immediately dropping!
            let find = async |to: &str| match transport::resolve(st, &Id::participant(to), &mls_dt, &mls_proc).await {
                Err(SendError::Unregistered(why) | SendError::Unsupported(why)) => Err(SendError::Permanent(why)),
                found => found,
            };
            let (target_c2, ep) = match find(&requested_c2).await {
                Ok(ep) => (requested_c2.clone(), ep),
                // A lapsed certificate there too: an MLS is due within minutes, not when its operator renews it.
                Err(SendError::Permanent(reason) | SendError::Lapsed(reason))
                    if d.mls_target.is_none() && !requested_c2.eq_ignore_ascii_case(&default_c2) =>
                {
                    tracing::warn!(
                        %id,
                        requested = %requested_c2,
                        fallback = %default_c2,
                        %reason,
                        "MLS_TO not registered for MLS in SMP; falling back to sender SPIS Main ID"
                    );
                    match find(&default_c2).await {
                        Ok(ep) => (default_c2.clone(), ep),
                        Err(SendError::Permanent(r2)) => {
                            tracing::error!(
                                %id,
                                default_c2 = %default_c2,
                                reason = %r2,
                                "default MLS destination SMP lookup failed; retrying per SPOG MLS §5.4"
                            );
                            return Outcome::Retry(format!(
                                "default MLS destination {default_c2} unavailable in SMP: {r2}"
                            ));
                        }
                        Err(e) => return e.into(),
                    }
                }
                Err(SendError::Permanent(reason)) => {
                    tracing::error!(
                        %id,
                        target = %requested_c2,
                        %reason,
                        "MLS destination SMP lookup failed; retrying per SPOG MLS §5.4"
                    );
                    return Outcome::Retry(format!("MLS destination {requested_c2} unavailable in SMP: {reason}"));
                }
                Err(e) => return e.into(),
            };
            let at = match code {
                Code::Accepted => d.acknowledged_at.unwrap_or(d.created_at),
                _ => d.created_at,
            };
            let (_, date, time) = parts(at);
            let m = Mls {
                id: d.mls_instance_id.unwrap_or_else(|| Uuid::new_v5(&id, code.as_str().as_bytes()).to_string()),
                sender_spid: st.spid.clone(),
                receiver_spid: target_c2.trim_start_matches("0242:").to_string(),
                code,
                description: description.clone(),
                reference: d.sbdh_instance_id.clone(),
                issues: issues.clone(),
                issue_date: date,
                issue_time: time,
            };
            let xml = mls::build(&m);
            let h = header(
                &format!("0242:{}", st.spid),
                &target_c2,
                &mls_dt,
                &mls_proc,
                &m.id,
                mls::AR_NS,
                "2.1",
                "ApplicationResponse",
                &st.cfg.country,
                None,
            );
            let sbd = sbdh::wrap(&h, &xml).into_bytes();
            let (outcome, target, instance) = (code.as_str(), target_c2.as_str(), m.id.as_str());
            // Lock outcome, destination, and MLS instance id before AS4 POST so retries never switch
            // outcome (e.g. AB -> AP) or change destination under the same transmission MessageId. With the time
            // from which the service levels count (`levels`), unless a worker of 2.0.1 has sent it before and kept
            // none, and only if the operator has not ended the message.
            let sent = match transport::post_with_preflight(
                st,
                (id, &transmission),
                &ep,
                &h.sender,
                &h.receiver,
                &mls_dt,
                &mls_proc,
                sbd,
                |going| async move {
                    let locked = async {
                        let mut tx = st.db.begin().await?;
                        fence(&mut tx, job).await?;
                        let as_built: Option<bool> = sqlx::query_scalar(
                            "UPDATE documents
                                SET mls_outcome = coalesce(mls_outcome, $2),
                                    mls_target = coalesce(mls_target, $3),
                                    mls_instance_id = coalesce(mls_instance_id, $4),
                                    mls_tried_at = CASE WHEN mls_instance_id IS NULL THEN $5 ELSE mls_tried_at END
                              WHERE id = $1 AND mls_ended_at IS NULL
                              RETURNING mls_outcome = $2 AND lower(mls_target) = lower($3) AND mls_instance_id = $4",
                        )
                        .bind(id)
                        .bind(outcome)
                        .bind(target)
                        .bind(instance)
                        .bind(going.timestamp)
                        .fetch_optional(&mut *tx)
                        .await?;
                        if as_built != Some(true) {
                            return Ok(false);
                        }
                        tx.commit().await?;
                        Ok(true)
                    };
                    goes(locked.await)
                },
            )
            .await
            {
                Ok(d) => Ok(d),
                Err(transport::PostError::Send(e)) => Err(e),
                Err(transport::PostError::LeaseLost) => return Outcome::LeaseLost,
                // Ended, or locked by an attempt that this one did not see: looked at again.
                Err(transport::PostError::Aborted) => return Outcome::Defer(Duration::ZERO),
            };
            match duplicate(st, (id, &transmission), sent).await {
                Ok(delivered) => delivered,
                Err(e) => return e.into(),
            }
        }
        Err(o) => return o,
    };
    crate::metrics::inc(&st.metrics.mls_sent);
    let recorded = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        sqlx::query(
            "UPDATE documents
                SET mls_sent_at = coalesce(mls_sent_at, $3, now()),
                    mls_outcome = coalesce(mls_outcome, $2),
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(id)
        .bind(code.as_str())
        .bind(delivered.accepted_at)
        .execute(&mut *tx)
        .await?;
        crate::peppol_reporting::record_tx_in(
            &mut tx,
            &delivered.peer,
            &mls::document_type(),
            &mls::process(),
            Some(&st.cfg.country),
            None,
        )
        .await?;
        let detail = format!("MLS {} sent to the sender's access point", code.as_str());
        pipeline::transition_in(&mut tx, st, id, None, None, Some(&detail)).await?;
        tx.commit().await
    };
    match recorded.await {
        Ok(()) => Outcome::Done,
        Err(e) => db(e),
    }
}

fn mls_issues(errors: &Value) -> Vec<Issue> {
    errors
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| Issue {
                    location: "NA".into(),
                    description: format!(
                        "[{}] {}",
                        e["rule"].as_str().unwrap_or(""),
                        e["message"].as_str().unwrap_or("")
                    ),
                    reason: if e["rule"].as_str().is_some_and(|r| r.starts_with("asp-xml") || r.starts_with("asp-root"))
                    {
                        "SV".into()
                    } else {
                        "BV".into()
                    },
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Singapore: whether a participant that is to leave has sales that still go to their buyers and to IRAS ([`report_to_iras`]).
async fn owes_iras(st: &AppState, participant: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM participants p, jobs j JOIN documents d ON d.id = j.ref_id
                         WHERE p.id = $1 AND starts_with(p.value, '0195:') AND j.done_at IS NULL AND j.kind IN ('send', 'iras')
                           AND d.client_id = p.client_id AND lower(d.sender) = lower(p.value) AND d.fta_state = 'pending')",
    )
    .bind(participant)
    .fetch_one(&st.db)
    .await
}

/// Registers or removes a participant in the SML (or at its country's SMP), only from the state that asked for it: a registration that
/// runs after the participant was deleted does nothing (and a deletion of a participant registered again
/// neither). The new state, the partner's `participant.registered` and the job's end commit together, by the
/// lease holder only: a worker that dies or loses the database after the SML answered leaves the job to run again
/// (the SML call is idempotent), never a registration nobody was told about.
async fn smp(st: &AppState, job: &Job, create: bool) -> Outcome {
    let participant = job.ref_id;
    let row: Option<(String, String, String, Vec<String>)> =
        match sqlx::query_as("SELECT value, status, name, specifications FROM participants WHERE id = $1")
            .bind(participant)
            .fetch_optional(&st.db)
            .await
        {
            Ok(r) => r,
            Err(e) => return db(e),
        };
    let Some((value, status, name, specifications)) = row else {
        return Outcome::Fail("participant no longer exists".into());
    };
    let (from, to) = if create { ("pending", "registered") } else { ("deleting", "deleted") };
    if status != from {
        tracing::info!(%participant, status, "SML job no longer wanted");
        return Outcome::Done;
    }
    if let Err((retry, m)) = crate::sandbox::sml_guard(st, &st.db, participant, create).await {
        return if retry { Outcome::Retry(m) } else { Outcome::Fail(m) };
    }
    // A registration that is still running would publish it again after the removal; so may one whose worker has
    // stopped answering, until another worker has taken it over and seen that it is not wanted.
    if !create {
        let running: Result<bool, sqlx::Error> = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM jobs WHERE kind = 'smp_register' AND ref_id = $1 AND done_at IS NULL AND locked_until IS NOT NULL)",
        )
        .bind(participant)
        .fetch_one(&st.db)
        .await;
        match running {
            Ok(true) => return Outcome::Defer(Duration::from_secs(5)),
            Ok(false) => {}
            Err(e) => return db(e),
        }
    }
    let published = if national_smp::has(&value) {
        let types = match create {
            true => national_smp::types(&st.cfg, &specifications),
            false => national_smp::all_types(&specifications),
        };
        let p = national_smp::Participant { value: &value, name: &name, types };
        let owes = if create { Ok(false) } else { owes_iras(st, participant).await };
        let managed = match owes {
            Ok(true) => Err(Trouble::Wait("its last sales still go to IRAS".into())),
            Ok(false) => national_smp::manage(st, create, &p).await,
            Err(e) => return db(e),
        };
        match managed {
            Ok(detail) => Ok(detail),
            Err(Trouble::Wait(why)) => {
                let told = sqlx::query(
                    "UPDATE participants SET status_detail = $2, updated_at = now()
                      WHERE id = $1 AND status = $3 AND status_detail IS DISTINCT FROM $2",
                );
                return match told.bind(participant).bind(&why).bind(from).execute(&st.db).await {
                    Ok(_) => Outcome::NotYet(Duration::from_secs(600)),
                    Err(e) => db(e),
                };
            }
            Err(Trouble::Retry(m)) => Err((true, m)),
            Err(Trouble::Fail(m)) => Err((false, m)),
        }
    } else {
        crate::sml::manage(st, create, &Id::participant(&value)).await.map(str::to_string)
    };
    match published {
        Ok(detail) => {
            let recorded = async {
                let mut tx = st.db.begin().await?;
                fence_done(&mut tx, job).await?;
                let changed: Option<(Uuid, String)> = sqlx::query_as(
                    "UPDATE participants SET status = $2, status_detail = $3, updated_at = now() WHERE id = $1 AND status = $4
                     RETURNING client_id, value",
                )
                .bind(participant)
                .bind(to)
                .bind(detail)
                .bind(from)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((client, value)) = changed.filter(|_| create) {
                    let event = "participant.registered";
                    crate::partner::participant_event_in(&mut tx, st, client, participant, &value, event, None).await?;
                }
                // (Of a removal too: one that a node of 2.0.1 was asked for.)
                pipeline::tell_directory_in(&mut tx, participant).await?;
                tx.commit().await
            };
            match recorded.await {
                Ok(()) => {
                    st.wake.notify_one();
                    Outcome::Done
                }
                Err(e) => db(e),
            }
        }
        Err((true, m)) => Outcome::Retry(m),
        Err((false, m)) => Outcome::Fail(m),
    }
}

/// What the Peppol Directory has to hear about a participant now: its identifier, and whether its business card is
/// there to be read, looked up by the identifier: when this one was removed, another claim on it may have been
/// registered since. None: it has heard everything.
async fn card(conn: &mut Conn, participant: Uuid) -> Result<Option<(String, bool)>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT p.value, EXISTS (SELECT 1 FROM participants o
                                  WHERE lower(o.value) = lower(p.value) AND o.status = 'registered' AND o.directory)
           FROM participants p WHERE p.id = $1 AND ",
        untold!(),
        " IS NOT NULL"
    ))
    .bind(participant)
    .fetch_optional(conn)
    .await
}

/// Tells the Peppol Directory what is the case with a participant's business card now, whatever it was when this was asked
/// for. A change that comes meanwhile finds this job open and queues no other: the job ends only when nothing has changed.
/// The participant's registration is not touched, whatever becomes of this.
async fn directory(st: &AppState, job: &Job) -> Outcome {
    if let Err((retry, m)) = crate::sandbox::sml_guard(st, &st.db, job.ref_id, false).await {
        return if retry { Outcome::Retry(m) } else { Outcome::Fail(m) };
    }
    if !directory::is_on(&st.cfg) {
        // (What it has not heard stays with the participant.)
        tracing::info!(participant = %job.ref_id, "the Peppol Directory is not told: it or the SML is off");
        return Outcome::Done;
    }
    let now = async {
        let mut tx = st.db.begin().await?;
        // The lock in a statement of its own: the subquery of one that had to wait for a change sees what was before.
        directory::lock_in(&mut tx, job.ref_id).await?;
        fence(&mut tx, job).await?;
        let found = card(&mut tx, job.ref_id).await?;
        let first = matches!(found, Some((_, true))) && directory::asked_in(&mut tx, job.ref_id).await?;
        tx.commit().await.map(|()| (found, first))
    };
    let (found, first) = match now.await {
        Ok(now) => now,
        Err(e) => return db(e),
    };
    if let Some((value, listed)) = &found
        && let Err((perhaps, why)) = directory::tell(st, &Id::participant(value), *listed).await
    {
        let known = async {
            let mut tx = st.db.begin().await?;
            if perhaps {
                directory::unsure_in(&mut tx, job.ref_id).await?;
            } else if first {
                directory::refused_in(&mut tx, job.ref_id).await?;
                fence(&mut tx, job).await?;
            }
            tx.commit().await
        };
        if let Err(e) = known.await {
            return db(e);
        }
        return Outcome::Retry(format!("Peppol Directory: {why}"));
    }
    let recorded = async {
        let mut tx = st.db.begin().await?;
        directory::lock_in(&mut tx, job.ref_id).await?;
        let as_told = card(&mut tx, job.ref_id).await? == found;
        match &found {
            Some((value, listed)) if as_told => directory::confirmed_in(&mut tx, value, *listed).await?,
            Some(_) => directory::unsure_in(&mut tx, job.ref_id).await?,
            None => {}
        }
        if as_told {
            fence_done(&mut tx, job).await?;
        }
        tx.commit().await.map(|()| as_told)
    };
    match recorded.await {
        Ok(true) => Outcome::Done,
        Ok(false) => Outcome::Defer(Duration::ZERO),
        Err(e) => db(e),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn backoff_grows_and_caps() {
        let a = super::backoff("send", 0).as_secs();
        assert!((30..=38).contains(&a), "{a}");
        assert!(super::backoff("send", 3).as_secs() >= 240);
        for kind in ["send", "mls"] {
            assert!(super::backoff(kind, 30).as_secs() <= 6 * 3600 + 6 * 3600 / 4);
        }
        let mls = [0, 1, 2, 6, 7].map(|n| super::shortest("mls", n));
        assert_eq!(mls, [180, 360, 720, 11_520, 21_600], "3 minutes at least, doubling");
    }

    #[test]
    fn a_receiver_that_exists_is_looked_for_again() {
        use super::{Outcome, SendError, unfound};
        for e in [SendError::Permanent("x".into()), SendError::Unregistered("x".into()), SendError::Lapsed("x".into())]
        {
            assert!(matches!(unfound(e), Outcome::Retry(_) | Outcome::Unanswered { .. }));
        }
    }

    /// A receiver may be down over a weekend: an outage from Friday to Monday has lasted 70 hours. What has to arrive
    /// is tried for a year.
    #[test]
    fn a_document_is_tried_for_three_days_and_its_status_message_and_reports_until_they_arrive() {
        use crate::pipeline::{JOB_IRAS, JOB_MLS, JOB_REPORT, JOB_REPORT_WITHDRAW, JOB_SEND};
        let days = |(kind, attempts)| (0..attempts - 1).map(|n| super::shortest(kind, n)).sum::<u64>() / 86_400;
        assert_eq!(days(JOB_SEND), 3);
        for job in [JOB_MLS, JOB_REPORT, JOB_REPORT_WITHDRAW, JOB_IRAS] {
            assert!(days(job) >= 365, "{}: {} days", job.0, days(job));
        }
    }
}
