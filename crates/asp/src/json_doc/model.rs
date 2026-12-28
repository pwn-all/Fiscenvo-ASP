//! The JSON document model (docs/JSON-INVOICES.md; its JSON Schema is docs/json-document.schema.json). Strict on
//! purpose: unknown fields, duplicate keys, blank strings and floats are refused, because a typo silently dropped
//! from a tax invoice is worse than a refusal.
use rust_decimal::Decimal;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::spec::{self, Spec};

/// Longest text value, in characters (attachment content excepted).
pub const MAX_TEXT: usize = 4000;

/// Text: trimmed, not blank, at most [`MAX_TEXT`] characters, no control characters other than tab and line
/// breaks (XML cannot carry them, and they are never part of an invoice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text(pub String);

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        let t = s.trim();
        if t.is_empty() {
            return Err(D::Error::custom("must not be empty (leave the field out instead)"));
        }
        if t.chars().count() > MAX_TEXT {
            return Err(D::Error::custom(format!("is longer than {MAX_TEXT} characters")));
        }
        if let Some(c) = t
            .chars()
            .find(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r') || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
        {
            return Err(D::Error::custom(format!("contains the control character U+{:04X}", c as u32)));
        }
        Ok(Text(t.to_string()))
    }
}

impl Text {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Reads an exact decimal from the JSON text of a string ("1050.50") or a number (1050.50), never through a float:
/// plain notation only (an optional minus, digits, an optional fraction), at most 28 significant digits.
fn exact<'de, D: Deserializer<'de>>(d: D) -> Result<Decimal, D::Error> {
    let raw: Box<serde_json::value::RawValue> = Deserialize::deserialize(d)?;
    let text = raw.get();
    let s = match text.strip_prefix('"') {
        Some(t) => t.strip_suffix('"').unwrap_or(t),
        None => text,
    };
    let digits = s.strip_prefix('-').unwrap_or(s);
    let (int, frac) = digits.split_once('.').unwrap_or((digits, "0"));
    let plain = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if !plain(int) || !plain(frac) {
        return Err(D::Error::custom(
            "must be a decimal number in plain notation, such as 1050.50 or \"1050.50\" (no exponent, no thousands separators)",
        ));
    }
    Decimal::from_str_exact(s).map_err(|_| D::Error::custom("has more than 28 significant digits"))
}

fn scaled<'de, D: Deserializer<'de>>(d: D, places: u32) -> Result<Decimal, D::Error> {
    let v = exact(d)?;
    if v.normalize().scale() > places {
        return Err(D::Error::custom(format!("has more than {places} decimal places")));
    }
    Ok(v.normalize())
}

/// A quantity, price, percentage or rate: exact, at most 10 decimal places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Num(pub Decimal);

impl<'de> Deserialize<'de> for Num {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        scaled(d, 10).map(Num)
    }
}

impl Serialize for Num {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0.normalize().to_string())
    }
}

/// An amount of money: exact, at most 2 decimal places; written with exactly 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Money(pub Decimal);

impl<'de> Deserialize<'de> for Money {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        scaled(d, 2).map(Money)
    }
}

impl Serialize for Money {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::calc::fixed2(self.0))
    }
}

/// A calendar date, `YYYY-MM-DD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Date(pub String);

impl<'de> Deserialize<'de> for Date {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        let ok = s.len() == 10
            && !s.starts_with("0000")
            && time::Date::parse(&s, time::macros::format_description!("[year]-[month]-[day]")).is_ok();
        if !ok {
            return Err(D::Error::custom("must be a date YYYY-MM-DD"));
        }
        Ok(Date(s))
    }
}

/// A time of day, `HH:MM:SS` with optional fractional seconds and an optional zone (`Z`, `+04:00`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Time(pub String);

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        let (clock, zone) = match s.get(8..) {
            Some(rest) => {
                let at = rest.find(['Z', '+', '-']).map_or(s.len(), |i| i + 8);
                s.split_at(at)
            }
            None => (s.as_str(), ""),
        };
        let (main, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
        let zone_ok = zone.is_empty()
            || zone == "Z"
            || time::UtcOffset::parse(
                zone,
                time::macros::format_description!("[offset_hour sign:mandatory]:[offset_minute]"),
            )
            .is_ok_and(|o| o.whole_seconds().unsigned_abs() <= 14 * 3600);
        let ok = main.len() == 8
            && time::Time::parse(main, time::macros::format_description!("[hour]:[minute]:[second]")).is_ok()
            && !fraction.is_empty()
            && fraction.bytes().all(|b| b.is_ascii_digit())
            && zone_ok;
        if !ok {
            return Err(D::Error::custom("must be a time HH:MM:SS, optionally with a zone such as +04:00"));
        }
        Ok(Time(s))
    }
}

/// Base64 content of an embedded attachment (standard alphabet, padded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base64(pub String);

impl<'de> Deserialize<'de> for Base64 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use base64::Engine;
        let s = String::deserialize(d)?;
        if s.is_empty() || base64::engine::general_purpose::STANDARD.decode(&s).is_err() {
            return Err(D::Error::custom("must be standard base64 (A-Z, a-z, 0-9, +, /, padded with =)"));
        }
        Ok(Base64(s))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Invoice,
    CreditNote,
}

