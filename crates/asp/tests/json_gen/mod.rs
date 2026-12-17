//! Random JSON documents that PINT AE accepts, for the property, mutation, differential and end-to-end tests of
//! JSON submissions (tests/json_documents.rs, tests/json_api.rs). Deterministic per seed (a small xorshift, no
//! dependency); each document says which PINT AE versions accept it.
#![allow(dead_code)]

use serde_json::{Value, json};

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    pub fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    /// A decimal with up to `places` decimals in [0, max).
    pub fn decimal(&mut self, max: u64, places: u32) -> String {
        let scale = 10u64.pow(places);
        let raw = self.next() % (max * scale).max(1);
        let s = format!("{}.{:0width$}", raw / scale, raw % scale, width = places as usize);
        let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
        if s.is_empty() { "0".into() } else { s }
    }
}

/// Which versions accept a generated document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accepted {
    Both,
    Only(&'static str),
}

impl Accepted {
    pub fn includes(self, version: &str) -> bool {
        match self {
            Accepted::Both => true,
            Accepted::Only(v) => v == version,
        }
    }
}

pub fn trn(n: u64) -> String {
    format!("1{:012}03", n % 1_000_000_000_000)
}

pub fn tin(n: u64) -> String {
    format!("1{:09}", n % 1_000_000_000)
}

fn address(r: &mut Rng) -> Value {
    let (city, code) = *r.pick(&[
        ("Dubai", "DXB"),
        ("Abu Dhabi", "AUH"),
        ("Sharjah", "SHJ"),
        ("Ajman", "AJM"),
        ("Ras Al Khaimah", "RAK"),
    ]);
    let mut a =
        json!({ "street": format!("Street {}", r.below(90) + 1), "city": city, "subdivision": code, "country": "AE" });
    if r.chance(30) {
        a["line"] = json!(format!("Office {}", r.below(900) + 100));
    }
    if r.chance(20) {
        a["postal_code"] = json!("00000");
    }
    a
}

pub fn party(r: &mut Rng, endpoint: &str, name: &str) -> Value {
    let id = endpoint.rsplit(':').next().unwrap();
    let mut p = json!({
        "name": format!("{name} L.L.C"),
        "endpoint": endpoint,
        "trn": format!("{id}{:03}03", r.below(1000)),
        "legal_registration": { "id": format!("TL-{}", r.below(99999)), "type": "TL", "authority": "Department of Economy" },
        "address": address(r),
    });
    if r.chance(60) {
        p["trade_name"] = json!(name);
    }
    if r.chance(40) {
        p["contact"] = json!({ "name": "Accounts", "email": "accounts@example.ae" });
    }
    p
}

const CURRENCIES: &[(&str, &str)] = &[("USD", "3.6725"), ("EUR", "3.97125"), ("GBP", "4.6612"), ("SAR", "0.979333")];

pub struct Generated {
    pub doc: Value,
    pub accepted: Accepted,
}

