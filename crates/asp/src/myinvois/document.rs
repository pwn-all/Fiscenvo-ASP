//! A PINT MY document as MyInvois wants it: UBL 2.1 in JSON, document version 1.1, signed; and the validated reference
//! put back into the PINT MY document.
//!
//! The mapping is MDEC's (PINT Specifications FAQ, questions 11 to 20) onto the MyInvois SDK's document structure.
//! Only what the tax authority asks for is submitted; the delivery details and the Incoterms, both optional there, are not.

use std::cell::RefCell;
use std::collections::BTreeMap;

use peppol::cert::Credentials;
use peppol::dsig::{b64, sha256};
use peppol::xml::{Document, NodeId};
use rust_decimal::Decimal;
use serde::Deserialize;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

use crate::ubl::{CAC, CBC, Violation, WS};

/// What a document cannot say and a tax authority wants to know (query parameters of `POST /v1/documents`): MyInvois of
/// a PINT MY one, IRAS of a PINT SG one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Hints {
    /// The exact IRBM type where PINT MY has one code for two: 381 is a credit note (02) or a refund note (04), 389 a
    /// self-billed invoice (11) or debit note (13), 261 a self-billed credit note (12) or refund note (14).
    pub myinvois_type: Option<String>,
    /// What the other party's registration number is: BRN (the default), NRIC, PASSPORT or ARMY.
    pub counterparty_id_type: Option<String>,
    /// `false`: no sale that IRAS wants. The seller applies that filter (IMDA's technical playbook 1.4.3, flow 1A).
    pub iras: Option<bool>,
}

/// MyInvois refuses a larger document.
const MAX_BYTES: usize = 300 * 1024;
const MALAYSIA: UtcOffset = time::macros::offset!(+8);

/// An element of the source document. The structure check has passed, so a local name names one thing.
#[derive(Clone, Copy)]
struct At<'a>(&'a Document, NodeId);

impl<'a> At<'a> {
    fn all(self, path: &str) -> Vec<At<'a>> {
        path.split('/').fold(vec![self], |at, step| {
            at.iter()
                .flat_map(|a| a.0.children(a.1).filter(|c| a.0.el(*c).local == step).map(|c| At(a.0, c)))
                .filter(|a| matches!(a.0.el(a.1).ns.as_deref(), Some(CBC | CAC)))
                .collect()
        })
    }

    fn get(self, path: &str) -> Option<At<'a>> {
        self.all(path).first().copied()
    }

    fn value(self) -> Option<String> {
        Some(self.0.text(self.1).trim_matches(WS).to_string()).filter(|s| !s.is_empty())
    }

    fn text(self, path: &str) -> Option<String> {
        self.get(path)?.value()
    }

    fn attr(self, name: &str) -> &'a str {
        self.0.attr(self.1, None, name).unwrap_or_default()
    }

    fn number(self, path: &str) -> Option<Decimal> {
        crate::ubl::decimal(&self.text(path)?)
    }
}

/// UBL in JSON: an element is an array of objects, its value under `_`, its attributes beside it. Written as text, in
/// the order of the schema: the signature is over these bytes.
type Field = Option<String>;

fn string(v: &str) -> String {
    serde_json::Value::from(v).to_string()
}

fn leaf(name: &str, value: String, attributes: &[(&str, &str)]) -> Field {
    let attributes: String = attributes.iter().map(|(k, v)| format!(",\"{k}\":{}", string(v))).collect();
    Some(format!("\"{name}\":[{{\"_\":{value}{attributes}}}]"))
}

fn text(name: &str, value: Option<String>) -> Field {
    leaf(name, string(&value?), &[])
}

/// Without trailing zeros: a reader that parses the number and writes it again gets the same digest.
fn number(name: &str, value: Decimal, attributes: &[(&str, &str)]) -> Field {
    leaf(name, value.normalize().to_string(), attributes)
}

fn list(name: &str, items: impl IntoIterator<Item = Vec<Field>>) -> Field {
    let items: Vec<String> = items
        .into_iter()
        .map(|fields| fields.into_iter().flatten().collect::<Vec<_>>().join(","))
        .filter(|fields| !fields.is_empty())
        .map(|fields| format!("{{{fields}}}"))
        .collect();
    (!items.is_empty()).then(|| format!("\"{name}\":[{}]", items.join(",")))
}

fn group(name: &str, fields: Vec<Field>) -> Field {
    list(name, [fields])
}

struct Mapping {
    currency: String,
    /// The tax of the lines so far by category and rate: before rounding, and as given (`Mapping::line_tax`).
    taxed: RefCell<BTreeMap<(String, Decimal), (Decimal, Decimal)>>,
    errors: RefCell<Vec<Violation>>,
}

impl Mapping {
    fn bad(&self, rule: &str, message: String) {
        let mut errors = self.errors.borrow_mut();
        if errors.len() < crate::rules::MAX_FINDINGS && !errors.iter().any(|e| e.message == message) {
            errors.push(crate::ubl::fatal(&format!("asp-myinvois-{rule}"), message));
        }
    }

    /// Mandatory in MyInvois, optional in PINT MY.
    fn need<T>(&self, value: Option<T>, what: &str) -> Option<T> {
        if value.is_none() {
            self.bad("missing", format!("MyInvois needs {what}"));
        }
        value
    }

    fn amount(&self, name: &str, value: Option<Decimal>) -> Field {
        number(name, value?, &[("currencyID", &self.currency)])
    }

