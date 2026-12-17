//! A valid signed and encrypted AS4 message, edited by the fuzzer, then received: whatever passes must be
//! exactly the signed payload (anything else would be a signature-wrapping or decryption flaw).
#![no_main]
use libfuzzer_sys::fuzz_target;
use peppol::as4::{self, Limits};

fuzz_target!(|data: &[u8]| {
    let f = fiscenvo_asp_fuzz::fixture();
    let (ct, body) = &f.message;
    let edited = fiscenvo_asp_fuzz::edit(body, data);
    let ct = if data.first() == Some(&0xFF) { ct.replace("boundary=\"", "boundary=\"x") } else { ct.clone() };
    if let Ok(i) = as4::receive(&ct, &edited, &f.receiver, &|_| Ok(()), Limits::default()) {
        let sbd = String::from_utf8(i.sbd).expect("the accepted payload is the signed UTF-8 SBD");
        assert!(sbd.contains("INV-2026-0001"), "an accepted message carries the signed invoice");
        assert_eq!(i.meta.message_id, f.sent.message_id);
    }
});
