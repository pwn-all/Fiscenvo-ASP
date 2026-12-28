//! The tax administrations that take reports over Peppol (corner 5): which documents they get, and the report itself.
//!
//! The UAE's report is `tdd`. Oman's (OM Tax Data Document 1.0.1 and 1.0.2, Solution Architecture 1.0.5) and Slovakia's
//! (SK Tax Data Document 1.1.0, Solution Architecture 1.2.2) take fields over from the invoice as they are written
//! there: Oman's rules compare each with the invoice, Slovakia's allow no other field.

use peppol::xml::{Document, esc, esc_attr};
use uuid::Uuid;

use crate::tdd::{self, CEC, PROFILE_ID, Reporting, Role, SPIS};
use crate::ubl::{CAC, CBC, Ubl, Violation, fatal};

/// One administration.
#[derive(Debug, PartialEq, Eq)]
pub struct Authority {
    /// ISO 3166-1 alpha-2.
    pub country: &'static str,
    /// As the events of a document name it.
    pub name: &'static str,
    /// The scheme of its taxable persons' participant identifiers.
    pub scheme: &'static str,
    /// The only specification its taxable persons exchange, where it is the country's own.
    pub specification: Option<&'static str>,
    /// The setting that says which participant its corner 5 is.
    pub setting: &'static str,
    pub namespace: &'static str,
    pub document_type: &'static str,
    /// The type code of a report that takes back an earlier one.
    pub withdraw: &'static str,
    /// The receiver's access point refused a document, or it could not be delivered: its report is taken back at once, or
    /// stands until the document is sent again corrected (a report `R`) or cancelled.
    pub withdraws_refused: bool,
    /// The issuer may give up a document that was delivered and whose status message never came (UAE SA 1.0.5 §3.1.3);
    /// elsewhere the two access points have to settle that.
    pub cancels_unanswered: bool,
    /// Receivers that stand for somebody outside Peppol: reported, never sent.
    pub report_only: &'static [&'static str],
    /// What to do with a sale to a buyer who is not on Peppol, as the client reads it; and with a self-billed one whose
    /// seller is not.
    pub instead: &'static str,
    pub instead_self_billed: &'static str,
}

pub static AUTHORITIES: [Authority; 3] = [
    Authority {
        country: "AE",
        name: "FTA",
        scheme: "0235",
        specification: Some("pint-ae"),
        setting: "FTA_C5_PARTICIPANT",
        namespace: tdd::TDD_NS,
        document_type: tdd::DOCUMENT_TYPE,
        withdraw: "W",
        withdraws_refused: true,
        cancels_unanswered: true,
        report_only: &["0235:9900000097", "0235:9900000098", "0235:9900000099"],
        instead: "A sale to a buyer outside Peppol is only reported: name the endpoint that the FTA has for such a buyer (0235:9900000098 for one that e-invoicing in the UAE does not cover, 0235:9900000099 for one abroad), and give the buyer the document yourself",
        instead_self_billed: "A self-billed document needs a seller who is on Peppol: the FTA has no endpoint for others",
    },
    Authority {
        country: "OM",
        name: "OTA",
        scheme: "0248",
        specification: Some("pint-om"),
        setting: "OM_C5_PARTICIPANT",
        namespace: "urn:peppol:schema:om-taxdata:1.0",
        document_type: "urn:peppol:schema:om-taxdata:1.0::TaxData##urn:peppol:taxdata:om-1::1.0",
        withdraw: "D",
        withdraws_refused: true,
        cancels_unanswered: false,
        // Solution Architecture 11.3.1: not on Peppol yet, deemed supply, export, import (the seller), consumer.
        report_only: &["0248:997770000095", "0248:997770000096", OMANI_EXPORT, OMANI_IMPORT, "0248:997770000099"],
        instead: "A sale to a buyer outside Peppol is only reported: name the endpoint that the OTA has for such a buyer (0248:997770000095 for one that is not on Peppol yet, 0248:997770000097 for one abroad), and give the buyer the document yourself",
        instead_self_billed: "An import is only reported: name the endpoint that the OTA has for its seller (0248:997770000098)",
    },
    Authority {
        country: "SK",
        name: "Slovak Financial Administration",
        scheme: "0245",
        specification: None,
        setting: "SK_C5_PARTICIPANT",
        namespace: "urn:peppol:schema:sk-taxdata:1.0",
        document_type: "urn:peppol:schema:sk-taxdata:1.0::TaxData##urn:peppol:taxdata:sk-1::1.0",
        withdraw: "D",
        withdraws_refused: false,
        cancels_unanswered: false,
        // Slovakia names the buyer by its real number; whether it is on Peppol is the lookup's answer.
        report_only: &[],
        instead: "",
        instead_self_billed: "",
    },
];

const OMANI_EXPORT: &str = "0248:997770000097";
const OMANI_IMPORT: &str = "0248:997770000098";
/// Both architectures give the same namespace for the UUIDv5 of an invoice.
const INVOICES: Uuid = Uuid::from_u128(0xe0bc4ac8_b025_46e5_a76d_0c893fc3027e);

