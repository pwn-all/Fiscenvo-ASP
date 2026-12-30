//! The life of a document: received → validated or rejected → sent → delivered (or failed), with the FTA
//! report beside it: pending → reported → accepted or rejected. Every change is an event (kept sealed) and a
//! webhook.

use std::borrow::Cow;

use peppol::sbdh::{self, Header, Id};
use peppol::xml::Document;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::Date;
use uuid::Uuid;

use crate::AppState;
use crate::corner5;
use crate::directory::untold;
use crate::error::{ApiError, ApiResult};
use crate::failure::{self, Failure};
use crate::jobs::{keep_transmission, open_job, present_transmission};
use crate::myinvois::document::Hints;
use crate::ubl::{self, Found, Ubl, Violation, fatal};

pub const OUTBOUND: &str = "outbound";
pub const INBOUND: &str = "inbound";

/// Job kinds and their attempt budgets (backoff doubles from 30 s, for an MLS from 3 minutes, up to 6 h between
/// attempts): 22 last three days, longer than a receiver is down over a weekend.
pub const JOB_SEND: (&str, i32) = ("send", 22);
/// Tells the client of a document whose sending takes longer than it should (`delay`).
pub const JOB_DELAY: (&str, i32) = ("delay", 12);
/// The tax authority's validation before the sending, and its cancellation (`myinvois`).
pub const JOB_CLEAR: (&str, i32) = ("clear", 40);
/// More than a year, for what has to be tried until it arrives: a status message (Service Provider Operational
/// Guideline on MLS 1.0.0, 5.5) and a report to a tax authority (UAE DCTCE solution architecture 1.0.5, 16.3, case 9).
/// Jobs that release 2.0.0 queued get it from [`crate::migrate`].
const UNTIL_IT_ARRIVES: i32 = 1500;
pub const JOB_REPORT: (&str, i32) = ("report", UNTIL_IT_ARRIVES);
pub const JOB_REPORT_WITHDRAW: (&str, i32) = ("report_withdraw", UNTIL_IT_ARRIVES);
/// Singapore's report, over HTTPS (`iras`).
pub const JOB_IRAS: (&str, i32) = ("iras", UNTIL_IT_ARRIVES);
pub const JOB_MLS: (&str, i32) = ("mls", UNTIL_IT_ARRIVES);
pub const JOB_WEBHOOK: (&str, i32) = ("webhook", 15);
pub const JOB_SMP_REGISTER: (&str, i32) = ("smp_register", 12);
pub const JOB_SMP_DELETE: (&str, i32) = ("smp_delete", 12);
/// The Peppol Directory told of a participant's business card (`directory`).
pub const JOB_DIRECTORY: (&str, i32) = ("directory", 22);
/// Sandbox accounts only (`sandbox`): the simulated receiver's MLS and the simulated corner 5's verdict.
pub const JOB_SIM_MLS: (&str, i32) = ("sim_mls", 14);
pub const JOB_SIM_FTA: (&str, i32) = ("sim_fta", 14);

pub type Conn = sqlx::PgConnection;

/// A document in the place of a refused one whose report stands: its own report (`R`, about the UUID in `tdd_uuid`) replaces
/// that one, and so goes out also when the document is given up. (A new report after a withdrawal has a UUID too.)
macro_rules! correction {
    () => {
        "(tdd_uuid IS NOT NULL AND tdd_report_no = 0)"
    };
}
pub(crate) use correction;

pub async fn enqueue(st: &AppState, job: (&str, i32), ref_id: Uuid, delay_secs: i64) -> Result<(), sqlx::Error> {
    enqueue_in(&mut *st.db.acquire().await?, job, ref_id, delay_secs).await?;
    st.wake.notify_one();
    Ok(())
}

/// Lower runs first: delivery-status messages have a 20-minute SLA and a client hears of a delay within ten, sending comes
/// before reporting, then notifications and registrations, then the monthly statistics.
pub fn priority(kind: &str) -> i16 {
    match kind {
        "mls" | "sim_mls" | "delay" => 0,
        "send" | "clear" => 1,
        "report" | "report_withdraw" | "iras" | "sim_fta" => 2,
        "webhook" | "smp_register" | "smp_delete" | "directory" => 3,
        _ => 5,
    }
}

/// Queues a job in the caller's transaction (the caller wakes the worker after committing). The job's lane
/// is the client the object belongs to (a document, webhook event or participant), so fair sharing needs no
/// argument; the trace of the running request goes with it. Queuing a job that is already open does nothing.
pub async fn enqueue_in(conn: &mut Conn, job: (&str, i32), ref_id: Uuid, delay_secs: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, max_attempts, run_at, priority, traceparent, client_id)
         VALUES ($1, $2, $3, now() + make_interval(secs => $4), $5, $6,
                 coalesce((SELECT client_id FROM documents WHERE id = $2), (SELECT client_id FROM webhook_events WHERE id = $2),
                          (SELECT client_id FROM participants WHERE id = $2), '00000000-0000-0000-0000-000000000000'))
         ON CONFLICT (kind, ref_id) WHERE done_at IS NULL DO NOTHING",
    )
    .bind(job.0)
    .bind(ref_id)
    .bind(job.1)
    .bind(delay_secs as f64)
    .bind(priority(job.0))
    .bind(crate::trace::current_traceparent())
    .execute(conn)
    .await?;
    Ok(())
}

/// Queues the job that tells the Peppol Directory what it has not heard of a participant, if there is anything. One
/// that waits for hours after a failure goes now, too.
pub async fn tell_directory_in(conn: &mut Conn, participant: Uuid) -> Result<(), sqlx::Error> {
    let now = "UPDATE jobs SET run_at = now(), attempts = 0 WHERE kind = $1 AND ref_id = $2 AND done_at IS NULL";
    let open = sqlx::query(now).bind(JOB_DIRECTORY.0).bind(participant).execute(&mut *conn).await?;
    let untold =
        concat!("SELECT EXISTS (SELECT 1 FROM participants p WHERE p.id = $1 AND ", untold!(), " IS NOT NULL)");
    if open.rows_affected() == 0 && sqlx::query_scalar(untold).bind(participant).fetch_one(&mut *conn).await? {
        enqueue_in(conn, JOB_DIRECTORY, participant, 0).await?;
    }
    Ok(())
}

/// The bridge status Fiscenvo's generic ASP connector understands (submitted, accepted, delivered,
/// rejected, failed) derived from our finer states.
pub fn bridge_status(state: &str, fta_state: &str, report_only: bool) -> &'static str {
    match (state, fta_state) {
        ("rejected", _) => "rejected",
        // A permanent FTA reporting failure needs the client's attention even after delivery.
        ("failed", _) | (_, "rejected" | "failed") => "failed",
        ("delivered", _) => "delivered",
        ("sent", _) => "accepted",
        // A report-only document (deemed supply, export, buyer outside the system) is done once the FTA has it.
        ("validated", "reported" | "accepted") if report_only => "delivered",
        _ => "submitted",
    }
}

/// Order of states: a later message never moves a document back (an MLS or corner 5's confirmation can
/// arrive before the job that sent the document has recorded its receipt), and final states stay final (but
/// see [`transition_in`] for corner 5's rejection, and [`retry`] for the operator's way out of `failed`).
fn rank(state: &str) -> u8 {
    match state {
        "received" | "pending" => 0,
        "validated" | "reported" => 1,
        "sent" => 2,
        _ => 4, // delivered, rejected, failed, accepted, not_required: final
    }
}

/// Records a state change, its event and the client's webhook, in one transaction.
pub async fn transition(
    st: &AppState,
    id: Uuid,
    state: Option<&str>,
    fta_state: Option<&str>,
    detail: Option<&str>,
) -> Result<(), sqlx::Error> {
    let mut tx = st.db.begin().await?;
    transition_in(&mut tx, st, id, state, fta_state, detail).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok(())
}

/// [`transition`] in the caller's transaction. A requested change that changes nothing (a repeated or late
/// message) records nothing and tells nobody; a detail alone (`state` and `fta_state` None) is a note.
pub async fn transition_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    state: Option<&str>,
    fta_state: Option<&str>,
    detail: Option<&str>,
) -> Result<(), sqlx::Error> {
    transition_in_by(conn, st, id, state, fta_state, detail, By::Service).await
}

/// What brings a change of state about, where that makes a difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Service,
    /// The status message of the document's receiver: the time of the first one is kept, whether it changes the state or not.
    Receiver,
    /// Corner 5's authenticated MLS `RE` about a Withdraw TDD (`TDT-006=W`): it overrides `accepted`, `reported`, and
    /// `failed` (never `withdrawn`).
    WithdrawalRefused,
}

/// [`transition_in`], brought about by a status message.
pub async fn transition_in_by(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    state: Option<&str>,
    fta_state: Option<&str>,
    detail: Option<&str>,
    by: By,
) -> Result<(), sqlx::Error> {
    let row: Option<(Uuid, String, String, bool, bool)> = sqlx::query_as(
        "SELECT client_id, state, fta_state, report_only, (mls_rejected OR report_stands) AND NOT undelivered FROM documents WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((client_id, cur_state, cur_fta, report_only, refused)) = row else {
        return Ok(());
    };
    // Corner 5's authenticated MLS RE overrides an exhausted transport failure (`failed`) in either
    // confirmation mode, overrides `accepted` when `FTA_C5_CONFIRMATION=receipt`, and overrides
    // `accepted`/`reported`/`failed` when it is an authenticated rejection of a Withdraw TDD. A positive answer, corner 5's
    // or the receiver's, overrides `failed` too: the message had arrived, only its receipt was lost.
    let receipt_accepts = st.cfg.cluster.c5_confirmation == crate::config::C5Confirmation::Receipt;
    let keep = |new: Option<&str>, cur: &str, is_fta: bool| {
        new.filter(|n| {
            let overridden = is_fta
                && ((*n == "rejected"
                    && (cur == "failed"
                        || (receipt_accepts && cur == "accepted")
                        || (by == By::WithdrawalRefused
                            && matches!(cur, "pending" | "reported" | "accepted" | "failed"))))
                    || (*n == "accepted" && cur == "failed")
                    || (*n == "withdrawn" && cur != "withdrawn")
                    // A report that never went out or that corner 5 refused, of a document that needs none any more.
                    || (*n == "not_required" && matches!(cur, "failed" | "rejected" | "accepted")))
                || !is_fta && *n == "delivered" && cur == "failed" && !refused;
            rank(n) >= rank(cur) && !(rank(cur) == 4 && *n != cur && !overridden)
        })
        .map(str::to_string)
    };
    let new_state = keep(state, &cur_state, false).unwrap_or_else(|| cur_state.clone());
    let new_fta = keep(fta_state, &cur_fta, true).unwrap_or_else(|| cur_fta.clone());
    if (state.is_some() || fta_state.is_some()) && new_state == cur_state && new_fta == cur_fta {
        tracing::debug!(%id, ?state, ?fta_state, "no state change");
        if by == By::Receiver {
            // (Where an access point of 2.0.1 took the first one, this is another.)
            sqlx::query(concat!(
                "UPDATE documents d SET mls_received_at = now() WHERE id = $1 AND mls_received_at IS NULL AND NOT ",
                crate::levels::answered_sometime!()
            ))
            .bind(id)
            .execute(&mut *conn)
            .await?;
        }
        return Ok(());
    }
    sqlx::query(
        "UPDATE documents SET state = $2, fta_state = $3, updated_at = now(),
                mls_received_at = coalesce(mls_received_at, CASE WHEN $4 THEN now() END) WHERE id = $1",
    )
    .bind(id)
    .bind(&new_state)
    .bind(&new_fta)
    .bind(by == By::Receiver)
    .execute(&mut *conn)
    .await?;
    let label = match (state, fta_state) {
        (Some(s), _) => s.to_string(),
        (None, Some(f)) => format!("fta_{f}"),
        _ => "note".into(),
    };
    let now = Current { client_id, state: &new_state, fta_state: &new_fta, report_only };
    event_in(conn, st, id, &label, &now, detail).await
}

/// Records an audit event and webhook for `id` without altering `state` or `fta_state` (for example, when a fast
/// MLS confirmation advanced the document state before the sending/reporting job finished committing its receipt).
pub async fn record_event_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    label: &str,
    detail: Option<&str>,
) -> Result<(), sqlx::Error> {
    let row: Option<(Uuid, String, String, bool)> =
        sqlx::query_as("SELECT client_id, state, fta_state, report_only FROM documents WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((client_id, state, fta_state, report_only)) = row else {
        return Ok(());
    };
    let now = Current { client_id, state: &state, fta_state: &fta_state, report_only };
    event_in(conn, st, id, label, &now, detail).await
}

/// Outcome of [`retry_with`].
pub struct RetryOutcome {
    pub queued: Vec<&'static str>,
    /// The kinds of the jobs whose next attempt is due now, at the operator's word, and until when they would have
    /// waited.
    pub due: Vec<(String, time::OffsetDateTime)>,
    /// True when the document has an overdue `reported` TDD awaiting C5 MLS past `MLS_DEADLINE_MINUTES` and
    /// requires explicit operator confirmation (`--confirm-c5-missing`) before it is sent again.
    pub needs_c5_confirmation: bool,
    /// It could not be delivered and its report is being taken back: it can be sent again once that is over.
    pub withdrawing: bool,
    /// Why the report that corner 5 has refused cannot be corrected, when something else of the document is `queued`.
    pub uncorrectable: Option<String>,
}

/// Failure modes for [`retry`] / [`retry_with`].
#[derive(Debug, thiserror::Error)]
pub enum RetryError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("no document with this id")]
    Unknown,
    #[error("could not read stored document payload: {0}")]
    Blob(String),
    #[error("{0}")]
    InvalidResubmit(String),
}

impl From<RetryError> for ApiError {
    fn from(e: RetryError) -> ApiError {
        match e {
            RetryError::Db(e) => e.into(),
            RetryError::Blob(e) => {
                tracing::warn!(error = %e, "document store unavailable");
                let why = "the document store is unavailable; nothing was queued, retry later";
                ApiError::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable", why)
            }
            RetryError::Unknown => ApiError::not_found(),
            RetryError::InvalidResubmit(why) => ApiError::conflict(why),
        }
    }
}

#[derive(sqlx::FromRow)]
struct RetryRow {
    client_id: Uuid,
    direction: String,
    report_only: bool,
    state: String,
    fta_state: String,
    refused: bool,
    taken_back: bool,
    withdrawing: bool,
    fta_mls_rejected: bool,
    tdd_withdraw_mls_rejected: bool,
    message_refused: bool,
    send_failed: bool,
    report_failed: bool,
    send_reconcile: bool,
    report_reconcile: bool,
    report_resubmit: bool,
    withdraw_failed: bool,
    withdraw_reconcile: bool,
    withdraw_resubmit: bool,
    overdue_needs_confirm: bool,
    uncleared: bool,
    mls_failed: bool,
    tdd_attempt: i32,
    tdd_kind: Option<String>,
    tdd_withdraw_attempt: i32,
    pint_ae: bool,
    iras: bool,
    reporter: String,
}

pub async fn retry(st: &AppState, id: Uuid) -> Result<Vec<&'static str>, RetryError> {
    Ok(retry_with(st, id, false, "operator").await?.queued)
}

/// The operator's retry of a document whose sending or FTA reporting ran out of attempts (`fiscenvo-asp
/// document-retry`), or whose Tax Data Document was rejected by corner 5 (`TDT-006 = "R"` Resubmit per UAE DCTCE
/// SA 1.0.5 §3.2.1/§4.2.1/§5.2.1/§7.2.1), in one transaction: `failed` before any receipt goes back to `validated`
/// with a new send job (and, where its report was taken back because it could not be delivered, a new report:
/// [`report_anew_in`]); an FTA report that `failed` goes back to `pending` with a new report job; a reconciled
/// corner-5 MLS rejection (`fta_state = 'rejected'`) increments `tdd_attempt`, clears the rejected TDD and queues
/// a fresh Resubmit TDD (`TDT-006 = "R"`), and a report that corner 5 never answered goes again as what it was
/// (§3.2.2, §7.2.2: `S`, or a status document's `F`); an accepted transmission whose receipt evidence is still pending
/// reconciliation has its open job woken (or queued if none is open) immediately without resetting a business
/// rejection; a received document whose status message (MLS) was given up gets a new job for it, also when its report
/// cannot be corrected. What of it waits for its next attempt is tried now ([`hurry_in`]).
///
/// What an access point has refused with a signed error it remembers by its MessageId, and refuses again as a repeat.
/// So a document, a report or a withdrawal that was refused each time that it went out goes as another message. After
/// an attempt without an answer it may be there: then it stays the same message, so that nobody books it twice, and the
/// refusals stay recorded (`peer_refusals`: a duplicate notice then still means "refused", not "delivered"). Returns
/// the job kinds queued or woken, and those that waited (none of either: nothing to retry).
///
/// `confirm_c5_missing`: corner 5 never answered and has no such report. Not in Oman, where a report without an answer
/// must not be sent again (SA 1.0.5 §5.6, §6.6): there the authority repeats its answer. `actor`: who asks for it, as
/// the audit log names them.
pub async fn retry_with(
    st: &AppState,
    id: Uuid,
    confirm_c5_missing: bool,
    actor: &str,
) -> Result<RetryOutcome, RetryError> {
    retry_only(st, id, confirm_c5_missing, None, actor).await
}

