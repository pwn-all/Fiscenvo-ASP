//! Invoices and credit notes sent as JSON (docs/JSON-INVOICES.md). We read the client's JSON model, compute the
//! line amounts, VAT breakdown and totals, and write the UBL of the specification it names (PINT AE when it names
//! none), which then goes through the pipeline of an XML submission unchanged; the UBL is the tax record, the JSON
//! is not kept.
mod calc;
mod en16931;
mod locate;
pub mod model;
mod write;

use serde::Serialize;
use uuid::Uuid;

pub use locate::Judge;
use model::{Document, Kind};

use crate::spec::{self, Spec};
use crate::ubl::Violation;

/// The JSON Schema of the model (also docs/json-document.schema.json, kept identical by a test).
pub const SCHEMA: &str = include_str!("json_doc/document.schema.json");
/// A known-good value for every field of a PINT AE document (some belong to credit notes only, so it is not one valid
/// document): the values `locate` swaps in, and the field list the schema is tested against.
pub const FIELDS: &str = include_str!("json_doc/fields.json");
/// The same for the documents of EN 16931: what both have is a field of every specification. No country's rule refuses
/// these values: 25 is a rate in Sweden too (SE-R-006), and a reason with # in it a tax in Denmark (DK-R-004).
pub const FIELDS_EN16931: &str = include_str!("json_doc/fields.en16931.json");

/// Why a JSON document was refused before any UBL existed: `path` names the field (`lines[2].vat.category`; empty
/// for the document as a whole), `expected` the value we computed when a stated amount differs.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Problem {
    pub rule: &'static str,
    pub severity: &'static str,
    pub message: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
}

impl Problem {
    pub fn new(path: &str, rule: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        let message = if path.is_empty() { message } else { format!("{path} {message}") };
        Problem { rule, severity: "fatal", message, path: path.to_string(), expected: None }
    }

    fn expected(mut self, value: String) -> Self {
        self.expected = Some(value);
        self
    }
}

#[derive(Debug)]
pub enum Refusal {
    /// Not a valid JSON document: nothing generated, nothing stored.
    Invalid(Vec<Problem>),
    /// The generated UBL would be larger than MAX_DOCUMENT_BYTES (its size so far).
    TooLarge(usize),
}

pub struct Prepared {
    pub xml: String,
    pub totals: model::Totals,
    /// Amounts at an exact half cent written as PINT AE 1.0.4's artefacts compute them (calc::legacy_round).
    pub half_cents: Vec<String>,
}

/// Reads, checks and calculates a JSON document and writes its UBL (at most `limit` bytes).
pub fn prepare(body: &[u8], limit: usize) -> Result<Prepared, Refusal> {
    prepare_in(&spec::all().collect::<Vec<_>>(), body, limit)
}

