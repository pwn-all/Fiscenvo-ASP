//! The public Peppol side: the AS4 receiving endpoint (`POST /as4`) and the SMP's read API. With eDelivery partners
//! (`edelivery`) the same listener has a second path for them.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use peppol::as4::{self, EbmsError, Limits};
use peppol::cert::{Cert, Credentials};
use peppol::mls;
use peppol::sbdh::{self, Id};
use peppol::smp;
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::corner5;
use crate::edelivery::{self, Partner};
use crate::failure::{self, Failure};
use crate::pipeline::{self, By, Received};

/// The largest AS4 message: the document, encrypted and in MIME, plus the SOAP envelope.
pub fn max_as4_body(st: &AppState) -> usize {
    st.cfg.max_document_bytes * 2 + 1024 * 1024
}

/// The processing mode belongs to the path: what a partner may do cannot be asked for at `/as4`.
pub fn as4_router(st: AppState) -> Router {
    let mut r = Router::new().route("/as4", post(receive_peppol));
    if !st.cfg.edelivery.is_empty() {
        r = r.route("/edelivery/as4", post(receive_edelivery));
    }
    let r = r
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(tower_http::limit::RequestBodyLimitLayer::new(max_as4_body(&st)));
    // (Its sender tries again for days, and nobody here would know.)
    let told = |State(st): State<AppState>, answer: Response| async move {
        if answer.status() == StatusCode::PAYLOAD_TOO_LARGE {
            crate::metrics::inc(&st.metrics.as4_inbound_refused);
            let detail = format!("over {} bytes, which MAX_DOCUMENT_BYTES allows", max_as4_body(&st));
            tracing::info!(code = "HTTP 413", detail, authenticated = false, "AS4 message refused");
        }
        answer
    };
    crate::limit(r, &st, max_as4_body(&st))
        .layer(axum::middleware::map_response_with_state(st.clone(), told))
        .layer(axum::middleware::from_fn(crate::trace::middleware))
        .with_state(st)
}

fn soap(body: String) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, as4::SOAP_CT)], body).into_response()
}

/// A temporary problem on our side (database, validation service, CRL distribution point): no ebMS verdict,
/// an HTTP 503 the sender retries, and no internal detail.
fn unavailable(what: &str) -> Response {
    tracing::warn!(what, "AS4 message not processed now; the sender will retry");
    later()
}

fn later() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "60")], "temporarily unavailable, retry later")
        .into_response()
}

/// What opens a message and signs the answer to it: with a partner possibly another pair than the Peppol access point's.
/// While that one is being renewed, a message encrypted to the second certificate gets the second pair (and `true`): its
/// sender checks the answer against the certificate that it looked up.
async fn creds(
    st: &AppState,
    partner: Option<&Partner>,
    ct: &str,
    body: &Bytes,
) -> Result<(Arc<Credentials>, bool), String> {
    let own = partner.map_or_else(|| st.ap_creds(), |p| p.creds(st))?;
    // A pair that is for one partner only has no second one.
    let second = st.ap_second.clone().filter(|_| own.cert == st.ap_cert);
    let Some(second) = second.filter(|s| crate::transport::outside_validity(&s.cert).is_none()) else {
        return Ok((own, false));
    };
    let (ct, body) = (ct.to_string(), body.clone());
    let choose = move || match as4::encrypted_to(&ct, &body, &second.cert) {
        true => (second, true),
        false => (own, false),
    };
    tokio::task::spawn_blocking(choose).await.map_err(|e| e.to_string())
}

