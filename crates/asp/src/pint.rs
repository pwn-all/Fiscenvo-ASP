//! PINT AE versions. The current release and the previous one ("legacy") are both accepted: senders, public
//! validators and other service providers move to a new release at their own pace. [`VERSIONS`] is the one
//! place that names them (current first); on the next release put the new one first and drop the last (and
//! the same in scripts/official-validate.sh). A document is checked against the accepted versions, current
//! first, and recorded with the first one it satisfies; it is refused only when it fails every accepted
//! version, with the current version's violations.
//!
//! See docs/ARCHITECTURE.md for the release differences and the differential tests.

pub(crate) mod codes;
mod groups;
mod money;
mod parties;
mod rules;
mod vat;

use crate::ubl::{Ubl, Violation};
use peppol::xml::Document;

/// Accepted PINT AE (Billing and Self-Billing) releases, current first, then legacy.
pub const VERSIONS: &[&str] = &["1.0.5", "1.0.4"];
pub const CURRENT: &str = VERSIONS[0];

/// Reads a list like `1.0.5,1.0.4` (PINT_AE_VERSIONS): known versions only, each once, at least one.
pub fn parse_versions(list: &str) -> Result<Vec<&'static str>, String> {
    let mut out: Vec<&'static str> = Vec::new();
    for v in list.split(',').map(str::trim) {
        let known = VERSIONS.iter().find(|k| **k == v).ok_or_else(|| {
            format!("PINT_AE_VERSIONS: {v:?} is not a supported PINT AE version ({})", VERSIONS.join(", "))
        })?;
        if out.contains(known) {
            return Err(format!("PINT_AE_VERSIONS lists {v} twice"));
        }
        out.push(known);
    }
    Ok(out)
}

/// The accepted versions in the order they are tried (current first, whatever order the setting lists).
pub fn order<'a>(accepted: &'a [&'static str]) -> impl Iterator<Item = &'static str> + 'a {
    VERSIONS.iter().copied().filter(move |v| accepted.contains(v))
}

