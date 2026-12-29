//! The archive: every document, report, receipt and status is kept (sealed) at least `RETENTION_YEARS`
//! (default 7, with PINT AE the minimum: UAE PASR transaction log and archive retention; see docs/OPERATIONS.md). Clients
//! export their archive as NDJSON; expired documents (and their records) are purged only when
//! `PURGE_EXPIRED=true`; operational records go after their own retention regardless.

use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::blob::{unless_large, whole};
use crate::error::{ApiError, ApiResult, Params};

#[derive(Deserialize)]
pub struct Range {
    from: String,
    to: String,
}

/// A `YYYY-MM-DD` date of the years 1 to 9999 (a signed or longer year would reach PostgreSQL as a server error).
pub(crate) fn date(s: &str) -> ApiResult<time::OffsetDateTime> {
    time::Date::parse(s, time::macros::format_description!("[year]-[month]-[day]"))
        .ok()
        .filter(|d| s.len() == 10 && (1..=9999).contains(&d.year()))
        .map(|d| d.midnight().assume_utc())
        .ok_or_else(|| ApiError::bad_request("from and to are YYYY-MM-DD"))
}

/// Exports one client may have in progress, cluster-wide, and how long one may run (split longer ranges).
const EXPORTS_PER_CLIENT: u32 = 2;
const EXPORT_MAX: std::time::Duration = std::time::Duration::from_secs(3600);

/// GET /v1/archive/export?from=YYYY-MM-DD&to=YYYY-MM-DD (to exclusive, at most 366 days): one JSON object
/// per line with the document, its Tax Data Document, its AS4 receipt (base64) and its events. Streamed: one
/// document is in memory at a time, however large the archive, and no database connection is held while the
/// client reads (each document is fetched by a short keyset query). The export keeps its request slot, and its place
/// among those of the account, until the client has all of it; it is cut off when the client reads slower than
/// BODY_MIN_RATE (after HEADER_READ_TIMEOUT_SECS) or after an hour. Who asked for which days is in the audit log before
/// the first line goes out.
pub async fn export(State(st): State<AppState>, c: Caller, Params(r): Params<Range>) -> ApiResult<Response> {
    c.require("archive:read")?;
    let (from, to) = (date(&r.from)?, date(&r.to)?);
    if to <= from || to - from > time::Duration::days(366) {
        return Err(ApiError::bad_request("the range must be positive and at most 366 days"));
    }
    let key = format!("export:{}", c.client_id);
    let Some(slot) = crate::limits::acquire(&st, &key, EXPORTS_PER_CLIENT, EXPORT_MAX).await? else {
        crate::metrics::inc(&st.metrics.quota_refused);
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "this account already has the most archive exports in progress; retry when one ends",
        ));
    };
    let days = json!({ "from": r.from, "to": r.to });
    crate::audit::record(&st, &c.actor(), Some(c.client_id), "archive.export", "", days).await?;
    let (tx, rx) = tokio::sync::mpsc::channel::<Piece>(1);
    // Set only when every document was written: otherwise the stream ends with an error, so the client sees
    // the export is incomplete (it cannot always be told through a channel a slow client keeps full).
    let complete = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = complete.clone();
    tokio::spawn(async move {
        let _slot = slot;
        let pace = Pace::new(st.cfg.cluster.body_min_rate, st.cfg.cluster.header_read_timeout);
        let outcome = tokio::time::timeout(EXPORT_MAX, write_lines(&st, c.client_id, from, to, &tx, pace)).await;
        match outcome {
            Ok(Ok(())) => done.store(true, std::sync::atomic::Ordering::Release),
            Ok(Err(e)) => tracing::warn!(error = %e, "archive export cut off"),
            Err(_) => tracing::warn!("archive export cut off after an hour; a shorter range is needed"),
        }
    });
    let lines = futures_util::stream::unfold(Some(rx), move |rx| {
        let complete = complete.clone();
        async move {
            let mut rx = rx?;
            match rx.recv().await {
                Some(line) => Some((line, Some(rx))),
                None if complete.load(std::sync::atomic::Ordering::Acquire) => None,
                None => Some((Err(std::io::Error::other("export interrupted")), None)),
            }
        }
    });
    let body = axum::body::Body::from_stream(lines);
    Ok(([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response())
}

type Piece = Result<axum::body::Bytes, std::io::Error>;
type Pieces = tokio::sync::mpsc::Sender<Piece>;

/// The client's side of an export: it must take what is sent at `rate` bytes a second on average, counting
/// only the time spent waiting for it, after `grace` (as `server::WriteStall` asks of every answer).
struct Pace {
    rate: u64,
    grace: std::time::Duration,
    sent: u64,
    waited: std::time::Duration,
}

impl Pace {
    fn new(rate: u64, grace: std::time::Duration) -> Pace {
        Pace { rate, grace, sent: 0, waited: std::time::Duration::ZERO }
    }

    /// A place for the next piece, once the client has taken the one before the last; None when it went away. Asked for
    /// before a line is made: nobody else waits for the room it takes while a client reads slowly.
    async fn place<'a>(&mut self, out: &'a Pieces) -> Result<Option<tokio::sync::mpsc::Permit<'a, Piece>>, String> {
        let allowed = match self.rate {
            0 => EXPORT_MAX,
            r => (self.grace + std::time::Duration::from_secs_f64(self.sent as f64 / r as f64))
                .saturating_sub(self.waited),
        };
        let started = std::time::Instant::now();
        let place = tokio::time::timeout(allowed, out.reserve()).await;
        self.waited += started.elapsed();
        place.map(Result::ok).map_err(|_| "the client reads the export too slowly".into())
    }
}

