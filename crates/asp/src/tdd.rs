//! The Peppol AE Tax Data Document (TDD) 1.0.5 (<https://docs.peppol.eu/poac/ae/v1.0.5/ae-tdd/>): what corner 2
//! (role 01, sender) and corner 3 (role 02, receiver) report to the FTA's corner 5 over Peppol. Type `S`
//! submits a document, `R` resubmits after a C5 rejection, `W` withdraws an outbound TDD after C3 rejects the
//! business document, and `F` (the "TDS") reports an inbound invoice that failed validation at corner 3.

use peppol::xml::{Document, esc, esc_attr};

use crate::ubl::{CAC, CBC, Ubl};

pub const TDD_NS: &str = "urn:peppol:schema:taxdata:1.0";
pub const CEC: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonExtensionComponents-2";
pub const CUSTOMIZATION_ID: &str = "urn:peppol:taxdata:ae-1";
pub const PROFILE_ID: &str = "urn:peppol:taxreporting";
/// Peppol code list: AE Tax Data Document v1.0.
pub const DOCUMENT_TYPE: &str = "urn:peppol:schema:taxdata:1.0::TaxData##urn:peppol:taxdata:ae-1::1.0";
pub const DOCUMENT_TYPE_SCHEME: &str = "busdox-docid-qns";
pub const SPIS: &str = "0242";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 01: the party that issued and sent the document.
    Sender,
    /// 02: the party that received it.
    Receiver,
}

#[derive(Debug, Clone)]
pub struct Reporting<'a> {
    pub role: Role,
    /// `S` submit, `R` resubmit after C5 rejection, `W` withdraw after C3 rejection, `F` failed validation (C3 only).
    pub type_code: &'a str,
    /// Tax Data Document scope: `D` domestic, `IP` international Peppol, `INP` international non-Peppol.
    pub scope: &'a str,
    /// The reporting taxable person's Peppol participant (`0235:…`).
    pub reporter: &'a str,
    /// The FTA's corner 5, SPIS value (scheme 0242).
    pub c5_id: &'a str,
    /// Our own SPIS id (the AP's seat id), as the reporter's representative.
    pub representative_id: &'a str,
    /// SBDH InstanceIdentifier of the invoice's transmission.
    pub transport_header_id: Option<&'a str>,
    /// `YYYY-MM-DD` and `HH:MM:SSZ` of the report.
    pub date: &'a str,
    pub time: &'a str,
}

fn split_participant(p: &str) -> (&str, &str) {
    p.split_once(':').unwrap_or(("0235", p))
}

/// The `TDT-011` (`pxs:DocumentScope`) value per UAE Peppol DCTCE Solution Architecture 1.0.5 (§3.2, §4.2, §5.2,
/// §7.2, §13.4) and Enterprise Interoperability Architecture 1.0.0 (§5.3):
/// * `INP` — outbound to a predefined / report-only endpoint (`0235:9900000097` deemed supply, `0235:9900000098`
///   buyer not subject to UAE e-invoicing, `0235:9900000099` non-Peppol export, or any configured report-only endpoint)
/// * `IP` — outbound over Peppol to a non-UAE (`!0235:*`) receiver
/// * `D` — domestic UAE (`0235:*` sender and `0235:*` non-predefined receiver, outbound or inbound)
pub fn scope(outbound: bool, report_only: bool, receiver: &str) -> &'static str {
    if !outbound {
        "D"
    } else if report_only {
        "INP"
    } else if !crate::ubl::is_uae(receiver) {
        "IP"
    } else {
        "D"
    }
}

/// The invoice as it goes into SourceDocument: no XML declaration and no attachment content
/// (TDD BIS §2.2: EmbeddedDocumentBinaryObject is not part of the inserted source document).
pub fn source_without_attachments(doc: &Document) -> String {
    let (root_start, root_end) = doc.el(doc.root).span;
    let mut cuts: Vec<(usize, usize)> = (0..doc.nodes.len())
        .filter(|&i| i != doc.root && doc.is(i, CBC, "EmbeddedDocumentBinaryObject"))
        .map(|i| doc.el(i).span)
        .collect();
    cuts.sort();
    let mut out = String::new();
    let mut pos = root_start;
    for (s, e) in cuts {
        // An attachment element nested in one already cut out goes with it.
        if s < pos {
            continue;
        }
        out.push_str(&doc.source[pos..s]);
        pos = e;
    }
    out.push_str(&doc.source[pos..root_end]);
    out
}

