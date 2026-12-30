//! The client API, `/v1` (docs/API.md). JSON everywhere, UBL XML in and out for documents.

use axum::body::{Body, BodyDataStream, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use peppol::sbdh::Id;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::blob::{self, unless_large};
use crate::config::Stage;
use crate::corner5;
use crate::end_user::EndUser;
use crate::error::{ApiError, ApiResult, JsonBody, Params, RawBody};
use crate::json_doc;
use crate::myinvois::document::Hints;
use crate::pipeline;
use crate::spec;
use crate::ubl;

/// JSON bodies (participants, webhook) are small; documents may be up to MAX_DOCUMENT_BYTES.
const MAX_JSON_BODY: usize = 64 * 1024;
/// Participants one account may have waiting for the operator's verification (each is a row anyone with
/// `participants:write` can add); verified ones are the operator's decision.
const MAX_UNVERIFIED_CLAIMS: i64 = 100;

pub fn router(st: AppState) -> Router {
    Router::new()
        .route("/v1/me", get(me))
        .route("/v1/documents", post(submit).layer(DefaultBodyLimit::disable()).get(list))
        .route("/v1/documents/{id}", get(one))
        .route("/v1/documents/{id}/xml", get(xml))
        .route("/v1/documents/{id}/tdd", get(tdd))
        .route("/v1/documents/{id}/evidence", get(evidence))
        .route("/v1/documents/{id}/acknowledge", post(acknowledge))
        .route("/v1/documents/{id}/cancel", post(cancel))
        .route("/v1/documents/{id}/retry", post(retry))
        .route("/v1/validate", post(validate).layer(DefaultBodyLimit::disable()))
        .route("/v1/schemas/document", get(document_schema))
        .route("/v1/usage", get(usage))
        .route("/v1/participants", post(add_participant).get(participants))
        .route("/v1/participants/{id}", get(participant).delete(remove_participant))
        .route("/v1/participants/{id}/end-user", get(end_user).patch(change_end_user))
        .route("/v1/lookup", get(lookup))
        .route("/v1/webhook", axum::routing::put(set_webhook).delete(delete_webhook))
        .route("/v1/webhook/test", post(test_webhook))
        .route("/v1/webhook/deliveries", get(deliveries))
        .route("/v1/archive/export", get(crate::archive::export))
        .route("/v1/openapi.json", get(openapi))
        .route("/v1/json-document.schema.json", get(json_document_schema_file))
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(st.cfg.max_document_bytes))
        .with_state(st)
}

/// A body over the limit gets its 413 as an answer the client can read: HTTP/1.1 clients write the whole body
/// before reading, so an early answer and a closed connection reach them as a broken pipe, which they retry as
/// a network error, for ever (and a proxy that hears the answer early hangs up on them itself). So the body is read
/// and dropped first, however long it says it is, for at most `drain` (then the connection is closed); not that of a client
/// that waits for the answer before it sends anything (`Expect: 100-continue`). It runs before
/// authentication and outside the request slots (`crate::limit`): draining holds a connection, nothing else.
/// Whoever reads a body without a length refuses it at the limit: its rest is dropped then, before the answer.
/// Layer: `from_fn_with_state((limit, drain), refuse_oversized)`.
pub async fn refuse_oversized(
    axum::extract::State((limit, drain)): axum::extract::State<(usize, std::time::Duration)>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let declared =
        req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
    let refused = |said| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", said).into_response();
    match declared {
        Some(n) if n > limit => {
            let waits = req.version() > axum::http::Version::HTTP_10
                && req
                    .headers()
                    .get(header::EXPECT)
                    .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"100-continue"));
            let ended = !waits && dropped(&mut req.into_body().into_data_stream(), drain).await;
            let mut r = refused(format!("the body is {n} bytes; at most {limit} are accepted"));
            if !ended {
                r.headers_mut().insert(header::CONNECTION, axum::http::HeaderValue::from_static("close"));
            }
            r
        }
        None if req.headers().contains_key(header::TRANSFER_ENCODING) => {
            let (give, mut rest) = tokio::sync::oneshot::channel();
            let within = |body: Body| {
                futures_util::stream::unfold(Some((body.into_data_stream(), give, limit)), |state| async move {
                    let (mut body, give, left) = state?;
                    let piece = body.next().await?;
                    let size = piece.as_ref().map_or(0, Bytes::len);
                    if size <= left {
                        return Some((piece, Some((body, give, left - size))));
                    }
                    let _ = give.send(body);
                    // A byte more than the limit says it all, and takes no memory from others (`crate::limit`).
                    Some((piece.map(|piece| piece.slice(..=left)), None))
                })
            };
            let answer = next.run(req.map(|body| Body::from_stream(within(body)))).await;
            let Ok(mut rest) = rest.try_recv() else { return answer };
            dropped(&mut rest, drain).await;
            refused(format!("the body is too large; at most {limit} bytes are accepted"))
        }
        _ => next.run(req).await,
    }
}

/// Reads and drops a body for at most `drain`. False: it has not come to its end (or has failed, too slow), so the
/// connection cannot be read on either.
async fn dropped(body: &mut BodyDataStream, drain: std::time::Duration) -> bool {
    let read = async {
        while let Some(piece) = body.next().await {
            if piece.is_err() {
                return false;
            }
        }
        true
    };
    tokio::time::timeout(drain, read).await.unwrap_or(false)
}

async fn me(State(st): State<AppState>, c: Caller) -> ApiResult<Json<Value>> {
    let (name, webhook): (String, Option<String>) =
        sqlx::query_as("SELECT name, webhook_url FROM clients WHERE id = $1")
            .bind(c.client_id)
            .fetch_one(&st.db)
            .await?;
    Ok(Json(
        json!({ "client_id": c.client_id, "name": name, "key_id": c.key_id, "scopes": c.scopes, "webhook_url": webhook }),
    ))
}

/// A document body: UBL as an XML media type, or our JSON model (docs/JSON-INVOICES.md) as application/json.
/// Ok(true) for JSON. UBL labelled as JSON (an ERP's misconfigured export) is told so rather than parsed as JSON.
fn is_json(headers: &HeaderMap, body: &Bytes) -> ApiResult<bool> {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let unsupported = |m: &str| ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type", m);
    match ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "application/xml" | "text/xml" => Ok(false),
        "application/json"
            if body
                .trim_ascii_start()
                .strip_prefix(b"\xEF\xBB\xBF")
                .unwrap_or(body)
                .trim_ascii_start()
                .starts_with(b"<") =>
        {
            Err(unsupported("the body is XML: send the UBL document as application/xml"))
        }
        "application/json" => Ok(true),
        _ => Err(unsupported("send the UBL document as application/xml, or the JSON document as application/json")),
    }
}

fn xml_text(body: &Bytes) -> ApiResult<&str> {
    std::str::from_utf8(body).map_err(|_| ApiError::bad_request("the document must be UTF-8"))
}

/// A UBL document only (an XML media type, UTF-8), for calls that take no JSON document (`POST /v1/sandbox/inbound`).
pub(crate) fn xml_body<'a>(headers: &HeaderMap, body: &'a Bytes) -> ApiResult<&'a str> {
    if is_json(headers, body)? {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "send the UBL document as application/xml",
        ));
    }
    xml_text(body)
}

/// A JSON document read, calculated and written as UBL (off the async runtime: large documents are CPU work).
async fn prepare_json(st: &AppState, body: &Bytes) -> ApiResult<Result<json_doc::Prepared, json_doc::Refusal>> {
    let (body, cfg) = (body.clone(), st.cfg.clone());
    let prepare = move || json_doc::prepare_in(&cfg.specifications, &body, cfg.max_document_bytes);
    tokio::task::spawn_blocking(prepare).await.map_err(ApiError::internal)
}

