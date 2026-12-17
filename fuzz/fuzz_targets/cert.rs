//! Certificates as they arrive: DER, PEM, base64 (SMP answers, WS-Security tokens).
#![no_main]
use libfuzzer_sys::fuzz_target;
use peppol::cert::Cert;

fuzz_target!(|data: &[u8]| {
    if let Ok(c) = Cert::from_der(data) {
        let _ = (c.subject(), c.common_name(), c.validity(), peppol::ocsp::ocsp_urls(&c), peppol::pki::crl_urls(&c));
        let again = Cert::from_base64(&c.base64()).expect("our own base64 reads back");
        assert_eq!(again.der, c.der);
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = Cert::from_pem(text);
        let _ = Cert::chain_from_pem(text);
        let _ = Cert::from_base64(text);
    }
});
