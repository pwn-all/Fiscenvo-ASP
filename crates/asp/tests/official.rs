//! Our generated documents against the official OpenPeppol artefacts (scripts/official-validate.sh: UBL and
//! AE TDD XSD, PINT AE and AE TDD Schematron). Needs java, xmllint and network on first run:
//! `cargo test -p fiscenvo-asp --test official -- --ignored`.

use std::collections::HashMap;
use std::path::PathBuf;

use fiscenvo_asp::tdd::{self, Reporting, Role};
use fiscenvo_asp::{pint, ubl};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// Runs the official validation with PINT AE `version`; whether each file passed.
fn official(version: &str, files: &[PathBuf]) -> HashMap<PathBuf, bool> {
    let script = format!("{}/../../scripts/official-validate.sh", env!("CARGO_MANIFEST_DIR"));
    let out = std::process::Command::new(script).env("PINT_AE_VERSION", version).args(files).output().unwrap();
    let report = String::from_utf8_lossy(&out.stdout);
    eprintln!("PINT AE {version}:\n{report}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.code().is_some_and(|c| c <= 1), "the validation itself failed");
    let verdicts: HashMap<PathBuf, bool> = report
        .lines()
        .filter_map(|l| {
            let ok = l.starts_with("ok");
            (ok || l.starts_with("FAIL")).then(|| (PathBuf::from(l[5..].trim().split(" (").next().unwrap()), ok))
        })
        .collect();
    assert_eq!(verdicts.len(), files.len(), "one verdict per file");
    verdicts
}

/// The fixtures, and whether each passes PINT AE (1.0.5, 1.0.4): the current fixtures leave out the service
/// accounting code (ibr-185-ae, 1.0.4 only); a 1.0.4 invoice passes both; two credit note reason codes pass
/// only 1.0.4 (ibr-198-ae is new in 1.0.5).
const FIXTURES: [(&str, bool, bool); 5] = [
    ("invoice.xml", true, false),
    ("invoice-usd.xml", true, false),
    ("credit-note.xml", true, false),
    ("invoice-1.0.4.xml", true, true),
    ("credit-note-legacy-only-1.0.4.xml", false, true),
];

#[test]
#[ignore = "downloads the official artefacts and runs Java (Saxon); run explicitly"]
fn fixtures_and_tax_data_documents_pass_the_official_validation() {
    assert_eq!(pint::VERSIONS, ["1.0.5", "1.0.4"], "update FIXTURES and the script for the new release");
    let dir = std::env::temp_dir().join(format!("asp-official-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut files = Vec::new();
    let mut invoices = Vec::new();
    for (name, current, legacy) in FIXTURES {
        let xml = fixture(name);
        let (u, doc) = ubl::read(&xml).unwrap_or_else(|v| panic!("{name}: {v:?}"));
        // Our own version rules agree with the official ones on every fixture.
        for (version, expected) in [("1.0.5", current), ("1.0.4", legacy)] {
            assert_eq!(pint::check(version, &u, &doc).is_empty(), expected, "{name} under {version}");
        }
        // Tax Data Documents are always built to the current AE TDD version, from current and legacy invoices:
        // verify all four TDT-006 codes (S, R, W, F) and all three TDT-011 scopes (D, IP, INP).
        for (role, type_code, scope, reporter) in [
            (Role::Sender, "S", "D", "0235:1001234567"),
            (Role::Sender, "S", "IP", "0235:1001234567"),
            (Role::Sender, "S", "INP", "0235:1001234567"),
            (Role::Sender, "R", "D", "0235:1001234567"),
            (Role::Sender, "W", "D", "0235:1001234567"),
            (Role::Sender, "W", "IP", "0235:1001234567"),
            (Role::Receiver, "S", "D", "0235:1007654321"),
            (Role::Receiver, "R", "D", "0235:1007654321"),
            (Role::Receiver, "F", "D", "0235:1007654321"),
        ] {
            let r = Reporting {
                role,
                type_code,
                scope,
                reporter,
                c5_id: "000773",
                representative_id: "000123",
                transport_header_id: Some("11111111-2222-3333-4444-555555555555"),
                date: "2026-12-16",
                time: "10:00:00Z",
            };
            let out = dir.join(format!("{name}-{type_code}-{scope}-{role:?}.tdd.xml"));
            std::fs::write(&out, tdd::build(&r, Some(&u), &doc)).unwrap();
            files.push(out);
        }
        let copy = dir.join(name);
        std::fs::write(&copy, &xml).unwrap();
        invoices.push((copy, current, legacy));
    }
    // A Tax Data Document for an inbound invoice that failed validation (no currency, no tax total) and one for an
    // invoice with its tax totals repeated (PINT AE 1.0.4 allows it): both still pass the AE TDD rules.
    let broken = fixture("invoice.xml").replace("<cbc:DocumentCurrencyCode>AED</cbc:DocumentCurrencyCode>", "");
    let broken = match broken.find("<cac:TaxTotal>") {
        Some(i) => format!("{}{}", &broken[..i], &broken[broken.find("</cac:TaxTotal>").unwrap() + 15..]),
        None => broken,
    };
    let usd = fixture("invoice-usd.xml");
    let (mut twice, usd_doc) = ubl::read(&usd).unwrap();
    twice.tax_totals = twice.tax_totals.iter().chain(twice.tax_totals.iter()).cloned().collect();
    let (failed, failed_doc) = ubl::parse(&broken).unwrap();
    for (name, role, type_code, u, doc) in [
        ("failed-inbound-F.tdd.xml", Role::Receiver, "F", &failed, &failed_doc),
        ("repeated-tax-totals-S.tdd.xml", Role::Sender, "S", &twice, &usd_doc),
    ] {
        let r = Reporting {
            role,
            type_code,
            scope: "D",
            reporter: "0235:1007654321",
            c5_id: "000773",
            representative_id: "000123",
            transport_header_id: Some("11111111-2222-3333-4444-555555555555"),
            date: "2026-12-16",
            time: "10:00:00Z",
        };
        let out = dir.join(name);
        std::fs::write(&out, tdd::build(&r, Some(u), doc)).unwrap();
        files.push(out);
    }
    let mls = |code, issues| {
        peppol::mls::build(&peppol::mls::Mls {
            id: "3f64739a-72eb-4d27-b835-5fd1ba504a7b".into(),
            sender_spid: "000001".into(),
            receiver_spid: "000002".into(),
            code,
            description: (code == peppol::mls::Code::Rejected).then(|| "The document failed validation".to_string()),
            reference: "90f14eff-3705-4869-ad3c-caae270a234e".into(),
            issues,
            issue_date: "2026-12-16".into(),
            issue_time: "10:00:00Z".into(),
        })
    };
    // Peppol Reporting for a month with traffic in both directions, and for an empty month.
    use peppol::reporting::{Transmission, eusr, tsr};
    use peppol::sbdh::Id;
    let inv = Id::new(
        "peppol-doctype-wildcard",
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
    );
    let billing = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let t = |incoming: bool, ap: &str, user: Option<(&str, &str)>, c1: Option<&str>| Transmission {
        incoming,
        other_ap: ap.into(),
        doctype: inv.clone(),
        process: billing.clone(),
        transport: "peppol-transport-as4-v2_0".into(),
        c1_country: c1.map(str::to_string),
        c4_country: incoming.then(|| "AE".to_string()),
        end_user: user.map(|(u, c)| (u.to_string(), c.to_string())),
        count: 1,
    };
    let txs = vec![
        t(false, "PAE000002", Some(("0235:1001234567", "AE")), None),
        t(false, "PAE000002", Some(("0235:1001234567", "AE")), None),
        t(true, "PAE000002", Some(("0235:1007654321", "AE")), Some("AE")),
        t(true, "PDE000009", Some(("0235:1007654321", "AE")), None),
        t(false, "PAE000773", None, None),
        // Outbound and inbound MLS exchanges (SPOG on MLS 1.0.0 §10–10.1): counted in TSR, excluded from EUSR.
        Transmission {
            incoming: false,
            other_ap: "PAE000002".into(),
            doctype: peppol::mls::document_type(),
            process: peppol::mls::process(),
            transport: "peppol-transport-as4-v2_0".into(),
            c1_country: Some("AE".into()),
            c4_country: None,
            end_user: None,
            count: 2,
        },
        Transmission {
            incoming: true,
            other_ap: "PAE000773".into(),
            doctype: peppol::mls::document_type(),
            process: peppol::mls::process(),
            transport: "peppol-transport-as4-v2_0".into(),
            c1_country: Some("AE".into()),
            c4_country: Some("AE".into()),
            end_user: None,
            count: 3,
        },
    ];
    let tsr_xml = tsr("PAE000001", "2026-11-01", "2026-11-30", &txs);
    let eusr_xml = eusr("PAE000001", "2026-11-01", "2026-11-30", &txs);
    assert!(tsr_xml.contains("urn:peppol:edec:mls:1.0::2.1"), "TSR must include MLS as a distinct Dataset Type");
    assert!(!eusr_xml.contains("urn:peppol:edec:mls:1.0::2.1"), "EUSR must exclude MLS (SPOG on MLS §10)");
    for (name, x) in [
        ("tsr.xml", tsr_xml),
        ("eusr.xml", eusr_xml),
        ("tsr-empty.xml", tsr("PAE000001", "2026-10-01", "2026-10-31", &[])),
        ("eusr-empty.xml", eusr("PAE000001", "2026-10-01", "2026-10-31", &[])),
        ("mls-ap.xml", mls(peppol::mls::Code::Accepted, vec![])),
        (
            "mls-re.xml",
            mls(
                peppol::mls::Code::Rejected,
                vec![peppol::mls::Issue {
                    location: "NA".into(),
                    description: "[ibr-co-15] totals".into(),
                    reason: "BV".into(),
                }],
            ),
        ),
    ] {
        let p = dir.join(name);
        std::fs::write(&p, x).unwrap();
        files.push(p);
    }
    // Our TDDs, MLS and reports (current versions, whatever PINT AE version is selected) and the invoices
    // under the current PINT AE version; then the invoices under the legacy version.
    let mut current = files.clone();
    current.extend(invoices.iter().map(|(p, _, _)| p.clone()));
    let verdicts = official("1.0.5", &current);
    for f in &files {
        assert!(verdicts[f], "{} must pass", f.display());
    }
    let legacy = official("1.0.4", &invoices.iter().map(|(p, _, _)| p.clone()).collect::<Vec<_>>());
    for (p, pass_current, pass_legacy) in &invoices {
        assert_eq!(verdicts[p], *pass_current, "{} under PINT AE 1.0.5", p.display());
        assert_eq!(legacy[p], *pass_legacy, "{} under PINT AE 1.0.4", p.display());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
