//! JSON → UBL 2.1, deterministic: the same JSON always gives the same bytes. Element order is the UBL 2.1 schema's,
//! which differs between Invoice and CreditNote in a few places (marked below). A field that the document's
//! specification does not have never gets here (`en16931::foreign`), so most are written wherever they are given.
use std::fmt::Write as _;

use peppol::xml::{esc, esc_attr};
use rust_decimal::Decimal as D;

use super::calc::{Computed, fixed2};
use super::en16931;
use super::model::{Address, Category, Document, Identifier, Kind, Party, Text, Vat};
use crate::ubl::{CAC, CBC, CREDIT_NOTE_NS, INVOICE_NS};

struct W {
    out: String,
    depth: usize,
    /// Past it nothing more is written (`ubl` answers with the size so far): an array of many small values that
    /// each become a large element stops costing memory at the limit, not at the end of the array.
    limit: usize,
}

impl W {
    fn full(&self) -> bool {
        self.out.len() > self.limit
    }

    fn indent(&mut self) {
        for _ in 0..self.depth {
            self.out.push_str("  ");
        }
    }

    fn open(&mut self, tag: &str) {
        if !self.full() {
            self.indent();
            let _ = writeln!(self.out, "<{tag}>");
        }
        self.depth += 1;
    }

    fn close(&mut self, tag: &str) {
        self.depth -= 1;
        if !self.full() {
            self.indent();
            let _ = writeln!(self.out, "</{tag}>");
        }
    }

    fn leaf_with(&mut self, tag: &str, attrs: &[(&str, Option<&str>)], value: &str) {
        if self.full() {
            return;
        }
        self.indent();
        let _ = write!(self.out, "<{tag}");
        for (name, v) in attrs {
            if let Some(v) = v {
                let _ = write!(self.out, " {name}=\"{}\"", esc_attr(v));
            }
        }
        let _ = writeln!(self.out, ">{}</{tag}>", esc(value));
    }

    fn leaf(&mut self, tag: &str, value: &str) {
        self.leaf_with(tag, &[], value);
    }

    fn opt(&mut self, tag: &str, value: Option<&Text>) {
        if let Some(v) = value {
            self.leaf(tag, v.as_str());
        }
    }

    fn amount(&mut self, tag: &str, currency: &str, v: D) {
        self.leaf_with(tag, &[("currencyID", Some(currency))], &fixed2(v));
    }

    /// `<group><field>value</field></group>`, a common UBL shape.
    fn wrapped(&mut self, group: &str, field: &str, value: Option<&Text>) {
        if let Some(v) = value {
            self.open(group);
            self.leaf(field, v.as_str());
            self.close(group);
        }
    }

    fn identifier(&mut self, tag: &str, id: &Identifier) {
        self.leaf_with(tag, &[("schemeID", id.scheme.as_ref().map(Text::as_str))], id.id.as_str());
    }
}

/// A decimal as written for quantities, prices and rates: no trailing zeros.
fn num(d: D) -> String {
    d.normalize().to_string()
}

/// The UBL type code: the one given (EN 16931), else tax invoice 380, self-billed 389, out of scope 480; credit note
/// 381, 261, 81.
pub fn type_code(doc: &Document) -> &str {
    if let Some(code) = &doc.type_code {
        return code.as_str();
    }
    match (doc.kind, doc.self_billing, doc.out_of_scope) {
        (Kind::Invoice, _, true) => "480",
        (Kind::Invoice, true, false) => "389",
        (Kind::Invoice, false, false) => "380",
        (Kind::CreditNote, _, true) => "81",
        (Kind::CreditNote, true, false) => "261",
        (Kind::CreditNote, false, false) => "381",
    }
}

/// The Invoice transaction type code (BTAE-02): one flag per special transaction type.
fn flags(doc: &Document) -> String {
    let mut f = [b'0'; 8];
    for t in &doc.transaction_type {
        f[*t as usize] = b'1';
    }
    String::from_utf8_lossy(&f).into_owned()
}

