//! Opt-in, over the internet: real certificates against their real OCSP responders through our own client
//! (`asp::revocation::trust` with OCSP only and hard-fail, the SSRF-safe HTTP client, the shared cache):
//!
//! * DigiCert's public demonstration chain under "DigiCert Global G2 TLS RSA SHA256 2020 CA1" (responder
//!   ocsp.digicert.com): a valid certificate is good, a revoked one is refused as revoked, an expired one never
//!   reaches OCSP;
//! * the Peppol network itself: a production participant found through the production SML (BDXL NAPTR) and its
//!   SMP, whose answer is signed by an SMP certificate under "PEPPOL SERVICE METADATA PUBLISHER CA - G3" (checked
//!   by our verifier, with OCSP on the SMP certificate), and the access point certificate it names under
//!   "PEPPOL ACCESS POINT CA - G3" (responder ocsp.one.nl.digicert.com) checked by OCSP, then by CRL.
//!
//! `cargo test -p fiscenvo-asp --test ocsp_live -- --ignored --nocapture` (needs DATABASE_URL_TEST, network and
//! `openssl` for the TLS chains). The fake responder tests (tests/revocation.rs, peppol tests/ocsp.rs) stay the
//! CI suite. Results of runs: docs/SECURITY-TESTS.md, "OCSP against real responders".

mod common;

use base64::Engine;
use common::*;
use fiscenvo_asp::config::{Directory, RevocationMethod};
use fiscenvo_asp::revocation::{TrustError, trust};
use fiscenvo_asp::transport;
use peppol::cert::Cert;
use peppol::sbdh::Id;

const DIGICERT_CA: &str = "http://cacerts.digicert.com/DigiCertGlobalG2TLSRSASHA2562020CA1-1.crt";
const PEPPOL_AP_CA: &str = "http://cacerts.one.nl.digicert.com/PEPPOLACCESSPOINTCA-G3.crt";
const PEPPOL_SMP_CA: &str = "http://cacerts.one.nl.digicert.com/PEPPOLSERVICEMETADATAPUBLISHERCA-G3.crt";
/// A long-standing production participant (the Norwegian Agency for Public and Financial Management, DFØ).
const PARTICIPANT: &str = "0192:991825827";
const BILLING: &str = "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:billing:3.0::2.1";

fn pem(der: &[u8]) -> String {
    let b = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = b.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}

async fn ca(url: &str) -> String {
    let der = reqwest::get(url).await.unwrap().bytes().await.unwrap();
    pem(&der)
}

/// The certificate a TLS server presents.
fn server_cert(host: &str) -> Cert {
    let out = std::process::Command::new("openssl")
        .args(["s_client", "-connect", &format!("{host}:443"), "-servername", host, "-showcerts"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.split("-----END CERTIFICATE-----").next().unwrap();
    let begin = first.find("-----BEGIN CERTIFICATE-----").unwrap_or_else(|| panic!("{host}: no certificate"));
    Cert::from_pem(&format!("{}-----END CERTIFICATE-----\n", &first[begin..])).unwrap()
}

fn verdict(r: &Result<(), TrustError>) -> String {
    match r {
        Ok(()) => "good".into(),
        Err(TrustError::Untrusted(m)) => format!("refused: {m}"),
        Err(TrustError::Unavailable(m)) => format!("unavailable: {m}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "network: real OCSP responders (DigiCert), the production Peppol SML and an SMP"]
async fn real_certificates_against_their_real_ocsp_responders() {
    let (digicert, ap_ca, smp_ca) = (ca(DIGICERT_CA).await, ca(PEPPOL_AP_CA).await, ca(PEPPOL_SMP_CA).await);
    let env = need_db!(
        setup_with("ocsp_live", |c| {
            c.trust_any = false;
            c.revocation_check = true;
            c.allow_private_network = false;
            c.ap_trust_roots_pem = Some(format!("{ap_ca}{digicert}"));
            c.smp_trust_roots_pem = Some(smp_ca.clone());
            c.directory = Directory::Sml { zone: "participant.sml.prod.tech.peppol.org".into() };
            c.cluster.revocation_methods = vec![RevocationMethod::Ocsp];
            c.cluster.revocation_soft_fail = false;
        })
        .await
    );
    let st = &env.st;
    let store = st.ap_trust.as_ref().unwrap();
    let mut report = Vec::new();

    let valid = server_cert("global-root-g2.chain-demos.digicert.com");
    let r = trust(st, Some(store), &valid).await;
    report.push(("DigiCert demo, valid", verdict(&r)));
    assert!(r.is_ok(), "{r:?}");

    let revoked = server_cert("global-root-g2-revoked.chain-demos.digicert.com");
    let r = trust(st, Some(store), &revoked).await;
    report.push(("DigiCert demo, revoked", verdict(&r)));
    assert!(matches!(&r, Err(TrustError::Untrusted(m)) if m.contains("revoked") && m.contains("OCSP")), "{r:?}");

    let expired = server_cert("global-root-g2-expired.chain-demos.digicert.com");
    let r = trust(st, Some(store), &expired).await;
    report.push(("DigiCert demo, expired", verdict(&r)));
    assert!(matches!(&r, Err(TrustError::Untrusted(_))), "{r:?}");

    // Peppol: SML -> SMP (signature under the SMP CA, OCSP on the SMP certificate) -> the access point's
    // certificate -> its OCSP responder.
    let ep = transport::lookup(
        st,
        &Id::participant(PARTICIPANT),
        &Id::new("busdox-docid-qns", BILLING),
        &Id::new("cenbii-procid-ubl", "urn:fdc:peppol.eu:2017:poacc:billing:01:1.0"),
    )
    .await
    .unwrap_or_else(|e| panic!("lookup of {PARTICIPANT}: {e}"));
    report.push(("Peppol SMP answer for 0192:991825827", "signature verified, SMP certificate good (OCSP)".into()));
    let r = trust(st, Some(store), &ep.cert).await;
    report.push(("Peppol production AP certificate (OCSP)", format!("{} — {}", verdict(&r), ep.cert.subject())));
    assert!(r.is_ok(), "{r:?}");
    // And the same certificate by CRL only.
    let mut crl_only = (*st.cfg).clone();
    crl_only.cluster.revocation_methods = vec![RevocationMethod::Crl];
    let st2 = fiscenvo_asp::AppState::with_pool(crl_only, st.db.clone()).unwrap();
    let r = trust(&st2, st2.ap_trust.as_ref(), &ep.cert).await;
    report.push(("Peppol production AP certificate (CRL)", verdict(&r)));
    assert!(r.is_ok(), "{r:?}");

    let m = st.metrics.render("worker", None);
    assert!(m.contains("asp_revocation_ocsp_total 3\n"), "{m}");
    eprintln!("OCSP against real responders, {}:", time::OffsetDateTime::now_utc().date());
    for (what, v) in report {
        eprintln!("  {what}: {v}");
    }
}
