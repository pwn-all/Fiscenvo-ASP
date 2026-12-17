//! Mutation fuzzing (deterministic, runs in CI without nightly): the parser, canonicaliser, MIME and SBDH
//! readers and the AS4 receiver must never panic, and canonical XML must be stable under re-parsing.

use peppol::c14n::{Mode, canonicalize};
use peppol::xml::Document;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const SEEDS: [&str; 5] = [
    "<a:r xmlns:a=\"urn:a\" xmlns=\"urn:d\" x=\"1&#x9;2\"><b a:y=\"&lt;\">t&amp;u<![CDATA[<c>]]></b><!-- c --><e/></a:r>",
    "<S12:Envelope xmlns:S12=\"http://www.w3.org/2003/05/soap-envelope\" xmlns:wsu=\"urn:wsu\"><S12:Header/><S12:Body wsu:Id=\"b\"/></S12:Envelope>",
    "<StandardBusinessDocument xmlns=\"http://www.unece.org/cefact/namespaces/StandardBusinessDocumentHeader\"><StandardBusinessDocumentHeader><HeaderVersion>1.0</HeaderVersion></StandardBusinessDocumentHeader></StandardBusinessDocument>",
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<p:x xmlns:p=\"urn:p\" xml:lang=\"en\"><p:y p:z=\"&quot;&apos;\">\u{e9}\u{1F600}</p:y></p:x>",
    "<r>&#x10FFFF;&#65;<s xmlns=\"\"/></r>",
];
const INSERTS: [&str; 14] = [
    "<",
    ">",
    "&",
    "&#0;",
    "&#xD800;",
    "\"",
    "'",
    "<!DOCTYPE x>",
    "<?pi?>",
    "]]>",
    "xmlns:q=\"\"",
    "\u{0}",
    "\r\n",
    "<x:y>",
];

fn mutate(r: &mut Rng, s: &str) -> String {
    let mut b = s.as_bytes().to_vec();
    for _ in 0..1 + r.below(4) {
        match r.below(4) {
            0 if !b.is_empty() => {
                let i = r.below(b.len());
                b.remove(i);
            }
            1 => {
                let i = r.below(b.len() + 1);
                let ins = INSERTS[r.below(INSERTS.len())].as_bytes();
                b.splice(i..i, ins.iter().copied());
            }
            2 if !b.is_empty() => {
                let i = r.below(b.len());
                b[i] ^= 1 << r.below(8);
            }
            _ => {
                let i = r.below(b.len() + 1);
                b.truncate(i);
            }
        }
    }
    String::from_utf8_lossy(&b).into_owned()
}

#[test]
fn parser_and_canonicaliser_survive_mutations() {
    let mut r = Rng(0xD1B5_4A32_D192_ED03);
    let mut parsed = 0;
    for i in 0..20_000 {
        let input = mutate(&mut r, SEEDS[i % SEEDS.len()]);
        if let Ok(d) = Document::parse(&input) {
            parsed += 1;
            for mode in [Mode::Exclusive(&[]), Mode::Inclusive] {
                let c = canonicalize(&d, d.root, mode, None);
                // Canonical form is a fixed point: parsing and canonicalising it again changes nothing.
                let again = Document::parse(&c).unwrap_or_else(|e| panic!("canonical output must parse: {e:?}\n{c}"));
                assert_eq!(canonicalize(&again, again.root, mode, None), c, "unstable canonical form for {input:?}");
            }
        }
    }
    assert!(parsed > 1000, "the mutations should still produce many well-formed documents ({parsed})");
}

#[test]
fn readers_survive_mutations() {
    let creds = peppol::testpki::self_signed_credentials("POP000001");
    let peer = peppol::testpki::self_signed_credentials("POP000002");
    let meta = peppol::as4::UserMessage {
        message_id: "m@x".into(),
        timestamp: peppol::as4::now(),
        conversation_id: "c".into(),
        from_party: String::new(),
        to_party: String::new(),
        service: "urn:peppol:bis:billing".into(),
        service_type: "cenbii-procid-ubl".into(),
        action: "busdox-docid-qns::x".into(),
        original_sender: peppol::sbdh::Id::participant("0235:1000000001"),
        final_recipient: peppol::sbdh::Id::participant("0235:1000000002"),
    };
    let sent = peppol::as4::build_user_message(&peer, &creds.cert, &meta, b"<x/>", "x").unwrap();
    let mut r = Rng(0x2545_F491_4F6C_DD1D);
    let soap =
        String::from_utf8_lossy(&peppol::mime::parse(&sent.content_type, &sent.body, 10).unwrap()[0].body).into_owned();
    for _ in 0..300 {
        let m = mutate(&mut r, &soap);
        let _ = peppol::as4::receive(peppol::as4::SOAP_CT, m.as_bytes(), &creds, &|_| Ok(()), Default::default());
        let _ = peppol::as4::read_response(peppol::as4::SOAP_CT, m.as_bytes(), &sent, &peer.cert);
        let _ = peppol::sbdh::parse(&m);
        let _ = peppol::smp::read_signed_metadata(
            &m,
            &meta.final_recipient,
            &meta.final_recipient,
            &meta.final_recipient,
            &|_| Ok(()),
            "2026",
        );
        let _ = peppol::mls::parse(&m);
        let body = mutate(&mut r, &String::from_utf8_lossy(&sent.body));
        let _ = peppol::mime::parse(&sent.content_type, body.as_bytes(), 10);
        let _ = peppol::as4::receive(&sent.content_type, body.as_bytes(), &creds, &|_| Ok(()), Default::default());
    }
}