/// A refused JSON document: 422 with each problem's field, 413 when its UBL would be too large. Nothing is stored.
fn refused(st: &AppState, refusal: json_doc::Refusal) -> Response {
    let mut res = match refusal {
        json_doc::Refusal::Invalid(errors) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "invalid_document", "errors": errors,
                         "message": format!("the JSON document is not valid ({} error{}); nothing was stored",
                                     errors.len(), if errors.len() == 1 { "" } else { "s" }) })),
        )
            .into_response(),
        json_doc::Refusal::TooLarge(n) => ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!(
                "the UBL of this document would be over {n} bytes; at most {} are accepted",
                st.cfg.max_document_bytes
            ),
        )
        .into_response(),
    };
    res.extensions_mut().insert(crate::Repeatable);
    res
}

/// The errors (or warnings) of a JSON submission, judged by the rules of the day `on` (None: today), with the field of
/// each. Finding a field can validate variants of the document, which takes the official rules seconds.
async fn json_errors(st: &AppState, body: Bytes, violations: Vec<ubl::Violation>, on: Option<time::Date>) -> Value {
    if violations.is_empty() {
        return json!([]);
    }
    let version = crate::pint::order(&st.cfg.pint_versions).next().unwrap_or(crate::pint::CURRENT);
    let (fallback, official) = (json!(violations), st.rules.clone());
    let find = move || {
        let today = json_doc::Judge::today(version, &official);
        json_doc::errors(&body, &violations, json_doc::Judge { day: on.unwrap_or(today.day), ..today })
    };
    st.compute(find).await.unwrap_or(fallback)
}

/// The Idempotency-Key of a request. One that cannot be used is refused: a client whose key was ignored would learn it only
/// from the answer to a repeat, when it is too late.
pub(crate) fn idempotency_key(headers: &HeaderMap) -> ApiResult<Option<&str>> {
    let Some(key) = headers.get("Idempotency-Key") else { return Ok(None) };
    let key = key.to_str().map(str::trim).map_err(|_| {
        ApiError::bad_request("Idempotency-Key may have ASCII characters only, for example the document's UUID")
    })?;
    if key.len() > 200 {
        return Err(ApiError::bad_request("Idempotency-Key is too long"));
    }
    Ok(Some(key).filter(|k| !k.is_empty()))
}

async fn submit(
    State(st): State<AppState>,
    c: Caller,
    Params(hints): Params<Hints>,
    headers: HeaderMap,
    RawBody(body): RawBody,
) -> ApiResult<Response> {
    c.require("documents:write")?;
    let json = is_json(&headers, &body)?;
    let key = idempotency_key(&headers)?;
    let (created, view) = if json {
        let prepared = match prepare_json(&st, &body).await? {
            Ok(p) => p,
            Err(r) => return Ok(refused(&st, r)),
        };
        let describe = |v| json_errors(&st, body.clone(), v, None);
        pipeline::submit_with(&st, c.client_id, c.sandbox, &prepared.xml, key, &hints, describe).await?
    } else {
        pipeline::submit(&st, c.client_id, c.sandbox, xml_text(&body)?, key, &hints).await?
    };
    let status = match (view["status"].as_str(), created) {
        (Some("rejected"), _) => StatusCode::UNPROCESSABLE_ENTITY,
        (_, true) => StatusCode::ACCEPTED,
        (_, false) => StatusCode::OK,
    };
    let mut res = (status, Json(view)).into_response();
    if !created {
        res.extensions_mut().insert(crate::Repeatable);
    }
    Ok(res)
}

#[derive(Deserialize)]
struct ValidateQuery {
    on: Option<String>,
}

/// The checks of a submission without the submission: nothing is stored, sent or reported. Who may send as the
/// seller is not checked (that is the account's participants, at submission). `on`: by the rules of that day.
/// A JSON document's answer also carries the generated UBL (`ubl`) and our totals (`totals`), refused or not.
async fn validate(
    State(st): State<AppState>,
    c: Caller,
    Params(q): Params<ValidateQuery>,
    headers: HeaderMap,
    RawBody(body): RawBody,
) -> ApiResult<Response> {
    c.require("documents:write")?;
    let on = q.on.as_deref().map(|d| date(d, "on")).transpose()?;
    if on.is_some_and(|day| day < time::OffsetDateTime::now_utc().date()) {
        return Err(ApiError::bad_request(
            "on is today or a later day: this service does not have the rules of the past",
        ));
    }
    if on.is_some() && st.cfg.validator_url.is_some() {
        return Err(ApiError::bad_request(
            "on: this service asks a validation service, which has the rules of today only",
        ));
    }
    let prepared = if is_json(&headers, &body)? {
        match prepare_json(&st, &body).await? {
            Ok(p) => Some(p),
            Err(json_doc::Refusal::Invalid(errors)) => {
                let answer = json!({ "valid": false, "pint_version": null, "errors": errors, "warnings": [],
                                     "ubl": null, "totals": null });
                let mut res = Json(answer).into_response();
                res.extensions_mut().insert(crate::Repeatable);
                return Ok(res);
            }
            Err(r) => return Ok(refused(&st, r)),
        }
    } else {
        None
    };
    let xml = match &prepared {
        Some(p) => p.xml.as_str(),
        None => xml_text(&body)?,
    };
    let checked = pipeline::check(&st, xml, on).await?.1;
    let mut answer = match checked.verdict {
        Ok(u) => {
            let (s, r) = u.sender_receiver();
            // Another specification than PINT AE has no version here, and may have no UUID.
            let some = |v: &str| (!v.is_empty()).then(|| v.to_string());
            json!({ "valid": true, "pint_version": some(u.pint_version), "kind": u.kind, "number": u.number, "uuid": some(&u.uuid),
                    "issue_date": u.issue_date, "sender": s.endpoint, "receiver": r.endpoint,
                    "document_type": u.document_type().uri(), "errors": [] })
        }
        Err(errors) if prepared.is_some() => {
            json!({ "valid": false, "pint_version": null, "errors": json_errors(&st, body.clone(), errors, on).await })
        }
        Err(errors) => json!({ "valid": false, "pint_version": null, "errors": errors }),
    };
    answer["warnings"] = match &prepared {
        Some(_) => json_errors(&st, body.clone(), checked.warnings, on).await,
        None => json!(checked.warnings),
    };
    if let Some(p) = prepared {
        answer["ubl"] = p.xml.into();
        answer["totals"] = json!(p.totals);
    }
    // Nothing was stored: under memory pressure a large answer may be refused for a retry (`crate::limit`).
    let mut res = Json(answer).into_response();
    res.extensions_mut().insert(crate::Repeatable);
    Ok(res)
}

/// This API's OpenAPI document: docs/openapi.yaml as JSON, in one file (written and compared by tests/openapi.rs).
pub const OPENAPI: &str = include_str!("openapi.json");

/// A public document: no key, cacheable (it holds no client data).
fn public_doc(content_type: &'static str, body: &'static str) -> Response {
    let mut res =
        ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "public, max-age=3600")], body).into_response();
    res.extensions_mut().insert(crate::Shared);
    res
}

async fn openapi() -> Response {
    public_doc("application/json", OPENAPI)
}

/// The JSON Schema without a key, at the relative URL by which docs/openapi.yaml names it.
async fn json_document_schema_file() -> Response {
    public_doc("application/schema+json", json_doc::SCHEMA)
}

/// The JSON Schema of the JSON document model (docs/json-document.schema.json).
async fn document_schema(_c: Caller) -> Response {
    let mut res = ([(header::CONTENT_TYPE, "application/schema+json")], json_doc::SCHEMA).into_response();
    res.extensions_mut().insert(crate::Shared);
    res
}

#[derive(Deserialize)]
struct ListQuery {
    direction: Option<String>,
    state: Option<String>,
    acknowledged: Option<bool>,
    before: Option<String>,
    before_id: Option<String>,
    limit: Option<i64>,
    kind: Option<String>,
    fta_state: Option<String>,
    counterparty: Option<String>,
    number: Option<String>,
    issued_from: Option<String>,
    issued_to: Option<String>,
}

