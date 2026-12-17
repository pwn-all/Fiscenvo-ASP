//! OCSP answers: raw DER (mode byte 0) or a real signed answer edited by the fuzzer (mode 1). Never panics;
//! an edited answer is never accepted with another status than the signed one.
#![no_main]
use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use peppol::cert::Cert;
use peppol::ocsp::{self, Policy, Request, Status};
use peppol::testpki::{OcspOptions, TestCa, TestStatus};

struct F {
    cert: Cert,
    issuer: Cert,
    req: Request,
    revoked_answer: Vec<u8>,
}

fn f() -> &'static F {
    static X: OnceLock<F> = OnceLock::new();
    X.get_or_init(|| {
        let ca = TestCa::new("Fuzz Peppol AP CA");
        let (pem, _) = ca.issue_with_ocsp("POP000001", 21, Some("http://ocsp.test/ap"), None);
        let cert = Cert::from_pem(&pem).unwrap();
        let issuer = Cert::from_pem(&ca.pem).unwrap();
        let req = ocsp::request(&cert, &issuer, true).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let o = OcspOptions { status: TestStatus::Revoked(now - 3600), ..Default::default() };
        let revoked_answer = ca.ocsp_response(&req.der, &o);
        F { cert, issuer, req, revoked_answer }
    })
}

fuzz_target!(|data: &[u8]| {
    let f = f();
    let Some((&mode, rest)) = data.split_first() else { return };
    let der = if mode % 2 == 0 { rest.to_vec() } else { fiscenvo_asp_fuzz::edit(&f.revoked_answer, rest) };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let policy = Policy { require_nonce: false, max_age_secs: 7 * 86400, skew_secs: 300 };
    if let Ok(a) = ocsp::verify_response(&der, &f.req, &f.cert, &f.issuer, now, &policy) {
        // The CA signed "revoked": no edit may turn that into "good".
        assert!(!matches!(a.status, Status::Good), "an edited answer changed the signed status");
    }
});
