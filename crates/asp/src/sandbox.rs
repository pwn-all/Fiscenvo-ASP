//! The sandbox (docs/SANDBOX.md). A sandbox account is a client company created as such (it never becomes a
//! production one); its keys start `fasp_test_`. Its documents take the real path through the API, validation,
//! the sealed archive, events and webhooks, and the job queue; there its jobs run here instead of on the Peppol
//! network: a simulated receiving access point (delivery, then its MLS) and a simulated corner 5 (the Tax Data
//! Document is built and kept, then a verdict). A few receiver ids force failures (`UNREACHABLE`,
//! `RECEIVER_REJECTS`, `FTA_REJECTS`, `ANSWERS_LATE`, `REFUSED_AT_FIRST`). Its participants need no verification and
//! are never published.
//!
//! Defence in depth: a sandbox account's API requests and jobs run inside `net::sandboxed`, where the Peppol
//! client, the transport, the clients of the SML and the Peppol Directory and the corner-5 sender all refuse to act; the
//! transport and the corner-5 sender also refuse any sandbox document ([`guard`]), the jobs of those clients and the SML
//! commands a sandbox participant ([`sml_guard`]). Sandbox data is kept SANDBOX_RETENTION_DAYS and
//! removed by the leader ([`cleanup`]).

use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use peppol::sbdh::{Header, Id};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, SANDBOX_KEY_PREFIX};
use crate::blob::{unless_large, whole};
use crate::error::{ApiError, ApiResult};
use crate::failure::{self, Failure, Reason};
use crate::jobs::{Job, Outcome};
use crate::pipeline::{self, ReceiveError, Received};
use crate::transport::SendError;
use crate::{net, ubl};

pub const REFUSED: &str = "a sandbox account never reaches the Peppol network, the SML or the FTA";

/// Test triggers: the counterparty's endpoint id (the receiver of a submitted document, the sender of a
/// simulated inbound one). Valid UAE participant ids, so the document passes validation.
pub const UNREACHABLE: &str = "0235:1999999901";
pub const RECEIVER_REJECTS: &str = "0235:1999999902";
pub const FTA_REJECTS: &str = "0235:1999999903";
/// Its access point takes a document at the second attempt only, and the client is told of the delay before.
pub const ANSWERS_LATE: &str = "0235:1999999904";

/// Its access point does not take the message: the document fails, and arrives once its client has it sent again.
pub const REFUSED_AT_FIRST: &str = "0235:1999999905";

/// The access point a simulated inbound document comes from, as events name it.
pub const SANDBOX_PEER: &str = "SANDBOX";

/// `POST /v1/sandbox/inbound`, with the client API's body limits.
pub fn router(st: AppState) -> Router {
    Router::new()
        .route("/v1/sandbox/inbound", post(simulate_inbound).layer(DefaultBodyLimit::disable()))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(st.cfg.max_document_bytes))
        .with_state(st)
}

/// Every request with a sandbox key runs inside `net::sandboxed` (the key's kind is checked against its account
/// when it is authenticated, so a production account's request never runs here and the reverse).
pub async fn scope(req: Request, next: Next) -> Response {
    let sandbox = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start_matches("Bearer ").trim().starts_with(SANDBOX_KEY_PREFIX));
    if sandbox { net::sandboxed(next.run(req)).await } else { next.run(req).await }
}

/// Refuses work for a sandbox account or on a sandbox document: called by the transport (every AS4 message)
/// and the corner-5 sender, whatever routed the work there.
pub async fn guard(st: &AppState, document: Uuid) -> Result<(), SendError> {
    if net::in_sandbox() {
        return Err(SendError::Permanent(REFUSED.into()));
    }
    let row: Option<(bool,)> = sqlx::query_as("SELECT sandbox FROM documents WHERE id = $1")
        .bind(document)
        .fetch_optional(&st.db)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "sandbox guard");
            SendError::Transient("database unavailable".into())
        })?;
    if row.is_some_and(|(sandbox,)| sandbox) {
        tracing::error!(%document, "a sandbox document reached the Peppol transport; refused");
        return Err(SendError::Permanent(REFUSED.into()));
    }
    Ok(())
}

