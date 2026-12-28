//! Read UBL fields for transport and reporting. The PINT assertions run in `pint::check`.
mod shape;

use peppol::sbdh::Id;
use peppol::xml::{Document, NodeId};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::spec::Spec;
pub(crate) use shape::decimal;

pub const INVOICE_NS: &str = "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2";
pub const CREDIT_NOTE_NS: &str = "urn:oasis:names:specification:ubl:schema:xsd:CreditNote-2";
pub const CBC: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2";
pub const CAC: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonAggregateComponents-2";
pub const BILLING: &str = "urn:peppol:pint:billing-1@ae-1";
pub const SELF_BILLING: &str = "urn:peppol:pint:selfbilling-1@ae-1";
pub const UAE_TIN_SCHEME: &str = "0235";
/// Maximum byte length of header identifiers reflected in document views and Peppol envelopes
/// (`CustomizationID`, `ProfileID`, `ID`, `UUID`). PINT AE values are well under 128 bytes.
pub const MAX_HEADER_ID_BYTES: usize = 512;

/// XML white space: the only characters the schema's whiteSpace facets and XPath normalize-space() remove
/// (`str::trim` also removes U+00A0 and the like).
pub const WS: [char; 4] = [' ', '\t', '\n', '\r'];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Violation {
    pub rule: String,
    pub severity: &'static str,
    pub message: String,
}

pub(crate) fn fatal(rule: &str, message: impl Into<String>) -> Violation {
    const MAX: usize = 512;
    let s = message.into();
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(MAX).collect();
    let message = if chars.next().is_some() { format!("{taken}…") } else { s };
    Violation { rule: rule.into(), severity: "fatal", message }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Invoice,
    CreditNote,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Party {
    /// `scheme:value` participant value, e.g. `0235:1000000001` (IBT-034 / IBT-049).
    pub endpoint: Option<String>,
    pub vat_id: Option<String>,
    /// IBT-032 with its tax scheme (not VAT).
    pub tax_registration_id: Option<(String, String)>,
    pub name: Option<String>,
    /// IBT-046 with its scheme.
    pub identifier: Option<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ubl {
    pub kind: Kind,
    pub customization_id: String,
    pub profile_id: String,
    pub transaction_flags: Option<String>,
    pub number: String,
    pub uuid: String,
    pub issue_date: String,
    pub issue_time: Option<String>,
    /// IBT-009: an invoice has it itself, a credit note with its payment.
    pub due_date: Option<String>,
    pub type_code: String,
    pub currency: String,
    pub tax_currency: Option<String>,
    pub seller: Party,
    pub buyer: Party,
    /// Invoice total tax per currency (IBT-110, IBT-111).
    pub tax_totals: Vec<(String, Decimal)>,
    pub tax_exclusive: Decimal,
    pub tax_inclusive: Option<Decimal>,
    pub payable: Option<Decimal>,
    /// BTAE-20: total with VAT in AED, for documents in another currency.
    pub aed_total_incl_vat: Option<String>,
    pub self_billed: bool,
    /// The PINT AE version the document satisfied (`pint::VERSIONS`), set by validation; empty before.
    pub pint_version: &'static str,
}

impl Ubl {
    pub fn root_ns(&self) -> &'static str {
        match self.kind {
            Kind::Invoice => INVOICE_NS,
            Kind::CreditNote => CREDIT_NOTE_NS,
        }
    }

    pub fn root_name(&self) -> &'static str {
        match self.kind {
            Kind::Invoice => "Invoice",
            Kind::CreditNote => "CreditNote",
        }
    }

    /// The specification its CustomizationID names, when we know it.
    pub fn spec(&self) -> Option<&'static Spec> {
        crate::spec::of_customization(&self.customization_id).map(|(s, _)| s)
    }

    /// Peppol document type identifier (PINT: the wildcard scheme, Policy for use of Identifiers 4.x).
    pub fn document_type(&self) -> Id {
        Id::new(
            self.spec().map_or(peppol::smp::WILDCARD, |s| s.scheme),
            &format!("{}::{}##{}::2.1", self.root_ns(), self.root_name(), self.customization_id),
        )
    }

    pub fn process(&self) -> Id {
        Id::new("cenbii-procid-ubl", &self.profile_id)
    }

    /// The issuer (C1) and the receiver (C4): the seller and the buyer, swapped for self-billing.
    pub fn sender_receiver(&self) -> (&Party, &Party) {
        if self.self_billed { (&self.buyer, &self.seller) } else { (&self.seller, &self.buyer) }
    }
}

