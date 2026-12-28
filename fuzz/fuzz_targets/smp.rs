//! SMP answers and SML names: service groups, signed metadata and redirects (any signer trusted here, so the parsing
//! behind the signature check is reached), NAPTR regexps and identifier segments.
#![no_main]
use libfuzzer_sys::fuzz_target;
use peppol::sbdh::Id;
use peppol::smp;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let _ = smp::service_group_doctypes(text);
    let p = Id::participant("0235:1007654321");
    let d = Id::new("busdox-docid-qns", "x");
    let pr = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let _ = smp::read_signed_metadata(text, &p, &d, &pr, &|_| Ok(()), "2026-12-16T00:00:00Z");
    let _ = smp::read_redirect(text, &|_| Ok(()));
    for allow in [false, true] {
        if let Ok(url) = smp::naptr_target(text, allow) {
            assert!(url.starts_with("https://") || (allow && url.starts_with("http://")), "{url}");
        }
    }
    if let Some(v) = smp::decode(text) {
        let _ = smp::encode(&Id::participant(&v));
    }
    let _ = Id::parse(text);
});
