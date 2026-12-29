//! Random JSON documents that PINT AE accepts, and others that BIS Billing 3.0, XRechnung or NLCIUS accepts
//! (`european`), for the property, mutation, differential and end-to-end tests of JSON submissions
//! (tests/json_documents.rs, tests/json_api.rs, tests/official_rules.rs). Deterministic per seed (a small xorshift, no
//! dependency); each PINT AE document says which versions accept it.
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

// ==== EN 16931 ====================================================================================================

/// A company as the national rules in BIS Billing 3.0 want those of its country.
struct Company {
    country: &'static str,
    endpoint: &'static str,
    vat_id: &'static str,
    /// Scheme and number.
    registration: (&'static str, &'static str),
    /// The rates of its category S.
    rates: &'static [&'static str],
}

const fn company(
    country: &'static str,
    endpoint: &'static str,
    vat_id: &'static str,
    registration: (&'static str, &'static str),
    rates: &'static [&'static str],
) -> Company {
    Company { country, endpoint, vat_id, registration, rates }
}

/// First two of each country that has rules for sales at home.
const COMPANIES: [Company; 13] = [
    company("NL", "0106:12345678", "NL123456789B01", ("0106", "12345678"), &["21", "9"]),
    company("NL", "0190:00000001234567890123", "NL987654321B01", ("0190", "00000001234567890123"), &["21", "9"]),
    company("DE", "9930:DE123456788", "DE123456788", ("0060", "312345678"), &["19", "7"]),
    company("DE", "0204:04011000-12345-03", "DE987654328", ("0060", "312345677"), &["19", "7", "7.00"]),
    company("BE", "0208:0123456749", "BE0123456749", ("0208", "0123456749"), &["21", "12", "6"]),
    company("BE", "0208:0987654394", "BE0987654394", ("0208", "0987654394"), &["21", "12", "6"]),
    company("DK", "0184:12345678", "DK12345678", ("0184", "12345678"), &["25"]),
    company("DK", "0184:87654321", "DK87654321", ("0184", "87654321"), &["25"]),
    company("NO", "0192:991825827", "NO991825827MVA", ("0192", "991825827"), &["25", "15", "12"]),
    company("SE", "0007:5560360793", "SE556036079301", ("0007", "5560360793"), &["25", "12", "6"]),
    company("AT", "9914:ATU12345675", "ATU12345675", ("0060", "312345679"), &["20", "13", "10"]),
    company("ES", "9920:ESB12345674", "ESB12345674", ("0060", "312345676"), &["21", "10", "4"]),
    company("FI", "0088:4006381333931", "FI12345671", ("0088", "4006381333931"), &["25.5", "13.5", "10"]),
];

fn european_party(r: &mut Rng, c: &Company, name: &str) -> Value {
    let street = format!("Street {}", r.below(90) + 1);
    let mut p = json!({
        "name": name,
        "endpoint": c.endpoint,
        "vat_id": c.vat_id,
        "legal_registration": { "id": c.registration.1, "scheme": c.registration.0 },
        "address": { "street": street, "city": "City", "postal_code": "1234", "country": c.country },
    });
    if r.chance(40) {
        p["trade_name"] = json!(format!("{name}, trading"));
    }
    if r.chance(20) {
        p["address"]["additional_street"] = json!("Building B");
        p["address"]["line"] = json!("Third floor");
        p["address"]["subdivision"] = json!("Region");
    }
    if r.chance(20) {
        p["identifiers"] = json!([{ "id": "4006381333931", "scheme": "0088" }]);
    }
    p
}