/// What [`retry_only`] may repeat: what was selected of a document that nobody has looked at by itself. Never a report
/// or a withdrawal that corner 5 has refused, as somebody has to see why first.
#[derive(Clone, Copy)]
pub enum Only<'a> {
    /// Its jobs of these kinds, which were given up. (With the sending goes its report, where that was taken back or
    /// never went out.)
    GivenUp(&'a [&'a str]),
    /// The report, or its withdrawal, that corner 5 should have answered by this time, and does not have, as it says. It
    /// was asked about the document as it was then: not one that has changed since.
    Unanswered(time::OffsetDateTime),
}

/// [`retry_with`], of a document from a selection `only` what was selected.
pub async fn retry_only(
    st: &AppState,
    id: Uuid,
    confirm_c5_missing: bool,
    only: Option<Only<'_>>,
    actor: &str,
) -> Result<RetryOutcome, RetryError> {
    let mut tx = st.db.begin().await?;
    lock_with_jobs_in(&mut tx, id).await?;
    retry_in(tx, st, id, confirm_c5_missing, only, "operator", actor).await
}

/// How often one document can be sent again within an hour at its client's word (the operator's counts too).
const RETRIES_PER_HOUR: i64 = 5;

/// `POST /v1/documents/{id}/retry`: [`retry_with`] at the word of the document's client, when it could not be delivered
/// or its report could not. Every one is in the audit log, which counts them.
pub async fn retry_for(st: &AppState, client: Uuid, id: Uuid, actor: &str) -> ApiResult<()> {
    let mut tx = st.db.begin().await?;
    let owned = "SELECT EXISTS (SELECT 1 FROM documents WHERE id = $1 AND client_id = $2)";
    if !sqlx::query_scalar::<_, bool>(owned).bind(id).bind(client).fetch_one(&mut *tx).await? {
        return Err(ApiError::not_found());
    }
    lock_with_jobs_in(&mut tx, id).await?;
    if let Some(why) = failure::not_again_in(&mut tx, st, id).await? {
        return Err(ApiError::conflict(why));
    }
    let retries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
          WHERE client_id = $1 AND action = 'document.retry' AND at > now() - interval '1 hour' AND target = $2
            AND detail -> 'queued' <> '[]'",
    )
    .bind(client)
    .bind(id.to_string())
    .fetch_one(&mut *tx)
    .await?;
    if retries >= RETRIES_PER_HOUR {
        crate::metrics::inc(&st.metrics.rate_limited);
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!(
                "this document was sent again {retries} times within an hour, and failed each time: ask again later"
            ),
        ));
    }
    let done = retry_in(tx, st, id, false, None, "client", actor).await?;
    // (Or only the withdrawal of its report goes again, which had been given up.)
    let withdrawing = done.withdrawing || done.queued == [JOB_REPORT_WITHDRAW.0];
    if !withdrawing && !done.queued.is_empty() {
        return Ok(());
    }
    Err(ApiError::conflict(match withdrawing {
        true => {
            "it could not be delivered, and its report to the tax authority is being taken back: send it again once its fta_state is withdrawn or not_required"
        }
        false => {
            "it is being sent at this moment, or your service provider does not report to its tax authority now: ask them"
        }
    }))
}

/// Jobs before their document, as the workers lock them; not IRAS's, which `replace_refused_in` closes with the
/// document locked, and for which [`retry_in`] does not wait.
async fn lock_with_jobs_in(conn: &mut Conn, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1 FROM jobs WHERE ref_id = $1 AND kind <> 'iras' AND done_at IS NULL ORDER BY id FOR UPDATE")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("SELECT 1 FROM documents WHERE id = $1 FOR UPDATE").bind(id).execute(conn).await.map(|_| ())
}

/// The next time that a document of ours goes out it is another message, with an SBDH id and a MessageId of its own.
async fn next_transmission_in(conn: &mut Conn, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "WITH kept AS (",
        keep_transmission!("documents WHERE id = $1 AND peer_ap IS NOT NULL"),
        ")
         UPDATE documents SET send_no = send_no + 1, sbdh_instance_id = gen_random_uuid()::text, send_unanswered = NULL,
                send_refusal = NULL, as4_timestamp = NULL,
                peer_ap = CASE WHEN starts_with(peer_ap, 'edelivery:') THEN peer_ap END
          WHERE id = $1"
    ))
    .bind(id)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Whether the present attempt at the report of a document (`back`: at its withdrawal) was refused each time that it went
/// out: then it goes again as another message ([`retry_in`]).
async fn refused_each_time_in(conn: &mut Conn, id: Uuid, back: bool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM documents d JOIN tdd_attempts a ON a.document_id = d.id AND (a.kind = 'W') = $2
                           AND a.attempt_no = CASE WHEN $2 THEN d.tdd_withdraw_attempt ELSE d.tdd_attempt END
                         WHERE d.id = $1 AND a.refusal IS NOT NULL AND ",
        refused_at_the_door!(),
        ")"
    ))
    .bind(id)
    .bind(back)
    .fetch_one(conn)
    .await
}

/// The next attempt at the present report of a document is another message; what was sent before stays in
/// `tdd_attempts`. `kind`: its type code, where its number does not say it ([`report_kind`]).
async fn next_report_in(conn: &mut Conn, id: Uuid, kind: Option<&str>) -> Result<(String, String), sqlx::Error> {
    sqlx::query_as(
        "UPDATE documents
            SET fta_state = 'pending',
                fta_mls_rejected = false,
                tdd_attempt = tdd_attempt + 1,
                tdd_kind = $2,
                tdd = NULL,
                tdd_instance_id = NULL,
                tdd_as4_message_id = NULL,
                tdd_ref_digests = NULL,
                tdd_receipt = NULL,
                tdd_peer_ap = NULL,
                tdd_dispatched_at = NULL,
                tdd_sent_at = NULL,
                updated_at = now()
          WHERE id = $1
         RETURNING state, fta_state",
    )
    .bind(id)
    .bind(kind)
    .fetch_one(conn)
    .await
}

