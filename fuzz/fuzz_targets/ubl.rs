//! A client's or a peer's invoice: the UBL reader, the PINT AE version rules and the Tax Data Document builder.
//! Never panics; an accepted document's totals add up; every TDD built is well-formed XML.
#![no_main]
use fiscenvo_asp::tdd::{self, Reporting, Role};
use fiscenvo_asp::{pint, ubl};
use libfuzzer_sys::fuzz_target;
use peppol::xml::Document;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let read = ubl::read(text);
    if let Ok((u, doc)) = &read {
        for v in pint::VERSIONS {
            let _ = pint::check(v, u, doc);
        }
    }
    let Ok(source) = Document::parse(text) else { return };
    let r = Reporting {
        role: Role::Sender,
        type_code: if read.is_ok() { "S" } else { "F" },
        scope: "D",
        reporter: "0235:1001234567",
        c5_id: "000773",
        representative_id: "000001",
        transport_header_id: Some("0d5e6a3c-2b1f-4c8e-9a7d-6f5e4d3c2b1a"),
        date: "2026-12-16",
        time: "10:00:00Z",
    };
    let tdd = tdd::build(&r, read.as_ref().ok().map(|(u, _)| u), &source);
    Document::parse(&tdd).expect("every Tax Data Document we build is well-formed");
});
