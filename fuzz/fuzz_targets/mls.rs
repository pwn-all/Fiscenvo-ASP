//! The MLS reader: never panics; what it reads builds again into an MLS it reads the same way.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    if let Ok(m) = peppol::mls::parse(text) {
        let again = peppol::mls::parse(&peppol::mls::build(&m)).expect("a rebuilt MLS parses");
        assert_eq!(again.code, m.code);
        assert_eq!(again.reference, m.reference);
    }
});
