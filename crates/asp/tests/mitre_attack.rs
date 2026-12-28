//! MITRE ATT&CK (Enterprise) techniques that apply to an internet-facing message gateway, each with the mitigation
//! in code and tests that show it holds. Needs DATABASE_URL_TEST (an asp_test_* database) for the tests that run
//! the service; they are skipped when it is unset.
//!
//! | Technique | Applies? | Why / mitigation (code) | Tests |
//! | --------- | -------- | ----------------------- | ----- |
//! | T1190 Exploit Public-Facing Application | yes: /as4, /v1, the SMP are public | strict parser, limits, generic errors (`peppol::xml`, `as4::receive`, `ap::receive`, `error::ApiError`) | `t1190_*` |
//! | T1078 Valid Accounts, T1133 External Remote Services | yes: API keys are the only client credential | scopes per key, client-scoped queries, revocation, disabled clients (`auth::Caller`) | `t1078_*` |
//! | T1110 Brute Force (incl. .001 guessing, .004 stuffing) | yes | 256-bit secrets, peppered HMAC, constant-time compare, one answer for every failure, a key's rate limit charged only once its secret is proven (`crypto::parse_api_key`, `crypto::ct_eq`, `auth::Caller`, `limits::allow`) | `t1110_*` |
//! | T1557 Adversary-in-the-Middle, T1040 Network Sniffing | yes: AS4 crosses the internet; CRLs and dev traffic are plain HTTP | AS4 signed and encrypted end to end; receipts bound to our message, digests and the receiver's certificate; signed errors bound to our MessageId; production refuses http AP URLs, missing trust roots, revocation off; outbound TLS by rustls with certificate validation (`as4::read_response`, `config::Config::from_lookup`, `net::builder`) | `t1557_*`, `t1040_*` |
//! | T1565 Data Manipulation (.002 transmitted, .001 stored) | yes | signatures over Body, eb:Messaging and the payload; sealed columns bound to row and field (`as4::receive`, `crypto::Vault`) | `t1565_*` |
//! | T1499 Endpoint DoS, T1498 Network DoS | yes (network floods are the provider's edge) | concurrency limit, request timeout, body limits, decompression caps, cached SMP signatures (`lib::limit`, `as4::gunzip`, `ap::service_metadata`) | `t1499_*` |
//! | T1499.004 Application or System Exploitation | yes | no DTD, node/depth/namespace caps, linear C14N, no regex on input (`peppol::xml`, `peppol::c14n`) | `t1499_004_*` |
//! | T1020 Automated Exfiltration, T1041 Exfiltration Over C2 Channel | yes: logs, webhooks and responses leave the system | no contents or secrets in logs, webhooks only to the owning client, archive only own documents (`tracing` call sites, `webhooks::emit_in`, `archive::export`) | `t1020_*`, `t1213_*` |
//! | T1552 Unsecured Credentials (.001 files, .004 private keys) | yes | API keys as HMAC only, webhook secrets sealed, keys from env/files, world-readable key files refused in production, Debug without key material, nothing committed (`config`, `crypto`) | `t1552_*` |
//! | T1071 Application Layer Protocol (abuse by replay) | yes | AS4 duplicate elimination per sender with a digest of what was signed; webhook replay window (`pipeline::seen_before`, `crypto::verify_webhook`) | `t1071_*` |
//! | T1046 Network Service Discovery (through SSRF) | yes: SMP, CRL and webhook URLs come from outside | one outbound client refusing non-public addresses at connection time and literal IPs (`net`) | `t1046_*` |
//! | T1213 Data from Information Repositories | yes: the archive | client-scoped queries everywhere (`archive::export`, `pipeline::view`) | `t1213_*` |
//! | T1059 Command and Scripting Interpreter | partly: XML-DSig could carry XPath/XSLT transforms | no shell, no eval; only three fixed transforms accepted (`peppol::dsig::reference`) | `t1059_*` |
//! | T1584/T1583 Compromise or Acquire Infrastructure (a rogue SMP) | yes | SMP answers must be signed under the Peppol SMP CA; only the signed endpoint is used (`peppol::smp::read_signed_metadata`) | `crates/peppol/tests/pki.rs`, `crates/peppol/tests/props.rs` (`sbdh_smp_and_mls_readers_never_panic`) |
//! | T1078.004 Cloud Accounts, T1530 Data from Cloud Storage | no, not in this code | no cloud API or IAM in the service; the operator's cloud accounts and backups are covered by OPERATIONS.md (sealed rows make a leaked backup unreadable: `t1552_documents_are_sealed_at_rest`) | – |
//! | T1105 Ingress Tool Transfer | no | payloads are stored sealed and never executed or interpreted beyond XML reading | – |
//! | T1036 Masquerading (homoglyph participant ids) | covered by the injection suite | identifiers must be ASCII `0235:` + 10 digits (`ubl::valid_uae_participant`) | `tests/injection.rs` |
//! | T1078 Valid Accounts: a leaked partner key | yes: one partner key manages many companies | partner scopes; sandbox clients only until the operator allows production; no route to documents or to verification; issued keys capped by the grantable scopes; every action audited with the key id; `key.created` to the partner's webhook; revocation by the operator at once (`partner::Partner`, `partner::grantable`, `partner::audit`) | `t1078_partner_*` |
//! | T1110, T1589 key enumeration | yes | random key ids and 256-bit secrets per kind; one 401 for every failure and no state for unknown ids; another partner's key id answers like a made-up one (`partner::Partner`, `partner::revoke_key`) | `t1110_partner_*` |

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::post;
use common::*;
use fiscenvo_asp::config::{Config, Directory};
use peppol::as4::{self, EbmsError, UserMessage};
use peppol::cert::Credentials;
use peppol::sbdh::{self, Header};
use peppol::testpki::{self_signed, self_signed_credentials};
use serde_json::{Value, json};
use uuid::Uuid;

// ---- Helpers ------------------------------------------------------------------------------------------------

/// Everything the service logs in this test binary, as JSON lines (the most verbose level our code uses).
fn logs() -> Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf: Arc<Mutex<Vec<u8>>> = Default::default();
        let sink = buf.clone();
        let _ = tracing_subscriber::fmt()
            .json()
            .with_env_filter("debug")
            .with_writer(move || Sink(sink.clone()))
            .try_init();
        buf
    })
    .clone()
}

struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The parts of an AS4 message from `from` to our access point, built once so it can be replayed byte for byte.
fn as4_message(env: &Env, from: &Credentials, h: &Header, payload: &str, message_id: &str) -> as4::Sent {
    let meta = UserMessage {
        message_id: message_id.into(),
        timestamp: as4::now(),
        conversation_id: Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    as4::build_user_message(from, &env.st.ap_cert, &meta, sbdh::wrap(h, payload).as_bytes(), "peer.test").unwrap()
}

fn between<'a>(s: &'a str, open: &str, close: &str) -> &'a str {
    let i = s.find(open).map(|i| i + open.len()).unwrap_or(0);
    &s[i..i + s[i..].find(close).unwrap_or(0)]
}