/// A page cursor: the `created_at` of the last item seen (RFC 3339) and, to step over items created in the same
/// microsecond, its id.
fn cursor(before: Option<&str>, before_id: Option<&str>) -> ApiResult<(Option<time::OffsetDateTime>, Option<Uuid>)> {
    let at = before
        .map(|b| {
            time::OffsetDateTime::parse(b, &time::format_description::well_known::Rfc3339)
                .map_err(|_| ApiError::bad_request("before must be an RFC 3339 time"))
        })
        .transpose()?;
    let id = before_id
        .map(|i| Uuid::parse_str(i).map_err(|_| ApiError::bad_request("before_id must be an id")))
        .transpose()?;
    if id.is_some() && at.is_none() {
        return Err(ApiError::bad_request("before_id goes with before"));
    }
    Ok((at, id))
}

/// A day in a query parameter.
fn date(d: &str, name: &str) -> ApiResult<time::Date> {
    time::Date::parse(d, time::macros::format_description!("[year]-[month]-[day]"))
        .ok()
        .filter(|d| (1..=9999).contains(&d.year()))
        .ok_or_else(|| ApiError::bad_request(format!("{name} is YYYY-MM-DD")))
}

/// A date filter, as compared with `issue_date` (text, YYYY-MM-DD): the parsed date written back, so input
/// the parser also takes (a sign, `+2026-01-01`) cannot compare as some other text.
fn day(s: Option<&str>, name: &str) -> ApiResult<Option<String>> {
    s.map(|d| date(d, name).map(|d| d.to_string())).transpose()
}

async fn list(State(st): State<AppState>, c: Caller, Params(q): Params<ListQuery>) -> ApiResult<Json<Value>> {
    c.require("documents:read")?;
    if q.direction.as_deref().is_some_and(|d| ![pipeline::OUTBOUND, pipeline::INBOUND].contains(&d)) {
        return Err(ApiError::bad_request("direction is inbound or outbound"));
    }
    const STATES: [&str; 6] = ["received", "validated", "rejected", "sent", "delivered", "failed"];
    if q.state.as_deref().is_some_and(|s| !STATES.contains(&s)) {
        return Err(ApiError::bad_request(format!("state is one of {}", STATES.join(", "))));
    }
    if q.kind.as_deref().is_some_and(|k| !["invoice", "credit_note"].contains(&k)) {
        return Err(ApiError::bad_request("kind is invoice or credit_note"));
    }
    const FTA_STATES: [&str; 7] =
        ["pending", "reported", "accepted", "rejected", "failed", "not_required", "withdrawn"];
    if q.fta_state.as_deref().is_some_and(|s| !FTA_STATES.contains(&s)) {
        return Err(ApiError::bad_request(format!("fta_state is one of {}", FTA_STATES.join(", "))));
    }
    if q.counterparty.as_deref().is_some_and(|p| p.len() > 200) || q.number.as_deref().is_some_and(|n| n.len() > 200) {
        return Err(ApiError::bad_request("counterparty and number are at most 200 bytes"));
    }
    let (before, before_id) = cursor(q.before.as_deref(), q.before_id.as_deref())?;
    let (issued_from, issued_to) =
        (day(q.issued_from.as_deref(), "issued_from")?, day(q.issued_to.as_deref(), "issued_to")?);
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    // One query for the whole page (from the read replica when there is one: a document submitted a moment ago
    // may show up a moment later). What is not acknowledged yet comes from the primary: a client that acknowledges and asks
    // again would get a document twice from a replica that is behind, and book it twice.
    let db = if q.acknowledged == Some(false) { &st.db } else { &st.read_db };
    let rows: Vec<pipeline::ViewRow> = sqlx::query_as(concat!(
        "SELECT ",
        crate::view_columns!(),
        " FROM documents WHERE client_id = $1 AND ($2::text IS NULL OR direction = $2) AND ($3::text IS NULL OR state = $3)
           AND ($4::bool IS NULL OR (acknowledged_at IS NOT NULL) = $4)
           AND ($5::timestamptz IS NULL OR ($7::uuid IS NULL AND created_at < $5) OR (created_at, id) < ($5, $7))
           AND ($8::text IS NULL OR kind = $8) AND ($9::text IS NULL OR fta_state = $9)
           AND ($10::text IS NULL OR lower(sender) = lower($10) OR lower(receiver) = lower($10))
           AND ($11::text IS NULL OR number = $11) AND ($12::text IS NULL OR issue_date >= $12) AND ($13::text IS NULL OR issue_date <= $13)
         ORDER BY created_at DESC, id DESC LIMIT $6"
    ))
    .bind(c.client_id)
    .bind(&q.direction)
    .bind(&q.state)
    .bind(q.acknowledged)
    .bind(before)
    .bind(limit)
    .bind(before_id)
    .bind(&q.kind)
    .bind(&q.fta_state)
    .bind(q.counterparty.as_deref().map(str::trim))
    .bind(&q.number)
    .bind(issued_from)
    .bind(issued_to)
    .fetch_all(db)
    .await?;
    let items = rows.into_iter().map(|r| pipeline::view_json(&st, r)).collect::<ApiResult<Vec<_>>>()?;
    let next = items.last().and_then(|v| v["created_at"].as_str()).map(str::to_string);
    let next_id = items.last().map(|v| v["id"].clone());
    Ok(Json(json!({ "items": items, "next_before": next, "next_before_id": next_id })))
}

fn parse_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| ApiError::not_found())
}

async fn one(State(st): State<AppState>, c: Caller, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    c.require("documents:read")?;
    Ok(Json(pipeline::view(&st, c.client_id, parse_id(&id)?, true).await?))
}

/// [`AppState::room`] to read a document, or what belongs to it.
async fn room(st: &AppState, id: Uuid, bytes: Option<i32>) -> ApiResult<tokio::sync::OwnedSemaphorePermit> {
    st.room(st.size_of(id, bytes).await).ok_or_else(|| {
        crate::metrics::inc(&st.metrics.requests_shed);
        let why = "too many large documents are being read at once; retry shortly";
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", why)
    })
}

/// A sealed column of one of the caller's documents, opened.
async fn sealed_field(st: &AppState, client: Uuid, id: Uuid, field: &str) -> ApiResult<Option<String>> {
    let sql = match field {
        "payload" => concat!(
            "SELECT ",
            unless_large!("payload"),
            ", envelope_bytes, NULL FROM documents WHERE id = $1 AND client_id = $2"
        ),
        "tdd" => concat!(
            "SELECT ",
            unless_large!("tdd"),
            ", envelope_bytes, tdd_instance_id FROM documents WHERE id = $1 AND client_id = $2"
        ),
        "tdd_withdraw" => concat!(
            "SELECT ",
            unless_large!("tdd_withdraw"),
            ", envelope_bytes, tdd_withdraw_instance_id FROM documents WHERE id = $1 AND client_id = $2"
        ),
        // (Of a receipt there is nothing to count.)
        "receipt" => "SELECT receipt, 0, NULL FROM documents WHERE id = $1 AND client_id = $2",
        "tdd_receipt" => "SELECT tdd_receipt, 0, NULL FROM documents WHERE id = $1 AND client_id = $2",
        "tdd_withdraw_receipt" => {
            "SELECT tdd_withdraw_receipt, 0, NULL FROM documents WHERE id = $1 AND client_id = $2"
        }
        _ => unreachable!("fixed field list"),
    };
    let row: Option<(Option<Vec<u8>>, Option<i32>, Option<String>)> =
        sqlx::query_as(sql).bind(id).bind(client).fetch_optional(&st.db).await?;
    let (sealed, bytes, instance) = row.ok_or_else(ApiError::not_found)?;
    let Some(sealed) = sealed else { return Ok(None) };
    let _room = room(st, id, bytes).await?;
    let sealed = blob::whole(&st.db, id, field, instance.as_deref(), &sealed).await?;
    match st.blobs.get_string(&st.vault, &format!("doc:{id}:{field}"), &sealed).await {
        Ok(x) => Ok(Some(x)),
        Err(crate::blob::BlobError::Unavailable(e)) => {
            tracing::warn!(error = %e, "document store unavailable");
            Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "the document store is unavailable; retry later",
            ))
        }
        Err(e) => Err(ApiError::internal(e)),
    }
}

