//! A stand-in for the FTA's corner 5 (and any other Peppol access point) for tests and the development
//! compose file: it receives AS4 messages with our own AS4 code, answers with a signed receipt, keeps what it
//! got, and (when told where) confirms each Tax Data Document with an MLS "AP", as specified in UAE Peppol
//! DCTCE Solution Architecture 1.0.5 (§3.2). Never part of a production deployment.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use peppol::as4::{self, Limits, UserMessage};
use peppol::cert::{Cert, Credentials};
use peppol::mls::{self, Code, Mls};
use peppol::sbdh::{self, Header, Id};

#[derive(Clone)]
pub struct FakePeer {
    pub creds: Arc<Credentials>,
    /// SBDs received, as text (each AS4 MessageId once: a repeat is receipted again and dropped, as an access
    /// point must).
    pub received: Arc<Mutex<Vec<String>>>,
    pub message_ids: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Repeats of a MessageId already received.
    pub duplicates: Arc<std::sync::atomic::AtomicU64>,
    /// Wait this long (milliseconds) before answering (a slow receiver, to catch senders mid-transmission); less once this is
    /// set lower.
    pub delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Answer HTTP 500 to this many requests first (to exercise retries).
    pub fail_next: Arc<Mutex<u32>>,
    /// While true, answer HTTP 503 to every AS4 POST (simulates a Corner 5 outage without losing stats).
    pub down: Arc<std::sync::atomic::AtomicBool>,
    /// While true, take every message, and lose the receipt on the way (HTTP 502).
    pub loses_receipts: Arc<std::sync::atomic::AtomicBool>,
    /// While true, refuse every message for good (a signed ebMS error).
    pub refuse: Arc<std::sync::atomic::AtomicBool>,
    /// While true, refuse every message for a reason that passes (EBMS:0102).
    pub cannot_decrypt: Arc<std::sync::atomic::AtomicBool>,
    /// Remember the MessageIds of what was refused, and refuse their repeats as duplicates (EBMS:4001), as phase4 does. Such
    /// a refusal is never slow, and not remembered when the sender has hung up before it: nobody can tell one that is lost
    /// from a lost receipt, once the repeat is a duplicate.
    pub remembers: Arc<std::sync::atomic::AtomicBool>,
    pub refused: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Where to send MLS confirmations for Tax Data Documents: AS4 URL and certificate of the reporter's AP.
    pub confirm_to: Option<(String, Cert)>,
    pub http: reqwest::Client,
    /// The confirmation corner 5 gives each Tax Data Document: MLS AP (accepted, the default), RE (rejected), or
    /// none at all.
    pub verdict: Arc<Mutex<Option<Code>>>,
    /// What it has decided about each of them, by its SBDH instance id.
    pub verdicts: Arc<Mutex<std::collections::HashMap<String, Code>>>,
    /// Confirmations in flight at once (an access point paces what it sends; a burst of hundreds would only be
    /// shed by the receiver and retried).
    pub sending: Arc<tokio::sync::Semaphore>,
}

impl FakePeer {
    pub fn new(creds: Credentials, confirm_to: Option<(String, Cert)>) -> FakePeer {
        FakePeer {
            creds: Arc::new(creds),
            received: Default::default(),
            message_ids: Default::default(),
            duplicates: Default::default(),
            delay_ms: Default::default(),
            fail_next: Default::default(),
            down: Default::default(),
            loses_receipts: Default::default(),
            refuse: Default::default(),
            cannot_decrypt: Default::default(),
            remembers: Default::default(),
            refused: Default::default(),
            confirm_to,
            verdict: Arc::new(Mutex::new(Some(Code::Accepted))),
            verdicts: Default::default(),
            http: reqwest::Client::new(),
            sending: Arc::new(tokio::sync::Semaphore::new(16)),
        }
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/as4", post(receive))
            .route("/received", get(list))
            .route("/stats", get(stats))
            .route("/fault", post(set_fault))
            // A report holds its document, however large.
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(self)
    }
}

async fn list(State(p): State<FakePeer>) -> impl IntoResponse {
    let n = p.received.lock().expect("lock").len();
    n.to_string()
}

/// What an FTA would count (multi-host tests, scripts/hosts/): messages kept, repeated MessageIds (receipted
/// and dropped), Tax Data Documents by SBDH instance id (a report sent again under a new MessageId shows as
/// a repeat) and everything else.
async fn stats(State(p): State<FakePeer>) -> impl IntoResponse {
    let received = p.received.lock().expect("lock").clone();
    let mut tdd = std::collections::HashMap::<String, u64>::new();
    let mut other = 0u64;
    for h in received.iter().filter_map(|sbd| sbdh::parse(sbd).ok().map(|(h, _)| h)) {
        if h.document_type.value.contains("TaxData") {
            *tdd.entry(h.instance_id).or_default() += 1;
        } else {
            other += 1;
        }
    }
    let messages: u64 = tdd.values().sum();
    axum::Json(serde_json::json!({
        "received": received.len(),
        "duplicate_message_ids": p.duplicates.load(std::sync::atomic::Ordering::Relaxed),
        "tdd_messages": messages,
        "tdd_unique": tdd.len(),
        "tdd_repeats": messages - tdd.len() as u64,
        "other": other,
    }))
}