/// Refuses an SML operation for a participant of a sandbox account, and the Peppol Directory: their jobs and the migration
/// commands call it for the participant they act for, whatever routed the work there. Decided on that participant's own account,
/// never on who else claims the same TIN (a sandbox account may use any TIN; a company's real participant goes
/// ahead). One to be `registered` here also needs a specification we still exchange: senders would find it and
/// every document be refused. `db`: the caller's transaction, if it holds one (its pool may have no other connection).
pub async fn sml_guard(
    st: &AppState,
    db: impl sqlx::PgExecutor<'_>,
    participant: Uuid,
    registered: bool,
) -> Result<(), (bool, String)> {
    let row: Option<(bool, Vec<String>)> = sqlx::query_as(
        "SELECT c.sandbox, p.specifications FROM participants p JOIN clients c ON c.id = p.client_id WHERE p.id = $1",
    )
    .bind(participant)
    .fetch_optional(db)
    .await
    .map_err(|e| {
        tracing::warn!(error = %e, "sandbox guard");
        (true, "database unavailable".to_string())
    })?;
    match row {
        Some((false, names))
            if registered && !st.cfg.specifications.iter().any(|s| names.iter().any(|n| n == s.name)) =>
        {
            Err((true, format!("PEPPOL_SPECIFICATIONS has none of the participant's: {}", names.join(", "))))
        }
        Some((false, _)) => Ok(()),
        Some((true, _)) => {
            tracing::error!(%participant, "a sandbox participant reached the SML or Directory client; refused");
            Err((false, REFUSED.into()))
        }
        None => Err((false, "participant no longer exists".into())),
    }
}

/// A sandbox account may store SANDBOX_DAILY_DOCUMENTS documents in any 24 hours (submitted and simulated
/// inbound, refused ones too). Checked here before any work, and again where a document is stored ([`quota_in`]),
/// so concurrent requests never store more. The first refusal of a day is told to its partner (`quota.reached`).
pub async fn quota_available(st: &AppState, client: Uuid) -> Result<bool, sqlx::Error> {
    let (n,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM documents WHERE client_id = $1 AND created_at > now() - interval '1 day'")
            .bind(client)
            .fetch_one(&st.db)
            .await?;
    Ok(n < i64::from(st.cfg.cluster.sandbox_daily_documents))
}

/// In the transaction that stores a sandbox account's document: locks the account, so its documents are stored
/// one at a time, and counts again. False when the quota is used up (the caller rolls back and [`refuse`]s).
pub async fn quota_in(conn: &mut sqlx::PgConnection, st: &AppState, client: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query("SELECT 1 FROM clients WHERE id = $1 FOR NO KEY UPDATE").bind(client).execute(&mut *conn).await?;
    let (n,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM documents WHERE client_id = $1 AND created_at > now() - interval '1 day'")
            .bind(client)
            .fetch_one(&mut *conn)
            .await?;
    Ok(n < i64::from(st.cfg.cluster.sandbox_daily_documents))
}

/// The quota refusal, told to the partner the first time in a day: under the account's lock, so refusals at the
/// same moment tell it once.
pub async fn refuse(st: &AppState, client: Uuid) -> ApiError {
    let quota = st.cfg.cluster.sandbox_daily_documents;
    let told = async {
        let mut tx = st.db.begin().await?;
        sqlx::query("SELECT 1 FROM clients WHERE id = $1 FOR NO KEY UPDATE").bind(client).execute(&mut *tx).await?;
        let first = sqlx::query(
            "INSERT INTO audit_log (actor, partner_id, client_id, action, detail)
             SELECT 'system', c.partner_id, c.id, 'quota.reached', $2 FROM clients c
              WHERE c.id = $1 AND NOT EXISTS (SELECT 1 FROM audit_log a WHERE a.client_id = $1 AND a.action = 'quota.reached'
                                                AND a.at > now() - interval '1 day')",
        )
        .bind(client)
        .bind(json!({ "quota": quota }))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if first {
            let data = json!({ "quota": quota, "window_hours": 24 });
            crate::webhooks::emit_partner_in(&mut tx, st, client, "quota.reached", data).await?;
            crate::audit::commit(tx, st).await?;
            st.wake.notify_one();
        }
        Ok::<_, sqlx::Error>(())
    };
    match told.await {
        Ok(()) => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "quota_exceeded",
            format!("this sandbox account stored {quota} documents in the last 24 hours (its quota); retry later"),
        ),
        Err(e) => e.into(),
    }
}

/// Sandbox invoice numbers are unique per account (production ones per issuer: a sandbox account may claim any
/// TIN, so it must never block the real company's numbers). Checked in the transaction that stores the document,
/// after [`quota_in`] locked the account: two submissions of one number at once store one.
pub async fn check_number_in(conn: &mut sqlx::PgConnection, client: Uuid, sender: &str, u: &ubl::Ubl) -> ApiResult<()> {
    let kind = match u.kind {
        ubl::Kind::Invoice => "invoice",
        ubl::Kind::CreditNote => "credit_note",
    };
    let existing: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM documents WHERE client_id = $1 AND sandbox AND direction = 'outbound' AND lower(sender) = lower($2)
            AND kind = $3 AND number = $4 AND state <> 'rejected' LIMIT 1",
    )
    .bind(client)
    .bind(sender)
    .bind(kind)
    .bind(&u.number)
    .fetch_optional(conn)
    .await?;
    match existing {
        None => Ok(()),
        Some((id,)) => Err(ApiError::conflict(format!(
            "{kind} number {} of {sender} was already submitted as {id}{}; a corrected document needs a credit note or a new number",
            u.number,
            pipeline::another_uuid(u)
        ))),
    }
}