/// The administration of a participant's country, if it takes reports over Peppol.
pub fn of(participant: &str) -> Option<&'static Authority> {
    AUTHORITIES.iter().find(|a| a.has(participant))
}

/// What the question whether a document is reported depends on.
pub struct Facts<'a> {
    pub outbound: bool,
    pub sender: &'a str,
    pub receiver: &'a str,
    /// It satisfied the rules (one that did not is never sent, but may be received).
    pub valid: bool,
    /// The seller's VAT identifier is in it.
    pub seller_vat: bool,
}

impl Authority {
    /// What a submission is told whose receiver is not on Peppol. `taken`: the substitute endpoints that this service takes
    /// (REPORT_ONLY_ENDPOINTS).
    pub fn instead(&self, self_billed: bool, taken: &[String]) -> &'static str {
        let advice = if self_billed { self.instead_self_billed } else { self.instead };
        let missing = |e: &&&str| advice.contains(**e) && !taken.iter().any(|t| t.eq_ignore_ascii_case(e));
        if self.report_only.iter().any(|e| missing(&e)) {
            return "Your service provider can tell whether it takes such a sale to be reported only";
        }
        advice
    }

    pub fn has(&self, participant: &str) -> bool {
        participant.split_once(':').is_some_and(|(scheme, _)| scheme == self.scheme)
    }

    fn customization(&self) -> &'static str {
        self.document_type.split_once("##").and_then(|(_, c)| c.strip_suffix("::1.0")).unwrap_or_default()
    }

    /// Why this document of one of its taxable persons is not reported, if it is not.
    pub fn exempt(&self, f: &Facts<'_>) -> Option<&'static str> {
        match (self.country, f.outbound) {
            // DCTCE EIA 1.0.0 §4/§5.4 and SA 1.0.5 §8: corner 3 reports, a failed document too, when corner 1 is Emirati.
            ("AE", false) if !self.has(f.sender) => {
                Some("international sender (non-UAE): FTA Tax Data Document reporting not required")
            }
            // SA 1.0.5 §6.6 and table 3: not an import, and nothing that got a negative MLS.
            ("OM", false) if !self.has(f.sender) => Some("sent from abroad: the receiver reports nothing to the OTA"),
            ("OM", false) if !f.valid => Some("refused: nothing is reported to the OTA"),
            // SA 1.2.2 table 3, §5.4, §5.5: the transmitting access point reports domestic sales of VAT payers.
            ("SK", false) => Some("the sender's access point reports to the Slovak Financial Administration"),
            ("SK", true) if !self.has(f.receiver) => {
                Some("not a domestic sale: not reported to the Slovak Financial Administration")
            }
            ("SK", true) if !f.seller_vat => {
                Some("no VAT identifier of the seller (BT-31): not reported to the Slovak Financial Administration")
            }
            _ => None,
        }
    }

    /// The report's scope code (code list TDD-ds: an international invoice is `IP` over Peppol, `INP` outside it, as to an
    /// eDelivery partner).
    pub fn scope(&self, outbound: bool, report_only: bool, partner: bool, receiver: &str) -> &'static str {
        match self.country {
            "AE" | "OM" if outbound && partner && !self.has(receiver) => "INP",
            "AE" => tdd::scope(outbound, report_only, receiver),
            "OM" if outbound && [OMANI_EXPORT, OMANI_IMPORT].contains(&receiver) => "INP",
            "OM" if outbound && !self.has(receiver) => "IP",
            _ => "D",
        }
    }

    /// The UUIDv5 an invoice of this country is known by, from its seller, type, number, date and (Oman) totals; None
    /// where the country has none, or the invoice lacks one of them. The values are taken as they are written, as both
    /// texts and their examples have it; the samples of PINT OM 1.0.2 all write Omani totals with three decimals there,
    /// which is the same only for an invoice that does so too (docs/ROADMAP.md, open questions).
    pub fn invoice_uuid(&self, doc: &Document) -> Option<Uuid> {
        self.uuid_of(doc, |total| total)
    }

    fn uuid_of(&self, doc: &Document, written: fn(String) -> String) -> Option<Uuid> {
        let at = |path: &[(&str, &str)]| {
            path.iter().try_fold(doc.root, |at, (ns, local)| doc.child(at, ns, local)).map(|i| text(doc, i))
        };
        let seller = [(CAC, "AccountingSupplierParty"), (CAC, "Party"), (CBC, "EndpointID")];
        let endpoint = seller.iter().try_fold(doc.root, |at, (ns, local)| doc.child(at, ns, local))?;
        let type_code = at(&[(CBC, "InvoiceTypeCode")]).or_else(|| at(&[(CBC, "CreditNoteTypeCode")]))?;
        let mut name = vec![
            doc.attr(endpoint, None, "schemeID")?.trim().to_string(),
            text(doc, endpoint),
            type_code,
            at(&[(CBC, "ID")])?,
            at(&[(CBC, "IssueDate")])?,
        ];
        match self.country {
            "SK" => {}
            "OM" => {
                let kind = ["InvoiceTypeCode", "CreditNoteTypeCode"];
                let kind = kind.iter().find_map(|t| doc.child(doc.root, CBC, t))?;
                let transaction = doc.attr(kind, None, "name").unwrap_or_default().trim();
                // BTOM-001: the tenth place is a profit margin sale. A self-invoice for one (the eleventh) counts as any
                // other invoice: so do the samples of 1.0.2, where the text is silent.
                if transaction.as_bytes().get(9) == Some(&b'1') {
                    name.push(written(margin_total(doc)?));
                } else {
                    let currency = at(&[(CBC, "DocumentCurrencyCode")])?;
                    let tax = doc.children_named(doc.root, CAC, "TaxTotal").find_map(|t| {
                        let amount = doc.child(t, CBC, "TaxAmount")?;
                        (doc.attr(amount, None, "currencyID") == Some(&currency)).then(|| text(doc, amount))
                    })?;
                    name.extend([tax, at(&[(CAC, "LegalMonetaryTotal"), (CBC, "TaxInclusiveAmount")])?].map(written));
                }
            }
            _ => return None,
        }
        Some(Uuid::new_v5(&INVOICES, name.join(" ").as_bytes()))
    }

    /// The report about a document. `uuid` stays the report's own when it is sent again or taken back; `received` is
    /// when this service got the document (date, time with zone).
    pub fn report(
        &self,
        r: &Reporting<'_>,
        uuid: Uuid,
        received: (&str, &str),
        ubl: Option<&Ubl>,
        source: &Document,
    ) -> Result<String, String> {
        if self.country == "AE" {
            return Ok(tdd::build(r, ubl, source));
        }
        let slovak = self.country == "SK";
        let role = match (slovak, r.role) {
            (true, Role::Sender) => "C2",
            (true, Role::Receiver) => "C3",
            (false, Role::Sender) => "01",
            (false, Role::Receiver) => "02",
        };
        let mut reported = String::new();
        if slovak {
            let invoice = self.invoice_uuid(source).ok_or("the invoice lacks what its UUID is made of")?;
            project(source, source.root, &SLOVAK_HEAD, &mut reported);
            reported += &format!("<cbc:UUID>{invoice}</cbc:UUID>");
            project(source, source.root, &SLOVAK, &mut reported);
        } else {
            project(source, source.root, &OMANI, &mut reported);
        }
        let transaction = if slovak {
            format!("<pxs:ReportedDocument>{reported}</pxs:ReportedDocument>")
        } else {
            let margin = margin_total(source).map_or(String::new(), |v| {
                format!(
                    "<pxs:CustomContent><cbc:ID>btom-020</cbc:ID><cbc:Value>{}</cbc:Value></pxs:CustomContent>",
                    esc(&v)
                )
            });
            format!(
                "<cbc:IssueDate>{}</cbc:IssueDate><cbc:IssueTime>{}</cbc:IssueTime><pxs:ReportedDocument>{reported}</pxs:ReportedDocument>{margin}<pxs:SourceDocument><cec:ExtensionContent>{}</cec:ExtensionContent></pxs:SourceDocument>",
                received.0,
                received.1,
                tdd::source_without_attachments(source)
            )
        };
        let (type_element, authority) = if slovak {
            // The identifier and name of the published samples: the specification gives no others.
            let authority =
                "<pxs:TaxAuthority><cbc:ID>SK-TAX</cbc:ID><cbc:Name>Slovak Tax Authority</cbc:Name></pxs:TaxAuthority>";
            ("TaxDataTypeCode", authority)
        } else {
            ("DocumentTypeCode", "")
        };
        let (scheme, value) = r.reporter.split_once(':').ok_or("the reporter has no scheme")?;
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<pxs:TaxData xmlns:pxs=\"{}\" xmlns:cbc=\"{CBC}\" xmlns:cac=\"{CAC}\" xmlns:cec=\"{CEC}\"><cbc:CustomizationID>{}</cbc:CustomizationID><cbc:ProfileID>{PROFILE_ID}</cbc:ProfileID><cbc:UUID>{uuid}</cbc:UUID><cbc:IssueDate>{}</cbc:IssueDate><cbc:IssueTime>{}</cbc:IssueTime><pxs:{type_element}>{}</pxs:{type_element}><pxs:DocumentScope>{}</pxs:DocumentScope><pxs:ReporterRole>{role}</pxs:ReporterRole>{authority}<pxs:ReportingParty><cbc:EndpointID schemeID=\"{}\">{}</cbc:EndpointID></pxs:ReportingParty><pxs:ReceivingParty><cbc:EndpointID schemeID=\"{SPIS}\">{}</cbc:EndpointID></pxs:ReceivingParty><pxs:ReportersRepresentative><cac:PartyIdentification><cbc:ID schemeID=\"{SPIS}\">{}</cbc:ID></cac:PartyIdentification></pxs:ReportersRepresentative><pxs:ReportedTransaction>{transaction}</pxs:ReportedTransaction></pxs:TaxData>\n",
            self.namespace,
            self.customization(),
            r.date,
            r.time,
            if r.type_code == "W" { self.withdraw } else { r.type_code },
            r.scope,
            esc_attr(scheme),
            esc(value),
            esc(r.c5_id),
            esc(r.representative_id),
        ))
    }
}