/// `scheme:value` of an endpoint; the caller has checked the form.
pub fn endpoint(e: &Text) -> (&str, &str) {
    e.as_str().split_once(':').unwrap_or(("", e.as_str()))
}

fn address(w: &mut W, tag: &str, a: &Address) {
    w.open(tag);
    w.opt("cbc:StreetName", a.street.as_ref());
    w.opt("cbc:AdditionalStreetName", a.additional_street.as_ref());
    w.opt("cbc:CityName", a.city.as_ref());
    w.opt("cbc:PostalZone", a.postal_code.as_ref());
    w.opt("cbc:CountrySubentity", a.subdivision.as_ref());
    w.wrapped("cac:AddressLine", "cbc:Line", a.line.as_ref());
    w.wrapped("cac:Country", "cbc:IdentificationCode", Some(&a.country));
    w.close(tag);
}

fn tax_scheme(w: &mut W, company: &Text, scheme: &str) {
    w.open("cac:PartyTaxScheme");
    w.leaf("cbc:CompanyID", company.as_str());
    w.open("cac:TaxScheme");
    w.leaf("cbc:ID", scheme);
    w.close("cac:TaxScheme");
    w.close("cac:PartyTaxScheme");
}

/// The identifier that the bank has given to whoever collects a direct debit (BT-90), as one of its party's.
fn creditor(w: &mut W, id: Option<&Text>) {
    if let Some(id) = id {
        w.open("cac:PartyIdentification");
        w.leaf_with("cbc:ID", &[("schemeID", Some("SEPA"))], id.as_str());
        w.close("cac:PartyIdentification");
    }
}

fn party(w: &mut W, role: &str, p: &Party, creditor_id: Option<&Text>) {
    w.open(role);
    w.open("cac:Party");
    let (scheme, value) = endpoint(&p.endpoint);
    w.leaf_with("cbc:EndpointID", &[("schemeID", Some(scheme))], value);
    for id in &p.identifiers {
        w.open("cac:PartyIdentification");
        w.identifier("cbc:ID", id);
        w.close("cac:PartyIdentification");
    }
    creditor(w, creditor_id);
    w.wrapped("cac:PartyName", "cbc:Name", p.trade_name.as_ref());
    address(w, "cac:PostalAddress", &p.address);
    // (Any other scheme than VAT says that it is BT-32; Norway's and Sweden's rules know it as TAX.)
    for (id, scheme) in [(&p.trn, "VAT"), (&p.vat_id, "VAT"), (&p.tin, "TIN"), (&p.tax_registration_id, "TAX")] {
        if let Some(id) = id {
            tax_scheme(w, id, scheme);
        }
    }
    w.open("cac:PartyLegalEntity");
    w.leaf("cbc:RegistrationName", p.name.as_str());
    if let Some(r) = &p.legal_registration {
        w.leaf_with(
            "cbc:CompanyID",
            &[
                ("schemeID", r.scheme.as_ref().map(Text::as_str)),
                ("schemeAgencyID", r.kind.as_ref().map(Text::as_str)),
                ("schemeAgencyName", r.authority.as_ref().map(Text::as_str)),
            ],
            r.id.as_str(),
        );
    }
    w.opt("cbc:CompanyLegalForm", p.legal_form.as_ref());
    w.close("cac:PartyLegalEntity");
    if let Some(c) = &p.contact {
        w.open("cac:Contact");
        w.opt("cbc:Name", c.name.as_ref());
        w.opt("cbc:Telephone", c.telephone.as_ref());
        w.opt("cbc:ElectronicMail", c.email.as_ref());
        w.close("cac:Contact");
    }
    w.close("cac:Party");
    w.close(role);
}

/// A party known by one identifier only (the beneficiary BTAE-01, the principal BTAE-14).
fn identified(w: &mut W, role: &str, id: Option<&Text>) {
    if let Some(id) = id {
        w.open(role);
        w.open("cac:Party");
        w.wrapped("cac:PartyIdentification", "cbc:ID", Some(id));
        w.close("cac:Party");
        w.close(role);
    }
}