/// A valid document of `specification` (one of EN 16931), of any VAT category.
pub fn european(r: &mut Rng, specification: &str) -> Value {
    let (bis, german, dutch) =
        (specification == "bis-billing-3", specification == "xrechnung", specification == "nlcius");
    let credit = r.chance(30);
    let self_billing = bis && r.chance(20);
    let s = match specification {
        "xrechnung" => 2 + r.below(2),
        "nlcius" => r.below(2),
        _ => r.below(COMPANIES.len()),
    };
    // Every other sale is at home, where the country has rules for that.
    let other = if r.chance(50) && s < 8 { s ^ 1 } else { (s + 1 + r.below(COMPANIES.len() - 1)) % COMPANIES.len() };
    let (from, to) = (&COMPANIES[s], &COMPANIES[other]);
    let at_home = |country: &str| from.country == country && to.country == country;
    let mut d = json!({
        "specification": specification,
        "kind": if credit { "credit_note" } else { "invoice" },
        "number": format!("{}-{}", if credit { "CN" } else { "INV" }, r.next() % 1_000_000_000),
        "issue_date": "2026-12-15",
        "currency": *r.pick(&["EUR", "EUR", "EUR", "SEK", "USD", "ISK"]),
        "seller": european_party(r, from, "Seller"),
        "buyer": european_party(r, to, "Buyer"),
    });
    if self_billing {
        d["self_billing"] = json!(true);
    }
    d["seller"]["contact"] = json!({ "name": "Accounts", "telephone": "+49 40 123456", "email": "a@seller.example" });
    if !german && !at_home("DE") && r.chance(50) {
        d["seller"].as_object_mut().unwrap().remove("contact");
    }
    if r.chance(10) {
        d["seller"]["legal_form"] = json!("Limited company, capital 100 000");
    }
    // What the sale is: outside the scope of VAT as a whole, of one kind, or a mixture.
    let (mix, no_vat): (&[&str], bool) = match r.below(10) {
        0 => (&["O"], true),
        1 => (&["K"], false),
        2 => (&["G"], false),
        3 => (&["AE"], false),
        4 => (&["L", "M", "Z"], false),
        _ => (&["S", "S", "S", "S", "Z", "E", "AE", "K", "G"], false),
    };
    if no_vat {
        for party in ["seller", "buyer"] {
            d[party].as_object_mut().unwrap().remove("vat_id");
        }
    } else if from.country == "NO" && r.chance(50) {
        d["seller"]["tax_registration_id"] = json!("Foretaksregisteret");
    }
    // A reason of each category is the same wherever it is given; E has no other than the one given.
    let exempt = *r.pick(&[
        (Some("VATEX-EU-132-1I"), None),
        (None, Some("Education")),
        (Some("VATEX-EU-132-1I"), Some("Education")),
    ]);
    let spelled_out = r.chance(50);
    let taxes = Taxes { rates: from.rates, exempt, spelled_out };
    let n = if r.chance(5) { 30 + r.below(30) } else { 1 + r.below(6) };
    // An invoice that takes another one back, as some prefer to a credit note.
    let negative = r.chance(10);
    let ordered = r.chance(60);
    let mut lines = Vec::new();
    let mut used = Vec::new();
    for i in 0..n {
        let category = *r.pick(mix);
        used.push(category);
        lines.push(european_line(r, i, category, &taxes, negative, ordered));
    }
    d["lines"] = Value::Array(lines);
    for (key, count) in [("allowances", r.below(3)), ("charges", r.below(3))] {
        let mut list = Vec::new();
        for _ in 0..count {
            let category = *r.pick(&used);
            let mut a = european_adjustment(r, key == "charges", if negative { "-" } else { "" });
            a["vat"] = taxes.vat(r, category);
            list.push(a);
        }
        if !list.is_empty() {
            d[key] = Value::Array(list);
        }
    }
    if ordered {
        d["order_reference"] = json!("PO-7781");
        if r.chance(30) {
            d["sales_order_reference"] = json!("SO-12");
        }
    }
    if !ordered || german || at_home("DE") || r.chance(30) {
        d["buyer_reference"] = json!("04011000-12345-03");
    }
    let corrects = credit && r.chance(70) || credit && from.country == "NL";
    // Codes of BT-3 that say more than 380 and 381.
    if r.chance(40) && !self_billing {
        let codes: &[&str] = match (credit, specification) {
            (true, "bis-billing-3") => &["381", "396", "81", "83", "532"],
            (true, _) => &["381"],
            (false, "xrechnung") => &["380", "326", "384", "875", "876", "877"],
            (false, "nlcius") => &["380", "384"],
            _ if at_home("DE") => &["380", "326", "384", "875"],
            _ => &["380", "71", "80", "82", "84", "383", "386", "388", "393", "395", "575", "780", "877"],
        };
        d["type_code"] = json!(*r.pick(codes));
    }
    if corrects || d["type_code"] == "384" {
        d["preceding_invoices"] = json!([{ "number": format!("INV-{}", r.below(99999)) }]);
        if r.chance(50) {
            d["preceding_invoices"][0]["issue_date"] = json!("2026-12-01");
        }
    }
    let supplied = used.contains(&"K");
    if supplied || r.chance(30) {
        d["billing_period"] = json!({ "start_date": "2026-11-01", "end_date": "2026-11-30" });
    }
    if supplied || r.chance(20) {
        let address = json!({ "street": "Gate 4", "city": "City", "postal_code": "1234", "country": to.country });
        d["delivery"] = json!({ "date": "2026-11-20", "address": address });
        if r.chance(30) {
            d["delivery"]["location"] = json!({ "id": "4006381333931", "scheme": "0088" });
            d["delivery"]["party_name"] = json!("Warehouse");
        }
    }
    match r.below(6) {
        0 => d["tax_point_date"] = json!("2026-12-14"),
        1 => d["tax_point_date_code"] = json!(*r.pick(&["3", "35", "432"])),
        _ => {}
    }
    let means = match r.below(5) {
        // Denmark has no 30 at home.
        0 | 1 if !at_home("DK") => json!([{ "code": "30", "account": { "id": "32423940", "branch": "BIC32409" } }]),
        2 => json!([{ "code": "48", "card": { "number": "1234", "network": "VISA", "holder": "Buyer" } }]),
        3 => {
            let mandate =
                json!({ "id": "MD-1", "payer_account": "AT611904300234573201", "creditor_id": "DE98ZZZ09999999999" });
            json!([{ "code": "59", "mandate": mandate }])
        }
        // (Two accounts to choose from, one way to pay.)
        _ => {
            let first = json!({ "id": "DE75512108001245126199", "name": "Seller" });
            json!([{ "code": "58", "payment_id": "R-1", "account": first },
                    { "code": "58", "payment_id": "R-1", "account": { "id": "NL91ABNA0417164300" } }])
        }
    };
    if german || dutch || at_home("DE") || from.country == "NL" || r.chance(70) {
        d["payment_means"] = means;
    }
    if !credit || d.get("payment_means").is_some() && r.chance(50) {
        d["due_date"] = json!("2027-01-14");
    }
    if r.chance(20) {
        let discount = "30 days\n#SKONTO#TAGE=14#PROZENT=2.00#BASISBETRAG=357.93#\n#SKONTO#TAGE=28#PROZENT=1.00#";
        d["payment_terms"] = json!(*r.pick(&["30 days net", discount]));
    }
    if r.chance(10) {
        d["payee"] =
            json!({ "name": "Factoring", "legal_registration_id": "312345680", "legal_registration_scheme": "0060" });
        if r.chance(50) {
            // (Another one than the seller's, which would make it the seller: BR-17.)
            d["payee"]["identifier"] = json!({ "id": "8712345000011", "scheme": "0088" });
        }
    }
    if r.chance(10) && !no_vat {
        let address = json!({ "street": "Way 1", "city": "City", "postal_code": "1234", "country": to.country });
        d["tax_representative"] = json!({ "name": "Representative", "vat_id": to.vat_id, "address": address });
    }
    for (field, value) in [
        ("note", json!("#AAI#Thank you for your business")),
        ("accounting_cost", json!("4025:123")),
        ("contract_reference", json!("CT-1")),
        ("despatch_advice_reference", json!("DA-77")),
        ("receipt_advice_reference", json!("RA-12")),
        ("tender_reference", json!("TN-9")),
        ("project_reference", json!("PRJ-5")),
        ("invoiced_object", json!({ "id": "SUB-123", "scheme": "ABT" })),
        ("paid_amount", json!("1.00")),
        ("rounding_amount", json!("0.01")),
        (
            "attachments",
            json!([{ "id": "TS-1", "filename": "ts.csv", "mime_code": "text/csv", "content": "ZGF0ZQo=" },
                   { "id": "TS-2", "description": "Timesheet", "uri": "https://seller.example/ts.pdf" },
                   { "id": "TS-3", "description": "On paper" }]),
        ),
    ] {
        if r.chance(12) {
            d[field] = value;
        }
    }
    let totals = fiscenvo_asp::json_doc::prepare(d.to_string().as_bytes(), usize::MAX)
        .unwrap_or_else(|e| panic!("{e:?}\n{d:#}"))
        .totals;
    if credit && at_home("DK") && totals.amount_due.unwrap().0.is_sign_negative() {
        // Denmark has no such credit note (DK-R-016).
        return european(r, specification);
    }
    if d["currency"] != "EUR" && r.chance(60) {
        // The client's own amount, at whatever rate: what counts is its sign.
        let vat = totals.vat_total.unwrap().0 * rust_decimal::Decimal::new(9, 1);
        d["vat_accounting"] = json!({ "currency": "EUR", "vat_total": format!("{:.2}", vat.trunc_with_scale(2)) });
    }
    d
}