/// The special transaction types of the Invoice transaction type code (BTAE-02), in the order of its flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionType {
    FreeTradeZone,
    DeemedSupply,
    MarginScheme,
    SummaryInvoice,
    ContinuousSupply,
    DisclosedAgentBilling,
    Ecommerce,
    Exports,
}

/// VAT category codes (UNCL5305 as PINT AE and EN 16931 use them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum Category {
    /// Standard rate.
    S,
    /// Zero rated.
    Z,
    /// Exempt from VAT.
    E,
    /// Outside the scope of VAT.
    O,
    /// Reverse charge.
    AE,
    /// Standard rate additional VAT (profit margin scheme), PINT AE only.
    N,
    /// Intra-community supply. This one and the next ones: EN 16931 only.
    K,
    /// Export outside the EU.
    G,
    /// IGIC, the tax of the Canary Islands.
    L,
    /// IPSI, the tax of Ceuta and Melilla.
    M,
}

impl Category {
    pub fn code(self) -> &'static str {
        match self {
            Category::S => "S",
            Category::Z => "Z",
            Category::E => "E",
            Category::O => "O",
            Category::AE => "AE",
            Category::N => "N",
            Category::K => "K",
            Category::G => "G",
            Category::L => "L",
            Category::M => "M",
        }
    }

    /// Whether PINT AE (`uae`) or EN 16931 has it.
    pub fn is_of(self, uae: bool) -> bool {
        match self {
            Category::N => uae,
            Category::K | Category::G | Category::L | Category::M => !uae,
            _ => true,
        }
    }
}

/// Goods, services or both (BTAE-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ItemType {
    G,
    S,
    B,
}

fn bool_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(false))
}

/// The specifications this model can say, by their names (`spec`): PINT AE, and EN 16931 in three of its uses.
pub const SPECIFICATIONS: [&str; 4] = ["pint-ae", "bis-billing-3", "xrechnung", "nlcius"];

fn pint_ae() -> &'static Spec {
    &spec::PINT_AE
}

fn specification<'de, D: Deserializer<'de>>(d: D) -> Result<&'static Spec, D::Error> {
    let Some(name) = Option::<String>::deserialize(d)? else { return Ok(pint_ae()) };
    spec::all()
        .find(|s| s.name == name && SPECIFICATIONS.contains(&s.name))
        .ok_or_else(|| D::Error::custom(format!("must be one of {}", SPECIFICATIONS.join(", "))))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    #[serde(default = "pint_ae", deserialize_with = "specification")]
    pub specification: &'static Spec,
    pub kind: Kind,
    /// BT-3, where it is another one than `kind` and `self_billing` say.
    pub type_code: Option<Text>,
    #[serde(default, deserialize_with = "bool_or_null")]
    pub self_billing: bool,
    #[serde(default, deserialize_with = "bool_or_null")]
    pub out_of_scope: bool,
    pub number: Text,
    pub uuid: Option<Uuid>,
    pub issue_date: Date,
    pub issue_time: Option<Time>,
    pub due_date: Option<Date>,
    pub tax_point_date: Option<Date>,
    /// BT-8.
    pub tax_point_date_code: Option<Text>,
    pub currency: Text,
    pub exchange_rate: Option<Num>,
    pub vat_accounting: Option<VatAccounting>,
    #[serde(default)]
    pub transaction_type: Vec<TransactionType>,
    pub note: Option<Text>,
    pub buyer_reference: Option<Text>,
    pub accounting_cost: Option<Text>,
    pub order_reference: Option<Text>,
    pub sales_order_reference: Option<Text>,
    pub contract_reference: Option<Text>,
    pub contract_value: Option<Text>,
    pub despatch_advice_reference: Option<Text>,
    pub receipt_advice_reference: Option<Text>,
    pub tender_reference: Option<Text>,
    pub project_reference: Option<Text>,
    pub invoiced_object: Option<Identifier>,
    pub customs_reference: Option<Text>,
    #[serde(default)]
    pub preceding_invoices: Vec<PrecedingInvoice>,
    #[serde(default)]
    pub credit_note_reasons: Vec<Text>,
    pub billing_period: Option<BillingPeriod>,
    pub seller: Party,
    pub buyer: Party,
    pub payee: Option<Payee>,
    pub tax_representative: Option<TaxRepresentative>,
    pub beneficiary_id: Option<Text>,
    pub principal_id: Option<Text>,
    pub delivery: Option<Delivery>,
    #[serde(default)]
    pub payment_means: Vec<PaymentMeans>,
    pub payment_terms: Option<Text>,
    #[serde(default)]
    pub allowances: Vec<Adjustment>,
    #[serde(default)]
    pub charges: Vec<Adjustment>,
    pub paid_amount: Option<Money>,
    pub rounding_amount: Option<Money>,
    pub lines: Vec<Line>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    pub totals: Option<Totals>,
}

