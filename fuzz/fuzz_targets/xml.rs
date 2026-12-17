//! The strict XML parser and both canonicalisations: never panic; the canonical form is a fixed point.
#![no_main]
use libfuzzer_sys::fuzz_target;
use peppol::c14n::{Mode, canonicalize};
use peppol::xml::Document;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let Ok(doc) = Document::parse(text) else { return };
    for exclusive in [false, true] {
        let mode = || if exclusive { Mode::Exclusive(&[]) } else { Mode::Inclusive };
        let once = canonicalize(&doc, doc.root, mode(), None);
        let again = Document::parse(&once).expect("a canonical form parses");
        assert_eq!(canonicalize(&again, again.root, mode(), None), once, "canonical form is a fixed point");
    }
});