/// The same for a service that exchanges the specifications `enabled`: another one is refused at its name.
pub fn prepare_in(enabled: &[&'static Spec], body: &[u8], limit: usize) -> Result<Prepared, Refusal> {
    let doc = parse(body).map_err(|p| Refusal::Invalid(vec![p]))?;
    let mut problems = check(&doc);
    if !enabled.contains(&doc.specification) {
        let names: Vec<_> = enabled.iter().map(|s| s.name).filter(|n| model::SPECIFICATIONS.contains(n)).collect();
        let instead = if names.is_empty() { "send UBL".into() } else { format!("only {}", names.join(", ")) };
        let message = format!("{} is not exchanged by this service: {instead}", doc.specification.name);
        problems.insert(0, Problem::new("specification", "asp-specification", message));
    }
    written(&doc, problems, limit)
}

/// The UBL of a document that has no `problems`, nor any in its amounts.
fn written(doc: &Document, mut problems: Vec<Problem>, limit: usize) -> Result<Prepared, Refusal> {
    // Stated totals that follow exact rounding where PINT AE 1.0.4's artefacts round a half cent down are the
    // client's choice (calc::legacy_round).
    let computed = match calc::compute(doc, true) {
        Err(p) if doc.totals.is_some() && p.iter().all(|x| x.rule == "json-total") => {
            calc::compute(doc, false).map_err(|_| p)
        }
        other => other,
    };
    let computed = match computed {
        Ok(c) if problems.is_empty() => c,
        Ok(_) => return Err(Refusal::Invalid(problems)),
        Err(mut more) => {
            problems.append(&mut more);
            return Err(Refusal::Invalid(problems));
        }
    };
    let uuid = doc.specification.is_uae().then(|| uuid_for(doc));
    let xml = write::ubl(doc, &computed, uuid.as_deref(), limit).map_err(Refusal::TooLarge)?;
    Ok(Prepared { xml, totals: computed.totals(), half_cents: computed.half_cents })
}

/// Values one document may hold (objects, arrays and array elements): small array elements in a 20 MiB body
/// would otherwise become a model about ten times its size before any limit applies.
pub const MAX_VALUES: usize = 250_000;

/// The objects, arrays and separators between values outside strings, at most `MAX_VALUES + 1` (one scan, nothing
/// built).
fn values(body: &[u8]) -> usize {
    let (mut n, mut string, mut escaped) = (0, false, false);
    for &b in body {
        match (string, b) {
            (true, _) if escaped => escaped = false,
            (true, b'\\') => escaped = true,
            (_, b'"') => string = !string,
            (false, b'{' | b'[' | b',') => {
                n += 1;
                if n > MAX_VALUES {
                    break;
                }
            }
            _ => {}
        }
    }
    n
}

/// Parses with the path of the first error; a missing, duplicate or unknown field is named in the path.
fn parse(body: &[u8]) -> Result<Document, Problem> {
    if values(body) > MAX_VALUES {
        return Err(Problem::new(
            "",
            "json-schema",
            format!("has more than {MAX_VALUES} values (objects, arrays and their elements): split the document"),
        ));
    }
    let de = &mut serde_json::Deserializer::from_slice(body);
    let parsed: Result<Document, _> = serde_path_to_error::deserialize(&mut *de);
    let failed = match parsed {
        Ok(doc) => match de.end() {
            Ok(()) => return Ok(doc),
            Err(e) => return Err(Problem::new("", "json-syntax", format!("{e} (after the document)"))),
        },
        Err(e) => e,
    };
    let syntax =
        matches!(failed.inner().classify(), serde_json::error::Category::Syntax | serde_json::error::Category::Eof);
    let message = failed.inner().to_string();
    let mut path = failed.path().to_string();
    path = path.trim_end_matches('?').trim_end_matches('.').to_string();
    if path == "." {
        path.clear();
    }
    for prefix in ["missing field `", "duplicate field `"] {
        if let Some(field) = message.strip_prefix(prefix).and_then(|m| m.split('`').next()) {
            path = if path.is_empty() { field.to_string() } else { format!("{path}.{field}") };
        }
    }
    let rule = if syntax { "json-syntax" } else { "json-schema" };
    let message = if path.is_empty() { message } else { format!("{path}: {message}") };
    Err(Problem { rule, severity: "fatal", message, path, expected: None })
}

/// What the schema cannot say: field combinations and forms the UBL needs.
fn check(doc: &Document) -> Vec<Problem> {
    let uae = doc.specification.is_uae();
    let mut p = en16931::foreign(doc);
    for (path, party) in [("seller", &doc.seller), ("buyer", &doc.buyer)] {
        let ok = party.endpoint.as_str().split_once(':').is_some_and(|(s, v)| !s.is_empty() && !v.is_empty());
        if !ok {
            let example = if uae { "0235:1001234567" } else { "0088:4006381333931" };
            p.push(Problem::new(
                &format!("{path}.endpoint"),
                "json-value",
                format!("must be scheme:identifier, such as {example}"),
            ));
        }
        if party.contact.as_ref().is_some_and(|c| c.name.is_none() && c.telephone.is_none() && c.email.is_none()) {
            p.push(Problem::new(&format!("{path}.contact"), "json-schema", "is empty"));
        }
    }
    let invoice = doc.kind == Kind::Invoice;
    if uae && !invoice && doc.due_date.is_some() {
        p.push(Problem::new("due_date", "json-schema", "is for invoices only (a credit note has no due date)"));
    }
    if invoice && !doc.credit_note_reasons.is_empty() {
        p.push(Problem::new("credit_note_reasons", "json-schema", "are for credit notes only"));
    }
    if doc.sales_order_reference.is_some() && doc.order_reference.is_none() {
        p.push(Problem::new(
            "sales_order_reference",
            "json-schema",
            "needs order_reference (UBL carries both together)",
        ));
    }
    if doc.contract_value.is_some() && doc.contract_reference.is_none() {
        p.push(Problem::new("contract_value", "json-schema", "needs contract_reference"));
    }
    if doc.lines.is_empty() {
        p.push(Problem::new("lines", "json-schema", "needs at least one line"));
    }
    for (i, l) in doc.lines.iter().enumerate() {
        if l.period.as_ref().is_some_and(|p| p.start_date.is_none() && p.end_date.is_none()) {
            p.push(Problem::new(&format!("lines[{i}].period"), "json-schema", "needs start_date or end_date"));
        }
    }
    if doc
        .billing_period
        .as_ref()
        .is_some_and(|b| b.start_date.is_none() && b.end_date.is_none() && b.frequency.is_none())
    {
        p.push(Problem::new("billing_period", "json-schema", "needs start_date, end_date or frequency"));
    }
    if doc.delivery.as_ref().is_some_and(|d| {
        d.date.is_none()
            && d.location.is_none()
            && d.address.is_none()
            && d.party_name.is_none()
            && d.party_id.is_none()
            && d.incoterms.is_none()
    }) {
        p.push(Problem::new("delivery", "json-schema", "is empty"));
    }
    for (i, a) in doc.attachments.iter().enumerate() {
        let path = format!("attachments[{i}]");
        match (&a.uri, &a.content) {
            // EN 16931 knows a mere reference to a document that the buyer has (BT-122), such as Greece's MARK number.
            (None, None) if !uae && a.filename.is_none() && a.mime_code.is_none() => {}
            (Some(_), Some(_)) | (None, None) => {
                p.push(Problem::new(&path, "json-schema", "needs either uri or content (base64), not both"));
            }
            (None, Some(_)) => {
                for (field, v) in [("filename", &a.filename), ("mime_code", &a.mime_code)] {
                    if v.is_none() {
                        p.push(Problem::new(&format!("{path}.{field}"), "json-schema", "is required with content"));
                    }
                }
            }
            (Some(_), None) => {
                if a.filename.is_some() || a.mime_code.is_some() {
                    p.push(Problem::new(&path, "json-schema", "filename and mime_code go with content, not uri"));
                }
            }
        }
    }
    if !uae {
        en16931::check(doc, &mut p);
    } else if doc.tax_representative.as_ref().is_some_and(|r| r.trn.is_none() && r.vat_id.is_none()) {
        p.push(Problem::new("tax_representative.trn", "json-schema", "is required"));
    }
    p
}

/// Fixed namespace for the UUIDs we derive (BTAE-07) when a PINT AE document has none.
const UUID_NAMESPACE: Uuid = Uuid::from_u128(0x6b1e_5d2a_83c4_4f0e_9a71_2c5d_8e3f_4a10);

/// The document's UUID, or one derived from the issuer, the kind and the number: a retry of the same document
/// gets the same UUID (and so the duplicate check), a new number a new one.
fn uuid_for(doc: &Document) -> String {
    if let Some(u) = doc.uuid {
        return u.hyphenated().to_string();
    }
    let issuer = if doc.self_billing { &doc.buyer } else { &doc.seller };
    let kind = match doc.kind {
        Kind::Invoice => "invoice",
        Kind::CreditNote => "credit_note",
    };
    let name = format!("{}\n{kind}\n{}", issuer.endpoint.as_str().to_ascii_lowercase(), doc.number.as_str());
    Uuid::new_v5(&UUID_NAMESPACE, name.as_bytes()).hyphenated().to_string()
}

/// The errors of a refused JSON submission as the API shows them: each violation with the field it is about
/// (`path`), where one is known, instead of its place in the UBL that the client did not write.
pub fn errors(body: &[u8], violations: &[Violation], judge: Judge<'_>) -> serde_json::Value {
    let paths = locate::locate(body, violations, judge);
    let items = violations.iter().zip(paths).map(|(v, path)| {
        let mut e = serde_json::json!(Violation { xpath: None, line: None, ..v.clone() });
        if let Some(p) = path {
            e["path"] = p.into();
        }
        e
    });
    serde_json::Value::Array(items.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLES: &[&str] = &["standard-invoice", "credit-note", "foreign-currency"];
    /// Of the other specifications: their official rules judge them in tests/official_rules.rs.
    const EN16931: &[&str] =
        &["bis-billing-3", "bis-credit-note", "bis-self-billing", "bis-intra-community", "xrechnung", "nlcius"];

    fn dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/json")
    }

    fn rules(xml: &str, version: &str) -> Vec<String> {
        match crate::ubl::parse(xml) {
            Ok((u, d)) => crate::pint::check(version, &u, &d),
            Err(v) => v,
        }
        .into_iter()
        .map(|v| v.rule)
        .collect()
    }

    /// The UBL of an example, which its golden file fixes (`UPDATE_GOLDEN=1` rewrites them after a deliberate change).
    fn golden(name: &str) -> String {
        let json = std::fs::read(dir().join(format!("{name}.json"))).unwrap();
        let p = prepare(&json, usize::MAX).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let golden = dir().join(format!("{name}.xml"));
        if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
            std::fs::write(&golden, &p.xml).unwrap();
        }
        assert_eq!(
            p.xml,
            std::fs::read_to_string(&golden).unwrap(),
            "{name}: run UPDATE_GOLDEN=1 after a deliberate change"
        );
        assert_eq!(prepare(&json, usize::MAX).unwrap().xml, p.xml, "deterministic");
        p.xml
    }

    /// Valid under both PINT AE versions.
    #[test]
    fn examples_give_their_golden_ubl_valid_in_both_versions() {
        for name in EXAMPLES {
            let xml = golden(name);
            for v in crate::pint::VERSIONS {
                assert_eq!(rules(&xml, v), Vec::<String>::new(), "{name} under {v}");
            }
        }
    }

    #[test]
    fn the_other_specifications_examples_give_their_golden_ubl() {
        for name in EN16931 {
            let (u, _) = crate::ubl::parse(&golden(name)).unwrap_or_else(|v| panic!("{name}: {v:?}"));
            let spec = u.spec().unwrap();
            assert!(name.starts_with(spec.name) || spec.name == "bis-billing-3", "{name}: {}", spec.name);
            assert_eq!(crate::spec::check(spec, &u), [], "{name}");
        }
    }

    /// Delivery terms alone give DeliveryTerms, not an empty Delivery (which PINT AE ibr-079 refuses).
    #[test]
    fn incoterms_alone_give_delivery_terms_and_no_empty_delivery() {
        let mut d: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir().join("standard-invoice.json")).unwrap()).unwrap();
        d["delivery"] = serde_json::json!({ "incoterms": "DAP" });
        let xml = prepare(d.to_string().as_bytes(), usize::MAX).unwrap().xml;
        for v in crate::pint::VERSIONS {
            assert_eq!(rules(&xml, v), Vec::<String>::new(), "under {v}");
        }
        assert!(!xml.contains("<cac:Delivery>") && xml.contains("<cac:DeliveryTerms>"), "{xml}");
    }
}