/// What the CustomizationID of an Omani document contains.
const OMANI_CUSTOMIZATION: &str = "@om-1";

/// The UUID of an Omani document is corner 2's to compute (SA 1.0.5 §11.2.3): the document with it where it has none, or
/// why the one it has is not its own (that of an invoice it was copied from). None when there is nothing to add or
/// say: another document, the right UUID, or one that its rules will refuse for its form or for what is missing.
pub fn omani_uuid(xml: &str) -> Option<Result<String, Violation>> {
    let doc = Document::parse(xml).ok()?;
    let customization = text(&doc, doc.child(doc.root, CBC, "CustomizationID")?);
    if !customization.ends_with(OMANI_CUSTOMIZATION) {
        return None;
    }
    let uuid = AUTHORITIES[1].invoice_uuid(&doc)?;
    if let Some(given) = doc.child(doc.root, CBC, "UUID") {
        let given = Uuid::parse_str(&text(&doc, given)).ok()?;
        // Either reading of the totals will do, see `invoice_uuid`.
        let own = given == uuid || AUTHORITIES[1].uuid_of(&doc, three_decimals) == Some(given);
        return (!own).then(|| {
            Err(fatal(
                "asp-om-uuid",
                format!("cbc:UUID {given} is not the one of this seller, type, number, date and totals: leave it out, or give {uuid}"),
            ))
        });
    }
    let date = doc.child(doc.root, CBC, "IssueDate")?;
    // With the prefix of the element after it, declared again: that element may be the only one to declare it.
    let (tag, xmlns) = match doc.el(date).prefix.as_ref() {
        Some(p) => (format!("{p}:UUID"), format!("xmlns:{p}")),
        None => ("UUID".into(), "xmlns".into()),
    };
    Some(Ok(doc.insert_before(date, &format!("<{tag} {xmlns}=\"{CBC}\">{uuid}</{tag}>"))))
}

