//! Micro-benchmarks of PINT AE XML parsing + structural UBL extraction + Schematron-equivalent rule validation
//! (`cargo bench -p fiscenvo-asp --bench pint`).

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use fiscenvo_asp::{pint, ubl};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// Generates a PINT AE-valid multi-line invoice of approximately `target_bytes`, with unique line IDs and
/// high-entropy alphanumeric descriptions so every line exercises real rule evaluation and matches realistic sizes.
fn valid_multiline_invoice(target_bytes: usize, incompressible: bool) -> String {
    const ALPH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let x = fixture("invoice.xml");
    let (head, rest) = x.split_at(x.find("<cac:InvoiceLine>").unwrap());
    let end = rest.find("</cac:InvoiceLine>").unwrap() + "</cac:InvoiceLine>".len();
    let (line, tail) = rest.split_at(end);
    let mut lines = String::with_capacity(target_bytes + 4096);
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
    let mut n = 0u64;
    while head.len() + lines.len() + tail.len() < target_bytes {
        n += 1;
        let l = if incompressible {
            let desc_len = if target_bytes >= 500_000 { 1536 } else { 512 };
            let desc = next_b64(desc_len);
            let name = next_b64(96);
            line.replacen("<cbc:ID>1</cbc:ID>", &format!("<cbc:ID>{n}</cbc:ID>"), 1)
                .replacen(
                    "<cbc:Description>Installation service</cbc:Description>",
                    &format!("<cbc:Description>{desc}</cbc:Description>"),
                    1,
                )
                .replacen(
                    "<cbc:Name>Installation service</cbc:Name>",
                    &format!("<cbc:Name>Item-{n}-{name}</cbc:Name>"),
                    1,
                )
        } else {
            line.replacen("<cbc:ID>1</cbc:ID>", &format!("<cbc:ID>{n}</cbc:ID>"), 1)
        };
        lines.push_str(&l);
    }
    let net = format!("{}.00", n * 1000);
    let vat = format!("{}.00", n * 50);
    let gross = format!("{}.00", n * 1050);
    let updated_head = head
        .replace(">50.00<", &format!(">{vat}<"))
        .replace(">1000.00<", &format!(">{net}<"))
        .replace(">1050.00<", &format!(">{gross}<"));
    let out = format!("{updated_head}{lines}{tail}");
    // Verify once before timing that the generated document satisfies PINT AE 1.0.5 with zero violations.
    let (parsed, doc) = ubl::parse(&out).unwrap();
    let v = pint::check(pint::CURRENT, &parsed, &doc);
    assert!(v.is_empty(), "generated multiline invoice failed PINT AE: {v:?}");
    out
}

/// Builds a genuine PINT AE 1.0.4-only invoice (rejected by 1.0.5 via `ibr-sr-67`, accepted by 1.0.4)
/// so the `5KB_104_fallback` benchmark always exercises the full 1.0.5 -> 1.0.4 fallback path.
fn legacy_only_invoice() -> String {
    let xml = fixture("invoice-1.0.4.xml").replacen(
        "<cbc:InvoicedQuantity unitCode=\"HUR\">4</cbc:InvoicedQuantity>\n    <cbc:LineExtensionAmount currencyID=\"AED\">1000.00</cbc:LineExtensionAmount>",
        "<cbc:InvoicedQuantity unitCode=\"HUR\">4</cbc:InvoicedQuantity>\n    <cbc:LineExtensionAmount currencyID=\"AED\">1000.00</cbc:LineExtensionAmount>\n    <cac:DespatchLineReference><cbc:LineID>1</cbc:LineID></cac:DespatchLineReference>\n    <cac:DespatchLineReference><cbc:LineID>2</cbc:LineID></cac:DespatchLineReference>",
        1,
    );
    let (parsed, doc) = ubl::parse(&xml).unwrap();
    assert!(!pint::check(pint::CURRENT, &parsed, &doc).is_empty(), "1.0.4 fallback fixture must fail 1.0.5");
    assert_eq!(pint::first_satisfied(pint::VERSIONS, &parsed, &doc).unwrap(), "1.0.4");
    xml
}

fn benches(c: &mut Criterion) {
    let cases = [
        ("5KB_105", fixture("invoice.xml")),
        ("5KB_104_fallback", legacy_only_invoice()),
        ("100KB_multiline", valid_multiline_invoice(100 * 1024, true)),
        ("1MB_incompressible", valid_multiline_invoice(1024 * 1024, true)),
    ];
    for (name, xml) in cases {
        let mut g = c.benchmark_group(format!("pint_ae_{name}"));
        g.throughput(Throughput::Bytes(xml.len() as u64));
        g.bench_function("parse_and_validate", |b| {
            b.iter(|| {
                let (parsed, doc) = ubl::parse(&xml).unwrap();
                pint::first_satisfied(pint::VERSIONS, &parsed, &doc).unwrap()
            })
        });
        g.finish();
    }
}

criterion_group!(name = group; config = Criterion::default().sample_size(30); targets = benches);
criterion_main!(group);
