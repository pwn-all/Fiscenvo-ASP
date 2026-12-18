//! The life of a document: received → validated or rejected → sent → delivered (or failed), with the FTA
//! report beside it: pending → reported → accepted or rejected. Every change is an event (kept sealed) and a
//! webhook.

use peppol::sbdh::{self, Header, Id};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::ubl::{self, Ubl, Violation};

pub const OUTBOUND: &str = "outbound";
pub const INBOUND: &str = "inbound";

/// Job kinds and their attempt budgets (backoff doubles from 30 s up to 6 h between attempts).
pub const JOB_SEND: (&str, i32) = ("send", 14);
pub const JOB_REPORT: (&str, i32) = ("report", 40);
pub const JOB_MLS: (&str, i32) = ("mls", 14);
pub const JOB_WEBHOOK: (&str, i32) = ("webhook", 15);
pub const JOB_SMP_REGISTER: (&str, i32) = ("smp_register", 12);
pub const JOB_SMP_DELETE: (&str, i32) = ("smp_delete", 12);
/// Sandbox accounts only (`sandbox`): the simulated receiver's MLS and the simulated corner 5's verdict.
pub const JOB_SIM_MLS: (&str, i32) = ("sim_mls", 14);
pub const JOB_SIM_FTA: (&str, i32) = ("sim_fta", 14);

pub type Conn = sqlx::PgConnection;

pub async fn enqueue(st: &AppState, job: (&str, i32), ref_id: Uuid, delay_secs: i64) -> Result<(), sqlx::Error> {
    enqueue_in(&mut *st.db.acquire().await?, job, ref_id, delay_secs).await?;
    st.wake.notify_one();
    Ok(())
}