fn three_decimals(total: String) -> String {
    let decimals = total.split_once('.').map_or(0, |(_, d)| d.len());
    let point = if total.contains('.') { "" } else { "." };
    format!("{total}{point}{}", "0".repeat(3usize.saturating_sub(decimals)))
}

/// Both specifications: leading and trailing white space is no part of a value.
fn text(doc: &Document, i: usize) -> String {
    doc.text(i).trim_matches([' ', '\t', '\r', '\n']).to_string()
}

/// BTOM-020: what is due under Oman's profit margin scheme.
fn margin_total(doc: &Document) -> Option<String> {
    doc.children_named(doc.root, CAC, "AdditionalDocumentReference")
        .find(|r| doc.child(*r, CBC, "DocumentTypeCode").is_some_and(|c| text(doc, c) == "PM_TOTAL"))
        .and_then(|r| doc.child(r, CBC, "DocumentDescription"))
        .map(|d| text(doc, d))
}

/// A field a report takes over: its name there, the names in an invoice and a credit note, and the attributes (of a
/// value) or fields (of a group) that go with it.
struct Field {
    to: &'static str,
    from: &'static [&'static str],
    attributes: &'static [&'static str],
    fields: &'static [Field],
    vat: Vat,
}

/// Which of the groups with a TaxScheme go into the report.
#[derive(Clone, Copy, PartialEq)]
enum Vat {
    Any,
    /// Those of VAT, whose code is written so there: `vat` satisfies the rules of an invoice, but not a report's.
    Only,
    /// One: that of VAT (a rule of PINT OM lets `vat` stand beside it), or another where there is none.
    First,
}

const fn value(name: &'static [&'static str; 1]) -> Field {
    Field { to: name[0], from: name, attributes: &[], fields: &[], vat: Vat::Any }
}
const fn with(name: &'static [&'static str; 1], attributes: &'static [&'static str]) -> Field {
    Field { attributes, ..value(name) }
}
const fn amount(name: &'static [&'static str; 1]) -> Field {
    with(name, &["currencyID"])
}
const fn group(name: &'static [&'static str; 1], fields: &'static [Field]) -> Field {
    Field { fields, ..value(name) }
}