/// Why nobody can send to `participant` on the simulated network, where everybody can receive except the trigger.
pub fn unreachable(participant: &str) -> Option<String> {
    let trigger = participant.eq_ignore_ascii_case(UNREACHABLE);
    trigger.then(|| format!("{participant} is not registered in the Peppol SML (sandbox test trigger)"))
}

/// The lookup's answer on the simulated network.
pub fn lookup(participant: &str) -> Value {
    if let Some(reason) = unreachable(participant) {
        return json!({ "participant": participant, "reachable": false, "sandbox": true, "reason": reason });
    }
    json!({ "participant": participant, "reachable": true, "sandbox": true, "endpoint": "sandbox:simulated-access-point",
            "access_point": SANDBOX_PEER })
}

/// `POST /v1/sandbox/inbound` (documents:write, sandbox keys only): a UBL document for one of the account's
/// participants, received as if from another access point. It then flows like a real inbound document:
/// validation, `document.received` webhook, the Tax Data Document to the simulated corner 5, the MLS back to the
/// (simulated) sender.
async fn simulate_inbound(
    State(st): State<AppState>,
    c: Caller,
    headers: HeaderMap,
    crate::error::RawBody(body): crate::error::RawBody,
) -> ApiResult<Response> {
    c.require("documents:write")?;
    if !c.sandbox {
        return Err(ApiError::forbidden("only a sandbox account (a fasp_test_ key) can simulate inbound documents"));
    }
    let xml = crate::api::xml_body(&headers, &body)?;
    // With an Idempotency-Key the simulated sender's ids are the key's: a retry (after a timeout, or a 503 whose
    // COMMIT had gone through) is the same message again and stores nothing twice, as an access point's resend.
    let key = crate::api::idempotency_key(&headers)?;
    let keyed = |what: &str| key.map(|k| Uuid::new_v5(&c.client_id, format!("{what}:{k}").as_bytes()));
    let message_id = format!("{}@sandbox", keyed("message").unwrap_or_else(Uuid::new_v4));
    let digest = Sha256::digest(xml.as_bytes());
    let m = pipeline::As4Message {
        message_id: &message_id,
        peer: SANDBOX_PEER,
        refs_sha256: &digest,
        sent: None,
        bytes: xml.len(),
    };
    // A retry of a message already stored is answered whatever the quota (receive_for finds it). Re-check
    // seen_before if the quota looks full, in case a concurrent identical request just used the last slot.
    if pipeline::seen_before(&st, &m).await?.is_none()
        && !quota_available(&st, c.client_id).await?
        && pipeline::seen_before(&st, &m).await?.is_none()
    {
        return Err(refuse(&st, c.client_id).await);
    }
    let unreadable = |m: String| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_document", m);
    let owned = xml.to_string();
    let read = st.compute(move || ubl::parse(&owned).map(|(u, _)| u)).await.map_err(ApiError::internal)?;
    let mut u = read.map_err(|v| {
        unreadable(format!(
            "the document cannot be read: {}",
            v.iter().map(|x| format!("[{}] {}", x.rule, x.message)).collect::<Vec<_>>().join("; ")
        ))
    })?;
    // What is of no specification we exchange goes on as plain billing, to be refused by the validation.
    let exchanged = u.spec().filter(|s| st.cfg.specifications.contains(s));
    u.self_billed &= exchanged.is_some();
    let mut document_type = u.document_type();
    if exchanged.is_none() {
        document_type.scheme = peppol::smp::WILDCARD.into();
    }
    let (s, r) = u.sender_receiver();
    let (Some(sender), Some(receiver)) = (s.endpoint.clone(), r.endpoint.clone()) else {
        return Err(unreadable("the document names no sender or receiver endpoint (ibt-034, ibt-049)".into()));
    };
    let ours: Option<(String, Vec<String>)> = sqlx::query_as(
        "SELECT country, specifications FROM participants WHERE client_id = $1 AND lower(value) = lower($2) AND status = 'sandbox'",
    )
    .bind(c.client_id)
    .bind(&receiver)
    .fetch_optional(&st.db)
    .await?;
    let Some((country, specifications)) = ours else {
        return Err(ApiError::forbidden(format!(
            "{receiver} is not a participant of this sandbox account (POST /v1/participants first)"
        )));
    };
    // A repeat gets the document it stored, whatever the participant exchanges now.
    let seen = pipeline::seen_before(&st, &m).await?;
    if let (None, Some(s)) = (&seen, exchanged.filter(|s| !specifications.iter().any(|n| n == s.name))) {
        return Err(ApiError::forbidden(format!("{receiver} does not receive {} documents", s.name)));
    }
    let h = Header {
        sender: Id::participant(&sender),
        receiver: Id::participant(&receiver),
        document_type,
        process: u.process(),
        instance_id: keyed("instance").unwrap_or_else(Uuid::new_v4).to_string(),
        standard: u.root_ns().into(),
        type_version: "2.1".into(),
        doc_type: u.root_name().into(),
        created: crate::rfc3339(time::OffsetDateTime::now_utc()),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: Some(st.cfg.mls_type.clone()),
    };
    let received = match seen {
        Some(answer) => Ok(answer),
        None => pipeline::receive_for(&st, &h, xml, &m, c.client_id, &country, true).await,
    };
    let status = match received {
        Ok(Received::Stored | Received::StoredRejected(_)) => StatusCode::ACCEPTED,
        Ok(Received::Duplicate) => StatusCode::OK,
        Ok(Received::Conflict(_)) => {
            return Err(ApiError::conflict("this Idempotency-Key was already used for a different document"));
        }
        Ok(Received::OverQuota) => return Err(refuse(&st, c.client_id).await),
        Ok(other) => return Err(ApiError::internal(format!("simulated inbound: {other:?}"))),
        Err(ReceiveError::Unavailable(what)) => {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                format!("the {what} is unavailable; nothing was stored, retry later"),
            ));
        }
    };
    let (id,): (Uuid,) = sqlx::query_as(
        "SELECT id FROM documents WHERE direction = 'inbound' AND peer_ap = $1 AND sbdh_instance_id = $2 AND client_id = $3",
    )
    .bind(SANDBOX_PEER)
    .bind(&h.instance_id)
    .bind(c.client_id)
    .fetch_one(&st.db)
    .await?;
    Ok((status, Json(pipeline::view(&st, c.client_id, id, false).await?)).into_response())
}