    fn party(&self, role: &str, p: At<'_>, id_type: &str, own_tin: Option<&str>) -> Vec<Field> {
        let seller = role == "supplier";
        // As BIS 1.5.3 (4.6.2) reads them: VAT is SST, AAL and TTX the tourism tax, every other scheme the TIN.
        let registrations = |wanted: &str| -> Vec<String> {
            let mut all: Vec<String> = vec![];
            for t in p.all("PartyTaxScheme") {
                let is = match t.text("TaxScheme/ID").unwrap_or_default().to_ascii_uppercase().as_str() {
                    "" => continue,
                    "VAT" => "SST",
                    "AAL" | "TTX" => "TTX",
                    _ => "TIN",
                };
                all.extend(t.text("CompanyID").filter(|id| is == wanted && !all.contains(id)));
            }
            all
        };
        let ids = p.all("PartyIdentification/ID");
        let named = ids.iter().find(|i| i.attr("schemeName").eq_ignore_ascii_case("TIN"));
        // Rule ibr-04-my: the supplier's identifier without a scheme is its TIN too.
        let bare = ids.iter().find(|i| seller && i.attr("schemeName").is_empty() && i.attr("schemeID").is_empty());
        let tin = registrations("TIN").into_iter().next().or_else(|| named.or(bare)?.value());
        if let (Some(own), Some(tin)) = (own_tin, &tin)
            && !tin.eq_ignore_ascii_case(own)
        {
            self.bad("tin", format!("the {role}'s TIN {tin} is not the TIN this participant is registered with"));
        }
        let tin = tin.or_else(|| own_tin.map(str::to_string));
        let tin = self.need(
            tin,
            &format!(
                "the {role}'s TIN (PartyTaxScheme with the scheme GST, or PartyIdentification/ID with schemeName TIN)"
            ),
        );
        let id = |scheme: &str, value: Option<String>| {
            vec![leaf("ID", string(&value.unwrap_or_else(|| "NA".into())), &[("schemeID", scheme)])]
        };
        // Sales tax and service tax have a number each.
        let sst = Some(registrations("SST")).filter(|all| !all.is_empty()).map(|all| all.join(";"));
        let mut ids = vec![id("TIN", tin), id(id_type, p.text("PartyLegalEntity/CompanyID")), id("SST", sst)];
        let mut industry = None;
        if seller {
            ids.push(id("TTX", registrations("TTX").into_iter().next()));
            let msic = p.get("IndustryClassificationCode").filter(|c| !c.attr("name").trim().is_empty());
            industry = self
                .need(
                    msic,
                    "the supplier's MSIC code with its description (Party/IndustryClassificationCode and its name)",
                )
                .and_then(|c| {
                    leaf("IndustryClassificationCode", string(&c.value()?), &[("name", c.attr("name").trim())])
                });
        }
        let phone =
            self.need(p.text("Contact/Telephone"), &format!("the {role}'s telephone number (Contact/Telephone)"));
        let name = self.need(p.text("PartyLegalEntity/RegistrationName"), &format!("the {role}'s registered name"));
        vec![
            industry,
            list("PartyIdentification", ids),
            group("PostalAddress", self.address(role, p)),
            group("PartyLegalEntity", vec![text("RegistrationName", name)]),
            group("Contact", vec![text("Telephone", phone), text("ElectronicMail", p.text("Contact/ElectronicMail"))]),
        ]
    }

    fn address(&self, role: &str, p: At<'_>) -> Vec<Field> {
        let Some(a) = self.need(p.get("PostalAddress"), &format!("the {role}'s address")) else { return vec![] };
        let lines = ["StreetName", "AdditionalStreetName", "AddressLine/Line"].map(|l| a.text(l));
        self.need(lines.iter().flatten().next(), &format!("a line of the {role}'s address (StreetName)"));
        let country = a.text("Country/IdentificationCode").unwrap_or_default();
        let state = match country.as_str() {
            "MY" => {
                let given = a.text("CountrySubentity");
                let found = given.as_deref().and_then(state);
                if found.is_none() {
                    let given = given.unwrap_or_default();
                    self.bad("state", format!("the {role}'s CountrySubentity {given:?} is not a Malaysian state (its name or its code 01 to 16)"));
                }
                found
            }
            _ => Some("17"),
        };
        vec![
            text("CityName", self.need(a.text("CityName"), &format!("the {role}'s city"))),
            text("PostalZone", a.text("PostalZone")),
            text("CountrySubentityCode", state.map(str::to_string)),
            list("AddressLine", lines.into_iter().flatten().map(|l| vec![text("Line", Some(l))])),
            group(
                "Country",
                vec![alpha3(&country).and_then(|c| {
                    leaf("IdentificationCode", string(c), &[("listID", "ISO3166-1"), ("listAgencyID", "6")])
                })],
            ),
        ]
    }

    fn category(&self, code: &str, reason: Option<String>) -> Field {
        let reason =
            if code == "E" { self.need(reason, "the reason of the tax exemption (TaxExemptionReason)") } else { None };
        let scheme = leaf("ID", string("OTH"), &[("schemeID", "UN/ECE 5153"), ("schemeAgencyID", "6")]);
        group(
            "TaxCategory",
            vec![
                text("ID", tax_type(code).map(str::to_string)),
                text("TaxExemptionReason", reason),
                group("TaxScheme", vec![scheme]),
            ],
        )
    }

    fn allowances(&self, of: At<'_>, rate: bool) -> Field {
        list(
            "AllowanceCharge",
            of.all("AllowanceCharge").into_iter().map(|a| {
                let charge = matches!(a.text("ChargeIndicator").as_deref(), Some("true" | "1"));
                vec![
                    leaf("ChargeIndicator", charge.to_string(), &[]),
                    text("AllowanceChargeReason", a.text("AllowanceChargeReason")),
                    // A percentage in PINT, a factor in MyInvois.
                    a.number("MultiplierFactorNumeric")
                        .filter(|_| rate)
                        .and_then(|n| number("MultiplierFactorNumeric", n / Decimal::ONE_HUNDRED, &[])),
                    self.amount("Amount", a.number("Amount")),
                ]
            }),
        )
    }