#[cfg(test)]
mod amounts {
    use serde_json::{Value, json};

    fn refused(change: impl FnOnce(&mut Value)) -> Vec<String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/json/standard-invoice.json");
        let mut d: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        d.as_object_mut().unwrap().remove("totals");
        change(&mut d);
        match super::prepare(d.to_string().as_bytes(), usize::MAX) {
            Err(super::Refusal::Invalid(p)) => p.into_iter().map(|p| p.path).collect(),
            other => panic!("{:?}", other.map(|p| p.xml)),
        }
    }

    /// Amounts near the decimal limit are the client's error at a field, never a panic (a 500).
    #[test]
    fn amounts_too_large_to_subtract_are_refused_at_a_field() {
        const HALF: &str = "50000000000000000000000000000";
        const MAX: &str = "79228162514264337593543950335";
        let vat = json!({ "category": "S", "rate": 5 });
        let paths = refused(|d| {
            d["lines"][0]["price"] = json!(format!("-{HALF}"));
            d["lines"][0]["gross_price"] = json!(HALF);
        });
        assert!(paths.contains(&"lines[0].gross_price".to_string()), "{paths:?}");
        let paths = refused(|d| {
            d["charges"] = json!([{ "amount": HALF, "reason": "x", "vat": vat }]);
            d["allowances"] = json!([{ "amount": format!("-{HALF}"), "reason": "x", "vat": vat }]);
        });
        assert!(!paths.is_empty());
        let paths = refused(|d| {
            d["rounding_amount"] = json!(HALF);
            d["paid_amount"] = json!(format!("-{HALF}"));
        });
        assert!(paths.contains(&"paid_amount".to_string()), "{paths:?}");
        let paths = refused(|d| {
            d["lines"][0]["quantity"] = json!("-100");
            d["lines"][0]["price"] = json!("1");
            d["lines"][0]["allowances"] =
                json!([{ "amount": MAX, "reason": "x" }, { "amount": format!("-{MAX}"), "reason": "x" }]);
        });
        assert!(paths.contains(&"lines[0]".to_string()), "{paths:?}");
    }

    /// What the schema cannot say is refused at the field to change, and nothing else is.
    #[test]
    fn a_combination_ubl_cannot_carry_is_refused_at_its_field() {
        let vat = json!({ "category": "S", "rate": 5 });
        for (field, value, path) in [
            ("contact", json!({}), "seller.contact"),
            ("credit_note_reasons", json!(["DL8.61.1.A"]), "credit_note_reasons"),
            ("sales_order_reference", json!("SO-1"), "sales_order_reference"),
            ("contract_value", json!("1.00"), "contract_value"),
            ("period", json!({}), "lines[0].period"),
            ("billing_period", json!({}), "billing_period"),
            ("delivery", json!({}), "delivery"),
            ("attachments", json!([{ "id": "a", "content": "QQ==", "filename": "a.csv" }]), "attachments[0].mime_code"),
            (
                "attachments",
                json!([{ "id": "a", "content": "QQ==", "mime_code": "text/csv" }]),
                "attachments[0].filename",
            ),
            ("attachments", json!([{ "id": "a", "uri": "https://a.test/", "filename": "a" }]), "attachments[0]"),
            ("attachments", json!([{ "id": "a" }]), "attachments[0]"),
            ("exchange_rate", json!("3.67"), "exchange_rate"),
            ("allowances", json!([{ "reason": "x", "vat": vat }]), "allowances[0].amount"),
            ("allowances", json!([{ "base_amount": "9", "reason": "x", "vat": vat }]), "allowances[0].percent"),
            ("allowances", json!([{ "percent": "9", "reason": "x", "vat": vat }]), "allowances[0].base_amount"),
            ("gross_price", json!("0.01"), "lines[0].gross_price"),
        ] {
            let paths = refused(|d| {
                for optional in ["sales_order_reference", "order_reference", "contract_value", "contract_reference"] {
                    d.as_object_mut().unwrap().remove(optional);
                }
                match field {
                    "contact" => d["seller"][field] = value.clone(),
                    "period" | "gross_price" => d["lines"][0][field] = value.clone(),
                    _ => d[field] = value.clone(),
                }
            });
            assert_eq!(paths, [path], "{field}: {value}");
        }
        let paths = refused(|d| {
            d["currency"] = json!("USD");
            d["exchange_rate"] = json!("0");
        });
        assert_eq!(paths, ["exchange_rate"]);
    }
}