/// [`retry_only`], of a document that `tx` has locked with its jobs. `by`: who asks for it, as its events say.
async fn retry_in(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    st: &AppState,
    id: Uuid,
    confirm_c5_missing: bool,
    only: Option<Only<'_>>,
    by: &str,
    actor: &str,
) -> Result<RetryOutcome, RetryError> {
    let looked_at_first =
        matches!(only, Some(Only::GivenUp(_))) && failure::owes_another_report_in(&mut tx, id).await?;
    let may = |kind: &str| match only {
        None => true,
        // (Corner 5 may have refused its report since it was selected.)
        Some(Only::GivenUp(kinds)) => kinds.contains(&kind) && !(looked_at_first && kind == JOB_SEND.0),
        Some(Only::Unanswered(_)) => false,
    };
    let mls_deadline_secs = st.cfg.cluster.mls_deadline.as_secs_f64();
    let mut queued = vec![];
    // The UAE's report names the transmission of its document (SA 1.0.5, 2.2), and the next one will be another: the
    // report is not kept, but taken back and sent anew, where that is under way.
    // shortcut: where its withdrawal has failed the first one stands, with the name of a message that never arrived; have it
    // withdrawn again first if the FTA minds.
    let named_there: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM documents d JOIN jobs j ON j.ref_id = d.id AND j.kind = 'report_withdraw' AND j.done_at IS NULL
                         WHERE d.id = $1 AND d.undelivered AND d.send_unanswered = 0 AND d.send_refusal IS NOT NULL
                           AND starts_with(d.sender, '0235:'))",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    // Given up a moment ago, or while its corner 5 was down as well: as if its report had never been asked back. One that has
    // arrived since got its new report, unless a worker of 2.0.0 ended the withdrawal.
    if may(JOB_SEND.0)
        && (arrived_after_all_in(&mut tx, st, id).await? || !named_there && keep_report_in(&mut tx, st, id).await?)
    {
        queued.push(JOB_REPORT.0);
    }
    let row: Option<RetryRow> = sqlx::query_as(concat!(
        "SELECT client_id, direction, report_only, state, fta_state, (mls_rejected OR report_stands) AND NOT undelivered AS refused,
                undelivered AND mls_rejected AS taken_back,
                undelivered AND mls_rejected AND state = 'failed' AND NOT taken.back AS withdrawing,
                fta_mls_rejected, tdd_withdraw_mls_rejected,
                coalesce(send_unanswered = 0 AND send_refusal IS NOT NULL, false) AS message_refused,
                (direction = 'outbound' AND state = 'failed' AND receipt IS NULL
                  AND (NOT (mls_rejected OR report_stands) OR undelivered AND taken.back)
                  AND NOT EXISTS (SELECT 1 FROM clearances c WHERE c.document_id = d.id AND c.state = 'cancelled')
                  AND (NOT starts_with(sender, '0195:') OR fta_state <> 'pending' OR ",
        crate::jobs::for_iras!(),
        ")
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'send' AND ref_id = d.id AND done_at IS NULL)) AS send_failed,
                (fta_state = 'failed' AND NOT fta_mls_rejected AND tdd_receipt IS NULL
                  AND (NOT mls_rejected OR ",
        correction!(),
        " AND tdd_dispatched_at IS NULL OR starts_with(sender, '0195:'))
                  AND NOT (direction = 'outbound' AND state = 'rejected')
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report' AND ref_id = d.id AND done_at IS NULL)) AS report_failed,
                (direction = 'outbound' AND receipt IS NULL AND state NOT IN ('received', 'rejected')
                  AND EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission = ",
        present_transmission!(),
        ")) AS send_reconcile,
                (tdd_receipt IS NULL AND fta_state NOT IN ('not_required', 'withdrawn')
                  AND NOT (direction = 'outbound' AND state = 'rejected')
                  AND EXISTS (
                      SELECT 1 FROM peer_acceptances
                       WHERE ref_id = d.id
                         AND transmission = CASE WHEN d.tdd_attempt = 0 THEN 'tdd' ELSE 'tdd-r-' || d.tdd_attempt END
                  )) AS report_reconcile,
                (((fta_state = 'rejected' AND fta_mls_rejected)
                  OR ($3 AND may.again AND fta_state = 'reported' AND tdd_receipt IS NOT NULL
                      AND coalesce(tdd_sent_at, created_at) < coalesce($4, now()) - make_interval(secs => $2)))
                  AND NOT mls_rejected
                  AND NOT (direction = 'outbound' AND state = 'rejected')
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report' AND ref_id = d.id AND done_at IS NULL)) AS report_resubmit,
                (direction = 'outbound' AND mls_rejected
                  AND (tdd_receipt IS NOT NULL OR tdd_peer_ap IS NOT NULL OR tdd_dispatched_at IS NOT NULL
                       OR tdd_withdraw_requested_at IS NOT NULL
                       OR EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND (transmission = 'tdd' OR transmission LIKE 'tdd-r-%'))
                       OR EXISTS (SELECT 1 FROM tdd_attempts WHERE document_id = d.id AND kind <> 'W'
                                   AND (receipt IS NOT NULL OR dispatched_at IS NOT NULL OR mls_code IS NOT NULL)))
                  AND tdd_withdraw_receipt IS NULL AND NOT tdd_withdraw_mls_rejected
                  AND fta_state NOT IN ('not_required', 'withdrawn')
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report_withdraw' AND ref_id = d.id AND done_at IS NULL)) AS withdraw_failed,
                (direction = 'outbound' AND mls_rejected AND tdd_withdraw_receipt IS NULL
                  AND EXISTS (
                      SELECT 1 FROM peer_acceptances
                       WHERE ref_id = d.id
                         AND transmission = CASE WHEN d.tdd_withdraw_attempt = 0 THEN 'tdd-w' ELSE 'tdd-w-' || d.tdd_withdraw_attempt END
                  )) AS withdraw_reconcile,
                (direction = 'outbound' AND mls_rejected
                  AND (tdd_withdraw_mls_rejected
                       OR ($3 AND may.again AND fta_state = 'reported' AND tdd_withdraw_receipt IS NOT NULL
                           AND coalesce(tdd_withdraw_sent_at, created_at) < coalesce($4, now()) - make_interval(secs => $2)))
                  AND fta_state NOT IN ('not_required', 'withdrawn')
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report_withdraw' AND ref_id = d.id AND done_at IS NULL)) AS withdraw_resubmit,
                (NOT $3 AND may.again AND fta_state = 'reported' AND (
                    (tdd_receipt IS NOT NULL AND NOT mls_rejected
                     AND NOT (direction = 'outbound' AND state = 'rejected')
                     AND coalesce(tdd_sent_at, created_at) < now() - make_interval(secs => $2)
                     AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report' AND ref_id = d.id AND done_at IS NULL))
                    OR
                    (direction = 'outbound' AND mls_rejected AND tdd_withdraw_receipt IS NOT NULL
                     AND NOT tdd_withdraw_mls_rejected
                     AND coalesce(tdd_withdraw_sent_at, created_at) < now() - make_interval(secs => $2)
                     AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report_withdraw' AND ref_id = d.id AND done_at IS NULL))
                )) AS overdue_needs_confirm,
                EXISTS (SELECT 1 FROM clearances c WHERE c.document_id = d.id AND c.state IN ('queued', 'submitted')) AS uncleared,
                (direction = 'inbound' AND mls_required AND mls_sent_at IS NULL
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'mls' AND ref_id = d.id AND done_at IS NULL)) AS mls_failed,
                tdd_attempt, tdd_kind, tdd_withdraw_attempt, doctype LIKE '%@ae-1%' AS pint_ae, starts_with(sender, '0195:') AS iras,
                CASE direction WHEN 'outbound' THEN sender ELSE receiver END AS reporter
         FROM documents d, LATERAL (SELECT NOT starts_with(CASE direction WHEN 'outbound' THEN sender ELSE receiver END, '0248:')
                                           AND updated_at <= coalesce($4, 'infinity') AS again) may,
              LATERAL (SELECT fta_state IN ('withdrawn', 'not_required')
                              AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report_withdraw' AND ref_id = d.id AND done_at IS NULL) AS back) taken
         WHERE id = $1 FOR UPDATE OF d"
    ))
    .bind(id)
    .bind(mls_deadline_secs)
    .bind(confirm_c5_missing)
    .bind(match only {
        Some(Only::Unanswered(by)) => Some(by),
        _ => None,
    })
    .fetch_optional(&mut *tx)
    .await?;
    let Some(RetryRow {
        client_id,
        direction,
        report_only,
        mut state,
        fta_state: mut fta,
        refused,
        taken_back,
        withdrawing,
        fta_mls_rejected,
        tdd_withdraw_mls_rejected,
        message_refused,
        send_failed,
        report_failed,
        send_reconcile,
        report_reconcile,
        report_resubmit,
        withdraw_failed,
        withdraw_reconcile,
        withdraw_resubmit,
        overdue_needs_confirm,
        uncleared,
        mls_failed,
        tdd_attempt,
        tdd_kind,
        tdd_withdraw_attempt,
        pint_ae,
        iras,
        reporter,
    }) = row
    else {
        return Err(RetryError::Unknown);
    };
    // Without its authority nobody would take a report job here: only the sending is retried.
    let reports = st.cfg.authority(&reporter).is_some() || iras && st.cfg.iras.is_some();
    let [report_failed, report_reconcile, report_resubmit, withdraw_failed, withdraw_reconcile, withdraw_resubmit] =
        [report_failed, report_reconcile, report_resubmit, withdraw_failed, withdraw_reconcile, withdraw_resubmit]
            .map(|due| due && reports);
    let overdue_needs_confirm = overdue_needs_confirm && reports;
    // Nor would anybody take what MyInvois has not validated yet, and then no service would start any more.
    let send_failed = send_failed && (!uncleared || st.cfg.myinvois.is_some());
    // Another attempt at what corner 5 has, or should have: it has refused that one, or not answered it. (What it has refused
    // not at a client's word: somebody has to see why first.)
    let another = |refused: bool| match only {
        None => !refused || by == "operator",
        Some(Only::GivenUp(_)) => false,
        Some(Only::Unanswered(_)) => !refused,
    };
    let report_resubmit = report_resubmit && another(fta_mls_rejected);
    let withdraw_resubmit = withdraw_resubmit && another(tdd_withdraw_mls_rejected);
    let old_kind = report_kind(tdd_kind.as_deref(), tdd_attempt, direction == INBOUND && state == "rejected");
    for (job, failed, reconcile, label, reset_sql) in [
        (
            if uncleared { JOB_CLEAR } else { JOB_SEND },
            send_failed,
            send_reconcile,
            "validated",
            // (Another sending, with times of its own: what its client heard of the last one stays, for `levels`. None where
            // an access point has signed for it, and only that is still to be recorded.)
            if send_reconcile {
                "UPDATE documents SET state = 'validated', failure = NULL, updated_at = now() WHERE id = $1 RETURNING state, fta_state"
            } else {
                "UPDATE documents
                    SET state = 'validated', failure = NULL, send_tried_at = NULL, delayed_at = NULL, updated_at = now(),
                        sendings = CASE WHEN delayed_at IS NULL THEN sendings
                                        ELSE sendings || ARRAY[send_tried_at, delayed_at] END
                  WHERE id = $1 RETURNING state, fta_state"
            },
        ),
        (
            if iras { JOB_IRAS } else { JOB_REPORT },
            report_failed,
            report_reconcile,
            "fta_pending",
            "UPDATE documents SET fta_state = 'pending', fta_failure = NULL, updated_at = now() WHERE id = $1
             RETURNING state, fta_state",
        ),
        (
            JOB_REPORT_WITHDRAW,
            withdraw_failed,
            withdraw_reconcile,
            "fta_pending",
            "UPDATE documents SET fta_state = 'pending', tdd_withdraw_requested_at = coalesce(tdd_withdraw_requested_at, now()), updated_at = now() WHERE id = $1 RETURNING state, fta_state",
        ),
    ] {
        // (Only the receipt is still to be recorded: a worker that has the job, or is about to take it, does so.)
        if !failed && (!reconcile || on_its_way_in(&mut tx, id, job.0).await?) || !may(job.0) {
            continue;
        }
        let anew = failed
            && match job.0 {
                "iras" => false,
                "report" => refused_each_time_in(&mut tx, id, false).await?,
                "report_withdraw" => refused_each_time_in(&mut tx, id, true).await?,
                _ => message_refused,
            };
        if anew {
            match job.0 {
                "report_withdraw" => clear_withdrawal_in(&mut tx, id).await?,
                "report" => {
                    // (The second attempt at a report is a correction, unless it says something else.)
                    let kind = (tdd_kind.is_some() || tdd_attempt == 0).then_some(old_kind);
                    next_report_in(&mut tx, id, kind).await?;
                }
                _ => next_transmission_in(&mut tx, id).await?,
            }
        }
        let need_reset = (matches!(job.0, "send" | "clear") && (failed || (state == "failed" && !refused)))
            || (matches!(job.0, "report" | "iras") && (failed || (fta == "failed" && !fta_mls_rejected)))
            || (job.0 == "report_withdraw" && fta == "failed");
        if need_reset {
            (state, fta) = sqlx::query_as(reset_sql).bind(id).fetch_one(&mut *tx).await?;
        } else if job.0 == "report_withdraw" {
            sqlx::query(
                "UPDATE documents SET tdd_withdraw_requested_at = coalesce(tdd_withdraw_requested_at, now()) WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        let woken = sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = $1 AND ref_id = $2 AND done_at IS NULL")
            .bind(job.0)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if woken == 0 {
            enqueue_in(&mut tx, job, id, 0).await?;
        }
        let now = Current { client_id, state: &state, fta_state: &fta, report_only };
        let detail = if reconcile && !need_reset {
            format!("evidence reconciliation woken by the {by}")
        } else if job.0 == "report_withdraw" && !need_reset {
            format!("Withdraw Tax Data Document queued by the {by}")
        } else if anew {
            format!("sent again by the {by}, as another message: the access point had refused the last one")
        } else if ran_out_in(&mut tx, id, job.0).await? {
            format!("retried by the {by} after the attempts ran out")
        } else {
            format!("sent again by the {by}, as the same message")
        };
        let event_label = if need_reset { label } else { "note" };
        event_in(&mut tx, st, id, event_label, &now, Some(&detail)).await?;
        if !queued.contains(&job.0) {
            queued.push(job.0);
        }
    }
    // Also where this process does not know its authority: the report waits for a worker that does.
    if send_failed && taken_back && may(JOB_SEND.0) {
        report_anew_in(&mut tx, st, id).await?;
        fta = "pending".into();
        queued.push(JOB_REPORT.0);
    }
    if mls_failed && may(JOB_MLS.0) {
        enqueue_in(&mut tx, JOB_MLS, id, 0).await?;
        let now = Current { client_id, state: &state, fta_state: &fta, report_only };
        let note = format!("status message (MLS) queued again by the {by}");
        event_in(&mut tx, st, id, "note", &now, Some(&note)).await?;
        queued.push(JOB_MLS.0);
    }
    // (Not at a client's word, who may ask again and again: the other side would hear each time.)
    let due = match only {
        None if by == "operator" => hurry_in(&mut tx, id, &TRIED_AGAIN).await?,
        _ => vec![],
    };
    let mut report_resubmit = report_resubmit && !report_failed && !report_reconcile;
    let mut uncorrectable = None;
    if report_resubmit && pint_ae && fta_mls_rejected {
        // Pre-validate that the stored payload can build a complete Resubmit TDD (TDT-006=R) BEFORE
        // clearing fta_mls_rejected or mutating fta_state, so an un-resubmittable document preserves its
        // authenticated C5 rejection intact. Elsewhere only a document that satisfied the rules is reported at all.
        // (Read without `AppState::room`: only the operator gets this far, in a process with one of them in hand.)
        let payload: Vec<u8> =
            sqlx::query_scalar("SELECT payload FROM documents WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        let correctable = async {
            let payload_xml = st
                .blobs
                .get_string(&st.vault, &format!("doc:{id}:payload"), &payload)
                .await
                .map_err(|e| RetryError::Blob(e.to_string()))?;
            tokio::task::spawn_blocking(move || crate::tdd::validate_resubmit_payload(&payload_xml))
                .await
                .map_err(|e| RetryError::InvalidResubmit(format!("internal error validating payload: {e}")))?
                .map_err(RetryError::InvalidResubmit)
        };
        match correctable.await {
            Ok(()) => {}
            // That is no reason to keep the rest back.
            Err(e) if !(queued.is_empty() && due.is_empty()) => {
                (report_resubmit, uncorrectable) = (false, Some(e.to_string()))
            }
            Err(e) => return Err(e),
        }
    }
    if report_resubmit {
        // Ensure prior attempt XML and receipt (if any) are preserved immutably in tdd_attempts
        // (never delete blobs before retain_until per UAE PASR Annexure Item 5).
        sqlx::query(
            "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, peer_ap, xml, receipt, report_no)
             SELECT id, tdd_attempt, $2, $3, tdd_instance_id, tdd_peer_ap, tdd, tdd_receipt, tdd_report_no
               FROM documents WHERE id = $1 AND tdd IS NOT NULL AND tdd_instance_id IS NOT NULL
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(old_kind)
        .bind(crate::jobs::tdd_transmission(tdd_attempt))
        .execute(&mut *tx)
        .await?;
        // What corner 5 refused is corrected (`R`); what it never answered goes again as it was.
        let again = (!fta_mls_rejected).then_some(old_kind);
        if let Some(kind) = again {
            let cur = Current { client_id, state: &state, fta_state: &fta, report_only };
            let note = format!(
                "Operator confirmed missing C5 MLS past deadline (--confirm-c5-missing); sending the report again (TDT-006={kind})"
            );
            event_in(&mut tx, st, id, "note", &cur, Some(&note)).await?;
        }
        let reason = match again {
            None => format!("Tax Data Document resubmission (TDT-006=R) queued by the {by} after C5 rejection"),
            Some(kind) => format!(
                "Tax Data Document (TDT-006={kind}) queued again by the operator after confirmed missing C5 MLS past deadline"
            ),
        };
        (state, fta) = next_report_in(&mut tx, id, again).await?;
        enqueue_in(&mut tx, JOB_REPORT, id, 0).await?;
        let now = Current { client_id, state: &state, fta_state: &fta, report_only };
        event_in(&mut tx, st, id, "fta_pending", &now, Some(&reason)).await?;
        queued.push(JOB_REPORT.0);
    }
    if withdraw_resubmit && !withdraw_failed && !withdraw_reconcile {
        // Preserve the prior Withdraw TDD attempt immutably in tdd_attempts before queueing a new attempt.
        sqlx::query(
            "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, peer_ap, xml, receipt, report_no)
             SELECT id, tdd_withdraw_attempt, 'W', $2, tdd_withdraw_instance_id, tdd_withdraw_peer_ap, tdd_withdraw,
                    tdd_withdraw_receipt, tdd_report_no
               FROM documents WHERE id = $1 AND tdd_withdraw IS NOT NULL AND tdd_withdraw_instance_id IS NOT NULL
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(crate::jobs::tdd_withdraw_transmission(tdd_withdraw_attempt))
        .execute(&mut *tx)
        .await?;
        if !tdd_withdraw_mls_rejected {
            let cur = Current { client_id, state: &state, fta_state: &fta, report_only };
            event_in(
                &mut tx,
                st,
                id,
                "note",
                &cur,
                Some("Operator confirmed missing C5 MLS past deadline (--confirm-c5-missing); minting fresh Withdraw TDD"),
            )
            .await?;
        }
        let reason = if tdd_withdraw_mls_rejected {
            "Withdraw Tax Data Document retry queued by the operator after C5 rejection"
        } else {
            "Withdraw Tax Data Document retry queued by the operator after confirmed missing C5 MLS past deadline"
        };
        (state, fta) = sqlx::query_as(
            "UPDATE documents
                SET fta_state = 'pending',
                    tdd_withdraw_mls_rejected = false,
                    tdd_withdraw_attempt = tdd_withdraw_attempt + 1,
                    tdd_withdraw = NULL,
                    tdd_withdraw_instance_id = NULL,
                    tdd_withdraw_as4_message_id = NULL,
                    tdd_withdraw_ref_digests = NULL,
                    tdd_withdraw_receipt = NULL,
                    tdd_withdraw_peer_ap = NULL,
                    tdd_withdraw_dispatched_at = NULL,
                    tdd_withdraw_sent_at = NULL,
                    tdd_withdraw_requested_at = now(),
                    updated_at = now()
              WHERE id = $1
             RETURNING state, fta_state",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        enqueue_in(&mut tx, JOB_REPORT_WITHDRAW, id, 0).await?;
        let now = Current { client_id, state: &state, fta_state: &fta, report_only };
        event_in(&mut tx, st, id, "fta_pending", &now, Some(reason)).await?;
        queued.push(JOB_REPORT_WITHDRAW.0);
    }
    // (Not where its receiver has signed for it, and a worker is about to write that down.)
    let withdrawing = queued.is_empty() && withdrawing && !send_reconcile;
    // By the rows themselves, as an attempt may have been brought forward, or a withdrawal ended, and nothing queued.
    // (With their kinds: the index that has finished jobs too begins with them, and without PostgreSQL 16 and 17 read
    // all jobs.)
    let mut changed: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM jobs WHERE ref_id = $1 AND kind = ANY($2) AND xmin = pg_current_xact_id()::xid ORDER BY id",
    )
    .bind(id)
    .bind(crate::jobs::KNOWN_JOB_KINDS)
    .fetch_all(&mut *tx)
    .await?;
    changed.retain(|kind| !queued.contains(&kind.as_str()));
    if !(queued.is_empty() && changed.is_empty()) {
        let mut detail = json!({ "queued": queued, "confirm_c5_missing": confirm_c5_missing });
        if !changed.is_empty() {
            detail["changed"] = json!(changed);
        }
        crate::partner::audit(&mut tx, actor, None, Some(client_id), "document.retry", &id.to_string(), detail).await?;
    }
    crate::audit::commit(tx, st).await?;
    st.wake.notify_one();
    let needs_c5_confirmation = queued.is_empty() && overdue_needs_confirm;
    Ok(RetryOutcome { needs_c5_confirmation, withdrawing, uncorrectable, queued, due })
}

/// Whether a worker has the job of this `kind` about a document in hand, or may take it at once.
async fn on_its_way_in(conn: &mut Conn, id: Uuid, kind: &str) -> Result<bool, sqlx::Error> {
    let now = "SELECT EXISTS (SELECT 1 FROM jobs WHERE ref_id = $1 AND kind = $2 AND done_at IS NULL AND (locked_until > now() OR run_at <= now()))";
    sqlx::query_scalar(now).bind(id).bind(kind).fetch_one(conn).await
}

/// Whether the last job of this `kind` about a document ended with the last of its attempts. If not, somebody has
/// refused it, or the receiver was not to be found.
async fn ran_out_in(conn: &mut Conn, id: Uuid, kind: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT attempts >= max_attempts FROM (
             SELECT id, attempts, max_attempts FROM jobs WHERE kind = $1 AND ref_id = $2 AND done_at IS NOT NULL
             UNION ALL
             SELECT id, attempts, max_attempts FROM job_history WHERE kind = $1 AND ref_id = $2
           ) ended ORDER BY id DESC LIMIT 1), false)",
    )
    .bind(kind)
    .bind(id)
    .fetch_one(conn)
    .await
}

/// The type code of a document's report in progress (TDT-006 in the UAE's): the one stored with it (`tdd_kind`), else what
/// its number says. `failed`: a received document that failed validation.
pub(crate) fn report_kind(stored: Option<&str>, attempt: i32, failed: bool) -> &'static str {
    match (stored, attempt) {
        (Some("S"), _) => "S",
        (Some("F"), _) => "F",
        (_, 1..) => "R",
        _ if failed => "F",
        _ => "S",
    }
}

/// Why a document of ours has failed for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsent {
    /// The receiver's access point refused it (MLS `RE`).
    Refused,
    /// It could not be delivered. Nothing is wrong with it: it may be sent again ([`retry_with`]).
    Undelivered,
}

/// A document has failed for good: what its tax authority was told about it is taken back, or stands until the document is
/// corrected, cancelled or sent again (`Authority::withdraws_refused`; UAE SA 1.0.5 §3.1, table 16.3 rows 3, 7 and 8).
pub(crate) async fn unsent_in(conn: &mut Conn, st: &AppState, id: Uuid, why: Unsent) -> Result<(), sqlx::Error> {
    let row: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT sender, fta_state, (mls_rejected OR report_stands) AND NOT undelivered OR sandbox
           FROM documents WHERE id = $1 AND state = 'failed' FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((sender, fta_state, settled)) = row else { return Ok(()) };
    let authority = corner5::of(&sender).filter(|_| !matches!(fta_state.as_str(), "not_required" | "withdrawn"));
    // Refused before, or without a report: there is nothing to take back, and the document can simply be sent again.
    if why == Unsent::Undelivered && (settled || authority.is_none()) {
        return Ok(());
    }
    let (stands, started): (bool, bool) = sqlx::query_as(
        "UPDATE documents d SET undelivered = $3, mls_rejected = mls_rejected OR NOT $2, report_stands = $2 AND NOT mls_rejected
          WHERE id = $1
         RETURNING report_stands,
                   tdd IS NOT NULL OR tdd_instance_id IS NOT NULL OR tdd_receipt IS NOT NULL OR tdd_peer_ap IS NOT NULL
                   OR tdd_dispatched_at IS NOT NULL OR tdd_uuid IS NOT NULL OR fta_state IN ('reported', 'accepted', 'rejected')
                   OR EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND (transmission = 'tdd' OR transmission LIKE 'tdd-r-%'))
                   OR EXISTS (SELECT 1 FROM tdd_attempts WHERE document_id = d.id AND kind <> 'W')",
    )
    .bind(id)
    .bind(authority.is_some_and(|a| !a.withdraws_refused))
    .bind(why == Unsent::Undelivered)
    .fetch_one(&mut *conn)
    .await?;
    let note = match (why, stands) {
        (Unsent::Refused, true) => {
            "refused by the receiver; its report to the tax authority stands until the corrected document is submitted under the same number, or this one is cancelled"
        }
        (Unsent::Undelivered, true) => {
            "not delivered; its report to the tax authority stands until the document is sent again, submitted again under the same number, or cancelled"
        }
        (Unsent::Refused, false) => "C3 rejected the document before Tax Data Document submission; reporting skipped",
        (Unsent::Undelivered, false) => "not delivered, and not reported yet: no Tax Data Document is sent",
    };
    if stands {
        record_event_in(conn, st, id, "note", Some(note)).await
    } else if authority.is_none() {
        Ok(())
    } else if started {
        request_withdrawal_in(conn, st, id).await
    } else {
        transition_in(conn, st, id, None, Some("not_required"), Some(note)).await
    }
}

/// Queues the withdrawal of a document's report, or notes that ENABLE_TDD_WITHDRAW keeps it back.
pub(crate) async fn request_withdrawal_in(conn: &mut Conn, st: &AppState, id: Uuid) -> Result<(), sqlx::Error> {
    if refused_each_time_in(conn, id, true).await? {
        clear_withdrawal_in(conn, id).await?;
    }
    let undelivered: bool = sqlx::query_scalar(
        "UPDATE documents SET tdd_withdraw_requested_at = coalesce(tdd_withdraw_requested_at, now()) WHERE id = $1 RETURNING undelivered",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if st.cfg.enable_tdd_withdraw {
        enqueue_in(conn, JOB_REPORT_WITHDRAW, id, 0).await?;
        // It waits for the job of the report, which has nothing to do any more where corner 5 has none, and may be asleep
        // for hours.
        let over = concat!(
            "UPDATE jobs SET run_at = now()
              WHERE id IN (SELECT j.id FROM jobs j JOIN documents d ON d.id = j.ref_id
                            WHERE d.id = $1 AND j.kind = 'report' AND j.done_at IS NULL AND j.locked_until IS NULL AND j.run_at > now() AND ",
            report_absent!(),
            " FOR UPDATE OF j SKIP LOCKED)"
        );
        return sqlx::query(over).bind(id).execute(conn).await.map(|_| ());
    }
    let note = if undelivered {
        "Withdraw Tax Data Document deferred (ENABLE_TDD_WITHDRAW=false); once enabled, cancel the document to have its report withdrawn, or run document-retry to have it sent again"
    } else {
        "Withdraw Tax Data Document deferred (ENABLE_TDD_WITHDRAW=false); run document-retry once enabled"
    };
    record_event_in(conn, st, id, "note", Some(note)).await
}

/// The next withdrawal of a document's report starts from nothing. What was sent before stays in `tdd_attempts`.
async fn clear_withdrawal_in(conn: &mut Conn, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE documents
            SET tdd_withdraw_attempt = tdd_withdraw_attempt + 1, tdd_withdraw_mls_rejected = false, tdd_withdraw = NULL,
                tdd_withdraw_instance_id = NULL, tdd_withdraw_as4_message_id = NULL, tdd_withdraw_ref_digests = NULL,
                tdd_withdraw_receipt = NULL, tdd_withdraw_peer_ap = NULL, tdd_withdraw_dispatched_at = NULL,
                tdd_withdraw_sent_at = NULL, tdd_withdraw_requested_at = NULL
          WHERE id = $1",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Queues the report of a document that had been given up. A worker that saw it given up may be about to end the open job:
/// the job is taken from it, unless the report is on its way. False: it is, and its job stays as it was.
async fn report_again_in(conn: &mut Conn, id: Uuid) -> Result<bool, sqlx::Error> {
    let taken = sqlx::query(
        "UPDATE jobs j SET lease = gen_random_uuid(), locked_until = NULL, run_at = now(), attempts = 0 FROM documents d
          WHERE d.id = $1 AND d.tdd_dispatched_at IS NULL AND j.ref_id = d.id AND j.kind = 'report' AND j.done_at IS NULL",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    let open = "SELECT EXISTS (SELECT 1 FROM jobs WHERE ref_id = $1 AND kind = 'report' AND done_at IS NULL)";
    if taken.rows_affected() == 0 && sqlx::query_scalar(open).bind(id).fetch_one(&mut *conn).await? {
        return Ok(false);
    }
    enqueue_in(conn, JOB_REPORT, id, 0).await.map(|()| true)
}

/// A new report (`S`, with a UUID of its own) about a document whose earlier one was taken back or never went out: the
/// document reaches its receiver after all. What was sent before stays in `tdd_attempts`.
async fn report_anew_in(conn: &mut Conn, st: &AppState, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE documents
            SET undelivered = false, mls_rejected = false, fta_mls_rejected = false, fta_state = 'pending', updated_at = now(),
                tdd_report_no = tdd_report_no + 1, tdd_attempt = tdd_attempt + 1, tdd_kind = 'S', tdd_uuid = gen_random_uuid(),
                tdd = NULL, tdd_instance_id = NULL,
                tdd_as4_message_id = NULL, tdd_ref_digests = NULL, tdd_receipt = NULL, tdd_peer_ap = NULL,
                tdd_dispatched_at = NULL, tdd_sent_at = NULL
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    clear_withdrawal_in(conn, id).await?;
    report_again_in(conn, id).await?;
    let note =
        "a new Tax Data Document (TDT-006=S): the earlier one was taken back while the document could not be delivered";
    record_event_in(conn, st, id, "fta_pending", Some(note)).await
}

/// A document that had been given up has reached its receiver after all (a late status message or receipt): its report
/// counts again where its withdrawal has not begun, and a new one follows a withdrawal that is over. Called again when the job
/// of a withdrawal ends, however it does: until then nothing begins that the job could take for its own. True when a report is
/// queued.
pub(crate) async fn arrived_after_all_in(conn: &mut Conn, st: &AppState, id: Uuid) -> Result<bool, sqlx::Error> {
    let fta_state: Option<String> = sqlx::query_scalar(
        "SELECT fta_state FROM documents WHERE id = $1 AND undelivered AND state IN ('sent', 'delivered') FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    match fta_state.as_deref() {
        None => Ok(false),
        Some("withdrawn" | "not_required") if withdrawal_in_hand(conn, id).await? => {
            hurry_withdrawal_in(conn, id).await.map(|()| false)
        }
        Some("withdrawn" | "not_required") => report_anew_in(conn, st, id).await.map(|()| true),
        Some(_) => keep_report_in(conn, st, id).await,
    }
}

/// Whether the job of a document's withdrawal is open.
pub(crate) async fn withdrawal_in_hand(conn: &mut Conn, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE ref_id = $1 AND kind = 'report_withdraw' AND done_at IS NULL)",
    )
    .bind(id)
    .fetch_one(conn)
    .await
}

/// Something waits for the end of that job, which waits for the report's: both are due now, unless a worker has them.
async fn hurry_withdrawal_in(conn: &mut Conn, id: Uuid) -> Result<(), sqlx::Error> {
    hurry_in(conn, id, &[JOB_REPORT.0, JOB_REPORT_WITHDRAW.0]).await.map(|_| ())
}

/// The jobs whose next attempt the operator can have at once.
const TRIED_AGAIN: [&str; 6] = [JOB_SEND.0, JOB_CLEAR.0, JOB_REPORT.0, JOB_REPORT_WITHDRAW.0, JOB_IRAS.0, JOB_MLS.0];

/// The jobs of these `kinds` that wait for their next attempt are due now, unless a worker has them. Returns until when
/// they would have waited.
///
/// It is an extra attempt, which costs a job none of its own, as in `jobs::answers`: whoever asks for it ten times in
/// an outage does not have the document given up days earlier. (But for the first: one that was tried stays one that was
/// tried.) The looks for a buyer who is not on Peppol begin again, as they count only with some time between them
/// (`jobs::reported_only`, whose count is in the error). And a status message that has not been tried goes on waiting for
/// the buyer's word (MLS_GRACE_SECONDS).
async fn hurry_in(
    conn: &mut Conn,
    id: Uuid,
    kinds: &[&str],
) -> Result<Vec<(String, time::OffsetDateTime)>, sqlx::Error> {
    sqlx::query_as(concat!(
        "UPDATE jobs SET run_at = now(), attempts = attempts - (attempts > 1)::int,
                last_error = CASE WHEN last_error NOT LIKE '% (look _ of _)' THEN last_error END
           FROM (SELECT id AS waiting, run_at AS until FROM jobs WHERE ref_id = $1 AND kind = ANY($2) AND ",
        open_job!(),
        "
                    AND locked_until IS NULL AND run_at > now() AND (kind <> 'mls' OR attempts + woken > 0)
                  ORDER BY id FOR UPDATE SKIP LOCKED) w
          WHERE id = waiting RETURNING kind, until"
    ))
    .bind(id)
    .bind(kinds)
    .fetch_all(conn)
    .await
}

/// Corner 5's answer to the present report of a document (its row locked), and the SBDH id of the attempt that it is about: one that
/// corner 5 has accepted (of several one that has a receipt, or may still get it), or else the last that it may have. A repeat
/// that it refused at the door each time is not there; and the refusal that a correction (`R`) follows is no answer to the
/// correction.
pub(crate) async fn answer_in(conn: &mut Conn, id: Uuid) -> Result<Option<(String, String)>, sqlx::Error> {
    let last: Option<(Option<String>, String, bool)> = sqlx::query_as(concat!(
        "SELECT a.mls_code, a.instance_id, d.tdd_kind IS NULL AND a.instance_id IS DISTINCT FROM d.tdd_instance_id
           FROM documents d JOIN tdd_attempts a ON a.document_id = d.id AND a.report_no = d.tdd_report_no AND a.kind <> 'W'
          WHERE d.id = $1 AND (a.mls_code IS NOT NULL OR a.dispatched_at IS NOT NULL AND NOT ",
        refused_at_the_door!(),
        ")
          ORDER BY coalesce(a.mls_code <> 'RE', false) DESC,
                   coalesce(a.mls_code <> 'RE' AND (a.receipt IS NOT NULL OR a.attempt_no = d.tdd_attempt
                       AND EXISTS (SELECT 1 FROM jobs WHERE kind = 'report' AND ref_id = d.id AND done_at IS NULL)), false) DESC,
                   a.attempt_no DESC LIMIT 1"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(last.and_then(|(code, about, corrected)| code.filter(|c| c != "RE" || !corrected).map(|code| (code, about))))
}

/// [`answer_in`]. The evidence of the report is then that of the attempt which the answer is about, unless the present one has a
/// receipt of its own, perhaps still to be recorded, or a worker is about to get it.
pub(crate) async fn settled_in(conn: &mut Conn, id: Uuid) -> Result<Option<String>, sqlx::Error> {
    let Some((code, about)) = answer_in(conn, id).await? else { return Ok(None) };
    sqlx::query(
        "UPDATE documents d SET tdd = a.xml, tdd_instance_id = a.instance_id, tdd_receipt = a.receipt, tdd_peer_ap = a.peer_ap,
                tdd_as4_message_id = a.as4_message_id, tdd_ref_digests = a.ref_digests, tdd_dispatched_at = a.dispatched_at,
                tdd_sent_at = a.sent_at
           FROM tdd_attempts a
          WHERE d.id = $1 AND a.document_id = d.id AND a.instance_id = $2 AND a.receipt IS NOT NULL
            AND (d.tdd_peer_ap IS NULL OR d.tdd_receipt IS NULL
                 AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report' AND ref_id = d.id AND done_at IS NULL AND locked_until IS NOT NULL)
                 AND NOT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission =
                                     CASE d.tdd_attempt WHEN 0 THEN 'tdd' ELSE 'tdd-r-' || d.tdd_attempt END))",
    )
    .bind(id)
    .bind(about)
    .execute(conn)
    .await?;
    Ok(Some(code))
}

/// The same of the withdrawal, of which only that corner 5 has accepted an attempt counts.
pub(crate) async fn withdrawal_settled_in(conn: &mut Conn, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH answered AS (
             SELECT a.* FROM documents d JOIN tdd_attempts a ON a.document_id = d.id AND a.report_no = d.tdd_report_no
              WHERE d.id = $1 AND a.kind = 'W' AND a.mls_code <> 'RE' AND a.receipt IS NOT NULL
                AND (d.tdd_withdraw_peer_ap IS NULL OR d.tdd_withdraw_receipt IS NULL
                     AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report_withdraw' AND ref_id = d.id AND done_at IS NULL
                                                          AND locked_until IS NOT NULL)
                     AND NOT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission =
                                         CASE d.tdd_withdraw_attempt WHEN 0 THEN 'tdd-w' ELSE 'tdd-w-' || d.tdd_withdraw_attempt END))
              ORDER BY a.attempt_no DESC LIMIT 1
         )
         UPDATE documents SET tdd_withdraw = a.xml, tdd_withdraw_instance_id = a.instance_id, tdd_withdraw_receipt = a.receipt,
                tdd_withdraw_peer_ap = a.peer_ap, tdd_withdraw_as4_message_id = a.as4_message_id,
                tdd_withdraw_ref_digests = a.ref_digests, tdd_withdraw_dispatched_at = a.dispatched_at,
                tdd_withdraw_sent_at = a.sent_at
           FROM answered a WHERE documents.id = $1",
    )
    .bind(id)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Corner 5's answer (`code`, of its status message) becomes the state of the present report.
pub(crate) async fn answered_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    code: &str,
    detail: &str,
) -> Result<(), sqlx::Error> {
    let accepted = code != "RE";
    if accepted {
        // It has refused another attempt at the same report, as a duplicate of this one perhaps.
        sqlx::query(
            "UPDATE documents SET fta_state = 'reported', fta_mls_rejected = false WHERE id = $1 AND fta_state = 'rejected'",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }
    transition_in(conn, st, id, None, Some(if accepted { "accepted" } else { "rejected" }), Some(detail)).await?;
    // It has the report: an earlier attempt, when the present one has not gone out.
    sqlx::query(
        "UPDATE documents SET tdd_dispatched_at = coalesce(tdd_dispatched_at, now()),
                fta_mls_rejected = fta_mls_rejected OR NOT $2 AND fta_state = 'rejected'
          WHERE id = $1",
    )
    .bind(id)
    .bind(accepted)
    .execute(conn)
    .await?;
    Ok(())
}

/// The report about a document that had been given up (`undelivered`, its row locked) counts again, as corner 5 has answered
/// it by now: its withdrawal has not gone out or was refused, or it stood anyway. Nothing changes while corner 5 has the
/// withdrawal or may get it: also one that a worker has in hand goes out; nor while its receipt is still to be recorded. True when
/// this has queued the report itself.
async fn keep_report_in(conn: &mut Conn, st: &AppState, id: Uuid) -> Result<bool, sqlx::Error> {
    let report: Option<(String, bool, bool, Option<String>)> = sqlx::query_as(concat!(
        "SELECT d.fta_state, d.tdd_receipt IS NOT NULL, d.fta_mls_rejected, CASE d.tdd_attempt WHEN 0 THEN 'S' ELSE d.tdd_kind END
           FROM documents d
          WHERE d.id = $1 AND d.undelivered AND d.state <> 'rejected' AND d.fta_state NOT IN ('withdrawn', 'not_required')
            AND NOT EXISTS (SELECT 1 FROM tdd_attempts a
                             WHERE a.document_id = d.id AND a.kind = 'W' AND a.report_no = d.tdd_report_no
                               AND a.dispatched_at IS NOT NULL AND a.mls_code IS DISTINCT FROM 'RE' AND NOT ",
        refused_at_the_door!(),
        ")
            AND (d.tdd_withdraw_receipt IS NOT NULL
                 OR NOT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission =
                                    CASE d.tdd_withdraw_attempt WHEN 0 THEN 'tdd-w' ELSE 'tdd-w-' || d.tdd_withdraw_attempt END))"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((fta_state, receipt, refused, kind)) = report else { return Ok(false) };
    sqlx::query(
        "UPDATE jobs SET done_at = now(), last_error = NULL
          WHERE id IN (SELECT id FROM jobs WHERE ref_id = $1 AND kind = 'report_withdraw' AND done_at IS NULL
                          AND locked_until IS NULL FOR UPDATE SKIP LOCKED)",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    if withdrawal_in_hand(conn, id).await? {
        return Ok(false);
    }
    let receipt_accepts = st.cfg.cluster.c5_confirmation == crate::config::C5Confirmation::Receipt;
    let now = match settled_in(conn, id).await?.as_deref() {
        Some("RE") => "rejected",
        Some(_) => "accepted",
        // Answered before migration 0030 kept the answers.
        None if refused => "rejected",
        None if fta_state == "accepted" || receipt && receipt_accepts => "accepted",
        None if receipt => "reported",
        None => "pending",
    };
    clear_withdrawal_in(conn, id).await?;
    sqlx::query(
        "UPDATE documents SET undelivered = false, mls_rejected = false, report_stands = false, fta_state = $2,
                fta_mls_rejected = ($2 = 'rejected'), updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if now != fta_state {
        let note = "the report of this document counts again: it was not taken back";
        record_event_in(conn, st, id, &format!("fta_{now}"), Some(note)).await?;
    }
    if now == "pending" {
        if refused_each_time_in(conn, id, false).await? {
            next_report_in(conn, id, kind.as_deref()).await?;
        }
        return report_again_in(conn, id).await;
    }
    Ok(false)
}

/// A document's state after a change.
struct Current<'a> {
    client_id: Uuid,
    state: &'a str,
    fta_state: &'a str,
    report_only: bool,
}

async fn event_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    label: &str,
    now: &Current<'_>,
    detail: Option<&str>,
) -> Result<(), sqlx::Error> {
    let sealed = detail.map(|d| st.vault.seal(&format!("event:{id}"), d.as_bytes()));
    sqlx::query("INSERT INTO document_events (document_id, state, detail) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(label)
        .bind(sealed)
        .execute(&mut *conn)
        .await?;
    let status = bridge_status(now.state, now.fta_state, now.report_only);
    let failed = now.state == "failed" || ["rejected", "failed"].contains(&now.fta_state);
    let failure = if failed { failure::view_in(conn, st, id).await? } else { Value::Null };
    let data = json!({ "id": id, "event": label, "state": now.state, "fta_state": now.fta_state, "status": status,
                       "detail": detail, "failure": failure });
    crate::webhooks::emit_in(conn, st, now.client_id, "document.updated", data).await
}

fn sha256(b: &[u8]) -> Vec<u8> {
    Sha256::digest(b).to_vec()
}

fn retain_until(st: &AppState) -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc() + time::Duration::days(366 * st.cfg.retention_years as i64)
}

/// A refused submission is no tax record: kept a month for the client's troubleshooting, not for years.
fn retain_refused() -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc() + time::Duration::days(30)
}

/// A sandbox document is no tax record either: kept SANDBOX_RETENTION_DAYS (refused ones no longer than 30 days).
fn retain_sandbox(st: &AppState, accepted: bool) -> time::OffsetDateTime {
    let days =
        if accepted { st.cfg.cluster.sandbox_retention_days } else { st.cfg.cluster.sandbox_retention_days.min(30) };
    time::OffsetDateTime::now_utc() + time::Duration::days(days.into())
}

/// The validation service could not answer: try again later, never a verdict on the document.
#[derive(Debug)]
pub struct Unavailable(pub String);

/// What the checks say of a document.
#[derive(Debug)]
pub struct Checked {
    pub verdict: Result<Ubl, Vec<Violation>>,
    /// What refuses nothing: what the rules only advise, and what another release of them refuses than the one that the
    /// document satisfies.
    pub warnings: Vec<Violation>,
}

/// Runs this service's checks (off the async runtime: large documents are CPU work) for each accepted PINT AE
/// version (PINT_AE_VERSIONS, current first) and, when configured, the official artefacts of that version
/// through the validation service. The document gets the first version it satisfies; it is refused only when
/// it satisfies none, with the violations of the first version tried (the current one, when accepted).
/// A document of another enabled specification gets `spec::check`, then always its official rules: here (`rules`), or
/// at the validation service when one is configured. `on`: a client's document, judged by the rules of that day and
/// told what the release after them will refuse; None: a received one, judged by those of today.
pub async fn validate(st: &AppState, xml: &str, on: Option<Date>) -> Result<Checked, Unavailable> {
    let owned = xml.to_string();
    let accepted = st.cfg.pint_versions.clone();
    let enabled = st.cfg.specifications.clone();
    let started = std::time::Instant::now();
    let read = st
        .compute(move || {
            let (u, doc) = ubl::parse(&owned)?;
            // Another specification has no version here ("").
            let ours = |found: Vec<Violation>| vec![("", ubl::place_fields(&doc, found))];
            let per_version: Vec<(&'static str, Vec<Violation>)> = match u.spec() {
                Some(s) if !s.is_uae() && enabled.contains(&s) => ours(crate::spec::check(s, &u)),
                _ if enabled.contains(&&crate::spec::PINT_AE) => {
                    crate::pint::order(&accepted).map(|v| (v, crate::pint::check(v, &u, &doc))).collect()
                }
                _ => ours(vec![crate::spec::not_enabled(&u, &enabled)]),
            };
            Ok((u, per_version))
        })
        .await
        .map_err(Unavailable)?;
    st.metrics.validate_latency.observe(started.elapsed().as_secs_f64());
    let (mut u, per_version) = match read {
        Ok(r) => r,
        Err(v) => return Ok(Checked { verdict: Err(v), warnings: vec![] }),
    };
    let day = on.unwrap_or_else(today);
    let mut first: Option<Found> = None;
    for (version, errors) in per_version {
        let mut found = Found { errors, warnings: vec![] };
        if found.errors.is_empty() {
            found = match (&st.cfg.validator_url, version) {
                (Some(url), "") => crate::validator::official_customization(st, url, xml, &u.customization_id).await,
                (Some(url), version) => crate::validator::official_for(st, url, xml, version).await,
                (None, "") => match u.spec() {
                    Some(s) => crate::rules::check(st, s, u.self_billed, day, on.is_some(), xml).await,
                    None => Err("no specification".into()),
                },
                (None, _) => Ok(found),
            }
            .map_err(Unavailable)?;
        }
        if found.errors.is_empty() {
            u.pint_version = version;
            // The day alone, as the API answers and filters: XRechnung and NLCIUS let a date name its time zone.
            u.issue_date.truncate(10);
            // The current PINT AE release was tried before the legacy one that it satisfies.
            let current = first.into_iter().flat_map(|f| f.errors);
            let refused = current.map(|v| v.of_release(crate::pint::CURRENT, crate::pint::CURRENT_FROM));
            let warnings = refused.chain(found.warnings).take(crate::rules::MAX_FINDINGS).collect();
            return Ok(Checked { verdict: Ok(u), warnings });
        }
        first.get_or_insert(found);
    }
    let Found { errors, mut warnings } = first.unwrap_or_default();
    warnings.truncate(crate::rules::MAX_FINDINGS);
    Ok(Checked { verdict: Err(errors), warnings })
}

fn today() -> Date {
    time::OffsetDateTime::now_utc().date()
}

/// A document as the API shows it.
pub async fn view(st: &AppState, client: Uuid, id: Uuid, with_events: bool) -> ApiResult<Value> {
    view_on(st, &st.db, client, id, with_events).await
}

/// The columns of `documents` a view is made of ([`ViewRow`]), for `concat!` into a query.
#[macro_export]
macro_rules! view_columns {
    () => {
        concat!(
            "id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, overview, errors, acknowledged_at, created_at, updated_at, report_only, pint_version, delayed_at, ",
            $crate::failure_columns!()
        )
    };
}

/// A document's row as [`view_json`] shows it (`view_columns!`).
#[derive(sqlx::FromRow)]
pub struct ViewRow {
    id: Uuid,
    direction: String,
    state: String,
    fta_state: String,
    kind: String,
    number: Option<String>,
    doc_uuid: Option<String>,
    issue_date: Option<String>,
    sender: String,
    receiver: String,
    doctype: String,
    overview: Option<Vec<u8>>,
    errors: Option<Vec<u8>>,
    acknowledged_at: Option<time::OffsetDateTime>,
    created_at: time::OffsetDateTime,
    updated_at: time::OffsetDateTime,
    report_only: bool,
    pint_version: Option<String>,
    delayed_at: Option<time::OffsetDateTime>,
    #[sqlx(flatten)]
    failure: failure::Row,
}

/// [`view`] on a chosen pool (the read replica for lists).
pub async fn view_on(st: &AppState, db: &sqlx::PgPool, client: Uuid, id: Uuid, with_events: bool) -> ApiResult<Value> {
    let row: Option<ViewRow> =
        sqlx::query_as(concat!("SELECT ", view_columns!(), " FROM documents WHERE id = $1 AND client_id = $2"))
            .bind(id)
            .bind(client)
            .fetch_optional(db)
            .await?;
    let row = row.ok_or_else(ApiError::not_found)?;
    let created = row.created_at;
    let malaysian = row.doctype.contains("@my-");
    let delayed = row.delayed_at.is_some() && row.state == "validated" && !row.report_only;
    let mut v = view_json(st, row)?;
    if delayed && let Some(delay) = crate::delay::view(st, id).await? {
        v["delay"] = delay;
    }
    if malaysian && let Some(clearance) = crate::myinvois::view(st, id).await? {
        v["clearance"] = clearance;
    }
    if with_events {
        let events: Vec<(String, Option<Vec<u8>>, time::OffsetDateTime)> =
            sqlx::query_as(
                // Events are never older than their document (a day of slack): only the months from its
                // creation on are searched (document_events is partitioned by month).
                "SELECT state, detail, created_at FROM document_events WHERE document_id = $1 AND created_at >= $2 ORDER BY id",
            )
            .bind(id)
            .bind(created - time::Duration::days(1))
            .fetch_all(db)
                .await?;
        let events: Vec<Value> = events
            .into_iter()
            .map(|(s, d, at)| {
                let detail = d.and_then(|d| st.vault.open_string(&format!("event:{id}"), &d).ok());
                json!({ "event": s, "detail": detail, "at": crate::rfc3339(at) })
            })
            .collect();
        v["events"] = Value::Array(events);
    }
    Ok(v)
}

/// A document as the API shows it, from its row (without events).
pub fn view_json(st: &AppState, r: ViewRow) -> ApiResult<Value> {
    let ViewRow {
        id,
        direction,
        state,
        fta_state,
        kind,
        number,
        doc_uuid,
        issue_date,
        sender,
        receiver,
        doctype,
        overview,
        errors,
        acknowledged_at: acked,
        created_at: created,
        updated_at: updated,
        report_only,
        pint_version,
        delayed_at: _,
        failure,
    } = r;
    let open = |field: &str, sealed: Vec<u8>| match st.vault.open(&format!("doc:{id}:{field}"), &sealed) {
        Ok(v) => serde_json::from_slice(&v).unwrap_or(Value::Null),
        // One that this replica cannot read (sealed with a key that it does not have yet) does not take the list away.
        Err(e) => {
            tracing::error!(%id, error = %e, "a document's {field} cannot be read");
            Value::Null
        }
    };
    let errors = errors.map_or(json!([]), |e| open("errors", e));
    let overview = overview.map_or(Value::Null, |o| open("overview", o));
    let status = bridge_status(&state, &fta_state, report_only);
    let message = match status {
        "rejected" => errors
            .as_array()
            .and_then(|a| a.first())
            .and_then(|e| e["message"].as_str())
            .map(|m| format!("Rejected: {m}")),
        _ => None,
    };
    Ok(json!({
        "id": id, "status": status, "message": message, "direction": direction, "state": state, "fta_state": fta_state,
        "kind": kind, "number": number, "uuid": doc_uuid, "issue_date": issue_date, "sender": sender, "receiver": receiver,
        "seller_name": overview["seller_name"], "buyer_name": overview["buyer_name"], "currency": overview["currency"],
        "amount_due": overview["amount_due"], "due_date": overview["due_date"], "document_type": doctype,
        "pint_version": pint_version, "errors": errors, "acknowledged_at": acked.map(crate::rfc3339),
        "created_at": crate::rfc3339(created), "updated_at": crate::rfc3339(updated), "failure": failure.view(st, id),
    }))
}

/// Who a document is between and how much it asks for (`documents.overview`, where it is sealed).
fn overview(u: &Ubl) -> Value {
    /// Characters of a name, which goes into every list: UBL has no bound for it.
    const MAX_NAME: usize = 200;
    let name = |p: &ubl::Party| p.name.as_ref().map(|n| n.chars().take(MAX_NAME).collect::<String>());
    // The day alone, as of the issue date, and none before the common era, which the XSD knows too.
    let is_day = |d: &&str| time::Date::parse(d, time::macros::format_description!("[year]-[month]-[day]")).is_ok();
    let due_date = u.due_date.as_deref().and_then(|d| d.get(..10)).filter(is_day);
    json!({ "seller_name": name(&u.seller), "buyer_name": name(&u.buyer), "currency": u.currency,
            "amount_due": u.payable.map(|a| a.to_string()), "due_date": due_date })
}

fn sealed_overview(st: &AppState, id: Uuid, u: &Ubl) -> Vec<u8> {
    st.vault.seal(&format!("doc:{id}:overview"), overview(u).to_string().as_bytes())
}

/// Looks up an earlier request with this Idempotency-Key using `exec` (pool or open transaction): returns its
/// document id, or a 409 conflict when the key was used for a different body.
async fn idempotent_match_in<'e, E>(exec: E, client: Uuid, key: Option<&str>, digest: &[u8]) -> ApiResult<Option<Uuid>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let Some(key) = key else { return Ok(None) };
    let found: Option<(Uuid, Vec<u8>)> =
        sqlx::query_as("SELECT id, request_sha256 FROM documents WHERE client_id = $1 AND idempotency_key = $2")
            .bind(client)
            .bind(key)
            .fetch_optional(exec)
            .await?;
    match found {
        None => Ok(None),
        Some((_, sha)) if sha != digest => {
            Err(ApiError::conflict("this Idempotency-Key was already used for a different document"))
        }
        Some((id, _)) => Ok(Some(id)),
    }
}

/// A repeat of an earlier request with this Idempotency-Key: the document it made, or a conflict when the
/// key was used for another body.
async fn idempotent_repeat(st: &AppState, client: Uuid, key: Option<&str>, digest: &[u8]) -> ApiResult<Option<Value>> {
    match idempotent_match_in(&st.db, client, key, digest).await? {
        None => Ok(None),
        Some(id) => Ok(Some(view(st, client, id, false).await?)),
    }
}

/// Whether a failed statement surely changed nothing: it never reached the server, or the server refused it. A
/// connection lost on the way may have taken the statement (or a COMMIT) with only the answer lost.
pub fn surely_unwritten(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Database(_))
}

fn unique_violation(e: &sqlx::Error) -> Option<&str> {
    match e {
        sqlx::Error::Database(d) if d.is_unique_violation() => Some(d.constraint().unwrap_or("")),
        _ => None,
    }
}

/// Refuses an accepted document after all: a tax authority did, before it was sent.
pub async fn refuse_in(conn: &mut Conn, st: &AppState, id: Uuid, found: &[Violation]) -> Result<(), sqlx::Error> {
    store_errors_in(conn, st, id, &found).await?;
    transition_in(conn, st, id, Some("rejected"), None, Some(&summary(found))).await
}

/// The checks of a submission (POST /v1/documents and POST /v1/validate, which may name the day): the profile, then our
/// endpoint policy. With the document as it goes out: an Omani one gets the UUID its country computes
/// ([`corner5::omani_uuid`]).
pub async fn check<'a>(st: &AppState, xml: &'a str, on: Option<Date>) -> ApiResult<(Cow<'a, str>, Checked)> {
    let mut xml = Cow::Borrowed(xml);
    let mut wrong = None;
    if st.cfg.specifications.iter().any(|s| s.name == "pint-om") {
        let owned = xml.to_string();
        match st.compute(move || corner5::omani_uuid(&owned)).await.map_err(ApiError::internal)? {
            Some(Ok(completed)) => xml = Cow::Owned(completed),
            Some(Err(v)) => wrong = Some(vec![v]),
            None => {}
        }
    }
    let day = on.unwrap_or_else(today);
    let mut checked = validate(st, &xml, Some(day)).await.map_err(|Unavailable(e)| {
        tracing::warn!(error = %e, "validation service unavailable");
        ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "validation_unavailable",
            "the validation service is unavailable; nothing was stored, retry later",
        )
    })?;
    // A PINT-conformant endpoint need not be a participant we can send as or to.
    // Keep the local endpoint policy separate from the profile's scheme checks.
    let refused = match &checked.verdict {
        Ok(u) => ubl::submission_endpoints(u).err().map(|v| vec![v]).or(wrong),
        Err(_) => None,
    };
    if let Some(found) = refused {
        let owned = xml.to_string();
        let placed = move || match Document::parse(&owned) {
            Ok(doc) => ubl::place_fields(&doc, found),
            Err(_) => found,
        };
        checked.verdict = Err(st.compute(placed).await.map_err(ApiError::internal)?);
    }
    Ok((xml, checked))
}

/// POST /v1/documents: a PINT AE invoice or credit note from a client's software. Stored with its events and
/// jobs in one transaction: either everything (and it will be sent and reported) or nothing. A sandbox account's
/// document takes the same path to the simulated network (`sandbox`).
pub async fn submit(
    st: &AppState,
    client: Uuid,
    sandbox: bool,
    xml: &str,
    idempotency_key: Option<&str>,
    hints: &Hints,
) -> ApiResult<(bool, Value)> {
    submit_with(st, client, sandbox, xml, idempotency_key, hints, |v| std::future::ready(json!(v))).await
}

/// [`submit`] with the errors of a refused document and the warnings written by `describe` (a JSON submission names the
/// field of each, `json_doc::errors`). The warnings are in the answer to this request only: they are not stored.
pub async fn submit_with<F: Future<Output = Value> + Send>(
    st: &AppState,
    client: Uuid,
    sandbox: bool,
    xml: &str,
    idempotency_key: Option<&str>,
    hints: &Hints,
    describe: impl Fn(Vec<Violation>) -> F + Send,
) -> ApiResult<(bool, Value)> {
    let digest = match hints == &Hints::default() {
        true => sha256(xml.as_bytes()),
        // Another document for the tax authority.
        false => sha256(format!("{xml}\n{hints:?}").as_bytes()),
    };
    if let Some(v) = idempotent_repeat(st, client, idempotency_key, &digest).await? {
        return Ok((false, v));
    }
    if sandbox && !crate::sandbox::quota_available(st, client).await? {
        // A concurrent request with the same Idempotency-Key may have just taken the last quota slot.
        if let Some(v) = idempotent_repeat(st, client, idempotency_key, &digest).await? {
            return Ok((false, v));
        }
        return Err(crate::sandbox::refuse(st, client).await);
    }
    let (xml, Checked { verdict: mut checked, warnings }) = check(st, xml, None).await?;
    let (sender, receiver, doctype, process) = match &checked {
        Ok(u) => {
            let (s, r) = u.sender_receiver();
            (
                s.endpoint.clone().unwrap_or_default(),
                r.endpoint.clone().unwrap_or_default(),
                u.document_type().uri(),
                u.process().uri(),
            )
        }
        Err(_) => Default::default(),
    };
    let mut sender_country = None;
    let mut clearance = None;
    let mut iras = false;
    if let Some(spec) = checked.as_ref().ok().and_then(Ubl::spec) {
        // A client may only send as a participant it registered, verified and in the SML (a sandbox account: one
        // of its sandbox participants), and in a specification of that participant.
        let participant: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT country, tax_id FROM participants WHERE client_id = $1 AND lower(value) = lower($2) AND status = $3 AND $4 = ANY(specifications)",
        )
        .bind(client)
        .bind(&sender)
        .bind(if sandbox { "sandbox" } else { "registered" })
        .bind(spec.name)
        .fetch_optional(&st.db)
        .await?;
        let Some((country, tax_id)) = participant else {
            let of = if spec.is_uae() { String::new() } else { format!(" for {}", spec.name) };
            return Err(ApiError::forbidden(format!(
                "{sender} is not a registered participant of this account{of} (POST /v1/participants, then the operator's verification)"
            )));
        };
        let taxed = matches!((country.as_str(), spec.name), ("MY", "pint-my") | ("SG", "pint-sg"));
        if taxed && !sandbox && tax_id.is_none() {
            return Err(ApiError::forbidden(format!(
                "{sender} was registered without a tax_id: the operator has to say which one its tax authority knows, or `exempt` (fiscenvo-asp participant-tax-id)"
            )));
        }
        sender_country = Some(country);
        let tax_id = tax_id.filter(|t| taxed && t != crate::myinvois::EXEMPT);
        iras = tax_id.is_some() && spec.name == "pint-sg" && !sandbox && hints.iras != Some(false);
        if let Some(tax_id) = tax_id.filter(|_| spec.name == "pint-my") {
            let (xml, hints) = (xml.to_string(), hints.clone());
            let now = time::OffsetDateTime::now_utc();
            let built = st.compute(move || {
                crate::myinvois::document::build(&xml, &tax_id, &hints, now).map(|document| (tax_id, document))
            });
            match built.await.map_err(ApiError::internal)? {
                // A sandbox account's documents go nowhere, to no tax authority either.
                Ok(c) => clearance = (!sandbox).then_some(c),
                Err(v) => checked = Err(v),
            }
        }
    }
    let errors = match &checked {
        Err(v) => describe(v.clone()).await,
        Ok(_) => Value::Null,
    };
    let id = Uuid::new_v4();
    let u = checked.as_ref().ok();
    // The authority of the issuer's country, if it gets reports.
    let authority = u.and_then(|_| st.cfg.authority(&sender));
    let uae = authority.is_some_and(|a| a.country == "AE");
    let exempt = authority.map(|a| {
        a.exempt(&corner5::Facts {
            outbound: true,
            sender: &sender,
            receiver: &receiver,
            valid: true,
            seller_vat: u.is_some_and(|u| u.seller.vat_id.is_some()),
        })
    });
    let reported = exempt == Some(None) && st.cfg.fta_reporting;
    // Another authority's substitute identifiers mean nothing to this one; and what nobody gets a report of is sent.
    let stands_in = |a: &corner5::Authority| {
        corner5::of(&receiver).is_none_or(|b| b == a || !b.report_only.contains(&receiver.as_str()))
    };
    let report_only = (exempt == Some(None) && authority.is_some_and(stands_in) || clearance.is_some())
        && st.cfg.report_only_endpoints.iter().any(|e| e.eq_ignore_ascii_case(&receiver));
    // Decided here and stored (`peer_ap`), as the MLS depends on it. What the issuer's country asks for does not.
    let partner = crate::edelivery::of_receiver(st, &receiver).filter(|_| !report_only && !sandbox);
    if let Some(a) = corner5::of(&sender).filter(|a| a.specification.is_some())
        && partner.is_some()
        && st.cfg.stage == crate::config::Stage::Production
    {
        // UAE SA 1.0.5 (5.2, 13.4) and Oman SA 1.0.5: a sale outside Peppol names a substitute endpoint and is only reported.
        return Err(ApiError::forbidden(format!(
            "{receiver} is reached outside Peppol: for the {} submit the document with the endpoint that it names for such buyers (REPORT_ONLY_ENDPOINTS), and give it to the buyer yourself",
            a.name
        )));
    }
    if iras && partner.is_some() {
        // e-Tax Guide, type 2 (supplies outside InvoiceNow): another package, built from the accounts (IMDA, TX1 and TX2).
        return Err(ApiError::forbidden(format!(
            "{receiver} is reached outside Peppol, and IRAS takes such a sale only as data from the accounting system: submit it with iras=false and give IRAS its data from there"
        )));
    }
    // Stored, it would have its number and its report under way before the sending finds that nobody is there.
    if let Some(a) = authority.filter(|a| reported && a.withdraws_refused && !report_only && partner.is_none())
        && let Some((why, registered)) = not_on_peppol(st, sandbox, &receiver, &doctype, &process).await
    {
        // The network may have said nothing to a concurrent request with the same Idempotency-Key, and it is stored.
        if let Some(v) = idempotent_repeat(st, client, idempotency_key, &digest).await? {
            return Ok((false, v));
        }
        let instead = a.instead(u.is_some_and(|u| u.self_billed), &st.cfg.report_only_endpoints);
        return Err(if registered {
            ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "receiver_unreachable",
                format!(
                    "the receiver is registered on Peppol for this document, and its entry there cannot be used ({why}); nothing was stored or reported. Its provider has to mend that: submit the document again then"
                ),
            )
        } else {
            ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "receiver_not_on_peppol",
                format!(
                    "the receiver cannot get this document over Peppol ({why}); nothing was stored or reported. {instead}"
                ),
            )
        });
    }
    // Final from the first event on for a document of another specification. A refused one is never reported either:
    // where only PINT AE is exchanged its first event says `pending` all the same, as it always did.
    let pint_ae_only = st.cfg.specifications.iter().all(|s| s.is_uae());
    let fta_state = if authority.is_some() || iras || u.is_none() && pint_ae_only { "pending" } else { "not_required" };
    let kind = u.map(|u| match u.kind {
        ubl::Kind::Invoice => "invoice",
        ubl::Kind::CreditNote => "credit_note",
    });
    let stored = st.blobs.put(&st.vault, &format!("doc:{id}:payload"), xml.as_bytes()).await.map_err(|e| {
        tracing::warn!(error = %e, "document store unavailable");
        ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "the document store is unavailable; nothing was stored, retry later",
        )
    })?;
    let stored_ref = stored.clone();
    let mut committing = false;
    let result: Result<Option<ApiResult<(bool, Value)>>, ApiError> = async {
    let mut tx = st.db.begin().await?;
    if sandbox {
        if idempotency_key.is_some() {
            // Lock the account first so a concurrent retry with the same Idempotency-Key waits for the first
            // request to commit, then sees it here before the quota or invoice-number check can refuse it.
            sqlx::query("SELECT 1 FROM clients WHERE id = $1 FOR NO KEY UPDATE").bind(client).execute(&mut *tx).await?;
            if let Some(id) = idempotent_match_in(&mut *tx, client, idempotency_key, &digest).await? {
                drop(tx);
                return Ok(Some(Ok((false, view(st, client, id, false).await?))));
            }
        }
        if !crate::sandbox::quota_in(&mut tx, st, client).await? {
            drop(tx);
            return Ok(Some(Err(crate::sandbox::refuse(st, client).await)));
        }
    }
    let mut corrects = None;
    if let Some(u) = u.filter(|_| !uae) {
        let new = Correction {
            id,
            sandbox,
            reported,
            not_for_iras: hints.iras == Some(false) && partner.is_none(),
            sender: &sender,
            kind: kind.unwrap_or("unknown"),
            number: &u.number,
            uuid: &u.uuid,
        };
        match replace_refused_in(&mut tx, st, client, &new).await? {
            Ok(old_report) => corrects = old_report,
            Err(e) => return Ok(Some(Err(e))),
        }
    }
    if sandbox
        && let Some(u) = u
        && let Err(e) = crate::sandbox::check_number_in(&mut tx, client, &sender, u).await
    {
        return Ok(Some(Err(e)));
    }
    // The UAE and Oman have every document of their own answered.
    let positive_mls_expected = !report_only
        && partner.is_none()
        && corner5::of(&sender).is_some_and(|a| a.country != "SK" && a.has(&receiver))
        && st.cfg.mls_type.eq_ignore_ascii_case("ALWAYS_SEND");
    let inserted = sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, process, idempotency_key, request_sha256, payload, sbdh_instance_id, retain_until, report_only, pint_version, sandbox, positive_mls_expected, sender_country, mls_type, peer_ap, envelope_bytes, overview)
         VALUES ($1, $2, 'outbound', 'received', $20, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $21, $22, $23, $24, $25)",
    )
    .bind(id)
    .bind(client)
    .bind(kind.unwrap_or("unknown"))
    .bind(u.map(|u| u.number.clone()))
    .bind(u.map(|u| u.uuid.clone()).filter(|uuid| !uuid.is_empty()))
    .bind(u.map(|u| u.issue_date.clone()))
    .bind(&sender)
    .bind(&receiver)
    .bind(&doctype)
    .bind(&process)
    .bind(idempotency_key)
    .bind(&digest)
    .bind(stored)
    .bind(Uuid::new_v4().to_string())
    .bind(match (sandbox, u.is_some()) {
        (true, accepted) => retain_sandbox(st, accepted),
        (false, true) => retain_until(st),
        (false, false) => retain_refused(),
    })
    .bind(report_only)
    .bind(u.map(|u| u.pint_version).filter(|v| !v.is_empty()))
    .bind(sandbox)
    .bind(positive_mls_expected)
    .bind(fta_state)
    .bind(sender_country)
    .bind(&st.cfg.mls_type)
    .bind(partner.map(|p| p.peer()))
    .bind(xml.len() as i32)
    .bind(u.map(|u| sealed_overview(st, id, u)))
    .execute(&mut *tx)
    .await;
    if let Err(e) = &inserted
        && let Some(constraint) = unique_violation(e)
    {
        // A concurrent request got there first: answer as its repeat, or as the duplicate it is.
        let constraint = constraint.to_string();
        drop(tx);
        if let Some(v) = idempotent_repeat(st, client, idempotency_key, &digest).await? {
            return Ok(Some(Ok((false, v))));
        }
        if constraint == "documents_outbound_uuid"
            && let Some(u) = u
        {
            let existing: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM documents WHERE client_id = $1 AND direction = 'outbound' AND doc_uuid = $2 AND state <> 'rejected'")
                .bind(client)
                .bind(&u.uuid)
                .fetch_optional(&st.db)
                .await?;
            let existing = existing.map(|e| e.0.to_string()).unwrap_or_default();
            return Ok(Some(Err(ApiError::conflict(format!(
                "a document with UUID {} was already submitted as {existing}",
                u.uuid
            )))));
        }
        if constraint == "documents_outbound_number"
            && let Some(u) = u
        {
            // Only this client's own document is named: the identifier may have belonged to another client before.
            let existing: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM documents WHERE client_id = $4 AND direction = 'outbound' AND lower(sender) = lower($1) AND kind = $2 AND number = $3 AND state <> 'rejected' AND NOT sandbox ORDER BY created_at LIMIT 1")
                .bind(&sender)
                .bind(kind.unwrap_or("unknown"))
                .bind(&u.number)
                .bind(client)
                .fetch_optional(&st.db)
                .await?;
            let existing = existing.map(|e| format!(" as {}", e.0)).unwrap_or_default();
            return Ok(Some(Err(ApiError::conflict(format!(
                "{} number {} of {sender} was already submitted{existing}{}; a corrected document needs a credit note or a new number",
                kind.unwrap_or("document"),
                u.number,
                another_uuid(u)
            )))));
        }
        return Ok(Some(Err(ApiError::conflict(format!(
            "this document conflicts with one already stored ({constraint})"
        )))));
    }
    inserted?;
    if let Some(report) = corrects {
        sqlx::query("UPDATE documents SET tdd_attempt = 1, tdd_uuid = $2 WHERE id = $1")
            .bind(id)
            .bind(report)
            .execute(&mut *tx)
            .await?;
    }
    let now = Current { client_id: client, state: "received", fta_state, report_only };
    event_in(&mut tx, st, id, "received", &now, None).await?;
    match &checked {
        Err(violations) => {
            store_errors_in(&mut tx, st, id, &errors).await?;
            transition_in(&mut tx, st, id, Some("rejected"), Some("not_required"), Some(&summary(violations))).await?;
        }
        Ok(u) => {
            transition_in(&mut tx, st, id, Some("validated"), None, None).await?;
            let c = &st.cfg.cluster;
            if uae
                && let Some(last) = crate::deadlines::transmitted_late(
                    &u.issue_date,
                    time::OffsetDateTime::now_utc().to_offset(time::macros::offset!(+4)).date(),
                    c.transmission_deadline_days,
                    &c.business_holidays,
                )
            {
                // A sandbox document is no tax record: it stays out of the production counters.
                if !sandbox {
                    crate::metrics::inc(&st.metrics.late_transmissions);
                }
                let note = format!(
                    "transmitted after the deadline: issued {}, last day {last} ({} Business Days, MD 197/2026); sent and reported all the same",
                    u.issue_date, c.transmission_deadline_days
                );
                transition_in(&mut tx, st, id, None, None, Some(&note)).await?;
            }
            if let Some((tax_id, document)) = &clearance {
                crate::myinvois::queue_in(&mut tx, st, id, tax_id, document).await?;
            } else if let Some(a) = authority.filter(|_| report_only) {
                let note = format!("report-only receiver: reported to the {}, not sent over Peppol", a.name);
                transition_in(&mut tx, st, id, None, None, Some(&note)).await?;
            } else {
                enqueue_in(&mut tx, JOB_SEND, id, 0).await?;
            }
            if partner.is_some() {
                transition_in(&mut tx, st, id, None, None, Some(NOT_PEPPOL)).await?;
            }
            match exempt {
                None if iras => {
                    let note = "its data goes to IRAS once the receiver's access point has signed for it";
                    transition_in(&mut tx, st, id, None, None, Some(note)).await?;
                }
                None if hints.iras == Some(false) => {
                    transition_in(&mut tx, st, id, None, None, Some("not for IRAS, as its sender says")).await?;
                }
                None => transition_in(&mut tx, st, id, None, None, Some(NOT_REPORTED)).await?,
                Some(None) if reported => enqueue_in(&mut tx, JOB_REPORT, id, 0).await?,
                Some(why) => {
                    let note = why.unwrap_or("FTA reporting is turned off (FTA_REPORTING=off)");
                    transition_in(&mut tx, st, id, None, Some("not_required"), Some(note)).await?;
                }
            }
        }
    }
    committing = true;
    tx.commit().await?;
    Ok(None)
    }
    .await;
    match result {
        Ok(None) => {}
        // Not stored: the object (if any) is nobody's.
        Ok(Some(answer)) => {
            let _ = st.blobs.delete(&stored_ref).await;
            return answer;
        }
        Err(e) => {
            // An error from COMMIT does not say it did not commit (the answer may be what was lost): the object
            // stays, at worst an orphan; the client's retry finds the document if it was stored.
            if !committing {
                let _ = st.blobs.delete(&stored_ref).await;
            }
            return Err(e);
        }
    }
    st.wake.notify_one();
    if !sandbox {
        crate::metrics::inc(&st.metrics.submitted);
        if checked.is_err() {
            crate::metrics::inc(&st.metrics.rejected);
        }
    }
    let mut v = view(st, client, id, false).await?;
    v["warnings"] = describe(warnings).await;
    Ok((true, v))
}