    /// The tax of a line, `stated` or rounded so that the lines of a category and rate add up to what the tax of their sum
    /// is: MyInvois wants the document's tax to be the sum of its lines'. Those that state theirs come first.
    fn line_tax(&self, code: &str, percent: Option<Decimal>, net: Option<Decimal>, stated: Option<Decimal>) -> Decimal {
        let rate = percent.unwrap_or_default();
        let tax = net.unwrap_or_default().checked_mul(rate).unwrap_or_default() / Decimal::ONE_HUNDRED;
        let mut sums = self.taxed.borrow_mut();
        let (exact, given) = sums.entry((code.into(), rate)).or_default();
        // A stated tax that is not this one rounded (its base may be left out) says nothing about the other lines.
        *exact += stated.filter(|s| (s - tax).abs() > Decimal::new(5, 3)).unwrap_or(tax);
        let tax = stated.unwrap_or_else(|| match cents(*exact) - *given {
            // A free line has none, and stated cents may be rounded up more than this line has.
            rest if tax.is_zero() || rest.is_sign_negative() != tax.is_sign_negative() => Decimal::ZERO,
            rest => rest,
        });
        *given += tax;
        tax
    }

    /// The taxes a line states. One in the accounting currency may stand beside it, or alone.
    fn stated<'a>(&self, l: At<'a>) -> Vec<At<'a>> {
        let mut totals = l.all("TaxTotal");
        totals.retain(|t| t.get("TaxAmount").is_none_or(|a| a.attr("currencyID") == self.currency));
        totals
    }

    fn line(&self, l: At<'_>, exemption: &Option<String>) -> Vec<Field> {
        let id = l.text("ID").unwrap_or_default();
        let quantity = l.get("InvoicedQuantity").or(l.get("CreditedQuantity"));
        let units = quantity.and_then(|q| crate::ubl::decimal(&q.value()?)).unwrap_or(Decimal::ONE);
        let net = l.number("LineExtensionAmount");
        // MyInvois has no base quantity: the price of one unit.
        let base = l.number("Price/BaseQuantity").filter(|b| !b.is_zero()).unwrap_or(Decimal::ONE);
        let given = l.number("Price/PriceAmount");
        let price = given.and_then(|p| p.checked_div(base)).map(|p| p.round_dp(10));
        // The document's own subtotal, unless it is in another currency (the rules let that pass).
        let subtotal = l
            .get("ItemPriceExtension/Amount")
            .filter(|a| a.attr("currencyID") == self.currency)
            .and_then(|a| crate::ubl::decimal(&a.value()?))
            .or_else(|| Some(cents(given?.checked_mul(units)?.checked_div(base)?)))
            .or_else(|| price?.checked_mul(units).map(cents));
        let categories = l.all("Item/ClassifiedTaxCategory");
        // The line's own reason of an exemption (its first category of the code), before the document's.
        let mut own = BTreeMap::new();
        for c in &categories {
            if let Some(code) = c.text("ID") {
                own.entry(code).or_insert_with(|| c.text("TaxExemptionReason"));
            }
        }
        let exempted = |code: &str| own.get(code).cloned().flatten().or_else(|| exemption.clone());
        let totals = self.stated(l);
        let by_unit = || {
            let what = format!("the tourism tax of line {id} by unit (its TaxTotal/TaxSubtotal with PerUnitAmount)");
            self.bad("missing", format!("MyInvois needs {what}"));
        };
        let mut taxes: Vec<(Decimal, Vec<Field>)> = (totals.iter().flat_map(|t| t.all("TaxSubtotal")))
            .map(|s| {
                let code = s.text("TaxCategory/ID").unwrap_or_default();
                let tax = s.number("TaxAmount").unwrap_or_default();
                self.line_tax(&code, s.number("TaxCategory/Percent"), s.number("TaxableAmount"), Some(tax));
                let rates = [s.number("TaxCategory/Percent"), s.number("PerUnitAmount")];
                if code == "TTX" && rates.iter().flatten().all(|r| r.is_zero()) {
                    by_unit();
                }
                let reason = s.text("TaxCategory/TaxExemptionReason").or_else(|| exempted(&code));
                let unit_code = quantity.map(|q| q.attr("unitCode")).unwrap_or_default();
                let unit = match (s.get("BaseUnitMeasure"), s.number("PerUnitAmount").filter(|p| !p.is_zero())) {
                    (Some(u), _) => u.value().and_then(|v| crate::ubl::decimal(&v)).map(|n| (n, u.attr("unitCode"))),
                    // The number of units is optional in PINT MY and follows from the two amounts.
                    (None, Some(per_unit)) => {
                        let n = tax.checked_div(per_unit).filter(|n| n.fract().is_zero());
                        self.need(n, &format!("the number of units that the tax of line {id} is for (BaseUnitMeasure)"))
                            .map(|n| (n, if n == units { unit_code } else { "C62" }))
                    }
                    (None, None) => None,
                };
                (
                    tax,
                    vec![
                        self.amount("TaxableAmount", s.number("TaxableAmount")),
                        self.amount("TaxAmount", Some(tax)),
                        s.number("TaxCategory/Percent").and_then(|p| number("Percent", p, &[])),
                        unit.and_then(|(n, code)| number("BaseUnitMeasure", n, &[("unitCode", code)])),
                        self.amount("PerUnitAmount", s.number("PerUnitAmount")),
                        self.category(&code, reason),
                    ],
                )
            })
            .collect();
        if taxes.is_empty() {
            // The breakdown of a line is optional in PINT MY: from its category and rate, and its tax where it states one.
            let code = l.text("Item/ClassifiedTaxCategory/ID").unwrap_or_default();
            let percent = l.number("Item/ClassifiedTaxCategory/Percent");
            let stated = totals.iter().find_map(|t| t.number("TaxAmount"));
            if categories.len() > 1 {
                let what =
                    format!("the tax of line {id} by category (its TaxTotal/TaxSubtotal), as it has more than one");
                self.bad("missing", format!("MyInvois needs {what}"));
            } else if code == "TTX" && percent.is_none_or(|p| p.is_zero()) {
                by_unit();
            }
            let tax = self.line_tax(&code, percent, net, stated);
            taxes.push((
                tax,
                vec![
                    self.amount("TaxableAmount", net),
                    self.amount("TaxAmount", Some(tax)),
                    percent.and_then(|p| number("Percent", p, &[])),
                    self.category(&code, exempted(&code)),
                ],
            ));
        }
        let classes: Vec<(String, &str)> = l
            .all("Item/CommodityClassification/ItemClassificationCode")
            .into_iter()
            .filter_map(|c| {
                let list = match c.attr("listID") {
                    "CG" => "CLASS",
                    "HS" => "PTC",
                    _ => return None,
                };
                Some((c.value()?, list))
            })
            .collect();
        self.need(
            classes.iter().find(|c| c.1 == "CLASS"),
            &format!("the classification of line {id} (ItemClassificationCode with listID CG)"),
        );
        vec![
            text("ID", Some(id)),
            quantity.and_then(|q| number("InvoicedQuantity", units, &[("unitCode", q.attr("unitCode"))])),
            self.amount("LineExtensionAmount", net),
            self.allowances(l, true),
            group(
                "TaxTotal",
                vec![
                    self.amount("TaxAmount", Some(taxes.iter().map(|t| t.0).sum())),
                    list("TaxSubtotal", taxes.into_iter().map(|t| t.1)),
                ],
            ),
            group(
                "Item",
                vec![
                    text("Description", l.text("Item/Description").or_else(|| l.text("Item/Name"))),
                    group(
                        "OriginCountry",
                        vec![text(
                            "IdentificationCode",
                            l.text("Item/OriginCountry/IdentificationCode")
                                .and_then(|c| alpha3(&c))
                                .map(str::to_string),
                        )],
                    ),
                    list(
                        "CommodityClassification",
                        classes.iter().map(|(code, list)| {
                            vec![leaf("ItemClassificationCode", string(code), &[("listID", list)])]
                        }),
                    ),
                ],
            ),
            group("Price", vec![self.amount("PriceAmount", price)]),
            group("ItemPriceExtension", vec![self.amount("Amount", subtotal)]),
        ]
    }
}