#[derive(Deserialize)]
struct PartQuery {
    part: Option<String>,
}

async fn xml(State(st): State<AppState>, c: Caller, Path(id): Path<String>) -> ApiResult<Response> {
    c.require("documents:read")?;
    let x = sealed_field(&st, c.client_id, parse_id(&id)?, "payload").await?.ok_or_else(ApiError::not_found)?;
    Ok(([(header::CONTENT_TYPE, "application/xml; charset=UTF-8")], x).into_response())
}

async fn tdd(
    State(st): State<AppState>,
    c: Caller,
    Path(id): Path<String>,
    Params(q): Params<PartQuery>,
) -> ApiResult<Response> {
    c.require("documents:read")?;
    let field = match q.part.as_deref() {
        None | Some("current") => "tdd",
        Some("withdraw") => "tdd_withdraw",
        Some(_) => return Err(ApiError::bad_request("part must be current or withdraw")),
    };
    let x = sealed_field(&st, c.client_id, parse_id(&id)?, field)
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", "no Tax Data Document yet"))?;
    Ok(([(header::CONTENT_TYPE, "application/xml; charset=UTF-8")], x).into_response())
}

async fn evidence(
    State(st): State<AppState>,
    c: Caller,
    Path(id): Path<String>,
    Params(q): Params<PartQuery>,
) -> ApiResult<Response> {
    c.require("documents:read")?;
    let id = parse_id(&id)?;
    match q.part.as_deref() {
        None | Some("document") => {
            let x = sealed_field(&st, c.client_id, id, "receipt")
                .await?
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", "no delivery receipt yet"))?;
            Ok(([(header::CONTENT_TYPE, "application/soap+xml; charset=UTF-8")], x).into_response())
        }
        Some("tdd") => {
            let x = sealed_field(&st, c.client_id, id, "tdd_receipt")
                .await?
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", "no Tax Data Document receipt yet"))?;
            Ok(([(header::CONTENT_TYPE, "application/soap+xml; charset=UTF-8")], x).into_response())
        }
        Some("tdd_withdraw") => {
            let x = sealed_field(&st, c.client_id, id, "tdd_withdraw_receipt").await?.ok_or_else(|| {
                ApiError::new(StatusCode::NOT_FOUND, "not_found", "no Withdraw Tax Data Document receipt yet")
            })?;
            Ok(([(header::CONTENT_TYPE, "application/soap+xml; charset=UTF-8")], x).into_response())
        }
        Some("all") => {
            use base64::Engine;
            let b64 = |v: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(v);
            #[allow(clippy::type_complexity)]
            let row: Option<(
                Option<String>,
                Option<Value>,
                Option<Vec<u8>>,
                Option<Vec<u8>>,
                Option<String>,
                Option<Value>,
                Option<Vec<u8>>,
                Option<Vec<u8>>,
                Option<String>,
                Option<Value>,
                Option<Vec<u8>>,
                Option<i32>,
                Option<String>,
                Option<String>,
            )> = sqlx::query_as(concat!(
                "SELECT as4_message_id, sent_ref_digests, receipt, ",
                unless_large!("tdd"),
                ", tdd_as4_message_id, tdd_ref_digests, tdd_receipt, ",
                unless_large!("tdd_withdraw"),
                ", tdd_withdraw_as4_message_id, tdd_withdraw_ref_digests, tdd_withdraw_receipt, envelope_bytes,
                        tdd_instance_id, tdd_withdraw_instance_id
                   FROM documents WHERE id = $1 AND client_id = $2"
            ))
            .bind(id)
            .bind(c.client_id)
            .fetch_optional(&st.db)
            .await?;
            let (
                as4_message_id,
                sent_ref_digests,
                receipt,
                tdd,
                tdd_as4_message_id,
                tdd_ref_digests,
                tdd_receipt,
                tdd_withdraw,
                tdd_withdraw_as4_message_id,
                tdd_withdraw_ref_digests,
                tdd_withdraw_receipt,
                bytes,
                tdd_id,
                tdd_withdraw_id,
            ) = row.ok_or_else(ApiError::not_found)?;
            let _room = room(&st, id, bytes).await?;
            let open = async |field: &str, instance: Option<&str>, s: Option<Vec<u8>>| -> ApiResult<Option<String>> {
                match s {
                    Some(s) => match st
                        .blobs
                        .get(
                            &st.vault,
                            &format!("doc:{id}:{field}"),
                            &blob::whole(&st.db, id, field, instance, &s).await?,
                        )
                        .await
                    {
                        Ok(bytes) => Ok(Some(b64(bytes))),
                        Err(crate::blob::BlobError::Unavailable(e)) => {
                            tracing::warn!(error = %e, "document store unavailable");
                            Err(ApiError::new(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "storage_unavailable",
                                "the document store is unavailable; retry later",
                            ))
                        }
                        Err(e) => Err(ApiError::internal(e)),
                    },
                    None => Ok(None),
                }
            };
            let attempts = crate::archive::load_tdd_attempts(&st, &st.db, id).await.map_err(ApiError::internal)?;
            Ok(Json(json!({
                "id": id,
                "as4_message_id": as4_message_id,
                "sent_ref_digests": sent_ref_digests,
                "receipt_base64": open("receipt", None, receipt).await?,
                "tdd_base64": open("tdd", tdd_id.as_deref(), tdd).await?,
                "tdd_as4_message_id": tdd_as4_message_id,
                "tdd_ref_digests": tdd_ref_digests,
                "tdd_receipt_base64": open("tdd_receipt", None, tdd_receipt).await?,
                "tdd_withdraw_base64": open("tdd_withdraw", tdd_withdraw_id.as_deref(), tdd_withdraw).await?,
                "tdd_withdraw_as4_message_id": tdd_withdraw_as4_message_id,
                "tdd_withdraw_ref_digests": tdd_withdraw_ref_digests,
                "tdd_withdraw_receipt_base64": open("tdd_withdraw_receipt", None, tdd_withdraw_receipt).await?,
                "tdd_attempts": attempts,
                "earlier_transmissions": crate::archive::earlier_transmissions(&st, &st.db, id).await?,
            }))
            .into_response())
        }
        Some(_) => Err(ApiError::bad_request("part must be document, tdd, tdd_withdraw or all")),
    }
}

/// The client confirms it has taken an inbound document; the MLS then says "AP" (delivered with confirmation).
/// A legal statement to the sender, so it needs the write scope, and only a valid document can be accepted.
async fn acknowledge(State(st): State<AppState>, c: Caller, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    c.require("documents:write")?;
    let id = parse_id(&id)?;
    let state: Option<(String,)> =
        sqlx::query_as("SELECT state FROM documents WHERE id = $1 AND client_id = $2 AND direction = 'inbound'")
            .bind(id)
            .bind(c.client_id)
            .fetch_optional(&st.db)
            .await?;
    match state {
        None => return Err(ApiError::not_found()),
        Some((s,)) if s != "validated" => {
            return Err(ApiError::conflict(format!("a {s} document cannot be acknowledged")));
        }
        Some(_) => {}
    }
    sqlx::query(
        "UPDATE documents SET acknowledged_at = COALESCE(acknowledged_at, now()) WHERE id = $1 AND client_id = $2",
    )
    .bind(id)
    .bind(c.client_id)
    .execute(&st.db)
    .await?;
    // Send the pending MLS now rather than at its grace deadline (only if not yet dispatched).
    sqlx::query(concat!(
        "UPDATE jobs SET run_at = now()
          WHERE kind = 'mls' AND ref_id = $1 AND attempts = 0 AND woken = 0
            AND NOT EXISTS (SELECT 1 FROM documents d WHERE d.id = $1 AND d.mls_outcome IS NOT NULL) AND ",
        crate::jobs::open_job!()
    ))
    .bind(id)
    .execute(&st.db)
    .await?;
    st.wake.notify_one();
    Ok(Json(pipeline::view(&st, c.client_id, id, false).await?))
}

#[derive(Deserialize)]
struct Cancellation {
    reason: String,
}