/// A valid document between `seller` and `buyer` (participant ids `0235:…`).
pub fn document(r: &mut Rng, seller: &str, buyer: &str) -> Generated {
    let credit = r.chance(30);
    let out_of_scope = r.chance(10);
    let margin = !out_of_scope && r.chance(8);
    let mut accepted = Accepted::Both;
    let mut d = json!({
        "kind": if credit { "credit_note" } else { "invoice" },
        "number": format!("{}-{}", if credit { "CN" } else { "INV" }, r.next() % 1_000_000_000),
        "issue_date": "2026-12-15",
        "currency": "AED",
        "seller": party(r, seller, "Falcon Trading"),
        "buyer": party(r, buyer, "Oasis Retail"),
    });
    if r.chance(20) {
        d["self_billing"] = json!(true);
    }
    if out_of_scope {
        d["out_of_scope"] = json!(true);
    }
    if r.chance(30) {
        d["uuid"] = json!(uuid::Uuid::from_u64_pair(r.next(), r.next()).to_string());
    }
    if r.chance(50) {
        d["issue_time"] = json!("10:30:00+04:00");
    }
    let foreign = r.chance(30);
    if foreign {
        let (c, rate) = *r.pick(CURRENCIES);
        d["currency"] = json!(c);
        d["exchange_rate"] = json!(rate);
    }
    let mut types: Vec<&str> = Vec::new();
    if margin {
        types.push("margin_scheme");
    }
    if r.chance(10) {
        types.push("continuous_supply");
    }
    if r.chance(10) && !out_of_scope {
        types.push("summary_invoice");
        d["billing_period"] = json!({ "start_date": "2026-11-01", "end_date": "2026-11-30", "frequency": "MTH" });
    }
    if r.chance(8) {
        types.push("free_trade_zone");
        d["beneficiary_id"] = json!(trn(r.next()));
    }
    if r.chance(8) {
        types.push("ecommerce");
        d["delivery"] = json!({ "date": "2026-12-14", "address": address(r), "party_name": "Warehouse" });
    }
    if r.chance(6) && !out_of_scope {
        types.push("disclosed_agent_billing");
        d["principal_id"] = json!(trn(r.next() | 1));
    }
    if !types.is_empty() {
        d["transaction_type"] = json!(types);
    }
    if credit {
        let reason = *r.pick(&["DL8.61.1.A", "DL8.61.1.B", "DL8.61.1.C", "DL8.61.1.D", "DL8.61.1.E", "VD"]);
        d["credit_note_reasons"] = json!([reason]);
        // ibr-055-ae: a preceding invoice for every reason but a volume discount, and none for one.
        if reason != "VD" {
            d["preceding_invoices"] =
                json!([{ "number": format!("INV-{}", r.below(99999)), "issue_date": "2026-12-01" }]);
        }
    } else {
        d["due_date"] = json!("2027-01-14");
        if r.chance(30) && !types.contains(&"summary_invoice") {
            d["tax_point_date"] = json!("2026-12-14");
        }
    }
    if !credit || r.chance(50) {
        d["payment_means"] = json!([{ "code": "30", "account": { "id": "AE070331234567890123456" } }]);
    }
    if r.chance(30) {
        d["buyer_reference"] = json!("PO-7781");
    }
    if r.chance(20) {
        d["order_reference"] = json!("PO-7781");
        if r.chance(50) {
            d["sales_order_reference"] = json!("SO-12");
        }
    }
    if r.chance(15) {
        d["contract_reference"] = json!("CT-1");
        d["contract_value"] = json!("AED200000");
    }
    if r.chance(15) {
        d["project_reference"] = json!("PRJ-5");
    }
    if r.chance(10) {
        d["note"] = json!("Thank you for your business");
    }
    if r.chance(15) {
        d["payment_terms"] = json!("30 days net");
    }
    if r.chance(10) {
        d["attachments"] = json!([{ "id": "TS-1", "description": "Timesheet", "filename": "ts.csv", "mime_code": "text/csv",
                                    "content": "ZGF0ZSxob3VycwoyMDI2LTEyLTAxLDQK" }]);
    }
    if r.chance(10) {
        d["delivery"]["incoterms"] = json!("DAP");
        if d["delivery"].get("address").is_none() {
            d["delivery"]["address"] = address(r);
        }
    }
    // Lines: categories the document type allows.
    let categories: &[&str] = if margin {
        &["N"]
    } else if out_of_scope {
        &["E", "O"]
    } else {
        &["S", "S", "S", "Z", "E", "O", "AE"]
    };
    let n = if r.chance(5) { 30 + r.below(30) } else { 1 + r.below(6) };
    // Reverse charge document allowances and charges: rate 0 suits 1.0.4 only, above 0 suits 1.0.5 only.
    let legacy_ae = r.chance(50);
    let mut lines = Vec::new();
    let mut used = Vec::new();
    for i in 0..n {
        let category = *r.pick(categories);
        used.push(category);
        lines.push(line(r, i, category));
    }
    if !out_of_scope && !margin && used.iter().all(|c| matches!(*c, "E" | "O")) {
        // ibr-151-ae: a tax invoice or credit note has a line in a taxed category.
        lines[0] = line(r, 0, "S");
        used[0] = "S";
    }
    if used.contains(&"AE") && d["buyer"].get("trn").is_none() {
        d["buyer"]["trn"] = json!(trn(r.next()));
    }
    d["lines"] = Value::Array(lines);
    if !margin {
        for (key, count) in [("allowances", r.below(3)), ("charges", r.below(3))] {
            let mut list = Vec::new();
            for _ in 0..count {
                let category = *r.pick(&used);
                let (a, only) = adjustment(r, category, key == "charges", legacy_ae);
                if let Some(v) = only {
                    accepted = Accepted::Only(v);
                }
                list.push(a);
            }
            if !list.is_empty() {
                d[key] = Value::Array(list);
            }
        }
    }
    if r.chance(10) {
        d["paid_amount"] = json!("1.00");
    }
    if r.chance(10) {
        d["rounding_amount"] = json!("0.01");
    }
    Generated { doc: d, accepted }
}