/// Opens an authenticated request that announces a body and then stalls.
async fn stalled(base: &str, path: &str, key: &str) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut s = tokio::net::TcpStream::connect(base.trim_start_matches("http://")).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nContent-Length: 999\r\n\r\n<"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s
}

/// A complete production configuration (files written owner-only), as a lookup table.
fn production_env() -> HashMap<&'static str, String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("asp-mt-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = self_signed("POP000001");
    let write = |name: &str, body: &str| {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p.to_string_lossy().into_owned()
    };
    let k = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    HashMap::from([
        ("PEPPOL_STAGE", "production".into()),
        ("DATABASE_URL", "postgres://u:p@db/asp".into()),
        ("ARCHIVE_KEYS", format!("k1:{k}")),
        ("API_KEY_PEPPER", k.into()),
        ("AP_PUBLIC_URL", "https://ap.example.ae/as4".into()),
        ("PEPPOL_AP_CERT_PATH", write("ap.pem", &cert)),
        ("PEPPOL_AP_KEY_PATH", write("ap.key", &key)),
        ("PEPPOL_AP_TRUST_ROOTS_PATH", write("ap-ca.pem", &cert)),
        ("PEPPOL_SMP_TRUST_ROOTS_PATH", write("smp-ca.pem", &cert)),
        ("FTA_C5_PARTICIPANT", "0242:000773".into()),
        ("SML_SMP_ID", "FISCENVO-SMP".into()),
        ("SMP_CERT_PATH", write("smp.pem", &cert)),
        ("SMP_KEY_PATH", write("smp.key", &key)),
    ])
}

fn load(m: &HashMap<&'static str, String>) -> Result<Config, String> {
    Config::from_lookup(&|n| m.get(n).cloned()).map_err(|e| e.to_string())
}

// ---- T1190 Exploit Public-Facing Application ------------------------------------------------------------------