/// Has the tax authority cancel a document it validated, or gives up one that did not reach its receiver and takes back its
/// report.
async fn cancel(
    State(st): State<AppState>,
    c: Caller,
    Path(id): Path<String>,
    JsonBody(b): JsonBody<Cancellation>,
) -> ApiResult<Response> {
    c.require("documents:write")?;
    let (id, reason) = (parse_id(&id)?, b.reason.trim());
    if !(1..=300).contains(&reason.chars().count()) || reason.chars().any(char::is_control) {
        return Err(ApiError::bad_request("reason is required: 1 to 300 characters, no control characters"));
    }
    if !pipeline::cancel(&st, c.client_id, id, reason, &c.actor()).await? {
        crate::myinvois::request_cancel(&st, c.client_id, id, reason, &c.actor()).await?;
    }
    Ok((StatusCode::ACCEPTED, Json(pipeline::view(&st, c.client_id, id, false).await?)).into_response())
}

/// Sends a document again that could not be delivered, or its report.
async fn retry(State(st): State<AppState>, c: Caller, Path(id): Path<String>) -> ApiResult<Response> {
    c.require("documents:write")?;
    let id = parse_id(&id)?;
    pipeline::retry_for(&st, c.client_id, id, &c.actor()).await?;
    Ok((StatusCode::ACCEPTED, Json(pipeline::view(&st, c.client_id, id, false).await?)).into_response())
}

#[derive(Deserialize)]
pub struct NewParticipant {
    pub(crate) identifier: String,
    pub(crate) name: String,
    pub(crate) country: Option<String>,
    pub(crate) specifications: Option<Vec<String>>,
    /// Malaysia: `TIN[:registration number]`, or `exempt`.
    pub(crate) tax_id: Option<String>,
    pub(crate) end_user: Option<EndUser>,
    /// Whether its name and country are published (`directory`); by default what its country asks for.
    pub(crate) directory: Option<bool>,
}

/// (`status_detail`: why the operator has removed it, if so, then how that goes.)
pub(crate) const PARTICIPANT_COLUMNS: &str = "id, value, name, country, status, nullif(concat_ws('; ', removed_why, status_detail), ''), created_at, specifications, tax_id, end_user_items, checked_at, check_due, directory";
pub(crate) type ParticipantRow = (
    Uuid,
    String,
    String,
    String,
    String,
    Option<String>,
    time::OffsetDateTime,
    Vec<String>,
    Option<String>,
    Vec<String>,
    Option<time::OffsetDateTime>,
    Option<time::OffsetDateTime>,
    bool,
);

pub(crate) fn participant_json(r: &ParticipantRow) -> Value {
    // A sandbox participant is usable at once, as a registered one is (status_detail says it is never published).
    let status = if r.4 == "sandbox" { "registered" } else { r.4.as_str() };
    let mut v = json!({ "id": r.0, "identifier": r.1, "name": r.2, "country": r.3, "specifications": r.7, "directory": r.12, "status": status, "status_detail": r.5, "created_at": crate::rfc3339(r.6),
                        "end_user_status": crate::end_user::status(&r.9, r.10, r.11) });
    if let Some(tax_id) = &r.8 {
        v["tax_id"] = json!(tax_id);
    }
    v
}

