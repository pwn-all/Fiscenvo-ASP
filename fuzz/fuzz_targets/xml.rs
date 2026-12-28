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
        // (The exclusive form declares a prefix wherever it is used, perhaps more often than the parser takes. Nothing of ours
        // parses a canonical form.)
        let again = match Document::parse(&once) {
            Err(e) if e.0 == "too many namespace declarations" => continue,
            again => again.expect("a canonical form parses"),
        };
        assert_eq!(canonicalize(&again, again.root, mode(), None), once, "canonical form is a fixed point");
    }
});
