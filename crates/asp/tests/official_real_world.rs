//! The real-world catalogue's PINT AE mistakes (docs/REAL-WORLD-ERRORS.md, RW-50…) against the official
//! OpenPeppol artefacts (UBL XSD + PINT AE Schematron, scripts/official-validate.sh): each must fail there, and
//! our own validator must never refuse what the official rules accept (no false refusals) and must catch each
//! of them too (the Rust rules are the official ones, tests/pint_differential.rs). Needs java, xmllint and network on first run:
//! `cargo test -p fiscenvo-asp --test official_real_world -- --ignored --nocapture`.

use std::path::PathBuf;

use fiscenvo_asp::{pint, ubl};

fn invoice() -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/invoice.xml", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The official verdict per file (PINT AE 1.0.5).
fn official(files: &[PathBuf]) -> Vec<bool> {
    let script = format!("{}/../../scripts/official-validate.sh", env!("CARGO_MANIFEST_DIR"));
    let out = std::process::Command::new(script).env("PINT_AE_VERSION", "1.0.5").args(files).output().unwrap();
    let report = String::from_utf8_lossy(&out.stdout);
    eprintln!("{report}");
    files
        .iter()
        .map(|f| {
            report
                .lines()
                .find(|l| l.contains(f.to_str().unwrap()))
                .map(|l| l.starts_with("ok"))
                .unwrap_or_else(|| panic!("no verdict for {f:?}"))
        })
        .collect()
}

/// (id, what, the mistake applied to the fixture invoice)
fn mistakes() -> Vec<(&'static str, &'static str, String)> {
    let i = invoice();
    vec![
        ("RW-50", "seller TRN missing", i.replacen("<cbc:CompanyID>100123456700003</cbc:CompanyID>", "", 1)),
        ("RW-51", "seller TRN with 14 digits", i.replacen(">100123456700003<", ">10012345670000<", 1)),
        (
            "RW-53",
            "VAT rate 10 % on a standard-rated line",
            i.replace("<cbc:Percent>5</cbc:Percent>", "<cbc:Percent>10</cbc:Percent>"),
        ),
        (
            "RW-54",
            "tax category code from another country (AE uses S, Z, E, O, AE …)",
            i.replace("<cbc:ID>S</cbc:ID>", "<cbc:ID>K</cbc:ID>"),
        ),
        (
            "RW-55",
            "issue date in the wrong format",
            i.replace("<cbc:IssueDate>2026-12-15</cbc:IssueDate>", "<cbc:IssueDate>15/12/2026</cbc:IssueDate>"),
        ),
        (
            "RW-56",
            "invoice type code not in the code list",
            i.replace(
                "<cbc:InvoiceTypeCode>380</cbc:InvoiceTypeCode>",
                "<cbc:InvoiceTypeCode>999</cbc:InvoiceTypeCode>",
            ),
        ),
        (
            "RW-57",
            "UUID (BTAE-07) missing",
            i.replacen("<cbc:UUID>6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d</cbc:UUID>", "", 1),
        ),
        (
            "RW-58",
            "currency code lower case",
            i.replace("currencyID=\"AED\"", "currencyID=\"aed\"")
                .replace("<cbc:DocumentCurrencyCode>AED", "<cbc:DocumentCurrencyCode>aed"),
        ),
        (
            "RW-12",
            "decimal comma in an amount",
            i.replace(">1050.00</cbc:PayableAmount>", ">1050,00</cbc:PayableAmount>"),
        ),
        (
            "RW-13",
            "totals that do not add up",
            i.replace(">1050.00</cbc:TaxInclusiveAmount>", ">1050.01</cbc:TaxInclusiveAmount>"),
        ),
        (
            "RW-59",
            "three decimals in an AED amount",
            i.replace(">1050.00</cbc:PayableAmount>", ">1050.001</cbc:PayableAmount>"),
        ),
        ("RW-60", "specification identifier of another country", i.replace("billing-1@ae-1", "billing-1@sg-1")),
    ]
}

#[test]
#[ignore = "downloads the official artefacts and runs Java (Saxon); run explicitly"]
fn catalogued_pint_ae_mistakes_fail_the_official_rules_and_we_never_refuse_what_they_accept() {
    let dir = std::env::temp_dir().join(format!("asp-official-rw-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cases = mistakes();
    let mut files = vec![dir.join("control.xml")];
    std::fs::write(&files[0], invoice()).unwrap();
    for (id, _, xml) in &cases {
        let f = dir.join(format!("{id}.xml"));
        std::fs::write(&f, xml).unwrap();
        files.push(f);
    }
    let verdicts = official(&files);
    assert!(verdicts[0], "the unchanged fixture passes the official rules");
    let mut gaps = vec![];
    for ((id, what, xml), official_ok) in cases.iter().zip(&verdicts[1..]) {
        let ours_ok = ubl::read(xml).is_ok_and(|(u, doc)| pint::check("1.0.5", &u, &doc).is_empty());
        assert!(!official_ok, "{id} ({what}) is accepted by the official rules: not a mistake after all");
        assert!(!(official_ok & !ours_ok), "{id}: we refuse what the official rules accept");
        if ours_ok {
            gaps.push(format!("{id} {what}"));
        }
    }
    // The Rust rules are the official ones (pint_differential): every catalogued mistake is caught here too.
    assert!(gaps.is_empty(), "caught only by the official artefacts: {gaps:#?}");
    // Stricter than the official rules on purpose: a 0235 participant is the 10-digit TIN (code list 9.8; the
    // 15-digit TRN is no Peppol participant), refused at submission instead of failing the SML lookup later.
    let trn_endpoint = invoice().replace(">1007654321</cbc:EndpointID>", ">100765432100003</cbc:EndpointID>");
    let f = dir.join("RW-52.xml");
    std::fs::write(&f, &trn_endpoint).unwrap();
    assert_eq!(official(&[f]), [true], "RW-52: the official rules do not check the TIN's length");
    let (u, doc) = ubl::read(&trn_endpoint).unwrap();
    assert!(pint::check("1.0.5", &u, &doc).is_empty(), "RW-52: the profile rules accept it, as the official ones");
    assert!(ubl::submission_endpoints(&u).is_err(), "RW-52: submission refuses it (asp endpoint rule)");
    std::fs::remove_dir_all(&dir).ok();
}
