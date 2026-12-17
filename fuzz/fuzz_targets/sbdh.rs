//! The SBDH reader.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    if let Ok((h, payload)) = peppol::sbdh::parse(text) {
        // What was read is consistent with itself when written again.
        let again = peppol::sbdh::wrap(&h, &payload);
        let (h2, _) = peppol::sbdh::parse(&again).unwrap_or_else(|e| panic!("a re-wrapped SBD parses: {e}\n{again}"));
        assert_eq!(h2.instance_id, h.instance_id);
    }
});