fn text(doc: &Document, parent: NodeId, ns: &str, local: &str) -> Option<String> {
    doc.child(parent, ns, local).map(|n| doc.text(n).trim_matches(WS).to_string()).filter(|s| !s.is_empty())
}

fn path(doc: &Document, from: NodeId, steps: &[(&str, &str)]) -> Option<NodeId> {
    steps.iter().try_fold(from, |n, (ns, l)| doc.child(n, ns, l))
}

fn party(doc: &Document, root: NodeId, role: &str) -> Party {
    let Some(p) = path(doc, root, &[(CAC, role), (CAC, "Party")]) else {
        return Party::default();
    };
    let endpoint = doc.child(p, CBC, "EndpointID").map(|e| {
        let v = doc.text(e).trim_matches(WS).to_string();
        match doc.attr(e, None, "schemeID") {
            Some(s) => format!("{}:{v}", s.trim_matches(WS)),
            None => v,
        }
    });
    let mut vat_id = None;
    let mut tax_registration_id = None;
    for pts in doc.children_named(p, CAC, "PartyTaxScheme") {
        let id = text(doc, pts, CBC, "CompanyID");
        let scheme =
            path(doc, pts, &[(CAC, "TaxScheme"), (CBC, "ID")]).map(|n| doc.text(n).trim_matches(WS).to_string());
        // As the official rules compare it: upper-case(cbc:ID) = 'VAT'.
        match (scheme.as_deref(), id) {
            (Some(s), id) if s.eq_ignore_ascii_case("VAT") => vat_id = id,
            (Some(s), Some(id)) => tax_registration_id = Some((id, s.to_string())),
            _ => {}
        }
    }
    // The registration name may sit in a second legal entity group (the first holding only the company id).
    let name = doc
        .children_named(p, CAC, "PartyLegalEntity")
        .find_map(|l| doc.child(l, CBC, "RegistrationName"))
        .map(|n| doc.text(n).trim_matches(WS).to_string());
    let identifier = path(doc, p, &[(CAC, "PartyIdentification"), (CBC, "ID")])
        .map(|n| (doc.text(n).trim_matches(WS).to_string(), doc.attr(n, None, "schemeID").map(str::to_string)));
    Party { endpoint, vat_id, tax_registration_id, name, identifier }
}

/// The amounts (elements with a currencyID) that are not an xs:decimal, by element name (the UBL schema's
/// cvc-datatype-valid; extension content is not schema-checked, so only cbc amounts): spreadsheet exports write "1,050.00" or "1050,00".
fn not_decimal(doc: &Document) -> Vec<String> {
    let decimal = |s: &str| {
        let s = s.trim();
        let s = s.strip_prefix(['+', '-']).unwrap_or(s);
        let (int, frac) = s.split_once('.').unwrap_or((s, ""));
        !(int.is_empty() && frac.is_empty()) && int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    };
    // Leaves only: an amount holding elements is the structure check's (and reading the text of nested ones
    // would copy the same text once per level).
    let mut bad: Vec<String> = (0..doc.nodes.len())
        .filter(|&n| {
            doc.element(n).is_some_and(|e| e.ns.as_deref() == Some(CBC))
                && doc.attr(n, None, "currencyID").is_some()
                && doc.children(n).next().is_none()
        })
        .filter(|&n| !decimal(&doc.text(n)))
        .map(|n| doc.el(n).local.clone())
        .collect();
    bad.dedup();
    bad.truncate(16);
    bad
}

fn amount(doc: &Document, n: NodeId) -> Option<(String, Decimal)> {
    let v = shape::decimal(&doc.text(n))?;
    Some((doc.attr(n, None, "currencyID").unwrap_or("").to_string(), v))
}

