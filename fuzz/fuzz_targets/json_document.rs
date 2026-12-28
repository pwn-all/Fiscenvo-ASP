//! A client's JSON document (docs/JSON-INVOICES.md) of any specification: the strict reader, the calculation and the
//! UBL writer, and the field locator on whatever PINT AE's validator then refuses. Never panics; every UBL written is
//! well-formed XML that the UBL reader takes (its totals add up), and the same input writes the same bytes.
#![no_main]
use fiscenvo_asp::{json_doc, pint, ubl};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(p) = json_doc::prepare(data, 1 << 20) else { return };
    let (u, doc) = ubl::read(&p.xml).expect("the UBL we write is read back, its totals adding up");
    let violations = pint::check(pint::CURRENT, &u, &doc);
    if !violations.is_empty() && data.len() < 16 * 1024 {
        let _ = json_doc::errors(data, &violations, json_doc::Judge::today(pint::CURRENT, &Default::default()));
    }
    assert_eq!(json_doc::prepare(data, 1 << 20).ok().map(|q| q.xml), Some(p.xml), "deterministic");
});