fn summary(v: &[Violation]) -> String {
    v.iter().map(|x| format!("[{}] {}", x.rule, x.message)).collect::<Vec<_>>().join("; ")
}

async fn store_errors_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    v: &impl serde::Serialize,
) -> Result<(), sqlx::Error> {
    let sealed = st.vault.seal(&format!("doc:{id}:errors"), &serde_json::to_vec(v).unwrap_or_default());
    sqlx::query("UPDATE documents SET errors = $2 WHERE id = $1").bind(id).bind(sealed).execute(conn).await?;
    Ok(())
}

/// Of a number submitted twice: the documents differ in their UUID, where the specification has one.
pub fn another_uuid(u: &Ubl) -> &'static str {
    if u.uuid.is_empty() { "" } else { " (another UUID)" }
}

/// How long a submission waits for the network's word on its receiver.
const LOOKUP_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

/// Why `receiver` cannot get this document over Peppol, when the network says so for good, as it would to the job that
/// sends it; and whether it is registered for it all the same. No answer says nothing: the document is taken, and sent once
/// there is one.
async fn not_on_peppol(
    st: &AppState,
    sandbox: bool,
    receiver: &str,
    doctype: &str,
    process: &str,
) -> Option<(String, bool)> {
    use crate::transport::{SendError, resolve};
    if sandbox {
        return crate::sandbox::unreachable(receiver).map(|why| (why, false));
    }
    let (doctype, process) = (Id::parse(doctype)?, Id::parse(process)?);
    let receiver = Id::participant(receiver);
    match tokio::time::timeout(LOOKUP_PATIENCE, resolve(st, &receiver, &doctype, &process)).await {
        Ok(Err(SendError::Permanent(why))) => Some((why, true)),
        Ok(Err(SendError::Unregistered(why) | SendError::Unsupported(why))) => Some((why, false)),
        _ => None,
    }
}