#[cfg(test)]
mod mapping {
    use peppol::xml::Document as Xml;
    use serde_json::{Value, json};

    /// Every value at `path` (local names from the root; `@name` for an attribute of the last element).
    fn at(xml: &Xml, path: &str) -> Vec<String> {
        let (elements, attr) = match path.split_once('@') {
            Some((e, a)) => (e.trim_end_matches('/'), Some(a)),
            None => (path, None),
        };
        let mut nodes = vec![xml.root];
        for step in elements.split('/') {
            nodes = nodes
                .into_iter()
                .flat_map(|n| xml.children(n).filter(move |c| xml.element(*c).is_some_and(|e| e.local == step)))
                .collect();
        }
        nodes
            .into_iter()
            .filter_map(|n| match attr {
                Some(a) => xml.attr(n, None, a).map(str::to_string),
                None => Some(xml.text(n)),
            })
            .collect()
    }

    /// The every-field catalogue as one valid invoice: each JSON field lands in its UBL element (one row per
    /// mapping), and the document passes the current PINT AE rules.
    #[test]
    fn every_field_lands_in_its_ubl_element() {
        let mut d: Value = serde_json::from_str(super::FIELDS).unwrap();
        d.as_object_mut().unwrap().remove("credit_note_reasons");
        d["currency"] = json!("USD");
        let file = d["attachments"][0].clone();
        d["attachments"] = json!([
            { "id": file["id"], "description": file["description"], "uri": file["uri"] },
            { "id": "TS-2", "filename": file["filename"], "mime_code": file["mime_code"], "content": file["content"] },
        ]);
        let p = super::prepare(d.to_string().as_bytes(), usize::MAX).unwrap_or_else(|e| panic!("{e:?}"));
        let xml = Xml::parse(&p.xml).unwrap();
        let s = |v: &Value| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
        let (seller, buyer) = (&d["seller"], &d["buyer"]);
        let line = &d["lines"][0];
        let item = &line["item"];
        let rows: Vec<(&str, String)> = vec![
            ("ProfileExecutionID", "00001000".into()),
            ("ID", s(&d["number"])),
            ("UUID", s(&d["uuid"])),
            ("IssueDate", s(&d["issue_date"])),
            ("IssueTime", s(&d["issue_time"])),
            ("DueDate", s(&d["due_date"])),
            ("InvoiceTypeCode", "380".into()),
            ("Note", s(&d["note"])),
            ("TaxPointDate", s(&d["tax_point_date"])),
            ("DocumentCurrencyCode", "USD".into()),
            ("TaxCurrencyCode", "AED".into()),
            ("AccountingCost", s(&d["accounting_cost"])),
            ("BuyerReference", s(&d["buyer_reference"])),
            ("InvoicePeriod/StartDate", s(&d["billing_period"]["start_date"])),
            ("InvoicePeriod/EndDate", s(&d["billing_period"]["end_date"])),
            ("InvoicePeriod/DescriptionCode", s(&d["billing_period"]["frequency"])),
            ("OrderReference/ID", s(&d["order_reference"])),
            ("OrderReference/SalesOrderID", s(&d["sales_order_reference"])),
            ("BillingReference/InvoiceDocumentReference/ID", s(&d["preceding_invoices"][0]["number"])),
            ("BillingReference/InvoiceDocumentReference/IssueDate", s(&d["preceding_invoices"][0]["issue_date"])),
            ("DespatchDocumentReference/ID", s(&d["despatch_advice_reference"])),
            ("ReceiptDocumentReference/ID", s(&d["receipt_advice_reference"])),
            ("StatementDocumentReference/ID", s(&d["customs_reference"])),
            ("OriginatorDocumentReference/ID", s(&d["tender_reference"])),
            ("ContractDocumentReference/ID", s(&d["contract_reference"])),
            ("ContractDocumentReference/DocumentDescription", s(&d["contract_value"])),
            ("AdditionalDocumentReference/ID", s(&d["invoiced_object"]["id"])),
            ("AdditionalDocumentReference/ID/@schemeID", s(&d["invoiced_object"]["scheme"])),
            ("AdditionalDocumentReference/DocumentTypeCode", "130".into()),
            ("AdditionalDocumentReference/DocumentDescription", s(&file["description"])),
            ("AdditionalDocumentReference/Attachment/ExternalReference/URI", s(&file["uri"])),
            ("AdditionalDocumentReference/Attachment/EmbeddedDocumentBinaryObject", s(&file["content"])),
            ("AdditionalDocumentReference/Attachment/EmbeddedDocumentBinaryObject/@mimeCode", s(&file["mime_code"])),
            ("AdditionalDocumentReference/Attachment/EmbeddedDocumentBinaryObject/@filename", s(&file["filename"])),
            ("AdditionalDocumentReference/DocumentDescription", "3894.69".into()),
            ("ProjectReference/ID", s(&d["project_reference"])),
            ("AccountingSupplierParty/Party/EndpointID", "1001234567".into()),
            ("AccountingSupplierParty/Party/EndpointID/@schemeID", "0235".into()),
            ("AccountingSupplierParty/Party/PartyIdentification/ID", s(&seller["identifiers"][0]["id"])),
            ("AccountingSupplierParty/Party/PartyIdentification/ID/@schemeID", s(&seller["identifiers"][0]["scheme"])),
            ("AccountingSupplierParty/Party/PartyName/Name", s(&seller["trade_name"])),
            ("AccountingSupplierParty/Party/PostalAddress/StreetName", s(&seller["address"]["street"])),
            (
                "AccountingSupplierParty/Party/PostalAddress/AdditionalStreetName",
                s(&seller["address"]["additional_street"]),
            ),
            ("AccountingSupplierParty/Party/PostalAddress/CityName", s(&seller["address"]["city"])),
            ("AccountingSupplierParty/Party/PostalAddress/PostalZone", s(&seller["address"]["postal_code"])),
            ("AccountingSupplierParty/Party/PostalAddress/CountrySubentity", s(&seller["address"]["subdivision"])),
            ("AccountingSupplierParty/Party/PostalAddress/AddressLine/Line", s(&seller["address"]["line"])),
            ("AccountingSupplierParty/Party/PostalAddress/Country/IdentificationCode", "AE".into()),
            ("AccountingSupplierParty/Party/PartyTaxScheme/CompanyID", s(&seller["trn"])),
            ("AccountingSupplierParty/Party/PartyTaxScheme/CompanyID", s(&seller["tin"])),
            ("AccountingSupplierParty/Party/PartyTaxScheme/TaxScheme/ID", "TIN".into()),
            ("AccountingSupplierParty/Party/PartyLegalEntity/RegistrationName", s(&seller["name"])),
            ("AccountingSupplierParty/Party/PartyLegalEntity/CompanyID", s(&seller["legal_registration"]["id"])),
            ("AccountingSupplierParty/Party/PartyLegalEntity/CompanyID/@schemeAgencyID", "TL".into()),
            (
                "AccountingSupplierParty/Party/PartyLegalEntity/CompanyID/@schemeAgencyName",
                s(&seller["legal_registration"]["authority"]),
            ),
            ("AccountingSupplierParty/Party/PartyLegalEntity/CompanyLegalForm", s(&seller["legal_form"])),
            ("AccountingSupplierParty/Party/Contact/Name", s(&seller["contact"]["name"])),
            ("AccountingSupplierParty/Party/Contact/Telephone", s(&seller["contact"]["telephone"])),
            ("AccountingSupplierParty/Party/Contact/ElectronicMail", s(&seller["contact"]["email"])),
            ("AccountingCustomerParty/Party/EndpointID", "1007654321".into()),
            ("AccountingCustomerParty/Party/PartyTaxScheme/CompanyID", s(&buyer["trn"])),
            ("AccountingCustomerParty/Party/PartyLegalEntity/RegistrationName", s(&buyer["name"])),
            ("PayeeParty/PartyIdentification/ID", s(&d["payee"]["identifier"]["id"])),
            ("PayeeParty/PartyName/Name", s(&d["payee"]["name"])),
            ("PayeeParty/PartyLegalEntity/CompanyID", s(&d["payee"]["legal_registration_id"])),
            ("BuyerCustomerParty/Party/PartyIdentification/ID", s(&d["beneficiary_id"])),
            ("SellerSupplierParty/Party/PartyIdentification/ID", s(&d["principal_id"])),
            ("TaxRepresentativeParty/PartyName/Name", s(&d["tax_representative"]["name"])),
            ("TaxRepresentativeParty/PostalAddress/StreetName", s(&d["tax_representative"]["address"]["street"])),
            ("TaxRepresentativeParty/PartyTaxScheme/CompanyID", s(&d["tax_representative"]["trn"])),
            ("Delivery/ActualDeliveryDate", s(&d["delivery"]["date"])),
            ("Delivery/DeliveryLocation/ID", s(&d["delivery"]["location"]["id"])),
            ("Delivery/DeliveryLocation/Address/StreetName", s(&d["delivery"]["address"]["street"])),
            ("Delivery/DeliveryParty/PartyIdentification/ID", s(&d["delivery"]["party_id"])),
            ("Delivery/DeliveryParty/PartyName/Name", s(&d["delivery"]["party_name"])),
            ("DeliveryTerms/ID", s(&d["delivery"]["incoterms"])),
            ("DeliveryTerms/ID/@schemeID", "Incoterms".into()),
            ("PaymentMeans/PaymentMeansCode", "30".into()),
            ("PaymentMeans/PaymentMeansCode/@name", s(&d["payment_means"][0]["name"])),
            ("PaymentMeans/PaymentID", s(&d["payment_means"][0]["payment_id"])),
            ("PaymentMeans/CardAccount/PrimaryAccountNumberID", s(&d["payment_means"][0]["card"]["number"])),
            ("PaymentMeans/CardAccount/NetworkID", s(&d["payment_means"][0]["card"]["network"])),
            ("PaymentMeans/CardAccount/HolderName", s(&d["payment_means"][0]["card"]["holder"])),
            ("PaymentMeans/PayeeFinancialAccount/ID", s(&d["payment_means"][0]["account"]["id"])),
            ("PaymentMeans/PayeeFinancialAccount/Name", s(&d["payment_means"][0]["account"]["name"])),
            (
                "PaymentMeans/PayeeFinancialAccount/FinancialInstitutionBranch/ID",
                s(&d["payment_means"][0]["account"]["branch"]),
            ),
            ("PaymentMeans/PaymentMandate/ID", s(&d["payment_means"][0]["mandate"]["id"])),
            (
                "PaymentMeans/PaymentMandate/PayerFinancialAccount/ID",
                s(&d["payment_means"][0]["mandate"]["payer_account"]),
            ),
            ("PaymentTerms/Note", s(&d["payment_terms"])),
            ("AllowanceCharge/ChargeIndicator", "false".into()),
            ("AllowanceCharge/AllowanceChargeReasonCode", s(&d["allowances"][0]["reason_code"])),
            ("AllowanceCharge/AllowanceChargeReason", s(&d["charges"][0]["reason"])),
            ("AllowanceCharge/MultiplierFactorNumeric", "1".into()),
            ("AllowanceCharge/Amount", "10.00".into()),
            ("AllowanceCharge/BaseAmount", "2000.00".into()),
            (
                "AllowanceCharge/TaxCategory/TaxExemptionReasonCode",
                s(&d["allowances"][0]["vat"]["exemption_reason_code"]),
            ),
            ("AllowanceCharge/TaxCategory/TaxExemptionReason", s(&d["charges"][0]["vat"]["exemption_reason"])),
            ("TaxExchangeRate/CalculationRate", s(&d["exchange_rate"])),
            ("TaxTotal/TaxAmount", "50.50".into()),
            ("TaxTotal/TaxAmount", "185.46".into()),
            ("TaxTotal/TaxSubtotal/TaxableAmount", "1010.00".into()),
            ("LegalMonetaryTotal/LineExtensionAmount", "1000.00".into()),
            ("LegalMonetaryTotal/AllowanceTotalAmount", "10.00".into()),
            ("LegalMonetaryTotal/ChargeTotalAmount", "20.00".into()),
            ("LegalMonetaryTotal/PrepaidAmount", "0.00".into()),
            ("LegalMonetaryTotal/PayableRoundingAmount", "0.00".into()),
            ("LegalMonetaryTotal/PayableAmount", "1060.50".into()),
            ("InvoiceLine/ID", s(&line["id"])),
            ("InvoiceLine/Note", s(&line["note"])),
            ("InvoiceLine/InvoicedQuantity", "4".into()),
            ("InvoiceLine/InvoicedQuantity/@unitCode", s(&line["unit_code"])),
            ("InvoiceLine/AccountingCost", s(&line["accounting_cost"])),
            ("InvoiceLine/InvoicePeriod/StartDate", s(&line["period"]["start_date"])),
            ("InvoiceLine/InvoicePeriod/EndDate", s(&line["period"]["end_date"])),
            ("InvoiceLine/OrderLineReference/LineID", s(&line["order_line_reference"])),
            ("InvoiceLine/AllowanceCharge/AllowanceChargeReason", s(&line["allowances"][0]["reason"])),
            ("InvoiceLine/AllowanceCharge/AllowanceChargeReasonCode", s(&line["charges"][0]["reason_code"])),
            ("InvoiceLine/AllowanceCharge/BaseAmount", "1000.00".into()),
            ("InvoiceLine/Item/Description", s(&item["description"])),
            ("InvoiceLine/Item/Name", s(&item["name"])),
            ("InvoiceLine/Item/BuyersItemIdentification/ID", s(&item["buyers_id"])),
            ("InvoiceLine/Item/SellersItemIdentification/ID", s(&item["sellers_id"])),
            ("InvoiceLine/Item/StandardItemIdentification/ID", s(&item["standard_id"]["id"])),
            ("InvoiceLine/Item/StandardItemIdentification/ID/@schemeID", "0160".into()),
            ("InvoiceLine/Item/AdditionalItemIdentification/ID", s(&item["service_accounting_code"])),
            ("InvoiceLine/Item/AdditionalItemIdentification/ID/@schemeID", "SAC".into()),
            ("InvoiceLine/Item/OriginCountry/IdentificationCode", s(&item["origin_country"])),
            ("InvoiceLine/Item/CommodityClassification/NatureCode", s(&item["nature_code"])),
            ("InvoiceLine/Item/CommodityClassification/CommodityCode", "S".into()),
            ("InvoiceLine/Item/CommodityClassification/ItemClassificationCode", s(&item["classifications"][0]["code"])),
            ("InvoiceLine/Item/CommodityClassification/ItemClassificationCode/@listID", "HS".into()),
            ("InvoiceLine/Item/CommodityClassification/ItemClassificationCode/@listVersionID", "2022".into()),
            ("InvoiceLine/Item/ClassifiedTaxCategory/ID", "S".into()),
            ("InvoiceLine/Item/ClassifiedTaxCategory/Percent", "5".into()),
            ("InvoiceLine/Item/AdditionalItemProperty/Name", s(&item["properties"][0]["name"])),
            ("InvoiceLine/Item/AdditionalItemProperty/Value", s(&item["properties"][0]["value"])),
            ("InvoiceLine/Item/ItemInstance/LotIdentification/LotNumberID", s(&item["batch_number"])),
            ("InvoiceLine/Price/PriceAmount", "250".into()),
            ("InvoiceLine/Price/BaseQuantity", "1".into()),
            ("InvoiceLine/Price/AllowanceCharge/BaseAmount", "250".into()),
            ("InvoiceLine/ItemPriceExtension/Amount", "3856.13".into()),
            ("InvoiceLine/ItemPriceExtension/TaxTotal/TaxAmount", "183.63".into()),
        ];
        for (path, value) in &rows {
            let found = at(&xml, path);
            assert!(found.contains(value), "{path}: {value:?} not in {found:?}");
        }
        assert!(
            crate::pint::check(crate::pint::CURRENT, &crate::ubl::parse(&p.xml).unwrap().0, &xml)
                .iter()
                .all(|v| v.rule != "asp-ubl")
        );
        // Only the transaction types listed are flagged, in their order.
        let mut flags = d.clone();
        flags["transaction_type"] = json!(["exports", "free_trade_zone", "exports"]);
        let x = super::prepare(flags.to_string().as_bytes(), usize::MAX).unwrap().xml;
        assert!(x.contains("<cbc:ProfileExecutionID>10000001</cbc:ProfileExecutionID>"));
        // Credit notes: their own element order, type code and quantity, the project as a document reference.
        let mut cn = d.clone();
        cn["kind"] = json!("credit_note");
        cn["credit_note_reasons"] = json!(["DL8.61.1.A"]);
        cn.as_object_mut().unwrap().remove("due_date");
        let x = super::prepare(cn.to_string().as_bytes(), usize::MAX).unwrap().xml;
        let xml = Xml::parse(&x).unwrap();
        assert_eq!(at(&xml, "CreditNoteTypeCode"), ["381"]);
        assert_eq!(at(&xml, "DiscrepancyResponse/ResponseCode"), ["DL8.61.1.A"]);
        assert_eq!(at(&xml, "CreditNoteLine/CreditedQuantity"), ["4"]);
        assert!(at(&xml, "AdditionalDocumentReference/DocumentTypeCode").contains(&"50".to_string()));
        assert!(at(&xml, "ProjectReference/ID").is_empty());
        assert!(crate::ubl::parse(&x).is_ok(), "the credit note's element order is the schema's");
        for (kind, self_billing, out_of_scope, code) in [
            ("invoice", true, false, "389"),
            ("invoice", false, true, "480"),
            ("credit_note", true, false, "261"),
            ("credit_note", false, true, "81"),
        ] {
            let mut v = cn.clone();
            v["kind"] = json!(kind);
            v["self_billing"] = json!(self_billing);
            v["out_of_scope"] = json!(out_of_scope);
            if kind == "invoice" {
                v.as_object_mut().unwrap().remove("credit_note_reasons");
            }
            let x = super::prepare(v.to_string().as_bytes(), usize::MAX).unwrap().xml;
            assert!(x.contains(&format!("TypeCode>{code}<")), "{kind} {self_billing} {out_of_scope}");
            assert_eq!(x.contains("selfbilling-1@ae-1"), self_billing);
        }
    }

    #[test]
    fn null_self_billing_and_out_of_scope_default_to_false() {
        let mut d =
            serde_json::from_str::<serde_json::Value>(include_str!("../tests/json/standard-invoice.json")).unwrap();
        d["self_billing"] = json!(null);
        d["out_of_scope"] = json!(null);
        let prepared = super::prepare(d.to_string().as_bytes(), usize::MAX).expect("null boolean flags mean false");
        assert!(prepared.xml.contains("<cbc:InvoiceTypeCode>380</cbc:InvoiceTypeCode>"));
        assert!(!prepared.xml.contains("selfbilling-1@ae-1"));
    }
}