// ---- the simulated network: a sandbox account's jobs ---------------------------------------------------------

/// A sandbox account's job (`jobs::run` sends them here): the same kinds and outcomes as on the real network.
pub async fn run(st: &AppState, job: &Job) -> Outcome {
    match job.kind.as_str() {
        "send" => send(st, job).await,
        "delay" => crate::delay::run(st, job).await,
        "sim_mls" => receiver_answers(st, job).await,
        "report" => report(st, job).await,
        "sim_fta" => fta_answers(st, job).await,
        "mls" => mls(st, job).await,
        "webhook" => crate::webhooks::run(st, job.ref_id).await,
        "smp_register" | "smp_delete" | "directory" => {
            Outcome::Fail("sandbox participants are never published to the SMP or the SML".into())
        }
        other => Outcome::Fail(format!("unknown job kind {other}")),
    }
}

struct Doc {
    outbound: bool,
    report_only: bool,
    state: String,
    fta_state: String,
    sender: String,
    receiver: String,
    acknowledged: bool,
    has_tdd: bool,
    /// Its client was told that it has not arrived yet.
    delayed: bool,
    /// Its access point has refused it, and its client had it sent again.
    sent_again: bool,
}

impl Doc {
    /// The other party: the receiver of what we send, the sender of what we receive.
    fn counterparty(&self) -> &str {
        if self.outbound { &self.receiver } else { &self.sender }
    }
}