fn category(w: &mut W, tag: &str, category: Category, rate: Option<D>, (code, reason): en16931::Reason<'_>) {
    w.open(tag);
    w.leaf("cbc:ID", category.code());
    if let Some(r) = rate {
        w.leaf("cbc:Percent", &num(r));
    }
    for (tag, value) in [("cbc:TaxExemptionReasonCode", code), ("cbc:TaxExemptionReason", reason)] {
        if let Some(v) = value {
            w.leaf(tag, v);
        }
    }
    w.open("cac:TaxScheme");
    w.leaf("cbc:ID", "VAT");
    w.close("cac:TaxScheme");
    w.close(tag);
}

/// The reason that PINT AE has with each line, allowance and charge, and EN 16931 in the breakdown only.
fn reason(uae: bool, vat: &Vat) -> en16931::Reason<'_> {
    if uae { en16931::given(vat).unwrap_or_default() } else { (None, None) }
}

fn adjustment(
    w: &mut W,
    currency: &str,
    charge: bool,
    amount: D,
    base: Option<D>,
    percent: Option<D>,
    reason: Option<&Text>,
    reason_code: Option<&Text>,
    vat: Option<(Category, Option<D>, en16931::Reason<'_>)>,
) {
    w.open("cac:AllowanceCharge");
    w.leaf("cbc:ChargeIndicator", if charge { "true" } else { "false" });
    w.opt("cbc:AllowanceChargeReasonCode", reason_code);
    w.opt("cbc:AllowanceChargeReason", reason);
    if let Some(p) = percent {
        w.leaf("cbc:MultiplierFactorNumeric", &num(p));
    }
    w.amount("cbc:Amount", currency, amount);
    if let Some(b) = base {
        w.amount("cbc:BaseAmount", currency, b);
    }
    if let Some((of, rate, reason)) = vat {
        category(w, "cac:TaxCategory", of, rate, reason);
    }
    w.close("cac:AllowanceCharge");
}

/// The UBL document, or its size when it would exceed `limit` bytes (checked as it grows). `uuid`: PINT AE's.
pub fn ubl(doc: &Document, c: &Computed, uuid: Option<&str>, limit: usize) -> Result<String, usize> {
    let uae = doc.specification.is_uae();
    let invoice = doc.kind == Kind::Invoice;
    let cur = doc.currency.as_str();
    let root = if invoice { "Invoice" } else { "CreditNote" };
    let mut w = W { out: String::with_capacity(8 * 1024), depth: 0, limit };
    w.out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        w.out,
        "<{root} xmlns=\"{}\" xmlns:cac=\"{CAC}\" xmlns:cbc=\"{CBC}\">",
        if invoice { INVOICE_NS } else { CREDIT_NOTE_NS }
    );
    w.depth = 1;
    // (Self-billing where there is none has been refused.)
    let (customization, profile) = doc.specification.identifiers(doc.self_billing).unwrap_or_default();
    w.leaf("cbc:CustomizationID", customization);
    w.leaf("cbc:ProfileID", profile);
    if uae {
        w.leaf("cbc:ProfileExecutionID", &flags(doc));
    }
    w.leaf("cbc:ID", doc.number.as_str());
    if let Some(uuid) = uuid {
        w.leaf("cbc:UUID", uuid);
    }
    w.leaf("cbc:IssueDate", &doc.issue_date.0);
    if let Some(t) = &doc.issue_time {
        w.leaf("cbc:IssueTime", &t.0);
    }
    // Invoice: DueDate, InvoiceTypeCode, Note, TaxPointDate. CreditNote: TaxPointDate, CreditNoteTypeCode, Note.
    if invoice {
        if let Some(d) = &doc.due_date {
            w.leaf("cbc:DueDate", &d.0);
        }
        w.leaf("cbc:InvoiceTypeCode", type_code(doc));
        w.opt("cbc:Note", doc.note.as_ref());
        if let Some(d) = &doc.tax_point_date {
            w.leaf("cbc:TaxPointDate", &d.0);
        }
    } else {
        if let Some(d) = &doc.tax_point_date {
            w.leaf("cbc:TaxPointDate", &d.0);
        }
        w.leaf("cbc:CreditNoteTypeCode", type_code(doc));
        w.opt("cbc:Note", doc.note.as_ref());
    }
    w.leaf("cbc:DocumentCurrencyCode", cur);
    if c.fx.is_some() {
        w.leaf("cbc:TaxCurrencyCode", "AED");
    }
    w.opt("cbc:TaxCurrencyCode", doc.vat_accounting.as_ref().map(|a| &a.currency));
    w.opt("cbc:AccountingCost", doc.accounting_cost.as_ref());
    w.opt("cbc:BuyerReference", doc.buyer_reference.as_ref());
    let period = doc.billing_period.as_ref();
    if period.is_some() || doc.tax_point_date_code.is_some() {
        w.open("cac:InvoicePeriod");
        if let Some(d) = period.and_then(|p| p.start_date.as_ref()) {
            w.leaf("cbc:StartDate", &d.0);
        }
        if let Some(d) = period.and_then(|p| p.end_date.as_ref()) {
            w.leaf("cbc:EndDate", &d.0);
        }
        w.opt("cbc:DescriptionCode", period.and_then(|p| p.frequency.as_ref()).or(doc.tax_point_date_code.as_ref()));
        w.close("cac:InvoicePeriod");
    }
    if !invoice {
        for r in &doc.credit_note_reasons {
            w.wrapped("cac:DiscrepancyResponse", "cbc:ResponseCode", Some(r));
        }
    }
    if let Some(o) = &doc.order_reference {
        w.open("cac:OrderReference");
        w.leaf("cbc:ID", o.as_str());
        w.opt("cbc:SalesOrderID", doc.sales_order_reference.as_ref());
        w.close("cac:OrderReference");
    }
    for p in &doc.preceding_invoices {
        w.open("cac:BillingReference");
        w.open("cac:InvoiceDocumentReference");
        w.leaf("cbc:ID", p.number.as_str());
        if let Some(d) = &p.issue_date {
            w.leaf("cbc:IssueDate", &d.0);
        }
        w.close("cac:InvoiceDocumentReference");
        w.close("cac:BillingReference");
    }
    w.wrapped("cac:DespatchDocumentReference", "cbc:ID", doc.despatch_advice_reference.as_ref());
    w.wrapped("cac:ReceiptDocumentReference", "cbc:ID", doc.receipt_advice_reference.as_ref());
    // Invoice: Statement, Originator, Contract, Additional, Project. CreditNote: Contract, Additional (the project
    // too: a credit note has no ProjectReference), Statement, Originator.
    if invoice {
        w.wrapped("cac:StatementDocumentReference", "cbc:ID", doc.customs_reference.as_ref());
        w.wrapped("cac:OriginatorDocumentReference", "cbc:ID", doc.tender_reference.as_ref());
    }
    if let Some(r) = &doc.contract_reference {
        w.open("cac:ContractDocumentReference");
        w.leaf("cbc:ID", r.as_str());
        w.opt("cbc:DocumentDescription", doc.contract_value.as_ref());
        w.close("cac:ContractDocumentReference");
    }
    additional_documents(&mut w, doc, c);
    if invoice {
        w.wrapped("cac:ProjectReference", "cbc:ID", doc.project_reference.as_ref());
    } else {
        w.wrapped("cac:StatementDocumentReference", "cbc:ID", doc.customs_reference.as_ref());
        w.wrapped("cac:OriginatorDocumentReference", "cbc:ID", doc.tender_reference.as_ref());
    }
    if w.out.len() > limit {
        return Err(w.out.len());
    }
    let creditor_id = doc.payment_means.iter().find_map(|m| m.mandate.as_ref()?.creditor_id.as_ref());
    // (Not a second time where the seller or the payee has one of its own: UBL-SR-29.)
    let creditor_id = creditor_id.filter(|_| en16931::own_creditor(doc).is_none());
    party(&mut w, "cac:AccountingSupplierParty", &doc.seller, creditor_id.filter(|_| doc.payee.is_none()));
    party(&mut w, "cac:AccountingCustomerParty", &doc.buyer, None);
    if let Some(p) = &doc.payee {
        w.open("cac:PayeeParty");
        if let Some(id) = &p.identifier {
            w.open("cac:PartyIdentification");
            w.identifier("cbc:ID", id);
            w.close("cac:PartyIdentification");
        }
        creditor(&mut w, creditor_id);
        w.wrapped("cac:PartyName", "cbc:Name", Some(&p.name));
        if let Some(id) = &p.legal_registration_id {
            w.open("cac:PartyLegalEntity");
            let scheme = p.legal_registration_scheme.as_ref().map(Text::as_str);
            w.leaf_with("cbc:CompanyID", &[("schemeID", scheme)], id.as_str());
            w.close("cac:PartyLegalEntity");
        }
        w.close("cac:PayeeParty");
    }
    identified(&mut w, "cac:BuyerCustomerParty", doc.beneficiary_id.as_ref());
    identified(&mut w, "cac:SellerSupplierParty", doc.principal_id.as_ref());
    if let Some(r) = &doc.tax_representative {
        w.open("cac:TaxRepresentativeParty");
        w.wrapped("cac:PartyName", "cbc:Name", Some(&r.name));
        address(&mut w, "cac:PostalAddress", &r.address);
        if let Some(id) = r.trn.as_ref().or(r.vat_id.as_ref()) {
            tax_scheme(&mut w, id, "VAT");
        }
        w.close("cac:TaxRepresentativeParty");
    }
    if let Some(d) = &doc.delivery {
        // Delivery terms alone give no Delivery: an empty one breaks PINT AE ibr-079.
        let delivery = d.date.is_some()
            || d.location.is_some()
            || d.address.is_some()
            || d.party_id.is_some()
            || d.party_name.is_some();
        if delivery {
            w.open("cac:Delivery");
        }
        if let Some(date) = &d.date {
            w.leaf("cbc:ActualDeliveryDate", &date.0);
        }
        if d.location.is_some() || d.address.is_some() {
            w.open("cac:DeliveryLocation");
            if let Some(id) = &d.location {
                w.identifier("cbc:ID", id);
            }
            if let Some(a) = &d.address {
                address(&mut w, "cac:Address", a);
            }
            w.close("cac:DeliveryLocation");
        }
        if d.party_id.is_some() || d.party_name.is_some() {
            w.open("cac:DeliveryParty");
            w.wrapped("cac:PartyIdentification", "cbc:ID", d.party_id.as_ref());
            w.wrapped("cac:PartyName", "cbc:Name", d.party_name.as_ref());
            w.close("cac:DeliveryParty");
        }
        if delivery {
            w.close("cac:Delivery");
        }
        if let Some(t) = &d.incoterms {
            w.open("cac:DeliveryTerms");
            w.leaf_with("cbc:ID", &[("schemeID", Some("Incoterms"))], t.as_str());
            w.close("cac:DeliveryTerms");
        }
    }
    for (i, p) in doc.payment_means.iter().enumerate() {
        w.open("cac:PaymentMeans");
        w.leaf_with("cbc:PaymentMeansCode", &[("name", p.name.as_ref().map(Text::as_str))], p.code.as_str());
        // A credit note has its due date here, once (EN 16931; a PINT AE one has none).
        if let Some(d) = doc.due_date.as_ref().filter(|_| !invoice && i == 0) {
            w.leaf("cbc:PaymentDueDate", &d.0);
        }
        w.opt("cbc:PaymentID", p.payment_id.as_ref());
        if let Some(card) = &p.card {
            w.open("cac:CardAccount");
            w.leaf("cbc:PrimaryAccountNumberID", card.number.as_str());
            w.leaf("cbc:NetworkID", card.network.as_str());
            w.opt("cbc:HolderName", card.holder.as_ref());
            w.close("cac:CardAccount");
        }
        if let Some(a) = &p.account {
            w.open("cac:PayeeFinancialAccount");
            w.leaf("cbc:ID", a.id.as_str());
            w.opt("cbc:Name", a.name.as_ref());
            w.wrapped("cac:FinancialInstitutionBranch", "cbc:ID", a.branch.as_ref());
            w.close("cac:PayeeFinancialAccount");
        }
        if let Some(m) = &p.mandate {
            w.open("cac:PaymentMandate");
            w.leaf("cbc:ID", m.id.as_str());
            w.wrapped("cac:PayerFinancialAccount", "cbc:ID", m.payer_account.as_ref());
            w.close("cac:PaymentMandate");
        }
        w.close("cac:PaymentMeans");
    }
    if let Some(t) = &doc.payment_terms {
        w.open("cac:PaymentTerms");
        // A cash discount as the German rules spell it ends with its line break (BR-DE-18, DE-R-018), which we trimmed.
        let discount = !uae && t.as_str().lines().last().is_some_and(|l| l.trim_start().starts_with('#'));
        w.leaf("cbc:Note", &format!("{}{}", t.as_str(), if discount { "\n" } else { "" }));
        w.close("cac:PaymentTerms");
    }
    // Invoice: AllowanceCharge, TaxExchangeRate. CreditNote: TaxExchangeRate, AllowanceCharge.
    if !invoice {
        exchange_rate(&mut w, cur, c);
    }
    for (charge, list, amounts) in [(false, &doc.allowances, &c.allowances), (true, &doc.charges, &c.charges)] {
        for (a, (amount, rate)) in list.iter().zip(amounts) {
            adjustment(
                &mut w,
                cur,
                charge,
                *amount,
                a.base_amount.map(|b| b.0),
                a.percent.map(|p| p.0),
                a.reason.as_ref(),
                a.reason_code.as_ref(),
                Some((a.vat.category, *rate, reason(uae, &a.vat))),
            );
        }
    }
    if invoice {
        exchange_rate(&mut w, cur, c);
    }
    w.open("cac:TaxTotal");
    w.amount("cbc:TaxAmount", cur, c.vat_total);
    let reasons = if uae { Default::default() } else { en16931::reasons(doc) };
    for s in &c.breakdown {
        w.open("cac:TaxSubtotal");
        w.amount("cbc:TaxableAmount", cur, s.taxable);
        w.amount("cbc:TaxAmount", cur, s.tax);
        let reason = reasons.get(&s.category).copied().unwrap_or_default();
        category(&mut w, "cac:TaxCategory", s.category, s.rate, reason);
        w.close("cac:TaxSubtotal");
    }
    w.close("cac:TaxTotal");
    let accounting = doc.vat_accounting.as_ref().map(|a| (a.currency.as_str(), a.vat_total.0));
    if let Some((currency, total)) = c.vat_total_aed.map(|aed| ("AED", aed)).or(accounting) {
        w.open("cac:TaxTotal");
        w.amount("cbc:TaxAmount", currency, total);
        w.close("cac:TaxTotal");
    }
    w.open("cac:LegalMonetaryTotal");
    w.amount("cbc:LineExtensionAmount", cur, c.line_total);
    w.amount("cbc:TaxExclusiveAmount", cur, c.total_without_vat);
    w.amount("cbc:TaxInclusiveAmount", cur, c.total_with_vat);
    if !doc.allowances.is_empty() {
        w.amount("cbc:AllowanceTotalAmount", cur, c.allowance_total);
    }
    if !doc.charges.is_empty() {
        w.amount("cbc:ChargeTotalAmount", cur, c.charge_total);
    }
    if doc.paid_amount.is_some() {
        w.amount("cbc:PrepaidAmount", cur, c.paid);
    }
    if doc.rounding_amount.is_some() {
        w.amount("cbc:PayableRoundingAmount", cur, c.rounding);
    }
    w.amount("cbc:PayableAmount", cur, c.amount_due);
    w.close("cac:LegalMonetaryTotal");
    let (line_tag, quantity_tag) = if invoice {
        ("cac:InvoiceLine", "cbc:InvoicedQuantity")
    } else {
        ("cac:CreditNoteLine", "cbc:CreditedQuantity")
    };
    for (i, (l, a)) in doc.lines.iter().zip(&c.lines).enumerate() {
        w.open(line_tag);
        match &l.id {
            Some(id) => w.leaf("cbc:ID", id.as_str()),
            None => w.leaf("cbc:ID", &(i + 1).to_string()),
        }
        w.opt("cbc:Note", l.note.as_ref());
        w.leaf_with(quantity_tag, &[("unitCode", Some(l.unit_code.as_str()))], &num(l.quantity.0));
        w.amount("cbc:LineExtensionAmount", cur, a.net);
        w.opt("cbc:AccountingCost", l.accounting_cost.as_ref());
        if let Some(p) = &l.period {
            w.open("cac:InvoicePeriod");
            if let Some(d) = &p.start_date {
                w.leaf("cbc:StartDate", &d.0);
            }
            if let Some(d) = &p.end_date {
                w.leaf("cbc:EndDate", &d.0);
            }
            w.close("cac:InvoicePeriod");
        }
        w.wrapped("cac:OrderLineReference", "cbc:LineID", l.order_line_reference.as_ref());
        for (charge, list, amounts) in [(false, &l.allowances, &a.allowances), (true, &l.charges, &a.charges)] {
            for (x, amount) in list.iter().zip(amounts) {
                let base = x.base_amount.map(|b| b.0);
                let percent = x.percent.map(|p| p.0);
                adjustment(
                    &mut w,
                    cur,
                    charge,
                    *amount,
                    base,
                    percent,
                    x.reason.as_ref(),
                    x.reason_code.as_ref(),
                    None,
                );
            }
        }
        item(&mut w, l, a.rate, reason(uae, &l.vat));
        // PINT AE wants the base quantity and the gross price with every line.
        w.open("cac:Price");
        w.leaf_with("cbc:PriceAmount", &[("currencyID", Some(cur))], &num(l.price.0));
        if uae || l.base_quantity.is_some() {
            w.leaf_with("cbc:BaseQuantity", &[("unitCode", Some(l.unit_code.as_str()))], &num(a.base_quantity));
        }
        if uae || l.gross_price.is_some() {
            w.open("cac:AllowanceCharge");
            w.leaf("cbc:ChargeIndicator", "false");
            w.leaf_with("cbc:Amount", &[("currencyID", Some(cur))], &num(a.discount));
            w.leaf_with("cbc:BaseAmount", &[("currencyID", Some(cur))], &num(a.gross_price));
            w.close("cac:AllowanceCharge");
        }
        w.close("cac:Price");
        if let Some((vat, total)) = a.aed {
            w.open("cac:ItemPriceExtension");
            w.amount("cbc:Amount", "AED", total);
            if let Some(v) = vat {
                w.open("cac:TaxTotal");
                w.amount("cbc:TaxAmount", "AED", v);
                w.close("cac:TaxTotal");
            }
            w.close("cac:ItemPriceExtension");
        }
        w.close(line_tag);
        if w.out.len() > limit {
            return Err(w.out.len());
        }
    }
    let _ = writeln!(w.out, "</{root}>");
    if w.out.len() > limit {
        return Err(w.out.len());
    }
    Ok(w.out)
}