/// Lower runs first: delivery-status messages have a 20-minute SLA, sending comes before reporting, then
/// notifications and registrations, then the monthly statistics.
pub fn priority(kind: &str) -> i16 {
    match kind {
        "mls" | "sim_mls" => 0,
        "send" => 1,
        "report" | "sim_fta" => 2,
        "webhook" | "smp_register" | "smp_delete" => 3,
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
    let row: Option<(Uuid, String, String, bool)> =
        sqlx::query_as("SELECT client_id, state, fta_state, report_only FROM documents WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((client_id, cur_state, cur_fta, report_only)) = row else {
        return Ok(());
    };
    // Corner 5's authenticated MLS RE overrides an exhausted transport failure (`failed`) in either
    // confirmation mode, and with FTA_C5_CONFIRMATION=receipt it also overrides the receipt-based
    // `accepted` state (with MLS confirmation, an acceptance is corner 5's own MLS and final).
    let receipt_accepts = st.cfg.cluster.c5_confirmation == crate::config::C5Confirmation::Receipt;
    let keep = |new: Option<&str>, cur: &str, is_fta: bool| {
        new.filter(|n| {
            let overridden = is_fta && *n == "rejected" && (cur == "failed" || (receipt_accepts && cur == "accepted"));
            rank(n) >= rank(cur) && !(rank(cur) == 4 && *n != cur && !overridden)
        })
        .map(str::to_string)
    };
    let new_state = keep(state, &cur_state, false).unwrap_or_else(|| cur_state.clone());
    let new_fta = keep(fta_state, &cur_fta, true).unwrap_or_else(|| cur_fta.clone());
    if (state.is_some() || fta_state.is_some()) && new_state == cur_state && new_fta == cur_fta {
        tracing::debug!(%id, ?state, ?fta_state, "no state change");
        return Ok(());
    }
    sqlx::query("UPDATE documents SET state = $2, fta_state = $3, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(&new_state)
        .bind(&new_fta)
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

/// The operator's retry of a document whose sending or FTA reporting ran out of attempts (`fiscenvo-asp
/// document-retry`), in one transaction: `failed` before any receipt goes back to `validated` with a new send job,
/// an FTA report that `failed` back to `pending` with a new report job, each with its event and webhook; an
/// accepted transmission whose receipt evidence is still pending reconciliation has its open job woken (or
/// queued if none is open) immediately. The only way out of a final `failed`. The receiver's earlier refusals of
/// the same message stay recorded (`peer_refusals`, by message: a duplicate notice then still means "refused",
/// not "delivered"). Returns the job kinds queued or woken (none: nothing to retry).
pub async fn retry(st: &AppState, id: Uuid) -> Result<Vec<&'static str>, sqlx::Error> {
    let mut tx = st.db.begin().await?;
    #[allow(clippy::type_complexity)]
    let row: Option<(Uuid, bool, String, String, bool, bool, bool, bool, bool, bool)> = sqlx::query_as(
        "SELECT client_id, report_only, state, fta_state, mls_rejected, fta_mls_rejected,
                direction = 'outbound' AND state = 'failed' AND NOT mls_rejected AND receipt IS NULL
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'send' AND ref_id = d.id AND done_at IS NULL),
                fta_state = 'failed' AND NOT fta_mls_rejected AND tdd_receipt IS NULL
                  AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'report' AND ref_id = d.id AND done_at IS NULL),
                direction = 'outbound' AND receipt IS NULL AND state NOT IN ('received', 'rejected')
                  AND EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission = 'document'),
                tdd_receipt IS NULL AND fta_state <> 'not_required'
                  AND NOT (direction = 'outbound' AND state = 'rejected')
                  AND EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission = 'tdd')
         FROM documents d WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((
        client_id,
        report_only,
        mut state,
        mut fta,
        mls_rejected,
        fta_mls_rejected,
        send_failed,
        report_failed,
        send_reconcile,
        report_reconcile,
    )) = row
    else {
        return Ok(vec![]);
    };
    let mut queued = vec![];
    for (job, failed, reconcile, label, reset_sql) in [
        (
            JOB_SEND,
            send_failed,
            send_reconcile,
            "validated",
            "UPDATE documents SET state = 'validated', updated_at = now() WHERE id = $1 RETURNING state, fta_state",
        ),
        (
            JOB_REPORT,
            report_failed,
            report_reconcile,
            "fta_pending",
            "UPDATE documents SET fta_state = 'pending', updated_at = now() WHERE id = $1 RETURNING state, fta_state",
        ),
    ] {
        if !failed && !reconcile {
            continue;
        }
        let need_reset = failed
            || (job.0 == "send" && state == "failed" && !mls_rejected)
            || (job.0 == "report" && fta == "failed" && !fta_mls_rejected);
        if need_reset {
            (state, fta) = sqlx::query_as(reset_sql).bind(id).fetch_one(&mut *tx).await?;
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
            "evidence reconciliation woken by the operator"
        } else {
            "retried by the operator after the attempts ran out"
        };
        let event_label = if need_reset { label } else { "note" };
        event_in(&mut tx, st, id, event_label, &now, Some(detail)).await?;
        queued.push(job.0);
    }
    tx.commit().await?;
    st.wake.notify_one();
    Ok(queued)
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
    crate::webhooks::emit_in(
        conn,
        st,
        now.client_id,
        "document.updated",
        json!({ "id": id, "event": label, "state": now.state, "fta_state": now.fta_state, "status": status, "detail": detail }),
    )
    .await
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

