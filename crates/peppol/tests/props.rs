//! Property tests (proptest) for every reader of untrusted input in this crate: the XML parser, C14N, MIME, the
//! AS4 receiver (envelope, signature, decryption), SBDH, SMP answers and MLS. Each must never panic, answer within
//! [`MAX_TIME`] per input, and allocate at most [`MEM_PER_BYTE`] bytes per input byte plus [`MEM_CONST`] (measured
//! by the counting allocator below, per thread, so parallel tests do not disturb each other).
//!
//! Bounds measured (debug build), peak allocation per input byte: the XML tree is the costliest,
//! 85 for a flood of empty elements (`<a/>`: 4 bytes of input, a 168-byte node, its name, a child slot, and the
//! node vector's growth), 49 for empty comments, 39 for entity runs, 37 for attribute runs; SBDH, MLS and SMP readers
//! about 19, AS4 receiving 15 (a 10 KB message peaks at 140 KB), C14N 15, receipts 8, MIME 3. The node caps bound
//! the absolute size: about 340 MB peak for a document at the 1 000 000-node cap, 3.4 MB for an envelope (10 000),
//! 17 MB for an SMP answer (50 000). Slowest single case: 0.24 s (800 KB of `<a/>`, debug).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use peppol::as4::{self, UserMessage};
use peppol::c14n::{Mode, canonicalize};
use peppol::cert::Credentials;
use peppol::mime::{self, Part};
use peppol::sbdh::{self, Header, Id};
use peppol::testpki::self_signed_credentials;
use peppol::xml::Document;
use peppol::{mls, smp};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

/// Allocation per input byte, and a constant (RSA operations, certificates, small tables).
const MEM_PER_BYTE: usize = 100;
const MEM_CONST: usize = 4 * 1024 * 1024;
const MAX_TIME: Duration = Duration::from_secs(2);

struct Counting;