fn tax_scheme(company_id: &str, scheme: &str) -> String {
    format!(
        "<cac:PartyTaxScheme><cbc:CompanyID>{}</cbc:CompanyID><cac:TaxScheme><cbc:ID>{}</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>",
        esc(company_id),
        esc(scheme)
    )
}

fn legal_name(name: &str) -> String {
    format!("<cac:PartyLegalEntity><cbc:RegistrationName>{}</cbc:RegistrationName></cac:PartyLegalEntity>", esc(name))
}

fn amount(tag: &str, currency: &str, v: &rust_decimal::Decimal) -> String {
    format!("<cbc:{tag} currencyID=\"{}\">{}</cbc:{tag}>", esc_attr(currency), v)
}

/// The REPORTED DOCUMENT group extracted from the invoice.
fn reported_document(u: &Ubl) -> String {
    let mut x = format!(
        "<pxs:ReportedDocument><cbc:CustomizationID>{}</cbc:CustomizationID><cbc:ProfileID>{}</cbc:ProfileID><cbc:ID>{}</cbc:ID><cbc:UUID>{}</cbc:UUID><cbc:IssueDate>{}</cbc:IssueDate>",
        esc(&u.customization_id),
        esc(&u.profile_id),
        esc(&u.number),
        esc(&u.uuid),
        esc(&u.issue_date)
    );
    if let Some(t) = &u.issue_time {
        x += &format!("<cbc:IssueTime>{}</cbc:IssueTime>", esc(t));
    }
    x += &format!(
        "<pxs:DocumentTypeCode>{}</pxs:DocumentTypeCode><cbc:DocumentCurrencyCode>{}</cbc:DocumentCurrencyCode>",
        esc(&u.type_code),
        esc(&u.currency)
    );
    if let Some(tc) = u.tax_currency.as_deref().filter(|t| *t != u.currency) {
        x += &format!("<cbc:TaxCurrencyCode>{}</cbc:TaxCurrencyCode>", esc(tc));
    }
    // Seller: VAT identifier and/or tax registration identifier, then the name (ibr-tdd-42, ibr-tdd-58).
    x += "<cac:AccountingSupplierParty><cac:Party>";
    if let Some(vat) = &u.seller.vat_id {
        x += &tax_scheme(vat, "VAT");
    }
    if let Some((reg, scheme)) = &u.seller.tax_registration_id {
        x += &tax_scheme(reg, scheme);
    }
    x += &legal_name(u.seller.name.as_deref().unwrap_or_default());
    x += "</cac:Party></cac:AccountingSupplierParty>";
    if let Some(name) = &u.buyer.name {
        x += "<cac:AccountingCustomerParty><cac:Party>";
        if let Some((id, scheme)) = &u.buyer.identifier {
            match scheme {
                Some(s) => {
                    x += &format!(
                        "<cac:PartyIdentification><cbc:ID schemeID=\"{}\">{}</cbc:ID></cac:PartyIdentification>",
                        esc_attr(s),
                        esc(id)
                    )
                }
                None => {
                    x += &format!("<cac:PartyIdentification><cbc:ID>{}</cbc:ID></cac:PartyIdentification>", esc(id))
                }
            }
        }
        if let Some(vat) = &u.buyer.vat_id {
            x += &tax_scheme(vat, "VAT");
        }
        x += &legal_name(name);
        x += "</cac:Party></cac:AccountingCustomerParty>";
    }
    // One tax total per currency, the first the invoice gives (PINT AE 1.0.4 allows more): the document
    // currency, then the tax accounting currency (ibr-tdd-34..36).
    let tax_currency = u.tax_currency.as_deref().filter(|t| *t != u.currency);
    for cur in std::iter::once(u.currency.as_str()).chain(tax_currency) {
        if let Some((c, v)) = u.tax_totals.iter().find(|(c, _)| c == cur) {
            x += &format!("<cac:TaxTotal>{}</cac:TaxTotal>", amount("TaxAmount", c, v));
        }
    }
    x += &format!(
        "<pxs:MonetaryTotal>{}</pxs:MonetaryTotal></pxs:ReportedDocument>",
        amount("TaxExclusiveAmount", &u.currency, &u.tax_exclusive)
    );
    x
}