/// Runs this service's checks (off the async runtime: large documents are CPU work) for each accepted PINT AE
/// version (PINT_AE_VERSIONS, current first) and, when configured, the official artefacts of that version
/// through the validation service. The document gets the first version it satisfies; it is refused only when
/// it satisfies none, with the violations of the first version tried (the current one, when accepted).
pub async fn validate(st: &AppState, xml: &str) -> Result<Result<Ubl, Vec<Violation>>, Unavailable> {
    let owned = xml.to_string();
    let accepted = st.cfg.pint_versions.clone();
    let started = std::time::Instant::now();
    let read = tokio::task::spawn_blocking(move || {
        let (u, doc) = ubl::parse(&owned)?;
        let per_version: Vec<(&'static str, Vec<Violation>)> =
            crate::pint::order(&accepted).map(|v| (v, crate::pint::check(v, &u, &doc))).collect();
        Ok((u, per_version))
    })
    .await
    .map_err(|e| Unavailable(format!("validation task: {e}")))?;
    st.metrics.validate_latency.observe(started.elapsed().as_secs_f64());
    let (mut u, per_version) = match read {
        Ok(r) => r,
        Err(v) => return Ok(Err(v)),
    };
    let mut first = None;
    for (version, mut violations) in per_version {
        if violations.is_empty()
            && let Some(url) = &st.cfg.validator_url
        {
            violations = crate::validator::official_for(st, url, xml, version).await.map_err(Unavailable)?;
        }
        if violations.is_empty() {
            u.pint_version = version;
            return Ok(Ok(u));
        }
        first.get_or_insert(violations);
    }
    Ok(Err(first.unwrap_or_default()))
}

/// A document as the API shows it.
pub async fn view(st: &AppState, client: Uuid, id: Uuid, with_events: bool) -> ApiResult<Value> {
    view_on(st, &st.db, client, id, with_events).await
}

/// The columns of `documents` a view is made of ([`ViewRow`]), for `concat!` into a query.
#[macro_export]
macro_rules! view_columns {
    () => {
        "id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, errors, acknowledged_at, created_at, updated_at, report_only, pint_version"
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
    errors: Option<Vec<u8>>,
    acknowledged_at: Option<time::OffsetDateTime>,
    created_at: time::OffsetDateTime,
    updated_at: time::OffsetDateTime,
    report_only: bool,
    pint_version: Option<String>,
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
    let mut v = view_json(st, row)?;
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
        errors,
        acknowledged_at: acked,
        created_at: created,
        updated_at: updated,
        report_only,
        pint_version,
    } = r;
    let errors: Value = match errors {
        Some(e) => serde_json::from_slice(&st.vault.open(&format!("doc:{id}:errors"), &e).map_err(ApiError::internal)?)
            .unwrap_or(Value::Null),
        None => json!([]),
    };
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
        "document_type": doctype, "pint_version": pint_version, "errors": errors, "acknowledged_at": acked.map(crate::rfc3339),
        "created_at": crate::rfc3339(created), "updated_at": crate::rfc3339(updated),
    }))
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

/// The checks of a submission (POST /v1/documents and POST /v1/validate): the profile, then our endpoint policy.
pub async fn check(st: &AppState, xml: &str) -> ApiResult<Result<Ubl, Vec<Violation>>> {
    let checked = validate(st, xml).await.map_err(|Unavailable(e)| {
        tracing::warn!(error = %e, "validation service unavailable");
        ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "validation_unavailable",
            "the validation service is unavailable; nothing was stored, retry later",
        )
    })?;
    // A PINT-conformant endpoint need not be a participant we can send as or to.
    // Keep the local endpoint policy separate from the profile's scheme checks.
    Ok(checked.and_then(|u| ubl::submission_endpoints(&u).map(|()| u).map_err(|v| vec![v])))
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
) -> ApiResult<(bool, Value)> {
    submit_with(st, client, sandbox, xml, idempotency_key, |v| std::future::ready(json!(v))).await
}