/// A submitted document that may be the correction of a refused one.
#[derive(Clone, Copy)]
struct Correction<'a> {
    id: Uuid,
    sandbox: bool,
    /// Its tax authority gets a report about it.
    reported: bool,
    /// Its sender says that IRAS is not to get it.
    not_for_iras: bool,
    sender: &'a str,
    kind: &'a str,
    number: &'a str,
    uuid: &'a str,
}

/// The refused document, as [`replace_refused_in`] finds it.
#[derive(sqlx::FromRow)]
struct Refused {
    id: Uuid,
    fta_state: String,
    report_stands: bool,
    doc_uuid: Option<String>,
    tdd_uuid: Option<Uuid>,
    /// A correction itself, whose report replaces that of the one before it and never went out.
    owes_report: bool,
    /// An access point signed for it, and that is not recorded with it yet.
    unrecorded: bool,
    /// A tax authority validated it: it counts there until it is cancelled, which comes first.
    cleared: bool,
}

/// A new document under the number of one that the receiver's access point refused is its correction and takes its
/// place (the UAE has its own rule: a credit note or a new number). Returns the UUID of the report that the new
/// document's one replaces, where a refused document's report stands until then.
async fn replace_refused_in(
    conn: &mut Conn,
    st: &AppState,
    client: Uuid,
    new: &Correction<'_>,
) -> Result<ApiResult<Option<Uuid>>, sqlx::Error> {
    let Correction { id: by, sandbox, reported, not_for_iras, sender, kind, number, uuid } = *new;
    let refused: Option<Refused> = sqlx::query_as(concat!(
        "SELECT id, fta_state, report_stands, doc_uuid, tdd_uuid,
                ",
        correction!(),
        " AND tdd_dispatched_at IS NULL AND tdd_receipt IS NULL AS owes_report,
                EXISTS (SELECT 1 FROM peer_acceptances p
                         WHERE p.ref_id = d.id
                           AND (p.transmission = ",
        present_transmission!(),
        " AND d.receipt IS NULL
                                OR p.transmission = CASE d.tdd_attempt WHEN 0 THEN 'tdd' ELSE 'tdd-r-' || d.tdd_attempt END
                                   AND d.tdd_receipt IS NULL)) AS unrecorded,
                EXISTS (SELECT 1 FROM clearances c WHERE c.document_id = d.id AND c.state = 'valid') AS cleared
           FROM documents d
          WHERE client_id = $1 AND direction = 'outbound' AND lower(sender) = lower($2) AND kind = $3 AND number = $4
            AND state = 'failed' AND (mls_rejected OR report_stands) AND sandbox = $5
            FOR UPDATE"
    ))
    .bind(client)
    .bind(sender)
    .bind(kind)
    .bind(number)
    .bind(sandbox)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(refused) = refused else {
        return Ok(Ok(None));
    };
    let Refused {
        id: old,
        fta_state: fta,
        report_stands: stands,
        doc_uuid,
        tdd_uuid,
        owes_report,
        unrecorded,
        cleared,
    } = refused;
    // IRAS takes the last document of a UUID for the right one: nothing is withdrawn there, and one that waits is not
    // sent at all. One on its way there now could arrive last, also one whose worker has stopped answering.
    let iras = corner5::of(sender).is_none();
    sqlx::query(
        "UPDATE jobs SET done_at = now()
          WHERE ref_id = $1 AND kind = 'iras' AND done_at IS NULL AND locked_until IS NULL",
    )
    .bind(old)
    .execute(&mut *conn)
    .await?;
    let working: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE ref_id = $1 AND kind IN ('send', 'report', 'iras') AND done_at IS NULL)",
    )
    .bind(old)
    .fetch_one(&mut *conn)
    .await?;
    let settled = iras || matches!(fta.as_str(), "withdrawn" | "not_required");
    let why = if sandbox {
        None
    } else if cleared {
        Some(format!(
            "which the tax authority has validated and which counts there: cancel it (POST /v1/documents/{old}/cancel) and submit this one again once its clearance is cancelled; more than 72 hours after the validation it cannot be cancelled any more: issue a credit note, and this one under a new number"
        ))
    } else if !settled && (!stands || report_unanswered(conn, st, old).await?) {
        // Another report now could be overtaken by it.
        Some(format!(
            "whose report to the tax authority is still open; submit it again once that one's fta_state is no longer {fta}"
        ))
    } else if stands && !reported {
        Some("whose report to the tax authority stands, while this document would not be reported; cancel that one first".into())
    } else if iras && not_for_iras && fta != "not_required" {
        // e-Tax Guide 11.9 to 11.11: what IRAS has or was to get is corrected there too.
        Some("which was for IRAS: its correction is too, submit it without iras=false".into())
    } else if working || unrecorded {
        // A replaced document's jobs do nothing any more: a receipt or a report would be lost.
        Some("whose transmission is not recorded yet; submit it again in a minute".into())
    } else if stands && owes_report {
        Some("whose own report never reached the tax authority; the operator has to send it first (fiscenvo-asp document-retry)".into())
    } else {
        // IRAS's e-Tax Guide 11.10.
        doc_uuid
            .filter(|u| iras && fta != "not_required" && !u.eq_ignore_ascii_case(uuid))
            .map(|u| format!("and has to keep its UUID {u}: IRAS would take it for another sale"))
    };
    if let Some(why) = why {
        return Ok(Err(ApiError::conflict(format!("{kind} number {number} of {sender} corrects {old}, {why}"))));
    }
    sqlx::query(
        "UPDATE documents SET state = 'rejected', updated_at = now(),
                fta_state = CASE WHEN report_stands AND tdd_dispatched_at IS NULL OR $2 AND fta_state = 'pending'
                                 THEN 'not_required' ELSE fta_state END
          WHERE id = $1",
    )
    .bind(old)
    .bind(iras)
    .execute(&mut *conn)
    .await?;
    record_event_in(conn, st, old, "rejected", Some(&format!("replaced by its correction {by}"))).await?;
    Ok(Ok(stands.then(|| tdd_uuid.unwrap_or(old))))
}