/// An ebMS error answer: signed (`creds`) for an authenticated sender, unsigned (no RSA work) for anyone else.
async fn ebms_error(st: &AppState, creds: Option<Arc<Credentials>>, ref_to: Option<String>, e: EbmsError) -> Response {
    crate::metrics::inc(&st.metrics.as4_inbound_refused);
    tracing::info!(code = e.code, detail = %e.detail, authenticated = creds.is_some(), "AS4 message refused");
    let domain = st.cfg.message_domain.clone();
    let Some(creds) = creds else { return soap(as4::build_unsigned_error(ref_to.as_deref(), &e, &domain)) };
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

async fn receive_peppol(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let ct = content_type(&headers);
    receive(st, None, ct, body).await
}

/// A message of a configured partner, held to what was agreed with it.
async fn receive_edelivery(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let ct = content_type(&headers);
    let (st2, ct2, body2) = (st.clone(), ct.clone(), body.clone());
    match tokio::task::spawn_blocking(move || edelivery::of_message(&st2, &ct2, &body2)).await {
        Ok(Ok(partner)) => receive(st, Some(partner), ct, body).await,
        Ok(Err(r)) => not_a_partner(&st, r.error).await,
        Err(e) => {
            tracing::error!(error = %e, "AS4 receive task");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// One answer to everyone who has not shown to be a partner, so that nobody learns who is one; the log has the reason.
async fn not_a_partner(st: &AppState, e: EbmsError) -> Response {
    tracing::info!(code = e.code, detail = %e.detail, "not a message of an eDelivery partner");
    ebms_error(st, None, None, EbmsError::auth("not a message of a configured partner")).await
}

fn content_type(headers: &HeaderMap) -> String {
    headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

/// "After having received the last byte" (Peppol Service Level Requirements 1.0.1, 6 and note 1).
const RECEIPT_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// A receipt took longer than that: counted, and kept with the document (a status message has none of its own, only one
/// that it is about). Written after the answer, and only then, so that the others cost nothing.
fn receipt_was_late(st: &AppState, message: &as4::Inbound, took: std::time::Duration) {
    crate::metrics::inc(&st.metrics.as4_receipts_late);
    let (peer, message_id) = (message.sender_cert.common_name().unwrap_or_default(), message.meta.message_id.clone());
    tracing::warn!(peer, message_id, secs = took.as_secs_f64(), "a receipt took longer than Peppol allows");
    if message.meta.action == mls::document_type().uri() {
        return;
    }
    let db = st.db.clone();
    tokio::spawn(async move {
        let kept = sqlx::query(
            "UPDATE documents SET receipt_ms = greatest(receipt_ms, $3)
              WHERE id = (SELECT document_id FROM as4_received WHERE peer_ap = $1 AND message_id = $2)",
        )
        .bind(peer)
        .bind(message_id)
        .bind(took.as_micros().div_ceil(1000) as i32)
        .execute(&db);
        if let Err(e) = crate::answered(std::time::Duration::from_secs(60), kept).await {
            tracing::warn!(error = %e, "keeping the time of a late receipt");
        }
    });
}

async fn receive(st: AppState, partner: Option<Arc<Partner>>, ct: String, body: Bytes) -> Response {
    // The body is complete: its last byte has just arrived.
    let arrived = std::time::Instant::now();
    let Ok((our, second)) = creds(&st, partner.as_deref(), &ct, &body).await else {
        return unavailable("access point key");
    };
    let (our2, partner2) = (our.clone(), partner.clone());
    let st2 = st.clone();
    let rt = tokio::runtime::Handle::current();
    let max_payload = st.cfg.max_document_bytes;
    let started = std::time::Instant::now();
    // Verification and decryption are CPU work; the trust check may fetch a CRL (blocking on the runtime from this
    // blocking thread is allowed).
    let received = tokio::task::spawn_blocking(move || {
        // A message of one megabyte may unpack to a hundred: they take turns, and have theirs until they are answered.
        let turn = std::cell::Cell::new(None);
        let wait = |bytes: usize| turn.set(rt.block_on(st2.wait_to_unpack(bytes)));
        let limits = Limits { max_payload, max_ratio: 1000, room: &wait };
        let crl_unavailable = std::cell::Cell::new(false);
        // The reason stays in our log; the sender only learns that the certificate is not trusted.
        let trust = |c: &Cert| {
            rt.block_on(crate::transport::trust(&st2, st2.ap_trust.as_ref(), c)).map_err(|e| {
                tracing::info!(reason = %e, subject = %c.subject(), "untrusted AS4 signer");
                crl_unavailable.set(matches!(e, crate::transport::TrustError::Unavailable(_)));
                "the signing certificate is not a trusted Peppol access point certificate".to_string()
            })
        };
        let pinned = |c: &Cert| match crate::transport::outside_validity(c) {
            Some(m) => {
                tracing::info!(reason = %m, "eDelivery partner's certificate");
                Err("the partner's certificate has expired or is not valid yet".to_string())
            }
            None => Ok(()),
        };
        match &partner2 {
            Some(p) => as4::receive_in(&p.pmode, &ct, &body, &our2, &pinned, limits),
            None => as4::receive(&ct, &body, &our2, &trust, limits),
        }
        .map(|inbound| (inbound, turn.take()))
        .map_err(|r| (r, crl_unavailable.get()))
    })
    .await;
    let from_partner = partner.is_some();
    let result = match received {
        // Read in turns, as it is checked: a large document takes many times its size meanwhile.
        Ok(Ok((mut inbound, turn))) => {
            let read = move || {
                let sbd = std::mem::take(&mut inbound.sbd);
                let parsed = std::str::from_utf8(&sbd)
                    .map_err(|_| "the payload is not UTF-8 XML".to_string())
                    .and_then(|sbd| match from_partner {
                        true => edelivery::unwrap(&inbound.meta, sbd),
                        false => sbdh::parse(sbd).map_err(|e| e.0),
                    });
                (inbound, sbd.len(), parsed, turn)
            };
            st.compute(read).await.map(Ok)
        }
        Ok(Err(refused)) => Ok(Err(refused)),
        Err(e) => Err(e.to_string()),
    };
    st.metrics.as4_receive_latency.observe(started.elapsed().as_secs_f64());
    let authenticated = match &result {
        Ok(Ok(_)) => true,
        Ok(Err((r, _))) => r.authenticated,
        Err(_) => false,
    };
    // What a stranger sends does not count: the operator waits for this number to stand still.
    if second && authenticated {
        crate::metrics::inc(&st.metrics.as4_inbound_second);
        if let Ok(Ok((inbound, ..))) = &result {
            tracing::info!(from = %inbound.sender_cert.subject(), "encrypted to PEPPOL_AP_SECOND_CERT_PATH");
        }
    }
    let (inbound, bytes, parsed, _turn) = match result {
        Ok(Ok(v)) => v,
        Ok(Err((_, true))) => return unavailable("certificate revocation status"),
        Ok(Err((r, false))) if partner.is_some() && !r.authenticated => return not_a_partner(&st, r.error).await,
        Ok(Err((r, false))) => {
            return ebms_error(&st, r.authenticated.then_some(our), r.ref_to, r.error).await;
        }
        Err(e) => {
            tracing::error!(error = %e, "AS4 receive task");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let msg_id = inbound.meta.message_id.clone();
    let test = (inbound.meta.service.as_str(), inbound.meta.action.as_str()) == (as4::TEST_SERVICE, as4::TEST_ACTION);
    let outcome = match parsed {
        _ if partner.is_some() && test => Ok(None),
        Ok((h, payload)) => handle(&st, partner.as_deref(), &inbound, &h, &payload, bytes).await,
        Err(e) => Err(Answer::Refuse(EbmsError::value_inconsistent(e))),
    };
    match outcome {
        Ok(release_mls_for) => {
            let (refs, id) = (inbound.signed_references.clone(), msg_id.clone());
            let domain = st.cfg.message_domain.clone();
            match tokio::task::spawn_blocking(move || as4::build_receipt(&our, &id, &refs, &domain)).await {
                Ok(xml) => {
                    let took = arrived.elapsed();
                    if took > RECEIPT_WITHIN && partner.is_none() {
                        receipt_was_late(&st, &inbound, took);
                    }
                    if let Some(doc_id) = release_mls_for {
                        // Release the held negative MLS (RE) only AFTER the signed AS4 Receipt is built, with a
                        // short flush cushion so the HTTP 200 receipt is on the wire first (SPOG MLS §6.1).
                        let st_rel = st.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            let release = sqlx::query(concat!(
                                "UPDATE jobs
                                    SET run_at = now()
                                  WHERE kind = 'mls'
                                    AND ref_id = $1
                                    AND attempts = 0
                                    AND woken = 0
                                    AND run_at > now() + interval '1 second'
                                    AND ",
                                crate::jobs::open_job!()
                            ))
                            .bind(doc_id)
                            .execute(&st_rel.db);
                            if crate::answered(std::time::Duration::from_secs(10), release).await.is_ok() {
                                st_rel.wake.notify_one();
                            }
                        });
                    }
                    soap(xml)
                }
                Err(e) => {
                    tracing::error!(error = %e, "building a receipt");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Err(Answer::Refuse(e)) => ebms_error(&st, Some(our), Some(msg_id), e).await,
        Err(Answer::Unavailable(what)) => unavailable(&what),
    }
}

/// Business checks after the AS4 layer: envelope consistency, duplicates, routing. Returns `Some(doc_id)`
/// when a newly stored rejected inbound business document's negative MLS should be released after the AS4
/// Receipt is built. `bytes`: the size of the envelope, which is not kept once it has been read.
async fn handle(
    st: &AppState,
    partner: Option<&Partner>,
    inbound: &as4::Inbound,
    h: &sbdh::Header,
    payload: &str,
    bytes: usize,
) -> Result<Option<uuid::Uuid>, Answer> {
    let m = &inbound.meta;
    // No access point's are this long, and the database's indexes take little more: refused for good, not "later".
    for (what, id) in [("MessageId", &m.message_id), ("InstanceIdentifier", &h.instance_id)] {
        if id.len() > crate::ubl::MAX_HEADER_ID_BYTES {
            let max = crate::ubl::MAX_HEADER_ID_BYTES;
            return Err(Answer::Refuse(EbmsError::value_inconsistent(format!("{what} is longer than {max} bytes"))));
        }
    }
    // Peppol AS4 profile §4.6 and CEF 4.2: the ebMS header must say what the SBDH says.
    let (c1, c4) = match partner {
        Some(_) => (edelivery::participant(&m.original_sender), edelivery::participant(&m.final_recipient)),
        None => (m.original_sender.clone(), m.final_recipient.clone()),
    };
    if !c1.same_participant(&h.sender) || !c4.same_participant(&h.receiver) {
        return Err(Answer::Refuse(EbmsError::value_inconsistent(
            "originalSender/finalRecipient differ from the SBDH sender/receiver",
        )));
    }
    let (service, action) = match partner {
        Some(p) => p.collaboration(&h.document_type, &h.process),
        None => (h.process.clone(), h.document_type.uri()),
    };
    if m.action != action || m.service != service.value || m.service_type != service.scheme {
        return Err(Answer::Refuse(EbmsError::value_inconsistent(
            "Service/Action differ from the SBDH process/document type",
        )));
    }
    let peer = match partner {
        Some(p) => p.peer(),
        None => inbound.sender_cert.common_name().unwrap_or_default(),
    };
    let refs = pipeline::envelope_digest(h, payload);
    let msg = pipeline::As4Message {
        message_id: &m.message_id,
        peer: &peer,
        refs_sha256: &refs,
        sent: as4::read_timestamp(&m.timestamp),
        bytes,
    };
    // Duplicate elimination per sending access point and MessageId: the same message again gets the receipt
    // again and is processed once; the same id for other content is refused.
    let db = |e: sqlx::Error| {
        tracing::error!(error = %e, "AS4 duplicate check");
        Answer::Unavailable("storage".into())
    };
    let outcome = match pipeline::seen_before(st, &msg).await.map_err(db)? {
        Some(seen) => seen,
        None => {
            // After the duplicate check: what we have already gets its receipt, whoever may send now.
            if partner.is_some_and(|p| !p.serves(&c1.value)) {
                return Err(Answer::Refuse(EbmsError::value_inconsistent(
                    "originalSender is not one of the participants agreed on with this partner",
                )));
            }
            // Cluster-wide: at most PEER_MAX_CONCURRENT messages from one access point being stored at once (the
            // sender retries a 503); counted only for authenticated senders, so nobody uses up another's share.
            let Some(_slot) = peer_slot(st, &peer).await? else {
                return Err(Answer::Unavailable("concurrency quota of the sending access point".into()));
            };
            if partner.is_none() && h.document_type == mls::document_type() {
                on_mls(st, &msg, h, payload).await?
            } else {
                pipeline::receive(st, h, payload, &msg)
                    .await
                    .map_err(|pipeline::ReceiveError::Unavailable(w)| Answer::Unavailable(w))?
            }
        }
    };
    match outcome {
        Received::Stored | Received::Duplicate => Ok(None),
        Received::StoredRejected(doc_id) => Ok(Some(doc_id)),
        Received::NotServiced if partner.is_some() => Err(Answer::Refuse(EbmsError::value_inconsistent(
            "the final recipient, or this document type for it, is not served here",
        ))),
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

/// Whether two SPIS / SPID values are both syntactically valid per OpenPeppol SPIS 1.0.0 §3.4 and belong
/// to the same service provider (identical 6-digit SPIS Main ID, e.g. `000333` and `000333-MLS`).
/// Byte-safe: never slices arbitrary UTF-8 strings and never accepts malformed suffixes.
fn same_spid(a: &str, b: &str) -> bool {
    pipeline::is_valid_spis_value(a) && pipeline::is_valid_spis_value(b) && a.as_bytes()[..6] == b.as_bytes()[..6]
}

/// An MLS addressed to us: about a document we sent (C2 role) or a Tax Data Document (C5's answer). It may
/// change a state only when it passes MLS payload & envelope-parity validation and comes from the access point
/// the transmission went to (and, for a TDD, from the FTA's corner 5); anything else is receipted and ignored
/// (SPOG on MLS 1.0.0 §6.3.3).
async fn on_mls(
    st: &AppState,
    msg: &pipeline::As4Message<'_>,
    h: &sbdh::Header,
    payload: &str,
) -> Result<Received, Answer> {
    if !h.receiver.value.eq_ignore_ascii_case(&format!("0242:{}", st.spid)) {
        return Ok(Received::NotServiced);
    }
    if h.process != mls::process() {
        return Err(Answer::Refuse(EbmsError::value_inconsistent("MLS process identifier mismatch")));
    }
    // Malformed XML is refused at AS4; semantic MLS payload errors are receipted and ignored per SPOG §6.3.3.
    peppol::xml::Document::parse(payload).map_err(|e| Answer::Refuse(EbmsError::value_inconsistent(e.0)))?;
    let parsed_mls = match mls::parse(payload) {
        Ok(m) => {
            if !same_spid(&m.receiver_spid, &st.spid) {
                tracing::warn!(
                    reference = %m.reference,
                    peer = %msg.peer,
                    payload_receiver = %m.receiver_spid,
                    our_spid = %st.spid,
                    "MLS payload receiver does not match our SPID; receipted and ignored (SPOG §6.3.3)"
                );
                None
            } else {
                // Verify envelope-to-payload and certificate-to-payload sender parity before accepting the verdict.
                let h_sender_spis = h
                    .sender
                    .scheme
                    .eq_ignore_ascii_case(sbdh::PARTICIPANT_SCHEME)
                    .then(|| h.sender.value.strip_prefix("0242:"))
                    .flatten();
                let peer_spid = pipeline::spid_from_cn(msg.peer);
                let sender_parity = h_sender_spis.is_some_and(|hs| same_spid(&m.sender_spid, hs))
                    && pipeline::is_valid_spid(&peer_spid)
                    && same_spid(&m.sender_spid, &peer_spid);
                if !sender_parity {
                    tracing::warn!(
                        reference = %m.reference,
                        peer = %msg.peer,
                        h_sender = %h.sender.value,
                        payload_sender = %m.sender_spid,
                        "MLS payload sender does not match authenticated envelope/certificate; receipted and ignored (SPOG §6.3.3)"
                    );
                    None
                } else {
                    Some(m)
                }
            }
        }
        Err(reason) => {
            tracing::warn!(
                peer = %msg.peer,
                sender = %h.sender.value,
                %reason,
                "semantically invalid MLS payload; receipted and ignored (SPOG §6.3.3)"
            );
            None
        }
    };
    let db = |e: sqlx::Error| {
        tracing::error!(error = %e, "storing an MLS");
        Answer::Unavailable("storage".into())
    };
    let mut tx = st.db.begin().await.map_err(db)?;
    // Kept with the message, so that `document-find` finds the document by it. (One that is ignored is about none.)
    let doc_id: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM documents
          WHERE (sbdh_instance_id = $1 AND direction = 'outbound')
             OR tdd_instance_id = $1
             OR tdd_withdraw_instance_id = $1
         UNION
         SELECT document_id FROM tdd_attempts WHERE instance_id = $1
         UNION
         SELECT document_id FROM earlier_transmissions WHERE instance_id = $1
         LIMIT 1",
    )
    .bind(parsed_mls.as_ref().map(|m| &m.reference))
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if !pipeline::mark_received(&mut tx, msg, doc_id).await.map_err(db)? {
        drop(tx);
        return Ok(pipeline::seen_before(st, msg).await.map_err(db)?.unwrap_or(Received::Duplicate));
    }
    if let Some(m) = parsed_mls {
        match doc_id {
            None => tracing::info!(reference = %m.reference, "MLS for an unknown transmission ignored"),
            Some(id) => {
                // Its jobs before the document, as the workers and `pipeline::retry_with` lock them: a report may have to go
                // out again (`arrived_after_all_in`).
                sqlx::query(concat!(
                    "SELECT 1 FROM jobs WHERE kind IN ('report', 'report_withdraw') AND ref_id = $1 AND ",
                    crate::jobs::open_job!(),
                    " ORDER BY id FOR UPDATE"
                ))
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
                // Lock the document row BEFORE correlating active vs superseded attempt and checking peer,
                // serializing strictly against concurrent document-retry, report, and report_withdraw commits.
                #[allow(clippy::type_complexity)]
                let doc_row: Option<(
                    String,
                    String,
                    String,
                    String,
                    bool,
                    bool,
                    bool,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    i32,
                    bool,
                )> = sqlx::query_as(
                    "SELECT direction, CASE direction WHEN 'outbound' THEN sender ELSE receiver END, state, fta_state,
                            (mls_rejected OR report_stands) AND NOT undelivered,
                            mls_rejected, tdd_withdraw_mls_rejected, sbdh_instance_id, peer_ap,
                            tdd_instance_id, tdd_peer_ap,
                            tdd_withdraw_instance_id, tdd_withdraw_peer_ap, tdd_report_no, receipt IS NOT NULL
                       FROM documents WHERE id = $1 FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
                let Some((
                    direction,
                    reporter,
                    cur_state,
                    cur_fta,
                    cur_refused,
                    cur_mls_rejected,
                    cur_withdraw_mls_rejected,
                    sbdh_instance_id,
                    peer_ap,
                    tdd_instance_id,
                    tdd_peer_ap,
                    tdd_withdraw_instance_id,
                    tdd_withdraw_peer_ap,
                    tdd_report_no,
                    signed_for,
                )) = doc_row
                else {
                    crate::peppol_reporting::record_rx_in(&mut tx, msg.peer, h, &st.cfg.country).await.map_err(db)?;
                    tx.commit().await.map_err(db)?;
                    st.wake.notify_one();
                    return Ok(Received::Stored);
                };
                let attempt_row: Option<(uuid::Uuid, String, Option<String>, Option<String>, i32)> = sqlx::query_as(
                    "SELECT id, kind, peer_ap, mls_code, report_no
                       FROM tdd_attempts
                      WHERE document_id = $1 AND instance_id = $2
                      FOR UPDATE",
                )
                .bind(id)
                .bind(&m.reference)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
                let accepted = m.code != mls::Code::Rejected;
                // Another access point than that of its last transmission may have it: the one that the receiver has
                // left, after a lost receipt. That it has not says nothing about the last one.
                let confirms_earlier = accepted
                    && (sbdh_instance_id != m.reference || peer_ap.as_deref() != Some(msg.peer))
                    && crate::jobs::confirmed_earlier_in(&mut tx, id, &m.reference, msg.peer).await.map_err(db)?;
                let about_document =
                    confirms_earlier || direction == pipeline::OUTBOUND && sbdh_instance_id == m.reference;
                let about_withdraw = tdd_withdraw_instance_id.as_deref() == Some(m.reference.as_str());
                let about_current_tdd =
                    !about_document && !about_withdraw && tdd_instance_id.as_deref() == Some(m.reference.as_str());
                let about_superseded_tdd =
                    !about_document && !about_withdraw && !about_current_tdd && attempt_row.is_some();
                // An earlier attempt at the present report's withdrawal, that corner 5 had not answered, so that another one
                // followed. That it has this one settles both. That it has refused it does not: the later one has an answer of its
                // own to come.
                let earlier_withdrawal = about_superseded_tdd
                    && attempt_row.as_ref().is_some_and(|a| a.1 == "W" && a.4 == tdd_report_no && a.3.is_none());
                let attempt_peer = attempt_row.as_ref().and_then(|r| r.2.as_deref());
                let expected = if confirms_earlier {
                    Some(msg.peer)
                } else if about_document {
                    peer_ap.as_deref()
                } else if about_withdraw {
                    tdd_withdraw_peer_ap.as_deref().or(attempt_peer)
                } else if about_current_tdd {
                    tdd_peer_ap.as_deref().or(attempt_peer)
                } else if about_superseded_tdd {
                    attempt_peer
                } else {
                    None
                };
                // Its MLS may come from its SPID where the reports go to an address below it (`001180-TaxAuthority.SVK`).
                let from_c5 = corner5::of(&reporter).and_then(|a| st.cfg.c5.get(a.country)).is_some_and(|c5| {
                    let spid = c5
                        .split_once('-')
                        .filter(|_| !crate::ubl::is_uae(&reporter))
                        .map_or(c5.as_str(), |(spid, _)| spid);
                    [c5, spid].iter().any(|c| h.sender.value.eq_ignore_ascii_case(c))
                });
                if expected != Some(msg.peer) || (!about_document && !from_c5) {
                    tracing::warn!(
                        reference = %m.reference,
                        peer = %msg.peer,
                        sender = %h.sender.value,
                        "MLS from an access point the transmission did not go to; ignored"
                    );
                } else {
                    let reasons: Vec<String> =
                        m.issues.iter().map(|i| format!("[{}] {}", i.reason, i.description)).collect();
                    let detail = format!(
                        "MLS {}{}{}",
                        m.code.as_str(),
                        m.description.as_deref().map(|d| format!(": {d}")).unwrap_or_default(),
                        if reasons.is_empty() { String::new() } else { format!(" ({})", reasons.join("; ")) }
                    );
                    // First authenticated verdict wins per attempt: record any prior verdict before updating.
                    let prior_attempt_mls = attempt_row.as_ref().and_then(|r| r.3.clone());
                    if let Some((attempt_id, _, _, existing_mls, _)) = &attempt_row
                        && existing_mls.is_none()
                    {
                        let sealed_detail = st.vault.seal(&format!("doc:{id}:tdd_attempt_mls"), detail.as_bytes());
                        sqlx::query(
                            "UPDATE tdd_attempts SET mls_code = $2, mls_at = now(), mls_detail = $3
                              WHERE id = $1 AND mls_code IS NULL",
                        )
                        .bind(attempt_id)
                        .bind(m.code.as_str())
                        .bind(sealed_detail)
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                    }
                    if about_document {
                        let state = match m.code {
                            mls::Code::Accepted | mls::Code::AcknowledgedOnly => Some("delivered"),
                            mls::Code::Rejected => Some("failed"),
                        };
                        if !accepted {
                            failure::keep_refusal_in(&mut tx, st, id, &m).await.map_err(db)?;
                        }
                        // (Of an access point that the receiver has left, when the next one has signed for it: `levels`
                        // would take the time for the next one's.)
                        let by = if confirms_earlier && signed_for { By::Service } else { By::Receiver };
                        pipeline::transition_in_by(&mut tx, st, id, state, None, Some(&detail), by)
                            .await
                            .map_err(db)?;
                        // (`rejected`: another document has taken its place since it was cancelled or refused.)
                        if m.code != mls::Code::Rejected && matches!(cur_state.as_str(), "failed" | "rejected") {
                            let (delivered, owed): (bool, bool) = sqlx::query_as(
                                "SELECT state = 'delivered', receipt IS NULL
                                        AND NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'send' AND ref_id = $1 AND done_at IS NULL)
                                   FROM documents WHERE id = $1",
                            )
                            .bind(id)
                            .fetch_one(&mut *tx)
                            .await
                            .map_err(db)?;
                            if !delivered {
                                let note = format!(
                                    "{detail}: the receiver has this document, though it was cancelled or refused before, and has to be told"
                                );
                                pipeline::record_event_in(&mut tx, st, id, "note", Some(&note)).await.map_err(db)?;
                            } else if owed {
                                // The attempts ran out on a lost receipt. It is not sent again, as its receiver may have moved to
                                // an access point that would take it for a new one; what was to follow the receipt follows now.
                                crate::jobs::settle_in(&mut tx, st, id, None).await.map_err(db)?;
                            }
                        }
                        if m.code == mls::Code::Rejected {
                            // Given up before: it is `failed` already, but its client could have had it sent again until now.
                            if cur_state == "failed" && !cur_refused {
                                pipeline::record_event_in(&mut tx, st, id, "failed", Some(&detail))
                                    .await
                                    .map_err(db)?;
                            }
                            pipeline::unsent_in(&mut tx, st, id, pipeline::Unsent::Refused).await.map_err(db)?;
                        } else {
                            pipeline::arrived_after_all_in(&mut tx, st, id).await.map_err(db)?;
                        }
                    } else if let Some(prev_code) = prior_attempt_mls.as_deref().filter(|p| *p != m.code.as_str()) {
                        let note = format!(
                            "Conflicting C5 {detail} for Tax Data Document attempt ignored (first authenticated verdict was MLS {prev_code})"
                        );
                        pipeline::record_event_in(&mut tx, st, id, "note", Some(&note)).await.map_err(db)?;
                    } else if earlier_withdrawal {
                        if accepted && cur_fta != "withdrawn" {
                            pipeline::withdrawal_settled_in(&mut tx, id).await.map_err(db)?;
                            pipeline::transition_in(&mut tx, st, id, None, Some("withdrawn"), Some(&detail))
                                .await
                                .map_err(db)?;
                        } else {
                            let note = format!("Late C5 {detail} for an earlier attempt at the withdrawal");
                            pipeline::record_event_in(&mut tx, st, id, "note", Some(&note)).await.map_err(db)?;
                        }
                        // Perhaps the last answer that was missing.
                        pipeline::arrived_after_all_in(&mut tx, st, id).await.map_err(db)?;
                    } else if about_withdraw {
                        match m.code {
                            mls::Code::Accepted | mls::Code::AcknowledgedOnly => {
                                if cur_withdraw_mls_rejected || cur_fta == "withdrawn" {
                                    let note = format!(
                                        "Conflicting C5 {detail} for Withdraw TDD ignored (verdict already finalized)"
                                    );
                                    pipeline::record_event_in(&mut tx, st, id, "note", Some(&note))
                                        .await
                                        .map_err(db)?;
                                } else {
                                    pipeline::transition_in(&mut tx, st, id, None, Some("withdrawn"), Some(&detail))
                                        .await
                                        .map_err(db)?;
                                    pipeline::arrived_after_all_in(&mut tx, st, id).await.map_err(db)?;
                                }
                            }
                            mls::Code::Rejected => {
                                if cur_fta == "withdrawn" {
                                    let note = format!("Late C5 {detail} for Withdraw TDD ignored (already withdrawn)");
                                    pipeline::record_event_in(&mut tx, st, id, "note", Some(&note))
                                        .await
                                        .map_err(db)?;
                                } else {
                                    sqlx::query("UPDATE documents SET tdd_withdraw_mls_rejected = true WHERE id = $1")
                                        .bind(id)
                                        .execute(&mut *tx)
                                        .await
                                        .map_err(db)?;
                                    if cur_fta == "rejected" {
                                        if !cur_withdraw_mls_rejected {
                                            pipeline::record_event_in(&mut tx, st, id, "fta_rejected", Some(&detail))
                                                .await
                                                .map_err(db)?;
                                        }
                                    } else {
                                        pipeline::transition_in_by(
                                            &mut tx,
                                            st,
                                            id,
                                            None,
                                            Some("rejected"),
                                            Some(&detail),
                                            By::WithdrawalRefused,
                                        )
                                        .await
                                        .map_err(db)?;
                                    }
                                    crate::jobs::nothing_left_in(&mut tx, st, id).await.map_err(db)?;
                                    pipeline::arrived_after_all_in(&mut tx, st, id).await.map_err(db)?;
                                }
                            }
                        }
                    } else {
                        // C5 MLS for an S/F/R attempt (current or superseded): is it the answer to the present report?
                        // (A document from before migration 0030 has no attempts.)
                        let answer = pipeline::settled_in(&mut tx, id).await.map_err(db)?;
                        let present = attempt_row.as_ref().is_none_or(|a| a.1 != "W" && a.4 == tdd_report_no);
                        // (Of several refusals the first one is relevant: guideline on MLS 1.0.0, 6.3.2.)
                        if present && !accepted && prior_attempt_mls.is_none() && cur_fta != "rejected" {
                            let failure = Failure::report_refused(&reporter).because(failure::said(&m));
                            failure::keep_of_report_in(&mut tx, st, id, &failure).await.map_err(db)?;
                        }
                        let counts =
                            present && answer.as_deref().map_or(about_current_tdd, |code| (code != "RE") == accepted);
                        let withdraw_active =
                            tdd_withdraw_instance_id.is_some() || (direction == pipeline::OUTBOUND && cur_mls_rejected);
                        if withdraw_active {
                            if direction == pipeline::OUTBOUND
                                && cur_mls_rejected
                                && tdd_withdraw_instance_id.is_none()
                                && cur_fta == "not_required"
                                && attempt_row.as_ref().is_none_or(|a| a.4 == tdd_report_no)
                                && st.cfg.fta_reporting
                                && m.code != mls::Code::Rejected
                            {
                                // Late authenticated C5 evidence proves C5 holds the original TDD despite an
                                // earlier not_required decision: escape not_required and queue Withdraw TDD.
                                sqlx::query(
                                    "UPDATE documents
                                        SET fta_state = 'reported',
                                            tdd_withdraw_requested_at = coalesce(tdd_withdraw_requested_at, now()),
                                            updated_at = now()
                                      WHERE id = $1",
                                )
                                .bind(id)
                                .execute(&mut *tx)
                                .await
                                .map_err(db)?;
                                let note = if st.cfg.enable_tdd_withdraw {
                                    pipeline::enqueue_in(&mut tx, pipeline::JOB_REPORT_WITHDRAW, id, 0)
                                        .await
                                        .map_err(db)?;
                                    format!(
                                        "Late C5 {detail} arrived after not_required; queueing Withdraw Tax Data Document"
                                    )
                                } else {
                                    format!(
                                        "Late C5 {detail} arrived after not_required; Withdraw Tax Data Document deferred (ENABLE_TDD_WITHDRAW=false); run document-retry once enabled"
                                    )
                                };
                                pipeline::record_event_in(&mut tx, st, id, "note", Some(&note)).await.map_err(db)?;
                            } else {
                                let note = format!(
                                    "Late C5 {detail} for superseded Tax Data Document ignored while withdrawal is active"
                                );
                                pipeline::record_event_in(&mut tx, st, id, "note", Some(&note)).await.map_err(db)?;
                                if counts && accepted {
                                    // It has a correction, whose withdrawal may have ended for want of it.
                                    let there = sqlx::query(concat!(
                                        "UPDATE documents SET tdd_dispatched_at = coalesce(tdd_dispatched_at, now()) WHERE id = $1 AND ",
                                        pipeline::correction!()
                                    ))
                                    .bind(id)
                                    .execute(&mut *tx)
                                    .await
                                    .map_err(db)?;
                                    if there.rows_affected() == 1
                                        && cur_mls_rejected
                                        && tdd_withdraw_instance_id.is_none()
                                    {
                                        pipeline::request_withdrawal_in(&mut tx, st, id).await.map_err(db)?;
                                    }
                                } else if counts {
                                    crate::jobs::nothing_left_in(&mut tx, st, id).await.map_err(db)?;
                                    pipeline::arrived_after_all_in(&mut tx, st, id).await.map_err(db)?;
                                }
                            }
                        } else if counts {
                            pipeline::answered_in(&mut tx, st, id, m.code.as_str(), &detail).await.map_err(db)?;
                        } else {
                            let note = format!("Late C5 {detail} for superseded Tax Data Document attempt ignored");
                            pipeline::record_event_in(&mut tx, st, id, "note", Some(&note)).await.map_err(db)?;
                            // The one that counts may be from release 2.0.0, which left it aside.
                            if let Some(code) = answer.filter(|_| present) {
                                pipeline::answered_in(&mut tx, st, id, &code, crate::jobs::ANSWERED_BEFORE)
                                    .await
                                    .map_err(db)?;
                            }
                        }
                    }
                }
            }
        }
    }
    crate::peppol_reporting::record_rx_in(&mut tx, msg.peer, h, &st.cfg.country).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    st.wake.notify_one();
    Ok(Received::Stored)
}

/// The SMP read API (Peppol SMP 1.x): `GET /{participant}` and `GET /{participant}/services/{doctype}`, and what the Peppol
/// Directory reads (1.1.1, §5.2.2): `GET /businesscard/{participant}`.
pub fn smp_router(st: AppState) -> Router {
    let r = Router::new()
        .route("/{participant}", get(service_group))
        .route("/{participant}/services/{doctype}", get(service_metadata))
        .route("/businesscard/{participant}", get(business_card));
    // No request has a body: anything declared beyond a few KiB is refused.
    crate::limit(r, &st, 16 * 1024).layer(axum::middleware::from_fn(crate::trace::middleware)).with_state(st)
}

fn xml(body: String) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/xml; charset=UTF-8")], body).into_response()
}

/// The participant that a path names; None for what cannot be one of ours.
fn participant(raw: &str) -> Option<Id> {
    let id = smp::decode(raw).as_deref().and_then(Id::parse)?;
    // No participant of ours has a control character (the database would refuse a NUL as an error).
    let ours = id.scheme.eq_ignore_ascii_case(sbdh::PARTICIPANT_SCHEME) && !id.value.chars().any(char::is_control);
    ours.then_some(id)
}

/// What `sql` finds about a participant ($1). A database error is no answer: senders take a 404 as "not registered here"
/// for good, so it becomes a 503 they retry. For the same reason the primary is asked before that is said: a read replica
/// may be behind.
async fn find<T>(st: &AppState, sql: &'static str, participant: &Id) -> Result<Option<T>, Response>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
{
    // (Without a replica both are one pool.)
    let replica = !std::sync::Arc::ptr_eq(&st.read_db.connect_options(), &st.db.connect_options());
    for db in replica.then_some(&st.read_db).into_iter().chain([&st.db]) {
        let row = sqlx::query_as(sql).bind(&participant.value).fetch_optional(db).await.map_err(|e| {
            tracing::warn!(error = %e, "SMP lookup not answered now; whoever asked will ask again");
            later()
        })?;
        if row.is_some() {
            return Ok(row);
        }
    }
    Ok(None)
}

/// Our participants (business) and our own SPID participant (MLS receiver).
async fn served(st: &AppState, raw: &str) -> Result<Option<(Id, Vec<(Id, Id)>)>, Response> {
    let Some(id) = participant(raw) else { return Ok(None) };
    // The canonical identifier, never the request's spelling: the signed answer is cached and served to everyone.
    let ours = format!("0242:{}", st.spid);
    if id.value.eq_ignore_ascii_case(&ours) {
        return Ok(Some((Id::participant(&ours), vec![(mls::document_type(), mls::process())])));
    }
    let registered =
        "SELECT value, specifications FROM participants WHERE lower(value) = lower($1) AND status = 'registered'";
    let row: Option<(String, Vec<String>)> = find(st, registered, &id).await?;
    Ok(row.map(|(value, names)| (Id::participant(&value), crate::national_smp::types(&st.cfg, &names))))
}

/// Of a participant whose name and country are published. As the primary has it: a company that does not want that any more
/// is not on a replica either that is behind.
async fn business_card(State(st): State<AppState>, Path(raw): Path<String>) -> Response {
    let Some(id) = participant(&raw) else { return StatusCode::NOT_FOUND.into_response() };
    let listed = "SELECT value, name, country FROM participants
                   WHERE lower(value) = lower($1) AND status = 'registered' AND directory";
    match sqlx::query_as::<_, (String, String, String)>(listed).bind(&id.value).fetch_optional(&st.db).await {
        Ok(Some((value, name, country))) => {
            let card = smp::business_card_xml(&Id::participant(&value), &name, &country);
            ([(header::CONTENT_TYPE, "application/xml; charset=UTF-8")], card).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "business card not answered now; whoever asked will ask again");
            later()
        }
    }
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
    // takes longer anyway. The key names what the answer is made from: a replica with a new certificate or address must not
    // publish the old one, whose key is gone.
    let (ap_url, contact) = (st.cfg.ap_public_url.clone(), st.cfg.ap_contact().to_string());
    let made_from = [&ap_url, &contact, &st.ap_cert.base64(), &smp_creds.cert.base64()].map(String::as_str).join("|");
    let made_from = crate::crypto::hex(&Sha256::digest(made_from));
    let key = format!("smpserve:{}|{}|{made_from}", id.value.to_lowercase(), d.uri());
    let ap_cert = st.ap_cert.clone();
    let signed = st
        .cache
        .get_or_fetch(&st.db, &key, || async move {
            let body = tokio::task::spawn_blocking(move || {
                smp::signed_metadata_xml(&smp_creds, &id, &d, std::slice::from_ref(&p), &ap_url, &contact, &ap_cert)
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

#[cfg(test)]
mod tests {
    use super::same_spid;

    #[test]
    fn same_spid_is_utf8_safe_and_enforces_strict_spis_syntax() {
        assert!(same_spid("000333", "000333"));
        assert!(same_spid("000333", "000333-MLS"));
        assert!(same_spid("000333-MLS", "000333-mls.sub_01"));
        assert!(!same_spid("000333", "000773"));
        // Multi-byte UTF-8 straddling byte index 6 must never panic.
        assert!(!same_spid("00001é", "000010"));
        assert!(!same_spid("00001é", "00001é"));
        // Malformed SPIS suffixes must never match even against themselves.
        assert!(!same_spid("000333garbage", "000333"));
        assert!(!same_spid("000333garbage", "000333garbage"));
        assert!(!same_spid("", ""));
    }
}