thread_local! {
    static CURRENT: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn track(delta: isize) {
    let _ = CURRENT.try_with(|c| {
        let now = c.get() + delta;
        c.set(now);
        let _ = PEAK.try_with(|p| p.set(p.get().max(now)));
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            track(l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        track(-(l.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            // The old and the new block exist together for a moment.
            track(new as isize);
            track(-(l.size() as isize));
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Runs `f` and checks the time and the peak allocation it caused on this thread against `input_len`.
fn bounded<T>(what: &str, input_len: usize, f: impl FnOnce() -> T) -> T {
    let start = CURRENT.with(Cell::get);
    PEAK.with(|p| p.set(start));
    let t = Instant::now();
    let out = f();
    let took = t.elapsed();
    let peak = (PEAK.with(Cell::get) - start).max(0) as usize;
    assert!(took < MAX_TIME, "{what}: {took:?} for {input_len} bytes");
    let limit = MEM_PER_BYTE * input_len + MEM_CONST;
    assert!(peak <= limit, "{what}: {peak} bytes allocated for {input_len} input bytes (limit {limit})");
    out
}

fn runner(cases: u32) -> TestRunner {
    TestRunner::new_with_rng(
        Config { cases, failure_persistence: None, ..Config::default() },
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    )
}

// ---- Generators ----------------------------------------------------------------------------------------------

const NAMES: [&str; 5] = ["a", "p:b", "q:c", "d", "p:e"];
const DECLS: [&str; 6] =
    ["", " xmlns=\"urn:d\"", " xmlns=\"\"", " xmlns:p=\"urn:p2\"", " xmlns:q=\"urn:p\"", " xmlns:z=\"urn:z\""];
const ATTRS: [&str; 6] =
    ["", " x=\"1\"", " p:y=\"&quot;&lt;\"", " xml:lang=\"en\"", " q:z=\"a&#9;b&#xA;\"", " Id=\"i1\" b=\"\u{e9}\""];

/// Well-formed documents with namespaces, prefixes, redeclarations, attributes, entities, CDATA and comments.
fn xml_tree() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        "[a-zA-Z0-9 .,\n\t]{0,8}",
        Just("&amp;&lt;&gt;&#x41;&#169;&#x1F600;".to_string()),
        Just("<![CDATA[<x>&]]]]>".to_string()),
        Just("<!--c-->".to_string()),
        Just("<e/>".to_string()),
        Just("\r\n".to_string()),
    ];
    let tree = leaf.prop_recursive(5, 64, 6, |inner| {
        (
            prop::sample::select(&NAMES[..]),
            prop::sample::select(&DECLS[..]),
            prop::sample::select(&ATTRS[..]),
            prop::collection::vec(inner, 0..6),
        )
            .prop_map(|(name, decl, attr, kids)| format!("<{name}{decl}{attr}>{}</{name}>", kids.concat()))
    });
    tree.prop_map(|t| {
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<r xmlns:p=\"urn:p\" xmlns:q=\"urn:q\">{t}</r>")
    })
}

/// Byte edits: delete, insert a dangerous fragment, flip a bit, truncate.
fn edits() -> impl Strategy<Value = Vec<(u8, usize, usize)>> {
    prop::collection::vec((0u8..4, any::<usize>(), any::<usize>()), 1..6)
}

const FRAGMENTS: [&str; 16] = [
    "<",
    ">",
    "&",
    "&#0;",
    "&#xD800;",
    "\"",
    "<!DOCTYPE x [<!ENTITY e \"x\">]>",
    "<?pi?>",
    "]]>",
    "xmlns:q=\"\"",
    "\u{0}",
    "\r\n",
    "<x:y>",
    "&e;",
    "--",
    "\u{202E}",
];

fn mutate(src: &[u8], edits: &[(u8, usize, usize)]) -> Vec<u8> {
    let mut b = src.to_vec();
    for &(op, at, arg) in edits {
        let i = if b.is_empty() { 0 } else { at % (b.len() + 1) };
        match op {
            0 if i < b.len() => {
                b.remove(i);
            }
            1 => {
                let f = FRAGMENTS[arg % FRAGMENTS.len()].as_bytes();
                b.splice(i..i, f.iter().copied());
            }
            2 if i < b.len() => b[i] ^= 1 << (arg % 8),
            _ => b.truncate(i),
        }
    }
    b
}

/// The canonical form of a document is itself a document whose canonical form is the same.
fn fixed_point(d: &Document) {
    let list = ["p".to_string(), "#default".to_string()];
    for mode in [Mode::Inclusive, Mode::Exclusive(&[]), Mode::Exclusive(&list)] {
        let c = bounded("c14n", d.source.len(), || canonicalize(d, d.root, mode, None));
        let again = Document::parse(&c).unwrap_or_else(|e| panic!("canonical output must parse: {e:?}\n{c}"));
        assert_eq!(canonicalize(&again, again.root, mode, None), c, "unstable canonical form");
    }
}

// ---- XML and C14N --------------------------------------------------------------------------------------------

#[test]
fn well_formed_documents_parse_and_canonicalise_to_a_fixed_point() {
    runner(300)
        .run(&xml_tree(), |x| {
            let d = bounded("parse", x.len(), || Document::parse(&x)).expect("generated documents are well formed");
            fixed_point(&d);
            Ok(())
        })
        .unwrap();
}

#[test]
fn mutated_documents_never_panic_and_stay_canonicalisable() {
    let parsed = Cell::new(0);
    runner(3000)
        .run(&(xml_tree(), edits()), |(x, e)| {
            let m = String::from_utf8_lossy(&mutate(x.as_bytes(), &e)).into_owned();
            if let Ok(d) = bounded("parse", m.len(), || Document::parse(&m)) {
                fixed_point(&d);
                parsed.set(parsed.get() + 1);
            }
            Ok(())
        })
        .unwrap();
    assert!(parsed.get() >= 100, "mutations must still yield documents ({} of 3000)", parsed.get());
}

#[test]
fn arbitrary_text_never_panics_the_parser() {
    runner(3000)
        .run(&any::<String>(), |s| {
            let _ = bounded("parse", s.len(), || Document::parse(&s));
            Ok(())
        })
        .unwrap();
}

#[test]
fn adversarial_shapes_stay_within_the_memory_bound() {
    // The shapes that cost most memory per input byte, at sizes up to the envelope limit.
    for (what, doc) in [
        ("empty elements", format!("<r>{}</r>", "<a/>".repeat(200_000))),
        ("attributes", format!("<r>{}</r>", "<a b='1' c='2'/>".repeat(40_000))),
        ("entities", format!("<r>{}</r>", "&amp;&#x41;<x/>".repeat(60_000))),
        ("nesting", format!("{}{}", "<a xmlns:p='urn:p'>".repeat(127), "</a>".repeat(127))),
        (
            "namespaces",
            format!(
                "<r>{}</r>",
                (0..250).map(|i| format!("<e xmlns:p{i}='urn:{}'/>", "x".repeat(500))).collect::<String>()
            ),
        ),
        ("comments", format!("<r>{}</r>", "<!---->".repeat(100_000))),
    ] {
        if let Ok(d) = bounded(what, doc.len(), || Document::parse(&doc)) {
            bounded(what, doc.len(), || canonicalize(&d, d.root, Mode::Inclusive, None));
        }
    }
}

// ---- MIME ----------------------------------------------------------------------------------------------------

fn mime_message() -> (String, Vec<u8>) {
    mime::build(&[
        Part { content_type: as4::SOAP_CT.into(), content_id: None, body: b"<x/>".to_vec() },
        Part {
            content_type: "application/octet-stream".into(),
            content_id: Some("p@x".into()),
            body: vec![0, 1, 255, 10, 13],
        },
    ])
}

#[test]
fn mime_parsing_never_panics() {
    let (ct, body) = mime_message();
    runner(1500)
        .run(&(edits(), prop::collection::vec(any::<u8>(), 0..300), "[ -~]{0,80}"), |(e, junk, boundary)| {
            let m = mutate(&body, &e);
            let _ = bounded("mime", m.len(), || mime::parse(&ct, &m, 16));
            let ct2 = format!("multipart/related; boundary=\"{boundary}\"");
            let _ = bounded("mime", junk.len(), || mime::parse(&ct2, &junk, 16));
            let _ = mime::header_param(&boundary, "boundary");
            Ok(())
        })
        .unwrap();
}

// ---- AS4 receiving ---------------------------------------------------------------------------------------------

struct Fixture {
    us: Credentials,
    peer: Credentials,
    sent: as4::Sent,
    smp_xml: String,
    sbd: String,
    mls: String,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let us = self_signed_credentials("POP000001");
        let peer = self_signed_credentials("POP000002");
        let h = Header {
            sender: Id::participant("0235:1000000001"),
            receiver: Id::participant("0235:1000000002"),
            document_type: Id::new(
                "peppol-doctype-wildcard",
                "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
            ),
            process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
            instance_id: "i-1".into(),
            standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
            type_version: "2.1".into(),
            doc_type: "Invoice".into(),
            created: "2026-12-16T10:00:00Z".into(),
            country_c1: Some("AE".into()),
            mls_to: Some(Id::participant("0242:000002")),
            mls_type: Some("ALWAYS_SEND".into()),
        };
        let sbd = sbdh::wrap(
            &h,
            "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"><ID>1</ID></Invoice>",
        );
        let meta = UserMessage {
            message_id: "m-1@peer".into(),
            timestamp: as4::now(),
            conversation_id: "c".into(),
            from_party: String::new(),
            to_party: String::new(),
            service: h.process.value.clone(),
            service_type: h.process.scheme.clone(),
            action: h.document_type.uri(),
            original_sender: h.sender.clone(),
            final_recipient: h.receiver.clone(),
        };
        let sent = as4::build_user_message(&peer, &us.cert, &meta, sbd.as_bytes(), "peer").unwrap();
        let smp_xml = smp::signed_metadata_xml(
            &peer,
            &h.receiver,
            &h.document_type,
            std::slice::from_ref(&h.process),
            "https://ap",
            "https://ap",
            &us.cert,
        );
        let mls = mls::build(&mls::Mls {
            id: "r-1".into(),
            sender_spid: "000002".into(),
            receiver_spid: "000001".into(),
            code: mls::Code::Rejected,
            description: Some("no".into()),
            reference: "i-1".into(),
            issues: vec![mls::Issue { location: "NA".into(), description: "x".into(), reason: "BV".into() }],
            issue_date: "2026-12-16".into(),
            issue_time: "10:00:00Z".into(),
        });
        Fixture { us, peer, sent, smp_xml, sbd, mls }
    })
}

#[test]
fn the_real_message_is_received() {
    let f = fixture();
    let got = bounded("as4", f.sent.body.len(), || {
        as4::receive(&f.sent.content_type, &f.sent.body, &f.us, &|_| Ok(()), Default::default())
    });
    assert_eq!(got.unwrap().sbd, f.sbd.as_bytes());
}

#[test]
fn mutated_as4_messages_never_panic_and_are_refused() {
    let f = fixture();
    let soap = mime::parse(&f.sent.content_type, &f.sent.body, 10).unwrap()[0].body.clone();
    runner(400)
        .run(&(edits(), edits(), any::<bool>()), |(e1, e2, whole)| {
            // Either the whole MIME message is damaged, or only its SOAP part (re-packed, so MIME still parses).
            let (ct, body) = if whole {
                (f.sent.content_type.clone(), mutate(&f.sent.body, &e1))
            } else {
                let mut parts = mime::parse(&f.sent.content_type, &f.sent.body, 10).unwrap();
                parts[0].body = mutate(&soap, &e1);
                mime::build(&parts)
            };
            let _ = bounded("as4", body.len(), || as4::encrypted_to(&ct, &body, &f.us.cert));
            let r = bounded("as4", body.len(), || as4::receive(&ct, &body, &f.us, &|_| Ok(()), Default::default()));
            // A change that happens to keep the message intact is possible only where nothing is signed.
            if let Ok(i) = r {
                assert_eq!(i.sbd, f.sbd.as_bytes(), "an accepted message carries the signed payload");
            }
            let bare = mutate(&soap, &e2);
            let _ = bounded("as4", bare.len(), || {
                as4::receive(as4::SOAP_CT, &bare, &f.us, &|_| Ok(()), Default::default())
            });
            let _ = bounded("receipt", bare.len(), || as4::read_response(as4::SOAP_CT, &bare, &f.sent, &f.peer.cert));
            Ok(())
        })
        .unwrap();
}

#[test]
fn arbitrary_bodies_and_content_types_never_panic_the_receiver() {
    let f = fixture();
    runner(500)
        .run(&(prop::collection::vec(any::<u8>(), 0..2000), "[ -~]{0,100}"), |(body, ct)| {
            for ct in [ct.as_str(), as4::SOAP_CT, "multipart/related; boundary=b"] {
                let _ = bounded("as4", body.len(), || as4::encrypted_to(ct, &body, &f.us.cert));
                let _ = bounded("as4", body.len(), || as4::receive(ct, &body, &f.us, &|_| Ok(()), Default::default()));
            }
            Ok(())
        })
        .unwrap();
}

// ---- SBDH, SMP, MLS ----------------------------------------------------------------------------------------------

#[test]
fn sbdh_smp_and_mls_readers_never_panic() {
    let f = fixture();
    let p = Id::participant("0235:1000000002");
    let d = Id::new(
        "peppol-doctype-wildcard",
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
    );
    let proc_ = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let group = smp::service_group_xml("https://smp.example", &p, std::slice::from_ref(&d));
    let redirect = format!(
        "<ServiceMetadata xmlns=\"{}\"><Redirect href=\"https://there\"><CertificateUID>CN=x</CertificateUID></Redirect></ServiceMetadata>",
        smp::SMP_NS
    );
    let redirect = smp::sign(&f.peer, &redirect);
    runner(400)
        .run(&edits(), |e| {
            let sbd = String::from_utf8_lossy(&mutate(f.sbd.as_bytes(), &e)).into_owned();
            let _ = bounded("sbdh", sbd.len(), || sbdh::parse(&sbd));
            let signed = String::from_utf8_lossy(&mutate(f.smp_xml.as_bytes(), &e)).into_owned();
            let r = bounded("smp", signed.len(), || {
                smp::read_signed_metadata(&signed, &p, &d, &proc_, &|_| Ok(()), "2026-12-16T10:00:00Z")
            });
            if let Ok(ep) = r {
                assert_eq!(ep.url, "https://ap", "only the signed endpoint is ever returned");
            }
            let elsewhere = String::from_utf8_lossy(&mutate(redirect.as_bytes(), &e)).into_owned();
            let r = bounded("redirect", elsewhere.len(), || smp::read_redirect(&elsewhere, &|_| Ok(())));
            if let Ok(Some(to)) = r {
                assert_eq!((&*to.href, &*to.certificate_uid), ("https://there", "CN=x"), "only what was signed");
            }
            let g = String::from_utf8_lossy(&mutate(group.as_bytes(), &e)).into_owned();
            let _ = bounded("service group", g.len(), || smp::service_group_doctypes(&g));
            let m = String::from_utf8_lossy(&mutate(f.mls.as_bytes(), &e)).into_owned();
            let _ = bounded("mls", m.len(), || mls::parse(&m));
            Ok(())
        })
        .unwrap();
}

#[test]
fn smp_identifier_segments_round_trip_and_never_panic() {
    runner(1000)
        .run(&("[ -~]{1,20}", "[ -~\u{e9}\u{202E}]{1,40}", "[%0-9A-Fa-fg-z]{0,12}"), |(scheme, value, raw)| {
            let id = Id::new(&scheme, &value);
            assert_eq!(smp::decode(&smp::encode(&id)).as_deref(), Some(id.uri().as_str()));
            let _ = smp::decode(&raw);
            let _ = smp::naptr_target(&raw, false);
            Ok(())
        })
        .unwrap();
}