/// Validates that `u` and `source` contain all mandatory reporting fields required to build a valid
/// `pxs:ReportedDocument` (used by `TDT-006 = "R"` resubmissions so an incomplete or invalid `R` is
/// never transmitted to corner 5).
pub fn validate_reported_document(u: &Ubl, source: &Document) -> Result<(), Vec<&'static str>> {
    let mut missing = Vec::new();
    if u.customization_id.is_empty() {
        missing.push("CustomizationID");
    }
    if u.profile_id.is_empty() {
        missing.push("ProfileID");
    }
    if u.number.is_empty() {
        missing.push("ID");
    }
    if u.uuid.is_empty() {
        missing.push("UUID");
    }
    if u.issue_date.len() != 10 {
        missing.push("IssueDate");
    }
    if u.type_code.is_empty() {
        missing.push("DocumentTypeCode");
    }
    if u.currency.len() != 3 {
        missing.push("DocumentCurrencyCode");
    }
    if u.seller.name.as_deref().is_none_or(str::is_empty) {
        missing.push("AccountingSupplierParty/PartyLegalEntity/RegistrationName");
    }
    let has_seller_tax = u.seller.vat_id.as_deref().is_some_and(|v| !v.is_empty())
        || u.seller.tax_registration_id.as_ref().is_some_and(|(id, s)| !id.is_empty() && !s.is_empty());
    if !has_seller_tax {
        missing.push("AccountingSupplierParty/PartyTaxScheme/CompanyID");
    }
    if u.buyer.name.as_deref().is_some_and(str::is_empty)
        || (u.buyer.name.is_none() && (u.buyer.vat_id.is_some() || u.buyer.identifier.is_some()))
    {
        missing.push("AccountingCustomerParty/PartyLegalEntity/RegistrationName");
    }
    if !u.tax_totals.iter().any(|(c, _)| c == &u.currency) {
        missing.push("TaxTotal/TaxAmount (document currency)");
    }
    if let Some(tc) = u.tax_currency.as_deref().filter(|t| *t != u.currency)
        && !u.tax_totals.iter().any(|(c, _)| c == tc)
    {
        missing.push("TaxTotal/TaxAmount (tax currency)");
    }
    let has_tax_excl = source
        .child(source.root, CAC, "LegalMonetaryTotal")
        .and_then(|m| source.child(m, CBC, "TaxExclusiveAmount"))
        .is_some();
    if !has_tax_excl {
        missing.push("LegalMonetaryTotal/TaxExclusiveAmount");
    }
    if u.currency != "AED" && u.aed_total_incl_vat.is_none() {
        missing.push("BTAE-20 (aedtotal-incl-vat)");
    }
    if missing.is_empty() { Ok(()) } else { Err(missing) }
}

/// Validates that a stored document XML payload can build a complete Resubmit TDD (`TDT-006 = "R"`).
pub(crate) fn validate_resubmit_payload(payload: &str) -> Result<(), String> {
    let source = Document::parse(payload)
        .map_err(|_| "cannot build Resubmit TDD (TDT-006=R): stored document is not valid XML".to_string())?;
    let (u, _) = crate::ubl::parse(payload)
        .map_err(|_| "cannot build Resubmit TDD (TDT-006=R): document is not valid UBL XML".to_string())?;
    if let Err(missing) = validate_reported_document(&u, &source) {
        return Err(format!(
            "cannot build Resubmit TDD (TDT-006=R): source invoice is missing required reporting fields: {}",
            missing.join(", ")
        ));
    }
    Ok(())
}

