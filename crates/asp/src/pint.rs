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

use crate::ubl::{Ubl, Violation, fatal};
use peppol::xml::Document;
use time::{Date, macros::date};

/// Accepted PINT AE (Billing and Self-Billing) releases, current first, then legacy.
pub const VERSIONS: &[&str] = &["1.0.5", "1.0.4"];
pub const CURRENT: &str = VERSIONS[0];
/// The first day it is the one to use (the table that [`crate::rules::Release::from`] names).
pub const CURRENT_FROM: Date = date!(2026 - 12 - 03);

/// Where OpenPeppol shows the rules of a release (1.0.4 has no address of its own: it is at the one without a version).
fn pages(version: &str) -> String {
    let version = if version == "1.0.4" { String::new() } else { format!("/v{version}") };
    format!("https://docs.peppol.eu/poac/ae{version}")
}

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

/// Apply one PINT AE release to a structurally parsed UBL document.
pub fn check(version: &str, ubl: &Ubl, doc: &Document) -> Vec<Violation> {
    let mut rules = rules::Rules::new(version, ubl, doc);
    rules.header();
    rules.codes(doc);
    rules.parties();
    rules.money();
    rules.groups();
    rules.vat();
    rules.finish(&pages(version))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const INVOICE: &str = include_str!("../tests/fixtures/invoice.xml");
    const INVOICE_104: &str = include_str!("../tests/fixtures/invoice-1.0.4.xml");
    const USD: &str = include_str!("../tests/fixtures/invoice-usd.xml");
    /// Its VAT total in the second currency.
    const DIRHAMS: &str =
        "  <cac:TaxTotal>\n    <cbc:TaxAmount currencyID=\"AED\">183.63</cbc:TaxAmount>\n  </cac:TaxTotal>\n";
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

    /// texts.txt has a sentence for each rule that the code can raise, and no other; what it leads through is UBL's.
    #[test]
    fn every_rule_has_a_sentence_of_its_own() {
        let code = [
            include_str!("pint/codes.rs"),
            include_str!("pint/groups.rs"),
            include_str!("pint/money.rs"),
            include_str!("pint/parties.rs"),
            include_str!("pint/rules.rs"),
            include_str!("pint/vat.rs"),
        ]
        .concat();
        let raised: std::collections::BTreeSet<&str> =
            code.split('"').filter(|s| s.starts_with("ibr-") || s.starts_with("aligned-ibrp-")).collect();
        let rows: Vec<Vec<&str>> = include_str!("pint/texts.txt")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.splitn(3, ' ').collect())
            .collect();
        assert_eq!(rows.iter().map(|r| r[0]).collect::<Vec<_>>(), raised.into_iter().collect::<Vec<_>>());
        let ubl = include_str!("ubl/model.txt");
        for row in rows {
            let [rule, steps, text] = row[..] else { panic!("{row:?}") };
            assert!((20..=400).contains(&text.len()) && !text.ends_with('.'), "{rule}: {text}");
            for name in steps.split(['/', '|']).filter(|s| !matches!(*s, "" | "." | "..")) {
                assert!(ubl.contains(&format!(":{name}")), "{rule}: {name} is no element");
            }
        }
    }

    /// The element that a rule is about, or that lacks something: with its place among those of its name, by the names
    /// of the document; and the page of the rule.
    #[test]
    fn a_refusal_says_where_it_is() {
        let found = |version: &str, xml: &str, rule: &str| {
            let (u, d) = crate::ubl::parse(xml).unwrap_or_else(|v| panic!("{v:?}"));
            let v = check(version, &u, &d).into_iter().find(|v| v.rule == rule).unwrap_or_else(|| panic!("no {rule}"));
            (v.xpath.unwrap().to_string(), v.line.unwrap(), v.link.unwrap().to_string())
        };
        let start = INVOICE.find("  <cac:InvoiceLine>").unwrap();
        let end = INVOICE.find("</Invoice>").unwrap();
        let second =
            INVOICE[start..end].replacen("      <cbc:Description>Installation service</cbc:Description>\n", "", 1);
        let two = format!("{}{second}</Invoice>", &INVOICE[..end]);
        let total = INVOICE.replace(">1050.00</cbc:TaxInclusiveAmount>", ">1050.01</cbc:TaxInclusiveAmount>");
        let zero = INVOICE.replace("<cbc:ID>S<", "<cbc:ID>Z<").replace("<cbc:Percent>5<", "<cbc:Percent>0<");
        let own_names = INVOICE
            .replace(
                "<cbc:DocumentCurrencyCode>AED<",
                &format!("<DocumentCurrencyCode xmlns=\"{}\">XYZ<", crate::ubl::CBC),
            )
            .replace("</cbc:DocumentCurrencyCode>", "</DocumentCurrencyCode>");
        // The registration number in a group of its own, and beside it a tax number that is right.
        let register = |name: &str, number: &str, type_: &str| {
            let start = INVOICE.find(&format!("<cbc:RegistrationName>{name}")).unwrap();
            let own = "</cac:PartyLegalEntity>\n      <cac:PartyLegalEntity>\n        <cbc:CompanyID";
            let (before, after) = INVOICE.split_at(start);
            let end = after.find(&format!(">{number}<")).unwrap();
            let split = format!("{}{own}{type_}{}", &after[..after.find("<cbc:CompanyID").unwrap()], &after[end..]);
            let tin = "<cac:PartyTaxScheme><cbc:CompanyID>1001234567</cbc:CompanyID><cac:TaxScheme><cbc:ID>TIN</cbc:ID>\
                       </cac:TaxScheme></cac:PartyTaxScheme><cac:PartyLegalEntity>";
            format!("{before}{split}").replacen("<cac:PartyLegalEntity>", tin, 1)
        };
        let buyers = |type_: &str| register("Oasis Retail LLC", "CN-998877", type_);
        // (Where the buyer has no TIN of its own.)
        let deemed = buyers(" schemeAgencyID=\"X\"").replace(">1007654321<", ">9900000097<");
        let sellers = |type_: &str| register("Falcon Trading L.L.C", "1234567", type_);
        const FULL: &str = include_str!("../tests/pint_corpus/full-invoice.xml");
        let numbers = FULL.replacen(">100123456700003<", ">100123456700004<", 1).replace("555500003<", "555500004<");
        const PARTY: &str = "/Invoice/cac:AccountingSupplierParty/cac:Party";
        const BUYER: &str = "/Invoice/cac:AccountingCustomerParty/cac:Party";
        const LINE: &str = "/Invoice/cac:InvoiceLine";
        let put = |before: &str, what: &str| INVOICE.replacen(before, &format!("{what}{before}"), 1);
        let identified = |ids: [&str; 3]| {
            ids.map(|id| format!("<cac:PartyIdentification><cbc:ID{id}</cbc:ID></cac:PartyIdentification>")).concat()
        };
        let payee = identified([" schemeID=\"SEPA\">1", ">2", ">3"]);
        let payee =
            format!("<cac:PayeeParty>{payee}<cac:PartyName><cbc:Name>P</cbc:Name></cac:PartyName></cac:PayeeParty>");
        let taxed = |scheme: &str| {
            format!(
                "<cac:PartyTaxScheme><cbc:CompanyID>1001234567</cbc:CompanyID><cac:TaxScheme><cbc:ID>{scheme}</cbc:ID>\
                 </cac:TaxScheme></cac:PartyTaxScheme>"
            )
        };
        let referred = |name: &str, codes: [&str; 3]| {
            codes
                .map(|code| {
                    let code = format!("<cbc:DocumentTypeCode>{code}</cbc:DocumentTypeCode>");
                    format!("<cac:{name}><cbc:ID>1</cbc:ID>{code}</cac:{name}>")
                })
                .concat()
        };
        let scrap = "<cac:CommodityClassification><cbc:ItemClassificationCode listID=\"STI\">1\
                     </cbc:ItemClassificationCode></cac:CommodityClassification>";
        // Beside the VAT number: two more tax numbers of the seller, or the buyer's TIN before or after it.
        let taxes = |schemes: [&str; 2]| put("<cac:PartyTaxScheme>", &schemes.map(taxed).concat());
        let tin_first = put("<cac:PartyTaxScheme>\n        <cbc:CompanyID>100765432100003", &taxed("TIN"));
        let tin_last = put("<cac:PartyLegalEntity>\n        <cbc:RegistrationName>Oasis", &taxed("TIN"));
        const DOLLARS: &str = "  <cac:TaxTotal>\n    <cbc:TaxAmount currencyID=\"USD\">50.00</cbc:TaxAmount>\n";
        const IN_AED: &str = "    <cbc:DocumentDescription>3856.13</cbc:DocumentDescription>\n";
        for (xml, rule, xpath, line) in [
            (total, "ibr-co-15", "/Invoice/cac:LegalMonetaryTotal/cbc:TaxInclusiveAmount".to_string(), 71),
            (two.clone(), "ibr-125-ae", format!("{LINE}[2]/cac:Item"), 102),
            // Nothing to point at: the element that lacks it.
            (INVOICE.replace("  <cbc:DueDate>2027-01-14</cbc:DueDate>\n", ""), "ibr-127-ae", "/Invoice".into(), 2),
            (
                INVOICE.replace("<cbc:CityName>Dubai</cbc:CityName>", ""),
                "ibr-143-ae",
                format!("{PARTY}/cac:PostalAddress"),
                18,
            ),
            // From the line's category to the line's own amounts, and from any line to the buyer.
            (zero.clone(), "ibr-165-ae", format!("{LINE}/cac:ItemPriceExtension/cac:TaxTotal/cbc:TaxAmount"), 95),
            (zero, "aligned-ibrp-z-09", "/Invoice/cac:TaxTotal/cac:TaxSubtotal/cbc:TaxAmount".into(), 64),
            (own_names, "ibr-cl-04", "/Invoice/DocumentCurrencyCode".into(), 12),
            // Not the first group of its name, but the one with the number.
            (buyers(""), "ibr-180-ae", format!("{BUYER}/cac:PartyLegalEntity[2]/cbc:CompanyID"), 54),
            (deemed, "ibr-183-ae", format!("{BUYER}/cac:PartyLegalEntity[2]/cbc:CompanyID"), 54),
            (sellers(""), "ibr-181-ae", format!("{PARTY}/cac:PartyLegalEntity[2]/cbc:CompanyID"), 33),
            (
                sellers(" schemeAgencyID=\"X\""),
                "ibr-173-ae",
                format!("{PARTY}/cac:PartyLegalEntity[2]/cbc:CompanyID"),
                33,
            ),
            // Two numbers are wrong: the seller's comes before that of the tax representative.
            (numbers, "ibr-132-ae", format!("{PARTY}/cac:PartyTaxScheme/cbc:CompanyID"), 48),
            // Nor the first group of its name when only a later one has what is wrong.
            (
                put("<cac:ClassifiedTaxCategory>", scrap),
                "ibr-188-ae",
                format!("{LINE}/cac:Item/cac:CommodityClassification[2]/cbc:ItemClassificationCode"),
                82,
            ),
            // The total with VAT in AED: the reference that lacks it, or the invoice, which has none.
            (USD.replace(IN_AED, ""), "ibr-175-ae", "/Invoice/cac:AdditionalDocumentReference".into(), 15),
            (USD.replace("aedtotal-incl-vat", "other"), "ibr-175-ae", "/Invoice".into(), 2),
            // The VAT total in the second currency: with another sign, or either of the two is missing.
            (USD.replacen(">183.63<", ">-183.63<", 1), "ibr-084", "/Invoice/cac:TaxTotal[2]".into(), 79),
            (USD.replace(DIRHAMS, ""), "ibr-084", "/Invoice".into(), 2),
            (USD.replace("currencyID=\"USD\">50.00", "currencyID=\"EUR\">50.00"), "ibr-084", "/Invoice".into(), 2),
            (USD.replace("currencyID=\"AED\">183.63", "currencyID=\"EUR\">183.63"), "ibr-053", "/Invoice".into(), 2),
            // One too many of a kind is the second of that kind, not what has the same name and is right.
            (USD.replace(DIRHAMS, &DIRHAMS.repeat(2)), "ibr-sr-66", "/Invoice/cac:TaxTotal[3]".into(), 82),
            (
                USD.replace(DIRHAMS, &format!("{DIRHAMS}{DOLLARS}  </cac:TaxTotal>\n")),
                "ibr-sr-65",
                "/Invoice/cac:TaxTotal[3]".into(),
                82,
            ),
            (USD.replace("currencyID=\"USD\">50.00", "currencyID=\"EUR\">50.00"), "ibr-sr-65", "/Invoice".into(), 2),
            (
                put("<cac:PartyName>", &identified([">1", " schemeID=\"SEPA\">2", " schemeID=\"SEPA\">3"])),
                "ibr-sr-69",
                format!("{PARTY}/cac:PartyIdentification[3]/cbc:ID"),
                17,
            ),
            (
                put("<cac:PaymentMeans>", &payee),
                "ibr-105",
                "/Invoice/cac:PayeeParty/cac:PartyIdentification[3]/cbc:ID".into(),
                56,
            ),
            (taxes(["TIN", "VAT"]), "aligned-ibrp-sr-12", format!("{PARTY}/cac:PartyTaxScheme[3]"), 25),
            (taxes(["TIN", "VAT"]), "ibr-sr-70", format!("{PARTY}/cac:PartyTaxScheme[3]"), 25),
            (taxes(["TIN", "VAT"]), "ibr-178-ae", format!("{PARTY}/cac:PartyTaxScheme[3]"), 25),
            (taxes(["TIN", "VAT"]), "ibr-sr-42", format!("{PARTY}/cac:PartyTaxScheme[3]"), 25),
            (taxes(["TIN", "TAX"]), "ibr-sr-70", format!("{PARTY}/cac:PartyTaxScheme[2]"), 25),
            (taxes(["TIN", "TAX"]), "ibr-178-ae", format!("{PARTY}/cac:PartyTaxScheme[2]"), 25),
            // Of the buyer's two the VAT number stays, wherever it is.
            (tin_first.clone(), "ibr-179-ae", format!("{BUYER}/cac:PartyTaxScheme[1]"), 46),
            (tin_first, "ibr-104", format!("{BUYER}/cac:PartyTaxScheme[1]"), 46),
            (tin_last.clone(), "ibr-179-ae", format!("{BUYER}/cac:PartyTaxScheme[2]"), 50),
            (tin_last, "ibr-104", format!("{BUYER}/cac:PartyTaxScheme[2]"), 50),
            (
                put("<cac:AccountingSupplierParty>", &referred("AdditionalDocumentReference", ["380", "130", "130"])),
                "ibr-078",
                "/Invoice/cac:AdditionalDocumentReference[3]".into(),
                14,
            ),
            (
                put("<cac:Item>", &referred("DocumentReference", ["380", "130", "130"])),
                "ibr-089",
                format!("{LINE}/cac:DocumentReference[3]"),
                78,
            ),
            (
                put("<cac:Item>", &referred("DocumentReference", ["130", "380", "380"])),
                "ibr-sr-68",
                format!("{LINE}/cac:DocumentReference[3]"),
                78,
            ),
        ] {
            let page = format!("https://docs.peppol.eu/poac/ae/v1.0.5/pint-ae/trn-invoice/rule/{rule}/");
            assert_eq!(found("1.0.5", &xml, rule), (xpath, line, page), "{rule}");
        }
        // Other documents have pages of their own, and so has the release before.
        let credit = CREDIT_NOTE_LEGACY_ONLY.replace("billing", "selfbilling");
        let page = "https://docs.peppol.eu/poac/ae/pint-ae-sb/trn-creditnote/rule/ibr-cl-01/";
        assert_eq!(found("1.0.4", &credit, "ibr-cl-01").2, page);
    }

    /// What a sentence says to write is accepted then: the margin scheme has no category for an allowance or charge of
    /// the document, and self-billing has an identifier of its own.
    #[test]
    fn a_sentence_leads_out_of_the_mistake() {
        let said = |version: &str, xml: &str| -> BTreeMap<String, String> {
            let (u, d) = crate::ubl::parse(xml).unwrap_or_else(|v| panic!("{v:?}"));
            check(version, &u, &d).into_iter().map(|v| (v.rule, v.message)).collect()
        };
        let margin = INVOICE_104
            .replace("00000000</cbc:ProfileExecutionID>", "00100000</cbc:ProfileExecutionID>")
            .replace("<cbc:ID>S<", "<cbc:ID>N<")
            .replace(">50.00<", ">0<")
            .replace(">1050.00<", ">1000.00<");
        for version in BOTH {
            assert_eq!(said(version, &margin), BTreeMap::new(), "without them");
            for (charge, rule) in [("false", "ibr-115-ae"), ("true", "ibr-114-ae")] {
                for (category, rule) in [("N", rule), ("S", "ibr-116-ae")] {
                    let adjustment = format!(
                        "<cac:AllowanceCharge><cbc:ChargeIndicator>{charge}</cbc:ChargeIndicator>\
                         <cbc:AllowanceChargeReason>x</cbc:AllowanceChargeReason>\
                         <cbc:Amount currencyID=\"AED\">0</cbc:Amount>\
                         <cac:TaxCategory><cbc:ID>{category}</cbc:ID><cbc:Percent>5</cbc:Percent>\
                         <cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory>\
                         </cac:AllowanceCharge><cac:TaxTotal>"
                    );
                    let found = said(version, &margin.replacen("<cac:TaxTotal>", &adjustment, 1));
                    let message = &found[rule];
                    assert!(message.contains("put it into the price of the line"), "{version} {category}: {message}");
                }
            }
            // The buyer's TIN beside its VAT number has to go: called VAT, it would be a second one, and no TRN.
            const VAT: &str = "<cbc:CompanyID>100765432100003</cbc:CompanyID>";
            let tin = "<cbc:CompanyID>1007654321</cbc:CompanyID><cac:TaxScheme><cbc:ID>TIN</cbc:ID></cac:TaxScheme>\
                       </cac:PartyTaxScheme><cac:PartyTaxScheme>";
            assert_eq!(said(version, INVOICE_104), BTreeMap::new(), "without it");
            let found = said(version, &INVOICE_104.replacen(VAT, &format!("{tin}{VAT}"), 1));
            assert_eq!(found.keys().collect::<Vec<_>>(), ["ibr-104", "ibr-133-ae", "ibr-179-ae"], "{version}");
            assert!(found["ibr-133-ae"].contains("leave out the cac:PartyTaxScheme"), "{}", found["ibr-133-ae"]);
            assert!(found["ibr-179-ae"].contains("more than one tax number"), "{}", found["ibr-179-ae"]);
            let any = INVOICE_104.replace("billing-1@ae-1<", "billing-1@ae-1*<");
            let message = &said(version, &any)["ibr-sr-63"];
            assert!(message.contains(crate::ubl::BILLING) && message.contains(crate::ubl::SELF_BILLING), "{message}");
        }
    }

    /// A sentence says what the rule asks for and names no cause that is not one: a rule fails for what is missing too,
    /// and for either of two that do not go together. (Each claim was made once, and is not so in the document.)
    #[test]
    fn a_sentence_takes_nothing_for_granted() {
        let without = |xml: &str, from: &str, to: &str| {
            let start = xml.find(from).unwrap();
            let end = start + xml[start..].find(to).unwrap() + to.len();
            format!("{}{}", &xml[..start], &xml[end..])
        };
        let with = |xml: &str, old: &str, new: &str| {
            assert!(xml.contains(old), "{old}");
            xml.replacen(old, new, 1)
        };
        const LINE_VAT: &str = "<cac:ClassifiedTaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>5</cbc:Percent>";
        const VAT: &str = "<cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>5</cbc:Percent><cac:TaxScheme><cbc:ID>VAT<";
        let other_scheme = VAT.replace("VAT<", "GST<");
        let allowance = format!(
            "<cac:AllowanceCharge><cbc:ChargeIndicator>false</cbc:ChargeIndicator><cbc:AllowanceChargeReason>x\
             </cbc:AllowanceChargeReason><cbc:Amount currencyID=\"AED\">0</cbc:Amount>{other_scheme}/cbc:ID>\
             </cac:TaxScheme></cac:TaxCategory></cac:AllowanceCharge><cac:TaxTotal>"
        );
        let no_category = without(INVOICE, "<cac:ClassifiedTaxCategory>", "</cac:ClassifiedTaxCategory>");
        let no_currency = without(INVOICE, "<cbc:DocumentCurrencyCode>", "</cbc:DocumentCurrencyCode>");
        let no_rate = with(INVOICE, VAT, &VAT.replace("<cbc:Percent>5</cbc:Percent>", ""));
        let no_vat = with(INVOICE, VAT, &other_scheme);
        let out_of_scope = with(INVOICE, ">380<", ">480<");
        let passport = with(
            INVOICE,
            "\"TL\" schemeAgencyName=\"Dubai Department of Economy and Tourism\"",
            "\"PAS\" schemeAgencyName=\"Emirates\"",
        );
        let unknown_buyer = without(INVOICE, "<cbc:EndpointID schemeID=\"0235\">1007654321", "</cbc:EndpointID>");
        let unknown_buyer = without(
            &unknown_buyer,
            "<cbc:CompanyID schemeAgencyID=\"TL\" schemeAgencyName=\"Abu Dhabi DED\">",
            "</cbc:CompanyID>",
        );
        let words = "<cac:ClassifiedTaxCategory><cbc:ID>E</cbc:ID><cbc:TaxExemptionReason>x</cbc:TaxExemptionReason>";
        let unlisted = "S</cbc:CommodityCode><cbc:ItemClassificationCode>88098432</cbc:ItemClassificationCode>";
        let service = "<cac:AdditionalItemIdentification><cbc:ID>998313</cbc:ID></cac:AdditionalItemIdentification>\
                       <cac:CommodityClassification>";
        for (xml, rule, claim) in [
            (&no_category, "ibr-151-ae", "Every line is exempt"),
            (&no_category, "aligned-ibrp-s-01", "none without them"),
            (&with(USD, DIRHAMS, ""), "ibr-084", "do not have the same sign"),
            (&without(USD, "<cac:TaxTotal>", "</cac:TaxTotal>"), "ibr-co-15", "is wrong"),
            (&without(INVOICE, "<cbc:BaseQuantity", "</cbc:BaseQuantity>"), "ibr-147-ae", "is wrong"),
            (&no_rate, "aligned-ibrp-s-08", "is wrong"),
            (&no_rate, "aligned-ibrp-s-09", "is wrong"),
            (&no_vat, "aligned-ibrp-048", "has no rate"),
            (&no_vat, "aligned-ibrp-047", "has no VAT category"),
            (&with(INVOICE, "<cac:TaxTotal>", &allowance), "aligned-ibrp-032", "has no VAT category"),
            (
                &with(INVOICE, "<cbc:InvoicedQuantity unitCode=\"HUR\">", "<cbc:InvoicedQuantity>"),
                "ibr-088",
                "another unit",
            ),
            (&no_currency, "ibr-126", "is not in the currency"),
            (&no_currency, "ibr-159-ae", "A document in another currency"),
            (&no_currency, "ibr-175-ae", "A document in another currency"),
            (&without(USD, "<cbc:CalculationRate>", "</cbc:CalculationRate>"), "ibr-153-ae", "does not name"),
            (&out_of_scope, "ibr-122-ae", "write one of them"),
            (&with(&out_of_scope, ">00000000<", ">01000000<"), "ibr-157-ae", "write 0"),
            (&passport, "ibr-012-ae", "has no issuing country"),
            (&passport.replace(" schemeAgencyID=\"PAS\"", ""), "ibr-173-ae", "is not in the code list"),
            (&with(INVOICE, "<cbc:ID>VAT</cbc:ID>", "<cbc:Name>VAT</cbc:Name>"), "ibr-148-ae", "is not a TIN"),
            (&unknown_buyer, "ibr-149-ae", "is not a TIN"),
            (&with(INVOICE, LINE_VAT, words), "ibr-167-ae", "has no exemption reason"),
            (&with(INVOICE, "S</cbc:CommodityCode>", unlisted), "ibr-188-ae", "is not of the Harmonized System"),
            (&with(INVOICE, "<cac:CommodityClassification>", service), "ibr-189-ae", "has another scheme"),
        ] {
            let (u, d) = crate::ubl::parse(xml).unwrap_or_else(|v| panic!("{rule}: {v:?}"));
            let found = check(CURRENT, &u, &d);
            let v = found.iter().find(|v| v.rule == rule).unwrap_or_else(|| panic!("no {rule}: {found:?}"));
            assert!(!v.message.contains(claim), "{rule}: {}", v.message);
        }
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
