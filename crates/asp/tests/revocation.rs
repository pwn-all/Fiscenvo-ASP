//! Revocation in the service: OCSP first, the CRL as fallback, hard-fail by default and soft-fail when asked
//! (test stage), answers cached by their own validity in the cache every replica shares and checked again on
//! every use, the leader's refresh, and the SSRF guard on responder URLs. A fake OCSP responder and CRL
//! distribution point run here, answering for a test CA. Needs DATABASE_URL_TEST; skipped otherwise.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use common::*;
use fiscenvo_asp::config::{Config, RevocationMethod};
use fiscenvo_asp::transport::{self, SendError, TrustError, trust};
use fiscenvo_asp::{AppState, revocation};
use peppol::cert::{Cert, Credentials};
use peppol::testpki::{OcspOptions, TestCa, TestStatus};

#[derive(Clone, Copy, PartialEq)]
enum Ocsp {
    Good,
    Revoked,
    Unknown,
    BadSignature,
    Stale,
    Delegated,
    Down,
    TryLater,
    Huge,
    NoNextUpdate,
}

#[derive(Clone)]
struct Responder {
    ca: Arc<TestCa>,
    delegate: Arc<Credentials>,
    ocsp: Arc<Mutex<Ocsp>>,
    /// None: the CRL distribution point answers 500.
    crl_revokes: Arc<Mutex<Option<Vec<u64>>>>,
    ocsp_calls: Arc<AtomicU64>,
    crl_calls: Arc<AtomicU64>,
}

async fn answer_ocsp(State(r): State<Responder>, body: Bytes) -> axum::response::Response {
    r.ocsp_calls.fetch_add(1, Ordering::SeqCst);
    let now = fiscenvo_asp::now_secs();
    let mode = *r.ocsp.lock().unwrap();
    let mut o = OcspOptions::default();
    match mode {
        Ocsp::Down => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Ocsp::TryLater => return peppol::testpki::ocsp_try_later().into_response(),
        Ocsp::Huge => return vec![0u8; 200 * 1024].into_response(),
        Ocsp::Good => {}
        Ocsp::Revoked => o.status = TestStatus::Revoked(now - 3600),
        Ocsp::Unknown => o.status = TestStatus::Unknown,
        Ocsp::BadSignature => o.corrupt_signature = true,
        Ocsp::Stale => (o.this_update, o.next_update) = (now - 7200, Some(now - 3600)),
        Ocsp::Delegated => o.signer = Some(&r.delegate),
        Ocsp::NoNextUpdate => o.next_update = None,
    }
    ([("content-type", "application/ocsp-response")], r.ca.ocsp_response(&body, &o)).into_response()
}

