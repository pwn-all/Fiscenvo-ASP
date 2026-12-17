//! Is a Peppol certificate (another access point's, an SMP's signer, a receiver's) still good? The chain to the
//! Peppol CA is checked first (so only URLs a Peppol CA put in a certificate are ever fetched, through the
//! SSRF-safe client); then revocation by the methods in PEPPOL_REVOCATION_METHODS, in order (default OCSP, then
//! the CRL): the first method that gives an answer decides. "Revoked" is final whatever the method. When no
//! method can answer (responders and distribution points down), the default is hard-fail: "try again later"
//! (an AS4 503 the sender retries, a job retry) — never a final verdict, never acceptance; soft-fail (accept
//! with a warning) is a test-stage setting. Answers are cached by their own validity (OCSP `nextUpdate`, CRL
//! `nextUpdate`) in the shared cache and checked again on every use, so a cached answer can never make a
//! certificate good that is not.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use peppol::cert::Cert;
use peppol::ocsp::{self, Policy, Request, Status};
use peppol::pki::{self, TrustStore};
use sha2::{Digest, Sha256};

use crate::cache::Entry;
use crate::config::RevocationMethod;
use crate::{AppState, net};

/// Why a certificate was not accepted: for good (not chained, expired, revoked) or for now (no revocation
/// status could be obtained: retry later).
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    #[error("{0}")]
    Untrusted(String),
    #[error("{0}")]
    Unavailable(String),
}

/// What one method found out.
enum Found {
    Good,
    Revoked(String),
    /// The method does not apply (no URL in the certificate) or its answer decides nothing (OCSP "unknown").
    NoAnswer(String),
    /// Responders or distribution points could not be reached or answered unusably: worth retrying.
    Unavailable(String),
}

/// Largest CRL accepted.
const MAX_CRL: usize = 20 * 1024 * 1024;
/// How long an OCSP responder that failed is skipped by this replica (straight to the next method).
const RESPONDER_PAUSE: u64 = 60;
const SKEW: u64 = 300;

/// Checks a certificate against a trust store and, when enabled, its revocation status. Without a trust store
/// (test stage with PEPPOL_TRUST_ANY=true; production refuses to start without one) every certificate is
/// accepted.
pub async fn trust(st: &AppState, store: Option<&TrustStore>, cert: &Cert) -> Result<(), TrustError> {
    let Some(store) = store else { return Ok(()) };
    let now = crate::now_secs();
    store.verify(cert, now, None).map_err(|e| TrustError::Untrusted(e.to_string()))?;
    if !st.cfg.revocation_check {
        return Ok(());
    }
    let mut why = Vec::new();
    let mut retry = false;
    for method in &st.cfg.cluster.revocation_methods {
        let found = match method {
            RevocationMethod::Ocsp => ocsp_status(st, store, cert, now).await,
            RevocationMethod::Crl => crl_status(st, store, cert).await,
        };
        let name = match method {
            RevocationMethod::Ocsp => "OCSP",
            RevocationMethod::Crl => "CRL",
        };
        match found {
            Found::Good => {
                crate::metrics::inc(match method {
                    RevocationMethod::Ocsp => &st.metrics.revocation_ocsp,
                    RevocationMethod::Crl => &st.metrics.revocation_crl,
                });
                return Ok(());
            }
            Found::Revoked(m) => return Err(TrustError::Untrusted(format!("{m} ({name})"))),
            Found::NoAnswer(m) => why.push(format!("{name}: {m}")),
            Found::Unavailable(m) => {
                retry = true;
                why.push(format!("{name}: {m}"));
            }
        }
    }
    let why = format!("no revocation status for {}: {}", cert.subject(), why.join("; "));
    if st.cfg.cluster.revocation_soft_fail {
        crate::metrics::inc(&st.metrics.revocation_soft_failed);
        tracing::warn!(reason = %why, "accepted without a revocation status (PEPPOL_REVOCATION_SOFT_FAIL, test stage)");
        return Ok(());
    }
    if retry { Err(TrustError::Unavailable(why)) } else { Err(TrustError::Untrusted(why)) }
}

fn store_kind(st: &AppState, store: &TrustStore) -> u8 {
    if st.smp_trust.as_ref().is_some_and(|s| std::ptr::eq(s, store)) { b's' } else { b'a' }
}

/// Remembers which certificate a cached answer was for, so the leader can refresh it before it expires.
async fn remember(st: &AppState, store: &TrustStore, key: &str, cert: &Cert) {
    let now = crate::now_secs();
    let probe = [&[store_kind(st, store)][..], &cert.der].concat();
    st.cache.put(&st.db, &format!("probe:{key}"), Entry::new(probe, now + 30 * 86400, now + 30 * 86400)).await;
}

fn policy(st: &AppState) -> Policy {
    Policy {
        require_nonce: st.cfg.cluster.ocsp_require_nonce,
        max_age_secs: st.cfg.cluster.ocsp_max_age.as_secs(),
        skew_secs: SKEW,
    }
}

