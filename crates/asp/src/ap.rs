//! The public Peppol side: the AS4 receiving endpoint (`POST /as4`) and the SMP's read API.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use peppol::as4::{self, EbmsError, Limits};
use peppol::cert::Cert;
use peppol::mls;
use peppol::sbdh::{self, Id};
use peppol::smp;

use crate::AppState;
use crate::pipeline::{self, Received};

/// The largest AS4 message: the document, encrypted and in MIME, plus the SOAP envelope.
pub fn max_as4_body(st: &AppState) -> usize {
    st.cfg.max_document_bytes * 2 + 1024 * 1024
}

pub fn as4_router(st: AppState) -> Router {
    let r = Router::new()
        .route("/as4", post(receive))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(tower_http::limit::RequestBodyLimitLayer::new(max_as4_body(&st)));
    crate::limit(r, &st, max_as4_body(&st)).layer(axum::middleware::from_fn(crate::trace::middleware)).with_state(st)
}

fn soap(body: String) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, as4::SOAP_CT)], body).into_response()
}

/// A temporary problem on our side (database, validation service, CRL distribution point): no ebMS verdict,
/// an HTTP 503 the sender retries, and no internal detail.
fn unavailable(what: &str) -> Response {
    tracing::warn!(what, "AS4 message not processed now; the sender will retry");
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "60")], "temporarily unavailable, retry later")
        .into_response()
}