/// Corner 5's access point has refused the attempt `a` (of `tdd_attempts`) each time it went out, or was never reached. After a
/// time without an answer it may be there all the same.
macro_rules! refused_at_the_door {
    () => {
        "(a.receipt IS NULL AND a.unanswered IS NOT DISTINCT FROM 0)"
    };
}
pub(crate) use refused_at_the_door;

/// The present attempt at the report of the document `d` is not at corner 5: not sent yet, or [`refused_at_the_door`].
macro_rules! report_absent {
    () => {
        concat!(
            "(d.tdd_peer_ap IS NULL
              OR EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = d.id AND a.attempt_no = d.tdd_attempt AND a.kind <> 'W'
                            AND a.dispatched_at IS NOT NULL AND ",
            refused_at_the_door!(),
            "))"
        )
    };
}
pub(crate) use report_absent;

/// Whether corner 5 may still have a document's latest report before it: sent, however that ended here, and neither
/// answered nor overdue. The architectures of Oman (§9.1.2) and Slovakia (§7.4.2): a report processed after the one that
/// replaces it or takes it back stands.
pub async fn report_unanswered(conn: &mut Conn, st: &AppState, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM tdd_attempts a JOIN documents d ON d.id = a.document_id
                         WHERE d.id = $1 AND a.kind <> 'W' AND a.attempt_no = d.tdd_attempt AND a.mls_code IS NULL AND NOT ",
        refused_at_the_door!(),
        " AND coalesce(a.sent_at, a.dispatched_at) > now() - make_interval(secs => $2))"
    ))
    .bind(id)
    .bind(st.cfg.cluster.mls_deadline.as_secs_f64())
    .fetch_one(conn)
    .await
}