async fn add_participant(
    State(st): State<AppState>,
    c: Caller,
    JsonBody(p): JsonBody<NewParticipant>,
) -> ApiResult<Response> {
    c.require("participants:write")?;
    let v = create_participant(&st, c.client_id, c.sandbox, p, None, &c.actor()).await?;
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

/// The specifications of a new participant: PINT AE for a UAE one, and nothing else; for one of another scheme
/// those it asks for, of the ones this service exchanges.
fn participant_specifications(
    st: &AppState,
    value: &str,
    country: Option<&str>,
    asked: Option<Vec<String>>,
) -> ApiResult<Vec<String>> {
    let enabled = &st.cfg.specifications;
    if ubl::valid_uae_participant(value) && enabled.contains(&&spec::PINT_AE) {
        if asked.is_some_and(|names| names != [spec::PINT_AE.name]) {
            return Err(ApiError::bad_request("a UAE participant (0235) exchanges pint-ae only"));
        }
        return Ok(vec![spec::PINT_AE.name.into()]);
    }
    let others: Vec<&str> = enabled.iter().filter(|s| !s.is_uae()).map(|s| s.name).collect();
    if others.is_empty() {
        return Err(ApiError::bad_request(
            "identifier must be 0235:<10-digit TIN starting with 1> (the UAE TIN scheme, Peppol code list 9.8)",
        ));
    }
    if !ubl::valid_foreign_participant(value) {
        return Err(ApiError::bad_request(
            "identifier must be a Peppol participant this service takes: <scheme>:<value>, for the UAE 0235:<10-digit TIN starting with 1> (when it exchanges pint-ae)",
        ));
    }
    let (scheme, number) = value.split_once(':').unwrap_or_default();
    crate::identifiers::check(scheme, number)
        .map_err(|expected| ApiError::bad_request(format!("identifier: scheme {scheme} is for {expected}")))?;
    let preset = country.and_then(|c| crate::country::of(&c.to_ascii_uppercase()));
    if let Some(c) = preset.filter(|c| c.only && !c.schemes.contains(&scheme)) {
        let schemes = c.schemes.join(" or ");
        return Err(ApiError::bad_request(format!("a participant in {} is identified by scheme {schemes}", c.name)));
    }
    // Left out: its country's, of those exchanged here.
    let asked = asked.unwrap_or_else(|| {
        let names = preset.map_or(&[][..], |c| c.specifications);
        names.iter().filter(|n| others.contains(n)).map(|n| n.to_string()).collect()
    });
    let asked = spec::parse_list(asked.iter().map(String::as_str))
        .map_err(|e| ApiError::bad_request(format!("specifications: {e}")))?;
    if let Some(s) = asked.iter().find(|s| !others.contains(&s.name)) {
        let others = others.join(", ");
        return Err(ApiError::bad_request(format!("specifications: {} is not one of {others}", s.name)));
    }
    // A country's own specification is for its participants, who exchange no other.
    let own = corner5::of(value).and_then(|a| a.specification);
    let foreign = |name: &str| corner5::AUTHORITIES.iter().any(|a| a.specification == Some(name));
    if let Some(s) = asked.iter().find(|s| own.map_or(foreign(s.name), |own| own != s.name)) {
        let what = own.map_or(format!("not {}", s.name), |own| format!("{own} only"));
        return Err(ApiError::bad_request(format!(
            "specifications: a participant of scheme {scheme} exchanges {what}"
        )));
    }
    Ok(asked.iter().map(|s| s.name.into()).collect())
}

/// For which taxpayer the authority gets a participant's documents from us, where it takes them from the service
/// provider: a duty that nobody mentioned would be missed.
pub(crate) fn tax_id(
    st: &AppState,
    identifier: &str,
    country: &str,
    specifications: &[String],
    sandbox: bool,
    given: Option<&str>,
) -> ApiResult<Option<String>> {
    use crate::myinvois::{EXEMPT, valid_tax_id};
    let has = |name: &str| specifications.iter().any(|s| s == name);
    let (authority, connected, what) = match country {
        "MY" if has("pint-my") => (
            "MyInvois",
            st.cfg.myinvois.is_some(),
            "the participant's TIN at Malaysia's tax authority (TIN, or TIN:registration number), or `exempt` when its documents need no validation by MyInvois or get it elsewhere",
        ),
        "SG" if has("pint-sg") => (
            "IRAS",
            st.cfg.iras.is_some(),
            "the participant's GST registration number, or `exempt` when IRAS asks for no data of its sales or gets it elsewhere",
        ),
        _ if given.is_none() => return Ok(None),
        _ => {
            return Err(ApiError::bad_request(
                "tax_id is for a participant in Malaysia with pint-my or in Singapore with pint-sg",
            ));
        }
    };
    match given.map(str::trim) {
        None if !sandbox => Err(ApiError::bad_request(format!("tax_id is required: {what}"))),
        None => Ok(None),
        Some(t) if !valid_tax_id(t) => Err(ApiError::bad_request(format!("tax_id is {what}"))),
        Some(t) if t != EXEMPT && !sandbox && !connected => Err(ApiError::bad_request(format!(
            "tax_id: this service is not connected to {authority}; only `exempt` can be served"
        ))),
        Some(t) if t != EXEMPT && country == "SG" && !identifier.starts_with("0195:") => {
            Err(ApiError::bad_request("tax_id: IRAS knows a seller by its UEN (identifier 0195:SGUEN…)"))
        }
        Some(t) => Ok(Some(t.to_string())),
    }
}

/// Whether a participant's name and country are published: when it was asked for, or its country's Peppol authority wants it.
pub(crate) fn listed(identifier: &str, country: &str, asked: Option<bool>) -> ApiResult<bool> {
    let wanted = crate::country::wants_card(country, identifier);
    match asked.unwrap_or(wanted) {
        true if crate::national_smp::has(identifier) => Err(ApiError::bad_request(format!(
            "directory: {identifier} is published by its country's SMP, and so is its business card"
        ))),
        false if wanted => Err(ApiError::bad_request(format!(
            "directory: {country} wants {identifier} in the Peppol Directory; only the operator can leave it out"
        ))),
        listed => Ok(listed),
    }
}

/// A participant claim (`POST /v1/participants`, and a partner's for its client): unverified until the operator
/// verifies it; a sandbox account's participant is usable at once and never published. `evidence` is sealed. The claim
/// is audited in the same transaction. `actor`: whose key it was, as the audit log names it.
pub(crate) async fn create_participant(
    st: &AppState,
    client: Uuid,
    sandbox: bool,
    p: NewParticipant,
    evidence: Option<&Value>,
    actor: &str,
) -> ApiResult<Value> {
    let value = p.identifier.trim().to_string();
    let foreign = !ubl::is_uae(&value);
    // An operator outside the UAE has its own country's companies as clients, unless they say otherwise.
    let country = p.country.or_else(|| (foreign && st.cfg.country != "AE").then(|| st.cfg.country.clone()));
    let specifications = participant_specifications(st, &value, country.as_deref(), p.specifications)?;
    if st.cfg.stage == Stage::Production
        && !sandbox
        && let Some(a) = corner5::of(&value).filter(|a| !st.cfg.reports_to(a))
    {
        return Err(ApiError::bad_request(format!(
            "this service does not report to the {} yet, as {value}'s documents require",
            a.name
        )));
    }
    let name = p.name.trim();
    if name.is_empty() || name.len() > 300 || name.chars().any(char::is_control) {
        return Err(ApiError::bad_request("name is required: 1 to 300 bytes, no control characters"));
    }
    if foreign && country.is_none() {
        return Err(ApiError::bad_request("country is required for a participant of another scheme than 0235"));
    }
    let country = country.unwrap_or_else(|| "AE".into()).to_ascii_uppercase();
    if foreign && country == "AE" {
        return Err(ApiError::bad_request("a participant in the UAE is identified by its TIN (scheme 0235)"));
    }
    if country.len() != 2
        || !country.bytes().all(|b| b.is_ascii_uppercase())
        || foreign && !crate::pint::codes::iso_country(&country)
    {
        return Err(ApiError::bad_request("country must be an ISO 3166-1 alpha-2 code"));
    }
    let tax_id = tax_id(st, &value, &country, &specifications, sandbox, p.tax_id.as_deref())?;
    let directory = listed(&value, &country, p.directory)?;
    // Somebody else's verified participant: refused at once (unverified claims and sandbox participants do not
    // block anyone; a sandbox account may use any TIN).
    let taken: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM participants WHERE lower(value) = lower($1) AND status NOT IN ('deleted', 'unverified', 'sandbox')",
    )
    .bind(&value)
    .fetch_optional(&st.db)
    .await?;
    if taken.is_some() && !sandbox {
        return Err(ApiError::conflict(format!("{value} is already registered with this access point")));
    }
    // A claim on a TIN is not proof of owning it: the operator verifies it (EmaraTax, documents) and runs
    // `fiscenvo-asp participant-verify`; until then it cannot send, receive or be registered in the SML. An
    // account may have at most MAX_UNVERIFIED_CLAIMS waiting (and as many sandbox participants).
    let (status, detail) = match sandbox {
        true => ("sandbox", Some("sandbox: usable at once, never published to the SMP or the SML")),
        false => ("unverified", None),
    };
    let id = Uuid::new_v4();
    let sealed = evidence.map(|e| st.vault.seal(&format!("participant:{id}:evidence"), e.to_string().as_bytes()));
    let mut tx = st.db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO participants (id, client_id, scheme, value, name, country, status, status_detail, evidence, specifications, tax_id, directory)
         SELECT $1, $2, split_part($3, ':', 1), $3, $4, $5, $6, $7, $8, $10, $11, $12
          WHERE (SELECT count(*) FROM participants WHERE client_id = $2 AND status = $6) < $9",
    )
    .bind(id)
    .bind(client)
    .bind(&value)
    .bind(name)
    .bind(&country)
    .bind(status)
    .bind(detail)
    .bind(sealed)
    .bind(MAX_UNVERIFIED_CLAIMS)
    .bind(&specifications)
    .bind(tax_id)
    .bind(directory)
    .execute(&mut *tx)
    .await;
    match inserted {
        Ok(r) if r.rows_affected() == 0 => {
            return Err(ApiError::conflict(format!(
                "this account already has {MAX_UNVERIFIED_CLAIMS} {status} participants; delete some (or have them verified) first"
            )));
        }
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(ApiError::conflict(format!("{value} is already a participant of this account")));
        }
        Err(e) => return Err(e.into()),
    }
    let detail = json!({ "identifier": value, "evidence": evidence.is_some() });
    crate::partner::audit(&mut tx, actor, None, Some(client), "participant.submit", &id.to_string(), detail).await?;
    if let Some(end_user) = &p.end_user {
        crate::end_user::change_in(&mut tx, st, id, Some(client), end_user, actor).await?;
    }
    crate::audit::commit(tx, st).await?;
    one_participant(st, client, id).await
}

async fn one_participant(st: &AppState, client: Uuid, id: Uuid) -> ApiResult<Value> {
    let row: Option<ParticipantRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PARTICIPANT_COLUMNS} FROM participants WHERE id = $1 AND client_id = $2"
    )))
    .bind(id)
    .bind(client)
    .fetch_optional(&st.db)
    .await?;
    Ok(participant_json(&row.ok_or_else(ApiError::not_found)?))
}

async fn participants(State(st): State<AppState>, c: Caller) -> ApiResult<Json<Value>> {
    c.require("participants:read")?;
    let rows: Vec<ParticipantRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PARTICIPANT_COLUMNS} FROM participants WHERE client_id = $1 AND status <> 'deleted' ORDER BY created_at"
    )))
    .bind(c.client_id)
    .fetch_all(&st.db)
    .await?;
    Ok(Json(json!({ "items": rows.iter().map(participant_json).collect::<Vec<_>>() })))
}

async fn participant(State(st): State<AppState>, c: Caller, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    c.require("participants:read")?;
    Ok(Json(one_participant(&st, c.client_id, parse_id(&id)?).await?))
}

async fn end_user(State(st): State<AppState>, c: Caller, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    c.require("participants:read")?;
    Ok(Json(crate::end_user::view(&st, c.client_id, parse_id(&id)?).await?))
}

async fn change_end_user(
    State(st): State<AppState>,
    c: Caller,
    Path(id): Path<String>,
    JsonBody(u): JsonBody<EndUser>,
) -> ApiResult<Json<Value>> {
    c.require("participants:write")?;
    Ok(Json(change_end_user_of(&st, c.client_id, parse_id(&id)?, &u, &c.actor()).await?))
}