fn cents(v: Decimal) -> Decimal {
    v.round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
}

/// The unsigned MyInvois document of a valid PINT MY document sent for the taxpayer `tax_id` (`TIN` or `TIN:ROB`), or what
/// it lacks. `now` stands in for an issue time the document does not have.
pub fn build(xml: &str, tax_id: &str, hints: &Hints, now: OffsetDateTime) -> Result<String, Vec<Violation>> {
    let unreadable = |e: peppol::xml::XmlError| vec![Violation { rule: "xml".into(), severity: "fatal", message: e.0 }];
    let source = Document::parse(xml).map_err(unreadable)?;
    let d = At(&source, source.root);
    let m = Mapping {
        currency: d.text("DocumentCurrencyCode").unwrap_or_default(),
        taxed: Default::default(),
        errors: Default::default(),
    };

    // Far above any invoice, far below where sums of a document overflow. UBL's own fields only: an extension may give the
    // attribute to anything.
    let measured = |n: &NodeId| {
        source.element(*n).is_some_and(|e| e.ns.as_deref() == Some(CBC))
            && ["currencyID", "unitCode"].iter().any(|a| source.attr(*n, None, a).is_some())
    };
    for n in (0..source.nodes.len()).filter(measured) {
        if crate::ubl::decimal(&source.text(n)).is_none_or(|v| v.abs() >= Decimal::from(10_000_000_000_000_000_u64)) {
            m.bad("number", format!("{} is a number too long for MyInvois", source.el(n).local));
        }
    }

    let code = d.text("InvoiceTypeCode").or_else(|| d.text("CreditNoteTypeCode")).unwrap_or_default();
    let types: &[&str] = match code.as_str() {
        "380" => &["01"],
        "381" => &["02", "04"],
        "383" => &["03"],
        "389" => &["11", "13"],
        "261" => &["12", "14"],
        _ => &[],
    };
    let kind = match (&hints.myinvois_type, types.first()) {
        (Some(asked), Some(_)) if types.contains(&asked.as_str()) => asked.as_str(),
        (None, Some(usual)) => usual,
        _ => {
            m.bad(
                "type",
                format!(
                    "a document of type {code} is not a MyInvois document of type {}",
                    hints.myinvois_type.as_deref().unwrap_or("01 to 14")
                ),
            );
            ""
        }
    };
    let id_type = match hints.counterparty_id_type.as_deref().unwrap_or("BRN") {
        t @ ("BRN" | "NRIC" | "PASSPORT" | "ARMY") => t,
        t => {
            m.bad("type", format!("counterparty_id_type is BRN, NRIC, PASSPORT or ARMY, not {t:?}"));
            "BRN"
        }
    };
    if d.all("AdditionalDocumentReference/DocumentTypeCode").iter().any(|c| c.value().as_deref() == Some("938")) {
        m.bad("reference", "the document already carries a MyInvois reference (document type code 938): this service submits it and adds its own".into());
    }

    let self_billed = matches!(kind, "11" | "12" | "13" | "14");
    let own_tin = tax_id.split(':').next();
    let [supplier, customer] = [
        ("supplier", "AccountingSupplierParty/Party", !self_billed),
        ("buyer", "AccountingCustomerParty/Party", self_billed),
    ]
    .map(|(role, path, own)| {
        let (id_type, tin) = if own { ("BRN", own_tin) } else { (id_type, None) };
        d.get(path).map(|p| m.party(role, p, id_type, tin)).unwrap_or_default()
    });
    let references = d.all("AdditionalDocumentReference");
    let reference = |types: &[&str]| -> Vec<String> {
        references
            .iter()
            .filter(|r| {
                ["DocumentType", "DocumentTypeCode"]
                    .iter()
                    .any(|t| r.text(t).is_some_and(|t| types.contains(&t.as_str())))
            })
            .filter_map(|r| r.text("ID"))
            .collect()
    };
    let typed = |id: String, kind: &str, description: Option<String>| {
        vec![text("ID", Some(id)), text("DocumentType", Some(kind.into())), text("DocumentDescription", description)]
    };
    let papers = (reference(&["914", "CustomsImportForm"]).into_iter().map(|id| typed(id, "CustomsImportForm", None)))
        .chain(
            reference(&["FreeTradeAgreement"])
                .into_iter()
                .map(|id| typed("FTA".into(), "FreeTradeAgreement", Some(id))),
        )
        .chain(reference(&["K2"]).into_iter().map(|id| typed(id, "K2", None)));
    let exporter = reference(&["CertEx"])
        .pop()
        .and_then(|id| leaf("AdditionalAccountID", string(&id), &[("schemeAgencyName", "CertEX")]));

    // An adjustment names the invoice it adjusts by the number and the MyInvois UUID of that invoice.
    let mut originals = vec![];
    if !matches!(kind, "01" | "11") {
        originals = d
            .all("BillingReference/InvoiceDocumentReference")
            .into_iter()
            .map(|r| {
                let uuid = m.need(
                    r.text("UUID"),
                    "the MyInvois UUID of the original invoice (BillingReference/InvoiceDocumentReference/UUID)",
                );
                vec![group("InvoiceDocumentReference", vec![text("ID", r.text("ID")), text("UUID", uuid)])]
            })
            .collect();
        m.need(
            originals.first(),
            "the invoice that is adjusted (BillingReference/InvoiceDocumentReference with its ID and MyInvois UUID)",
        );
    }

    let exchange = (m.currency != "MYR")
        .then(|| {
            let rate = d
                .all("TaxExchangeRate")
                .into_iter()
                .find(|r| {
                    r.text("TargetCurrencyCode").as_deref() == Some("MYR")
                        && r.text("SourceCurrencyCode").as_ref() == Some(&m.currency)
                })
                .and_then(|r| r.number("CalculationRate"));
            let rate = m.need(rate, &format!("the exchange rate from {} to MYR (TaxExchangeRate)", m.currency))?;
            group(
                "TaxExchangeRate",
                vec![
                    text("SourceCurrencyCode", Some(m.currency.clone())),
                    text("TargetCurrencyCode", Some("MYR".into())),
                    number("CalculationRate", rate, &[]),
                ],
            )
        })
        .flatten();

    // TaxCurrencyCode is left out: with it MyInvois wants every tax amount in that currency (DC501), and PINT MY has the
    // breakdown in the document's.
    let tax =
        d.all("TaxTotal").into_iter().find(|t| t.get("TaxAmount").is_some_and(|a| a.attr("currencyID") == m.currency));
    let mut taxes: Vec<(String, Decimal, Decimal, Option<String>)> = vec![];
    for s in tax.map(|t| t.all("TaxSubtotal")).unwrap_or_default() {
        let code = s.text("TaxCategory/ID").unwrap_or_default();
        let (taxable, amount) =
            (s.number("TaxableAmount").unwrap_or_default(), s.number("TaxAmount").unwrap_or_default());
        let reason = s.text("TaxCategory/TaxExemptionReason");
        // One total for each type of tax, whatever the rates.
        match taxes.iter_mut().find(|t| t.0 == code) {
            Some(t) => *t = (code, t.1 + taxable, t.2 + amount, t.3.take().or(reason)),
            None => taxes.push((code, taxable, amount, reason)),
        }
    }
    let exemption = taxes.iter().find(|t| t.0 == "E").and_then(|t| t.3.clone());

    let total = |name: &str| m.amount(name, d.number(&format!("LegalMonetaryTotal/{name}")));
    // MyInvois has one prepayment and takes it off the total: of several only the sum.
    let prepayments = d.all("PrepaidPayment");
    let prepaid = prepayments.first().filter(|_| prepayments.len() == 1);
    let paid = d.number("LegalMonetaryTotal/PrepaidAmount").or_else(|| {
        let amounts: Vec<Decimal> = prepayments.iter().filter_map(|p| p.number("PaidAmount")).collect();
        (!amounts.is_empty()).then(|| amounts.iter().sum())
    });
    let payment = d.get("PaymentMeans");
    let lines: Vec<At<'_>> = d.all("InvoiceLine").into_iter().chain(d.all("CreditNoteLine")).collect();
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by_key(|n| m.stated(lines[*n]).is_empty());
    let mut lines: Vec<(usize, Vec<Field>)> = order.iter().map(|n| (*n, m.line(lines[*n], &exemption))).collect();
    lines.sort_by_key(|l| l.0);
    let lines: Vec<Vec<Field>> = lines.into_iter().map(|l| l.1).collect();
    let day = d.text("IssueDate").unwrap_or_default();
    // Today in Malaysia is still to come in UTC (`issued`); a later day MyInvois refuses, and we do not move it to today.
    if parsed(&day).is_some_and(|day| day > now.to_offset(MALAYSIA).date()) {
        m.bad(
            "future",
            format!("MyInvois takes no document of a day to come (IssueDate {day}): submit it on that day"),
        );
    }
    let (date, time) = issued(&day, d.text("IssueTime").as_deref(), now);
    let invoice = vec![
        text("ID", d.text("ID")),
        text("IssueDate", Some(date)),
        text("IssueTime", Some(time)),
        leaf("InvoiceTypeCode", string(kind), &[("listVersionID", "1.1")]),
        text("DocumentCurrencyCode", Some(m.currency.clone())),
        d.get("InvoicePeriod").and_then(|p| {
            group("InvoicePeriod", ["StartDate", "EndDate", "Description"].iter().map(|f| text(f, p.text(f))).collect())
        }),
        list("BillingReference", originals),
        list("AdditionalDocumentReference", papers),
        group("AccountingSupplierParty", vec![exporter, group("Party", supplier)]),
        group("AccountingCustomerParty", vec![group("Party", customer)]),
        payment.and_then(|p| {
            group(
                "PaymentMeans",
                vec![
                    text(
                        "PaymentMeansCode",
                        p.get("PaymentMeansCode").and_then(|c| Some(payment_mode(&c.value()?, c.attr("name")).into())),
                    ),
                    group("PayeeFinancialAccount", vec![text("ID", p.text("PayeeFinancialAccount/ID"))]),
                ],
            )
        }),
        group("PaymentTerms", vec![text("Note", d.text("PaymentTerms/Note"))]),
        group(
            "PrepaidPayment",
            vec![
                text("ID", prepaid.and_then(|p| p.text("ID"))),
                m.amount("PaidAmount", paid.filter(|a| prepaid.is_some() || !a.is_zero())),
                text("PaidDate", prepaid.and_then(|p| p.text("PaidDate").or_else(|| p.text("ReceivedDate")))),
            ],
        ),
        m.allowances(d, false),
        exchange,
        group(
            "TaxTotal",
            vec![
                m.amount("TaxAmount", tax.and_then(|t| t.number("TaxAmount"))),
                list(
                    "TaxSubtotal",
                    taxes.into_iter().map(|(code, taxable, amount, reason)| {
                        vec![
                            m.amount("TaxableAmount", Some(taxable)),
                            m.amount("TaxAmount", Some(amount)),
                            m.category(&code, reason),
                        ]
                    }),
                ),
            ],
        ),
        group(
            "LegalMonetaryTotal",
            [
                "LineExtensionAmount",
                "TaxExclusiveAmount",
                "TaxInclusiveAmount",
                "AllowanceTotalAmount",
                "ChargeTotalAmount",
                "PayableRoundingAmount",
                "PayableAmount",
            ]
            .iter()
            .map(|t| total(t))
            .collect(),
        ),
        list("InvoiceLine", lines),
    ];
    let ns = "urn:oasis:names:specification:ubl:schema:xsd";
    let json = format!(
        "{{\"_D\":\"{ns}:Invoice-2\",\"_A\":\"{ns}:CommonAggregateComponents-2\",\"_B\":\"{ns}:CommonBasicComponents-2\",{}}}",
        group("Invoice", invoice).unwrap_or_default()
    );
    // Room for the signature: the certificate twice encoded and the fixed text.
    if json.len() > MAX_BYTES - 16 * 1024 {
        m.bad(
            "size",
            format!(
                "the document is too large for MyInvois ({} bytes; at most {} KB signed)",
                json.len(),
                MAX_BYTES / 1024
            ),
        );
    }
    let errors = m.errors.into_inner();
    if errors.is_empty() { Ok(json) } else { Err(errors) }
}

