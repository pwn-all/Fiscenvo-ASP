//! Micro-benchmarks of the Peppol stack's hot paths (docs/BENCHMARK.md): `cargo bench -p peppol -j 3`.
//! The document is the service's fixture invoice (about 5 KB) and a 1 MB invoice with many lines.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use peppol::as4::{self, Limits, UserMessage};
use peppol::c14n::{self, Mode};
use peppol::sbdh::{self, Header, Id};
use peppol::smp;
use peppol::testpki::self_signed_credentials;
use peppol::xml::Document;

fn invoice() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../asp/tests/fixtures/invoice.xml")).unwrap()
}

/// The fixture with its one line repeated until it is about `bytes` long (highly compressible).
fn big_invoice(bytes: usize) -> String {
    let x = invoice();
    let (a, rest) = x.split_at(x.find("<cac:InvoiceLine>").unwrap());
    let end = rest.find("</cac:InvoiceLine>").unwrap() + "</cac:InvoiceLine>".len();
    let (line, tail) = rest.split_at(end);
    let mut out = a.to_string();
    while out.len() < bytes {
        out.push_str(line);
    }
    out + tail
}

/// Realistic ~1 MB invoice with unique deterministic line IDs and high-entropy alphanumeric descriptions so
/// gzip cannot collapse the payload into a few kilobytes.
fn big_invoice_incompressible(bytes: usize) -> String {
    const ALPH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let x = invoice();
    let (a, rest) = x.split_at(x.find("<cac:InvoiceLine>").unwrap());
    let end = rest.find("</cac:InvoiceLine>").unwrap() + "</cac:InvoiceLine>".len();
    let (line, tail) = rest.split_at(end);
    let mut out = a.to_string();
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_b64 = |chars: usize| -> String {
        let mut s = String::with_capacity(chars);
        for _ in 0..chars {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            s.push(ALPH[(state & 63) as usize] as char);
        }
        s
    };
    let mut n = 1usize;
    while out.len() < bytes {
        let desc = next_b64(1536);
        let name = next_b64(128);
        let l = line
            .replacen("<cbc:ID>1</cbc:ID>", &format!("<cbc:ID>{n}</cbc:ID>"), 1)
            .replacen(
                "<cbc:Description>Installation service</cbc:Description>",
                &format!("<cbc:Description>{desc}</cbc:Description>"),
                1,
            )
            .replacen("<cbc:Name>Installation service</cbc:Name>", &format!("<cbc:Name>Item-{n}-{name}</cbc:Name>"), 1);
        out.push_str(&l);
        n += 1;
    }
    out + tail
}

fn header() -> Header {
    Header {
        sender: Id::participant("0235:1001234567"),
        receiver: Id::participant("0235:1007654321"),
        document_type: Id::new(
            smp::WILDCARD,
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
        ),
        process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
        instance_id: "c0ffee00-0000-4000-8000-000000000001".into(),
        standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
        type_version: "2.1".into(),
        doc_type: "Invoice".into(),
        created: "2026-12-16T10:00:00Z".into(),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: None,
    }
}

fn meta(h: &Header) -> UserMessage {
    UserMessage {
        message_id: as4::new_id("bench.test"),
        timestamp: as4::now(),
        conversation_id: "bench".into(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    }
}

fn benches(c: &mut Criterion) {
    let sender = self_signed_credentials("POP000555");
    let receiver = self_signed_credentials("POP000001");
    for (name, xml) in [
        ("5KB", invoice()),
        ("1MB_repetitive", big_invoice(1024 * 1024)),
        ("1MB_incompressible", big_invoice_incompressible(1024 * 1024)),
    ] {
        let mut g = c.benchmark_group(format!("invoice_{name}"));
        g.throughput(Throughput::Bytes(xml.len() as u64));
        g.bench_function("xml_parse", |b| b.iter(|| Document::parse(&xml).unwrap()));
        let doc = Document::parse(&xml).unwrap();
        g.bench_function("exc_c14n", |b| b.iter(|| c14n::canonicalize(&doc, doc.root, Mode::Exclusive(&[]), None)));
        let h = header();
        let sbd = sbdh::wrap(&h, &xml);
        let sent = as4::build_user_message(&sender, &receiver.cert, &meta(&h), sbd.as_bytes(), "bench.test").unwrap();
        eprintln!("[payload_size] {name}: raw={} bytes, as4_wire={} bytes", xml.len(), sent.body.len());
        g.bench_function("as4_build_sign_compress_encrypt", |b| {
            b.iter(|| {
                as4::build_user_message(&sender, &receiver.cert, &meta(&h), sbd.as_bytes(), "bench.test").unwrap()
            })
        });
        let limits = Limits { max_payload: 20 * 1024 * 1024, ..Limits::default() };
        g.bench_function("as4_receive_verify_decrypt", |b| {
            b.iter(|| as4::receive(&sent.content_type, &sent.body, &receiver, &|_| Ok(()), limits).unwrap())
        });
        g.finish();
    }
    let mut g = c.benchmark_group("receipt_and_smp");
    let h = header();
    g.bench_function("as4_signed_receipt", |b| {
        b.iter(|| as4::build_receipt(&receiver, "id@bench", &["a".into(), "b".into(), "c".into()], "bench.test"))
    });
    let smp_creds = self_signed_credentials("PSMP000001");
    let signed = smp::signed_metadata_xml(
        &smp_creds,
        &h.receiver,
        &h.document_type,
        std::slice::from_ref(&h.process),
        "https://ap.example.ae/as4",
        "https://ap.example.ae/as4",
        &receiver.cert,
    );
    g.bench_function("smp_sign_metadata", |b| {
        b.iter(|| {
            smp::signed_metadata_xml(
                &smp_creds,
                &h.receiver,
                &h.document_type,
                std::slice::from_ref(&h.process),
                "https://ap.example.ae/as4",
                "https://ap.example.ae/as4",
                &receiver.cert,
            )
        })
    });
    let now = as4::now();
    g.bench_function("smp_verify_metadata", |b| {
        b.iter(|| {
            smp::read_signed_metadata(&signed, &h.receiver, &h.document_type, &h.process, &|_| Ok(()), &now).unwrap()
        })
    });
    g.finish();
}

criterion_group!(name = group; config = Criterion::default().sample_size(30); targets = benches);
criterion_main!(group);