fn paused() -> &'static Mutex<HashMap<String, u64>> {
    static P: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

/// A cached answer is stored with the nonce it was fetched with: `nonce length | nonce | answer`.
fn frame(nonce: Option<&[u8]>, der: &[u8]) -> Vec<u8> {
    let n = nonce.unwrap_or_default();
    [&[n.len() as u8][..], n, der].concat()
}

fn unframe(v: &[u8]) -> Option<(Option<Vec<u8>>, &[u8])> {
    let n = *v.first()? as usize;
    let nonce = v.get(1..1 + n)?;
    Some(((n > 0).then(|| nonce.to_vec()), v.get(1 + n..)?))
}

fn decide(status: &Status, cert: &Cert) -> Found {
    match status {
        Status::Good => Found::Good,
        Status::Revoked { .. } => Found::Revoked(format!("certificate {} is revoked", cert.subject())),
        Status::Unknown => Found::NoAnswer("the responder does not know the certificate".into()),
    }
}

/// How long an "unknown" answer is kept: it replaces a cached "good" (a responder that no longer knows a
/// certificate is never overruled by what it said before) and sends the check to the next method.
const UNKNOWN_KEPT: u64 = 60;

async fn ocsp_status(st: &AppState, store: &TrustStore, cert: &Cert, now: u64) -> Found {
    let urls = ocsp::ocsp_urls(cert);
    if urls.is_empty() {
        return Found::NoAnswer("the certificate names no OCSP responder".into());
    }
    let Some(issuer) = store.issuer_of(cert) else {
        return Found::NoAnswer("the issuer is not one of the configured CA certificates".into());
    };
    let policy = policy(st);
    let key = format!("ocsp:{}", crate::crypto::hex(&Sha256::digest(&cert.der)));
    // A cached answer that no longer verifies (its responder certificate expired, a stricter policy) is
    // dropped and asked for again, once.
    for again in [false, true] {
        let fetched = st
            .cache
            .get_or_fetch(&st.db, &key, || async {
                let mut why = String::new();
                for url in urls.iter().take(2) {
                    if paused().lock().expect("pause lock").get(url).is_some_and(|until| *until > now) {
                        why = format!("{url} failed recently");
                        continue;
                    }
                    match ask(st, url, cert, issuer, &policy).await {
                        Ok((req, der, answer)) => {
                            let now = crate::now_secs();
                            let until = match answer.cache_until(&policy) {
                                Some(until) => {
                                    remember(st, store, &key, cert).await;
                                    until
                                }
                                None => now + UNKNOWN_KEPT,
                            };
                            // Refreshed half-way through its validity, so traffic rarely waits for a responder.
                            let refresh = answer.this_update + until.saturating_sub(answer.this_update) / 2;
                            return Ok(Entry::new(frame(req.nonce.as_deref(), &der), refresh.max(now + 60), until));
                        }
                        Err(e) => {
                            tracing::warn!(%url, error = %e, "OCSP responder gave no usable answer");
                            paused().lock().expect("pause lock").insert(url.clone(), now + RESPONDER_PAUSE);
                            why = format!("{url}: {e}");
                        }
                    }
                }
                Err(why)
            })
            .await;
        let e = match fetched {
            Ok(e) => e,
            Err(m) => return Found::Unavailable(m),
        };
        // Checked again on every use, at the time of use (a fetch may have taken a while): signature, CertID,
        // freshness, and the nonce it was fetched with.
        let checked = unframe(&e.value).map(|(nonce, der)| {
            ocsp::verify_response(der, &Request { der: vec![], nonce }, cert, issuer, crate::now_secs(), &policy)
        });
        match checked {
            Some(Ok(answer)) => return decide(&answer.status, cert),
            _ if !again => st.cache.forget(&st.db, &key).await,
            Some(Err(err)) => return Found::Unavailable(format!("cached answer no longer valid: {err:?}")),
            None => return Found::Unavailable("unreadable cached answer".into()),
        }
    }
    unreachable!("the second round returns")
}

/// One OCSP request over the SSRF-safe client, the answer verified.
async fn ask(
    st: &AppState,
    url: &str,
    cert: &Cert,
    issuer: &Cert,
    policy: &Policy,
) -> Result<(Request, Vec<u8>, ocsp::Answer), String> {
    let target = net::check_target(url, st.cfg.allow_private_network)?;
    let req = ocsp::request(cert, issuer, st.cfg.cluster.ocsp_nonce).map_err(|e| format!("{e:?}"))?;
    let res = st
        .http
        .client()?
        .post(target)
        .timeout(st.cfg.cluster.ocsp_timeout)
        .header("Content-Type", "application/ocsp-request")
        .header("Accept", "application/ocsp-response")
        .body(req.der.clone())
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }
    let der = net::capped(res, ocsp::MAX_RESPONSE).await?;
    let answer =
        ocsp::verify_response(&der, &req, cert, issuer, crate::now_secs(), policy).map_err(|e| format!("{e:?}"))?;
    Ok((req, der, answer))
}