#[derive(sqlx::FromRow)]
struct ExportRow {
    id: Uuid,
    direction: String,
    state: String,
    fta_state: String,
    number: Option<String>,
    sender: String,
    receiver: String,
    payload: Vec<u8>,
    tdd: Option<Vec<u8>>,
    tdd_instance_id: Option<String>,
    receipt: Option<Vec<u8>>,
    created_at: time::OffsetDateTime,
    tdd_receipt: Option<Vec<u8>>,
    tdd_withdraw: Option<Vec<u8>>,
    tdd_withdraw_instance_id: Option<String>,
    tdd_withdraw_receipt: Option<Vec<u8>>,
    pint_version: Option<String>,
    envelope_bytes: Option<i32>,
}

/// Loads and decrypts all immutable TDD attempts (S, F, R, W) for `id` in chronological order.
pub(crate) async fn load_tdd_attempts(
    st: &AppState,
    pool: &sqlx::PgPool,
    id: Uuid,
) -> Result<Vec<serde_json::Value>, String> {
    let b64 = |v: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(v);
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i32,
        String,
        String,
        String,
        Option<String>,
        Option<serde_json::Value>,
        Option<String>,
        Vec<u8>,
        Option<Vec<u8>>,
        Option<time::OffsetDateTime>,
        Option<time::OffsetDateTime>,
        Option<String>,
        Option<time::OffsetDateTime>,
        Option<Vec<u8>>,
        time::OffsetDateTime,
    )> = sqlx::query_as(concat!(
        "SELECT attempt_no, kind, transmission_key, instance_id, as4_message_id, ref_digests, peer_ap, ",
        unless_large!("xml"),
        ", receipt, dispatched_at, sent_at, mls_code, mls_at, mls_detail, created_at
           FROM tdd_attempts
          WHERE document_id = $1
          ORDER BY created_at, attempt_no, id"
    ))
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(rows.len());
    for (
        attempt_no,
        kind,
        transmission_key,
        instance_id,
        as4_message_id,
        ref_digests,
        peer_ap,
        xml,
        receipt,
        dispatched_at,
        sent_at,
        mls_code,
        mls_at,
        mls_detail,
        created_at,
    ) in rows
    {
        let (xml_field, rcpt_field) =
            if kind == "W" { ("tdd_withdraw", "tdd_withdraw_receipt") } else { ("tdd", "tdd_receipt") };
        // (One after the other: together they may be many times the document.)
        let xml = whole(pool, id, xml_field, Some(&instance_id), &xml).await.map_err(|e| e.to_string())?;
        let xml_plain =
            st.blobs.get(&st.vault, &format!("doc:{id}:{xml_field}"), &xml).await.map_err(|e| e.to_string())?;
        let rcpt_plain = match receipt {
            Some(r) => {
                Some(st.blobs.get(&st.vault, &format!("doc:{id}:{rcpt_field}"), &r).await.map_err(|e| e.to_string())?)
            }
            None => None,
        };
        let detail = mls_detail.and_then(|d| st.vault.open_string(&format!("doc:{id}:tdd_attempt_mls"), &d).ok());
        out.push(json!({
            "attempt_no": attempt_no,
            "kind": kind,
            "transmission_key": transmission_key,
            "instance_id": instance_id,
            "as4_message_id": as4_message_id,
            "ref_digests": ref_digests,
            "peer_ap": peer_ap,
            "xml_base64": b64(xml_plain),
            "receipt_base64": rcpt_plain.map(b64),
            "dispatched_at": dispatched_at.map(crate::rfc3339),
            "sent_at": sent_at.map(crate::rfc3339),
            "mls_code": mls_code,
            "mls_at": mls_at.map(crate::rfc3339),
            "mls_detail": detail,
            "created_at": crate::rfc3339(created_at),
        }));
    }
    Ok(out)
}