/// Builds a TDD. A TDS (type F) carries the source document only, whatever `ubl` holds: a document that failed
/// validation cannot fill a valid ReportedDocument (an empty currency, a missing tax total or seller name fail
/// ibr-tdd-24..61), and ibr-tdd-22 lets a TDS leave it out.
pub fn build(r: &Reporting<'_>, ubl: Option<&Ubl>, source: &Document) -> String {
    let ubl = ubl.filter(|_| r.type_code != "F");
    let (rep_scheme, rep_value) = split_participant(r.reporter);
    let role = match r.role {
        Role::Sender => "01",
        Role::Receiver => "02",
    };
    let mut x = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<pxs:TaxData xmlns:pxs=\"{TDD_NS}\" xmlns:cbc=\"{CBC}\" xmlns:cac=\"{CAC}\" xmlns:cec=\"{CEC}\"><cbc:CustomizationID>{CUSTOMIZATION_ID}</cbc:CustomizationID><cbc:ProfileID>{PROFILE_ID}</cbc:ProfileID><cbc:IssueDate>{}</cbc:IssueDate><cbc:IssueTime>{}</cbc:IssueTime><pxs:DocumentTypeCode>{}</pxs:DocumentTypeCode><pxs:DocumentScope>{}</pxs:DocumentScope><pxs:ReporterRole>{role}</pxs:ReporterRole><pxs:ReportingParty><cbc:EndpointID schemeID=\"{}\">{}</cbc:EndpointID></pxs:ReportingParty><pxs:ReceivingParty><cbc:EndpointID schemeID=\"{SPIS}\">{}</cbc:EndpointID></pxs:ReceivingParty><pxs:ReportersRepresentative><cac:PartyIdentification><cbc:ID schemeID=\"{SPIS}\">{}</cbc:ID></cac:PartyIdentification></pxs:ReportersRepresentative><pxs:ReportedTransaction>",
        esc(r.date),
        esc(r.time),
        esc(r.type_code),
        esc(r.scope),
        esc_attr(rep_scheme),
        esc(rep_value),
        esc(r.c5_id),
        esc(r.representative_id),
    );
    if let Some(t) = r.transport_header_id {
        x += &format!("<pxs:TransportHeaderID>{}</pxs:TransportHeaderID>", esc(t));
    }
    if let Some(u) = ubl {
        x += &reported_document(u);
        if u.currency != "AED"
            && let Some(aed) = &u.aed_total_incl_vat
        {
            x += &format!(
                "<pxs:CustomContent><cbc:ID>BTAE-20</cbc:ID><cbc:Value>{}</cbc:Value></pxs:CustomContent>",
                esc(aed)
            );
        }
    }
    x += &format!(
        "<pxs:SourceDocument><cec:ExtensionContent>{}</cec:ExtensionContent></pxs:SourceDocument></pxs:ReportedTransaction></pxs:TaxData>\n",
        source_without_attachments(source)
    );
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_attachment_elements_do_not_panic_the_source_copy() {
        // An attachment element inside another one (any client or peer can send it; nothing checks the schema).
        let x = format!(
            "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\" xmlns:cbc=\"{CBC}\"><cbc:ID>1</cbc:ID><cbc:EmbeddedDocumentBinaryObject>A<cbc:EmbeddedDocumentBinaryObject>B</cbc:EmbeddedDocumentBinaryObject>C</cbc:EmbeddedDocumentBinaryObject><cbc:Note>kept</cbc:Note></Invoice>"
        );
        let out = source_without_attachments(&Document::parse(&x).unwrap());
        assert!(out.contains("<cbc:ID>1</cbc:ID>") && out.contains("<cbc:Note>kept</cbc:Note>"), "{out}");
        assert!(!out.contains("EmbeddedDocumentBinaryObject"), "{out}");
        // A rejected document reported as received may be anything: an attachment element as its root stays.
        let x =
            format!("<cbc:EmbeddedDocumentBinaryObject xmlns:cbc=\"{CBC}\">QQ==</cbc:EmbeddedDocumentBinaryObject>");
        assert_eq!(source_without_attachments(&Document::parse(&x).unwrap()), x);
    }

    fn report(r: Role, type_code: &'static str) -> Reporting<'static> {
        Reporting {
            role: r,
            type_code,
            scope: "D",
            reporter: "0235:1007654321",
            c5_id: "000773",
            representative_id: "000001",
            transport_header_id: Some("tx-1"),
            date: "2026-12-16",
            time: "10:00:00Z",
        }
    }

    #[test]
    fn a_foreign_currency_invoice_reports_both_tax_totals_and_the_aed_total() {
        let x = include_str!("../tests/fixtures/invoice-usd.xml");
        let (u, doc) = crate::ubl::read(x).unwrap();
        let t = build(&report(Role::Sender, "S"), Some(&u), &doc);
        assert!(t.contains("<pxs:ReporterRole>01</pxs:ReporterRole>"));
        assert!(t.contains("<cbc:TaxCurrencyCode>AED</cbc:TaxCurrencyCode>"));
        assert!(t.contains("<cbc:ID>BTAE-20</cbc:ID><cbc:Value>3856.13</cbc:Value>"));
        let reported = &t[..t.find("<pxs:SourceDocument>").unwrap()];
        assert_eq!(reported.matches("<cac:TaxTotal>").count(), 2, "{t}");
        // Repeated tax totals (PINT AE 1.0.4 has no ibr-sr-65/66): still one per currency, the first.
        let mut twice = u.clone();
        twice.tax_totals.extend(u.tax_totals.iter().map(|(c, v)| (c.clone(), v + rust_decimal::Decimal::ONE)));
        let t2 = build(&report(Role::Sender, "S"), Some(&twice), &doc);
        let reported2 = &t2[..t2.find("<pxs:SourceDocument>").unwrap()];
        assert_eq!(reported2, reported, "the same Reported Document");
        assert!(t.contains("<cbc:IssueTime>10:30:00+04:00</cbc:IssueTime>"));
        assert!(Document::parse(&t).is_ok());
    }

    #[test]
    fn buyer_identifiers_with_and_without_a_scheme_and_a_failed_document_without_fields() {
        let x = include_str!("../tests/fixtures/invoice.xml");
        let (mut u, doc) = crate::ubl::read(x).unwrap();
        u.buyer.identifier = Some(("B-1".into(), Some("0088".into())));
        let t = build(&report(Role::Receiver, "S"), Some(&u), &doc);
        assert!(t.contains("<cbc:ID schemeID=\"0088\">B-1</cbc:ID>") && t.contains("<pxs:ReporterRole>02<"), "{t}");
        u.buyer.identifier = Some(("B&2".into(), None));
        assert!(build(&report(Role::Receiver, "S"), Some(&u), &doc).contains("<cbc:ID>B&amp;2</cbc:ID>"));
        u.buyer.name = None;
        let t = build(&report(Role::Receiver, "S"), Some(&u), &doc);
        assert!(!t[..t.find("<pxs:SourceDocument>").unwrap()].contains("AccountingCustomerParty"));
        // A TDS (type F) carries the source only, read or not.
        for ubl in [None, Some(&u)] {
            let t = build(&report(Role::Receiver, "F"), ubl, &doc);
            assert!(t.contains("<pxs:DocumentTypeCode>F<") && !t.contains("ReportedDocument"), "{t}");
            assert!(!t.contains("BTAE-20") && t.contains("<pxs:SourceDocument>"), "{t}");
        }
        assert_eq!(split_participant("1007654321"), ("0235", "1007654321"));
    }

    #[test]
    fn scope_and_resubmit_and_withdraw_type_codes() {
        assert_eq!(scope(true, false, "0235:1007654321"), "D");
        assert_eq!(scope(true, false, "0088:5060012345678"), "IP");
        assert_eq!(scope(true, true, "0235:9900000097"), "INP");
        assert_eq!(scope(true, true, "0235:9900000098"), "INP");
        assert_eq!(scope(true, true, "0235:9900000099"), "INP");
        assert_eq!(scope(false, false, "0235:1007654321"), "D");
        let x = include_str!("../tests/fixtures/invoice.xml");
        let (u, doc) = crate::ubl::read(x).unwrap();
        for code in ["R", "W"] {
            let t = build(&report(Role::Sender, code), Some(&u), &doc);
            assert!(t.contains(&format!("<pxs:DocumentTypeCode>{code}</pxs:DocumentTypeCode>")), "{t}");
            assert!(t.contains("<pxs:ReportedDocument>") && t.contains("<pxs:SourceDocument>"), "{t}");
            assert!(Document::parse(&t).is_ok());
        }
    }

    #[test]
    fn validate_reported_document_rejects_missing_mandatory_fields() {
        let x = include_str!("../tests/fixtures/invoice.xml");
        let (u, doc) = crate::ubl::parse(x).unwrap();
        assert_eq!(validate_reported_document(&u, &doc), Ok(()));
        let mut no_seller = u.clone();
        no_seller.seller.name = Some(String::new());
        let err = validate_reported_document(&no_seller, &doc).unwrap_err();
        assert!(err.contains(&"AccountingSupplierParty/PartyLegalEntity/RegistrationName"), "{err:?}");
        let mut no_tax = u.clone();
        no_tax.seller.vat_id = None;
        no_tax.seller.tax_registration_id = None;
        let err = validate_reported_document(&no_tax, &doc).unwrap_err();
        assert!(err.contains(&"AccountingSupplierParty/PartyTaxScheme/CompanyID"), "{err:?}");
        let empty = Document::parse("<Invoice/>").unwrap();
        type Change = fn(&mut Ubl);
        let changes: [(Change, &str); 10] = [
            (|u| u.customization_id.clear(), "CustomizationID"),
            (|u| u.profile_id.clear(), "ProfileID"),
            (|u| u.number.clear(), "ID"),
            (|u| u.uuid.clear(), "UUID"),
            (|u| u.issue_date.clear(), "IssueDate"),
            (|u| u.type_code.clear(), "DocumentTypeCode"),
            (|u| u.buyer.name = None, "AccountingCustomerParty/PartyLegalEntity/RegistrationName"),
            (|u| u.tax_totals.clear(), "TaxTotal/TaxAmount (document currency)"),
            (|u| u.tax_currency = Some("USD".into()), "TaxTotal/TaxAmount (tax currency)"),
            (|_| (), "LegalMonetaryTotal/TaxExclusiveAmount"),
        ];
        for (change, field) in changes {
            let mut u = u.clone();
            change(&mut u);
            let source = if field.starts_with("LegalMonetaryTotal") { &empty } else { &doc };
            assert_eq!(validate_reported_document(&u, source), Err(vec![field]));
        }
        let (mut usd, doc) = crate::ubl::parse(include_str!("../tests/fixtures/invoice-usd.xml")).unwrap();
        usd.aed_total_incl_vat = None;
        assert_eq!(validate_reported_document(&usd, &doc), Err(vec!["BTAE-20 (aedtotal-incl-vat)"]));
        usd.currency.clear();
        assert!(validate_reported_document(&usd, &doc).unwrap_err().contains(&"DocumentCurrencyCode"));
        for payload in ["", "<Invoice/>"] {
            assert!(validate_resubmit_payload(payload).unwrap_err().contains("is not valid"), "{payload}");
        }
        let (from, to) = ("<cbc:TaxExclusiveAmount", "</cbc:TaxExclusiveAmount>");
        let left_out = format!("{}{}", &x[..x.find(from).unwrap()], &x[x.find(to).unwrap() + to.len()..]);
        let e = validate_resubmit_payload(&left_out).unwrap_err();
        assert!(e.ends_with("LegalMonetaryTotal/TaxExclusiveAmount"), "{e}");
    }
}