/// A sandbox document (never a production one, whatever the job says).
async fn doc(st: &AppState, id: Uuid) -> Result<Doc, Outcome> {
    #[allow(clippy::type_complexity)]
    let row: Option<(String, bool, String, String, String, String, bool, bool, bool, bool)> = sqlx::query_as(
        "SELECT direction, report_only, state, fta_state, sender, receiver, acknowledged_at IS NOT NULL, tdd IS NOT NULL,
                delayed_at IS NOT NULL, send_no > 0
           FROM documents WHERE id = $1 AND sandbox",
    )
    .bind(id)
    .fetch_optional(&st.db)
    .await
    .map_err(db)?;
    let (direction, report_only, state, fta_state, sender, receiver, acknowledged, has_tdd, delayed, sent_again) =
        row.ok_or_else(|| Outcome::Fail("no such sandbox document".into()))?;
    Ok(Doc {
        outbound: direction == pipeline::OUTBOUND,
        report_only,
        state,
        fta_state,
        sender,
        receiver,
        acknowledged,
        has_tdd,
        delayed,
        sent_again,
    })
}

fn db(e: sqlx::Error) -> Outcome {
    tracing::error!(error = %e, "sandbox job database error");
    Outcome::Retry("database unavailable".into())
}

/// A state change (and the next simulated step, after SANDBOX_STEP_SECS), recorded by the job's lease holder in the
/// transaction that ends the job: a lost COMMIT answer or a lease taken over never records a step twice. `refused`: by
/// the other side, the document or its report.
async fn step(
    st: &AppState,
    job: &Job,
    state: Option<&str>,
    fta: Option<&str>,
    detail: &str,
    refused: Option<Failure>,
    next: Option<(&str, i32)>,
) -> Outcome {
    let r = async {
        let mut tx = st.db.begin().await?;
        crate::jobs::fence_done(&mut tx, job).await?;
        // (Before the event, whose webhook says why.)
        match (&refused, state) {
            (Some(why), Some(_)) => {
                failure::keep_in(&mut tx, st, job.ref_id, why).await?;
                sqlx::query("UPDATE documents SET mls_rejected = true WHERE id = $1 AND state = 'sent'")
                    .bind(job.ref_id)
                    .execute(&mut *tx)
                    .await?;
            }
            (Some(why), None) => failure::keep_of_report_in(&mut tx, st, job.ref_id, why).await?,
            (None, _) => {}
        }
        pipeline::transition_in(&mut tx, st, job.ref_id, state, fta, Some(detail)).await?;
        if refused.is_some() {
            sqlx::query("UPDATE documents SET fta_mls_rejected = true WHERE id = $1 AND fta_state = 'rejected'")
                .bind(job.ref_id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(kind) = next {
            pipeline::enqueue_in(&mut tx, kind, job.ref_id, st.cfg.cluster.sandbox_step.as_secs() as i64).await?;
        }
        tx.commit().await
    };
    match r.await {
        Ok(()) => {
            st.wake.notify_one();
            Outcome::Done
        }
        Err(sqlx::Error::RowNotFound) => Outcome::LeaseLost,
        Err(e) => db(e),
    }
}

/// What a status message says when the simulated other side refuses something.
fn simulated_reason() -> [Reason; 1] {
    let text = "[TEST-01] refused by the sandbox's test receiver, whatever the document says";
    [Reason { location: Some("/*/cbc:ID".into()), ..Reason::new(Some("BV"), text) }]
}

/// The simulated receiving access point takes the document (a signed receipt, in the real network).
async fn send(st: &AppState, job: &Job) -> Outcome {
    let d = match doc(st, job.ref_id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    if !d.outbound || d.state != "validated" {
        return Outcome::Done;
    }
    if let Some(why) = unreachable(&d.receiver) {
        return Outcome::FailFor(why, Failure::receiver_not_on_peppol());
    }
    if d.receiver.eq_ignore_ascii_case(REFUSED_AT_FIRST) && !d.sent_again {
        // It has gone out once, and the refusal is its answer (`transport::record_refusal`).
        let counted = "UPDATE documents SET send_unanswered = 0, send_refusal = gen_random_uuid() WHERE id = $1";
        if let Err(e) = sqlx::query(counted).bind(job.ref_id).execute(&st.db).await {
            return db(e);
        }
        let (code, detail) = ("EBMS:0004", "PEPPOL:NOT_SERVICED");
        let why = format!("the simulated access point refused the message: {code} {detail} (sandbox test trigger)");
        return Outcome::FailFor(why, Failure::refused_by_access_point(Reason::new(Some(code), detail)));
    }
    if d.receiver.eq_ignore_ascii_case(ANSWERS_LATE) && !d.delayed {
        let step = st.cfg.cluster.sandbox_step.as_secs() as i64;
        if let Err(e) = pipeline::enqueue(st, pipeline::JOB_DELAY, job.ref_id, step).await {
            return db(e);
        }
        let why = format!("the simulated access point does not answer (sandbox test trigger {ANSWERS_LATE})");
        return Outcome::Unanswered { who: format!("ap:{SANDBOX_PEER}"), why, after: Duration::ZERO };
    }
    let detail = "taken by the sandbox's simulated receiving access point (nothing left this service)";
    // As in the real network: a refusal always comes, a confirmation for PINT AE, or where we ask for it
    // (`pipeline::should_send_positive_mls`).
    let answered = ubl::is_uae(&d.sender)
        || st.cfg.mls_type.eq_ignore_ascii_case("ALWAYS_SEND")
        || d.receiver.eq_ignore_ascii_case(RECEIVER_REJECTS);
    step(st, job, Some("sent"), None, detail, None, answered.then_some(pipeline::JOB_SIM_MLS)).await
}

/// The receiver's MLS: AP, or RE for the trigger.
async fn receiver_answers(st: &AppState, job: &Job) -> Outcome {
    let d = match doc(st, job.ref_id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    if d.state != "sent" {
        return Outcome::Done;
    }
    if d.receiver.eq_ignore_ascii_case(RECEIVER_REJECTS) {
        let detail = format!(
            "MLS RE: the receiver refused the document (simulated receiver; sandbox test trigger {RECEIVER_REJECTS})"
        );
        let refused = Failure::refused_by_receiver(simulated_reason());
        return step(st, job, Some("failed"), None, &detail, Some(refused), None).await;
    }
    let detail = "MLS AP: the receiver accepted the document (simulated receiver)";
    step(st, job, Some("delivered"), None, detail, None, None).await
}

/// The Tax Data Document is built and kept as for a real report, then handed to the simulated corner 5.
async fn report(st: &AppState, job: &Job) -> Outcome {
    let id = job.ref_id;
    let d = match doc(st, id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    if d.fta_state != "pending" || (d.outbound && d.state == "rejected") {
        return Outcome::Done;
    }
    if !d.has_tdd
        && let Err(o) = build_tdd(st, job, &d).await
    {
        return o;
    }
    let detail = "Tax Data Document handed to the sandbox's simulated corner 5 (nothing was reported to the FTA)";
    step(st, job, None, Some("reported"), detail, None, Some(pipeline::JOB_SIM_FTA)).await
}

async fn build_tdd(st: &AppState, job: &Job, d: &Doc) -> Result<(), Outcome> {
    let id = job.ref_id;
    let (column, bytes): (Vec<u8>, Option<i32>) =
        sqlx::query_as(concat!("SELECT ", unless_large!("payload"), ", envelope_bytes FROM documents WHERE id = $1"))
            .bind(id)
            .fetch_one(&st.db)
            .await
            .map_err(db)?;
    let _room = crate::jobs::room(st, job, bytes).await?;
    let column = whole(&st.db, id, "payload", None, &column).await.map_err(db)?;
    let payload = st.blobs.get_string(&st.vault, &format!("doc:{id}:payload"), &column).await.map_err(|e| match e {
        crate::blob::BlobError::Unavailable(m) => Outcome::Retry(m),
        crate::blob::BlobError::Corrupt(m) => Outcome::Fail(m),
    })?;
    let failed = !d.outbound && d.state == "rejected";
    let reporter = if d.outbound { d.sender.clone() } else { d.receiver.clone() };
    let a = crate::corner5::of(&reporter)
        .ok_or_else(|| Outcome::Fail(format!("no tax authority gets reports from {reporter}")))?;
    let scope = a.scope(d.outbound, d.report_only, false, &d.receiver);
    let (outbound, spid) = (d.outbound, st.spid.clone());
    let now = time::OffsetDateTime::now_utc();
    let date = now.date().to_string();
    let time = format!("{:02}:{:02}:{:02}Z", now.hour(), now.minute(), now.second());
    let build = move || {
        let (u, source) = ubl::for_report(&payload)
            .map_err(|_| "the document is not XML; no Tax Data Document can carry it".to_string())?;
        let r = crate::tdd::Reporting {
            role: if outbound { crate::tdd::Role::Sender } else { crate::tdd::Role::Receiver },
            type_code: if failed { "F" } else { "S" },
            scope,
            reporter: &reporter,
            c5_id: "000000",
            representative_id: &spid,
            transport_header_id: None,
            date: &date,
            time: &time,
        };
        a.report(&r, id, (&date, &time), u.as_ref(), &source)
    };
    let xml = st.compute(build).await.map_err(Outcome::Retry)?.map_err(Outcome::Fail)?;
    let sealed = st
        .blobs
        .put(&st.vault, &format!("doc:{id}:tdd"), xml.as_bytes())
        .await
        .map_err(|e| Outcome::Retry(e.to_string()))?;
    let stored = sqlx::query("UPDATE documents SET tdd = $2, tdd_instance_id = $3 WHERE id = $1 AND tdd IS NULL")
        .bind(id)
        .bind(&sealed)
        .bind(Uuid::new_v4().to_string())
        .execute(&st.db)
        .await
        .map_err(db)?;
    if stored.rows_affected() == 0 {
        let _ = st.blobs.delete(&sealed).await;
    }
    Ok(())
}

/// Corner 5's verdict: AP (accepted), or RE (refused) for the trigger.
async fn fta_answers(st: &AppState, job: &Job) -> Outcome {
    let d = match doc(st, job.ref_id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    if d.fta_state != "reported" {
        return Outcome::Done;
    }
    if d.counterparty().eq_ignore_ascii_case(FTA_REJECTS) {
        let detail = format!("MLS RE from the simulated corner 5 (sandbox test trigger {FTA_REJECTS})");
        let reporter = if d.outbound { &d.sender } else { &d.receiver };
        let refused = Failure::report_refused(reporter).because(simulated_reason());
        return step(st, job, None, Some("rejected"), &detail, Some(refused), None).await;
    }
    step(st, job, None, Some("accepted"), "MLS AP from the simulated corner 5", None, None).await
}

/// The MLS to the sender of an inbound document: as on the real network (RE when it failed validation, AP once
/// acknowledged, else AB), only recorded.
async fn mls(st: &AppState, job: &Job) -> Outcome {
    let d = match doc(st, job.ref_id).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    if d.outbound {
        return Outcome::Done;
    }
    let code = match (d.state.as_str(), d.acknowledged) {
        ("rejected", _) => "RE",
        (_, true) => "AP",
        _ => "AB",
    };
    let detail = format!("MLS {code} to the sender's access point (simulated; nothing left this service)");
    step(st, job, None, None, &detail, None, None).await
}

// ---- retention ----------------------------------------------------------------------------------------------

/// Removes sandbox documents past their retention date (SANDBOX_RETENTION_DAYS; always, unlike tax records,
/// which only PURGE_EXPIRED removes), with their stored objects and events, the duplicate markers of
/// simulated inbound documents, and what was said of end users as long ago. The leader runs it hourly;
/// `fiscenvo-asp sandbox-cleanup` runs it now.
pub async fn cleanup(st: &AppState) -> Result<u64, sqlx::Error> {
    let mut n = 0;
    // On by (retain_until, id): a document whose objects cannot be deleted now waits for the next run without
    // holding up the ones after it.
    let mut after: Option<(time::OffsetDateTime, Uuid)> = None;
    loop {
        #[allow(clippy::type_complexity)]
        let batch: Vec<(Uuid, time::OffsetDateTime, Vec<u8>, Option<Vec<u8>>)> = sqlx::query_as(concat!(
            "SELECT id, retain_until, ",
            unless_large!("payload"),
            ", ",
            unless_large!("tdd"),
            " FROM documents
             WHERE sandbox AND retain_until < now() AND ($1::timestamptz IS NULL OR (retain_until, id) > ($1, $2))
             ORDER BY retain_until, id LIMIT 500"
        ))
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .fetch_all(&st.db)
        .await?;
        let Some(last) = batch.last() else { break };
        after = Some((last.1, last.0));
        let mut ids = Vec::with_capacity(batch.len());
        for (id, _, payload, tdd) in batch {
            let mut gone = true;
            for column in [Some(payload), tdd].into_iter().flatten() {
                if let Err(e) = st.blobs.delete(&column).await {
                    tracing::warn!(%id, error = %e, "sandbox cleanup: object not deleted; the document stays for the next run");
                    gone = false;
                }
            }
            if gone {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            continue;
        }
        let mut tx = st.db.begin().await?;
        sqlx::query("DELETE FROM document_events WHERE document_id = ANY($1)").bind(&ids).execute(&mut *tx).await?;
        // A retry of a removed simulated inbound document is stored again, not taken for one we still have.
        sqlx::query("DELETE FROM as4_received WHERE peer_ap = $2 AND document_id = ANY($1)")
            .bind(&ids)
            .bind(SANDBOX_PEER)
            .execute(&mut *tx)
            .await?;
        n += sqlx::query("DELETE FROM documents WHERE id = ANY($1) AND sandbox")
            .bind(&ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
    }
    sqlx::query("DELETE FROM as4_received WHERE peer_ap = $1 AND received_at < now() - make_interval(days => $2)")
        .bind(SANDBOX_PEER)
        .bind(st.cfg.cluster.sandbox_retention_days as i32)
        .execute(&st.db)
        .await?;
    crate::end_user::purge_sandbox(st).await?;
    Ok(n)
}