/// What [`cancel`] looks at.
#[derive(sqlx::FromRow)]
struct Cancellable {
    sender: String,
    state: String,
    fta_state: String,
    /// It failed for good, and may be sent again until it is cancelled.
    given_up: bool,
    refused: bool,
    mls_rejected: bool,
    answered: bool,
    answer_due: time::OffsetDateTime,
    /// It has gone out, and was not refused each time.
    perhaps_there: bool,
    /// Its receiver's access point signed for it, and that is not recorded with it yet.
    unrecorded: bool,
}

/// The client gives up a document that has a report and did not reach its receiver: refused, with a report that stands; not
/// delivered so far, or not for good; or, where the authority allows it, delivered without the receiver's status message in
/// time (`Authority::cancels_unanswered`). It is not sent any more, and its report is taken back. False: no such document.
pub async fn cancel(st: &AppState, client: Uuid, id: Uuid, reason: &str, actor: &str) -> ApiResult<bool> {
    let mut tx = st.db.begin().await?;
    // Its job before the document, as the workers lock them.
    let sending: Option<bool> = sqlx::query_scalar(
        "SELECT j.locked_until IS NOT NULL FROM jobs j JOIN documents d ON d.id = j.ref_id
          WHERE j.ref_id = $1 AND j.kind = 'send' AND j.done_at IS NULL AND d.client_id = $2 FOR UPDATE OF j",
    )
    .bind(id)
    .bind(client)
    .fetch_optional(&mut *tx)
    .await?;
    let row: Option<Cancellable> = sqlx::query_as(concat!(
        "SELECT sender, state, fta_state, undelivered AND state = 'failed' AS given_up, report_stands AND NOT undelivered AS refused,
                mls_rejected, positive_mls_expected AS answered, coalesce(sent_at, created_at) + make_interval(secs => $3) AS answer_due,
                peer_ap IS NOT NULL AND send_unanswered IS DISTINCT FROM 0 AS perhaps_there,
                receipt IS NULL AND EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission = ",
        present_transmission!(),
        ") AS unrecorded
           FROM documents d
          WHERE id = $1 AND client_id = $2 AND direction = 'outbound' AND NOT report_only AND NOT sandbox FOR UPDATE"
    ))
    .bind(id)
    .bind(client)
    .bind(st.cfg.cluster.mls_deadline.as_secs_f64())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(d) = row else { return Ok(false) };
    let Some(authority) = corner5::of(&d.sender) else { return Ok(false) };
    // The operator may have had it sent again since the first look. (While the document is locked nobody can.)
    let queued: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE kind = 'send' AND ref_id = $1 AND ",
        crate::jobs::open_job!(),
        ")"
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let unreported = matches!(d.fta_state.as_str(), "not_required" | "withdrawn");
    if !d.given_up && (d.mls_rejected || unreported) {
        return Ok(false);
    }
    match d.state.as_str() {
        "validated" | "failed" if d.unrecorded => {
            return Err(ApiError::conflict(
                "its receiver has signed for it, and that is not recorded yet: ask again in a minute",
            ));
        }
        "validated" | "failed" if sending == Some(true) || queued && sending.is_none() => {
            return Err(ApiError::conflict("it is being sent at this moment: ask again in a minute"));
        }
        "validated" | "failed" => {}
        "sent" if d.answered && authority.cancels_unanswered => {
            if d.answer_due > time::OffsetDateTime::now_utc() {
                return Err(ApiError::conflict(format!(
                    "the receiver's access point has it and has until {} to say what became of it: without an answer by then it can be cancelled",
                    crate::rfc3339(d.answer_due)
                )));
            }
        }
        _ => return Ok(false),
    }
    let told = if d.perhaps_there && !d.refused {
        ", and the receiver, who may have the document all the same, has to be told"
    } else {
        ""
    };
    let note = format!("cancelled by the client, its report is taken back{told}: {reason}");
    // Also one that was refused may be under way again, for the receipt that was lost.
    sqlx::query(
        "UPDATE jobs SET done_at = now(), last_error = NULL WHERE ref_id = $1 AND kind = 'send' AND done_at IS NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // (Before the event, whose webhook says what can be done about it.)
    sqlx::query(
        "UPDATE documents SET undelivered = false, report_stands = false, mls_rejected = true, failure = $2, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(Failure::cancelled().sealed(st, id, "failure"))
    .execute(&mut *tx)
    .await?;
    if d.state == "failed" {
        record_event_in(&mut tx, st, id, "note", Some(&note)).await?;
    } else {
        transition_in(&mut tx, st, id, Some("failed"), None, Some(&note)).await?;
    }
    // (Not again while one is in hand: its worker may be ending it and wait for this document, and the queue would wait
    // for that worker.)
    if !unreported && !withdrawal_in_hand(&mut tx, id).await? {
        request_withdrawal_in(&mut tx, st, id).await?;
    }
    // (The reason is the client's own words: sealed, in the document's events.)
    crate::partner::audit(&mut tx, actor, None, Some(client), "document.cancel", &id.to_string(), json!({})).await?;
    crate::audit::commit(tx, st).await?;
    st.wake.notify_one();
    Ok(true)
}

/// Why a document of a country whose authority gets no reports here has none.
const NOT_REPORTED: &str = "not a PINT AE document: no FTA Tax Data Document";
/// Why a document exchanged with an eDelivery partner has no MLS.
const NOT_PEPPOL: &str = "exchanged with an eDelivery partner, outside Peppol: no MLS";

pub fn is_pint_ae(doctype: &Id) -> bool {
    doctype.value.contains("##urn:peppol:pint:billing-1@ae-1")
        || doctype.value.contains("##urn:peppol:pint:selfbilling-1@ae-1")
}

/// Whether C3 must send a positive MLS (`AP`/`AB`) for a validated inbound document.
///
/// Per Peppol Network Policy v1.0.0 Rule MLS-3 (2026-07-02), the network default when `MLS_TYPE` is absent or
/// unrecognised is `FAILURE_ONLY`; positive MLS is sent only when `MLS_TYPE=ALWAYS_SEND`.
/// Per UAE PASR §6 (2025.06.10), for UAE PINT AE business documents C3 MUST send an MLS for both positive and
/// negative validation outcomes.
pub fn should_send_positive_mls(doctype: &Id, mls_type: Option<&str>) -> bool {
    is_pint_ae(doctype) || mls_type.is_some_and(|v| v.eq_ignore_ascii_case("ALWAYS_SEND"))
}

/// Validates a SPIS value (the part after `0242:`) against OpenPeppol SPIS v1.0.0 §3.4:
/// `[0-9]{6}(-[0-9A-Z_]{3,12}(\.[0-9A-Z\-\._~]{3,24})?)?` (case-insensitive, max 44 characters).
pub fn is_valid_spis_value(spis: &str) -> bool {
    let b = spis.as_bytes();
    if b.len() < 6 || b.len() > 44 || !b[..6].iter().all(u8::is_ascii_digit) {
        return false;
    }
    if b.len() == 6 {
        return true;
    }
    if b[6] != b'-' {
        return false;
    }
    let rest = &spis[7..];
    let (use_case, suffix) = match rest.split_once('.') {
        Some((u, s)) => (u, Some(s)),
        None => (rest, None),
    };
    if !(3..=12).contains(&use_case.len()) || !use_case.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return false;
    }
    if let Some(s) = suffix
        && (!(3..=24).contains(&s.len())
            || !s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~')))
    {
        return false;
    }
    true
}

/// Validates an inbound `MLS_TO` participant identifier against SBDH v2.0.2 §2.6.1, SPIS v1.0.0 §3.4, and
/// SPOG on MLS v1.0.0 §5.1: scheme MUST be `iso6523-actorid-upis`, participant identifier scheme MUST be `0242`,
/// syntax MUST match SPIS, and its 6-digit Main ID MUST match the signing C2's SPID from its AP certificate CN.
/// Invalid or uncorrelated values are ignored so C3 falls back to `0242:<c2_spid>`.
pub fn validated_mls_to(mls_to: Option<&Id>, peer_cn: &str) -> Option<String> {
    let id = mls_to?;
    if !id.scheme.eq_ignore_ascii_case(sbdh::PARTICIPANT_SCHEME) {
        return None;
    }
    validated_mls_to_value(Some(&id.value), peer_cn)
}

/// Whether `s` is a valid 6-digit Peppol SPIS Main ID.
pub fn is_valid_spid(s: &str) -> bool {
    s.len() == 6 && s.bytes().all(|c| c.is_ascii_digit())
}

/// Validates a stored `MLS_TO` value (`0242:...`) against SPIS v1.0.0 §3.4, Peppol Network Policy Rule MLS-2
/// (Use Case ID, when present, MUST be case-insensitive `MLS`), and C2's certificate CN.
pub fn validated_mls_to_value(mls_to: Option<&str>, peer_cn: &str) -> Option<String> {
    let val = mls_to?;
    let spis = val.strip_prefix("0242:")?;
    if !is_valid_spis_value(spis) {
        return None;
    }
    if spis.len() > 6 {
        let use_case = spis[7..].split('.').next().unwrap_or("");
        if !use_case.eq_ignore_ascii_case("MLS") {
            return None;
        }
    }
    let c2_spid = spid_from_cn(peer_cn);
    if !is_valid_spid(&c2_spid) {
        return None;
    }
    if &spis[..6] != c2_spid.as_str() {
        return None;
    }
    Some(val.to_string())
}

/// The envelope must say what the document says: SBDH sender and receiver are the invoice's issuer and
/// receiver endpoints, and the document type and process are the invoice's.
fn envelope_matches(h: &Header, u: &Ubl) -> Result<(), Vec<Violation>> {
    let (s, r) = u.sender_receiver();
    let same = |e: &Option<String>, id: &Id| e.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(&id.value));
    let mut v = Vec::new();
    let mut bad = |rule: &str, message: &str| v.push(fatal(rule, message));
    if !same(&s.endpoint, &h.sender) {
        bad(
            "asp-sbdh-sender",
            "The envelope's sender is not the document's issuer (ibt-034, ibt-049 for self-billing)",
        );
    }
    if !same(&r.endpoint, &h.receiver) {
        bad(
            "asp-sbdh-receiver",
            "The envelope's receiver is not the document's receiver (ibt-049, ibt-034 for self-billing)",
        );
    }
    if u.document_type().value != h.document_type.value || u.process().value != h.process.value {
        bad("asp-sbdh-document-type", "The envelope's document type or process is not the document's");
    }
    if v.is_empty() { Ok(()) } else { Err(v) }
}

/// How the AS4 layer identifies an inbound transmission.
pub struct As4Message<'a> {
    pub message_id: &'a str,
    /// The sending access point (certificate CN; `edelivery::Partner::peer` for one outside Peppol).
    pub peer: &'a str,
    /// [`envelope_digest`]: the same transmission sent again has the same value.
    pub refs_sha256: &'a [u8],
    /// When it was sent, by its sender's clock (its AS4 timestamp), where that can be read.
    pub sent: Option<time::OffsetDateTime>,
    /// The size of its envelope, uncompressed (Peppol Network Policy 1.0.0, rule PT-1).
    pub bytes: usize,
}

/// What identifies a transmission across resends: the envelope's instance id, parties, document type and
/// process, and the document it carries. A sender's retry after a lost receipt re-signs and re-encrypts (new
/// digests, new timestamps) but carries the same envelope and document, so it is the same message again; the
/// same MessageId with another envelope or another document is not (a receipt for it would sign for content
/// we do not hold). Each part is length-prefixed, so no two different tuples hash alike.
pub fn envelope_digest(h: &Header, payload: &str) -> Vec<u8> {
    let mut d = Sha256::new();
    let parts =
        [h.instance_id.as_str(), &h.sender.value, &h.receiver.value, &h.document_type.uri(), &h.process.uri(), payload];
    for p in parts {
        d.update((p.len() as u64).to_be_bytes());
        d.update(p.as_bytes());
    }
    d.finalize().to_vec()
}

/// What became of an inbound business document.
#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Stored,
    /// A newly stored rejected inbound business document whose negative MLS (`RE`) is held until `ap::receive`
    /// builds and returns the synchronous signed AS4 Receipt (SPOG on MLS 1.0.0 §6.1).
    StoredRejected(Uuid),
    /// The same message, or the same document from the same access point, again: answer with a receipt.
    Duplicate,
    /// The receiver is not served here (PEPPOL:NOT_SERVICED).
    NotServiced,
    /// An identifier reused for different content.
    Conflict(&'static str),
    /// A sandbox account's daily quota is used up (simulated inbound documents only).
    OverQuota,
}

/// An earlier receipt of this MessageId from this access point: the same message again, or a reuse.
pub async fn seen_before(st: &AppState, m: &As4Message<'_>) -> Result<Option<Received>, sqlx::Error> {
    let row: Option<(Option<Vec<u8>>,)> =
        sqlx::query_as("SELECT refs_sha256 FROM as4_received WHERE peer_ap = $1 AND message_id = $2")
            .bind(m.peer)
            .bind(m.message_id)
            .fetch_optional(&st.db)
            .await?;
    Ok(row.map(|(refs,)| {
        if refs.as_deref() == Some(m.refs_sha256) {
            Received::Duplicate
        } else {
            Received::Conflict("this MessageId was already used for another message")
        }
    }))
}

/// Records the transmission for duplicate detection in the caller's transaction; false when another request
/// recorded it first.
pub async fn mark_received(conn: &mut Conn, m: &As4Message<'_>, document: Option<Uuid>) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query("INSERT INTO as4_received (peer_ap, message_id, refs_sha256, document_id) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING")
        .bind(m.peer)
        .bind(m.message_id)
        .bind(m.refs_sha256)
        .bind(document)
        .execute(conn)
        .await?
        .rows_affected()
        == 1)
}