/// The version a document satisfies first (current first), or the violations of the first accepted version
/// tried when it satisfies none.
pub fn first_satisfied(accepted: &[&'static str], ubl: &Ubl, doc: &Document) -> Result<&'static str, Vec<Violation>> {
    let mut first = None;
    for v in order(accepted) {
        let found = check(v, ubl, doc);
        if found.is_empty() {
            return Ok(v);
        }
        first.get_or_insert(found);
    }
    Err(first.unwrap_or_else(|| vec![fatal("asp-pint-version", "no PINT AE version is accepted (PINT_AE_VERSIONS)")]))
}

fn fatal(rule: &str, message: &str) -> Violation {
    Violation { rule: rule.into(), severity: "fatal", message: message.into() }
}

/// Apply one PINT AE release to a structurally parsed UBL document.
pub fn check(version: &str, ubl: &Ubl, doc: &Document) -> Vec<Violation> {
    let mut rules = rules::Rules::new(version, ubl, doc);
    rules.header();
    rules.codes(doc);
    rules.parties();
    rules.money();
    rules.groups();
    rules.vat();
    rules.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVOICE: &str = include_str!("../tests/fixtures/invoice.xml");
    const INVOICE_104: &str = include_str!("../tests/fixtures/invoice-1.0.4.xml");
    const CREDIT_NOTE: &str = include_str!("../tests/fixtures/credit-note.xml");
    const CREDIT_NOTE_LEGACY_ONLY: &str = include_str!("../tests/fixtures/credit-note-legacy-only-1.0.4.xml");
    const BOTH: &[&str] = VERSIONS;

    fn rules(version: &str, xml: &str) -> Vec<String> {
        let (u, d) = crate::ubl::read(xml).unwrap_or_else(|v| panic!("{v:?}"));
        check(version, &u, &d).into_iter().map(|v| v.rule).collect()
    }

    fn first(accepted: &[&'static str], xml: &str) -> Result<&'static str, Vec<String>> {
        let (u, d) = crate::ubl::read(xml).unwrap();
        first_satisfied(accepted, &u, &d).map_err(|v| v.into_iter().map(|v| v.rule).collect())
    }

    #[test]
    #[ignore = "timing sample, run in release mode"]
    fn measure_fixture_validation() {
        let start = std::time::Instant::now();
        for _ in 0..2000 {
            let (u, d) = crate::ubl::parse(std::hint::black_box(INVOICE_104)).unwrap();
            for version in BOTH {
                assert!(check(version, &u, &d).is_empty());
            }
        }
        eprintln!("Mean parse plus both releases: {:?}", start.elapsed() / 2000);
    }

    #[test]
    fn versions_setting() {
        assert_eq!(CURRENT, "1.0.5");
        assert_eq!(parse_versions("1.0.5,1.0.4").unwrap(), ["1.0.5", "1.0.4"]);
        assert_eq!(parse_versions(" 1.0.4 ").unwrap(), ["1.0.4"]);
        assert!(parse_versions("1.0.3").unwrap_err().contains("not a supported"));
        assert!(parse_versions("1.0.5,1.0.5").unwrap_err().contains("twice"));
        assert!(parse_versions("").is_err());
        // Tried current first, whatever order the setting gives.
        assert_eq!(order(&["1.0.4", "1.0.5"]).collect::<Vec<_>>(), ["1.0.5", "1.0.4"]);
    }

    /// The fixtures and the official artefacts agree (crates/asp/tests/official.rs checks the same documents
    /// against both versions' Schematron).
    #[test]
    fn fixtures_are_recorded_with_the_version_they_satisfy() {
        // A current document without the service accounting code: 1.0.5 only (ibr-185-ae in 1.0.4).
        assert_eq!(rules("1.0.5", INVOICE), Vec::<String>::new());
        assert_eq!(rules("1.0.4", INVOICE), ["ibr-185-ae"]);
        assert_eq!(first(BOTH, INVOICE), Ok("1.0.5"));
        assert_eq!(first(&["1.0.4"], INVOICE), Err(vec!["ibr-185-ae".into()]));
        // A 1.0.4 document that is also valid 1.0.5: recorded as current.
        assert_eq!(first(BOTH, INVOICE_104), Ok("1.0.5"));
        assert_eq!(first(&["1.0.4"], INVOICE_104), Ok("1.0.4"));
        // Two credit note reason codes: legacy only (ibr-198-ae is new in 1.0.5).
        assert_eq!(rules("1.0.5", CREDIT_NOTE_LEGACY_ONLY), ["ibr-198-ae"]);
        assert_eq!(first(BOTH, CREDIT_NOTE_LEGACY_ONLY), Ok("1.0.4"));
        // Only the current version accepted: refused with its violations.
        assert_eq!(first(&["1.0.5"], CREDIT_NOTE_LEGACY_ONLY), Err(vec!["ibr-198-ae".into()]));
        assert_eq!(first(BOTH, CREDIT_NOTE), Ok("1.0.5"));
        let (u, d) = crate::ubl::read(INVOICE).unwrap();
        assert_eq!(first_satisfied(&[], &u, &d).unwrap_err()[0].rule, "asp-pint-version");
    }

    /// The 1.0.4 artefacts never check a credit note's VAT breakdown against its VAT total (EN 16931 does), so
    /// a duplicated breakdown would pass as 1.0.4.
    #[test]
    fn a_credit_notes_vat_breakdown_adds_up_in_every_release() {
        let start = CREDIT_NOTE_LEGACY_ONLY.find("<cac:TaxSubtotal>").unwrap();
        let end = CREDIT_NOTE_LEGACY_ONLY.find("</cac:TaxSubtotal>").unwrap() + "</cac:TaxSubtotal>".len();
        let twice = CREDIT_NOTE_LEGACY_ONLY.replacen(
            &CREDIT_NOTE_LEGACY_ONLY[start..end],
            &CREDIT_NOTE_LEGACY_ONLY[start..end].repeat(2),
            1,
        );
        assert_eq!(rules("1.0.4", &twice), ["ibr-co-14"]);
        assert_eq!(rules("1.0.5", &twice), ["ibr-198-ae", "ibr-co-14"]);
        assert_eq!(first(BOTH, &twice), Err(vec!["ibr-198-ae".into(), "ibr-co-14".into()]));
    }

    /// The fixture with the buyer's legal registration identifier and electronic address replaced.
    fn buyer_with(company: &str, endpoint: &str) -> String {
        INVOICE_104
            .replace(
                "<cbc:EndpointID schemeID=\"0235\">1007654321</cbc:EndpointID>",
                &format!("<cbc:EndpointID schemeID=\"0235\">{endpoint}</cbc:EndpointID>"),
            )
            .replace(
                "<cbc:CompanyID schemeAgencyID=\"TL\" schemeAgencyName=\"Abu Dhabi DED\">CN-998877</cbc:CompanyID>",
                company,
            )
    }

    #[test]
    fn buyer_registration_type_is_relaxed_for_predefined_endpoints_in_1_0_5() {
        let untyped = "<cbc:CompanyID>CN-123</cbc:CompanyID>";
        let ordinary = buyer_with(untyped, "1007654321");
        assert!(ordinary.contains("CN-123"), "fixture shape changed");
        assert_eq!(rules("1.0.4", &ordinary), ["ibr-180-ae"]);
        assert_eq!(rules("1.0.5", &ordinary), ["ibr-180-ae"]);
        let outside = buyer_with(untyped, "9900000098");
        assert_eq!(rules("1.0.4", &outside), ["ibr-180-ae"]);
        assert_eq!(rules("1.0.5", &outside), Vec::<String>::new());
        assert_eq!(first(BOTH, &outside), Ok("1.0.5"));
        let typed =
            buyer_with("<cbc:CompanyID schemeAgencyID=\"EID\">784-1990-1234567-1</cbc:CompanyID>", "1007654321");
        assert!(BOTH.iter().all(|v| rules(v, &typed).is_empty()));
        // A trade licence needs its authority (BTAE-11), except for predefined endpoints in 1.0.5.
        let licence = "<cbc:CompanyID schemeAgencyID=\"TL\">TL-1</cbc:CompanyID>";
        assert_eq!(rules("1.0.5", &buyer_with(licence, "1007654321")), ["ibr-101-ae"]);
        assert_eq!(rules("1.0.4", &buyer_with(licence, "9900000099")), ["ibr-101-ae"]);
        assert_eq!(rules("1.0.5", &buyer_with(licence, "9900000099")), Vec::<String>::new());
        let named = "<cbc:CompanyID schemeAgencyID=\"TL\" schemeAgencyName=\"DED\">TL-1</cbc:CompanyID>";
        assert!(BOTH.iter().all(|v| rules(v, &buyer_with(named, "1007654321")).is_empty()));
    }

    #[test]
    fn items_both_goods_and_services() {
        let both =
            INVOICE_104.replace("<cbc:CommodityCode>S</cbc:CommodityCode>", "<cbc:CommodityCode>B</cbc:CommodityCode>");
        assert_eq!(rules("1.0.5", &both), ["ibr-186-ae"]);
        let classified = both.replace(
            "<cbc:CommodityCode>B</cbc:CommodityCode>",
            "<cbc:CommodityCode>B</cbc:CommodityCode><cbc:ItemClassificationCode listID=\"HS\">88098432</cbc:ItemClassificationCode>",
        );
        assert!(BOTH.iter().all(|v| rules(v, &classified).is_empty()));
        let no_service_code = classified.replace("<cac:AdditionalItemIdentification><cbc:ID schemeID=\"SAC\">998313</cbc:ID></cac:AdditionalItemIdentification>", "");
        assert_eq!(rules("1.0.4", &no_service_code), ["ibr-186-ae"]);
        assert_eq!(rules("1.0.5", &no_service_code), Vec::<String>::new());
    }

    #[test]
    fn seller_tax_identifier() {
        let start = INVOICE_104.find("<cac:PartyTaxScheme>").unwrap();
        let end = INVOICE_104.find("</cac:PartyTaxScheme>").unwrap() + "</cac:PartyTaxScheme>".len();
        let none = format!("{}{}", &INVOICE_104[..start], &INVOICE_104[end..]);
        assert_eq!(rules("1.0.5", &none), ["ibr-134-ae", "ibr-177-ae"]);
        assert_eq!(rules("1.0.4", &none), ["ibr-134-ae"], "The ordinary invoice still requires VAT registration");
        let agent = none.replace("00000000</cbc:ProfileExecutionID>", "00000100</cbc:ProfileExecutionID>");
        assert_eq!(rules("1.0.4", &agent), ["ibr-134-ae", "ibr-137-ae", "ibr-176-ae", "ibr-177-ae"]);
    }

    /// Values compared as written, XML white space only, every place a rule's context matches, the schema's content
    /// model: each case with the official artefacts' verdict (the same in both releases).
    #[test]
    fn the_official_rules_as_their_xpath_reads_them() {
        const FULL: &str = include_str!("../tests/pint_corpus/full-invoice.xml");
        let rules = |version: &str, xml: &str| -> Vec<String> {
            match crate::ubl::parse(xml) {
                Ok((u, d)) => check(version, &u, &d).into_iter().map(|v| v.rule).collect(),
                Err(v) => v.into_iter().map(|v| v.rule).collect(),
            }
        };
        let cases: [(&str, String, &[&str]); 13] = [
            (
                "currency with a space",
                INVOICE_104.replace(">AED</cbc:DocumentCurrencyCode>", ">AED </cbc:DocumentCurrencyCode>"),
                &["ibr-126", "ibr-159-ae", "ibr-175-ae", "ibr-co-15"],
            ),
            // Not out of scope: "480 " is no "480" (only ibr-cl-01 normalises).
            ("type code with a space", INVOICE_104.replace(">380</cbc:InvoiceTypeCode>", ">480 </cbc:InvoiceTypeCode>"), &[]),
            (
                "category with a no-break space",
                INVOICE_104.replace("<cac:ClassifiedTaxCategory><cbc:ID>S<", "<cac:ClassifiedTaxCategory><cbc:ID>S&#xA0;<"),
                &["aligned-ibrp-s-01", "aligned-ibrp-s-08", "ibr-139-ae"],
            ),
            (
                "document charge in another tax scheme",
                FULL.replacen("<cbc:Amount currencyID=\"AED\">10.00</cbc:Amount>\n    <cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>5</cbc:Percent><cac:TaxScheme><cbc:ID>VAT", "<cbc:Amount currencyID=\"AED\">10.00</cbc:Amount>\n    <cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>5</cbc:Percent><cac:TaxScheme><cbc:ID>TAX", 1),
                &["aligned-ibrp-037", "ibr-133-ae"],
            ),
            ("payee tax scheme without id", FULL.replace("<cac:PartyTaxScheme><cbc:CompanyID>100222222200003</cbc:CompanyID>", "<cac:PartyTaxScheme>"), &["ibr-sr-57"]),
            ("pricing exchange rate", FULL.replacen(">0.272294<", ">3.6725001<", 1), &["ibr-002-ae"]),
            ("sub-line item", FULL.replace("<cbc:Description>Travel time</cbc:Description>", ""), &["ibr-125-ae"]),
            ("price allowance reason", FULL.replace("<cbc:AllowanceChargeReasonCode>95</cbc:AllowanceChargeReasonCode>\n        <cbc:Amount currencyID=\"AED\">0<", "<cbc:AllowanceChargeReasonCode>ZZZ</cbc:AllowanceChargeReasonCode>\n        <cbc:Amount currencyID=\"AED\">0<"), &["ibr-cl-19"]),
            ("line VAT breakdown rate", FULL.replace("<cbc:TaxAmount currencyID=\"AED\">0</cbc:TaxAmount>\n            <cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>5", "<cbc:TaxAmount currencyID=\"AED\">0</cbc:TaxAmount>\n            <cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>7"), &["ibr-190-ae"]),
            ("beneficiary's emirate", FULL.replace("<cbc:CountrySubentity>AUH</cbc:CountrySubentity><cac:Country>", "<cbc:CountrySubentity>Dubai</cbc:CountrySubentity><cac:Country>"), &["ibr-128-ae"]),
            ("line period time", FULL.replace(">08:00:00</cbc:StartTime>", ">25:00:00</cbc:StartTime>"), &["asp-ubl"]),
            ("unknown element", INVOICE_104.replace("<cbc:BuyerReference>", "<cbc:Unknown>1</cbc:Unknown><cbc:BuyerReference>"), &["asp-ubl"]),
            ("address out of order", INVOICE_104.replace("<cbc:StreetName>Corniche Road</cbc:StreetName>\n        <cbc:CityName>Abu Dhabi</cbc:CityName>", "<cbc:CityName>Abu Dhabi</cbc:CityName><cbc:StreetName>Corniche Road</cbc:StreetName>"), &["asp-ubl"]),
        ];
        assert!(BOTH.iter().all(|v| rules(v, FULL).is_empty()));
        for (what, xml, expected) in cases {
            assert_ne!(xml, INVOICE_104, "{what}: the fixture changed");
            assert_ne!(xml, FULL, "{what}: the fixture changed");
            for version in BOTH {
                assert_eq!(rules(version, &xml), *expected, "{what} under {version}");
            }
        }
    }

    #[test]
    fn out_of_scope_documents_and_reverse_charge_allowances() {
        let oos = INVOICE_104.replace("<cbc:InvoiceTypeCode>380", "<cbc:InvoiceTypeCode>480");
        assert_eq!(rules("1.0.4", &oos), ["ibr-122-ae"], "standard rated lines");
        let zero = oos
            .replace("<cbc:ID>S</cbc:ID>", "<cbc:ID>Z</cbc:ID>")
            .replace(">5</cbc:Percent>", ">0</cbc:Percent>")
            .replace(">50.00<", ">0<")
            .replace(">1050.00<", ">1000.00<");
        assert_eq!(rules("1.0.4", &zero), Vec::<String>::new());
        assert_eq!(rules("1.0.5", &zero), ["ibr-122-ae"]);
        let exempt = zero
            .replace("<cbc:ID>Z</cbc:ID>", "<cbc:ID>E</cbc:ID>")
            .replace("<cbc:Percent>0</cbc:Percent>", "<cbc:TaxExemptionReasonCode>EX</cbc:TaxExemptionReasonCode>")
            .replace(r#"<cac:TaxTotal><cbc:TaxAmount currencyID="AED">0</cbc:TaxAmount></cac:TaxTotal>"#, "");
        assert!(BOTH.iter().all(|v| rules(v, &exempt).is_empty()));
        // Reverse charge document level allowance: rate 0 in 1.0.4, above 0 in 1.0.5; never both.
        let ac = |rate: &str| {
            let adjustment = format!(
                r#"<cac:AllowanceCharge>
                <cbc:ChargeIndicator>false</cbc:ChargeIndicator><cbc:AllowanceChargeReason>Rebate</cbc:AllowanceChargeReason>
                <cbc:Amount currencyID="AED">0</cbc:Amount>
                <cac:TaxCategory><cbc:ID>AE</cbc:ID><cbc:Percent>{rate}</cbc:Percent>
                <cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory>
                </cac:AllowanceCharge>"#
            );
            INVOICE_104.replacen("<cac:TaxTotal>",&format!("{adjustment}<cac:TaxTotal>"),1)
                .replacen("</cac:TaxTotal>",r#"<cac:TaxSubtotal>
                    <cbc:TaxableAmount currencyID="AED">0</cbc:TaxableAmount><cbc:TaxAmount currencyID="AED">0</cbc:TaxAmount>
                    <cac:TaxCategory><cbc:ID>AE</cbc:ID><cbc:Percent>5</cbc:Percent>
                    <cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory>
                    </cac:TaxSubtotal></cac:TaxTotal>"#,1)
                .replace("<cbc:PayableAmount",r#"<cbc:AllowanceTotalAmount currencyID="AED">0</cbc:AllowanceTotalAmount>
                    <cbc:ChargeTotalAmount currencyID="AED">0</cbc:ChargeTotalAmount><cbc:PayableAmount"#)
        };
        assert_eq!(rules("1.0.4", &ac("0")), Vec::<String>::new());
        assert_eq!(rules("1.0.5", &ac("0")), ["aligned-ibrp-ae-06"]);
        assert_eq!(rules("1.0.4", &ac("5")), ["aligned-ibrp-ae-06"]);
        assert_eq!(rules("1.0.5", &ac("5")), Vec::<String>::new());
        assert_eq!(
            rules("1.0.5", &ac("5").replacen("<cbc:ChargeIndicator>false", "<cbc:ChargeIndicator>true", 1)),
            Vec::<String>::new()
        );
        assert_eq!(
            rules("1.0.4", &ac("5").replacen("<cbc:ChargeIndicator>false", "<cbc:ChargeIndicator>true", 1)),
            ["aligned-ibrp-ae-07"]
        );
    }
}