/// By the client itself or by its partner; answers with the participant.
pub(crate) async fn change_end_user_of(
    st: &AppState,
    client: Uuid,
    participant: Uuid,
    given: &EndUser,
    actor: &str,
) -> ApiResult<Value> {
    let mut tx = st.db.begin().await?;
    crate::end_user::change_in(&mut tx, st, participant, Some(client), given, actor).await?;
    crate::audit::commit(tx, st).await?;
    one_participant(st, client, participant).await
}

async fn remove_participant(State(st): State<AppState>, c: Caller, Path(id): Path<String>) -> ApiResult<StatusCode> {
    c.require("participants:write")?;
    let (id, mut tx) = (parse_id(&id)?, st.db.begin().await?);
    let removed = remove_participant_in(&mut tx, Some(c.client_id), id).await?;
    let (client, value, answer) = removed.ok_or_else(ApiError::not_found)?;
    let (target, detail) = (id.to_string(), json!({ "identifier": value }));
    crate::partner::audit(&mut tx, &c.actor(), None, Some(client), "participant.remove", &target, detail).await?;
    crate::audit::commit(tx, &st).await?;
    st.wake.notify_one();
    Ok(answer)
}

/// Removes a participant for its client or that one's partner (None: the operator does it). Its account, its identifier
/// and the answer: gone, or being deregistered. None when there is no such participant, or no longer.
pub(crate) async fn remove_participant_in(
    conn: &mut sqlx::PgConnection,
    client: Option<Uuid>,
    id: Uuid,
) -> Result<Option<(Uuid, String, StatusCode)>, sqlx::Error> {
    // A claim never verified (or a sandbox participant) was never in the SML: gone at once. Anything else is
    // deregistered once, its job queued in the same transaction (a participant left `deleting` without one would
    // never be deregistered).
    let was: Option<(Uuid, String, String)> = sqlx::query_as(
        "SELECT client_id, value, status FROM participants
          WHERE id = $1 AND ($2::uuid IS NULL OR client_id = $2) AND status NOT IN ('deleted', 'deleting') FOR UPDATE",
    )
    .bind(id)
    .bind(client)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((account, value, was)) = was else { return Ok(None) };
    let (to, answer) = match was.as_str() {
        "unverified" | "sandbox" => ("deleted", StatusCode::NO_CONTENT),
        _ => ("deleting", StatusCode::ACCEPTED),
    };
    sqlx::query("UPDATE participants SET status = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(to)
        .execute(&mut *conn)
        .await?;
    if to == "deleting" {
        pipeline::enqueue_in(conn, pipeline::JOB_SMP_DELETE, id, 0).await?;
    }
    pipeline::tell_directory_in(conn, id).await?;
    Ok(Some((account, value, answer)))
}

#[derive(Deserialize)]
struct LookupQuery {
    participant: String,
    document: Option<String>,
    specification: Option<String>,
}

/// Can this receiver get an invoice (or credit note, self-billed or not) of a specification this service exchanges
/// (the first of PEPPOL_SPECIFICATIONS: PINT AE) over Peppol? With the SMP the
/// SML names, every document type the receiver registered, and the access point's certificate.
async fn lookup(State(st): State<AppState>, c: Caller, Params(q): Params<LookupQuery>) -> ApiResult<Json<Value>> {
    use crate::transport::{SendError, registrations};
    c.require("participants:read")?;
    let participant = q.participant.trim();
    if participant.is_empty() || participant.len() > 200 {
        return Err(ApiError::bad_request("participant is scheme:value, at most 200 bytes"));
    }
    let p = Id::participant(participant);
    let (kind, self_billed) = match q.document.as_deref().unwrap_or("invoice") {
        "invoice" => (ubl::Kind::Invoice, false),
        "credit_note" => (ubl::Kind::CreditNote, false),
        "self_billing_invoice" => (ubl::Kind::Invoice, true),
        "self_billing_credit_note" => (ubl::Kind::CreditNote, true),
        _ => {
            return Err(ApiError::bad_request(
                "document is invoice, credit_note, self_billing_invoice or self_billing_credit_note",
            ));
        }
    };
    let enabled = &st.cfg.specifications;
    let spec = match q.specification.as_deref() {
        None => enabled[0],
        Some(name) => enabled.iter().find(|s| s.name == name).ok_or_else(|| {
            let names = enabled.iter().map(|s| s.name).collect::<Vec<_>>().join(", ");
            ApiError::bad_request(format!("specification is one of {names}"))
        })?,
    };
    let (doctype, process) = spec
        .document_type(kind, self_billed)
        .ok_or_else(|| ApiError::bad_request(format!("{} has no such document", spec.name)))?;
    if c.sandbox {
        let mut v = crate::sandbox::lookup(&p.value);
        v["document_type"] = json!(doctype.uri());
        return Ok(Json(v));
    }
    // The verdict a sending job would reach: the endpoint, and its certificate valid and trusted.
    let mut v = match crate::transport::resolve(&st, &p, &doctype, &process).await {
        Ok(ep) => {
            let (from, to) = ep.cert.validity();
            let at = |t: u64| time::OffsetDateTime::from_unix_timestamp(t as i64).ok().map(crate::rfc3339);
            json!({ "participant": p.value, "reachable": true, "endpoint": ep.url, "access_point": ep.cert.common_name(),
                    "certificate": { "subject": ep.cert.subject(), "issuer": ep.cert.issuer(),
                                     "serial": ep.cert.serial_decimal(), "not_before": at(from), "not_after": at(to) } })
        }
        // A certificate that has lapsed too: documents wait for a new one, and the client hears why.
        Err(
            SendError::Permanent(m) | SendError::Unregistered(m) | SendError::Unsupported(m) | SendError::Lapsed(m),
        ) => {
            json!({ "participant": p.value, "reachable": false, "reason": m })
        }
        Err(e) => {
            // The detail (resolver addresses, upstream errors) stays in our log.
            tracing::warn!(error = %e, participant = %p.value, "lookup");
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "lookup_failed",
                "the Peppol directory, the receiver's SMP or a revocation service did not answer; retry later",
            ));
        }
    };
    v["document_type"] = json!(doctype.uri());
    // Extra detail, not the verdict: an SMP down meanwhile (the verdict may come from the cache) leaves it out.
    if matches!(st.lookup.as_ref(), crate::transport::Lookup::Sml { .. })
        && let Ok((smp, types)) = registrations(&st, &p).await
    {
        v["smp"] = json!(smp);
        v["document_types"] = json!(types.iter().map(Id::uri).collect::<Vec<_>>());
    }
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct Webhook {
    url: String,
}

/// Sets the webhook URL and returns a new signing secret (shown once).
async fn set_webhook(State(st): State<AppState>, c: Caller, JsonBody(w): JsonBody<Webhook>) -> ApiResult<Json<Value>> {
    c.require("webhooks:write")?;
    // The URL as checked (parsed and normalised) is what is stored and called, never the raw text.
    let url = crate::webhooks::check_url(&w.url, st.cfg.allow_private_network).map_err(ApiError::bad_request)?;
    let secret = format!("whsec_{}", crate::crypto::hex(&crate::crypto::random_bytes::<32>()));
    let sealed = st.vault.seal(&format!("client:{}:webhook", c.client_id), secret.as_bytes());
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE clients SET webhook_url = $2, webhook_secret = $3 WHERE id = $1")
        .bind(c.client_id)
        .bind(&url)
        .bind(sealed)
        .execute(&mut *tx)
        .await?;
    let host = crate::webhooks::host(&url);
    crate::partner::audit(&mut tx, &c.actor(), None, Some(c.client_id), "webhook.set", host, json!({})).await?;
    crate::audit::commit(tx, &st).await?;
    Ok(Json(json!({ "url": url, "secret": secret })))
}

async fn delete_webhook(State(st): State<AppState>, c: Caller) -> ApiResult<StatusCode> {
    c.require("webhooks:write")?;
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE clients SET webhook_url = NULL, webhook_secret = NULL WHERE id = $1")
        .bind(c.client_id)
        .execute(&mut *tx)
        .await?;
    crate::partner::audit(&mut tx, &c.actor(), None, Some(c.client_id), "webhook.delete", "", json!({})).await?;
    crate::audit::commit(tx, &st).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(crate) struct UsageQuery {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) period: Option<String>,
}