fn item(r: &mut Rng) -> Value {
    match r.below(3) {
        0 => json!({ "name": "Hydraulic pump", "description": "Pump, 2 kW", "type": "G",
                     "classifications": [{ "code": "841360", "list_id": "HS" }] }),
        1 => {
            json!({ "name": "Installation", "description": "Installation service", "type": "S", "service_accounting_code": "998313" })
        }
        _ => json!({ "name": "Pump installed", "description": "Pump with installation", "type": "B",
                     "classifications": [{ "code": "841360", "list_id": "HS" }], "service_accounting_code": "998313" }),
    }
}

pub fn line(r: &mut Rng, i: usize, category: &str) -> Value {
    let (quantity_places, price_places) = (if r.chance(30) { 3 } else { 0 }, r.below(5) as u32);
    let mut l = json!({
        "quantity": r.decimal(50, quantity_places),
        "unit_code": *r.pick(&["C62", "H87", "HUR", "KGM"]),
        "price": r.decimal(2000, price_places),
        "item": item(r),
    });
    if l["quantity"] == "0" {
        l["quantity"] = json!("1");
    }
    if r.chance(30) {
        l["id"] = json!(format!("{}", i + 1));
    }
    if r.chance(20) {
        l["base_quantity"] = json!(*r.pick(&["1", "2", "10", "2.5"]));
    }
    if r.chance(20) {
        let price: f64 = l["price"].as_str().unwrap().parse().unwrap();
        l["gross_price"] = json!(format!("{:.2}", price + 1.0));
        l["price"] = json!(format!("{price:.2}"));
    }
    if r.chance(15) {
        l["allowances"] = json!([{ "amount": "1.00", "reason": "Discount", "reason_code": "95" }]);
    }
    if r.chance(15) {
        l["charges"] = json!([{ "base_amount": "100.00", "percent": r.decimal(10, 1), "reason": "Handling", "reason_code": "ABK" }]);
    }
    l["vat"] = match category {
        "S" => json!({ "category": "S", "rate": *r.pick(&["5", "5.00", "5.0"]) }),
        "Z" => json!({ "category": "Z", "rate": "0" }),
        "E" => {
            json!({ "category": "E", "exemption_reason_code": "DL8.46.2", "exemption_reason": "Residential building" })
        }
        "O" => json!({ "category": "O" }),
        "AE" => {
            l["item"]["nature_code"] = json!("DL8.48.3.1");
            l["item"]["standard_id"] = json!({ "id": "04012345123456", "scheme": "0160" });
            json!({ "category": "AE", "rate": "5" })
        }
        _ => json!({ "category": "N", "rate": "5" }),
    };
    l
}

/// A document level allowance or charge in `category`; for reverse charge, the version its rate suits.
fn adjustment(r: &mut Rng, category: &str, charge: bool, legacy_ae: bool) -> (Value, Option<&'static str>) {
    let mut a = if r.chance(50) {
        json!({ "amount": r.decimal(20, 2) })
    } else {
        json!({ "base_amount": r.decimal(200, 2), "percent": r.decimal(10, 1) })
    };
    a["reason"] = json!(if charge { "Freight" } else { "Discount" });
    a["reason_code"] = json!(if charge { "FC" } else { "95" });
    let mut only = None;
    a["vat"] = match category {
        "S" => json!({ "category": "S", "rate": "5" }),
        "Z" => json!({ "category": "Z" }),
        "E" => {
            json!({ "category": "E", "exemption_reason_code": "DL8.46.2", "exemption_reason": "Residential building" })
        }
        "O" => json!({ "category": "O" }),
        _ => {
            // Reverse charge: rate 0 in 1.0.4, above 0 in 1.0.5 (aligned-ibrp-ae-06/07).
            only = Some(if legacy_ae { "1.0.4" } else { "1.0.5" });
            json!({ "category": "AE", "rate": if legacy_ae { "0" } else { "5" } })
        }
    };
    (a, only)
}