/// Where a document of ours went before the transmission that counts: refused there each time, or without an answer
/// until its receiver moved to another access point.
pub(crate) async fn earlier_transmissions(
    st: &AppState,
    pool: &sqlx::PgPool,
    id: Uuid,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    let rows: Vec<(i32, String, String, Option<time::OffsetDateTime>, Option<time::OffsetDateTime>)> = sqlx::query_as(
        "SELECT e.send_no, e.peer_ap, e.instance_id, e.sent_at, e.confirmed_at
           FROM earlier_transmissions e JOIN documents d ON d.id = e.document_id
          WHERE e.document_id = $1 AND (e.send_no, e.peer_ap) IS DISTINCT FROM (d.send_no, d.peer_ap)
          ORDER BY e.send_no, e.sent_at",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let line = |(no, peer_ap, instance_id, sent, confirmed): (i32, String, String, Option<_>, Option<_>)| {
        let as4_message_id = crate::transport::message_id(st, (id, &crate::jobs::document_transmission(no)));
        json!({ "instance_id": instance_id, "as4_message_id": as4_message_id, "peer_ap": peer_ap,
                "sent_at": sent.map(crate::rfc3339), "confirmed_at": confirmed.map(crate::rfc3339) })
    };
    Ok(rows.into_iter().map(line).collect())
}