/// GET /v1/usage: the account's documents per day, week (from Monday) or month, by the day we received them
/// (UTC; `to` exclusive, at most 366 days, as the archive export). Refused submissions are kept 30 days only, so
/// older periods count fewer of them.
async fn usage(State(st): State<AppState>, c: Caller, Params(q): Params<UsageQuery>) -> ApiResult<Json<Value>> {
    c.require("documents:read")?;
    Ok(Json(usage_of(&st, c.client_id, &q).await?))
}

/// The `from`/`to` of a usage query: dates, `to` exclusive, at most 366 days apart.
pub(crate) fn usage_range(from: &str, to: &str) -> ApiResult<(time::OffsetDateTime, time::OffsetDateTime)> {
    let (from, to) = (crate::archive::date(from)?, crate::archive::date(to)?);
    if to <= from || to - from > time::Duration::days(366) {
        return Err(ApiError::bad_request("the range must be positive and at most 366 days"));
    }
    Ok((from, to))
}

/// One account's usage (`GET /v1/usage`, and a partner's for its client).
pub(crate) async fn usage_of(st: &AppState, client: Uuid, q: &UsageQuery) -> ApiResult<Value> {
    let (from, to) = usage_range(&q.from, &q.to)?;
    let period = q.period.as_deref().unwrap_or("month");
    if !["day", "week", "month"].contains(&period) {
        return Err(ApiError::bad_request("period is day, week or month"));
    }
    let rows: Vec<(String, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT to_char(date_trunc($4, created_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD'),
                count(*) FILTER (WHERE direction = 'outbound' AND state <> 'rejected'),
                count(*) FILTER (WHERE direction = 'outbound' AND state = 'rejected'),
                count(*) FILTER (WHERE direction = 'inbound' AND state <> 'rejected'),
                count(*) FILTER (WHERE direction = 'inbound' AND state = 'rejected')
           FROM documents WHERE client_id = $1 AND created_at >= $2 AND created_at < $3 GROUP BY 1 ORDER BY 1",
    )
    .bind(client)
    .bind(from)
    .bind(to)
    .bind(period)
    .fetch_all(&st.read_db)
    .await?;
    let counts = |o: i64, or: i64, i: i64, ir: i64| json!({ "outbound": o, "outbound_rejected": or, "inbound": i, "inbound_rejected": ir });
    let mut total = [0i64; 4];
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(start, o, or, i, ir)| {
            for (t, n) in total.iter_mut().zip([o, or, i, ir]) {
                *t += n;
            }
            let mut v = counts(o, or, i, ir);
            v["period_start"] = json!(start);
            v
        })
        .collect();
    Ok(json!({ "from": q.from, "to": q.to, "period": period, "items": items,
               "total": counts(total[0], total[1], total[2], total[3]) }))
}

/// Test deliveries per account per minute: each holds a request slot for up to the receiver's timeout.
const WEBHOOK_TESTS_PER_MINUTE: u32 = 5;

/// One signed `webhook.test` delivery to the account's webhook, now. Recorded in the delivery history; not
/// retried.
async fn test_webhook(State(st): State<AppState>, c: Caller) -> ApiResult<Json<Value>> {
    c.require("webhooks:write")?;
    if !crate::limits::allow(&st, &format!("webhook-test:{}", c.client_id), WEBHOOK_TESTS_PER_MINUTE).await? {
        crate::metrics::inc(&st.metrics.rate_limited);
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!("at most {WEBHOOK_TESTS_PER_MINUTE} webhook tests a minute; retry in a minute"),
        ));
    }
    let id = crate::webhooks::store_test(&st, c.client_id)
        .await?
        .ok_or_else(|| ApiError::conflict("no webhook is set (PUT /v1/webhook)"))?;
    let started = std::time::Instant::now();
    let outcome = crate::webhooks::deliver(&st, id).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    // What the attempt recorded, not the delivery's own error text (which may be about our database).
    let (attempts, error): (i32, Option<String>) =
        sqlx::query_as("SELECT attempts, last_error FROM webhook_events WHERE id = $1 AND client_id = $2")
            .bind(id)
            .bind(c.client_id)
            .fetch_one(&st.db)
            .await?;
    if attempts == 0 {
        return Err(match outcome {
            Err(e) => ApiError::internal(e),
            Ok(()) => ApiError::conflict("the webhook was removed meanwhile"),
        });
    }
    Ok(Json(json!({ "id": id, "delivered": outcome.is_ok(), "error": error, "elapsed_ms": elapsed_ms })))
}

#[derive(Deserialize)]
struct DeliveriesQuery {
    before: Option<String>,
    before_id: Option<String>,
    limit: Option<i64>,
}

/// The account's webhook events, newest first, with their delivery: `delivered`, `pending` (with the next
/// attempt's time) or `failed` (attempts exhausted, or the webhook was removed). Kept RETENTION_OPERATIONAL_DAYS.
/// An event's `data` (document ids, states, parties) only for a key that may read documents.
async fn deliveries(
    State(st): State<AppState>,
    c: Caller,
    Params(q): Params<DeliveriesQuery>,
) -> ApiResult<Json<Value>> {
    c.require("webhooks:write")?;
    let with_data = c.require("documents:read").is_ok();
    let (before, before_id) = cursor(q.before.as_deref(), q.before_id.as_deref())?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    #[allow(clippy::type_complexity)]
    let rows: Vec<(Uuid, String, Vec<u8>, time::OffsetDateTime, Option<time::OffsetDateTime>, i32, Option<String>, Option<time::OffsetDateTime>)> =
        sqlx::query_as(concat!(
            "SELECT e.id, e.event, e.payload, e.created_at, e.delivered_at, e.attempts, e.last_error,
                    (SELECT min(run_at) FROM jobs
                      WHERE ref_id = e.id AND kind = 'webhook' AND ", crate::jobs::open_job!(), ")
               FROM webhook_events e
              WHERE e.client_id = $1 AND e.partner_id IS NULL AND ($2::timestamptz IS NULL OR ($3::uuid IS NULL AND e.created_at < $2) OR (e.created_at, e.id) < ($2, $3))
              ORDER BY e.created_at DESC, e.id DESC LIMIT $4",
        ))
        .bind(c.client_id)
        .bind(before)
        .bind(before_id)
        .bind(limit)
        .fetch_all(&st.db)
        .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(id, event, payload, created, delivered, attempts, error, next)| {
            let data = with_data
                .then(|| {
                    st.vault
                        .open(&format!("webhook:{id}"), &payload)
                        .ok()
                        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                        .map(|v| v["data"].clone())
                })
                .flatten();
            let status = match (delivered, next) {
                (Some(_), _) => "delivered",
                (None, Some(_)) => "pending",
                (None, None) => "failed",
            };
            json!({ "id": id, "type": event, "created_at": crate::rfc3339(created), "status": status,
                    "attempts": attempts, "delivered_at": delivered.map(crate::rfc3339), "last_error": error,
                    "next_attempt_at": next.filter(|_| delivered.is_none()).map(crate::rfc3339), "data": data })
        })
        .collect();
    let next_before = items.last().map(|v| v["created_at"].clone());
    let next_before_id = items.last().map(|v| v["id"].clone());
    Ok(Json(json!({ "items": items, "next_before": next_before, "next_before_id": next_before_id })))
}

#[cfg(test)]
mod tests {
    #[test]
    fn date_filters_are_the_date_as_written_back() {
        assert_eq!(super::day(Some("2026-01-05"), "d").unwrap().as_deref(), Some("2026-01-05"));
        // A sign the parser takes is not compared as text ('+' sorts before every digit).
        assert_eq!(super::day(Some("+2026-01-05"), "d").unwrap().as_deref(), Some("2026-01-05"));
        for bad in ["-2026-01-05", "2026-1-5", "05/01/2026", "2026-02-30"] {
            assert!(super::day(Some(bad), "d").is_err(), "{bad}");
        }
    }
}