/// [`submit`] with the stored errors of a refused document written by `describe` (a JSON submission names the
/// field of each, `json_doc::errors`).
pub async fn submit_with<F: Future<Output = Value> + Send>(
    st: &AppState,
    client: Uuid,
    sandbox: bool,
    xml: &str,
    idempotency_key: Option<&str>,
    describe: impl FnOnce(Vec<Violation>) -> F + Send,
) -> ApiResult<(bool, Value)> {
    let digest = sha256(xml.as_bytes());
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
    let checked = check(st, xml).await?;
    let errors = match &checked {
        Err(v) => describe(v.clone()).await,
        Ok(_) => Value::Null,
    };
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
    if checked.is_ok() {
        // A client may only send as a participant it registered, verified and in the SML (a sandbox account: one
        // of its sandbox participants).
        let owned: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM participants WHERE client_id = $1 AND lower(value) = lower($2) AND status = $3",
        )
        .bind(client)
        .bind(&sender)
        .bind(if sandbox { "sandbox" } else { "registered" })
        .fetch_optional(&st.db)
        .await?;
        if owned.is_none() {
            return Err(ApiError::forbidden(format!(
                "{sender} is not a registered participant of this account (POST /v1/participants, then the operator's verification)"
            )));
        }
    }
    let report_only = checked.is_ok() && st.cfg.report_only_endpoints.iter().any(|e| e.eq_ignore_ascii_case(&receiver));
    let id = Uuid::new_v4();
    let u = checked.as_ref().ok();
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
        if let Some(u) = u
            && let Err(e) = crate::sandbox::check_number_in(&mut tx, client, &sender, u).await
        {
            return Ok(Some(Err(e)));
        }
    }
    let inserted = sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, process, idempotency_key, request_sha256, payload, sbdh_instance_id, retain_until, report_only, pint_version, sandbox)
         VALUES ($1, $2, 'outbound', 'received', 'pending', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)",
    )
    .bind(id)
    .bind(client)
    .bind(kind.unwrap_or("unknown"))
    .bind(u.map(|u| u.number.clone()))
    .bind(u.map(|u| u.uuid.clone()))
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
    .bind(u.map(|u| u.pint_version))
    .bind(sandbox)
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
                "{} number {} of {sender} was already submitted{existing} (another UUID); a corrected document needs a credit note or a new number",
                kind.unwrap_or("document"),
                u.number
            )))));
        }
        return Ok(Some(Err(ApiError::conflict(format!(
            "this document conflicts with one already stored ({constraint})"
        )))));
    }
    inserted?;
    let now = Current { client_id: client, state: "received", fta_state: "pending", report_only };
    event_in(&mut tx, st, id, "received", &now, None).await?;
    match &checked {
        Err(violations) => {
            store_errors_in(&mut tx, st, id, &errors).await?;
            transition_in(&mut tx, st, id, Some("rejected"), Some("not_required"), Some(&summary(violations))).await?;
        }
        Ok(u) => {
            transition_in(&mut tx, st, id, Some("validated"), None, None).await?;
            let c = &st.cfg.cluster;
            if let Some(last) = crate::deadlines::transmitted_late(
                &u.issue_date,
                time::OffsetDateTime::now_utc().to_offset(time::macros::offset!(+4)).date(),
                c.transmission_deadline_days,
                &c.business_holidays,
            ) {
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
            if report_only {
                let note = "report-only receiver: reported to the FTA, not sent over Peppol";
                transition_in(&mut tx, st, id, None, None, Some(note)).await?;
            } else {
                enqueue_in(&mut tx, JOB_SEND, id, 0).await?;
            }
            if st.cfg.fta_reporting {
                enqueue_in(&mut tx, JOB_REPORT, id, 0).await?;
            } else {
                let note = "FTA reporting is turned off (FTA_REPORTING=off)";
                transition_in(&mut tx, st, id, None, Some("not_required"), Some(note)).await?;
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
    Ok((true, view(st, client, id, false).await?))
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

pub fn is_pint_ae(doctype: &Id) -> bool {
    doctype.value.contains("##urn:peppol:pint:billing-1@ae-1")
        || doctype.value.contains("##urn:peppol:pint:selfbilling-1@ae-1")
}

/// The envelope must say what the document says: SBDH sender and receiver are the invoice's issuer and
/// receiver endpoints, and the document type and process are the invoice's.
fn envelope_matches(h: &Header, u: &Ubl) -> Result<(), Vec<Violation>> {
    let (s, r) = u.sender_receiver();
    let same = |e: &Option<String>, id: &Id| e.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(&id.value));
    let mut v = Vec::new();
    let mut bad = |rule: &str, message: &str| {
        v.push(Violation { rule: rule.into(), severity: "fatal", message: message.into() });
    };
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
    /// The sending access point (certificate CN).
    pub peer: &'a str,
    /// [`envelope_digest`]: the same transmission sent again has the same value.
    pub refs_sha256: &'a [u8],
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
    let owner: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT client_id, country FROM participants WHERE lower(value) = lower($1) AND status = 'registered'",
    )
    .bind(&h.receiver.value)
    .fetch_optional(&st.db)
    .await?;
    let Some((client, c4_country)) =
        owner.filter(|_| h.receiver.scheme == sbdh::PARTICIPANT_SCHEME && is_pint_ae(&h.document_type))
    else {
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
    let checked = validate(st, payload).await.map_err(|Unavailable(e)| {
        tracing::warn!(error = %e, "validation service unavailable; the sender will retry");
        ReceiveError::Unavailable("validation".into())
    })?;
    let checked = checked.and_then(|u| envelope_matches(h, &u).map(|()| u));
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
    if !matches!(outcome, Ok(Received::Stored)) && !(outcome.is_err() && committing) {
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
    let inserted = sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, as4_message_id, retain_until, peer_ap, mls_to, pint_version, sandbox)
         VALUES ($1, $2, 'inbound', 'received', 'pending', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)
         ON CONFLICT (peer_ap, sbdh_instance_id) WHERE direction = 'inbound' DO NOTHING",
    )
    .bind(id)
    .bind(client)
    .bind(if h.doc_type == "CreditNote" { "credit_note" } else { "invoice" })
    .bind(u.map(|u| u.number.clone()))
    .bind(u.map(|u| u.uuid.clone()))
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
    .bind(h.mls_to.as_ref().filter(|m| m.value.starts_with("0242:")).map(|m| m.value.clone()))
    .bind(u.map(|u| u.pint_version))
    .bind(sandbox)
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
    if !sandbox {
        sqlx::query("INSERT INTO transmissions (direction, other_ap, doctype, process, c1_country, c4_country, end_user, end_user_country) VALUES ('rx', $1, $2, $3, $4, $5, $6, $5)")
            .bind(m.peer)
            .bind(h.document_type.uri())
            .bind(h.process.uri())
            .bind(&h.country_c1)
            .bind(c4_country)
            .bind(&h.receiver.value)
            .execute(&mut *tx)
            .await?;
    }
    let now = Current { client_id: client, state: "received", fta_state: "pending", report_only: false };
    event_in(&mut tx, st, id, "received", &now, Some(&format!("from access point {}", m.peer))).await?;
    match checked {
        Ok(_) => {
            transition_in(&mut tx, st, id, Some("validated"), None, None).await?;
            crate::webhooks::emit_in(
                &mut tx,
                st,
                client,
                "document.received",
                json!({ "id": id, "sender": h.sender.value, "receiver": h.receiver.value }),
            )
            .await?;
            // MLS: AP once the client has fetched/acknowledged it, else AB (forwarded) after a grace period
            // that keeps within the 20-minute MLS SLA.
            if h.mls_type.as_deref() != Some("FAILURE_ONLY") {
                enqueue_in(&mut tx, JOB_MLS, id, 600).await?;
            }
        }
        Err(v) => {
            store_errors_in(&mut tx, st, id, v).await?;
            transition_in(&mut tx, st, id, Some("rejected"), None, Some(&summary(v))).await?;
            enqueue_in(&mut tx, JOB_MLS, id, 0).await?;
        }
    }
    if st.cfg.fta_reporting {
        enqueue_in(&mut tx, JOB_REPORT, id, 0).await?;
    } else {
        transition_in(&mut tx, st, id, None, Some("not_required"), None).await?;
    }
    *committing = true;
    tx.commit().await?;
    st.wake.notify_one();
    if !sandbox {
        crate::metrics::inc(&st.metrics.received);
    }
    Ok(Received::Stored)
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
}