fn exchange_rate(w: &mut W, cur: &str, c: &Computed) {
    if let Some(fx) = c.fx {
        w.open("cac:TaxExchangeRate");
        w.leaf("cbc:SourceCurrencyCode", cur);
        w.leaf("cbc:TargetCurrencyCode", "AED");
        w.leaf("cbc:CalculationRate", &num(fx));
        w.close("cac:TaxExchangeRate");
    }
}

/// The invoiced object (130), the attachments, the total with VAT in AED (BTAE-20) and, on a credit note, the
/// project (50).
fn additional_documents(w: &mut W, doc: &Document, c: &Computed) {
    if let Some(o) = &doc.invoiced_object {
        w.open("cac:AdditionalDocumentReference");
        w.identifier("cbc:ID", o);
        w.leaf("cbc:DocumentTypeCode", "130");
        w.close("cac:AdditionalDocumentReference");
    }
    for a in &doc.attachments {
        w.open("cac:AdditionalDocumentReference");
        w.leaf("cbc:ID", a.id.as_str());
        w.opt("cbc:DocumentDescription", a.description.as_ref());
        if a.content.is_none() && a.uri.is_none() {
            w.close("cac:AdditionalDocumentReference");
            continue;
        }
        w.open("cac:Attachment");
        if let Some(content) = &a.content {
            w.leaf_with(
                "cbc:EmbeddedDocumentBinaryObject",
                &[
                    ("mimeCode", a.mime_code.as_ref().map(Text::as_str)),
                    ("filename", a.filename.as_ref().map(Text::as_str)),
                ],
                &content.0,
            );
        }
        if let Some(uri) = &a.uri {
            w.wrapped("cac:ExternalReference", "cbc:URI", Some(uri));
        }
        w.close("cac:Attachment");
        w.close("cac:AdditionalDocumentReference");
    }
    if let Some(total) = c.total_with_vat_aed {
        w.open("cac:AdditionalDocumentReference");
        w.leaf("cbc:ID", "AED");
        w.leaf("cbc:DocumentTypeCode", "aedtotal-incl-vat");
        w.leaf("cbc:DocumentDescription", &fixed2(total));
        w.close("cac:AdditionalDocumentReference");
    }
    if doc.kind == Kind::CreditNote
        && let Some(p) = &doc.project_reference
    {
        w.open("cac:AdditionalDocumentReference");
        w.leaf("cbc:ID", p.as_str());
        w.leaf("cbc:DocumentTypeCode", "50");
        w.close("cac:AdditionalDocumentReference");
    }
}

