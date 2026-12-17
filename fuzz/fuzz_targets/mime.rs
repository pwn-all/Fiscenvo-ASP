//! MIME multipart/related: first line the Content-Type header, the rest the body.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let (ct, body) = fiscenvo_asp_fuzz::split(data);
    if let Ok(parts) = peppol::mime::parse(&ct, body, 16) {
        assert!(!parts.is_empty() && parts.len() <= 16);
    }
    let _ = peppol::mime::header_param(&ct, "boundary");
});