/// Text that must never reach a caller: internals of the database, the runtime or the build.
fn leaks(body: &str) -> bool {
    ["sqlx", "database", "panicked", "constraint", "/root/", "src/", "RUST_BACKTRACE", "stack backtrace"]
        .iter()
        .any(|w| body.contains(w))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1190_malformed_input_at_every_public_listener_gets_a_plain_refusal() {
    let (smp_cert, smp_key) = self_signed("SMP-TEST");
    let env = need_db!(
        setup_with("mt_t1190", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.smp_public_url = Some("https://smp.example.ae".into());
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    // The AS4 endpoint: anything at all, before and after the security checks.
    let soap = |inner: &str| format!("<S12:Envelope xmlns:S12=\"{}\">{inner}</S12:Envelope>", as4::S12);
    let bodies: Vec<(&str, Vec<u8>)> = vec![
        (as4::SOAP_CT, vec![]),
        (as4::SOAP_CT, b"\x00\xff\xfe garbage".to_vec()),
        (as4::SOAP_CT, b"<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><x>&e;</x>".to_vec()),
        (as4::SOAP_CT, soap("<S12:Header/><S12:Body/>").into_bytes()),
        (as4::SOAP_CT, soap(&"<a>".repeat(200)).into_bytes()),
        ("multipart/related", b"--b\r\n\r\n".to_vec()),
        ("multipart/related; boundary=\"\"", b"----\r\n".to_vec()),
        ("multipart/related; boundary=b", b"--b\r\nContent-Type: application/soap+xml\r\n\r\n<x/>\r\n--b--".to_vec()),
        ("text/plain", b"hello".to_vec()),
        ("", vec![b'<'; 10_000]),
    ];
    for (ct, body) in bodies {
        let (code, answer) = env.as4_post(ct, body).await;
        assert!(code == 200 || (400..500).contains(&code), "{ct}: {code} {answer}");
        assert!(!leaks(&answer), "{ct}: {answer}");
    }
    // The client API with broken requests.
    let raw = |method: reqwest::Method, path: &str, ct: &str, body: &str| {
        env.http
            .request(method, format!("{}{path}", env.api))
            .bearer_auth(&ka)
            .header("Content-Type", ct)
            .body(body.to_string())
            .send()
    };
    for (method, path, ct, body) in [
        (reqwest::Method::POST, "/v1/participants", "application/json", "{"),
        (reqwest::Method::POST, "/v1/participants", "application/json", "{\"identifier\": {\"$gt\": \"\"}}"),
        (reqwest::Method::POST, "/v1/documents", "application/json", "{}"),
        (reqwest::Method::POST, "/v1/documents", "application/xml", "\u{feff}<Invoice"),
        (reqwest::Method::GET, "/v1/documents/not-a-uuid", "", ""),
        (reqwest::Method::GET, "/v1/documents/00000000-0000-0000-0000-000000000000/xml", "", ""),
        (reqwest::Method::GET, "/v1/documents?limit=99999999999999999999", "", ""),
        (reqwest::Method::GET, "/v1/archive/export?from=0000-00-00&to=9999-99-99", "", ""),
        (reqwest::Method::DELETE, "/v1/participants/..%2F..%2Fetc%2Fpasswd", "", ""),
    ] {
        let res = raw(method.clone(), path, ct, body).await.unwrap();
        let code = res.status().as_u16();
        let answer = res.text().await.unwrap();
        assert!((400..500).contains(&code), "{method} {path}: {code} {answer}");
        assert!(!leaks(&answer), "{method} {path}: {answer}");
    }
    // The SMP read API with hostile path segments.
    let (l, smp) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(env.st.clone()));
    for seg in [
        "%",
        "%zz",
        "%00",
        "..%2F..%2Fetc%2Fpasswd",
        "iso6523-actorid-upis%3A%3A0235%3A1001234567'%20OR%20'1'%3D'1",
        "iso6523-actorid-upis%3A%3A0235%3A1001234567%E2%80%AE",
        &"A".repeat(10_000),
        "iso6523-actorid-upis%3A%3A0235%3A1001234567/services/%25",
        "iso6523-actorid-upis%3A%3A0235%3A1001234567/services/x%3A%3Ay",
    ] {
        let res = env.http.get(format!("{smp}/{seg}")).send().await.unwrap();
        let code = res.status().as_u16();
        assert!((400..500).contains(&code), "{seg}: {code}");
    }
    // Still alive and serving.
    assert_eq!(env.get(&ka, "/v1/me").await.0, 200);
}

// ---- T1078 / T1133 Valid Accounts -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1078_a_stolen_key_reaches_only_its_own_client_and_scopes() {
    let env = need_db!(setup("mt_t1078_scope").await);
    let ((a, ka), (_, kb)) = env.seller_and_buyer().await;
    // B gets an invoice of its own (inbound, from A).
    env.submit(&ka, &invoice(1), None).await;
    env.until("B has a document", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await == 1
    })
    .await;
    let stolen = env.key(a, &["documents:read"]).await;
    // Within its scope, A's own documents only.
    assert_eq!(env.get(&stolen, "/v1/documents").await.0, 200);
    assert_eq!(env.submit(&stolen, &invoice(2), None).await.0, 403);
    assert_eq!(
        env.call(&stolen, reqwest::Method::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "x"})))
            .await
            .0,
        403
    );
    assert_eq!(
        env.call(&stolen, reqwest::Method::PUT, "/v1/webhook", Some(json!({"url": "https://e.example/h"}))).await.0,
        403
    );
    assert_eq!(env.get(&stolen, "/v1/archive/export?from=2026-01-01&to=2026-12-31").await.0, 403);
    let (_, mine) = env.get(&kb, "/v1/documents").await;
    for d in mine["items"].as_array().unwrap() {
        assert_eq!(env.get(&stolen, &format!("/v1/documents/{}", d["id"].as_str().unwrap())).await.0, 404);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1078_a_revoked_key_or_a_disabled_client_is_refused_at_once() {
    let env = need_db!(setup("mt_t1078_revoke").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    let key_id = key[5..17].to_string();
    fiscenvo_asp::cli::command(&env.st, "key-revoke", std::slice::from_ref(&key_id)).await.unwrap();
    assert_eq!(env.get(&key, "/v1/me").await.0, 401, "revoked key reused");
    assert!(fiscenvo_asp::cli::command(&env.st, "key-revoke", &[key_id]).await.is_err(), "revoked once");
    // Rotation: a new key works; disabling the client stops every key.
    let fresh = env.key(client, ALL).await;
    assert_eq!(env.get(&fresh, "/v1/me").await.0, 200);
    sqlx::query("UPDATE clients SET disabled = true WHERE id = $1").bind(client).execute(&env.st.db).await.unwrap();
    assert_eq!(env.get(&fresh, "/v1/me").await.0, 401);
}

// ---- T1110 Brute Force ------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1110_every_wrong_key_gets_the_same_answer() {
    let env = need_db!(setup("mt_t1110_same").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let (_, revoked) = env.client("Other", ALL).await;
    fiscenvo_asp::cli::command(&env.st, "key-revoke", &[revoked[5..17].to_string()]).await.unwrap();
    let wrong_secret = format!("{}{}", &key[..18], "0".repeat(64));
    let unknown_id = format!("fasp_abcdefabcdef_{}", "1".repeat(64));
    let mut answers = Vec::new();
    for header in [
        None,
        Some("Basic dXNlcjpwYXNz".to_string()),
        Some("Bearer ".to_string()),
        Some("Bearer fasp_x".to_string()),
        Some(format!("Bearer {wrong_secret}")),
        Some(format!("Bearer {unknown_id}")),
        Some(format!("Bearer {key}0")),
        Some(format!("Bearer {}", key.to_uppercase())),
        Some(format!("Bearer {revoked}")),
    ] {
        let mut r = env.http.get(format!("{}/v1/me", env.api));
        if let Some(h) = &header {
            r = r.header("Authorization", h);
        }
        let res = r.send().await.unwrap();
        answers.push((res.status().as_u16(), res.text().await.unwrap()));
    }
    assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");
    assert_eq!(answers[0].0, 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1110_guessing_a_keys_secret_never_locks_its_owner_out() {
    let env = need_db!(setup_with("mt_t1110_rate", |c| c.rate_limit_per_minute = 3).await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    // Guesses at the secret of a real key id (the id is not secret) and at ids that do not exist: each is a
    // 401; none counts against the key's limit or leaves a row behind (the secret has 256 bits).
    let id = key.split('_').nth(1).unwrap().to_string();
    let guess = |i: usize| format!("fasp_{id}_{i:064x}");
    let mut codes = Vec::new();
    for i in 0..6 {
        codes.push(env.get(&guess(i), "/v1/me").await.0);
        codes.push(env.get(&format!("fasp_abcdefabcdef_{i:064x}"), "/v1/me").await.0);
    }
    assert!(codes.iter().all(|c| *c == 401), "{codes:?}");
    assert_eq!(env.count("SELECT count(*) FROM rate_buckets").await, 0);
    // The owner is not affected; its own limit still holds.
    let owner: Vec<u16> = futures_util::future::join_all((0..5).map(|_| env.get(&key, "/v1/me")))
        .await
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(owner.iter().filter(|c| **c == 200).count(), 3, "{owner:?}");
    assert!(owner.contains(&429), "{owner:?}");
}

// ---- T1557 Adversary-in-the-Middle / T1040 Network Sniffing --------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Reply {
    ReceiptForAnotherMessage,
    ReceiptSignedByAnotherAp,
    ReceiptWithOtherDigests,
    UnsignedReceipt,
    SignedErrorForAnotherMessage,
    Genuine,
}

#[derive(Clone)]
struct FakeAp {
    creds: Arc<Credentials>,
    other: Arc<Credentials>,
    reply: Arc<Mutex<Reply>>,
}

async fn fake_ap(State(f): State<FakeAp>, headers: HeaderMap, body: Bytes) -> axum::response::Response {
    let ct = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let reply = *f.reply.lock().unwrap();
    let answer = tokio::task::spawn_blocking(move || {
        let i = as4::receive(&ct, &body, &f.creds, &|_| Ok(()), Default::default()).expect("our message verifies");
        let id = i.meta.message_id.as_str();
        let refs = &i.signed_references;
        match reply {
            Reply::ReceiptForAnotherMessage => as4::build_receipt(&f.creds, "another@x", refs, "ap"),
            Reply::ReceiptSignedByAnotherAp => as4::build_receipt(&f.other, id, refs, "ap"),
            Reply::ReceiptWithOtherDigests => as4::build_receipt(&f.creds, id, &refs[..1], "ap"),
            Reply::UnsignedReceipt => {
                let r = as4::build_receipt(&f.creds, id, refs, "ap");
                let (s, e) = (r.find("<wsse:Security").unwrap(), r.find("</wsse:Security>").unwrap());
                format!("{}{}", &r[..s], &r[e + "</wsse:Security>".len()..])
            }
            Reply::SignedErrorForAnotherMessage => {
                as4::build_error(&f.creds, Some("another@x"), &EbmsError::other("refused"), "ap")
            }
            Reply::Genuine => as4::build_receipt(&f.creds, id, refs, "ap"),
        }
    })
    .await
    .unwrap();
    ([("content-type", as4::SOAP_CT)], answer).into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1557_only_a_receipt_signed_by_the_receiver_for_this_message_is_delivery_evidence() {
    let (rc, rk) = self_signed("POP000500");
    let f = FakeAp {
        creds: Arc::new(Credentials::from_pem(&rc, &rk).unwrap()),
        other: Arc::new(self_signed_credentials("POP000666")),
        reply: Arc::new(Mutex::new(Reply::Genuine)),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(fake_ap)).with_state(f.clone()));
    let dir = std::env::temp_dir().join(format!("asp-dir-{}.json", Uuid::new_v4()));
    std::fs::write(&dir, json!({ BUYER: { "url": format!("{url}/as4"), "cert_pem": rc } }).to_string()).unwrap();
    let env = need_db!(
        setup_with("mt_t1557", |c| {
            c.directory = Directory::Static { path: dir.to_string_lossy().into() };
            c.fta_reporting = false;
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    for reply in [
        Reply::ReceiptForAnotherMessage,
        Reply::ReceiptSignedByAnotherAp,
        Reply::ReceiptWithOtherDigests,
        Reply::UnsignedReceipt,
        Reply::SignedErrorForAnotherMessage,
    ] {
        *f.reply.lock().unwrap() = reply;
        env.run_jobs().await;
        let v = env.doc(&ka, &id).await;
        assert_eq!(v["state"], "validated", "{reply:?}: neither sent nor failed: {v}");
    }
    *f.reply.lock().unwrap() = Reply::Genuine;
    env.run_jobs().await;
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["state"], "sent", "{v}");
    let ev = env.http.get(format!("{}/v1/documents/{id}/evidence", env.api)).bearer_auth(&ka).send().await.unwrap();
    assert!(ev.text().await.unwrap().contains("NonRepudiationInformation"));
}

#[test]
fn t1557_production_refuses_plain_http_and_unchecked_peers() {
    assert!(load(&production_env()).is_ok());
    for (name, value, mentions) in [
        ("AP_PUBLIC_URL", Some("http://ap.example.ae/as4"), "https"),
        ("PEPPOL_TRUST_ANY", Some("true"), "test-stage setting"),
        ("ALLOW_PRIVATE_NETWORK", Some("true"), "test-stage setting"),
        ("PEPPOL_REVOCATION_CHECK", Some("off"), "revocation"),
        ("PEPPOL_AP_TRUST_ROOTS_PATH", None, "required in production"),
        ("PEPPOL_SMP_TRUST_ROOTS_PATH", None, "required in production"),
        ("PEPPOL_DIRECTORY", Some("static:/tmp/d.json"), "static"),
    ] {
        let mut m = production_env();
        match value {
            Some(v) => m.insert(name, v.into()),
            None => m.remove(name),
        };
        let e = load(&m).expect_err(name);
        assert!(e.contains(mentions), "{name}: {e}");
    }
}

#[test]
fn t1557_outbound_tls_certificates_are_always_validated() {
    // No code path turns certificate or host name checks off.
    for path in sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")) {
        let text = std::fs::read_to_string(&path).unwrap();
        for bad in ["danger_accept_invalid_certs", "danger_accept_invalid_hostnames", "tls_built_in_root_certs(false)"]
        {
            assert!(!text.contains(bad), "{}: {bad}", path.display());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1040_documents_cross_the_network_encrypted() {
    let env = need_db!(setup("mt_t1040").await);
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let sent = as4_message(&env, &peer, &h, &invoice(1), &new_message_id());
    let wire = String::from_utf8_lossy(&sent.body);
    for plain in ["INV-2026-0001", "Falcon Trading", "AE070331234567890123456", "1050.00"] {
        assert!(!wire.contains(plain), "{plain} visible on the wire");
    }
}

// ---- T1565 Data Manipulation ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1565_a_message_altered_in_transit_is_refused_and_nothing_is_stored() {
    let env = need_db!(setup("mt_t1565_transit").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    let (sbdh_id,): (String,) = sqlx::query_as("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let peer = self_signed_credentials("POP000222");
    let invoice_h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (mls_h, mls_x) = mls_message("000001", &sbdh_id, peppol::mls::Code::Rejected);
    let tdd_h = Header {
        document_type: peppol::sbdh::Id::new(fiscenvo_asp::tdd::DOCUMENT_TYPE_SCHEME, fiscenvo_asp::tdd::DOCUMENT_TYPE),
        standard: fiscenvo_asp::tdd::TDD_NS.into(),
        doc_type: "TaxData".into(),
        ..invoice_h.clone()
    };
    let docs_before = env.count("SELECT count(*) FROM documents").await;
    // An invoice, an MLS and a TDD-carrying SBD, each altered after signing: in the encrypted payload, in a signed
    // header, and in the signature itself.
    for (from, h, payload) in [
        (&peer, &invoice_h, invoice(2)),
        (env.st.ap.as_deref().unwrap(), &mls_h, mls_x.clone()),
        (&peer, &tdd_h, "<pxs:TaxData xmlns:pxs=\"urn:peppol:schema:taxdata:1.0\"/>".to_string()),
    ] {
        let sent = as4_message(&env, from, h, &payload, &new_message_id());
        let mut parts = peppol::mime::parse(&sent.content_type, &sent.body, 10).unwrap();
        let mut payload_flipped = parts.clone();
        let n = payload_flipped[1].body.len();
        payload_flipped[1].body[n / 2] ^= 1;
        let soap = String::from_utf8(parts[0].body.clone()).unwrap();
        parts[0].body = soap.replacen("<eb:ConversationId>", "<eb:ConversationId>x", 1).into_bytes();
        let header_edited = parts.clone();
        let mut sig = soap.clone();
        let at = sig.find("<ds:SignatureValue>").unwrap() + 30;
        sig.replace_range(at..at + 1, if &sig[at..at + 1] == "A" { "B" } else { "A" });
        parts[0].body = sig.into_bytes();
        for (what, p) in [("payload", payload_flipped), ("header", header_edited), ("signature", parts)] {
            let (ct, body) = peppol::mime::build(&p);
            let (_, answer) = env.as4_post(&ct, body).await;
            let code = ebms_code(&answer);
            assert!(matches!(code.as_deref(), Some("EBMS:0101" | "EBMS:0102")), "{what} of {}: {answer}", h.doc_type);
        }
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, docs_before);
    assert_eq!(env.doc(&ka, &id).await["state"], "sent", "the altered MLS changed nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1565_sealed_rows_cannot_be_moved_or_edited_in_the_database() {
    let env = need_db!(setup("mt_t1565_stored").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let first = env.submit(&ka, &invoice(1), None).await.1["id"].as_str().unwrap().to_string();
    let second = env.submit(&ka, &invoice(2), None).await.1["id"].as_str().unwrap().to_string();
    let (a, b) = (Uuid::parse_str(&first).unwrap(), Uuid::parse_str(&second).unwrap());
    let read = async |id: &str, part: &str| {
        let res = env.http.get(format!("{}/v1/documents/{id}/{part}", env.api)).bearer_auth(&ka).send().await.unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    };
    assert!(read(&second, "xml").await.1.contains("INV-2026-0002"));
    // Someone with database access copies the first invoice's sealed payload over the second's.
    sqlx::query("UPDATE documents SET payload = (SELECT payload FROM documents WHERE id = $1) WHERE id = $2")
        .bind(a)
        .bind(b)
        .execute(&env.st.db)
        .await
        .unwrap();
    let (code, body) = read(&second, "xml").await;
    assert!(code >= 500 && !body.contains("INV-2026-0001"), "{code} {body}");
    // Into another column of the same row, and one flipped byte.
    sqlx::query("UPDATE documents SET tdd = payload WHERE id = $1").bind(a).execute(&env.st.db).await.unwrap();
    let (code, body) = read(&first, "tdd").await;
    assert!(code >= 500 && !body.contains("INV-2026-0001"), "{code} {body}");
    sqlx::query("UPDATE documents SET payload = set_byte(payload, 40, get_byte(payload, 40) # 1) WHERE id = $1")
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert!(read(&first, "xml").await.0 >= 500);
}

// ---- T1499 / T1498 Endpoint and Network Denial of Service ------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1499_a_flood_is_shed_at_once_and_stalled_uploads_are_cut_off() {
    let env = need_db!(
        setup_with("mt_t1499_flood", |c| {
            c.max_concurrent_requests = 2;
            c.request_timeout = Duration::from_secs(1);
        })
        .await
    );
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let _held = (stalled(&env.api, "/v1/documents", &key).await, stalled(&env.api, "/v1/documents", &key).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t = Instant::now();
    let res = env.http.get(format!("{}/v1/me", env.api)).bearer_auth(&key).send().await.unwrap();
    assert_eq!(res.status(), 503);
    assert!(res.headers().contains_key("retry-after"));
    assert!(t.elapsed() < Duration::from_millis(500), "shed at once, not queued");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(env.get(&key, "/v1/me").await.0, 200, "slots freed by the timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1499_oversized_bodies_are_refused() {
    let env = need_db!(setup("mt_t1499_size").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    // Documents: MAX_DOCUMENT_BYTES (5 MiB here). JSON: 64 KiB. AS4: twice the document limit plus 1 MiB.
    let big = |n: usize| "x".repeat(n);
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&key)
        .header("Content-Type", "application/xml")
        .body(big(6 * 1024 * 1024))
        .send()
        .await;
    assert!(res.map(|r| r.status() == 413).unwrap_or(true));
    let json_body = json!({ "identifier": SELLER, "name": big(70 * 1024) });
    assert_eq!(env.call(&key, reqwest::Method::POST, "/v1/participants", Some(json_body)).await.0, 413);
    let res = env.http.post(&env.as4).header("Content-Type", as4::SOAP_CT).body(big(12 * 1024 * 1024)).send().await;
    assert!(res.map(|r| r.status() == 413).unwrap_or(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1499_a_decompression_bomb_at_the_access_point_is_refused() {
    let env = need_db!(setup("mt_t1499_bomb").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    // 12 MB of spaces compress to about 12 KB; the payload may expand to MAX_DOCUMENT_BYTES (5 MiB) only.
    let bomb = vec![b' '; 12 * 1024 * 1024];
    let t = Instant::now();
    let (_, answer) = env.as4_send_sbd(&peer, &h, &bomb, &new_message_id()).await;
    assert_eq!(ebms_code(&answer).as_deref(), Some("EBMS:0303"), "{answer}");
    assert!(t.elapsed() < Duration::from_secs(20));
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1499_signed_smp_answers_are_served_from_the_cache() {
    let (smp_cert, smp_key) = self_signed("SMP-TEST");
    let env = need_db!(
        setup_with("mt_t1499_smp", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.smp_public_url = Some("https://smp.example.ae".into());
        })
        .await
    );
    env.seller_and_buyer().await;
    let (l, url) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(env.st.clone()));
    let doctype = peppol::sbdh::Id::new(
        peppol::smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1*::2.1",
    );
    let path = peppol::smp::service_metadata_url(&url, &peppol::sbdh::Id::participant(SELLER), &doctype);
    let first = env.http.get(&path).send().await.unwrap().text().await.unwrap();
    let t = Instant::now();
    for _ in 0..50 {
        assert_eq!(env.http.get(&path).send().await.unwrap().text().await.unwrap(), first);
    }
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert_eq!(env.st.cache.local_len(), 1, "one signature for 51 answers");
}

// ---- T1499.004 Application or System Exploitation ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1499_004_xml_bombs_are_refused_before_any_expansion() {
    let env = need_db!(setup("mt_t1499_004").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let laughs = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE lolz [<!ENTITY lol \"lol\">{}]><Invoice>&lol9;</Invoice>",
        (1..10).map(|i| format!("<!ENTITY lol{i} \"{}\">", format!("&lol{};", i - 1).repeat(10))).collect::<String>()
    );
    let t = Instant::now();
    let (code, v) = env.submit(&ka, &laughs, None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-xml")), "{v}");
    let (_, answer) = env.as4_post(as4::SOAP_CT, laughs.into_bytes()).await;
    assert_eq!(ebms_code(&answer).as_deref(), Some("EBMS:0009"), "{answer}");
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[test]
fn t1499_004_nesting_node_and_namespace_floods_are_refused_quickly() {
    use peppol::xml::Document;
    let deep = format!("{}{}", "<a>".repeat(100_000), "</a>".repeat(100_000));
    let nodes = format!("<r>{}</r>", "<a/>".repeat(peppol::xml::MAX_NODES));
    let names: String = (0..300).map(|i| format!("<e xmlns:p{i}='urn:p'/>")).collect();
    let long_uri = format!("<r xmlns:p='urn:{}'/>", "x".repeat(1000));
    let attrs = format!("<r {}/>", (0..300).map(|i| format!("a{i}='1'")).collect::<Vec<_>>().join(" "));
    // Each flood is refused by a budget checked while reading (the node count by one scan before any node is
    // built), so its cost is one pass over the text. The bound is generous for a slow debug build on a small CI
    // runner; quadratic work on these inputs would take minutes.
    for (what, doc) in [
        ("depth", deep),
        ("nodes", nodes),
        ("namespaces", format!("<r>{names}</r>")),
        ("uri", long_uri),
        ("attributes", attrs),
    ] {
        let t = Instant::now();
        assert!(Document::parse(&doc).is_err(), "{what}");
        assert!(t.elapsed() < Duration::from_secs(2), "{what}: {:?}", t.elapsed());
    }
}

#[test]
fn t1499_004_canonicalisation_stays_linear_with_hostile_namespaces() {
    use peppol::c14n::{Mode, canonicalize};
    // A hostile SMP answer's shape: 250 long declarations on the root and 30 000 children.
    let decls: String = (0..250).map(|i| format!(" xmlns:p{i}=\"urn:{}{i}\"", "x".repeat(500))).collect();
    let d = peppol::xml::Document::parse(&format!("<r{decls}>{}</r>", "<a/>".repeat(30_000))).unwrap();
    for mode in [Mode::Inclusive, Mode::Exclusive(&[])] {
        let t = Instant::now();
        canonicalize(&d, d.root, mode, None);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }
}

#[test]
fn t1499_004_mime_boundary_search_stays_fast_on_adversarial_bodies() {
    // 20 MB (the largest AS4 body is twice MAX_DOCUMENT_BYTES plus 1 MiB) of near-misses of a 70-character
    // boundary: every position matches 69 characters before failing.
    let boundary = format!("{}x", "-".repeat(69));
    let ct = format!("multipart/related; boundary=\"{boundary}\"");
    for body in
        [vec![b'-'; 20 * 1024 * 1024], format!("\n--{}", "-".repeat(68)).into_bytes().repeat(20 * 1024 * 1024 / 71)]
    {
        let t = Instant::now();
        assert!(peppol::mime::parse(&ct, &body, 16).is_err());
        let took = t.elapsed();
        eprintln!("MIME scan of {} bytes: {took:?}", body.len());
        assert!(took < Duration::from_secs(10), "{took:?}");
    }
}

#[test]
fn t1499_004_no_regular_expressions_run_on_input() {
    // Backtracking regex blowups need a regex engine applied to untrusted text; the service has none of its own (the official
    // rules in third_party/ run on the `regex` crate, in linear time).
    for dir in ["src", "../peppol/src"] {
        for path in sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(dir)) {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("Regex::new") && !text.contains("regex::"), "{}", path.display());
        }
    }
}

/// Every Rust source file below `dir` (modules may be directories).
fn sources(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(sources(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    assert!(!out.is_empty());
    out
}

// ---- T1020 / T1041 Exfiltration -----------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1020_no_secret_or_document_content_reaches_the_logs_or_another_client() {
    let logs = logs();
    let env = need_db!(setup("mt_t1020").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let (_, wa) = env.call(&ka, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    let (_, wb) = env.call(&kb, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    let (secret_a, secret_b) = (wa["secret"].as_str().unwrap().to_string(), wb["secret"].as_str().unwrap().to_string());
    // A full round trip: A sends to B, B acknowledges, the FTA confirms both reports.
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent and confirmed", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    // Search terms in a query string are client data too (request spans name the route, not the URI).
    let (_, found) = env.get(&ka, "/v1/documents?number=INV-2026-0001").await;
    assert_eq!(found["items"].as_array().map(Vec::len), Some(1));
    let bid = inbox["items"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(env.call(&kb, reqwest::Method::POST, &format!("/v1/documents/{bid}/acknowledge"), None).await.0, 200);
    env.until("webhooks delivered", async || {
        env.count("SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL").await == 0
    })
    .await;
    // Nothing secret or contentful in the logs.
    let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    assert!(text.len() > 1000, "the subscriber captured the service's logs");
    use base64::Engine;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    for secret in [
        ka.as_str(),
        &ka[18..],
        kb.as_str(),
        &kb[18..],
        secret_a.as_str(),
        secret_b.as_str(),
        &b64(&[9u8; 32]),
        &b64(&[7u8; 32]),
        "INV-2026-0001",
        "Falcon Trading L.L.C",
        "Oasis Retail LLC",
        "AE070331234567890123456",
        "100123456700003",
        "Installation service",
        "PRIVATE KEY",
    ] {
        assert!(!text.contains(secret), "{secret} appears in the logs");
    }
    // Webhooks: each client's deliveries are signed with its own secret and name only its own documents.
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let hooks = env.hooks.lock().unwrap().clone();
    let mut seen = (0, 0);
    for (sig, body) in &hooks {
        let v: Value = serde_json::from_slice(body).unwrap();
        let doc = v["data"]["id"].as_str().unwrap_or("").to_string();
        if fiscenvo_asp::crypto::verify_webhook(secret_a.as_bytes(), sig, body, now, 300) {
            seen.0 += 1;
            assert_ne!(doc, bid, "B's document in A's webhook");
        } else {
            assert!(fiscenvo_asp::crypto::verify_webhook(secret_b.as_bytes(), sig, body, now, 300));
            seen.1 += 1;
            assert_ne!(doc, id, "A's document in B's webhook");
        }
        assert!(!String::from_utf8_lossy(body).contains("INV-2026-0001"), "webhooks carry no document content");
    }
    assert!(seen.0 > 0 && seen.1 > 0, "{seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1213_the_archive_gives_each_client_its_own_documents_only() {
    let env = need_db!(setup("mt_t1213").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.until("received by B", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await == 1
    })
    .await;
    let export = async |key: &str| {
        let url = format!("{}/v1/archive/export?{}", env.api, common::around_now());
        let text = env.http.get(url).bearer_auth(key).send().await.unwrap().text().await.unwrap();
        text.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let (a, b) = (export(&ka).await, export(&kb).await);
    assert_eq!(a, vec![id.clone()]);
    assert_eq!(b.len(), 1);
    assert_ne!(b[0], id, "B's copy is B's own row");
}

// ---- T1552 Unsecured Credentials ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1552_api_keys_and_webhook_secrets_are_not_stored_in_clear() {
    let env = need_db!(setup("mt_t1552_db").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let (_, w) = env.call(&key, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    let secret = w["secret"].as_str().unwrap();
    let (hash, scopes): (Vec<u8>, Vec<String>) =
        sqlx::query_as("SELECT hash, scopes FROM api_keys WHERE client_id = $1")
            .bind(client)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(hash.len(), 32, "an HMAC-SHA256, not the key");
    assert!(!String::from_utf8_lossy(&hash).contains(&key[18..]) && !scopes.is_empty());
    let (sealed,): (Vec<u8>,) = sqlx::query_as("SELECT webhook_secret FROM clients WHERE id = $1")
        .bind(client)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains(&secret[6..]));
    // The webhook secret is shown once; /v1/me does not repeat it.
    assert!(!env.get(&key, "/v1/me").await.1.to_string().contains(secret));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1552_documents_are_sealed_at_rest() {
    let env = need_db!(setup("mt_t1552_rows").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    env.submit(&ka, &invoice(1), None).await;
    let rows: Vec<(Vec<u8>, Option<Vec<u8>>)> =
        sqlx::query_as("SELECT payload, errors FROM documents").fetch_all(&env.st.db).await.unwrap();
    for (payload, _) in rows {
        let raw = String::from_utf8_lossy(&payload);
        assert!(!raw.contains("INV-2026") && !raw.contains("Falcon"), "a database dump shows no invoice");
    }
}

#[test]
fn t1552_key_files_and_debug_output_keep_secrets() {
    use std::os::unix::fs::PermissionsExt;
    let m = production_env();
    let cfg = load(&m).unwrap();
    let debug = format!("{cfg:?}");
    for secret in ["AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "PRIVATE KEY", "u:p@db"] {
        assert!(!debug.contains(secret), "{secret} in {debug}");
    }
    std::fs::set_permissions(&m["PEPPOL_AP_KEY_PATH"], std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load(&m).unwrap_err().contains("readable by every user"));
}

#[test]
fn t1552_no_secrets_are_committed() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let Ok(out) = std::process::Command::new("git").arg("-C").arg(&root).args(["ls-files", "-z"]).output() else {
        eprintln!("git not available, skipping");
        return;
    };
    let private_key = format!("{} KEY-----", "PRIVATE");
    let hex_run = |s: &str, n: usize| s.len() >= n && s.as_bytes()[..n].iter().all(u8::is_ascii_hexdigit);
    for name in String::from_utf8_lossy(&out.stdout).split('\0').filter(|n| !n.is_empty()) {
        let lower = name.to_ascii_lowercase();
        assert!(
            !(lower.ends_with(".pem")
                || lower.ends_with(".key")
                || lower.ends_with(".p12")
                || lower.starts_with("secrets/"))
                && !(lower.rsplit('/').next().unwrap().starts_with(".env") && !lower.ends_with(".env.example")),
            "{name} must not be committed"
        );
        let Ok(text) = std::fs::read_to_string(root.join(name)) else { continue };
        assert!(!text.contains(&private_key), "{name} contains a private key");
        for (i, _) in text.match_indices("fasp_") {
            let rest = &text[i + 5..];
            assert!(
                !(hex_run(rest, 12) && rest[12..].starts_with('_') && hex_run(&rest[13..], 64)),
                "{name}: an API key"
            );
        }
        for (i, _) in text.match_indices("whsec_") {
            assert!(!hex_run(&text[i + 6..], 64), "{name}: a webhook secret");
        }
    }
}

// ---- T1071 Application Layer Protocol abuse (replay) --------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1071_a_replayed_message_is_stored_once_and_answered_with_the_same_receipt() {
    let env = need_db!(setup("mt_t1071_replay").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let xml = invoice(1);
    let sent = as4_message(&env, &peer, &h, &xml, &new_message_id());
    let (_, first) = env.as4_post(&sent.content_type, sent.body.clone()).await;
    let (_, again) = env.as4_post(&sent.content_type, sent.body.clone()).await;
    let nri = |r: &str| between(r, "<ebbp:NonRepudiationInformation>", "</ebbp:NonRepudiationInformation>").to_string();
    assert!(first.contains("eb:Receipt") && !nri(&first).is_empty(), "{first}");
    assert_eq!(nri(&first), nri(&again), "the same evidence for the same message");
    // The same SBD under a new MessageId: still one document.
    let (_, third) = env.as4_send(&peer, &h, &xml, &new_message_id()).await;
    assert!(third.contains("eb:Receipt"), "{third}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    // The MessageId again with other content: refused.
    let other = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (_, reuse) = env.as4_send(&peer, &other, &invoice(2), &sent.message_id).await;
    assert_eq!(ebms_code(&reuse).as_deref(), Some("EBMS:0003"), "{reuse}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
}

#[test]
fn t1071_a_replayed_webhook_is_refused_outside_the_window() {
    use fiscenvo_asp::crypto::{verify_webhook, webhook_signature};
    let (secret, body) = (b"whsec_test".as_slice(), br#"{"type":"document.updated"}"#.as_slice());
    let signed_at = 1_800_000_000;
    let header = webhook_signature(secret, signed_at, body);
    assert!(verify_webhook(secret, &header, body, signed_at + 299, 300));
    assert!(!verify_webhook(secret, &header, body, signed_at + 301, 300), "replayed after the window");
    assert!(!verify_webhook(secret, &header, body, signed_at - 301, 300), "from the future");
    assert!(
        !verify_webhook(
            secret,
            &header.replace(&signed_at.to_string(), &(signed_at + 300).to_string()),
            body,
            signed_at + 301,
            300
        ),
        "timestamp moved"
    );
}

// ---- T1046 Network Service Discovery through SSRF ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1046_webhooks_cannot_reach_the_private_network_even_through_dns() {
    let env = need_db!(setup_with("mt_t1046", |c| c.allow_private_network = false).await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    for url in [
        "https://127.0.0.1/h",
        "https://169.254.169.254/latest/meta-data",
        "https://[::1]/h",
        "https://10.0.0.1/h",
        "http://erp.example.com/h",
    ] {
        assert_eq!(
            env.call(&key, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": url }))).await.0,
            400,
            "{url}"
        );
    }
    // A name that resolves to loopback passes the URL check but never gets a connection.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let hits = Arc::new(Mutex::new(0));
    let h2 = hits.clone();
    tokio::spawn(async move {
        while let Ok((_s, _)) = l.accept().await {
            *h2.lock().unwrap() += 1;
        }
    });
    let url = format!("https://localhost:{port}/h");
    assert_eq!(env.call(&key, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": url }))).await.0, 200);
    let event = Uuid::new_v4();
    sqlx::query("INSERT INTO webhook_events (id, client_id, event, payload) VALUES ($1, $2, 'test', $3)")
        .bind(event)
        .bind(client)
        .bind(env.st.vault.seal(&format!("webhook:{event}"), b"{}"))
        .execute(&env.st.db)
        .await
        .unwrap();
    let r = fiscenvo_asp::webhooks::deliver(&env.st, event).await;
    assert!(r.is_err(), "{r:?}");
    assert_eq!(*hits.lock().unwrap(), 0, "no connection to the private address");
}

// ---- T1059 Command and Scripting Interpreter ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1059_signatures_cannot_carry_xpath_or_xslt_programs() {
    let env = need_db!(setup("mt_t1059").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let sent = as4_message(&env, &peer, &h, &invoice(1), &new_message_id());
    for transform in [
        "http://www.w3.org/TR/1999/REC-xpath-19991116",
        "http://www.w3.org/TR/1999/REC-xslt-19991116",
        "http://www.w3.org/2002/06/xmldsig-filter2",
    ] {
        let mut parts = peppol::mime::parse(&sent.content_type, &sent.body, 10).unwrap();
        let soap = String::from_utf8(parts[0].body.clone()).unwrap();
        parts[0].body = soap
            .replacen(
                "http://www.w3.org/2001/10/xml-exc-c14n#\"/></ds:Transforms>",
                &format!("{transform}\"/></ds:Transforms>"),
                1,
            )
            .into_bytes();
        let (ct, body) = peppol::mime::build(&parts);
        let (_, answer) = env.as4_post(&ct, body).await;
        assert!(matches!(ebms_code(&answer).as_deref(), Some("EBMS:0103" | "EBMS:0101")), "{transform}: {answer}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

// ---- Partners (docs/PARTNERS.md) ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1078_partner_a_leaked_partner_key_cannot_go_live_read_documents_or_hide() {
    let env = need_db!(setup("mt_t1078_partner").await);
    let (partner, leaked) = env.partner("Desert ERP", false).await;
    let (_, hook) =
        env.call(&leaked, reqwest::Method::PUT, "/v1/partner/webhook", Some(json!({ "url": env.hook_url }))).await;
    let secret = hook["secret"].as_str().unwrap().to_string();
    // The partner's real customer, created by the operator, with its own key and documents.
    let customer = op(&env, "client-create", &["Falcon Trading", "production", &partner.to_string()]).await;
    let customer_key = op(&env, "key-create", &[&customer]).await;
    env.registered(Uuid::parse_str(&customer).unwrap(), SELLER).await;
    let (code, d) = env.submit(&customer_key, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    // What the attacker can do with the leaked key: sandbox clients only, no documents, no verification.
    let call = |m: reqwest::Method, path: String, body: Option<Value>| {
        let (env, key) = (&env, leaked.clone());
        async move { env.call(&key, m, &path, body).await }
    };
    assert_eq!(
        call(reqwest::Method::POST, "/v1/partner/clients".into(), Some(json!({ "name": "x", "sandbox": false })))
            .await
            .0,
        403
    );
    for path in [
        format!("/v1/partner/clients/{customer}/documents"),
        format!("/v1/documents/{}", d["id"].as_str().unwrap()),
        "/v1/archive/export?from=2026-01-01&to=2026-12-31".to_string(),
    ] {
        assert!(matches!(call(reqwest::Method::GET, path.clone(), None).await.0, 401 | 404), "{path}");
    }
    // It can issue a key for the customer: the partner hears it at once and the audit log names the key used.
    let (code, k) = call(
        reqwest::Method::POST,
        format!("/v1/partner/clients/{customer}/keys"),
        Some(json!({ "scopes": ["documents:read"] })),
    )
    .await;
    assert_eq!(code, 201);
    let stolen = k["key"].as_str().unwrap().to_string();
    env.until("key.created", async || {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        env.hooks.lock().unwrap().iter().any(|(sig, b)| {
            fiscenvo_asp::crypto::verify_webhook(secret.as_bytes(), sig, b, now, 300)
                && serde_json::from_slice::<Value>(b)
                    .is_ok_and(|v| v["type"] == "key.created" && v["data"]["key_id"] == k["id"])
        })
    })
    .await;
    let audit = op(&env, "partner-audit", &[&partner.to_string()]).await;
    let line = audit.lines().find(|l| l.contains("\tkey.create\t")).unwrap();
    assert!(
        line.contains(&format!("partner_key:{}", &leaked[13..25])) && line.contains(k["id"].as_str().unwrap()),
        "{line}"
    );
    // The operator revokes the partner key and the key it issued: both stop at once.
    op(&env, "partner-key-revoke", &[&leaked[13..25]]).await;
    op(&env, "key-revoke", &[k["id"].as_str().unwrap()]).await;
    assert_eq!(env.get(&leaked, "/v1/partner/me").await.0, 401);
    assert_eq!(env.get(&stolen, "/v1/me").await.0, 401);
    assert_eq!(env.get(&customer_key, "/v1/me").await.0, 200, "the customer's own key goes on");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1110_partner_enumerating_keys_learns_nothing() {
    let env = need_db!(setup_with("mt_t1110_partner", |c| c.cluster.partner_rate_limit_per_minute = 5).await);
    let (_, a) = env.partner("Desert ERP", true).await;
    let (_, b) = env.partner("Gulf Ledger", true).await;
    // Through the partner API, another partner's real client key id answers like a made-up one.
    let (ca, _) = env.sandbox_client(&a, "Falcon (test)").await;
    let (_, ka) = env.call(&a, reqwest::Method::POST, &format!("/v1/partner/clients/{ca}/keys"), Some(json!({}))).await;
    let (cb, _) = env.sandbox_client(&b, "Oasis (test)").await;
    let probe = |key_id: String| {
        let (env, b, cb) = (&env, b.clone(), cb.clone());
        async move { env.call(&b, reqwest::Method::DELETE, &format!("/v1/partner/clients/{cb}/keys/{key_id}"), None).await }
    };
    let real = probe(ka["id"].as_str().unwrap().to_string()).await;
    let made_up = probe("0123456789ab".to_string()).await;
    assert_eq!(real, made_up);
    assert_eq!(real.0, 404);
    // Made-up partner key ids: one answer each, the same answer.
    let mut answers = std::collections::HashSet::new();
    for _ in 0..20 {
        let id = fiscenvo_asp::crypto::hex(&fiscenvo_asp::crypto::random_bytes::<6>());
        let res = env
            .http
            .get(format!("{}/v1/partner/me", env.api))
            .bearer_auth(format!("fasp_partner_{id}_{}", "b".repeat(64)))
            .send()
            .await
            .unwrap();
        answers.insert((res.status().as_u16(), res.text().await.unwrap()));
    }
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers.iter().next().unwrap().0, 401);
    // Guessing the secret of a known partner key id (ids are not secret) is a 401 each time and never uses up
    // that key's limit: its owner keeps working.
    let guess = format!("fasp_partner_{}_{}", &a[13..25], "c".repeat(64));
    let mut codes = Vec::new();
    for _ in 0..8 {
        codes.push(env.get(&guess, "/v1/partner/me").await.0);
    }
    assert_eq!(codes, [401; 8]);
    assert_eq!(env.get(&a, "/v1/partner/me").await.0, 200, "the owner is not locked out");
    // The made-up and guessed ids left no rate-limit rows: the two real partner keys' only.
    assert_eq!(env.count("SELECT count(*) FROM rate_buckets WHERE key LIKE 'partner:%'").await, 2);
}