fn item(w: &mut W, l: &super::model::Line, rate: Option<D>, reason: en16931::Reason<'_>) {
    let it = &l.item;
    w.open("cac:Item");
    w.opt("cbc:Description", it.description.as_ref());
    w.leaf("cbc:Name", it.name.as_str());
    w.wrapped("cac:BuyersItemIdentification", "cbc:ID", it.buyers_id.as_ref());
    w.wrapped("cac:SellersItemIdentification", "cbc:ID", it.sellers_id.as_ref());
    if let Some(id) = &it.standard_id {
        w.open("cac:StandardItemIdentification");
        w.identifier("cbc:ID", id);
        w.close("cac:StandardItemIdentification");
    }
    if let Some(sac) = &it.service_accounting_code {
        w.open("cac:AdditionalItemIdentification");
        w.leaf_with("cbc:ID", &[("schemeID", Some("SAC"))], sac.as_str());
        w.close("cac:AdditionalItemIdentification");
    }
    w.wrapped("cac:OriginCountry", "cbc:IdentificationCode", it.origin_country.as_ref());
    if it.nature_code.is_some() || it.kind.is_some() {
        w.open("cac:CommodityClassification");
        w.opt("cbc:NatureCode", it.nature_code.as_ref());
        if let Some(k) = it.kind {
            w.leaf(
                "cbc:CommodityCode",
                match k {
                    super::model::ItemType::G => "G",
                    super::model::ItemType::S => "S",
                    super::model::ItemType::B => "B",
                },
            );
        }
        w.close("cac:CommodityClassification");
    }
    for k in &it.classifications {
        w.open("cac:CommodityClassification");
        w.leaf_with(
            "cbc:ItemClassificationCode",
            &[("listID", Some(k.list_id.as_str())), ("listVersionID", k.list_version.as_ref().map(Text::as_str))],
            k.code.as_str(),
        );
        w.close("cac:CommodityClassification");
    }
    category(w, "cac:ClassifiedTaxCategory", l.vat.category, rate, reason);
    for p in &it.properties {
        w.open("cac:AdditionalItemProperty");
        w.leaf("cbc:Name", p.name.as_str());
        w.leaf("cbc:Value", p.value.as_str());
        w.close("cac:AdditionalItemProperty");
    }
    if let Some(b) = &it.batch_number {
        w.open("cac:ItemInstance");
        w.wrapped("cac:LotIdentification", "cbc:LotNumberID", Some(b));
        w.close("cac:ItemInstance");
    }
    w.close("cac:Item");
}