async fn crl_status(st: &AppState, store: &TrustStore, cert: &Cert) -> Found {
    let urls = pki::crl_urls(cert);
    if urls.is_empty() {
        return Found::NoAnswer(format!("certificate {} names no CRL distribution point", cert.subject()));
    }
    // Any distribution point with a current CRL from the issuer will do; one whose cached CRL no longer
    // verifies (expired meanwhile, from another trust store) is dropped and fetched again once, and does not stop
    // the others.
    let mut why = String::new();
    for u in urls.iter().take(4) {
        for again in [false, true] {
            match crl(st, store, cert, u).await {
                Ok(der) => match store.verify(cert, crate::now_secs(), Some(&[der])) {
                    Ok(()) => return Found::Good,
                    Err(pki::PkiError::Revoked(s)) => return Found::Revoked(format!("certificate {s} is revoked")),
                    Err(_) if !again => {
                        st.cache.forget(&st.db, &format!("crl:{u}")).await;
                        continue;
                    }
                    Err(e) => why = e.to_string(),
                },
                Err(e) => why = e,
            }
            break;
        }
    }
    Found::Unavailable(format!("no current CRL: {why}"))
}

/// A current CRL for `cert` from `url`. A download is kept only when it is a CRL the issuer signed and still
/// current (checked by verifying `cert` against it: a fetch over plain HTTP may bring anything); when a
/// refresh fails, the cached copy serves until its nextUpdate.
async fn crl(st: &AppState, store: &TrustStore, cert: &Cert, url: &str) -> Result<Vec<u8>, String> {
    let key = format!("crl:{url}");
    let e = st
        .cache
        .get_or_fetch(&st.db, &key, || async {
            let der = fetch_crl(st, url).await?;
            // The time after the download: slow responders before it must not let a CRL that just expired in.
            let now = crate::now_secs();
            let next_update = pki::crl_next_update(&der).ok_or("not a CRL")?;
            if next_update <= now {
                return Err("an expired CRL".to_string());
            }
            match store.verify(cert, now, Some(std::slice::from_ref(&der))) {
                Ok(()) | Err(pki::PkiError::Revoked(_)) => {}
                Err(e) => return Err(e.to_string()),
            }
            remember(st, store, &key, cert).await;
            Ok(Entry::new(der, next_update.min(now + 6 * 3600), next_update))
        })
        .await
        .map_err(|e| format!("CRL {url}: {e}"))?;
    Ok(e.value.to_vec())
}

async fn fetch_crl(st: &AppState, url: &str) -> Result<Vec<u8>, String> {
    let target = net::check_target(url, st.cfg.allow_private_network)?;
    let res = st.http.client()?.get(target).send().await.map_err(|e| e.without_url().to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }
    net::capped(res, MAX_CRL).await
}

/// Refreshes cached CRLs and OCSP answers that are due within ten minutes, for the certificates they were
/// fetched for (a periodic task of the leader): traffic then rarely waits for a responder.
pub async fn refresh_due(st: &AppState) -> Result<usize, sqlx::Error> {
    let due: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "UPDATE shared_cache c SET refresh_after = now() - interval '1 second' FROM shared_cache p
         WHERE p.key = 'probe:' || c.key AND (c.key LIKE 'crl:%' OR c.key LIKE 'ocsp:%')
           AND c.refresh_after < now() + interval '10 minutes' AND c.expires_at > now() AND p.expires_at > now()
         RETURNING c.key, p.value",
    )
    .fetch_all(&st.db)
    .await?;
    let n = due.len();
    for (key, probe) in due {
        st.cache.forget_local(&key);
        let store = match probe.first() {
            Some(b's') => st.smp_trust.as_ref(),
            _ => st.ap_trust.as_ref(),
        };
        let Ok(cert) = Cert::from_der(probe.get(1..).unwrap_or_default()) else { continue };
        let Some(store) = store else { continue };
        // The method of the cached answer itself: a full trust check stops at the first method that answers,
        // so a CRL behind a good OCSP answer would never be refreshed.
        let now = crate::now_secs();
        let failed = match key.strip_prefix("crl:") {
            Some(url) => crl(st, store, &cert, url).await.err(),
            None => match ocsp_status(st, store, &cert, now).await {
                Found::Unavailable(m) => Some(m),
                _ => None,
            },
        };
        if let Some(e) = failed {
            tracing::warn!(key, error = %e, "revocation refresh");
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    #[test]
    fn cached_answers_keep_their_nonce() {
        let f = super::frame(Some(&[1, 2, 3]), b"der");
        assert_eq!(super::unframe(&f), Some((Some(vec![1, 2, 3]), &b"der"[..])));
        let f = super::frame(None, b"der");
        assert_eq!(super::unframe(&f), Some((None, &b"der"[..])));
        assert_eq!(super::unframe(&[5, 1]), None);
        assert_eq!(super::unframe(&[]), None);
    }
}