/// The signature of document version 1.1 as the SDK's JSON recipe makes it: over the bytes of the unsigned document, not
/// over SignedInfo as XML-DSig would.
pub fn sign(json: &str, by: &Credentials, at: OffsetDateTime) -> String {
    const SHA256: &str = "http://www.w3.org/2001/04/xmlenc#sha256";
    const XADES: &str = "urn:oasis:names:specification:ubl:dsig:enveloped:xades";
    let method = |name: &str, algorithm: &str| leaf(name, string(""), &[("Algorithm", algorithm)]);
    let digest = |bytes: &[u8]| vec![method("DigestMethod", SHA256), text("DigestValue", Some(b64(&sha256(bytes))))];
    let time =
        at.to_offset(UtcOffset::UTC).format(format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z"));
    let issuer = by.cert.issuer_spaced();
    let serial =
        || vec![text("X509IssuerName", Some(issuer.clone())), text("X509SerialNumber", Some(by.cert.serial_decimal()))];
    let properties = group(
        "SignedSignatureProperties",
        vec![
            text("SigningTime", time.ok()),
            group(
                "SigningCertificate",
                vec![group("Cert", vec![group("CertDigest", digest(&by.cert.der)), group("IssuerSerial", serial())])],
            ),
        ],
    );
    let qualifying = format!(
        "\"Target\":\"signature\",\"SignedProperties\":[{{\"Id\":\"id-xades-signed-props\",{}}}]",
        properties.unwrap_or_default()
    );
    let reference = |kind: &str, uri: &str, bytes: &[u8]| {
        let mut fields = vec![Some(format!("\"Type\":{},\"URI\":{}", string(kind), string(uri)))];
        fields.extend(digest(bytes));
        fields
    };
    let signature = format!(
        "\"Id\":\"signature\",{}",
        [
            group("Object", vec![group("QualifyingProperties", vec![Some(qualifying.clone())])]),
            group(
                "KeyInfo",
                vec![group(
                    "X509Data",
                    vec![
                        text("X509Certificate", Some(by.cert.base64())),
                        // The issuer, as in the SDK's samples.
                        text("X509SubjectName", Some(issuer.clone())),
                        group("X509IssuerSerial", serial()),
                    ]
                )]
            ),
            text("SignatureValue", Some(b64(&peppol::dsig::sign(json, &by.key)))),
            group(
                "SignedInfo",
                vec![
                    method("SignatureMethod", peppol::dsig::RSA_SHA256),
                    list(
                        "Reference",
                        [
                            reference(
                                "http://uri.etsi.org/01903/v1.3.2#SignedProperties",
                                "#id-xades-signed-props",
                                format!("{{{qualifying}}}").as_bytes()
                            ),
                            reference("", "", json.as_bytes()),
                        ]
                    ),
                ]
            ),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(",")
    );
    let id = |id: &str| string(&format!("urn:oasis:names:specification:ubl:signature:{id}"));
    let extension = group(
        "UBLExtensions",
        vec![group(
            "UBLExtension",
            vec![
                text("ExtensionURI", Some(XADES.into())),
                group(
                    "ExtensionContent",
                    vec![group(
                        "UBLDocumentSignatures",
                        vec![group(
                            "SignatureInformation",
                            vec![
                                leaf("ID", id("1"), &[]),
                                leaf("ReferencedSignatureID", id("Invoice"), &[]),
                                Some(format!("\"Signature\":[{{{signature}}}]")),
                            ],
                        )],
                    )],
                ),
            ],
        )],
    );
    let closing = group("Signature", vec![leaf("ID", id("Invoice"), &[]), text("SignatureMethod", Some(XADES.into()))]);
    let open = json.strip_suffix("}]}").unwrap_or(json);
    format!("{open},{},{}}}]}}", extension.unwrap_or_default(), closing.unwrap_or_default())
}

/// The PINT MY document with the reference of its validation (BTMY-001 to 004), where the schema has it: before the first
/// element that follows the additional document references.
pub fn enrich(xml: &str, uuid: &str, link: &str, validated: OffsetDateTime) -> Result<String, String> {
    let doc = Document::parse(xml).map_err(|e| e.0)?;
    let later: &[&str] = if doc.el(doc.root).local == "CreditNote" {
        &["StatementDocumentReference", "OriginatorDocumentReference", "Signature", "AccountingSupplierParty"]
    } else {
        &["ProjectReference", "Signature", "AccountingSupplierParty"]
    };
    let next = doc
        .children(doc.root)
        .find(|c| later.contains(&doc.el(*c).local.as_str()))
        .ok_or("no supplier in the document")?;
    let at = validated.to_offset(UtcOffset::UTC);
    let date = at.format(format_description!("[year]-[month]-[day]")).map_err(|e| e.to_string())?;
    let time = at.format(format_description!("[hour]:[minute]:[second]Z")).map_err(|e| e.to_string())?;
    let reference = format!(
        "<cac:AdditionalDocumentReference xmlns:cac=\"{CAC}\" xmlns:cbc=\"{CBC}\"><cbc:ID>{uuid}</cbc:ID><cbc:DocumentTypeCode>938</cbc:DocumentTypeCode>\
         <cac:Attachment><cac:ExternalReference><cbc:URI>{}</cbc:URI></cac:ExternalReference></cac:Attachment>\
         <cac:ResultOfVerification><cbc:ValidationDate>{date}</cbc:ValidationDate><cbc:ValidationTime>{time}</cbc:ValidationTime></cac:ResultOfVerification>\
         </cac:AdditionalDocumentReference>",
        peppol::xml::esc(link)
    );
    Ok(doc.insert_before(next, &reference))
}

fn parsed(date: &str) -> Option<time::Date> {
    time::Date::parse(date.get(..10).unwrap_or(date), format_description!("[year]-[month]-[day]")).ok()
}

/// The issue date and time in UTC. The date and time of a PINT MY document are the seller's, in Malaysia, unless they name
/// their offset; without a time the document counts as issued when its day began in UTC, or now when that is still to come.
fn issued(date: &str, time: Option<&str>, now: OffsetDateTime) -> (String, String) {
    let day = parsed(date).unwrap_or(now.date());
    let at = time.and_then(|t| {
        let clock = time::Time::parse(t.get(..8)?, format_description!("[hour]:[minute]:[second]")).ok()?;
        let zone = match t.find(['Z', '+', '-']).map(|i| &t[i..]) {
            None => MALAYSIA,
            Some("Z") => UtcOffset::UTC,
            Some(z) => UtcOffset::parse(z, format_description!("[offset_hour sign:mandatory]:[offset_minute]")).ok()?,
        };
        Some(day.with_time(clock).assume_offset(zone).to_offset(UtcOffset::UTC))
    });
    let at = at.unwrap_or_else(|| day.midnight().assume_utc().min(now)).to_offset(UtcOffset::UTC);
    (
        at.format(format_description!("[year]-[month]-[day]")).unwrap_or_default(),
        at.format(format_description!("[hour]:[minute]:[second]Z")).unwrap_or_default(),
    )
}

/// IRBM's tax types for the categories of PINT MY.
fn tax_type(category: &str) -> Option<&'static str> {
    Some(match category {
        "SA" => "01",
        "SE" => "02",
        "TTX" => "03",
        "HVG" => "04",
        "LVG" => "05",
        "O" => "06",
        "E" => "E",
        _ => return None,
    })
}

/// IRBM's payment modes for the codes of UNCL4461; `zzz` is told by its name (FAQ question 14).
fn payment_mode(code: &str, name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    match code {
        "10" => "01",
        "20" => "02",
        "30" | "42" | "45" | "58" => "03",
        "54" => "04",
        "55" => "05",
        _ if name.contains("wallet") => "06",
        _ if name.contains("digital bank") => "07",
        _ => "08",
    }
}

/// The code of a Malaysian state from its name or its code.
fn state(given: &str) -> Option<&'static str> {
    #[rustfmt::skip]
    const STATES: [(&str, &str); 18] = [
        ("01", "johor"), ("02", "kedah"), ("03", "kelantan"), ("04", "melaka"), ("04", "malacca"), ("05", "negerisembilan"),
        ("06", "pahang"), ("07", "pulaupinang"), ("07", "penang"), ("08", "perak"), ("09", "perlis"), ("10", "selangor"),
        ("11", "terengganu"), ("12", "sabah"), ("13", "sarawak"), ("14", "kualalumpur"), ("15", "labuan"), ("16", "putrajaya"),
    ];
    let name: String = given.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
    let name = name.strip_prefix("wilayahpersekutuan").or(name.strip_prefix("wp")).unwrap_or(&name);
    STATES.iter().find(|(code, state)| *code == name || *state == name).map(|s| s.0)
}