async fn set_fault(State(p): State<FakePeer>, axum::Json(v): axum::Json<serde_json::Value>) -> impl IntoResponse {
    if let Some(d) = v.get("down").and_then(|x| x.as_bool()) {
        p.down.store(d, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(ms) = v.get("delay_ms").and_then(|x| x.as_u64()) {
        p.delay_ms.store(ms, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(verdict) = v.get("verdict").and_then(|x| x.as_str()) {
        let mut g = p.verdict.lock().expect("lock");
        *g = match verdict {
            "AP" => Some(Code::Accepted),
            "AB" => Some(Code::AcknowledgedOnly),
            "RE" => Some(Code::Rejected),
            "none" => None,
            _ => *g,
        };
    }
    axum::Json(serde_json::json!({
        "down": p.down.load(std::sync::atomic::Ordering::Relaxed),
        "delay_ms": p.delay_ms.load(std::sync::atomic::Ordering::Relaxed),
    }))
}

async fn receive(State(p): State<FakePeer>, headers: HeaderMap, body: Bytes) -> axum::response::Response {
    if p.down.load(std::sync::atomic::Ordering::Relaxed) {
        return (StatusCode::SERVICE_UNAVAILABLE, "simulated corner 5 outage").into_response();
    }
    {
        let mut f = p.fail_next.lock().expect("lock");
        if *f > 0 {
            *f -= 1;
            return (StatusCode::INTERNAL_SERVER_ERROR, "simulated outage").into_response();
        }
    }
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let creds = p.creds.clone();
    let is = |switch: &std::sync::atomic::AtomicBool| switch.load(std::sync::atomic::Ordering::Relaxed);
    let refusal = match (is(&p.refuse), is(&p.cannot_decrypt)) {
        (true, _) => Some(as4::EbmsError::value_inconsistent("refused")),
        (_, true) => Some(as4::EbmsError::decrypt()),
        _ => None,
    };
    let remembered = is(&p.remembers).then(|| p.refused.clone());
    let remembers = remembered.is_some();
    let result = tokio::task::spawn_blocking(move || {
        let inbound = as4::receive(&ct, &body, &creds, &|_| Ok(()), Limits::default());
        let refusal = match (&inbound, remembered) {
            (Ok(i), Some(ids)) if ids.lock().expect("lock").contains(&i.meta.message_id) => {
                Some(as4::EbmsError::new("EBMS:4001", "DuplicateDetected", "Duplicate message"))
            }
            _ => refusal,
        };
        match (inbound, refusal) {
            (Ok(i), Some(e)) => {
                (None, as4::build_error(&creds, Some(&i.meta.message_id), &e, "fake.peer"), Some(i.meta.message_id))
            }
            (Ok(i), None) => {
                let receipt = as4::build_receipt(&creds, &i.meta.message_id, &i.signed_references, "fake.peer");
                (Some(String::from_utf8_lossy(&i.sbd).into_owned()), receipt, Some(i.meta.message_id))
            }
            (Err(r), _) => (None, as4::build_error(&creds, r.ref_to.as_deref(), &r.error, "fake.peer"), None),
        }
    })
    .await;
    let Ok((sbd, answer, message_id)) = result else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    let at_once = remembers && sbd.is_none();
    if at_once && let Some(id) = &message_id {
        p.refused.lock().expect("lock").insert(id.clone());
    }
    let lost = sbd.is_some() && p.loses_receipts.load(std::sync::atomic::Ordering::Relaxed);
    let repeat = sbd.is_some() && message_id.is_some_and(|m| !p.message_ids.lock().expect("lock").insert(m));
    if repeat {
        p.duplicates.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    } else if let Some(sbd) = sbd {
        p.received.lock().expect("lock").push(sbd.clone());
        // The verdict of now, whatever it is by the time the answer goes out.
        let verdict = *p.verdict.lock().expect("lock");
        if let (Some(target), Some(code), Ok((h, _))) = (p.confirm_to.clone(), verdict, sbdh::parse(&sbd))
            && h.document_type.value.contains("TaxData")
        {
            p.verdicts.lock().expect("lock").insert(h.instance_id.clone(), code);
            tokio::spawn(confirm(p.clone(), target, h, code));
        }
    }
    if lost {
        return (StatusCode::BAD_GATEWAY, "simulated loss of the receipt").into_response();
    }
    // Slow after taking the message, until `delay_ms` says otherwise: a sender that gives up now has delivered it without
    // knowing.
    let taken = std::time::Instant::now();
    while !at_once && taken.elapsed().as_millis() < u128::from(p.delay_ms.load(std::sync::atomic::Ordering::Relaxed)) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    (StatusCode::OK, [(header::CONTENT_TYPE, as4::SOAP_CT)], answer).into_response()
}

/// Sends an MLS AP for a received TDD back to the reporter's access point.
async fn confirm(p: FakePeer, (url, cert): (String, Cert), tdd: Header, code: Code) {
    let Ok(_turn) = p.sending.clone().acquire_owned().await else { return };
    let our_spid = crate::pipeline::spid_from_cn(&p.creds.cert.common_name().unwrap_or_default());
    let their_spid = crate::pipeline::spid_from_cn(&cert.common_name().unwrap_or_default());
    let t = time::OffsetDateTime::now_utc();
    let m = Mls {
        id: uuid::Uuid::new_v4().to_string(),
        sender_spid: our_spid.clone(),
        receiver_spid: their_spid.clone(),
        code,
        description: (code == Code::Rejected).then(|| "The tax data document was rejected".to_string()),
        reference: tdd.instance_id.clone(),
        issues: if code == Code::Rejected {
            vec![mls::Issue { location: "NA".into(), description: "[FTA] rejected".into(), reason: "BV".into() }]
        } else {
            vec![]
        },
        issue_date: t.format(time::macros::format_description!("[year]-[month]-[day]")).unwrap_or_default(),
        issue_time: t.format(time::macros::format_description!("[hour]:[minute]:[second]Z")).unwrap_or_default(),
    };
    let h = Header {
        sender: Id::participant(&format!("0242:{our_spid}")),
        receiver: Id::participant(&format!("0242:{their_spid}")),
        document_type: mls::document_type(),
        process: mls::process(),
        instance_id: m.id.clone(),
        standard: mls::AR_NS.into(),
        type_version: "2.1".into(),
        doc_type: "ApplicationResponse".into(),
        created: crate::rfc3339(t),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: None,
    };
    let meta = UserMessage {
        message_id: as4::new_id("fake.peer"),
        timestamp: as4::now(),
        conversation_id: uuid::Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    let sbd = sbdh::wrap(&h, &mls::build(&m));
    let creds = p.creds.clone();
    let Ok(Ok(sent)) =
        tokio::task::spawn_blocking(move || as4::build_user_message(&creds, &cert, &meta, sbd.as_bytes(), "fake.peer"))
            .await
    else {
        return;
    };
    // Like any access point: retried with backoff until the receiver gives a receipt (a busy receiver answers 503;
    // a receiving host may be down for minutes in the multi-host tests).
    let mut wait = std::time::Duration::from_millis(250);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(600);
    while std::time::Instant::now() < until {
        let res = p.http.post(&url).header("Content-Type", &sent.content_type).body(sent.body.clone()).send().await;
        if let Ok(r) = res
            && r.text().await.is_ok_and(|t| t.contains("Receipt"))
        {
            return;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(std::time::Duration::from_secs(8));
    }
    tracing::warn!(reference = %m.reference, "confirmation not delivered");
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    /// The switch the multi-host tests break corner 5 with.
    #[tokio::test]
    async fn a_fault_changes_what_it_names_and_nothing_else() {
        let peer = FakePeer::new(peppol::testpki::self_signed_credentials("POP000773"), None);
        let post = async |path: &str, body: String| {
            let r = axum::http::Request::post(path).header("Content-Type", "application/json");
            peer.clone()
                .router()
                .oneshot(r.body(axum::body::Body::from(body)).unwrap())
                .await
                .unwrap()
                .status()
                .as_u16()
        };
        assert_eq!(post("/fault", r#"{"down":true,"delay_ms":7}"#.into()).await, 200);
        let delay = || peer.delay_ms.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(post("/as4", "x".into()).await, 503);
        for (verdict, now) in [
            ("RE", Some(Code::Rejected)),
            ("unknown", Some(Code::Rejected)),
            ("AB", Some(Code::AcknowledgedOnly)),
            ("none", None),
            ("AP", Some(Code::Accepted)),
        ] {
            assert_eq!(post("/fault", format!(r#"{{"verdict":"{verdict}"}}"#)).await, 200);
            assert_eq!((*peer.verdict.lock().unwrap(), delay()), (now, 7), "{verdict}");
        }
        assert_eq!(post("/as4", "x".into()).await, 503, "still down");
        post("/fault", r#"{"down":false,"delay_ms":0}"#.into()).await;
        assert_eq!(delay(), 0);
        assert_ne!(post("/as4", "x".into()).await, 503);
    }
}