async fn write_lines(
    st: &AppState,
    client: Uuid,
    from: time::OffsetDateTime,
    to: time::OffsetDateTime,
    out: &Pieces,
    mut pace: Pace,
) -> Result<(), String> {
    let b64 = |v: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(v);
    let mut after: Option<(time::OffsetDateTime, Uuid)> = None;
    while let Some(mut place) = pace.place(out).await? {
        // One document per query, after the last one sent: the connection goes back to the pool at once.
        let row: Option<ExportRow> = sqlx::query_as(concat!(
            "SELECT id, direction, state, fta_state, number, sender, receiver, ",
            unless_large!("payload"),
            ", ",
            unless_large!("tdd"),
            ", tdd_instance_id, receipt, created_at, tdd_receipt, ",
            unless_large!("tdd_withdraw"),
            // (`AppState::size_of` would ask again for each document of an older release. Its row has the size, unless
            // it only points into the object store, which takes less than 2 KiB.)
            ", tdd_withdraw_instance_id, tdd_withdraw_receipt, pint_version,
                    coalesce(envelope_bytes, nullif(greatest(octet_length(payload), 2048), 2048)) AS envelope_bytes
               FROM documents
              WHERE client_id = $1 AND created_at >= $2 AND created_at < $3
                AND ($4::timestamptz IS NULL OR (created_at, id) > ($4, $5))
              ORDER BY created_at, id LIMIT 1"
        ))
        .bind(client)
        .bind(from)
        .bind(to)
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .fetch_optional(&st.read_db)
        .await
        .map_err(|e| e.to_string())?;
        let Some(d) = row else { return Ok(()) };
        let (id, created) = (d.id, d.created_at);
        after = Some((created, id));
        let room = st.wait_for_room(st.size_of(id, d.envelope_bytes).await).await;
        // (While it waited the document may have got another report than the one whose receipt it has here.)
        let open = async |field: &str, instance: Option<&str>, s: Option<Vec<u8>>| match s {
            Some(s) => {
                let s = whole(&st.read_db, id, field, instance, &s).await.map_err(|e| e.to_string())?;
                st.blobs.get(&st.vault, &format!("doc:{id}:{field}"), &s).await.map(Some).map_err(|e| e.to_string())
            }
            None => Ok(None),
        };
        let events: Vec<(String, Option<Vec<u8>>, time::OffsetDateTime)> = sqlx::query_as(
            // Events are never older than their document (a day of slack): only the months from its creation on
            // are searched (document_events is partitioned by month).
            "SELECT state, detail, created_at FROM document_events WHERE document_id = $1 AND created_at >= $2 ORDER BY id",
        )
        .bind(id)
        .bind(created - time::Duration::days(1))
        .fetch_all(&st.read_db)
        .await
        .map_err(|e| e.to_string())?;
        let events: Vec<_> = events
            .into_iter()
            .map(|(s, d, at)| json!({ "event": s, "detail": d.and_then(|d| st.vault.open_string(&format!("event:{id}"), &d).ok()), "at": crate::rfc3339(at) }))
            .collect();
        let tdd_attempts = load_tdd_attempts(st, &st.read_db, id).await?;
        let earlier = earlier_transmissions(st, &st.read_db, id).await.map_err(|e| e.to_string())?;
        let (tdd_id, withdraw_id) = (d.tdd_instance_id.as_deref(), d.tdd_withdraw_instance_id.as_deref());
        let record = json!({
            "id": id, "direction": d.direction, "state": d.state, "fta_state": d.fta_state, "number": d.number,
            "sender": d.sender, "receiver": d.receiver,
            "created_at": crate::rfc3339(created),
            "document_base64": open("payload", None, Some(d.payload)).await?.map(b64),
            "tdd_base64": open("tdd", tdd_id, d.tdd).await?.map(b64),
            "receipt_base64": open("receipt", None, d.receipt).await?.map(b64),
            "tdd_receipt_base64": open("tdd_receipt", None, d.tdd_receipt).await?.map(b64),
            "tdd_withdraw_base64": open("tdd_withdraw", withdraw_id, d.tdd_withdraw).await?.map(b64),
            "tdd_withdraw_receipt_base64": open("tdd_withdraw_receipt", None, d.tdd_withdraw_receipt).await?.map(b64),
            "tdd_attempts": tdd_attempts,
            "earlier_transmissions": earlier,
            "pint_version": d.pint_version,
            "events": events,
        });
        let mut line = axum::body::Bytes::from(format!("{record}\n"));
        drop((record, tdd_attempts, events, room));
        // In pieces: the export ends, and leaves its place among those of the account, when its client has the last of them.
        loop {
            let piece = line.split_to(line.len().min(crate::server::ANSWER_PIECE));
            pace.sent += piece.len() as u64;
            place.send(Ok(piece));
            if line.is_empty() {
                break;
            }
            let Some(next) = pace.place(out).await? else { return Ok(()) };
            place = next;
        }
    }
    Ok(())
}

