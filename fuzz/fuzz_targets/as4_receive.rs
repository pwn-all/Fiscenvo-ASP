//! The AS4 receiver on raw input (first line the Content-Type, then the body): never panics, refuses with an
//! ebMS error. Seeds are real messages (`seeds`), so MIME, SOAP and WS-Security parsing are reached.
#![no_main]
use libfuzzer_sys::fuzz_target;
use peppol::as4::{self, Limits};

fuzz_target!(|data: &[u8]| {
    let f = fiscenvo_asp_fuzz::fixture();
    let (ct, body) = fiscenvo_asp_fuzz::split(data);
    let _ = as4::encrypted_to(&ct, body, &f.receiver.cert);
    let _ = as4::receive(&ct, body, &f.receiver, &|_| Ok(()), Limits::default());
});
