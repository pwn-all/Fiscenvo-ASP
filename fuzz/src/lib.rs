//! What the fuzz targets share: fixed test identities built once per process, valid messages to mutate, and a
//! small edit language so the fuzzer can change a valid message in place (structure-aware fuzzing reaches the
//! code behind the signature and decryption checks, which random bytes never pass).

use std::sync::OnceLock;

use peppol::as4::{self, Sent, UserMessage};
use peppol::cert::{Cert, Credentials};
use peppol::sbdh::{Header, Id};

pub struct Fixture {
    pub sender: Credentials,
    pub receiver: Credentials,
    /// A valid signed and encrypted message from `sender` to `receiver`.
    pub message: (String, Vec<u8>),
    /// What the sender kept of it (to check the answer).
    pub sent: Sent,
    /// The receiver's signed receipt for it.
    pub receipt: String,
}

pub fn invoice() -> String {
    include_str!("../../crates/asp/tests/fixtures/invoice.xml").to_string()
}

pub fn header(sender: &str, receiver: &str) -> Header {
    Header {
        sender: Id::participant(sender),
        receiver: Id::participant(receiver),
        document_type: Id::new(
            "peppol-doctype-wildcard",
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
        ),
        process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
        instance_id: "0d5e6a3c-2b1f-4c8e-9a7d-6f5e4d3c2b1a".into(),
        standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
        type_version: "2.1".into(),
        doc_type: "Invoice".into(),
        created: "2026-12-16T10:00:00Z".into(),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: None,
    }
}

pub fn message(sender: &Credentials, receiver: &Cert) -> Sent {
    let h = header("0235:1001234567", "0235:1007654321");
    let sbd = peppol::sbdh::wrap(&h, &invoice());
    let meta = UserMessage {
        message_id: "fuzz-1@sender.test".into(),
        timestamp: "2026-12-16T10:00:00Z".into(),
        conversation_id: "c-1".into(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    as4::build_user_message(sender, receiver, &meta, sbd.as_bytes(), "sender.test").expect("message")
}

pub fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let sender = peppol::testpki::self_signed_credentials("POP000222");
        let receiver = peppol::testpki::self_signed_credentials("POP000001");
        let sent = message(&sender, &receiver.cert);
        let inbound = as4::receive(&sent.content_type, &sent.body, &receiver, &|_| Ok(()), as4::Limits::default())
            .expect("the fixture message is received");
        let receipt = as4::build_receipt(&receiver, &sent.message_id, &inbound.signed_references, "receiver.test");
        Fixture { message: (sent.content_type.clone(), sent.body.clone()), sent, sender, receiver, receipt }
    })
}

/// Applies the fuzzer's edits to `base`: each 4-byte group is (offset: u16, op, argument): 0 replace the byte,
/// 1 delete `arg` bytes, 2 insert the byte, 3 duplicate `arg` bytes, 4 truncate.
pub fn edit(base: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for e in data.as_chunks::<4>().0.iter().take(64) {
        if out.is_empty() {
            break;
        }
        let at = usize::from(u16::from_le_bytes([e[0], e[1]])) * out.len() / 65536;
        let arg = e[3];
        match e[2] % 5 {
            0 => out[at] = arg,
            1 => {
                let end = (at + usize::from(arg) + 1).min(out.len());
                out.drain(at..end);
            }
            2 => out.insert(at, arg),
            3 => {
                let end = (at + usize::from(arg) + 1).min(out.len());
                let copy = out[at..end].to_vec();
                out.splice(at..at, copy);
            }
            _ => out.truncate(at),
        }
    }
    out
}

/// Splits `data` at the first newline: (first line, rest).
pub fn split(data: &[u8]) -> (String, &[u8]) {
    match data.iter().position(|b| *b == b'\n') {
        Some(i) => (String::from_utf8_lossy(&data[..i]).into_owned(), &data[i + 1..]),
        None => (String::new(), data),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn edits_stay_in_bounds() {
        let base = b"0123456789";
        for d in [&[0u8, 0, 1, 255][..], &[255, 255, 3, 255], &[0, 128, 4, 0, 0, 0, 0, 1], &[1, 2, 3]] {
            let _ = super::edit(base, d);
        }
        assert_eq!(super::edit(base, &[0, 0, 0, b'x']), b"x123456789");
        assert_eq!(super::edit(base, &[]), base);
    }
}