struct Taxes {
    rates: &'static [&'static str],
    exempt: (Option<&'static str>, Option<&'static str>),
    /// Give the reason of each category that has one of its own.
    spelled_out: bool,
}

impl Taxes {
    fn vat(&self, r: &mut Rng, category: &str) -> Value {
        let mut v = json!({ "category": category });
        match category {
            "S" => v["rate"] = json!(*r.pick(self.rates)),
            "L" => v["rate"] = json!(*r.pick(&["7", "3", "9.5", "0"])),
            "M" => v["rate"] = json!(*r.pick(&["4", "0.5", "10"])),
            "O" => {}
            _ if r.chance(50) => v["rate"] = json!(*r.pick(&["0", "0.00"])),
            _ => {}
        }
        let (code, text) = match category {
            "E" => self.exempt,
            "AE" if self.spelled_out => {
                (Some("VATEX-EU-AE"), Some("Steuerschuldnerschaft des Leistungsempf\u{e4}ngers"))
            }
            "K" if self.spelled_out => (Some("VATEX-EU-IC"), None),
            "G" if self.spelled_out => (None, Some("Export")),
            "O" if self.spelled_out => (Some("VATEX-EU-O"), None),
            _ => (None, None),
        };
        for (field, value) in [("exemption_reason_code", code), ("exemption_reason", text)] {
            if let Some(value) = value {
                v[field] = json!(value);
            }
        }
        v
    }
}