/// Copies the fields of `parent` in the report's order; a group with nothing in it is left out.
fn project(doc: &Document, parent: usize, fields: &[Field], out: &mut String) {
    for f in fields {
        for name in f.from {
            let (ns, local) = match name.split_at(4) {
                ("cbc:", local) => (CBC, local),
                (_, local) => (CAC, local),
            };
            for i in doc.children_named(parent, ns, local) {
                let mut attributes = String::new();
                let mut inner = String::new();
                if f.fields.is_empty() {
                    for a in f.attributes {
                        if let Some(v) = doc.attr(i, None, a) {
                            attributes += &format!(" {a}=\"{}\"", esc_attr(v.trim()));
                        }
                    }
                    inner = esc(&text(doc, i)).to_string();
                    if f.vat == Vat::Only {
                        inner.make_ascii_uppercase();
                    }
                } else if match f.vat {
                    Vat::Any => true,
                    Vat::Only => tax_scheme(doc, i).eq_ignore_ascii_case("VAT"),
                    Vat::First => {
                        let others = doc.children_named(parent, ns, local);
                        others.min_by_key(|o| match tax_scheme(doc, *o).as_str() {
                            "VAT" => 0,
                            s if s.eq_ignore_ascii_case("VAT") => 1,
                            _ => 2,
                        }) == Some(i)
                    }
                } {
                    project(doc, i, f.fields, &mut inner);
                }
                if !inner.is_empty() {
                    *out += &format!("<{0}{attributes}>{inner}</{0}>", f.to);
                }
            }
        }
    }
}

fn tax_scheme(doc: &Document, registration: usize) -> String {
    let id = doc.child(registration, CAC, "TaxScheme").and_then(|s| doc.child(s, CBC, "ID"));
    id.map_or(String::new(), |id| text(doc, id))
}

const VAT_SCHEME: Field = group(&["cac:TaxScheme"], &[Field { vat: Vat::Only, ..value(&["cbc:ID"]) }]);
const VAT_NUMBER: Field =
    Field { vat: Vat::Only, ..group(&["cac:PartyTaxScheme"], &[value(&["cbc:CompanyID"]), VAT_SCHEME]) };
/// OM TDD 1.0.1 (ibr-tdd-42) takes one registration of the seller.
/// shortcut: 1.0.2 wants both (ibr-tdd-93), send both once the authority says from when it takes 1.0.2.
const OMANI_SELLER_NUMBER: Field = Field {
    vat: Vat::First,
    ..group(&["cac:PartyTaxScheme"], &[value(&["cbc:CompanyID"]), group(&["cac:TaxScheme"], &[value(&["cbc:ID"])])])
};
const TYPE_CODE: Field = Field {
    to: "pxs:DocumentTypeCode",
    from: &["cbc:InvoiceTypeCode", "cbc:CreditNoteTypeCode"],
    attributes: &[],
    fields: &[],
    vat: Vat::Any,
};
const REGISTRATION_NAME: Field = group(&["cac:PartyLegalEntity"], &[value(&["cbc:RegistrationName"])]);

/// OM TDD: every value the rules ibr-tdd-67 to 88 and 93 compare with the invoice.
const OMANI: [Field; 13] = [
    value(&["cbc:CustomizationID"]),
    value(&["cbc:ProfileID"]),
    value(&["cbc:ID"]),
    value(&["cbc:UUID"]),
    value(&["cbc:IssueDate"]),
    value(&["cbc:IssueTime"]),
    TYPE_CODE,
    value(&["cbc:DocumentCurrencyCode"]),
    value(&["cbc:TaxCurrencyCode"]),
    group(
        &["cac:AccountingSupplierParty"],
        &[value(&["cbc:AdditionalAccountID"]), group(&["cac:Party"], &[OMANI_SELLER_NUMBER, REGISTRATION_NAME])],
    ),
    group(
        &["cac:AccountingCustomerParty"],
        &[group(
            &["cac:Party"],
            &[group(&["cac:PartyIdentification"], &[with(&["cbc:ID"], &["schemeID"])]), VAT_NUMBER, REGISTRATION_NAME],
        )],
    ),
    group(&["cac:TaxTotal"], &[amount(&["cbc:TaxAmount"])]),
    Field { to: "pxs:MonetaryTotal", ..group(&["cac:LegalMonetaryTotal"], &[amount(&["cbc:TaxExclusiveAmount"])]) },
];

const COUNTRY: Field = group(&["cac:PostalAddress"], &[group(&["cac:Country"], &[value(&["cbc:IdentificationCode"])])]);
const RATE: [Field; 3] = [value(&["cbc:ID"]), value(&["cbc:Percent"]), VAT_SCHEME];

macro_rules! allowance {
    ($($more:expr)?) => {
        group(
            &["cac:AllowanceCharge"],
            &[
                value(&["cbc:ChargeIndicator"]),
                value(&["cbc:AllowanceChargeReasonCode"]),
                value(&["cbc:AllowanceChargeReason"]),
                value(&["cbc:MultiplierFactorNumeric"]),
                amount(&["cbc:Amount"]),
                amount(&["cbc:BaseAmount"]),
                $($more,)?
            ],
        )
    };
}