/// ISO 3166-1 alpha-3 of an alpha-2 code.
fn alpha3(code: &str) -> Option<&'static str> {
    const CODES: &str = "ADAND AEARE AFAFG AGATG AIAIA ALALB AMARM AOAGO AQATA ARARG ASASM ATAUT AUAUS AWABW AXALA AZAZE BABIH BBBRB \
         BDBGD BEBEL BFBFA BGBGR BHBHR BIBDI BJBEN BLBLM BMBMU BNBRN BOBOL BQBES BRBRA BSBHS BTBTN BVBVT BWBWA BYBLR \
         BZBLZ CACAN CCCCK CDCOD CFCAF CGCOG CHCHE CICIV CKCOK CLCHL CMCMR CNCHN COCOL CRCRI CUCUB CVCPV CWCUW CXCXR \
         CYCYP CZCZE DEDEU DJDJI DKDNK DMDMA DODOM DZDZA ECECU EEEST EGEGY EHESH ERERI ESESP ETETH FIFIN FJFJI FKFLK \
         FMFSM FOFRO FRFRA GAGAB GBGBR GDGRD GEGEO GFGUF GGGGY GHGHA GIGIB GLGRL GMGMB GNGIN GPGLP GQGNQ GRGRC GSSGS \
         GTGTM GUGUM GWGNB GYGUY HKHKG HMHMD HNHND HRHRV HTHTI HUHUN IDIDN IEIRL ILISR IMIMN ININD IOIOT IQIRQ IRIRN \
         ISISL ITITA JEJEY JMJAM JOJOR JPJPN KEKEN KGKGZ KHKHM KIKIR KMCOM KNKNA KPPRK KRKOR KWKWT KYCYM KZKAZ LALAO \
         LBLBN LCLCA LILIE LKLKA LRLBR LSLSO LTLTU LULUX LVLVA LYLBY MAMAR MCMCO MDMDA MEMNE MFMAF MGMDG MHMHL MKMKD \
         MLMLI MMMMR MNMNG MOMAC MPMNP MQMTQ MRMRT MSMSR MTMLT MUMUS MVMDV MWMWI MXMEX MYMYS MZMOZ NANAM NCNCL NENER \
         NFNFK NGNGA NINIC NLNLD NONOR NPNPL NRNRU NUNIU NZNZL OMOMN PAPAN PEPER PFPYF PGPNG PHPHL PKPAK PLPOL PMSPM \
         PNPCN PRPRI PSPSE PTPRT PWPLW PYPRY QAQAT REREU ROROU RSSRB RURUS RWRWA SASAU SBSLB SCSYC SDSDN SESWE SGSGP \
         SHSHN SISVN SJSJM SKSVK SLSLE SMSMR SNSEN SOSOM SRSUR SSSSD STSTP SVSLV SXSXM SYSYR SZSWZ TCTCA TDTCD TFATF \
         TGTGO THTHA TJTJK TKTKL TLTLS TMTKM TNTUN TOTON TRTUR TTTTO TVTUV TWTWN TZTZA UAUKR UGUGA UMUMI USUSA UYURY \
         UZUZB VAVAT VCVCT VEVEN VGVGB VIVIR VNVNM VUVUT WFWLF WSWSM YEYEM YTMYT ZAZAF ZMZMB ZWZWE";
    let code = match code {
        "XI" => "GB",
        "1A" => return Some("XKX"),
        code => code,
    };
    CODES.split(' ').find(|c| c.starts_with(code) && code.len() == 2).map(|c| &c[2..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_times_are_told_as_myinvois_lists_them() {
        let types = ["SA", "SE", "TTX", "HVG", "LVG", "O", "E", "S"].map(tax_type);
        assert_eq!(types, ["01", "02", "03", "04", "05", "06", "E", ""].map(|t| (!t.is_empty()).then_some(t)));
        for (code, name, mode) in [
            ("10", "", "01"),
            ("20", "", "02"),
            ("30", "", "03"),
            ("58", "", "03"),
            ("54", "", "04"),
            ("55", "", "05"),
            ("ZZZ", "e-Wallet", "06"),
            ("ZZZ", "Digital Bank", "07"),
            ("ZZZ", "barter", "08"),
        ] {
            assert_eq!(payment_mode(code, name), mode, "{code} {name}");
        }
        let now = time::macros::datetime!(2026-12-15 08:09:10 UTC);
        for (day, clock, expected) in [
            ("2026-12-15", Some("07:30:00"), ("2026-12-14", "23:30:00Z")),
            ("2026-12-15", Some("07:30:00Z"), ("2026-12-15", "07:30:00Z")),
            ("2026-12-15", Some("07:30:00-02:30"), ("2026-12-15", "10:00:00Z")),
            ("2026-12-15", None, ("2026-12-15", "00:00:00Z")),
            ("2026-12-16", None, ("2026-12-15", "08:09:10Z")),
        ] {
            let (date, time) = issued(day, clock, now);
            assert_eq!((&*date, &*time), expected, "{day} {clock:?}");
        }
    }
}