async fn answer_crl(State(r): State<Responder>) -> axum::response::Response {
    r.crl_calls.fetch_add(1, Ordering::SeqCst);
    match r.crl_revokes.lock().unwrap().clone() {
        Some(serials) => r.ca.crl(&serials).into_response(),
        None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// A test CA with a responder and a distribution point; returns them and their URLs.
async fn responder() -> (Responder, String, String) {
    let ca = TestCa::new("Peppol test AP CA");
    let delegate = ca.ocsp_responder("Peppol test OCSP responder", true, true);
    let r = Responder {
        ca: Arc::new(ca),
        delegate: Arc::new(delegate),
        ocsp: Arc::new(Mutex::new(Ocsp::Good)),
        crl_revokes: Arc::new(Mutex::new(Some(vec![]))),
        ocsp_calls: Default::default(),
        crl_calls: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/ocsp", post(answer_ocsp)).route("/ap.crl", get(answer_crl)).with_state(r.clone()));
    (r, format!("{url}/ocsp"), format!("{url}/ap.crl"))
}

fn with_ca(ca: &TestCa, methods: Vec<RevocationMethod>) -> impl FnOnce(&mut Config) {
    let pem = ca.pem.clone();
    move |c: &mut Config| {
        c.revocation_check = true;
        c.trust_any = false;
        c.ap_trust_roots_pem = Some(pem);
        c.cluster.revocation_methods = methods;
    }
}

fn cert(r: &Responder, serial: u64, ocsp: Option<&str>, crl: Option<&str>) -> Cert {
    Cert::from_pem(&r.ca.issue_with_ocsp(&format!("POP{serial:06}"), serial, ocsp, crl).0).unwrap()
}

const BOTH: fn() -> Vec<RevocationMethod> = || vec![RevocationMethod::Ocsp, RevocationMethod::Crl];

async fn check(st: &AppState, c: &Cert) -> Result<(), TrustError> {
    trust(st, st.ap_trust.as_ref(), c).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ocsp_decides_first_and_the_crl_answers_when_ocsp_cannot() {
    let (r, ocsp, crl) = responder().await;
    let env = need_db!(setup_with("rev_order", with_ca(&r.ca, BOTH())).await);
    // Good: decided by OCSP, cached by nextUpdate (a second check asks nobody).
    let c1 = cert(&r, 1, Some(&ocsp), Some(&crl));
    check(&env.st, &c1).await.unwrap();
    check(&env.st, &c1).await.unwrap();
    assert_eq!((r.ocsp_calls.load(Ordering::SeqCst), r.crl_calls.load(Ordering::SeqCst)), (1, 0));
    assert_eq!(env.st.metrics.revocation_ocsp.load(Ordering::Relaxed), 2);
    // Revoked by OCSP: final, the CRL is not asked.
    *r.ocsp.lock().unwrap() = Ocsp::Revoked;
    let e = check(&env.st, &cert(&r, 2, Some(&ocsp), Some(&crl))).await.unwrap_err();
    assert!(matches!(&e, TrustError::Untrusted(m) if m.contains("revoked") && m.contains("OCSP")), "{e}");
    assert_eq!(r.crl_calls.load(Ordering::SeqCst), 0);
    // Unknown to the responder: the CRL decides (good here, revoked for serial 4).
    *r.ocsp.lock().unwrap() = Ocsp::Unknown;
    check(&env.st, &cert(&r, 3, Some(&ocsp), Some(&crl))).await.unwrap();
    assert_eq!(env.st.metrics.revocation_crl.load(Ordering::Relaxed), 1);
    *r.crl_revokes.lock().unwrap() = Some(vec![4]);
    env.st.cache.forget_local(&format!("crl:{crl}"));
    sqlx::query("DELETE FROM shared_cache WHERE key LIKE 'crl:%'").execute(&env.st.db).await.unwrap();
    let e = check(&env.st, &cert(&r, 4, Some(&ocsp), Some(&crl))).await.unwrap_err();
    assert!(matches!(&e, TrustError::Untrusted(m) if m.contains("revoked") && m.contains("CRL")), "{e}");
    // A certificate that names neither: not trusted (not a retry).
    assert!(matches!(check(&env.st, &cert(&r, 5, None, None)).await, Err(TrustError::Untrusted(_))));
    // A delegated responder the CA authorised (id-kp-OCSPSigning) may answer.
    *r.ocsp.lock().unwrap() = Ocsp::Delegated;
    check(&env.st, &cert(&r, 6, Some(&ocsp), None)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unusable_ocsp_answers_are_never_trusted_or_cached_and_the_crl_takes_over() {
    let (r, ocsp, crl) = responder().await;
    let env = need_db!(setup_with("rev_unusable", with_ca(&r.ca, BOTH())).await);
    for (serial, mode) in [(10, Ocsp::BadSignature), (11, Ocsp::Stale), (12, Ocsp::TryLater), (13, Ocsp::Huge)] {
        *r.ocsp.lock().unwrap() = mode;
        // A fresh responder URL per case (a failed responder is skipped for a minute).
        let url = format!("{ocsp}?case={serial}");
        let before = r.crl_calls.load(Ordering::SeqCst);
        check(&env.st, &cert(&r, serial, Some(&url), Some(&crl))).await.unwrap();
        assert!(r.crl_calls.load(Ordering::SeqCst) >= before, "the CRL decided");
        let cached: i64 = sqlx::query_scalar("SELECT count(*) FROM shared_cache WHERE key LIKE 'ocsp:%'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
        assert_eq!(cached, 0, "nothing cached from {serial}");
    }
    // A responder that failed is not asked again for a minute: straight to the CRL.
    let calls = r.ocsp_calls.load(Ordering::SeqCst);
    check(&env.st, &cert(&r, 14, Some(&format!("{ocsp}?case=13")), Some(&crl))).await.unwrap();
    assert_eq!(r.ocsp_calls.load(Ordering::SeqCst), calls);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiver_whose_certificate_was_revoked_is_waited_for() {
    let (r, ocsp, _) = responder().await;
    *r.ocsp.lock().unwrap() = Ocsp::Revoked;
    let mut env = need_db!(setup_with("rev_receiver", with_ca(&r.ca, BOTH())).await);
    let endpoint = transport::Endpoint { url: env.as4.clone(), cert: cert(&r, 15, Some(&ocsp), None), partner: None };
    env.st.lookup = Arc::new(transport::Lookup::Static([(BUYER.to_string(), endpoint)].into()));
    let h = invoice_header(SELLER, BUYER, "x");
    let e = transport::resolve(&env.st, &h.receiver, &h.document_type, &h.process).await.unwrap_err();
    assert!(matches!(&e, SendError::Lapsed(why) if why.contains("revoked")), "{e:?}");
    let waits = |o| matches!(o, fiscenvo_asp::jobs::Outcome::Unanswered { who, .. } if who == "certificate");
    assert!(waits(e.into()), "retried until its operator replaces it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_answer_at_all_is_a_retry_under_hard_fail_and_an_acceptance_under_soft_fail() {
    let (r, ocsp, crl) = responder().await;
    *r.ocsp.lock().unwrap() = Ocsp::Down;
    *r.crl_revokes.lock().unwrap() = None;
    let env = need_db!(setup_with("rev_hard", with_ca(&r.ca, BOTH())).await);
    let c = cert(&r, 20, Some(&ocsp), Some(&crl));
    let e = check(&env.st, &c).await.unwrap_err();
    assert!(matches!(&e, TrustError::Unavailable(m) if m.contains("OCSP") && m.contains("CRL")), "{e}");
    // Only OCSP configured: down is a retry, "unknown" is a refusal (nothing else could answer).
    let env = need_db!(setup_with("rev_ocsp_only", with_ca(&r.ca, vec![RevocationMethod::Ocsp])).await);
    let e = check(&env.st, &cert(&r, 21, Some(&format!("{ocsp}?only")), None)).await.unwrap_err();
    assert!(matches!(e, TrustError::Unavailable(_)), "{e}");
    *r.ocsp.lock().unwrap() = Ocsp::Unknown;
    let e = check(&env.st, &cert(&r, 22, Some(&format!("{ocsp}?unknown")), None)).await.unwrap_err();
    assert!(matches!(e, TrustError::Untrusted(_)), "{e}");
    // Soft-fail (test stage only): accepted with a warning and counted.
    *r.ocsp.lock().unwrap() = Ocsp::Down;
    let soft = with_ca(&r.ca, BOTH());
    let env = need_db!(
        setup_with("rev_soft", |c| {
            soft(c);
            c.cluster.revocation_soft_fail = true;
        })
        .await
    );
    check(&env.st, &cert(&r, 23, Some(&format!("{ocsp}?soft")), Some(&crl))).await.unwrap();
    assert_eq!(env.st.metrics.revocation_soft_failed.load(Ordering::Relaxed), 1);
    // ... but a revocation is still final under soft-fail.
    *r.ocsp.lock().unwrap() = Ocsp::Revoked;
    assert!(check(&env.st, &cert(&r, 24, Some(&format!("{ocsp}?soft2")), None)).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answers_are_shared_by_replicas_checked_again_on_use_and_refreshed_by_the_leader() {
    let (r, ocsp, crl) = responder().await;
    let env = need_db!(setup_with("rev_shared", with_ca(&r.ca, BOTH())).await);
    let c = cert(&r, 30, Some(&ocsp), Some(&crl));
    check(&env.st, &c).await.unwrap();
    // Another replica (its own memory, the same database) uses the shared answer: no second request.
    let replica = AppState::with_pool((*env.st.cfg).clone(), pool("rev_shared").await).unwrap();
    check(&replica, &c).await.unwrap();
    assert_eq!(r.ocsp_calls.load(Ordering::SeqCst), 1);
    // A poisoned shared answer (another certificate's "good") does not make a revoked certificate good.
    let revoked = cert(&r, 31, Some(&ocsp), Some(&crl));
    *r.crl_revokes.lock().unwrap() = Some(vec![31]);
    let key_of = |c: &Cert| {
        use sha2::Digest;
        format!("ocsp:{}", fiscenvo_asp::crypto::hex(&sha2::Sha256::digest(&c.der)))
    };
    sqlx::query(
        "INSERT INTO shared_cache (key, value, refresh_after, expires_at)
         SELECT $2, value, refresh_after, expires_at FROM shared_cache WHERE key = $1",
    )
    .bind(key_of(&c))
    .bind(key_of(&revoked))
    .execute(&env.st.db)
    .await
    .unwrap();
    let fresh = AppState::with_pool((*env.st.cfg).clone(), pool("rev_shared").await).unwrap();
    // The poisoned answer does not verify for this certificate: it is dropped and the responder asked again.
    *r.ocsp.lock().unwrap() = Ocsp::Revoked;
    assert!(matches!(check(&fresh, &revoked).await, Err(TrustError::Untrusted(_))), "revoked");
    *r.ocsp.lock().unwrap() = Ocsp::Good;
    // The leader refreshes answers due within ten minutes, for the certificates they were fetched for.
    sqlx::query("UPDATE shared_cache SET refresh_after = now() + interval '1 minute' WHERE key = $1")
        .bind(key_of(&c))
        .execute(&env.st.db)
        .await
        .unwrap();
    let calls = r.ocsp_calls.load(Ordering::SeqCst);
    assert!(revocation::refresh_due(&env.st).await.unwrap() >= 1);
    assert_eq!(r.ocsp_calls.load(Ordering::SeqCst), calls + 1);
    check(&replica, &c).await.unwrap();
}

/// Makes this replica's and the shared OCSP answers due for a refresh (as time passing would).
async fn ocsp_due(st: &AppState) {
    let keys: Vec<String> = sqlx::query_scalar(
        "UPDATE shared_cache SET refresh_after = now() - interval '1 second' WHERE key LIKE 'ocsp:%' RETURNING key",
    )
    .fetch_all(&st.db)
    .await
    .unwrap();
    keys.iter().for_each(|k| st.cache.forget_local(k));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_from_the_responder_replaces_a_cached_good_and_the_crl_decides() {
    let (r, ocsp, crl) = responder().await;
    let env = need_db!(setup_with("rev_unknown_later", with_ca(&r.ca, BOTH())).await);
    let c = cert(&r, 50, Some(&ocsp), Some(&crl));
    check(&env.st, &c).await.unwrap();
    // Later the responder no longer vouches for it, and the CA has revoked it.
    *r.ocsp.lock().unwrap() = Ocsp::Unknown;
    *r.crl_revokes.lock().unwrap() = Some(vec![50]);
    ocsp_due(&env.st).await;
    let e = check(&env.st, &c).await.unwrap_err();
    assert!(matches!(&e, TrustError::Untrusted(m) if m.contains("revoked") && m.contains("CRL")), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_without_next_update_is_kept_minutes_and_a_cached_answer_that_fails_is_asked_again() {
    let (r, ocsp, _) = responder().await;
    let env = need_db!(setup_with("rev_no_next", with_ca(&r.ca, vec![RevocationMethod::Ocsp])).await);
    *r.ocsp.lock().unwrap() = Ocsp::NoNextUpdate;
    check(&env.st, &cert(&r, 60, Some(&ocsp), None)).await.unwrap();
    let kept: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM max(expires_at) - now())::float8 FROM shared_cache WHERE key LIKE 'ocsp:%'",
    )
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert!(kept <= peppol::ocsp::NO_NEXT_UPDATE_SECS as f64, "kept {kept} s");
    // A cached answer that no longer verifies (here: unreadable) is dropped and fetched again, not a retry.
    *r.ocsp.lock().unwrap() = Ocsp::Good;
    let c = cert(&r, 61, Some(&format!("{ocsp}?again")), None);
    check(&env.st, &c).await.unwrap();
    let keys: Vec<String> =
        sqlx::query_scalar("UPDATE shared_cache SET value = '\\x0001'::bytea WHERE key LIKE 'ocsp:%' RETURNING key")
            .fetch_all(&env.st.db)
            .await
            .unwrap();
    keys.iter().for_each(|k| env.st.cache.forget_local(k));
    let calls = r.ocsp_calls.load(Ordering::SeqCst);
    check(&env.st, &c).await.unwrap();
    assert_eq!(r.ocsp_calls.load(Ordering::SeqCst), calls + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cached_crl_that_no_longer_verifies_is_fetched_again() {
    let (r, _, crl) = responder().await;
    let env = need_db!(setup_with("rev_crl_again", with_ca(&r.ca, vec![RevocationMethod::Crl])).await);
    let c = cert(&r, 80, None, Some(&crl));
    check(&env.st, &c).await.unwrap();
    // The shared copy is now a CRL another CA signed (an older trust store, a bad write): not a reason to wait
    // hours for its refresh; it is dropped and the distribution point asked again, once.
    sqlx::query("UPDATE shared_cache SET value = $1 WHERE key = $2")
        .bind(TestCa::new("Another CA").crl(&[]))
        .bind(format!("crl:{crl}"))
        .execute(&env.st.db)
        .await
        .unwrap();
    env.st.cache.forget_local(&format!("crl:{crl}"));
    let calls = r.crl_calls.load(Ordering::SeqCst);
    check(&env.st, &c).await.unwrap();
    assert_eq!(r.crl_calls.load(Ordering::SeqCst), calls + 1);
    // A distribution point that keeps serving a bad CRL is a retry, not a loop.
    *r.crl_revokes.lock().unwrap() = None;
    sqlx::query("UPDATE shared_cache SET value = $1 WHERE key = $2")
        .bind(TestCa::new("Another CA").crl(&[]))
        .bind(format!("crl:{crl}"))
        .execute(&env.st.db)
        .await
        .unwrap();
    env.st.cache.forget_local(&format!("crl:{crl}"));
    assert!(matches!(check(&env.st, &c).await, Err(TrustError::Unavailable(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_refreshes_a_cached_crl_even_while_ocsp_answers() {
    let (r, ocsp, crl) = responder().await;
    let env = need_db!(setup_with("rev_refresh_crl", with_ca(&r.ca, BOTH())).await);
    let c = cert(&r, 70, Some(&ocsp), Some(&crl));
    // First the CRL decides (and is cached), then OCSP answers.
    *r.ocsp.lock().unwrap() = Ocsp::Unknown;
    check(&env.st, &c).await.unwrap();
    *r.ocsp.lock().unwrap() = Ocsp::Good;
    sqlx::query("DELETE FROM shared_cache WHERE key LIKE 'ocsp:%'").execute(&env.st.db).await.unwrap();
    for k in sqlx::query_scalar::<_, String>("SELECT key FROM shared_cache").fetch_all(&env.st.db).await.unwrap() {
        env.st.cache.forget_local(&k);
    }
    check(&env.st, &c).await.unwrap();
    sqlx::query("UPDATE shared_cache SET refresh_after = now() + interval '1 minute' WHERE key LIKE 'crl:%'")
        .execute(&env.st.db)
        .await
        .unwrap();
    let crl_calls = r.crl_calls.load(Ordering::SeqCst);
    assert!(revocation::refresh_due(&env.st).await.unwrap() >= 1);
    assert_eq!(r.crl_calls.load(Ordering::SeqCst), crl_calls + 1, "the CRL was fetched again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn responder_urls_on_private_addresses_are_never_called() {
    let (r, ocsp, crl) = responder().await;
    let with = with_ca(&r.ca, BOTH());
    let env = need_db!(
        setup_with("rev_ssrf", |c| {
            with(c);
            c.allow_private_network = false;
        })
        .await
    );
    // The responder and the distribution point are on 127.0.0.1: neither is asked; no status is a retry.
    let e = check(&env.st, &cert(&r, 40, Some(&ocsp), Some(&crl))).await.unwrap_err();
    assert!(matches!(e, TrustError::Unavailable(_)), "{e}");
    assert_eq!((r.ocsp_calls.load(Ordering::SeqCst), r.crl_calls.load(Ordering::SeqCst)), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hung_or_half_answering_responders_cost_bounded_time_then_the_crl_or_a_retry() {
    use common::fault::{Fault, Proxy};
    let (r, ocsp, crl) = responder().await;
    let (op, cp) = (Proxy::to(&ocsp).await, Proxy::to(&crl).await);
    let ca = r.ca.clone();
    let env = need_db!(
        setup_with("rev_hung", move |c| {
            with_ca(&ca, BOTH())(c);
            c.cluster.ocsp_timeout = std::time::Duration::from_secs(1);
            c.http_timeout = std::time::Duration::from_secs(2);
        })
        .await
    );
    let timed = async |serial: u64| {
        let c = cert(&r, serial, Some(&op.front(&ocsp)), Some(&cp.front(&crl)));
        let t = std::time::Instant::now();
        let out = check(&env.st, &c).await;
        (out, t.elapsed())
    };
    // Both hang (nothing cached yet): a retry (hard-fail), within both timeouts, never an acceptance.
    op.set(Fault::Hang);
    cp.set(Fault::Hang);
    let (out, took) = timed(703).await;
    assert!(matches!(out, Err(TrustError::Unavailable(_))), "{out:?}");
    assert!(took < std::time::Duration::from_secs(8), "{took:?}");
    // OCSP hangs: the CRL decides, within the OCSP timeout.
    cp.set(Fault::None);
    let (out, took) = timed(701).await;
    assert!(out.is_ok(), "{out:?}");
    assert!(took < std::time::Duration::from_secs(4), "{took:?}");
    // OCSP sends half an answer: the (now cached) CRL decides.
    op.set(Fault::Truncate(30));
    let (out, _) = timed(702).await;
    assert!(out.is_ok(), "{out:?}");
    // Both back: decided again.
    op.set(Fault::None);
    cp.set(Fault::None);
    let (out, _) = timed(704).await;
    assert!(out.is_ok(), "{out:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; run explicitly"]
async fn ocsp_crl_cold_vs_warm_vs_disabled() {
    let (r, ocsp, crl) = responder().await;
    let ca_pem = r.ca.pem.clone();
    let env_off = need_db!(
        setup_with("rev_bench_off", move |c| {
            c.revocation_check = false;
            c.trust_any = false;
            c.ap_trust_roots_pem = Some(ca_pem);
        })
        .await
    );
    let ca = r.ca.clone();
    let env_on = need_db!(setup_with("rev_bench_on", with_ca(&ca, BOTH())).await);
    let certs: Vec<Cert> = (1..=100u64).map(|s| cert(&r, 1000 + s, Some(&ocsp), Some(&crl))).collect();

    let run = |label: &str, st: AppState, cs: Vec<Cert>| {
        let label = label.to_string();
        async move {
            let mut lats = Vec::with_capacity(cs.len());
            let t0 = std::time::Instant::now();
            for c in &cs {
                let s = std::time::Instant::now();
                check(&st, c).await.expect("trust");
                lats.push(s.elapsed().as_secs_f64() * 1000.0);
            }
            let total_s = t0.elapsed().as_secs_f64();
            lats.sort_by(f64::total_cmp);
            let pct = |q: f64| lats[((lats.len() as f64 - 1.0) * q).round() as usize];
            println!(
                "REV_BENCH {label}: count={} total_s={:.3} rate={:.1}/s p50={:.3}ms p95={:.3}ms p99={:.3}ms max={:.3}ms",
                lats.len(),
                total_s,
                lats.len() as f64 / total_s,
                pct(0.50),
                pct(0.95),
                pct(0.99),
                pct(1.0)
            );
        }
    };

    run("disabled_100", env_off.st.clone(), certs.clone()).await;
    let ocsp_before = r.ocsp_calls.load(Ordering::SeqCst);
    run("ocsp_cold_100", env_on.st.clone(), certs.clone()).await;
    let ocsp_after_cold = r.ocsp_calls.load(Ordering::SeqCst);
    run("ocsp_warm_100", env_on.st.clone(), certs.clone()).await;
    let ocsp_after_warm = r.ocsp_calls.load(Ordering::SeqCst);
    // Warm across 1,000 checks (10 passes over 100 certs) to measure steady-state cost
    let mut many = Vec::with_capacity(1000);
    for _ in 0..10 {
        many.extend(certs.iter().cloned());
    }
    run("disabled_1000", env_off.st.clone(), many.clone()).await;
    run("ocsp_warm_1000", env_on.st.clone(), many).await;
    println!(
        "REV_BENCH calls: cold_ocsp={} warm_ocsp={} crl={}",
        ocsp_after_cold - ocsp_before,
        ocsp_after_warm - ocsp_after_cold,
        r.crl_calls.load(Ordering::SeqCst)
    );
}