/// An ebMS error answer: signed for an authenticated sender, unsigned (no RSA work) for anyone else.
async fn ebms_error(st: &AppState, ref_to: Option<String>, e: EbmsError, authenticated: bool) -> Response {
    crate::metrics::inc(&st.metrics.as4_inbound_refused);
    tracing::info!(code = e.code, detail = %e.detail, authenticated, "AS4 message refused");
    let domain = st.cfg.message_domain.clone();
    let creds = match st.ap_creds() {
        Ok(c) if authenticated => c,
        _ => return soap(as4::build_unsigned_error(ref_to.as_deref(), &e, &domain)),
    };
    match tokio::task::spawn_blocking(move || as4::build_error(&creds, ref_to.as_deref(), &e, &domain)).await {
        Ok(xml) => soap(xml),
        Err(e) => {
            tracing::error!(error = %e, "building an ebMS error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// How a verified message is answered when it is not simply receipted.
enum Answer {
    Refuse(EbmsError),
    Unavailable(String),
}

async fn receive(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let Ok(creds) = st.ap_creds() else { return unavailable("access point key") };
    let st2 = st.clone();
    let rt = tokio::runtime::Handle::current();
    let limits = Limits { max_payload: st.cfg.max_document_bytes, max_ratio: 1000 };
    let started = std::time::Instant::now();
    // Verification, decryption and parsing are CPU work; the trust check may fetch a CRL (blocking on the
    // runtime from this blocking thread is allowed).
    let result = tokio::task::spawn_blocking(move || {
        let crl_unavailable = std::cell::Cell::new(false);
        // The reason stays in our log; the sender only learns that the certificate is not trusted.
        let trust = |c: &Cert| {
            rt.block_on(crate::transport::trust(&st2, st2.ap_trust.as_ref(), c)).map_err(|e| {
                tracing::info!(reason = %e, subject = %c.subject(), "untrusted AS4 signer");
                crl_unavailable.set(matches!(e, crate::transport::TrustError::Unavailable(_)));
                "the signing certificate is not a trusted Peppol access point certificate".to_string()
            })
        };
        let inbound = as4::receive(&ct, &body, &creds, &trust, limits).map_err(|r| (r, crl_unavailable.get()))?;
        let parsed = std::str::from_utf8(&inbound.sbd)
            .map_err(|_| "the payload is not UTF-8 XML".to_string())
            .and_then(|sbd| sbdh::parse(sbd).map_err(|e| e.0));
        Ok((inbound, parsed))
    })
    .await;
    st.metrics.as4_receive_latency.observe(started.elapsed().as_secs_f64());
    let (inbound, parsed) = match result {
        Ok(Ok(v)) => v,
        Ok(Err((_, true))) => return unavailable("certificate revocation status"),
        Ok(Err((r, false))) => return ebms_error(&st, r.ref_to, r.error, r.authenticated).await,
        Err(e) => {
            tracing::error!(error = %e, "AS4 receive task");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let msg_id = inbound.meta.message_id.clone();
    let outcome = match parsed {
        Ok((h, payload)) => handle(&st, &inbound, &h, &payload).await,
        Err(e) => Err(Answer::Refuse(EbmsError::value_inconsistent(e))),
    };
    match outcome {
        Ok(()) => {
            let Ok(creds) = st.ap_creds() else { return unavailable("access point key") };
            let refs = inbound.signed_references.clone();
            let domain = st.cfg.message_domain.clone();
            match tokio::task::spawn_blocking(move || as4::build_receipt(&creds, &msg_id, &refs, &domain)).await {
                Ok(xml) => soap(xml),
                Err(e) => {
                    tracing::error!(error = %e, "building a receipt");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Err(Answer::Refuse(e)) => ebms_error(&st, Some(msg_id), e, true).await,
        Err(Answer::Unavailable(what)) => unavailable(&what),
    }
}

/// Business checks after the AS4 layer: envelope consistency, duplicates, routing.
async fn handle(st: &AppState, inbound: &as4::Inbound, h: &sbdh::Header, payload: &str) -> Result<(), Answer> {
    let m = &inbound.meta;
    // Peppol AS4 profile §4.6 and CEF 4.2: the ebMS header must say what the SBDH says.
    if !m.original_sender.same_participant(&h.sender) || !m.final_recipient.same_participant(&h.receiver) {
        return Err(Answer::Refuse(EbmsError::value_inconsistent(
            "originalSender/finalRecipient differ from the SBDH sender/receiver",
        )));
    }
    if m.action != h.document_type.uri() || m.service != h.process.value || m.service_type != h.process.scheme {
        return Err(Answer::Refuse(EbmsError::value_inconsistent(
            "Service/Action differ from the SBDH process/document type",
        )));
    }
    let peer = inbound.sender_cert.common_name().unwrap_or_default();
    let refs = pipeline::envelope_digest(h, payload);
    let msg = pipeline::As4Message { message_id: &m.message_id, peer: &peer, refs_sha256: &refs };
    // Duplicate elimination per sending access point and MessageId: the same message again gets the receipt
    // again and is processed once; the same id for other content is refused.
    let db = |e: sqlx::Error| {
        tracing::error!(error = %e, "AS4 duplicate check");
        Answer::Unavailable("storage".into())
    };
    let outcome = match pipeline::seen_before(st, &msg).await.map_err(db)? {
        Some(seen) => seen,
        None => {
            // Cluster-wide: at most PEER_MAX_CONCURRENT messages from one access point being stored at once (the
            // sender retries a 503); counted only for authenticated senders, so nobody uses up another's share.
            let Some(_slot) = peer_slot(st, &peer).await? else {
                return Err(Answer::Unavailable("concurrency quota of the sending access point".into()));
            };
            if h.document_type == mls::document_type() {
                on_mls(st, &msg, h, payload).await?
            } else {
                pipeline::receive(st, h, payload, &msg)
                    .await
                    .map_err(|pipeline::ReceiveError::Unavailable(w)| Answer::Unavailable(w))?
            }
        }
    };
    match outcome {
        Received::Stored | Received::Duplicate => Ok(()),
        Received::NotServiced => Err(Answer::Refuse(EbmsError::not_serviced())),
        Received::Conflict(why) => Err(Answer::Refuse(EbmsError::value_inconsistent(why))),
        // Sandbox accounts only; never for a message from the network.
        Received::OverQuota => Err(Answer::Unavailable("quota".into())),
    }
}

/// A slot for `peer`, held by the caller for the rest of the request; None when the quota is full.
async fn peer_slot(st: &AppState, peer: &str) -> Result<Option<crate::limits::Slot>, Answer> {
    let slot =
        crate::limits::acquire(st, &format!("peer:{peer}"), st.cfg.cluster.peer_max_concurrent, st.cfg.request_timeout)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "AS4 concurrency quota");
                Answer::Unavailable("storage".into())
            })?;
    if slot.is_none() {
        crate::metrics::inc(&st.metrics.quota_refused);
    }
    Ok(slot)
}

/// An MLS addressed to us: about a document we sent (C2 role) or a Tax Data Document (C5's answer). It may
/// change a state only when it comes from the access point the transmission went to (and, for a TDD, from
/// the FTA's corner 5); anything else is receipted and ignored.
async fn on_mls(
    st: &AppState,
    msg: &pipeline::As4Message<'_>,
    h: &sbdh::Header,
    payload: &str,
) -> Result<Received, Answer> {
    if !h.receiver.value.eq_ignore_ascii_case(&format!("0242:{}", st.spid)) {
        return Ok(Received::NotServiced);
    }
    let m = mls::parse(payload).map_err(|e| Answer::Refuse(EbmsError::value_inconsistent(e)))?;
    if !m.receiver_spid.eq_ignore_ascii_case(&st.spid) {
        return Err(Answer::Refuse(EbmsError::value_inconsistent("the MLS is addressed to another service provider")));
    }
    let db = |e: sqlx::Error| {
        tracing::error!(error = %e, "storing an MLS");
        Answer::Unavailable("storage".into())
    };
    let mut tx = st.db.begin().await.map_err(db)?;
    if !pipeline::mark_received(&mut tx, msg, None).await.map_err(db)? {
        drop(tx);
        return Ok(pipeline::seen_before(st, msg).await.map_err(db)?.unwrap_or(Received::Duplicate));
    }
    let found: Option<(uuid::Uuid, bool, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, sbdh_instance_id = $1, peer_ap, tdd_peer_ap FROM documents WHERE (sbdh_instance_id = $1 AND direction = 'outbound') OR tdd_instance_id = $1",
    )
    .bind(&m.reference)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    match found {
        None => tracing::info!(reference = %m.reference, "MLS for an unknown transmission ignored"),
        Some((id, about_document, peer_ap, tdd_peer_ap)) => {
            let expected = if about_document { peer_ap } else { tdd_peer_ap };
            let from_c5 = st.cfg.fta_c5_participant.as_deref().is_some_and(|c| h.sender.value.eq_ignore_ascii_case(c));
            if expected.as_deref() != Some(msg.peer) || (!about_document && !from_c5) {
                tracing::warn!(reference = %m.reference, peer = %msg.peer, sender = %h.sender.value, "MLS from an access point the transmission did not go to; ignored");
            } else {
                let reasons: Vec<String> =
                    m.issues.iter().map(|i| format!("[{}] {}", i.reason, i.description)).collect();
                let detail = format!(
                    "MLS {}{}{}",
                    m.code.as_str(),
                    m.description.as_deref().map(|d| format!(": {d}")).unwrap_or_default(),
                    if reasons.is_empty() { String::new() } else { format!(" ({})", reasons.join("; ")) }
                );
                let (state, fta) = match (about_document, m.code) {
                    (true, mls::Code::Accepted | mls::Code::AcknowledgedOnly) => (Some("delivered"), None),
                    (true, mls::Code::Rejected) => (Some("failed"), None),
                    (false, mls::Code::Accepted | mls::Code::AcknowledgedOnly) => (None, Some("accepted")),
                    (false, mls::Code::Rejected) => (None, Some("rejected")),
                };
                pipeline::transition_in(&mut tx, st, id, state, fta, Some(&detail)).await.map_err(db)?;
                if about_document && m.code == mls::Code::Rejected {
                    sqlx::query("UPDATE documents SET mls_rejected = true WHERE id = $1 AND state = 'failed'")
                        .bind(id)
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                } else if !about_document && m.code == mls::Code::Rejected {
                    sqlx::query(
                        "UPDATE documents SET fta_mls_rejected = true WHERE id = $1 AND fta_state = 'rejected'",
                    )
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
                }
            }
        }
    }
    crate::peppol_reporting::record_rx_in(&mut tx, msg.peer, h).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    st.wake.notify_one();
    Ok(Received::Stored)
}

/// Document types every participant of ours is registered for.
pub fn registered_doctypes() -> Vec<(Id, Id)> {
    let billing = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let selfbilling = Id::new("cenbii-procid-ubl", "urn:peppol:bis:selfbilling");
    let w = |root: &str, local: &str, cust: &str| {
        Id::new(smp::WILDCARD, &format!("urn:oasis:names:specification:ubl:schema:xsd:{root}::{local}##{cust}*::2.1"))
    };
    vec![
        (w("Invoice-2", "Invoice", "urn:peppol:pint:billing-1@ae-1"), billing.clone()),
        (w("CreditNote-2", "CreditNote", "urn:peppol:pint:billing-1@ae-1"), billing),
        (w("Invoice-2", "Invoice", "urn:peppol:pint:selfbilling-1@ae-1"), selfbilling.clone()),
        (w("CreditNote-2", "CreditNote", "urn:peppol:pint:selfbilling-1@ae-1"), selfbilling),
    ]
}

/// The SMP read API (Peppol SMP 1.x): `GET /{participant}` and `GET /{participant}/services/{doctype}`.
pub fn smp_router(st: AppState) -> Router {
    let r = Router::new()
        .route("/{participant}", get(service_group))
        .route("/{participant}/services/{doctype}", get(service_metadata));
    // No request has a body: anything declared beyond a few KiB is refused at once.
    crate::limit(r, &st, 16 * 1024).layer(axum::middleware::from_fn(crate::trace::middleware)).with_state(st)
}

fn xml(body: String) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/xml; charset=UTF-8")], body).into_response()
}

/// Our participants (business) and our own SPID participant (MLS receiver). A database error is no answer:
/// senders take a 404 as "not registered here" for good, so it becomes a 503 they retry.
async fn served(st: &AppState, raw: &str) -> Result<Option<(Id, Vec<(Id, Id)>)>, Response> {
    let Some(id) = smp::decode(raw).as_deref().and_then(Id::parse) else { return Ok(None) };
    // No participant of ours has a control character (the database would refuse a NUL as an error).
    if !id.scheme.eq_ignore_ascii_case(sbdh::PARTICIPANT_SCHEME) || id.value.chars().any(char::is_control) {
        return Ok(None);
    }
    // The canonical identifier, never the request's spelling: the signed answer is cached and served to everyone.
    let ours = format!("0242:{}", st.spid);
    if id.value.eq_ignore_ascii_case(&ours) {
        return Ok(Some((Id::participant(&ours), vec![(mls::document_type(), mls::process())])));
    }
    let row: Option<(String,)> =
        sqlx::query_as("SELECT value FROM participants WHERE lower(value) = lower($1) AND status = 'registered'")
            .bind(&id.value)
            .fetch_optional(&st.read_db)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "SMP lookup");
                unavailable("database")
            })?;
    Ok(row.map(|(v,)| (Id::participant(&v), registered_doctypes())))
}

async fn service_group(State(st): State<AppState>, Path(participant): Path<String>) -> Response {
    let Some(base) = st.cfg.smp_public_url.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match served(&st, &participant).await {
        Ok(Some((id, types))) => {
            xml(smp::service_group_xml(&base, &id, &types.into_iter().map(|(d, _)| d).collect::<Vec<_>>()))
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(r) => r,
    }
}

async fn service_metadata(
    State(st): State<AppState>,
    Path((participant, doctype)): Path<(String, String)>,
) -> Response {
    let Some(smp_creds) = st.smp.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (id, types) = match served(&st, &participant).await {
        Ok(Some(found)) => found,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(r) => return r,
    };
    let Some(wanted) = smp::decode(&doctype).as_deref().and_then(Id::parse) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((d, p)) = types.into_iter().find(|(d, _)| *d == wanted) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Signed answers are cached for ten minutes, shared by every SMP replica: each costs an RSA signature and
    // anyone may ask. shortcut: a removed participant's answer may be served until it expires; DNS (the SML)
    // takes longer anyway.
    let key = format!("smpserve:{}|{}", id.value.to_lowercase(), d.uri());
    let ap_url = st.cfg.ap_public_url.clone();
    let ap_cert = st.ap_cert.clone();
    let signed = st
        .cache
        .get_or_fetch(&st.db, &key, || async move {
            let body = tokio::task::spawn_blocking(move || {
                smp::signed_metadata_xml(&smp_creds, &id, &d, std::slice::from_ref(&p), &ap_url, &ap_cert)
            })
            .await
            .map_err(|e| e.to_string())?;
            let now = crate::now_secs();
            Ok::<_, String>(crate::cache::Entry::new(body.into_bytes(), now + 600, now + 600))
        })
        .await;
    let Ok(body) = signed.map(|e| String::from_utf8_lossy(&e.value).into_owned()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    xml(body)
}