fn european_line(r: &mut Rng, i: usize, category: &str, taxes: &Taxes, negative: bool, ordered: bool) -> Value {
    let (quantity_places, price_places) = (if r.chance(30) { 3 } else { 0 }, r.below(5) as u32);
    let (mut quantity, mut price) = (r.decimal(50, quantity_places), r.decimal(2000, price_places));
    if r.chance(15) {
        // Exact half cents.
        let (q, p) = *r.pick(&[("1", "1.005"), ("3", "0.335"), ("25", "1881.5954"), ("0.5", "0.01"), ("1", "2.675")]);
        (quantity, price) = (q.into(), p.into());
    }
    if quantity == "0" {
        quantity = "1".into();
    }
    // (A line that takes back a part of the others is negative in any document.)
    let sign = if negative != r.chance(5) { "-" } else { "" };
    let mut l = json!({
        "quantity": format!("{sign}{quantity}"),
        "unit_code": *r.pick(&["C62", "H87", "HUR", "KGM", "XPX"]),
        "price": price,
        "item": { "name": *r.pick(&["Pump", "Beratung \u{2013} Mai", "Bi\u{e8}re <25 cl> & more"]) },
        "vat": taxes.vat(r, category),
    });
    if r.chance(30) {
        // (The number of its place, or one of the client's own that no line's place has.)
        l["id"] = json!(if i.is_multiple_of(2) { format!("{}", i + 1) } else { format!("{}", 1000 + i) });
    }
    if r.chance(20) {
        l["base_quantity"] = json!(*r.pick(&["1", "2", "10", "2.5", "3"]));
    }
    if r.chance(20) {
        let price: f64 = l["price"].as_str().unwrap().parse().unwrap();
        l["gross_price"] = json!(format!("{:.2}", price + 1.0));
        l["price"] = json!(format!("{price:.2}"));
    }
    for (key, charge) in [("allowances", false), ("charges", true)] {
        if r.chance(20) {
            let all: Vec<Value> = (0..=r.below(2)).map(|_| european_adjustment(r, charge, sign)).collect();
            l[key] = Value::Array(all);
        }
    }
    if ordered && r.chance(30) {
        l["order_line_reference"] = json!("3");
    }
    if r.chance(20) {
        l["period"] = json!({ "start_date": "2026-11-05", "end_date": "2026-11-25" });
    }
    for (field, value) in [
        ("description", json!("As agreed")),
        ("sellers_id", json!("S-1")),
        ("buyers_id", json!("B-1")),
        ("standard_id", json!({ "id": "04012345123456", "scheme": "0160" })),
        ("origin_country", json!("NO")),
        ("classifications", json!([{ "code": "09348023", "list_id": "STI" }, { "code": "080110", "list_id": "HS" }])),
        ("properties", json!([{ "name": "Colour", "value": "Red" }])),
    ] {
        if r.chance(12) {
            l["item"][field] = value;
        }
    }
    if r.chance(10) {
        l["note"] = json!("Installed on site");
        l["accounting_cost"] = json!("CC-12");
    }
    l
}

/// An allowance or charge without its VAT, half of them as a percentage (some at an exact half cent).
fn european_adjustment(r: &mut Rng, charge: bool, sign: &str) -> Value {
    let mut a = match r.below(4) {
        0 | 1 => json!({ "amount": format!("{sign}{}", r.decimal(20, 2)) }),
        2 => json!({ "base_amount": format!("{sign}{}", r.decimal(200, 2)), "percent": r.decimal(10, 2) }),
        _ => json!({ "base_amount": format!("{sign}1.15"), "percent": "50" }),
    };
    let (reason, code) = if charge { ("Freight", "FC") } else { ("Discount", "95") };
    if r.chance(70) {
        a["reason"] = json!(reason);
    }
    if a.get("reason").is_none() || r.chance(50) {
        a["reason_code"] = json!(code);
    }
    a
}