/// The VAT total in the currency of the seller's country (BT-6, BT-111). EN 16931 has no exchange rate, so the amount
/// is the client's own.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VatAccounting {
    pub currency: Text,
    pub vat_total: Money,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identifier {
    pub id: Text,
    pub scheme: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrecedingInvoice {
    pub number: Text,
    pub issue_date: Option<Date>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingPeriod {
    pub start_date: Option<Date>,
    pub end_date: Option<Date>,
    pub frequency: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Period {
    pub start_date: Option<Date>,
    pub end_date: Option<Date>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Party {
    pub name: Text,
    pub trade_name: Option<Text>,
    pub endpoint: Text,
    #[serde(default)]
    pub identifiers: Vec<Identifier>,
    pub trn: Option<Text>,
    pub tin: Option<Text>,
    pub vat_id: Option<Text>,
    pub tax_registration_id: Option<Text>,
    pub legal_registration: Option<LegalRegistration>,
    pub legal_form: Option<Text>,
    pub address: Address,
    pub contact: Option<Contact>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegalRegistration {
    pub id: Text,
    pub scheme: Option<Text>,
    #[serde(rename = "type")]
    pub kind: Option<Text>,
    pub authority: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Address {
    pub street: Option<Text>,
    pub additional_street: Option<Text>,
    pub city: Option<Text>,
    pub postal_code: Option<Text>,
    pub subdivision: Option<Text>,
    pub line: Option<Text>,
    pub country: Text,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contact {
    pub name: Option<Text>,
    pub telephone: Option<Text>,
    pub email: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payee {
    pub name: Text,
    pub identifier: Option<Identifier>,
    pub legal_registration_id: Option<Text>,
    pub legal_registration_scheme: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaxRepresentative {
    pub name: Text,
    pub trn: Option<Text>,
    pub vat_id: Option<Text>,
    pub address: Address,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub date: Option<Date>,
    pub location: Option<Identifier>,
    pub address: Option<Address>,
    pub party_name: Option<Text>,
    pub party_id: Option<Text>,
    pub incoterms: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaymentMeans {
    pub code: Text,
    pub name: Option<Text>,
    pub payment_id: Option<Text>,
    pub account: Option<Account>,
    pub card: Option<Card>,
    pub mandate: Option<Mandate>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub id: Text,
    pub name: Option<Text>,
    pub branch: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    pub number: Text,
    pub network: Text,
    pub holder: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mandate {
    pub id: Text,
    pub payer_account: Option<Text>,
    /// BT-90.
    pub creditor_id: Option<Text>,
}

/// A document level allowance or charge.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adjustment {
    pub amount: Option<Money>,
    pub base_amount: Option<Money>,
    pub percent: Option<Num>,
    pub reason: Option<Text>,
    pub reason_code: Option<Text>,
    pub vat: Vat,
}

/// A line level allowance or charge (its VAT is the line's).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineAdjustment {
    pub amount: Option<Money>,
    pub base_amount: Option<Money>,
    pub percent: Option<Num>,
    pub reason: Option<Text>,
    pub reason_code: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vat {
    pub category: Category,
    pub rate: Option<Num>,
    pub exemption_reason_code: Option<Text>,
    pub exemption_reason: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub id: Option<Text>,
    pub note: Option<Text>,
    pub quantity: Num,
    pub unit_code: Text,
    pub price: Num,
    pub base_quantity: Option<Num>,
    pub gross_price: Option<Num>,
    pub net_amount: Option<Money>,
    pub accounting_cost: Option<Text>,
    pub period: Option<Period>,
    pub order_line_reference: Option<Text>,
    #[serde(default)]
    pub allowances: Vec<LineAdjustment>,
    #[serde(default)]
    pub charges: Vec<LineAdjustment>,
    pub item: Item,
    pub vat: Vat,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub name: Text,
    pub description: Option<Text>,
    #[serde(rename = "type")]
    pub kind: Option<ItemType>,
    pub sellers_id: Option<Text>,
    pub buyers_id: Option<Text>,
    pub standard_id: Option<Identifier>,
    pub service_accounting_code: Option<Text>,
    pub origin_country: Option<Text>,
    #[serde(default)]
    pub classifications: Vec<Classification>,
    pub nature_code: Option<Text>,
    #[serde(default)]
    pub properties: Vec<Property>,
    pub batch_number: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Classification {
    pub code: Text,
    pub list_id: Text,
    pub list_version: Option<Text>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Property {
    pub name: Text,
    pub value: Text,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    pub id: Text,
    pub description: Option<Text>,
    pub uri: Option<Text>,
    pub filename: Option<Text>,
    pub mime_code: Option<Text>,
    pub content: Option<Base64>,
}

/// Document totals: optional in a request (each one given must equal ours), complete in our answers.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_total: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowance_total: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_total: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_without_vat: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vat_total: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_with_vat: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount_due: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vat_total_aed: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_with_vat_aed: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vat_breakdown: Option<Vec<Breakdown>>,
}

/// One VAT breakdown group (IBG-23).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Breakdown {
    pub category: Category,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<Num>,
    pub taxable_amount: Money,
    pub tax_amount: Money,
}