/// Deletes, when `PURGE_EXPIRED=true`, documents past their retention date (their objects first, then the rows, in
/// batches: a purge interrupted in between leaves rows whose objects are already gone, and the next run finishes them),
/// what is known of end users who left as long ago (`end_user::purge`), entries of the audit log that are as old
/// (`audit::purge`) and then whole months of the documents' records (document events, transmissions:
/// `partitions::drop_expired`). Always, purge or not: operational records past theirs (whole months of webhook events
/// and job history after RETENTION_OPERATIONAL_DAYS, AS4 duplicate markers after 400 days). A periodic task of the
/// leader; returns how many documents went.
pub async fn purge_expired(st: &AppState) -> Result<u64, sqlx::Error> {
    let mut n = 0;
    // On by (retain_until, id): a document whose objects cannot be deleted now waits for the next run without
    // holding up the ones after it.
    let mut after: Option<(time::OffsetDateTime, Uuid)> = None;
    loop {
        if !st.cfg.purge_expired {
            break;
        }
        let min_retention_days = 366i32 * st.cfg.retention_years as i32;
        #[allow(clippy::type_complexity)]
        let batch: Vec<(
            Uuid,
            time::OffsetDateTime,
            Vec<u8>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
        )> = sqlx::query_as(concat!(
            "SELECT id, retain_until, ",
            unless_large!("payload"),
            ", ",
            unless_large!("tdd"),
            ", receipt, tdd_receipt, ",
            unless_large!("tdd_withdraw"),
            ", tdd_withdraw_receipt
               FROM documents
              WHERE retain_until < now()
                AND (sandbox OR (direction = 'outbound' AND state = 'rejected') OR created_at <= now() - make_interval(days => $3))
                AND ($1::timestamptz IS NULL OR (retain_until, id) > ($1, $2))
              ORDER BY retain_until, id LIMIT 500"
        ))
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .bind(min_retention_days)
        .fetch_all(&st.db)
        .await?;
        let Some(last) = batch.last() else { break };
        after = Some((last.1, last.0));
        let mut ids = Vec::with_capacity(batch.len());
        for (id, _, payload, tdd, receipt, tdd_receipt, tdd_withdraw, tdd_withdraw_receipt) in batch {
            let attempt_blobs: Vec<(Vec<u8>, Option<Vec<u8>>)> =
                sqlx::query_as("SELECT xml, receipt FROM tdd_attempts WHERE document_id = $1")
                    .bind(id)
                    .fetch_all(&st.db)
                    .await?;
            let mut blobs = std::collections::HashSet::<Vec<u8>>::new();
            for column in
                [Some(payload), tdd, receipt, tdd_receipt, tdd_withdraw, tdd_withdraw_receipt].into_iter().flatten()
            {
                blobs.insert(column);
            }
            for (axml, arcpt) in attempt_blobs {
                blobs.insert(axml);
                if let Some(r) = arcpt {
                    blobs.insert(r);
                }
            }
            let mut gone = true;
            for column in blobs {
                if let Err(e) = st.blobs.delete(&column).await {
                    tracing::warn!(%id, error = %e, "retention purge: object not deleted; the document stays for the next run");
                    gone = false;
                }
            }
            if gone {
                ids.push(id);
            }
        }
        if !ids.is_empty() {
            n += sqlx::query(
                "WITH refusals AS (DELETE FROM peer_refusals WHERE ref_id = ANY($1)),
                      acceptances AS (DELETE FROM peer_acceptances WHERE ref_id = ANY($1))
                 DELETE FROM documents WHERE id = ANY($1)",
            )
            .bind(&ids)
            .execute(&st.db)
            .await?
            .rows_affected();
        }
    }
    if st.cfg.purge_expired {
        crate::end_user::purge(st).await?;
        crate::audit::purge(st).await?;
    }
    // After the documents: a month of events goes only once none of its documents is left.
    let dropped = crate::partitions::drop_expired(
        &st.db,
        st.cfg.retention_years,
        st.cfg.cluster.operational_retention_days,
        st.cfg.purge_expired,
    )
    .await?;
    if !dropped.is_empty() {
        tracing::info!(?dropped, "partitions past retention dropped");
    }
    while sqlx::query(
        "DELETE FROM as4_received WHERE (peer_ap, message_id) IN
           (SELECT peer_ap, message_id FROM as4_received WHERE received_at < now() - interval '400 days' LIMIT 5000)",
    )
    .execute(&st.db)
    .await?
    .rows_affected()
        == 5000
    {}
    Ok(n)
}