/// SK TDD: what the rules ibr-tdd-25 to 101 allow, all of it; the invoice's UUID goes between the two.
const SLOVAK_HEAD: [Field; 3] = [value(&["cbc:CustomizationID"]), value(&["cbc:ProfileID"]), value(&["cbc:ID"])];
const SLOVAK: [Field; 18] = [
    value(&["cbc:IssueDate"]),
    value(&["cbc:IssueTime"]),
    TYPE_CODE,
    value(&["cbc:Note"]),
    value(&["cbc:TaxPointDate"]),
    value(&["cbc:DocumentCurrencyCode"]),
    value(&["cbc:TaxCurrencyCode"]),
    group(
        &["cac:InvoicePeriod"],
        &[value(&["cbc:StartDate"]), value(&["cbc:EndDate"]), value(&["cbc:DescriptionCode"])],
    ),
    group(
        &["cac:BillingReference"],
        &[group(&["cac:InvoiceDocumentReference"], &[value(&["cbc:ID"]), value(&["cbc:IssueDate"])])],
    ),
    group(&["cac:AccountingSupplierParty"], &[group(&["cac:Party"], &[COUNTRY, VAT_NUMBER])]),
    group(
        &["cac:AccountingCustomerParty"],
        &[group(
            &["cac:Party"],
            &[
                COUNTRY,
                VAT_NUMBER,
                group(&["cac:PartyLegalEntity"], &[value(&["cbc:RegistrationName"]), value(&["cbc:CompanyID"])]),
            ],
        )],
    ),
    group(&["cac:TaxRepresentativeParty"], &[COUNTRY, VAT_NUMBER]),
    group(&["cac:Delivery"], &[value(&["cbc:ActualDeliveryDate"])]),
    group(
        &["cac:PaymentMeans"],
        &[
            with(&["cbc:PaymentMeansCode"], &["name"]),
            value(&["cbc:PaymentID"]),
            group(
                &["cac:CardAccount"],
                &[value(&["cbc:PrimaryAccountNumberID"]), value(&["cbc:NetworkID"]), value(&["cbc:HolderName"])],
            ),
            group(
                &["cac:PayeeFinancialAccount"],
                &[value(&["cbc:ID"]), group(&["cac:FinancialInstitutionBranch"], &[value(&["cbc:ID"])])],
            ),
            group(
                &["cac:PaymentMandate"],
                &[value(&["cbc:ID"]), group(&["cac:PayerFinancialAccount"], &[value(&["cbc:ID"])])],
            ),
        ],
    ),
    allowance!(group(&["cac:TaxCategory"], &RATE)),
    group(
        &["cac:TaxTotal"],
        &[
            amount(&["cbc:TaxAmount"]),
            group(
                &["cac:TaxSubtotal"],
                &[
                    amount(&["cbc:TaxableAmount"]),
                    amount(&["cbc:TaxAmount"]),
                    group(
                        &["cac:TaxCategory"],
                        &[
                            value(&["cbc:ID"]),
                            value(&["cbc:Percent"]),
                            value(&["cbc:TaxExemptionReasonCode"]),
                            value(&["cbc:TaxExemptionReason"]),
                            VAT_SCHEME,
                        ],
                    ),
                ],
            ),
        ],
    ),
    Field {
        to: "pxs:MonetaryTotal",
        ..group(
            &["cac:LegalMonetaryTotal"],
            &[
                amount(&["cbc:LineExtensionAmount"]),
                amount(&["cbc:TaxExclusiveAmount"]),
                amount(&["cbc:TaxInclusiveAmount"]),
                amount(&["cbc:AllowanceTotalAmount"]),
                amount(&["cbc:ChargeTotalAmount"]),
                amount(&["cbc:PrepaidAmount"]),
                amount(&["cbc:PayableRoundingAmount"]),
                amount(&["cbc:PayableAmount"]),
            ],
        )
    },
    Field {
        to: "pxs:DocumentLine",
        from: &["cac:InvoiceLine", "cac:CreditNoteLine"],
        attributes: &[],
        vat: Vat::Any,
        fields: &[
            value(&["cbc:ID"]),
            value(&["cbc:Note"]),
            Field {
                to: "cbc:InvoicedQuantity",
                from: &["cbc:InvoicedQuantity", "cbc:CreditedQuantity"],
                attributes: &["unitCode"],
                fields: &[],
                vat: Vat::Any,
            },
            amount(&["cbc:LineExtensionAmount"]),
            group(&["cac:InvoicePeriod"], &[value(&["cbc:StartDate"]), value(&["cbc:EndDate"])]),
            allowance!(),
            group(
                &["cac:Item"],
                &[
                    value(&["cbc:Description"]),
                    value(&["cbc:Name"]),
                    group(
                        &["cac:CommodityClassification"],
                        &[with(&["cbc:ItemClassificationCode"], &["listID", "listVersionID"])],
                    ),
                    group(&["cac:ClassifiedTaxCategory"], &RATE),
                ],
            ),
            group(&["cac:Price"], &[amount(&["cbc:PriceAmount"]), with(&["cbc:BaseQuantity"], &["unitCode"])]),
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(outbound: bool, sender: &'a str, receiver: &'a str) -> Facts<'a> {
        Facts { outbound, sender, receiver, valid: true, seller_vat: true }
    }

    #[test]
    fn who_reports_what_and_under_which_scope() {
        let of = |c: &str| AUTHORITIES.iter().find(|a| a.country == c).unwrap();
        let (ae, om, sk) = (of("AE"), of("OM"), of("SK"));
        assert_eq!(super::of("0245:2020317068"), Some(sk));
        assert_eq!((super::of("0192:991825827"), super::of("0245")), (None, None));
        const UAE: &str = "0235:1001234567";
        const OMAN: &str = "0248:OM1100003554";
        const SLOVAK: &str = "0245:2020317068";
        const ABROAD: &str = "0208:0202239951";
        for (a, f, reported) in [
            (ae, facts(true, UAE, ABROAD), true),
            (ae, facts(false, UAE, UAE), true),
            (ae, Facts { valid: false, ..facts(false, UAE, UAE) }, true),
            (ae, facts(false, ABROAD, UAE), false),
            (om, facts(true, OMAN, ABROAD), true),
            (om, facts(false, OMAN, OMAN), true),
            (om, Facts { valid: false, ..facts(false, OMAN, OMAN) }, false),
            (om, facts(false, ABROAD, OMAN), false),
            (sk, facts(true, SLOVAK, SLOVAK), true),
            (sk, facts(true, SLOVAK, ABROAD), false),
            (sk, Facts { seller_vat: false, ..facts(true, SLOVAK, SLOVAK) }, false),
            (sk, facts(false, SLOVAK, SLOVAK), false),
        ] {
            let why = a.exempt(&f);
            assert_eq!(why.is_none(), reported, "{} {} -> {}: {why:?}", a.country, f.sender, f.receiver);
        }
        let endpoints = |a: &Authority| a.report_only.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        assert!(ae.instead(false, &endpoints(ae)).contains("0235:9900000098"));
        assert!(ae.instead(true, &[]).contains("has no endpoint"));
        assert!(om.instead(true, &endpoints(om)).contains("0248:997770000098"));
        for (a, self_billed, taken) in [(ae, false, &endpoints(ae)[2..]), (om, false, &[]), (om, true, &[])] {
            assert!(a.instead(self_billed, taken).starts_with("Your service provider"), "{}", a.country);
        }
        assert_eq!(om.scope(true, false, false, OMAN), "D");
        assert_eq!(om.scope(true, true, false, "0248:997770000099"), "D", "a consumer");
        assert_eq!(om.scope(true, true, false, OMANI_EXPORT), "INP");
        assert_eq!(om.scope(true, true, false, OMANI_IMPORT), "INP");
        assert_eq!(om.scope(true, false, false, ABROAD), "IP");
        assert_eq!((om.scope(false, false, false, OMAN), sk.scope(true, false, false, SLOVAK)), ("D", "D"));
        assert_eq!(ae.scope(true, false, false, ABROAD), "IP");
        // An export to an eDelivery partner's participant does not go over Peppol.
        assert_eq!((om.scope(true, false, true, ABROAD), ae.scope(true, false, true, ABROAD)), ("INP", "INP"));
        assert_eq!((ae.scope(true, false, true, UAE), sk.scope(true, false, true, SLOVAK)), ("D", "D"));
        assert_eq!(om.customization(), "urn:peppol:taxdata:om-1");
        assert_eq!(sk.customization(), "urn:peppol:taxdata:sk-1");
        for a in &AUTHORITIES {
            assert!(a.document_type.starts_with(a.namespace), "{}", a.country);
            assert!(a.report_only.iter().all(|p| a.has(p)), "{}", a.country);
        }
    }

    #[test]
    fn an_omani_document_carries_its_own_uuid() {
        let doc = |uuid: &str, date: &str, tax: &str| {
            format!(
                "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\" xmlns:cac=\"{CAC}\" xmlns:cbc=\"{CBC}\"><cbc:CustomizationID>urn:peppol:pint:billing-1@om-1</cbc:CustomizationID><cbc:ID>33445566</cbc:ID>{uuid}{date}<cbc:InvoiceTypeCode>380</cbc:InvoiceTypeCode><cbc:DocumentCurrencyCode>OMR</cbc:DocumentCurrencyCode><cac:AccountingSupplierParty><cac:Party><cbc:EndpointID schemeID=\"0248\">5060012349998</cbc:EndpointID></cac:Party></cac:AccountingSupplierParty><cac:TaxTotal><cbc:TaxAmount currencyID=\"OMR\">{tax}</cbc:TaxAmount></cac:TaxTotal><cac:LegalMonetaryTotal><cbc:TaxInclusiveAmount>105</cbc:TaxInclusiveAmount></cac:LegalMonetaryTotal></Invoice>"
            )
        };
        const DATE: &str = "<cbc:IssueDate>2026-01-13</cbc:IssueDate>";
        let computed = |date: &str| {
            let x = omani_uuid(&doc("", date, "100.00")).unwrap().unwrap();
            let d = Document::parse(&x).unwrap();
            text(&d, d.child(d.root, CBC, "UUID").unwrap())
        };
        let own = computed(DATE);
        for alone in [
            format!("<b:IssueDate xmlns:b=\"{CBC}\">2026-01-13</b:IssueDate>"),
            format!("<IssueDate xmlns=\"{CBC}\">2026-01-13</IssueDate>"),
        ] {
            assert_eq!(computed(&alone), own);
        }
        let with = |uuid: &str, tax: &str| omani_uuid(&doc(&format!("<cbc:UUID>{uuid}</cbc:UUID>"), DATE, tax));
        let rounded = AUTHORITIES[1].uuid_of(&Document::parse(&doc("", DATE, "100.00")).unwrap(), three_decimals);
        let rounded = rounded.unwrap().to_string();
        assert_ne!(rounded, own);
        for fine in [own.as_str(), &own.to_uppercase(), &rounded, "no UUID"] {
            assert_eq!(with(fine, "100.00"), None, "{fine}");
        }
        assert_eq!(with(&own, "101.00").unwrap().unwrap_err().rule, "asp-om-uuid", "copied from another invoice");
        assert_eq!(omani_uuid(&doc("", DATE, "1").replace("@om-1", "@ae-1")), None);
        assert_eq!(
            ["7", "7.", "7.5", "7.1234"].map(|t| three_decimals(t.into())),
            ["7.000", "7.000", "7.500", "7.1234"]
        );
    }

    #[test]
    fn a_seller_with_two_registrations_or_a_small_vat_is_reported() {
        let number = |id: &str, scheme: &str| {
            format!(
                "<cac:PartyTaxScheme><cbc:CompanyID>{id}</cbc:CompanyID><cac:TaxScheme><cbc:ID>{scheme}</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>"
            )
        };
        let taken = |fields: &[Field], numbers: &[String]| {
            let party = numbers.concat();
            let x = format!("<P xmlns:cac=\"{CAC}\" xmlns:cbc=\"{CBC}\">{party}</P>");
            let d = Document::parse(&x).unwrap();
            let mut out = String::new();
            project(&d, d.root, fields, &mut out);
            out
        };
        let (vat, other) = (number("1", "VAT"), number("2", "tax"));
        assert_eq!(taken(&[OMANI_SELLER_NUMBER], &[other.clone(), vat.clone()]), vat);
        assert_eq!(taken(&[OMANI_SELLER_NUMBER], std::slice::from_ref(&other)), other);
        assert_eq!(taken(&[OMANI_SELLER_NUMBER], &[number("3", "vat"), vat.clone()]), vat);
        assert_eq!(taken(&[VAT_NUMBER], &[number("1", "vat"), other]), vat);
    }

    /// The examples of both architectures (OM 1.0.5 §11.2.3, SK 1.2.2 §9.2.3).
    #[test]
    fn invoice_uuids_are_those_of_the_specifications() {
        let doc = |transaction: &str, scheme: &str, number: &str, date: &str| {
            let x = format!(
                "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\" xmlns:cac=\"{CAC}\" xmlns:cbc=\"{CBC}\"><cbc:ID> {number}\n</cbc:ID><cbc:IssueDate>{date}</cbc:IssueDate><cbc:InvoiceTypeCode name=\"{transaction}\">380</cbc:InvoiceTypeCode><cbc:DocumentCurrencyCode>OMR</cbc:DocumentCurrencyCode><cac:AdditionalDocumentReference><cbc:ID>x</cbc:ID><cbc:DocumentTypeCode>PM_TOTAL</cbc:DocumentTypeCode><cbc:DocumentDescription>105.00</cbc:DocumentDescription></cac:AdditionalDocumentReference><cac:AccountingSupplierParty><cac:Party><cbc:EndpointID schemeID=\"{scheme}\">5060012349998</cbc:EndpointID></cac:Party></cac:AccountingSupplierParty><cac:TaxTotal><cbc:TaxAmount currencyID=\"USD\">9.00</cbc:TaxAmount></cac:TaxTotal><cac:TaxTotal><cbc:TaxAmount currencyID=\"OMR\">100.00</cbc:TaxAmount></cac:TaxTotal><cac:LegalMonetaryTotal><cbc:TaxInclusiveAmount currencyID=\"OMR\">105.00</cbc:TaxInclusiveAmount></cac:LegalMonetaryTotal></Invoice>"
            );
            Document::parse(&x).unwrap()
        };
        let uuid = |country: &str, d: &Document| {
            let a = AUTHORITIES.iter().find(|a| a.country == country).unwrap();
            a.invoice_uuid(d).map(|u| u.to_string())
        };
        let plain = doc("10000000000000000000", "0248", "33445566", "2026-01-13");
        assert_eq!(uuid("OM", &plain).as_deref(), Some("7b95376b-e63c-50e0-a0e9-62f2092288a6"));
        let margin = doc("10000000010000000000", "0248", "33999999", "2026-12-01");
        assert_eq!(uuid("OM", &margin).as_deref(), Some("b6635675-3369-5b3e-9628-5edf2c7796eb"));
        let slovak = doc("", "0088", "33445566", "2026-01-13");
        assert_eq!(uuid("SK", &slovak).as_deref(), Some("1780de4f-a87c-50cc-9d8a-f982abe36912"));
        assert_eq!(uuid("AE", &slovak), None);
        assert_eq!(uuid("SK", &Document::parse("<Invoice/>").unwrap()), None);
    }
}
