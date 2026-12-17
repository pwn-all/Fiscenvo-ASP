//! A receiving access point's answer to our message: raw (mode byte 0) or the real signed receipt edited
//! (mode 1). Never panics; only an untouched receipt (or one whose edits do not matter to the signature)
//! counts as delivery evidence.
#![no_main]
use libfuzzer_sys::fuzz_target;
use peppol::as4::{self, Response};

fuzz_target!(|data: &[u8]| {
    let f = fiscenvo_asp_fuzz::fixture();
    let Some((&mode, rest)) = data.split_first() else { return };
    let body = if mode % 2 == 0 { rest.to_vec() } else { fiscenvo_asp_fuzz::edit(f.receipt.as_bytes(), rest) };
    if let Ok(Response::Receipt { message_id, .. }) = as4::read_response(as4::SOAP_CT, &body, &f.sent, &f.receiver.cert)
    {
        assert_eq!(message_id, f.sent.message_id, "a receipt is only ever about our message");
    }
});