/// A participant value per the UAE scheme: `0235:` and ten digits starting with 1 (Peppol code list 9.8).
pub fn valid_uae_participant(v: &str) -> bool {
    v.strip_prefix("0235:")
        .is_some_and(|tin| tin.len() == 10 && tin.starts_with('1') && tin.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a participant value is under the UAE scheme (well formed or not).
pub fn is_uae(v: &str) -> bool {
    v.to_ascii_lowercase().starts_with("0235:")
}

/// The MoF's published predefined buyer endpoints (`0235:9900000097` deemed supply, `0235:9900000098` buyer
/// outside the system, `0235:9900000099` export), allowed as receivers but never as registered participants.
pub fn predefined_endpoint(v: &str) -> bool {
    matches!(v, "0235:9900000097" | "0235:9900000098" | "0235:9900000099")
}

/// A participant of another scheme than the UAE's, for the other specifications: an active scheme of the OpenPeppol
/// list 9.8 that participants register under (not `0242`, the service providers'), and a value of POLICY 1 of the
/// Policy for use of Identifiers 4.4. Whether the identifier exists is for the operator, or the SML, to say.
pub fn valid_foreign_participant(v: &str) -> bool {
    #[rustfmt::skip]
    let active = |scheme: &str| {
        scheme.len() == 4 && scheme.bytes().all(|b| b.is_ascii_digit()) && matches!(
            scheme.parse::<u16>(),
            Ok(2 | 7 | 9 | 60 | 88 | 96 | 97 | 106 | 130 | 135 | 142 | 151 | 158 | 183 | 184 | 188 | 190..=192
                | 195 | 196 | 198..=201 | 204 | 208..=211 | 216 | 218 | 221 | 225 | 230 | 240 | 244..=246 | 248
                | 9910 | 9913..=9915 | 9918..=9920 | 9922..=9953 | 9957 | 9959 | 9960)
        )
    };
    v.split_once(':').is_some_and(|(scheme, value)| {
        active(scheme)
            && (1..=130).contains(&value.len())
            && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    })
}

/// The submission policy on endpoints: we send as a registered UAE participant (scheme 0235, 10-digit TIN) to
/// another UAE participant, a MoF predefined buyer endpoint (`0235:9900000097`/`98`/`99`), or a cross-border
/// Peppol receiver on another ISO 6523 scheme (UAE DCTCE SA 1.0.5 Chapter 4, `TDT-011=IP`). A malformed 0235
/// value (15-digit TRN, spaces, dashes) is refused here rather than after a failed SML lookup.
/// Another specification than PINT AE goes from a participant of another scheme to any Peppol receiver (that no
/// UAE participant issues it: `spec::check`).
pub fn submission_endpoints(u: &Ubl) -> Result<(), Violation> {
    let (s, r) = u.sender_receiver();
    let (sender_term, receiver_term) = if u.self_billed { ("ibt-049", "ibt-034") } else { ("ibt-034", "ibt-049") };
    if let Some(spec) = u.spec().filter(|spec| !spec.is_uae()) {
        let (s, r) = (s.endpoint.as_deref().unwrap_or_default(), r.endpoint.as_deref().unwrap_or_default());
        // Slovak Solution Architecture 1.2.2 §9.2.1: a report on any other specification breaks its own rules.
        if s.starts_with("0245:") && r.starts_with("0245:") && spec.name != "bis-billing-3" {
            return Err(fatal(
                "asp-sk-specification",
                "Slovak sellers and buyers exchange Peppol BIS Billing 3.0 with each other",
            ));
        }
        let (term, e) = if !valid_foreign_participant(s) {
            (sender_term, s)
        } else if !valid_foreign_participant(r) && !valid_uae_participant(r) {
            (receiver_term, r)
        } else {
            return Ok(());
        };
        return Err(fatal(&format!("asp-{term}"), format!("{e:?} is not a valid Peppol participant")));
    }
    if !s.endpoint.as_deref().is_some_and(valid_uae_participant) {
        return Err(fatal(
            &format!("asp-{sender_term}"),
            "Submission requires a registered UAE sender under scheme 0235",
        ));
    }
    let r = r.endpoint.as_deref().unwrap_or_default();
    let receiver_ok = if is_uae(r) {
        valid_uae_participant(r) || (!u.self_billed && predefined_endpoint(r))
    } else if !u.self_billed {
        // Cross-border Peppol participant: valid EAS scheme (never 0242 SPIS), 1..=50 graphic ASCII characters,
        // and scheme-specific format/length/checksum checks (e.g. 0088 GLN = 13 digits + GS1 Mod-10).
        r.split_once(':').is_some_and(|(scheme, val)| crate::pint::codes::valid_foreign_endpoint(scheme, val))
    } else {
        false
    };
    if !receiver_ok {
        return Err(fatal(
            &format!("asp-{receiver_term}"),
            format!(
                "Submission requires a valid UAE receiver (0235:<10-digit TIN> or MoF predefined endpoint) or cross-border Peppol receiver, not {r:?}"
            ),
        ));
    }
    if u.currency != "AED" && u.aed_total_incl_vat.is_none() {
        return Err(fatal(
            "asp-btae-20",
            "Foreign-currency submissions require BTAE-20 (DocumentTypeCode \"aedtotal-incl-vat\") with a decimal DocumentDescription",
        ));
    }
    Ok(())
}

/// Read documents with an exact tax balance (the reader's original accounting invariant).
/// For PINT acceptance use [`parse`] and [`crate::pint::check`], which apply release-specific rounding.
pub fn read(xml: &str) -> Result<(Ubl, Document), Vec<Violation>> {
    let (u, d) = parse(xml)?;
    let tax = u.tax_totals.iter().find(|(currency, _)| currency == &u.currency);
    if !tax.is_some_and(|(_, tax)| u.tax_inclusive.is_some() && u.tax_exclusive.checked_add(*tax) == u.tax_inclusive) {
        return Err(vec![fatal("asp-balance", "Missing or inconsistent exact tax balance")]);
    }
    Ok((u, d))
}

/// A document for its report: what [`parse`] makes of it (None: it is no valid one), and the document itself. One tree
/// of it, not two: that of a large one takes hundreds of megabytes.
pub fn for_report(xml: &str) -> Result<(Option<Ubl>, Document), peppol::xml::XmlError> {
    match parse(xml) {
        Ok((ubl, doc)) => Ok((Some(ubl), doc)),
        Err(_) => Ok((None, Document::parse(xml)?)),
    }
}

/// Parse safely and check UBL structure before collecting all business rule violations.
pub fn parse(xml: &str) -> Result<(Ubl, Document), Vec<Violation>> {
    let doc = Document::parse(xml).map_err(|e| vec![fatal("asp-xml", e.0)])?;
    let root = doc.root;
    let kind = if doc.is(root, INVOICE_NS, "Invoice") {
        Kind::Invoice
    } else if doc.is(root, CREDIT_NOTE_NS, "CreditNote") {
        Kind::CreditNote
    } else {
        return Err(vec![fatal("asp-root", "the document must be a UBL 2.1 Invoice or CreditNote")]);
    };
    // Before the structure check, so a spreadsheet-formatted amount gets a readable rule (the XSD refuses it too).
    let bad = not_decimal(&doc);
    if !bad.is_empty() {
        return Err(vec![fatal(
            "asp-amount",
            format!(
                "Amounts must be decimal numbers like 1050.00 (no thousands separators, decimal commas or currency signs): {}",
                bad.join(", ")
            ),
        )]);
    }
    shape::validate(&doc).map_err(|e| vec![e])?;
    let t = |l: &str| text(&doc, root, CBC, l);
    let customization_id = t("CustomizationID").unwrap_or_default();
    let self_billed = crate::spec::of_customization(&customization_id).is_some_and(|(_, self_billed)| self_billed);
    let profile_id = t("ProfileID").unwrap_or_default();
    let transaction_flags = t("ProfileExecutionID");
    let number = t("ID").unwrap_or_default();
    let uuid = t("UUID").unwrap_or_default();
    for (field, value) in
        [("CustomizationID", &customization_id), ("ProfileID", &profile_id), ("ID", &number), ("UUID", &uuid)]
    {
        if value.len() > MAX_HEADER_ID_BYTES {
            return Err(vec![fatal("asp-id-length", format!("{field} exceeds the {MAX_HEADER_ID_BYTES}-byte limit"))]);
        }
    }
    let issue_date = t("IssueDate").unwrap_or_default();
    let of_payment = |p| text(&doc, p, CBC, "PaymentDueDate");
    let due_date = t("DueDate").or_else(|| doc.children_named(root, CAC, "PaymentMeans").find_map(of_payment));
    let type_code = match kind {
        Kind::Invoice => t("InvoiceTypeCode"),
        Kind::CreditNote => t("CreditNoteTypeCode"),
    }
    .unwrap_or_default();
    let currency = t("DocumentCurrencyCode").unwrap_or_default();
    let tax_currency = t("TaxCurrencyCode");
    let seller = party(&doc, root, "AccountingSupplierParty");
    let buyer = party(&doc, root, "AccountingCustomerParty");
    let mut tax_totals = Vec::new();
    for tt in doc.children_named(root, CAC, "TaxTotal") {
        if let Some(a) = doc.child(tt, CBC, "TaxAmount").and_then(|n| amount(&doc, n)) {
            tax_totals.push(a);
        }
    }
    let lmt = doc.child(root, CAC, "LegalMonetaryTotal");
    let lm = |l: &str| lmt.and_then(|m| doc.child(m, CBC, l)).and_then(|n| amount(&doc, n)).map(|(_, a)| a);
    let tax_exclusive = lm("TaxExclusiveAmount");
    let tax_inclusive = lm("TaxInclusiveAmount");
    let payable = lm("PayableAmount");
    let mut aed_total_incl_vat = None;
    for adr in doc.children_named(root, CAC, "AdditionalDocumentReference") {
        // Match the exact PINT rule (ibr-175-ae): exact untrimmed DocumentTypeCode and a valid decimal amount.
        if doc.child(adr, CBC, "DocumentTypeCode").is_some_and(|c| doc.text(c) == "aedtotal-incl-vat")
            && let Some(desc) = text(&doc, adr, CBC, "DocumentDescription")
            && shape::decimal(&desc).is_some()
        {
            aed_total_incl_vat = aed_total_incl_vat.or(Some(desc));
        }
    }
    let ubl = Ubl {
        kind,
        customization_id,
        profile_id,
        transaction_flags,
        number,
        uuid,
        issue_date,
        issue_time: t("IssueTime"),
        due_date,
        type_code,
        currency,
        tax_currency,
        seller,
        buyer,
        tax_totals,
        tax_exclusive: tax_exclusive.unwrap_or_default(),
        tax_inclusive,
        payable,
        aed_total_incl_vat,
        self_billed,
        pint_version: "",
    };
    Ok((ubl, doc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVOICE: &str = include_str!("../tests/fixtures/invoice.xml");
    const USD: &str = include_str!("../tests/fixtures/invoice-usd.xml");

    fn rules(xml: &str) -> Vec<String> {
        match parse(xml) {
            Ok((u, d)) => crate::pint::check(crate::pint::CURRENT, &u, &d),
            Err(v) => v,
        }
        .into_iter()
        .map(|v| v.rule)
        .collect()
    }

    #[test]
    fn reads_the_fields_routing_and_reporting_need() {
        let (u, _) = read(INVOICE).unwrap();
        assert_eq!(
            (u.kind, u.number.as_str(), u.type_code.as_str(), u.currency.as_str()),
            (Kind::Invoice, "INV-2026-0001", "380", "AED")
        );
        assert_eq!(u.seller.endpoint.as_deref(), Some("0235:1001234567"));
        assert_eq!(u.buyer.endpoint.as_deref(), Some("0235:1007654321"));
        assert_eq!(u.seller.vat_id.as_deref(), Some("100123456700003"));
        // The scheme compares case-insensitively, as in the official rules (upper-case(cbc:ID) = 'VAT').
        let lower = INVOICE.replacen("<cbc:ID>VAT</cbc:ID>", "<cbc:ID>vat</cbc:ID>", 1);
        let (l, _) = read(&lower).unwrap();
        assert_eq!(
            (l.seller.vat_id.as_deref(), l.seller.tax_registration_id.as_ref()),
            (Some("100123456700003"), None)
        );
        assert_eq!(u.tax_exclusive.to_string(), "1000.00");
        assert_eq!(u.tax_totals, vec![("AED".to_string(), "50.00".parse().unwrap())]);
        assert_eq!(
            u.document_type().uri(),
            "peppol-doctype-wildcard::urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1"
        );
        let (s, r) = u.sender_receiver();
        assert_eq!((s.endpoint.as_deref(), r.endpoint.as_deref()), (Some("0235:1001234567"), Some("0235:1007654321")));
        let (usd, _) = read(USD).unwrap();
        assert_eq!(usd.aed_total_incl_vat.as_deref(), Some("3856.13"));
        assert_eq!(usd.tax_totals.len(), 2);
    }

    #[test]
    fn a_credit_note_has_its_due_date_with_its_payment() {
        let due = |xml: &str| parse(xml).unwrap().0.due_date;
        assert_eq!(due(INVOICE).as_deref(), Some("2027-01-14"));
        let credit = include_str!("../tests/json/bis-credit-note.xml");
        assert_eq!(due(credit).as_deref(), Some("2027-01-14"));
        let start = credit.find("<cbc:PaymentDueDate>").unwrap();
        let end = start + credit[start..].find("</cbc:PaymentDueDate>").unwrap() + "</cbc:PaymentDueDate>".len();
        assert_eq!(due(&format!("{}{}", &credit[..start], &credit[end..])), None);
    }

    #[test]
    fn self_billing_swaps_issuer_and_receiver() {
        let sb = INVOICE
            .replace("urn:peppol:pint:billing-1@ae-1", "urn:peppol:pint:selfbilling-1@ae-1")
            .replace("urn:peppol:bis:billing", "urn:peppol:bis:selfbilling")
            .replace("<cbc:InvoiceTypeCode>380", "<cbc:InvoiceTypeCode>389");
        let (u, _) = read(&sb).unwrap();
        assert!(u.self_billed);
        assert_eq!(u.sender_receiver().0.endpoint.as_deref(), Some("0235:1007654321"));
        assert_eq!(u.process().value, "urn:peppol:bis:selfbilling");
        assert_eq!(rules(&sb.replace("<cbc:InvoiceTypeCode>389", "<cbc:InvoiceTypeCode>380")), ["ibr-cl-01"]);
    }

    #[test]
    fn refuses_with_rule_ids() {
        assert_eq!(rules(&INVOICE.replace("billing-1@ae-1", "billing-1@jp-1")), ["aligned-ibrp-001-ae"]);
        assert_eq!(rules(&INVOICE.replace("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", "not-a-uuid")), Vec::<String>::new());
        assert_eq!(rules(&INVOICE.replace("2026-12-15", "15/12/2026")), ["asp-ibt-002"]);
        assert_eq!(
            rules(&INVOICE.replace(
                "<cbc:EndpointID schemeID=\"0235\">1001234567",
                "<cbc:EndpointID schemeID=\"0088\">1001234567"
            )),
            ["ibr-068"]
        );
        assert_eq!(
            rules(&INVOICE.replace(">1050.00</cbc:TaxInclusiveAmount>", ">1050.01</cbc:TaxInclusiveAmount>")),
            ["ibr-co-15", "ibr-co-16"]
        );
        assert_eq!(
            rules(&INVOICE.replace("00000000</cbc:ProfileExecutionID>", "0000000</cbc:ProfileExecutionID>")),
            ["ibr-154-ae"]
        );
        assert_eq!(rules(&USD.replace("aedtotal-incl-vat", "other")), ["ibr-175-ae"]);
        let second = "<cac:AdditionalDocumentReference><cbc:ID>AED2</cbc:ID><cbc:DocumentTypeCode>aedtotal-incl-vat</cbc:DocumentTypeCode></cac:AdditionalDocumentReference><cac:AccountingSupplierParty>";
        let (u, _) = read(&USD.replacen("<cac:AccountingSupplierParty>", second, 1)).unwrap();
        assert_eq!(u.aed_total_incl_vat.as_deref(), Some("3856.13"), "a second reference without an amount");
        assert_eq!(rules(&USD.replace("<cbc:TaxCurrencyCode>AED</cbc:TaxCurrencyCode>", "")), ["ibr-175-ae"]);
        assert_eq!(rules("<Order xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Order-2\"/>"), ["asp-root"]);
        assert_eq!(rules("<Invoice"), ["asp-xml"]);
        // The profile does not restrict 0235 values to registered participants. Submission does.
        assert!(rules(&INVOICE.replace("1007654321</cbc:EndpointID>", "9900000097</cbc:EndpointID>")).is_empty());
        assert!(rules(&INVOICE.replace("1001234567</cbc:EndpointID>", "9900000097</cbc:EndpointID>")).is_empty());
    }

    #[test]
    fn submission_sends_only_between_uae_participants_or_to_a_predefined_buyer_endpoint() {
        let policy = |xml: &str| submission_endpoints(&parse(xml).unwrap().0).map_err(|v| v.rule);
        assert_eq!(policy(INVOICE), Ok(()));
        let buyer = |to: &str| INVOICE.replace(">1007654321</cbc:EndpointID>", &format!(">{to}</cbc:EndpointID>"));
        assert_eq!(policy(&buyer("9900000097")), Ok(()));
        for bad in ["100765432100003", "1007 654321", "100-765-4321"] {
            assert_eq!(policy(&buyer(bad)), Err("asp-ibt-049".into()), "{bad}");
        }
        let seller = INVOICE.replace(">1001234567</cbc:EndpointID>", ">9900000097</cbc:EndpointID>");
        assert_eq!(policy(&seller), Err("asp-ibt-034".into()));
        // Cross-border Peppol receiver (non-0235 ISO 6523 scheme) is allowed for outbound billing,
        // subject to scheme-specific length and checksum rules.
        let intl = |scheme: &str, val: &str| {
            INVOICE.replace(
                "<cbc:EndpointID schemeID=\"0235\">1007654321</cbc:EndpointID>",
                &format!("<cbc:EndpointID schemeID=\"{scheme}\">{val}</cbc:EndpointID>"),
            )
        };
        assert_eq!(policy(&intl("0088", "7300010000001")), Ok(()));
        assert_eq!(policy(&intl("0088", "0")), Err("asp-ibt-049".into()));
        assert_eq!(policy(&intl("0088", "7300010000000")), Err("asp-ibt-049".into()));
        assert_eq!(policy(&intl("0192", "991825827")), Ok(()));
        assert_eq!(policy(&intl("0192", "123")), Err("asp-ibt-049".into()));
        assert_eq!(policy(&intl("0007", "5560360793")), Ok(()));
        assert_eq!(policy(&intl("0007", "12345")), Err("asp-ibt-049".into()));
        assert_eq!(policy(&intl("0242", "000001")), Err("asp-ibt-049".into()));
    }

    #[test]
    fn amounts_in_spreadsheet_formats_are_refused() {
        for bad in ["1,050.00", "1050,00", "AED 1050.00", "1 050.00", "", ".", "+-5", "1e3"] {
            let x = INVOICE.replace(
                "<cbc:PayableAmount currencyID=\"AED\">1050.00</cbc:PayableAmount>",
                &format!("<cbc:PayableAmount currencyID=\"AED\">{bad}</cbc:PayableAmount>"),
            );
            assert!(rules(&x).contains(&"asp-amount".to_string()), "{bad:?}: {:?}", rules(&x));
        }
        for good in ["1050.00", "1050", "+1050.0", "1050.", " 1050.00 "] {
            let x = INVOICE.replace(
                "<cbc:PayableAmount currencyID=\"AED\">1050.00</cbc:PayableAmount>",
                &format!("<cbc:PayableAmount currencyID=\"AED\">{good}</cbc:PayableAmount>"),
            );
            assert!(!rules(&x).contains(&"asp-amount".to_string()), "{good:?}");
        }
    }

    #[test]
    fn amounts_at_the_decimal_limit_are_a_violation_not_a_panic() {
        let max = "79228162514264337593543950335";
        let x = INVOICE
            .replace(">1000.00</cbc:TaxExclusiveAmount>", &format!(">{max}</cbc:TaxExclusiveAmount>"))
            .replace(">1050.00</cbc:TaxInclusiveAmount>", &format!(">{max}</cbc:TaxInclusiveAmount>"));
        assert!(rules(&x).contains(&"ibr-co-15".to_string()));
    }

    #[test]
    fn nested_fields_and_lexical_types_follow_ubl() {
        for xml in [
            INVOICE.replace(">250</cbc:PriceAmount>", ">25e1</cbc:PriceAmount>"),
            INVOICE.replace("2026-12-15", "2026-02-29"),
            INVOICE.replace("<cbc:Name>Falcon", "<cbc:Name>X</cbc:Name><cbc:Name>Falcon"),
            INVOICE.replace("currencyID=\"AED\"", ""),
        ] {
            assert!(parse(&xml).is_err());
        }
    }

    #[test]
    fn codes_and_identifiers_are_short_and_free_text_is_not() {
        let max = shape::MAX_CODE_BYTES;
        let name = |n| INVOICE.replace("<cbc:Name>Falcon", &format!("<cbc:Name>{}", "F".repeat(n)));
        assert!(parse(&name(100 * max)).is_ok());
        let id = |n| INVOICE.replace("<cbc:CompanyID>100123456700003", &format!("<cbc:CompanyID>{}", "1".repeat(n)));
        assert!(parse(&id(max)).is_ok());
        assert!(parse(&id(max + 1)).unwrap_err()[0].message.contains("CompanyID is longer"));
    }

    #[test]
    fn totals_are_complete_in_the_document_currency_and_given_once() {
        // ibt-112 is mandatory; without it the sum check never ran.
        let no_inc = INVOICE.replace("<cbc:TaxInclusiveAmount currencyID=\"AED\">1050.00</cbc:TaxInclusiveAmount>", "");
        assert_eq!(rules(&no_inc), ["ibr-014", "ibr-co-15", "ibr-co-16"]);
        // A total in another currency than the document's.
        let usd_total = INVOICE
            .replace("<cbc:TaxExclusiveAmount currencyID=\"AED\">", "<cbc:TaxExclusiveAmount currencyID=\"USD\">");
        assert_eq!(rules(&usd_total), ["ibr-126"]);
        // A second invoice number or UUID: only the first would have been read.
        let twice =
            INVOICE.replace("<cbc:ID>INV-2026-0001</cbc:ID>", "<cbc:ID>INV-2026-0001</cbc:ID><cbc:ID>INV-X</cbc:ID>");
        assert_eq!(rules(&twice), ["asp-singleton"]);
    }

    #[test]
    fn aed_total_matches_exact_code_and_requires_decimal() {
        // A whitespace-padded DocumentTypeCode does not satisfy ibr-175-ae; extraction must skip it and take the
        // exact validated reference instead.
        let padded = "<cac:AdditionalDocumentReference><cbc:ID>PAD</cbc:ID><cbc:DocumentTypeCode> aedtotal-incl-vat </cbc:DocumentTypeCode><cbc:DocumentDescription>999.00</cbc:DocumentDescription></cac:AdditionalDocumentReference>";
        let with_padded_first =
            USD.replacen("<cac:AdditionalDocumentReference>", &format!("{padded}<cac:AdditionalDocumentReference>"), 1);
        let (u, _) = parse(&with_padded_first).unwrap();
        assert_eq!(u.aed_total_incl_vat.as_deref(), Some("3856.13"));

        // Non-decimal free text must not be extracted for FTA BTAE-20 reporting and is refused at submission.
        for bad in ["not-a-number", "3,856.13", "AED 3856.13"] {
            let xml = USD.replace(
                "<cbc:DocumentDescription>3856.13</cbc:DocumentDescription>",
                &format!("<cbc:DocumentDescription>{bad}</cbc:DocumentDescription>"),
            );
            let (u, _) = parse(&xml).unwrap();
            assert_eq!(u.aed_total_incl_vat, None, "{bad} must not be extracted as AED total");
            assert_eq!(
                submission_endpoints(&u).map_err(|v| v.rule),
                Err("asp-btae-20".into()),
                "{bad} must be refused at submission"
            );
        }
    }
}