pub enum ReceiveError {
    Unavailable(String),
}

impl From<sqlx::Error> for ReceiveError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "storing an inbound document");
        ReceiveError::Unavailable("storage".into())
    }
}

/// A business document our access point received for one of our participants: validated, then stored with
/// its duplicate marker, events, webhook, MLS and report jobs in one transaction.
pub async fn receive(st: &AppState, h: &Header, payload: &str, m: &As4Message<'_>) -> Result<Received, ReceiveError> {
    // Only what our SMP publishes for the receiver: the specifications it has, of those this service exchanges.
    let Some(spec) = crate::spec::of_transmission(&h.document_type, &h.process)
        .filter(|s| st.cfg.specifications.contains(s) && h.receiver.scheme == sbdh::PARTICIPANT_SCHEME)
    else {
        return Ok(Received::NotServiced);
    };
    // A national SMP names us before our record says so, and as long as a removal waits there or has failed. The operator has
    // verified them all, and a refusal is final for the sender.
    let owner: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT client_id, country FROM participants
          WHERE lower(value) = lower($1) AND (status = 'registered' OR $3 AND status IN ('pending', 'failed', 'deleting', 'delete_failed'))
            AND $2 = ANY(specifications)",
    )
    .bind(&h.receiver.value)
    .bind(spec.name)
    .bind(crate::national_smp::has(&h.receiver.value))
    .fetch_optional(&st.db)
    .await?;
    let Some((client, c4_country)) = owner else {
        return Ok(Received::NotServiced);
    };
    receive_for(st, h, payload, m, client, &c4_country, false).await
}

/// A received document for `client` (one of its participants is the receiver): validated, then stored like
/// [`receive`]. A sandbox account's simulated inbound document (`sandbox::simulate_inbound`) takes this path too.
pub async fn receive_for(
    st: &AppState,
    h: &Header,
    payload: &str,
    m: &As4Message<'_>,
    client: Uuid,
    c4_country: &str,
    sandbox: bool,
) -> Result<Received, ReceiveError> {
    let checked = validate(st, payload, None).await.map_err(|Unavailable(e)| {
        tracing::warn!(error = %e, "validation service unavailable; the sender will retry");
        ReceiveError::Unavailable("validation".into())
    })?;
    let checked = checked.verdict.and_then(|u| envelope_matches(h, &u).map(|()| u));
    let id = Uuid::new_v4();
    let digest = sha256(payload.as_bytes());
    let stored = st.blobs.put(&st.vault, &format!("doc:{id}:payload"), payload.as_bytes()).await.map_err(|e| {
        tracing::warn!(error = %e, "document store unavailable; the sender will retry");
        ReceiveError::Unavailable("storage".into())
    })?;
    let mut committing = false;
    let outcome =
        store_inbound(st, h, m, &checked, client, c4_country, sandbox, id, &digest, &stored, &mut committing).await;
    // Not stored (a duplicate, a conflict or trouble before COMMIT): the object is nobody's. After an error from
    // COMMIT it stays: the row may be stored (the answer lost) and the sender's retry then gets our receipt.
    if !matches!(outcome, Ok(Received::Stored | Received::StoredRejected(_))) && !(outcome.is_err() && committing) {
        let _ = st.blobs.delete(&stored).await;
    }
    outcome
}

/// The database half of [`receive`], in one transaction.
async fn store_inbound(
    st: &AppState,
    h: &Header,
    m: &As4Message<'_>,
    checked: &Result<Ubl, Vec<Violation>>,
    client: Uuid,
    c4_country: &str,
    sandbox: bool,
    id: Uuid,
    digest: &[u8],
    stored: &[u8],
    committing: &mut bool,
) -> Result<Received, ReceiveError> {
    let u = checked.as_ref().ok();
    let mut tx = st.db.begin().await?;
    if !mark_received(&mut tx, m, Some(id)).await? {
        drop(tx);
        return Ok(seen_before(st, m).await?.unwrap_or(Received::Duplicate));
    }
    if sandbox && !crate::sandbox::quota_in(&mut tx, st, client).await? {
        return Ok(Received::OverQuota);
    }
    // A partner outside Peppol gets no MLS and is in no Peppol report; its receipt is all it gets.
    let peppol = !crate::edelivery::is_peer(m.peer);
    let mls_to = validated_mls_to(h.mls_to.as_ref(), m.peer).filter(|_| peppol);
    if peppol && h.mls_to.is_some() && mls_to.is_none() {
        tracing::warn!(
            peer = %m.peer,
            mls_to = ?h.mls_to,
            "ignoring invalid or uncorrelated SBDH MLS_TO; falling back to sender SPID"
        );
    }
    let authority = st.cfg.authority(&h.receiver.value);
    let fta_state = if authority.is_some() { "pending" } else { "not_required" };
    let positive_mls = peppol && should_send_positive_mls(&h.document_type, h.mls_type.as_deref());
    let mls_required = positive_mls || peppol && checked.is_err();
    let inserted = sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, as4_message_id, retain_until, peer_ap, mls_to, pint_version, sandbox, mls_required, as4_timestamp, envelope_bytes, overview)
         VALUES ($1, $2, 'inbound', 'received', $21, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $22, $23, $24)
         ON CONFLICT (peer_ap, sbdh_instance_id) WHERE direction = 'inbound' DO NOTHING",
    )
    .bind(id)
    .bind(client)
    .bind(if h.doc_type == "CreditNote" { "credit_note" } else { "invoice" })
    .bind(u.map(|u| u.number.clone()))
    .bind(u.map(|u| u.uuid.clone()).filter(|uuid| !uuid.is_empty()))
    .bind(u.map(|u| u.issue_date.clone()))
    .bind(&h.sender.value)
    .bind(&h.receiver.value)
    .bind(h.document_type.uri())
    .bind(h.process.uri())
    .bind(digest)
    .bind(stored)
    .bind(&h.instance_id)
    .bind(m.message_id)
    .bind(if sandbox { retain_sandbox(st, u.is_some()) } else { retain_until(st) })
    .bind(m.peer)
    .bind(mls_to)
    .bind(u.map(|u| u.pint_version).filter(|v| !v.is_empty()))
    .bind(sandbox)
    .bind(mls_required)
    .bind(fta_state)
    .bind(m.sent)
    .bind(m.bytes as i32)
    .bind(u.map(|u| sealed_overview(st, id, u)))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        // The same SBD again under a new MessageId (the sender lost our receipt): one document, another receipt.
        let (existing, sha): (Uuid, Vec<u8>) = sqlx::query_as(
            "SELECT id, request_sha256 FROM documents WHERE direction = 'inbound' AND peer_ap = $1 AND sbdh_instance_id = $2",
        )
        .bind(m.peer)
        .bind(&h.instance_id)
        .fetch_one(&mut *tx)
        .await?;
        if sha != digest {
            return Ok(Received::Conflict("this SBDH InstanceIdentifier was already used for another document"));
        }
        sqlx::query("UPDATE as4_received SET document_id = $3 WHERE peer_ap = $1 AND message_id = $2")
            .bind(m.peer)
            .bind(m.message_id)
            .bind(existing)
            .execute(&mut *tx)
            .await?;
        *committing = true;
        tx.commit().await?;
        return Ok(Received::Duplicate);
    }
    // A simulated inbound document was no Peppol transmission: nothing for the Peppol Reporting.
    if !sandbox && peppol {
        sqlx::query("INSERT INTO transmissions (direction, other_ap, doctype, process, c1_country, c4_country, end_user, end_user_country) VALUES ('rx', $1, $2, $3, $4, $5, lower($6), $5)")
            .bind(m.peer)
            .bind(h.document_type.uri())
            .bind(h.process.uri())
            .bind(&h.country_c1)
            .bind(c4_country)
            .bind(&h.receiver.value)
            .execute(&mut *tx)
            .await?;
    }
    let now = Current { client_id: client, state: "received", fta_state, report_only: false };
    event_in(&mut tx, st, id, "received", &now, Some(&format!("from access point {}", m.peer))).await?;
    match checked {
        Ok(u) => {
            transition_in(&mut tx, st, id, Some("validated"), None, None).await?;
            // The same document in a new envelope is a valid transmission, but its receiver should not book it twice. (Two
            // that arrive at the same moment do not see each other.)
            let first: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM documents
                  WHERE client_id = $1 AND direction = 'inbound' AND number = $2 AND id <> $3 AND kind = $4
                    AND lower(sender) = lower($5) AND lower(receiver) = lower($6)
                    AND (doc_uuid = $7 OR $7 = '' AND doc_uuid IS NULL AND issue_date = $8)
                  ORDER BY created_at LIMIT 1",
            )
            .bind(client)
            .bind(&u.number)
            .bind(id)
            .bind(if h.doc_type == "CreditNote" { "credit_note" } else { "invoice" })
            .bind(&h.sender.value)
            .bind(&h.receiver.value)
            .bind(&u.uuid)
            .bind(&u.issue_date)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(first) = first {
                let note = format!("the same document was received before, in another envelope: {first}");
                record_event_in(&mut tx, st, id, "note", Some(&note)).await?;
            }
            let mut data = overview(u);
            data["id"] = json!(id);
            data["sender"] = json!(h.sender.value);
            data["receiver"] = json!(h.receiver.value);
            crate::webhooks::emit_in(&mut tx, st, client, "document.received", data).await?;
            // MLS: AP once the client has fetched/acknowledged it, else AB (forwarded) after MLS_GRACE_SECONDS
            // (default 300 s, inside the 10-minute UAE PASR MLS SLA).
            if positive_mls {
                enqueue_in(&mut tx, JOB_MLS, id, st.cfg.cluster.mls_grace.as_secs() as i64).await?;
            }
        }
        Err(v) => {
            store_errors_in(&mut tx, st, id, v).await?;
            transition_in(&mut tx, st, id, Some("rejected"), None, Some(&summary(v))).await?;
            // Built-in PINT AE validation is pure in-process Rust (zero external validator outage risk).
            // Hold negative MLS with a 15-second crash-safe fallback so `ap::receive` releases it only
            // AFTER the synchronous signed AS4 Receipt has been built and returned (SPOG on MLS 1.0.0 §6.1).
            if peppol {
                enqueue_in(&mut tx, JOB_MLS, id, if sandbox { 0 } else { 15 }).await?;
            }
        }
    }
    if !peppol {
        transition_in(&mut tx, st, id, None, None, Some(NOT_PEPPOL)).await?;
    }
    let facts = corner5::Facts {
        outbound: false,
        sender: &h.sender.value,
        receiver: &h.receiver.value,
        valid: checked.is_ok(),
        seller_vat: u.is_some_and(|u| u.seller.vat_id.is_some()),
    };
    match authority.map(|a| a.exempt(&facts)) {
        None => transition_in(&mut tx, st, id, None, None, Some(NOT_REPORTED)).await?,
        Some(None) if st.cfg.fta_reporting => enqueue_in(&mut tx, JOB_REPORT, id, 0).await?,
        Some(why) => {
            let note = why.filter(|_| st.cfg.fta_reporting);
            transition_in(&mut tx, st, id, None, Some("not_required"), note).await?;
        }
    }
    *committing = true;
    tx.commit().await?;
    st.wake.notify_one();
    if !sandbox {
        crate::metrics::inc(&st.metrics.received);
    }
    Ok(if !sandbox && peppol && checked.is_err() { Received::StoredRejected(id) } else { Received::Stored })
}

/// The SPID (scheme 0242 value) of an access point from its certificate CN: `PXX123456` -> `123456`.
pub fn spid_from_cn(cn: &str) -> String {
    let b = cn.as_bytes();
    if b.len() == 9
        && b[0] == b'P'
        && b[1].is_ascii_uppercase()
        && b[2].is_ascii_uppercase()
        && b[3..].iter().all(u8::is_ascii_digit)
    {
        cn[3..].to_string()
    } else {
        cn.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn statuses_and_spids() {
        let b = |s, f| super::bridge_status(s, f, false);
        assert_eq!(b("received", "pending"), "submitted");
        assert_eq!(b("validated", "pending"), "submitted");
        assert_eq!(b("rejected", "not_required"), "rejected");
        assert_eq!(b("sent", "reported"), "accepted");
        assert_eq!(b("delivered", "accepted"), "delivered");
        assert_eq!(b("delivered", "rejected"), "failed");
        assert_eq!(b("failed", "reported"), "failed");
        // Only a report-only document is done when the FTA has it.
        assert_eq!(b("validated", "reported"), "submitted");
        assert_eq!(super::bridge_status("validated", "reported", true), "delivered");
        assert_eq!(super::spid_from_cn("PAE000123"), "000123");
        // A late receipt or report never moves a document back.
        assert!(super::rank("reported") < super::rank("accepted"));
        assert!(super::rank("sent") < super::rank("delivered"));
        assert_eq!(super::spid_from_cn("ACME-AP"), "ACME-AP");
    }

    #[test]
    fn a_failed_fta_report_shows_and_delivered_is_final() {
        assert_eq!(super::bridge_status("delivered", "failed", false), "failed");
        assert_eq!(super::bridge_status("sent", "failed", false), "failed");
        // A late refusal cannot turn a delivered document into a failed one.
        assert!(super::rank("delivered") >= super::rank("failed"));
    }

    #[test]
    fn positive_mls_follows_pnp_rule_mls3_and_uae_pasr() {
        let pint_ae = super::Id::new(
            "peppol-doctype-wildcard",
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
        );
        let pint_sb = super::Id::new(
            "peppol-doctype-wildcard",
            "urn:oasis:names:specification:ubl:schema:xsd:CreditNote-2::CreditNote##urn:peppol:pint:selfbilling-1@ae-1::2.1",
        );
        let bis3 = super::Id::new(
            "busdox-docid-qns",
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:billing:3.0::2.1",
        );
        // UAE PASR §6: positive MLS is always sent for PINT AE documents.
        assert!(super::should_send_positive_mls(&pint_ae, None));
        assert!(super::should_send_positive_mls(&pint_ae, Some("FAILURE_ONLY")));
        assert!(super::should_send_positive_mls(&pint_ae, Some("ALWAYS_SEND")));
        assert!(super::should_send_positive_mls(&pint_sb, None));
        // PNP Rule MLS-3: default for non-PINT-AE is FAILURE_ONLY; positive MLS only with ALWAYS_SEND.
        assert!(!super::should_send_positive_mls(&bis3, None));
        assert!(!super::should_send_positive_mls(&bis3, Some("FAILURE_ONLY")));
        assert!(!super::should_send_positive_mls(&bis3, Some("INVALID")));
        assert!(super::should_send_positive_mls(&bis3, Some("ALWAYS_SEND")));
        assert!(super::should_send_positive_mls(&bis3, Some("always_send")));
    }

    #[test]
    fn mls_to_requires_valid_spis_correlated_with_sender_spid() {
        let ok = |v: &str| Some(super::Id::participant(v));
        // Valid Main ID, Use Case ID, and Service Provider Suffix belonging to PAE000123.
        assert_eq!(super::validated_mls_to(ok("0242:000123").as_ref(), "PAE000123").as_deref(), Some("0242:000123"));
        assert_eq!(
            super::validated_mls_to(ok("0242:000123-MLS").as_ref(), "PAE000123").as_deref(),
            Some("0242:000123-MLS")
        );
        assert_eq!(
            super::validated_mls_to(ok("0242:000123-MLS.svc_01~a-b").as_ref(), "PAE000123").as_deref(),
            Some("0242:000123-MLS.svc_01~a-b")
        );
        // Rogue C2 attempting to redirect MLS to another SP's SPID is rejected.
        assert_eq!(super::validated_mls_to(ok("0242:000773").as_ref(), "PAE000123"), None);
        assert_eq!(super::validated_mls_to(ok("0242:000773-MLS").as_ref(), "PAE000123"), None);
        // Non-MLS SPIS Use Case ID is rejected per PNP Rule MLS-2.
        assert_eq!(super::validated_mls_to(ok("0242:000123-TEST").as_ref(), "PAE000123"), None);
        assert_eq!(
            super::validated_mls_to(ok("0242:000123-mls.sub_01").as_ref(), "PAE000123").as_deref(),
            Some("0242:000123-mls.sub_01")
        );
        // Wrong scheme, malformed SPIS syntax, suffix without use case, or overlong values are rejected.
        assert_eq!(super::validated_mls_to(Some(&super::Id::new("other", "0242:000123")), "PAE000123"), None);
        assert_eq!(super::validated_mls_to(ok("0235:000123").as_ref(), "PAE000123"), None);
        assert_eq!(super::validated_mls_to(ok("0242:00012").as_ref(), "PAE000123"), None);
        assert_eq!(super::validated_mls_to(ok("0242:000123.suffix").as_ref(), "PAE000123"), None);
        assert_eq!(super::validated_mls_to(ok("0242:000123-AB").as_ref(), "PAE000123"), None);
        assert_eq!(super::validated_mls_to(ok("0242:000123-ABCDEFGHIJKLM").as_ref(), "PAE000123"), None);
        assert_eq!(super::validated_mls_to(ok("0242:000123-MLS.ab").as_ref(), "PAE000123"), None);
        assert_eq!(
            super::validated_mls_to(ok(&format!("0242:000123-MLS.{}", "a".repeat(25))).as_ref(), "PAE000123"),
            None
        );
        // Non-Peppol CN (no 6-digit SPID) rejects MLS_TO override.
        assert_eq!(super::validated_mls_to(ok("0242:000123").as_ref(), "ACME-AP"), None);
    }
}
