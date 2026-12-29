//! JSON documents without a database: generated documents against our validator (and, on demand, the official
//! XSD + Schematron of both PINT AE versions), mutated documents refused with the JSON field named, totals and
//! rounding edge cases, and the parser's handling of hostile input.
mod json_gen;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use fiscenvo_asp::json_doc::{self, Refusal};
use fiscenvo_asp::{pint, ubl};
use json_gen::{Accepted, Rng, document, european};
use rust_decimal::{Decimal as D, RoundingStrategy};
use serde_json::{Value, json};

const SELLER: &str = "0235:1001234567";
const BUYER: &str = "0235:1007654321";

fn example(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/json/{name}.json"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn rules(xml: &str, version: &str) -> Vec<String> {
    match ubl::parse(xml) {
        Ok((u, d)) => pint::check(version, &u, &d),
        Err(v) => v,
    }
    .into_iter()
    .map(|v| v.rule)
    .collect()
}

fn prepare(doc: &Value) -> Result<json_doc::Prepared, Refusal> {
    json_doc::prepare(&serde_json::to_vec(doc).unwrap(), 5 * 1024 * 1024)
}

/// The API's errors of a PINT AE document that the current version refuses.
fn errors(body: &[u8], violations: &[ubl::Violation]) -> Value {
    json_doc::errors(body, violations, json_doc::Judge::today(pint::CURRENT, &Default::default()))
}

/// What a submission of `doc` is refused with: (path, rule) of each problem or violation (under the current
/// version), as the API reports them; empty when accepted.
fn refusal(body: &[u8]) -> Vec<(String, String)> {
    match json_doc::prepare(body, 5 * 1024 * 1024) {
        Err(Refusal::Invalid(problems)) => problems.into_iter().map(|p| (p.path, p.rule.to_string())).collect(),
        Err(Refusal::TooLarge(_)) => vec![("".into(), "too_large".into())],
        Ok(p) => {
            let violations = match ubl::parse(&p.xml) {
                Ok((u, d)) => pint::check(pint::CURRENT, &u, &d),
                Err(v) => v,
            };
            let mut found: Vec<(String, String)> = errors(body, &violations)
                .as_array()
                .unwrap()
                .iter()
                .map(|e| (e["path"].as_str().unwrap_or("<none>").to_string(), e["rule"].as_str().unwrap().to_string()))
                .collect();
            if let Ok((u, _)) = ubl::parse(&p.xml)
                && let Err(v) = ubl::submission_endpoints(&u)
            {
                let path = errors(body, std::slice::from_ref(&v))[0]["path"].as_str().unwrap_or("").to_string();
                found.push((path, v.rule));
            }
            found
        }
    }
}

// ==== Property: generated documents ==============================================================================

#[test]
fn generated_documents_satisfy_our_validator_in_the_versions_they_target() {
    let mut versions = BTreeMap::new();
    for seed in 0..800 {
        let g = document(&mut Rng::new(seed), SELLER, BUYER);
        let p = prepare(&g.doc).unwrap_or_else(|e| panic!("seed {seed}: {e:?}\n{:#}", g.doc));
        for v in pint::VERSIONS {
            let found = rules(&p.xml, v);
            if g.accepted.includes(v) {
                assert!(found.is_empty(), "seed {seed} under {v}: {found:?}\n{:#}\n{}", g.doc, p.xml);
            } else {
                assert!(!found.is_empty(), "seed {seed}: valid under {v} too");
            }
        }
        assert_eq!(ubl::submission_endpoints(&ubl::parse(&p.xml).unwrap().0), Ok(()), "seed {seed}");
        assert_eq!(prepare(&g.doc).unwrap().xml, p.xml, "seed {seed}: deterministic");
        *versions.entry(format!("{:?}", g.accepted)).or_insert(0) += 1;
    }
    eprintln!("{versions:?}");
}

/// The equivalent of the XML fixtures as JSON gives the same document: same fields, same amounts.
#[test]
fn the_json_example_matches_the_xml_fixture() {
    let p = prepare(&example("standard-invoice")).unwrap();
    let (ours, _) = ubl::read(&p.xml).unwrap();
    let fixture =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/invoice-1.0.4.xml"))
            .unwrap();
    let (theirs, _) = ubl::read(&fixture).unwrap();
    assert_eq!(ours, theirs);
}

/// Writes generated documents into the directory layout of scripts/official-validate.sh --batch.
fn write_batch(dir: &Path, docs: &[(String, String, bool, bool)]) {
    for (id, xml, self_billed, credit) in docs {
        let sub = dir.join(if *self_billed { "self" } else { "billing" }).join(if *credit {
            "creditnote"
        } else {
            "invoice"
        });
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(format!("{id}.xml")), xml).unwrap();
    }
}

/// Differential: every generated document is accepted by the official XSD + Schematron of each version it
/// targets, and the official verdict equals ours for every version; so is it for the mutated documents that
/// reach the validator (their UBL is valid XML refused by rules), where the official and our rule sets must also
/// be the same. Needs Java and xmllint (make official).
#[test]
#[ignore = "requires Java and xmllint (the official artefacts): make official"]
fn generated_documents_pass_the_official_artefacts_of_both_versions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut generated: Vec<(String, Value, Option<Accepted>)> = (0..240u64)
        .map(|seed| {
            let g = document(&mut Rng::new(seed), SELLER, BUYER);
            (format!("seed-{seed}"), g.doc, Some(g.accepted))
        })
        .collect();
    for (id, doc) in half_cent_documents() {
        generated.push((id.into(), doc, Some(Accepted::Both)));
    }
    for seed in 0..40u64 {
        let g = document(&mut Rng::new(seed), SELLER, BUYER);
        for (k, (name, mutate)) in mutations().into_iter().enumerate() {
            let mut doc = g.doc.clone();
            // (How long a number may be is a limit of ours alone.)
            if name != "number too long to be stored" && !mutate(&mut doc).is_empty() && prepare(&doc).is_ok() {
                generated.push((format!("mutated-{seed}-{k}"), doc, None));
            }
        }
    }
    let mut disagreements = Vec::new();
    for version in pint::VERSIONS {
        let dir = root.join(format!(".cache/json-diff-{}-{version}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut docs = Vec::new();
        let mut accepted = BTreeMap::new();
        let mut half_cents = 0;
        for (id, doc, target) in &generated {
            let p = prepare(doc).unwrap();
            let ours = rules(&p.xml, version);
            half_cents += usize::from(!p.half_cents.is_empty());
            accepted.insert(id.clone(), (target.is_some_and(|t| t.includes(version)), ours));
            docs.push((id.clone(), p.xml, doc["self_billing"] == true, doc["kind"] == "credit_note"));
        }
        eprintln!(
            "{version}: {} documents, {half_cents} with a half-cent amount written as the 1.0.4 artefacts compute it",
            docs.len()
        );
        write_batch(&dir, &docs);
        let out = Command::new(root.join("scripts/official-validate.sh"))
            .env("PINT_AE_VERSION", version)
            .arg("--batch")
            .arg(&dir)
            .stderr(std::process::Stdio::inherit())
            .output()
            .unwrap();
        assert!(out.status.success(), "the oracle failed for {version}");
        let mut seen = 0;
        for row in String::from_utf8(out.stdout).unwrap().lines() {
            let v: Value = serde_json::from_str(row).unwrap();
            let id = v["id"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
            let official: Vec<String> =
                v["fatal"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()).collect();
            let official_ok = v["xsd"] == true && official.is_empty();
            let (targeted, ours) = &accepted[&id];
            let mut ours = ours.clone();
            ours.sort();
            seen += 1;
            if *targeted && !official_ok || official_ok != ours.is_empty() || v["xsd"] == true && official != ours {
                disagreements.push(format!("{version} {id}: targeted={targeted} ours={ours:?} official={v}"));
            }
        }
        assert_eq!(seen, generated.len(), "{version}: every document has a verdict");
        if std::env::var("JSON_DIFF_KEEP").is_err() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
    assert!(disagreements.is_empty(), "{}", disagreements.join("\n"));
}

// ==== Mutations: each refused, with the field named =============================================================

type Mutation = (&'static str, fn(&mut Value) -> String);

/// Mutations of a valid document and the field each must be refused at. A mutation that does not apply to the
/// document returns an empty path.
fn mutations() -> Vec<Mutation> {
    fn first(v: &Value, category: &str) -> Option<usize> {
        v["lines"].as_array()?.iter().position(|l| l["vat"]["category"] == category)
    }
    vec![
        ("missing currency", |v| {
            v.as_object_mut().unwrap().remove("currency");
            "currency".into()
        }),
        ("unknown currency", |v| {
            v["currency"] = json!("ZZZ");
            v["exchange_rate"] = json!("3.67");
            "currency".into()
        }),
        ("number too long to be stored", |v| {
            v["number"] = json!("N".repeat(600));
            "number".into()
        }),
        ("unknown category", |v| {
            v["lines"][0]["vat"]["category"] = json!("X");
            "lines[0].vat.category".into()
        }),
        ("exempt line without reason", |v| {
            let n = v["lines"].as_array().unwrap().len();
            let i = n - 1;
            v["lines"][i]["vat"] = json!({ "category": "E" });
            format!("lines[{i}].vat.exemption_reason_code")
        }),
        ("unit code", |v| {
            let i = v["lines"].as_array().unwrap().len() / 2;
            v["lines"][i]["unit_code"] = json!("QQQQ");
            format!("lines[{i}].unit_code")
        }),
        ("seller TRN", |v| {
            v["seller"]["trn"] = json!("123");
            "seller.trn".into()
        }),
        ("buyer TRN", |v| {
            v["buyer"]["trn"] = json!("9999");
            "buyer.trn".into()
        }),
        ("exponent number", |v| {
            v["lines"][0]["quantity"] = json!("1e3");
            "lines[0].quantity".into()
        }),
        ("decimal comma", |v| {
            v["lines"][0]["price"] = json!("12,50");
            "lines[0].price".into()
        }),
        ("unknown field", |v| {
            v["isue_date"] = json!("2026-12-15");
            "isue_date".into()
        }),
        ("stated total", |v| {
            v["totals"] = json!({ "amount_due": "1.23" });
            "totals.amount_due".into()
        }),
        ("stated line net amount", |v| {
            v["lines"][0]["net_amount"] = json!("0.01");
            "lines[0].net_amount".into()
        }),
        ("emirate", |v| {
            v["seller"]["address"]["subdivision"] = json!("XYZ");
            "seller.address.subdivision".into()
        }),
        ("buyer country", |v| {
            v["buyer"]["address"]["country"] = json!("QQ");
            "buyer.address.country".into()
        }),
        ("payment means code", |v| {
            if v.get("payment_means").is_none() {
                return String::new();
            }
            v["payment_means"][0]["code"] = json!("999");
            "payment_means[0].code".into()
        }),
        ("item description", |v| {
            let i = v["lines"].as_array().unwrap().len() - 1;
            v["lines"][i]["item"].as_object_mut().unwrap().remove("description");
            format!("lines[{i}].item.description")
        }),
        ("standard rate", |v| {
            let Some(i) = first(v, "S") else { return String::new() };
            v["lines"][i]["vat"]["rate"] = json!("7");
            format!("lines[{i}].vat.rate")
        }),
        ("foreign currency without rate", |v| {
            v["currency"] = json!("USD");
            v.as_object_mut().unwrap().remove("exchange_rate");
            "exchange_rate".into()
        }),
        ("exchange rate decimals", |v| {
            v["currency"] = json!("USD");
            v["exchange_rate"] = json!("3.6725001");
            "exchange_rate".into()
        }),
        ("impossible date", |v| {
            v["issue_date"] = json!("2026-02-30");
            "issue_date".into()
        }),
        ("endpoint without scheme", |v| {
            v["seller"]["endpoint"] = json!("1001234567");
            "seller.endpoint".into()
        }),
        ("allowance reason code", |v| {
            if v.get("allowances").is_none() {
                return String::new();
            }
            let i = v["allowances"].as_array().unwrap().len() - 1;
            v["allowances"][i]["reason_code"] = json!("ZZ9");
            format!("allowances[{i}].reason_code")
        }),
        ("line allowance reason code", |v| {
            let i = v["lines"].as_array().unwrap().len() - 1;
            v["lines"][i]["allowances"] =
                json!([{ "amount": "1.00", "reason_code": "95" }, { "amount": "1.00", "reason_code": "ZZ9" }]);
            format!("lines[{i}].allowances[1].reason_code")
        }),
        ("attachment type", |v| {
            v["attachments"] = json!([{ "id": "A", "uri": "https://a.example/x" },
                                      { "id": "B", "filename": "x.zip", "mime_code": "application/zip", "content": "UEsDBA==" }]);
            "attachments[1].mime_code".into()
        }),
        ("reverse charge without nature code", |v| {
            let Some(i) = first(v, "AE") else { return String::new() };
            v["lines"][i]["item"].as_object_mut().unwrap().remove("nature_code");
            format!("lines[{i}].item.nature_code")
        }),
        ("credit note without reason", |v| {
            if v["kind"] != "credit_note" || v["self_billing"] == true {
                return String::new();
            }
            v.as_object_mut().unwrap().remove("credit_note_reasons");
            "credit_note_reasons".into()
        }),
        ("due date on a credit note", |v| {
            if v["kind"] != "credit_note" {
                return String::new();
            }
            v["due_date"] = json!("2027-01-14");
            "due_date".into()
        }),
        ("tax point date on a credit note", |v| {
            if v["kind"] != "credit_note" || v["self_billing"] == true {
                return String::new();
            }
            v["tax_point_date"] = json!("2026-12-01");
            "tax_point_date".into()
        }),
        ("no lines", |v| {
            v["lines"] = json!([]);
            "lines".into()
        }),
        ("base quantity zero", |v| {
            v["lines"][0]["base_quantity"] = json!(0);
            "lines[0].base_quantity".into()
        }),
        ("control character", |v| {
            v["seller"]["name"] = json!("Falcon\u{1}Trading");
            "seller.name".into()
        }),
        ("blank note", |v| {
            v["note"] = json!("  ");
            "note".into()
        }),
        ("goods without classification", |v| {
            let i = v["lines"].as_array().unwrap().len() - 1;
            v["lines"][i]["item"] = json!({ "name": "Pump", "description": "Pump", "type": "G" });
            format!("lines[{i}].item.classifications")
        }),
        ("origin country", |v| {
            v["lines"][0]["item"]["origin_country"] = json!("QQ");
            "lines[0].item.origin_country".into()
        }),
        ("untyped legal registration", |v| {
            v["seller"]["legal_registration"].as_object_mut().unwrap().remove("type");
            "seller.legal_registration.type".into()
        }),
        ("uuid", |v| {
            v["uuid"] = json!("not-a-uuid");
            "uuid".into()
        }),
        ("boolean", |v| {
            v["self_billing"] = json!("yes");
            "self_billing".into()
        }),
        ("allowance amount and percentage disagree", |v| {
            v["allowances"] = json!([{ "amount": "9.99", "base_amount": "100.00", "percent": "10", "reason": "Discount",
                                       "vat": v["lines"][0]["vat"].clone() }]);
            "allowances[0].amount".into()
        }),
        ("amount with three decimals", |v| {
            v["paid_amount"] = json!("1.005");
            "paid_amount".into()
        }),
        ("seller endpoint scheme", |v| {
            v["seller"]["endpoint"] = json!("9999:1001234567");
            "seller.endpoint".into()
        }),
        ("charge reason code", |v| {
            v["charges"] = json!([{ "amount": "1.00", "reason_code": "95", "vat": v["lines"][0]["vat"].clone() }]);
            "charges[0].reason_code".into()
        }),
        ("negative price", |v| {
            let i = v["lines"].as_array().unwrap().len() - 1;
            v["lines"][i]["price"] = json!("-1");
            v["lines"][i].as_object_mut().unwrap().remove("gross_price");
            format!("lines[{i}].price")
        }),
    ]
}

#[test]
fn every_mutation_is_refused_with_the_field_named() {
    let mut checked = BTreeMap::new();
    for seed in 0..120u64 {
        let g = document(&mut Rng::new(seed), SELLER, BUYER);
        if g.accepted != Accepted::Both {
            continue;
        }
        for (name, mutate) in mutations() {
            let mut doc = g.doc.clone();
            let path = mutate(&mut doc);
            if path.is_empty() {
                continue;
            }
            let found = refusal(&serde_json::to_vec(&doc).unwrap());
            assert!(!found.is_empty(), "seed {seed}, {name}: accepted\n{doc:#}");
            assert!(
                found.iter().any(|(p, _)| *p == path),
                "seed {seed}, {name}: expected {path}, got {found:?}\n{doc:#}"
            );
            let unnamed: Vec<_> = found.iter().filter(|(p, _)| p == "<none>").collect();
            assert!(unnamed.is_empty(), "seed {seed}, {name}: rules without a field: {unnamed:?}");
            *checked.entry(name).or_insert(0) += 1;
        }
    }
    assert_eq!(checked.len(), mutations().len(), "every mutation applied at least once: {checked:?}");
}

#[test]
fn a_duplicate_key_is_refused_at_the_field() {
    let body = serde_json::to_string(&example("standard-invoice")).unwrap();
    let twice = body.replacen("\"number\":", "\"number\":\"X\",\"number\":", 1);
    assert_eq!(refusal(twice.as_bytes()), [("number".to_string(), "json-schema".to_string())]);
    let nested = body.replacen("\"unit_code\":", "\"unit_code\":\"C62\",\"unit_code\":", 1);
    assert_eq!(refusal(nested.as_bytes())[0].0, "lines[0].unit_code");
}

/// A rule that fires on several lines is reported once (as the validator does), at the first line raising it.
#[test]
fn the_first_offending_line_of_many_is_named() {
    let mut doc = example("foreign-currency");
    let line = doc["lines"][0].clone();
    doc["lines"] = Value::Array((0..37).map(|_| line.clone()).collect());
    for i in [21, 30] {
        doc["lines"][i]["unit_code"] = json!("QQQQ");
    }
    assert!(refusal(&serde_json::to_vec(&doc).unwrap()).contains(&("lines[21].unit_code".into(), "ibr-cl-23".into())));
    // Seller and buyer TRN rules share an id: the one that is wrong is named.
    let mut doc = example("standard-invoice");
    doc["buyer"]["trn"] = json!("100765432100004");
    assert_eq!(refusal(&serde_json::to_vec(&doc).unwrap()), [("buyer.trn".to_string(), "ibr-132-ae".to_string())]);
    // So is the identifier that is wrong under its scheme, not the first of those that could have been.
    for party in ["seller", "buyer"] {
        let mut doc = example("standard-invoice");
        doc[party]["identifiers"] = json!([{ "id": "123", "scheme": "0192" }]);
        let expected = (format!("{party}.identifiers[0].id"), "ibr-069".to_string());
        assert_eq!(refusal(&serde_json::to_vec(&doc).unwrap()), [expected]);
    }
}

/// A buyer has one tax number, its TRN: a TIN beside it is the one to leave out, whichever rule sees it. A seller may
/// have both.
#[test]
fn a_buyers_tin_beside_its_trn_is_the_one_too_many() {
    let mut doc = example("standard-invoice");
    let mut check = |seller: Value, buyer: Value, expected: &[(&str, &str)]| {
        (doc["seller"]["tin"], doc["buyer"]["tin"]) = (seller, buyer);
        let expected: Vec<_> = expected.iter().map(|(path, rule)| (path.to_string(), rule.to_string())).collect();
        assert_eq!(refusal(&serde_json::to_vec(&doc).unwrap()), expected);
    };
    let (seller, buyer) = ("seller.tin", "buyer.tin");
    let (one, vat, only) = ("ibr-104", "ibr-133-ae", "ibr-179-ae");
    check(json!(null), json!("1007654321"), &[(buyer, one), (buyer, vat), (buyer, only)]);
    check(json!("1001234567"), json!("1007654321"), &[(buyer, one), (buyer, only)]);
    check(json!("1001234567"), json!(null), &[]);
    check(json!("123"), json!(null), &[(seller, vat), (seller, "ibr-148-ae")]);
    check(json!("123"), json!("1007654321"), &[(buyer, one), (seller, vat), (seller, "ibr-148-ae"), (buyer, only)]);
    // A large document is not searched: what could be the seller's fault as well has no field then.
    let scan = "AAAA".repeat(150_000);
    doc["attachments"] = json!([{ "id": "A", "filename": "a.pdf", "mime_code": "application/pdf", "content": scan }]);
    (doc["seller"]["tin"], doc["buyer"]["tin"]) = (json!(null), json!("1007654321"));
    let expected = [(buyer, one), ("<none>", vat), (buyer, only)].map(|(path, rule)| (path.into(), rule.into()));
    assert_eq!(refusal(&serde_json::to_vec(&doc).unwrap()), expected);
}

// ==== Totals and rounding =========================================================================================

fn totals(doc: &Value) -> Value {
    serde_json::to_value(prepare(doc).unwrap().totals).unwrap()
}

fn one_line(quantity: &str, price: &str, base_quantity: Option<&str>) -> Value {
    let mut doc = example("standard-invoice");
    doc.as_object_mut().unwrap().remove("totals");
    doc["lines"][0]["quantity"] = json!(quantity);
    doc["lines"][0]["price"] = json!(price);
    if let Some(b) = base_quantity {
        doc["lines"][0]["base_quantity"] = json!(b);
    }
    doc
}

#[test]
fn line_amounts_round_half_up_at_the_boundary() {
    // 3 × 0.335 = 1.005 → 1.01; VAT 5 % of 1.01 = 0.0505 → 0.05.
    let t = totals(&one_line("3", "0.335", None));
    assert_eq!((t["line_total"].as_str(), t["vat_total"].as_str()), (Some("1.01"), Some("0.05")));
    // 1 × 0.10 at 5 % = 0.005 VAT → 0.01 (half up).
    assert_eq!(totals(&one_line("1", "0.10", None))["vat_total"], "0.01");
    // 1 × 0.09 at 5 % = 0.0045 → 0.00.
    assert_eq!(totals(&one_line("1", "0.09", None))["vat_total"], "0.00");
    // Price per base quantity: 7 × 10 / 3 = 23.333… → 23.33.
    assert_eq!(totals(&one_line("7", "10", Some("3")))["line_total"], "23.33");
    // A just-below-half quotient stays down: 1 × 0.0149999 / 1 = 0.0149999 → 0.01.
    assert_eq!(totals(&one_line("1", "0.0149999", None))["line_total"], "0.01");
    // Negative quantities (a correcting line) round towards +∞ at the half: -1 × 1.005 = -1.005 → -1.00.
    let mut doc = one_line("-1", "1.005", None);
    doc["lines"].as_array_mut().unwrap().push(one_line("10", "1", None)["lines"][0].clone());
    let t = totals(&doc);
    assert_eq!((t["line_total"].as_str(), t["vat_total"].as_str()), (Some("9.00"), Some("0.45")));
}

#[test]
fn vat_is_computed_per_category_not_per_line() {
    // 100 lines of 0.10 at 5 %: per line VAT would be 100 × 0.01 = 1.00; per category 5 % of 10.00 = 0.50.
    let mut doc = one_line("1", "0.10", None);
    let line = doc["lines"][0].clone();
    doc["lines"] = Value::Array(vec![line; 100]);
    let t = totals(&doc);
    assert_eq!(
        (t["line_total"].as_str(), t["vat_total"].as_str(), t["amount_due"].as_str()),
        (Some("10.00"), Some("0.50"), Some("10.50"))
    );
    let p = prepare(&doc).unwrap();
    for v in pint::VERSIONS {
        assert!(rules(&p.xml, v).is_empty(), "{v}");
    }
}

#[test]
fn foreign_currency_with_allowances_and_charges() {
    let t = totals(&example("foreign-currency"));
    assert_eq!(
        t,
        json!({ "line_total": "1832.00", "allowance_total": "38.00", "charge_total": "45.00", "total_without_vat": "1839.00",
                "vat_total": "79.45", "total_with_vat": "1918.45", "amount_due": "1918.45", "vat_total_aed": "291.78",
                "total_with_vat_aed": "7045.51",
                "vat_breakdown": [{ "category": "S", "rate": "5", "taxable_amount": "1589.00", "tax_amount": "79.45" },
                                  { "category": "Z", "rate": "0", "taxable_amount": "250.00", "tax_amount": "0.00" }] })
    );
    // Stating them all is accepted; a breakdown group too many or missing is named.
    let mut doc = example("foreign-currency");
    doc["totals"] = t.clone();
    assert!(prepare(&doc).is_ok());
    doc["totals"]["vat_breakdown"].as_array_mut().unwrap().pop();
    assert_eq!(refusal(&serde_json::to_vec(&doc).unwrap())[0].0, "totals.vat_breakdown");
    doc["totals"]["vat_breakdown"] = json!([{ "category": "S", "rate": "5.00", "taxable_amount": "1589", "tax_amount": "79.46" },
                                             { "category": "Z", "taxable_amount": "250.00", "tax_amount": "0" },
                                             { "category": "E", "taxable_amount": "1.00", "tax_amount": "0" }]);
    let found = refusal(&serde_json::to_vec(&doc).unwrap());
    let paths: Vec<_> = found.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["totals.vat_breakdown[0].tax_amount", "totals.vat_breakdown[2]"]);
    // An AED document has no AED totals to state.
    let mut aed = example("standard-invoice");
    aed["totals"] = json!({ "vat_total_aed": "50.00" });
    assert_eq!(refusal(&serde_json::to_vec(&aed).unwrap())[0].0, "totals.vat_total_aed");
}

#[test]
fn the_aed_amounts_of_a_foreign_document_round_half_up() {
    // 1 × 0.10 USD at 3.6725: VAT 0.01 USD (0.005 up) → 0.036725 AED → 0.04; total 0.11 USD → 0.403975 → 0.40.
    let mut doc = one_line("1", "0.10", None);
    doc["currency"] = json!("USD");
    doc["exchange_rate"] = json!("3.6725");
    let t = totals(&doc);
    assert_eq!((t["vat_total_aed"].as_str(), t["total_with_vat_aed"].as_str()), (Some("0.04"), Some("0.40")));
    let p = prepare(&doc).unwrap();
    assert!(p.xml.contains("<cbc:Amount currencyID=\"AED\">0.40</cbc:Amount>"), "BTAE-10 in AED");
    for v in pint::VERSIONS {
        assert!(rules(&p.xml, v).is_empty(), "{v}");
    }
}

/// Amounts at an exact half cent that PINT AE 1.0.4's artefacts (XPath doubles) round down: 25 × 1881.5954 =
/// 47039.885 and 50 % of 1.15 = 0.575.
fn half_cent_documents() -> Vec<(&'static str, Value)> {
    let line = one_line("25", "1881.5954", None);
    let mut allowance = one_line("10", "10", None);
    allowance["allowances"] = json!([{ "base_amount": "1.15", "percent": "50", "reason": "Discount", "reason_code": "95",
                                       "vat": { "category": "S", "rate": "5" } }]);
    vec![("half-cent-line", line), ("half-cent-allowance", allowance)]
}

#[test]
fn half_cents_are_written_as_both_releases_artefacts_accept() {
    let [(_, line), (_, allowance)] = <[_; 2]>::try_from(half_cent_documents()).unwrap();
    let p = prepare(&line).unwrap();
    assert_eq!(p.half_cents, ["lines[0].net_amount"]);
    assert!(p.xml.contains("<cbc:LineExtensionAmount currencyID=\"AED\">47039.88<"));
    for v in pint::VERSIONS {
        assert_eq!(rules(&p.xml, v), Vec::<String>::new(), "{v}");
    }
    // Exact rounding is accepted when the client states it, and then written.
    for stated in [json!({ "line_total": "47039.89" }), json!({ "line_total": "47039.88" })] {
        let mut doc = line.clone();
        doc["totals"] = stated.clone();
        assert_eq!(serde_json::to_value(prepare(&doc).unwrap().totals).unwrap()["line_total"], stated["line_total"]);
    }
    let mut doc = line.clone();
    doc["lines"][0]["net_amount"] = json!("47039.89");
    assert!(prepare(&doc).unwrap().xml.contains(">47039.89<"));
    let p = prepare(&allowance).unwrap();
    assert_eq!(p.half_cents, ["allowances[0].amount"]);
    assert!(p.xml.contains("<cbc:Amount currencyID=\"AED\">0.57</cbc:Amount>"));
    for v in pint::VERSIONS {
        assert_eq!(rules(&p.xml, v), Vec::<String>::new(), "{v}");
    }
    let mut doc = allowance.clone();
    doc["allowances"][0]["amount"] = json!("0.58");
    assert!(
        prepare(&doc).unwrap().xml.contains("<cbc:Amount currencyID=\"AED\">0.58</cbc:Amount>"),
        "the exact amount, stated"
    );
}

/// 1500 random lines: each line is rounded on its own (half up, or a cent down where PINT AE 1.0.4's artefacts
/// round a half cent down, `half_cents`), the total is their exact sum, the exact-rounding total stated by a
/// client is accepted too, and both releases accept the result.
#[test]
fn many_lines_add_up_exactly() {
    let mut r = Rng::new(7);
    let mut doc = example("standard-invoice");
    doc.as_object_mut().unwrap().remove("totals");
    let base = doc["lines"][0].clone();
    let mut lines = Vec::new();
    let mut exact_total = D::ZERO;
    for _ in 0..1500 {
        let mut l = base.clone();
        let q = r.decimal(100, 2);
        let p = r.decimal(1000, 3);
        exact_total += (q.parse::<D>().unwrap() * p.parse::<D>().unwrap())
            .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
        l["quantity"] = json!(q);
        l["price"] = json!(p);
        lines.push(l);
    }
    doc["lines"] = Value::Array(lines);
    let p = prepare(&doc).unwrap();
    let ours: D = serde_json::to_value(&p.totals).unwrap()["line_total"].as_str().unwrap().parse().unwrap();
    let written: D = p
        .xml
        .split("<cbc:LineExtensionAmount currencyID=\"AED\">")
        .skip(2)
        .map(|x| x.split('<').next().unwrap().parse::<D>().unwrap())
        .sum();
    assert_eq!(ours, written, "the total is the sum of the lines as written");
    assert!(!p.half_cents.is_empty(), "this sample has half-cent lines");
    assert_eq!(exact_total - ours, D::new(p.half_cents.len() as i64, 2), "each one a cent below exact rounding");
    for v in pint::VERSIONS {
        let found: Vec<_> = rules(&p.xml, v).into_iter().filter(|r| *v == pint::CURRENT || r != "ibr-147-ae").collect();
        assert!(found.is_empty(), "{v}: {found:?}");
    }
    // A client whose totals follow exact rounding throughout gets exactly those.
    doc["totals"] = json!({ "line_total": format!("{exact_total:.2}") });
    let exact = prepare(&doc).unwrap();
    assert!(exact.half_cents.is_empty());
    assert!(rules(&exact.xml, pint::CURRENT).is_empty());
}

#[test]
fn amounts_too_large_to_calculate_are_refused_not_a_panic() {
    let doc = one_line("9999999999999999999", "9999999999999999999", None);
    assert_eq!(refusal(&serde_json::to_vec(&doc).unwrap())[0].0, "lines[0].quantity");
    let mut doc = one_line("1", "1", None);
    doc["paid_amount"] = json!("-79228162514264337593543950335");
    assert!(!refusal(&serde_json::to_vec(&doc).unwrap()).is_empty());
}

// ==== EN 16931 ====================================================================================================

const EN16931: [&str; 3] = ["bis-billing-3", "xrechnung", "nlcius"];

/// Path and message of each problem that a document is refused with before any UBL is written.
fn problems(doc: &Value) -> Vec<(String, String)> {
    match prepare(doc) {
        Err(Refusal::Invalid(p)) => p.into_iter().map(|p| (p.path, p.message)).collect(),
        Err(Refusal::TooLarge(n)) => panic!("{n}"),
        Ok(_) => vec![],
    }
}

fn paths(doc: &Value) -> Vec<String> {
    problems(doc).into_iter().map(|(path, _)| path).collect()
}

fn decimal(s: &str) -> D {
    s.parse().unwrap()
}

/// The figures of a generated document, calculated here once more from the guide's words: rounded with halves away
/// from zero, line by line and group by group.
#[test]
fn generated_en16931_documents_are_valid_ubl_with_exact_amounts() {
    let away = |x: D| x.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    let number = |v: &Value| v.as_str().map(decimal);
    let mut seen = BTreeSet::new();
    let mut mixed = 0;
    for seed in 0..900u64 {
        let specification = EN16931[seed as usize % 3];
        let doc = european(&mut Rng::new(seed), specification);
        let p = prepare(&doc).unwrap_or_else(|e| panic!("seed {seed}: {e:?}\n{doc:#}"));
        let (u, xml) = ubl::parse(&p.xml).unwrap_or_else(|e| panic!("seed {seed}: {e:?}\n{}", p.xml));
        let spec = u.spec().unwrap();
        assert_eq!((spec.name, u.self_billed), (specification, doc["self_billing"] == true), "seed {seed}");
        assert_eq!(
            (fiscenvo_asp::spec::check(spec, &u), ubl::submission_endpoints(&u)),
            (vec![], Ok(())),
            "seed {seed}"
        );
        let empty = vec![];
        let list = |v: &Value, key: &str| v[key].as_array().unwrap_or(&empty).clone();
        let adjusted = |a: &Value| match number(&a["amount"]) {
            Some(amount) => amount,
            None => away(number(&a["base_amount"]).unwrap() * number(&a["percent"]).unwrap() / D::ONE_HUNDRED),
        };
        let sum = |v: &Value, key: &str| list(v, key).iter().map(adjusted).sum::<D>();
        let mut groups: BTreeMap<(String, D), D> = BTreeMap::new();
        let mut group = |vat: &Value, amount: D| {
            let category = vat["category"].as_str().unwrap().to_string();
            seen.insert(category.clone());
            let taxed = matches!(category.as_str(), "S" | "L" | "M");
            let rate = if taxed { number(&vat["rate"]).unwrap().normalize() } else { D::ZERO };
            *groups.entry((category, rate)).or_default() += amount;
        };
        let mut lines = D::ZERO;
        for l in list(&doc, "lines") {
            let base = number(&l["base_quantity"]).unwrap_or(D::ONE);
            let gross = away(number(&l["quantity"]).unwrap() * number(&l["price"]).unwrap() / base);
            let net = gross + sum(&l, "charges") - sum(&l, "allowances");
            lines += net;
            group(&l["vat"], net);
        }
        list(&doc, "allowances").iter().for_each(|a| group(&a["vat"], -adjusted(a)));
        list(&doc, "charges").iter().for_each(|c| group(&c["vat"], adjusted(c)));
        let breakdown: BTreeMap<(String, D), (D, D)> = groups
            .into_iter()
            .map(|((category, rate), taxable)| {
                let vat = away(taxable * rate / D::ONE_HUNDRED);
                ((category, rate), (taxable, vat))
            })
            .collect();
        let vat: D = breakdown.values().map(|(_, vat)| vat).sum();
        let without = lines + sum(&doc, "charges") - sum(&doc, "allowances");
        let (paid, rounding) = (number(&doc["paid_amount"]), number(&doc["rounding_amount"]));
        let due = without + vat - paid.unwrap_or_default() + rounding.unwrap_or_default();
        let ours = &p.totals;
        assert_eq!(
            [ours.line_total, ours.total_without_vat, ours.vat_total, ours.amount_due].map(|m| m.unwrap().0),
            [lines, without, vat, due],
            "seed {seed}\n{doc:#}"
        );
        let written = ours
            .vat_breakdown
            .iter()
            .flatten()
            .map(|b| ((b.category.code().to_string(), b.rate.unwrap().0), (b.taxable_amount.0, b.tax_amount.0)));
        let written: BTreeMap<_, _> = written.collect();
        assert_eq!(written, breakdown, "seed {seed}");
        assert_eq!((u.tax_exclusive, u.payable), (without, Some(due)), "seed {seed}");
        assert_eq!((p.half_cents.len(), u.uuid.as_str()), (0, ""), "nothing of PINT AE's");
        // Each line goes out with its identifier, or else the number of its place, and no two with the same.
        let place = |(i, l): (usize, &Value)| l["id"].as_str().map_or((i + 1).to_string(), str::to_string);
        let ids: Vec<_> = list(&doc, "lines").iter().enumerate().map(place).collect();
        let lines = xml.children(xml.root).filter(|n| xml.el(*n).local.ends_with("Line"));
        let written: Vec<_> = lines.map(|n| xml.text(xml.child(n, ubl::CBC, "ID").unwrap())).collect();
        assert_eq!((&written, ids.iter().collect::<BTreeSet<_>>().len()), (&ids, ids.len()), "seed {seed}");
        let given = list(&doc, "lines").iter().filter(|l| l.get("id").is_some()).count();
        mixed += usize::from((1..ids.len()).contains(&given));
        // A client that states the same figures is not contradicted.
        let mut stated = doc.clone();
        stated["totals"] = serde_json::to_value(ours).unwrap();
        assert_eq!(prepare(&stated).unwrap().xml, p.xml, "seed {seed}");
    }
    assert_eq!(seen.len(), 9, "every category: {seen:?}");
    assert!(mixed > 200, "lines with and without an identifier in one document: {mixed}");
}

/// Takes `path` (`lines[].item.name`) out of the first catalogue and puts it into `doc`.
fn transplant(doc: &mut Value, catalogue: &Value, path: &str) {
    let mut source = catalogue;
    let mut target = doc;
    for step in path.split('.') {
        let (key, each) = step.strip_suffix("[]").map_or((step, false), |k| (k, true));
        source = &source[key];
        // (Not there yet: with what else its object needs, which the other specification has too.)
        if target.get(key).is_none_or(Value::is_null) || !(source.is_object() || each) {
            target[key] = source.clone();
        }
        target = &mut target[key];
        if each {
            source = &source[0];
            target = &mut target[0];
        }
    }
}

/// Which fields each specification has says its catalogue: one that only the other catalogue knows is refused by its
/// name, and the schema says whose it is.
#[test]
fn a_field_of_another_specification_is_refused_by_its_name() {
    let catalogue = |text: &str| -> Value { serde_json::from_str(text).unwrap() };
    let (uae, en16931) = (catalogue(json_doc::FIELDS), catalogue(json_doc::FIELDS_EN16931));
    let of = |v: &Value| {
        let mut all = Vec::new();
        value_paths(v, "", &mut all);
        all.into_iter().collect::<BTreeSet<_>>()
    };
    let schema: Value = serde_json::from_str(json_doc::SCHEMA).unwrap();
    for (name, own, foreign, from, says) in [
        ("standard-invoice", &uae, &en16931, "EN 16931 only", "pint-ae"),
        ("bis-billing-3", &en16931, &uae, "PINT AE only", "bis-billing-3"),
        ("xrechnung", &en16931, &uae, "PINT AE only", "xrechnung"),
        ("nlcius", &en16931, &uae, "PINT AE only", "nlcius"),
    ] {
        let (own, foreign_paths) = (of(own), of(foreign));
        let only: BTreeSet<_> = foreign_paths.difference(&own).collect();
        let mut checked = 0;
        for path in &only {
            // With an object goes what is in it.
            if path.rsplit_once('.').is_some_and(|(parent, _)| only.contains(&parent.to_string())) {
                continue;
            }
            let path = path.as_str();
            let mut doc = example(name);
            transplant(&mut doc, foreign, path);
            if path == "out_of_scope" {
                doc[path] = json!(true);
            }
            let concrete = path.replace("[]", "[0]");
            let found = problems(&doc);
            let refused = found.iter().find(|(p, _)| *p == concrete);
            let (_, message) = refused.unwrap_or_else(|| panic!("{name} with {path}: {found:?}\n{doc:#}"));
            assert!(message.starts_with(&format!("{concrete} is not a field of {says}")), "{message}");
            checked += 1;
            // (The seller's is everybody's.)
            if path != "buyer.legal_form" {
                let description = describe(&schema, path);
                assert!(description.starts_with(from), "the schema does not say whose {path} is: {description}");
            }
        }
        assert!(checked > 7, "{name}: {checked}");
    }
    for path in of(&uae).intersection(&of(&en16931)) {
        let description = describe(&schema, path);
        assert!(
            !description.contains("PINT AE only") && !description.contains("EN 16931 only"),
            "{path}: {description}"
        );
    }
    // Categories, and the document types.
    let mut doc = example("standard-invoice");
    doc["lines"][0]["vat"] = json!({ "category": "K" });
    assert_eq!(problems(&doc)[0].1, "lines[0].vat.category K is not a category of pint-ae");
    let mut doc = example("bis-billing-3");
    doc["allowances"][0]["vat"] = json!({ "category": "N", "rate": "21" });
    assert_eq!(problems(&doc)[0].1, "allowances[0].vat.category N is not a category of bis-billing-3");
    for name in ["xrechnung", "nlcius"] {
        let mut doc = example(name);
        doc["self_billing"] = json!(true);
        assert_eq!(
            problems(&doc),
            [("self_billing".into(), format!("self_billing {name} has no self-billing document"))]
        );
    }
    let mut doc = example("bis-billing-3");
    doc["buyer"]["tax_registration_id"] = json!("1");
    assert_eq!(paths(&doc), ["buyer.tax_registration_id"], "the seller's only (BT-32)");
    // Left out, or null: PINT AE, as ever.
    let mut doc = example("standard-invoice");
    let xml = prepare(&doc).unwrap().xml;
    for same in [json!(null), json!("pint-ae")] {
        doc["specification"] = same;
        assert_eq!(prepare(&doc).unwrap().xml, xml);
    }
    // What a generated client writes out though nobody gave it.
    let mut bis = example("bis-billing-3");
    let xml = prepare(&bis).unwrap().xml;
    (bis["self_billing"], bis["out_of_scope"]) = (json!(false), json!(false));
    assert_eq!(prepare(&bis).unwrap().xml, xml);
    doc["specification"] = json!("pint-sg");
    let (path, message) = problems(&doc).remove(0);
    assert_eq!(path, "specification");
    assert!(message.contains("must be one of pint-ae, bis-billing-3, xrechnung, nlcius"), "{message}");
}

/// A service that does not exchange the specification names those that a JSON document can have instead.
#[test]
fn a_specification_that_is_not_exchanged_is_refused_with_those_that_are() {
    let refused = |enabled: &[&'static str]| {
        let enabled = fiscenvo_asp::spec::parse_list(enabled.iter().copied()).unwrap();
        let body = serde_json::to_vec(&example("standard-invoice")).unwrap();
        match json_doc::prepare_in(&enabled, &body, usize::MAX) {
            Err(Refusal::Invalid(p)) => p.into_iter().map(|p| (p.rule, p.path, p.message)).collect::<Vec<_>>(),
            other => panic!("{:?}", other.map(|p| p.xml)),
        }
    };
    for (enabled, instead) in
        [(&["pint-my", "bis-billing-3", "nlcius"][..], "only bis-billing-3, nlcius"), (&["pint-my"], "send UBL")]
    {
        let message = format!("specification pint-ae is not exchanged by this service: {instead}");
        assert_eq!(refused(enabled), [("asp-specification", "specification".to_string(), message)]);
    }
}

/// The schema's description of the field at `path`.
fn describe(schema: &Value, path: &str) -> String {
    let mut node = schema;
    for step in path.split('.') {
        let (key, each) = step.strip_suffix("[]").map_or((step, false), |k| (k, true));
        node = &node["properties"][key];
        if each {
            node = &node["items"];
        }
        if let Some(r) = node["$ref"].as_str().filter(|_| !path.ends_with(step)) {
            node = &schema["$defs"][r.rsplit('/').next().unwrap()];
        }
    }
    node["description"].as_str().unwrap_or_default().to_string()
}

/// Each reason why no VAT is charged goes into the breakdown once; what the category says itself is filled in.
#[test]
fn reasons_without_vat_go_into_the_breakdown() {
    let base = example("bis-billing-3");
    let with = |vats: &[Value]| {
        let mut doc = base.clone();
        doc.as_object_mut().unwrap().remove("allowances");
        let line = doc["lines"][0].clone();
        doc["lines"] = vats
            .iter()
            .map(|v| {
                let mut l = line.clone();
                l["vat"] = v.clone();
                l
            })
            .collect();
        doc
    };
    let reason = |doc: &Value| {
        let xml = prepare(doc).unwrap_or_else(|e| panic!("{e:?}")).xml;
        let (breakdown, lines) = xml.split_once("<cac:LegalMonetaryTotal>").unwrap();
        assert!(!lines.contains("TaxExemption"), "not on the lines: {lines}");
        let of = |tag: &str| {
            let (open, close) = (format!("<cbc:{tag}>"), format!("</cbc:{tag}>"));
            let all: Vec<_> =
                breakdown.split(&open).skip(1).map(|x| x.split(&close).next().unwrap().to_string()).collect();
            all.join("|")
        };
        (of("TaxExemptionReasonCode"), of("TaxExemptionReason"))
    };
    let own = |code: &str, text: &str| (code.to_string(), text.to_string());
    for (category, code) in [("AE", "VATEX-EU-AE"), ("K", "VATEX-EU-IC"), ("G", "VATEX-EU-G"), ("O", "VATEX-EU-O")] {
        assert_eq!(reason(&with(&[json!({ "category": category })])), own(code, ""));
        // The words that a country's law asks for stand alone.
        let words = json!({ "category": category, "exemption_reason": "Steuerfrei" });
        assert_eq!(reason(&with(&[json!({ "category": category }), words])), own("", "Steuerfrei"));
    }
    let mut dutch = example("nlcius");
    dutch["lines"][0]["vat"] = json!({ "category": "AE" });
    assert_eq!(reason(&dutch), own("", "Reverse charge"), "NLCIUS recommends no codes (BR-NL-35)");
    // Given with one line, it is the reason of all; two different ones do not fit into one breakdown.
    let exempt = json!({ "category": "E", "exemption_reason_code": "VATEX-EU-132-1I" });
    let silent = json!({ "category": "E" });
    assert_eq!(reason(&with(&[silent.clone(), exempt.clone()])), own("VATEX-EU-132-1I", ""));
    let other = json!({ "category": "E", "exemption_reason": "Insurance" });
    assert_eq!(paths(&with(&[exempt.clone(), silent.clone(), other])), ["lines[2].vat.exemption_reason"]);
    // The same code once with words and once without is one reason; other words, or another code, are another one.
    let of =
        |code: &str, words: &str| json!({ "category": "E", "exemption_reason_code": code, "exemption_reason": words });
    let (education, courses) = (of("VATEX-EU-132-1I", "Education"), of("VATEX-EU-132-1I", "Courses"));
    for one in [[&exempt, &education, &exempt], [&education, &exempt, &silent]] {
        assert_eq!(reason(&with(&one.map(Value::clone))), own("VATEX-EU-132-1I", "Education"));
    }
    for (last, field) in [(courses, "exemption_reason"), (of("VATEX-EU-132-1J", "Education"), "exemption_reason_code")]
    {
        let vats = [exempt.clone(), education.clone(), last];
        assert_eq!(paths(&with(&vats)), [format!("lines[2].vat.{field}")]);
    }
    // So are the same words once with a code and once without; a code in small letters, as the published rules read it
    // too, is the same code. What has nothing in common is not one.
    let words = json!({ "category": "E", "exemption_reason": "Education" });
    let small = |words: &str| of("vatex-eu-132-1i", words);
    for one in [
        [&education, &words, &silent],
        [&words, &education, &exempt],
        [&exempt, &small("Education"), &words],
        [&exempt, &words, &education],
    ] {
        assert_eq!(reason(&with(&one.map(Value::clone))), own("VATEX-EU-132-1I", "Education"));
    }
    assert_eq!(paths(&with(&[education, small("Courses")])), ["lines[1].vat.exemption_reason"]);
    assert_eq!(paths(&with(&[words, exempt])), ["lines[1].vat.exemption_reason_code"]);
    let standard = json!({ "category": "S", "rate": "21" });
    assert_eq!(paths(&with(&[standard, silent])), ["lines[1].vat.exemption_reason_code"]);
    let taxed = json!({ "category": "S", "rate": "21", "exemption_reason_code": "VATEX-EU-132-1I" });
    assert_eq!(paths(&with(&[taxed])), ["lines[0].vat.exemption_reason_code"]);
    for category in ["S", "L", "M"] {
        assert_eq!(paths(&with(&[json!({ "category": category })])), ["lines[0].vat.rate"]);
    }
}

/// The category says why there is no VAT, or its code does: not two different things.
#[test]
fn a_category_takes_no_reason_of_another_one() {
    let refused = |category: &str, code: &str| {
        let mut doc = example("bis-billing-3");
        doc.as_object_mut().unwrap().remove("allowances");
        doc["lines"][0]["vat"] = json!({ "category": category, "exemption_reason_code": code });
        doc["lines"] = json!([doc["lines"][0]]);
        EN16931.map(|name| {
            doc["specification"] = json!(name);
            let found = problems(&doc).into_iter().filter(|(path, _)| path.contains(".vat."));
            found.map(|(path, message)| format!("{path}|{message}")).collect::<Vec<_>>().join("\n")
        })
    };
    for (category, code, says) in [
        ("K", "VATEX-EU-132-1I", "VATEX-EU-IC is the one of category K"),
        // (The published rules read a code in any case.)
        ("K", "vatex-eu-132-1i", "VATEX-EU-IC is the one of category K"),
        ("K", "VATEX-EU-AE", "VATEX-EU-AE is the one of category AE"),
        ("G", "VATEX-EU-146-1E", "VATEX-EU-G is the one of category G"),
        ("AE", "VATEX-EU-D", "VATEX-EU-AE is the one of category AE"),
        ("O", "VATEX-EU-79-C", "VATEX-EU-O is the one of category O"),
        ("E", "VATEX-EU-G", "VATEX-EU-G is the one of category G"),
        // Nor what a country exempts at home.
        ("K", "VATEX-FR-FRANCHISE", "VATEX-EU-IC is the one of category K"),
        ("G", "vatex-fr-franchise", "VATEX-EU-G is the one of category G"),
        ("K", "VATEX-ES-IVA20", "VATEX-EU-IC is the one of category K"),
        ("K", "VATEX-ES-IVA21", "VATEX-EU-IC is the one of category K"),
        ("G", "VATEX-ES-IVA25", "VATEX-EU-G is the one of category G"),
        ("AE", "VATEX-FR-FRANCHISE", "VATEX-EU-AE is the one of category AE"),
        ("AE", "VATEX-ES-N2", "VATEX-EU-AE is the one of category AE"),
        ("O", "VATEX-FR-FRANCHISE", "VATEX-EU-O is the one of category O"),
        ("O", "vatex-fr-ae", "VATEX-EU-O is the one of category O"),
    ] {
        let path = "lines[0].vat.exemption_reason_code";
        let expected = format!("{path}|{path} does not go with category {category}: {says}");
        assert_eq!(refused(category, code), [&expected; 3].map(String::clone), "{category} {code}");
    }
    for (category, code) in [
        ("K", "VATEX-EU-IC"),
        ("G", "VATEX-EU-G"),
        ("AE", "vatex-eu-ae"),
        ("O", "VATEX-EU-O"),
        ("E", "VATEX-EU-132-1I"),
        ("E", "VATEX-EU-J"),
        ("E", "VATEX-FR-FRANCHISE"),
        // A country has its own.
        ("AE", "VATEX-FR-AE"),
        ("O", "VATEX-ES-N1"),
        ("O", "VATEX-ES-N2"),
        ("K", "vatex-es-iva25"),
        ("G", "VATEX-ES-IVA21"),
        ("G", "VATEX-ES-IVA22"),
        ("G", "VATEX-ES-IGIC11"),
        ("G", "VATEX-ES-IGIC12"),
        ("G", "VATEX-ES-IPSI8"),
    ] {
        assert_eq!(refused(category, code), [""; 3], "{category} {code}");
    }
}

/// An identifier names one line (BT-126), and a line that has none goes out with the number of its place.
#[test]
fn an_identifier_names_one_line() {
    let with = |name: &str, ids: [Option<&str>; 3]| {
        let mut doc = example(name);
        doc.as_object_mut().unwrap().remove("totals");
        let line = |id| {
            let mut line = doc["lines"][0].clone();
            line["id"] = json!(id);
            line
        };
        doc["lines"] = ids.map(line).into();
        doc
    };
    for (ids, refused) in [
        ([Some("2"), None, None], Some(0)),
        ([None, None, Some("1")], Some(2)),
        ([Some("A"), None, Some("A")], Some(2)),
        ([None; 3], None),
        // In whose places no line is that has none.
        ([Some("2"), Some("1"), None], None),
        ([Some("01"), None, Some("a")], None),
    ] {
        for name in ["bis-billing-3", "bis-credit-note", "bis-self-billing", "xrechnung", "nlcius"] {
            let expected: Vec<_> = refused.iter().map(|i| format!("lines[{i}].id")).collect();
            assert_eq!(paths(&with(name, ids)), expected, "{name}: {ids:?}");
        }
        assert_eq!(problems(&with("standard-invoice", ids)), [], "PINT AE: {ids:?}");
    }
}

/// An intra-community supply has a date (BR-IC-11). That VAT is due at the delivery, says a code, is none.
#[test]
fn an_intra_community_supply_has_a_date() {
    let mut doc = example("bis-intra-community");
    doc["delivery"].as_object_mut().unwrap().remove("date");
    doc.as_object_mut().unwrap().remove("billing_period");
    assert_eq!(paths(&doc), ["delivery.date"]);
    doc["tax_point_date_code"] = json!("35");
    assert_eq!(paths(&doc), ["delivery.date"]);
    for period in [json!({ "start_date": "2026-11-01" }), json!({ "end_date": "2026-11-30" })] {
        doc["billing_period"] = period;
        assert_eq!(problems(&doc), []);
    }
    // Also where only a charge is in the category.
    let mut doc = example("bis-billing-3");
    doc.as_object_mut().unwrap().remove("delivery");
    assert_eq!(problems(&doc), []);
    doc["charges"] = json!([{ "amount": "1", "reason": "Freight", "vat": { "category": "K" } }]);
    assert_eq!(paths(&doc), ["delivery.date"]);
}

/// What the buyer issues instead of the seller goes out in the buyer's name: with `self_billing`, which XRechnung and
/// NLCIUS do not have.
#[test]
fn a_type_code_of_self_billing_needs_self_billing() {
    for (name, instead) in [
        ("bis-billing-3", ""),
        ("xrechnung", " in bis-billing-3, which has such documents"),
        ("nlcius", " in bis-billing-3, which has such documents"),
    ] {
        let mut doc = example(name);
        for code in ["389", "471", "473", "500", "501", "527", "261", "502"] {
            doc["type_code"] = json!(code);
            let message = format!("type_code {code} is of a document that the buyer issues: use self_billing{instead}");
            assert_eq!(problems(&doc), [("type_code".to_string(), message)], "{name}");
        }
        for code in ["380", "384", "472"] {
            doc["type_code"] = json!(code);
            assert_eq!(problems(&doc), [], "{name} {code}");
        }
    }
    let mut doc = example("bis-self-billing");
    let xml = prepare(&doc).unwrap().xml;
    doc["type_code"] = json!("389");
    assert_eq!(prepare(&doc).unwrap().xml, xml);
}

/// VAT is asked for in both currencies, or taken back in both.
#[test]
fn the_vat_in_another_currency_has_the_sign_of_the_documents() {
    for name in EN16931 {
        let mut doc = example(name);
        doc["currency"] = json!("USD");
        let mut check = |vat: &str, refused: bool| {
            doc["vat_accounting"] = json!({ "currency": "EUR", "vat_total": vat });
            let expected = if refused { vec!["vat_accounting.vat_total"] } else { vec![] };
            assert_eq!(paths(&doc), expected, "{name}: {vat} of {}", doc["lines"][0]["quantity"]);
            doc["lines"].as_array_mut().unwrap().iter_mut().for_each(|line| {
                let quantity = line["quantity"].as_str().unwrap();
                let turned = quantity.strip_prefix('-').map_or(format!("-{quantity}"), str::to_string);
                line["quantity"] = json!(turned);
            });
        };
        // (Each on the invoice, then on the same one turned around.)
        for (vat, invoice, turned) in [("150.00", false, true), ("-150.00", true, false), ("0", false, false)] {
            check(vat, invoice);
            check(vat, turned);
        }
    }
}

/// A scheme says nothing without its identifier: UBL has it nowhere.
#[test]
fn the_scheme_of_a_payees_registration_needs_the_registration() {
    let mut doc = example("bis-intra-community");
    doc["payee"]["legal_registration_scheme"] = json!("0208");
    assert_eq!(problems(&doc), []);
    doc["payee"].as_object_mut().unwrap().remove("legal_registration_id");
    let message = "payee.legal_registration_scheme needs legal_registration_id";
    assert_eq!(problems(&doc), [("payee.legal_registration_scheme".to_string(), message.to_string())]);
}

/// Each group that a client states is one of ours, with our rate too where the category is one group whatever its rate.
#[test]
fn a_stated_vat_breakdown_is_ours_group_by_group() {
    let mut doc = example("bis-intra-community");
    let taxable = prepare(&doc).unwrap().totals.vat_breakdown.unwrap()[0].taxable_amount.0.to_string();
    let group = |rate: Value| json!({ "category": "K", "rate": rate, "taxable_amount": taxable, "tax_amount": "0.00" });
    let mut refused = |groups: Value| {
        doc["totals"] = json!({ "vat_breakdown": groups });
        match prepare(&doc) {
            Err(Refusal::Invalid(p)) => p.into_iter().map(|p| (p.path, p.expected)).collect::<Vec<_>>(),
            other => other.map(|_| vec![]).unwrap(),
        }
    };
    for right in [json!("0"), json!("0.00"), json!(null)] {
        assert_eq!(refused(json!([group(right)])), []);
    }
    let rate = ("totals.vat_breakdown[0].rate".to_string(), Some("0".to_string()));
    assert_eq!(refused(json!([group(json!("21"))])), [rate]);
    let twice = ("totals.vat_breakdown[1]".to_string(), None);
    assert_eq!(refused(json!([group(json!("0")), group(json!(null))])), [twice]);
    // PINT AE writes no rate for what is exempt, and 0 is none.
    let mut doc = example("standard-invoice");
    let mut exempt = doc["lines"][0].clone();
    exempt["vat"] = json!({ "category": "E", "exemption_reason_code": "DL8.46.2" });
    doc["lines"].as_array_mut().unwrap().push(exempt);
    for (rate, expected) in
        [(json!(null), vec![]), (json!("0"), vec![]), (json!("5"), vec!["totals.vat_breakdown[1].rate"])]
    {
        doc["totals"] = json!({ "vat_breakdown": [
            { "category": "S", "rate": "5", "taxable_amount": "1000.00", "tax_amount": "50.00" },
            { "category": "E", "rate": rate, "taxable_amount": "1000.00", "tax_amount": "0.00" },
        ] });
        assert_eq!(paths(&doc), expected);
    }
}

/// What takes an invoice back is the same amounts below zero, to the cent.
#[test]
fn a_negative_invoice_is_the_invoice_turned_around() {
    for (quantity, price, percent, net) in
        [("1", "1.005", "50", "1.01"), ("3", "0.335", "2.5", "1.01"), ("0.5", "0.01", "1", "0.01")]
    {
        let mut doc = example("bis-billing-3");
        doc["lines"] = json!([{ "quantity": quantity, "unit_code": "C62", "price": price, "item": { "name": "x" },
                                "vat": { "category": "S", "rate": "21" } }]);
        doc["allowances"][0]["base_amount"] = json!("0.10");
        doc["allowances"][0]["percent"] = json!(percent);
        let there = prepare(&doc).unwrap().totals;
        assert_eq!(there.line_total.unwrap().0, decimal(net));
        doc["lines"][0]["quantity"] = json!(format!("-{quantity}"));
        doc["allowances"][0]["base_amount"] = json!("-0.10");
        let back = prepare(&doc).unwrap().totals;
        let all = |t: &json_doc::model::Totals| {
            [t.line_total, t.allowance_total, t.total_without_vat, t.vat_total, t.amount_due].map(|m| m.unwrap().0)
        };
        assert_eq!(all(&back), all(&there).map(|x| -x), "{quantity} x {price}");
    }
}

/// What XRechnung asks for is said at the field and in English, all of it at once, before its own rules say it in
/// German.
#[test]
fn what_xrechnung_requires_is_said_at_the_field() {
    let good = example("xrechnung");
    assert_eq!(problems(&good), []);
    let mut bare = good.clone();
    for (parent, field) in [("", "buyer_reference"), ("", "payment_means"), ("seller", "contact"), ("seller", "vat_id")]
    {
        remove(&mut bare, parent, field);
    }
    for party in ["seller", "buyer"] {
        bare[party]["address"] = json!({ "country": "DE" });
    }
    bare["delivery"] = json!({ "address": { "country": "DE" } });
    let found = problems(&bare);
    let expected = [
        ("buyer_reference", "BR-DE-15"),
        ("seller.contact", "BR-DE-2"),
        ("seller.vat_id", "BR-DE-16"),
        ("seller.address.city", "BR-DE-3"),
        ("seller.address.postal_code", "BR-DE-4"),
        ("buyer.address.city", "BR-DE-8"),
        ("buyer.address.postal_code", "BR-DE-9"),
        ("delivery.address.city", "BR-DE-10"),
        ("delivery.address.postal_code", "BR-DE-11"),
        ("payment_means", "BR-DE-1"),
    ];
    assert_eq!(found.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), expected.map(|(p, _)| p));
    for ((_, message), (_, rule)) in found.iter().zip(expected) {
        assert!(message.contains(&format!("({rule})")), "{message}");
    }
    let account = json!({ "id": "DE75512108001245126199" });
    let card = json!({ "number": "1234", "network": "VISA" });
    let mandate = json!({ "id": "MD-1" });
    // (BR-DE-30 finds the creditor among the identifiers of the seller or the payee too.)
    let (sepa, other) =
        (json!({ "id": "DE98ZZZ09999999999", "scheme": "SEPA" }), json!({ "id": "1", "scheme": "0088" }));
    let debit = json!([{ "code": "59", "mandate": { "id": "MD-1", "payer_account": "AT611904300234573201" } }]);
    let discount = |terms: &str| json!({ "payment_terms": terms });
    let file = json!({ "id": "A", "filename": "a.csv", "mime_code": "text/csv", "content": "ZGF0ZQo=" });
    for (change, expected) in [
        (json!({ "payment_means": [{ "code": "58" }] }), vec!["payment_means[0].account"]),
        (
            json!({ "payment_means": [{ "code": "30", "account": account, "card": card }] }),
            vec!["payment_means[0].card"],
        ),
        (
            json!({ "payment_means": [{ "code": "48", "account": account }] }),
            vec!["payment_means[0].account", "payment_means[0].card"],
        ),
        (
            json!({ "payment_means": [{ "code": "59", "mandate": mandate }] }),
            vec!["payment_means[0].mandate.creditor_id", "payment_means[0].mandate.payer_account"],
        ),
        (json!({ "payment_means": debit, "seller": { "identifiers": [other, sepa] } }), vec![]),
        (json!({ "payment_means": debit, "payee": { "name": "P", "identifier": sepa } }), vec![]),
        (
            json!({ "payment_means": debit, "seller": { "identifiers": [other] }, "buyer": { "identifiers": [sepa] } }),
            vec!["payment_means[0].mandate.creditor_id"],
        ),
        // (Neither rule speaks of other ways to pay.)
        (json!({ "payment_means": [{ "code": "10" }] }), vec![]),
        (json!({ "seller": { "contact": { "name": "A" } } }), vec!["seller.contact.telephone", "seller.contact.email"]),
        (discount("#SKONTO#TAGE=14#PROZENT=2.00#BASISBETRAG=-357.93#\n30 days"), vec![]),
        (discount("30 days, 2 % within 14"), vec![]),
        (discount("#SKONTO#TAGE=14#PROZENT=2#"), vec!["payment_terms"]),
        (discount("30 days\n #SKONTO#TAGE=x#PROZENT=2.00#"), vec!["payment_terms"]),
        (discount("#Skonto#TAGE=14#PROZENT=2.00#"), vec!["payment_terms"]),
        (json!({ "attachments": [file, file] }), vec!["attachments[1].filename"]),
        (json!({ "attachments": [{ "id": "B", "uri": "seller.example/b.pdf" }] }), vec!["attachments[0].uri"]),
        (json!({ "attachments": [{ "id": "B", "uri": "https://seller.example/b.pdf" }] }), vec![]),
    ] {
        let mut doc = good.clone();
        for (field, value) in change.as_object().unwrap() {
            match value.as_object() {
                Some(inner) => inner.iter().for_each(|(k, v)| doc[field][k] = v.clone()),
                None => doc[field] = value.clone(),
            }
        }
        assert_eq!(paths(&doc), expected, "{change}");
    }
    // A cash discount ends with its line break, which reading the text took away (BR-DE-18).
    let mut indented = good.clone();
    indented["payment_terms"] = json!("30 days\n  #SKONTO#TAGE=14#PROZENT=2.00#");
    for doc in [&good, &indented] {
        assert!(prepare(doc).unwrap().xml.contains("PROZENT=2.00#\n</cbc:Note>"));
    }
    // A seller outside the scope of VAT has no number to give.
    let mut free = bare;
    free["lines"].as_array_mut().unwrap().iter_mut().for_each(|l| l["vat"] = json!({ "category": "O" }));
    assert!(!paths(&free).contains(&"seller.vat_id".to_string()));
}

/// What UBL carries at another place, or not at all, for a credit note, a direct debit and a mere reference.
#[test]
fn en16931_fields_land_where_ubl_has_them() {
    let has = |doc: &Value, wanted: &[&str]| {
        let xml = prepare(doc).unwrap_or_else(|e| panic!("{e:?}")).xml.replace(['\n', ' '], "");
        for w in wanted {
            assert!(xml.contains(&w.replace(' ', "")), "{w} is not in {xml}");
        }
    };
    let mut credit = example("bis-credit-note");
    has(
        &credit,
        &["<cbc:PaymentMeansCode>30</cbc:PaymentMeansCode><cbc:PaymentDueDate>2027-01-14</cbc:PaymentDueDate>"],
    );
    let two = json!([credit["payment_means"][0], credit["payment_means"][0]]);
    credit["payment_means"] = two;
    assert_eq!(prepare(&credit).unwrap().xml.matches("PaymentDueDate").count(), 2, "once, open and closed");
    credit.as_object_mut().unwrap().remove("payment_means");
    assert_eq!(paths(&credit), ["due_date"]);
    // The bank's identifier of who collects belongs to the payee, or to the seller where there is none.
    let mut debit = example("bis-intra-community");
    let of_payee = debit.clone();
    let creditor =
        "<cac:PartyIdentification><cbc:ID schemeID=\"SEPA\">BE68ZZZ0123456789</cbc:ID></cac:PartyIdentification>";
    let written = |doc: &Value| prepare(doc).unwrap().xml.matches("schemeID=\"SEPA\"").count();
    has(&debit, &[&format!("<cac:PayeeParty>{creditor}")]);
    assert_eq!(written(&debit), 1);
    debit.as_object_mut().unwrap().remove("payee");
    has(&debit, &[&format!("0123456749</cbc:EndpointID>{creditor}")]);
    assert_eq!(written(&debit), 1);
    let mut other = debit["payment_means"][0].clone();
    debit["payment_means"].as_array_mut().unwrap().push(other.clone());
    assert_eq!(problems(&debit), []);
    other["mandate"]["creditor_id"] = json!("BE68ZZZ9876543210");
    debit["payment_means"][1] = other;
    assert_eq!(paths(&debit), ["payment_means[1].mandate.creditor_id"], "UBL has it once");
    // So where either has it among its own identifiers already; another one there contradicts the mandate's.
    let own = |id: &str| {
        let sepa = json!({ "id": id, "scheme": "SEPA" });
        let (mut seller, mut payee) = (of_payee.clone(), of_payee.clone());
        seller["seller"]["identifiers"] = json!([sepa]);
        payee["payee"]["identifier"] = sepa;
        [seller, payee]
    };
    for (doc, place) in own("BE68ZZZ0123456789").iter().zip(["0123456749</cbc:EndpointID>", "<cac:PayeeParty>"]) {
        has(doc, &[&format!("{place}{creditor}")]);
        assert_eq!(written(doc), 1);
    }
    // (Also where its scheme is misspelt, which BR-CL-10 says: UBL-SR-29 counts it all the same.)
    let mut small = own("BE68ZZZ0123456789")[0].clone();
    small["seller"]["identifiers"][0]["scheme"] = json!("sepa");
    assert_eq!(written(&small), 0);
    let path = "payment_means[0].mandate.creditor_id";
    let message = format!("{path} is another one than the seller or the payee has as identifier: a document has one");
    for doc in own("BE68ZZZ9876543210") {
        assert_eq!(problems(&doc), [(path.to_string(), message.clone())]);
    }
    // A document that the buyer has already, as Greece names its MARK number.
    let mut mark = example("bis-billing-3");
    mark["attachments"] = json!([{ "id": "400001234567890", "description": "##M.AR.K##" }]);
    has(&mark, &["<cbc:DocumentDescription>##M.AR.K##</cbc:DocumentDescription></cac:AdditionalDocumentReference>"]);
    let mut uae = example("standard-invoice");
    uae["attachments"] = mark["attachments"].clone();
    assert_eq!(paths(&uae), ["attachments[0]"]);
    // Each needs the VAT identifier under its specification's name.
    for (name, field) in [("standard-invoice", "trn"), ("bis-billing-3", "vat_id")] {
        let mut doc = example(name);
        doc["tax_representative"] = json!({ "name": "R", "address": { "country": "BE" } });
        assert_eq!(paths(&doc), [format!("tax_representative.{field}")]);
    }
}

// ==== Hostile input ===============================================================================================

#[test]
fn hostile_json_is_refused_quickly_with_a_path() {
    let started = std::time::Instant::now();
    let base = serde_json::to_string(&example("standard-invoice")).unwrap();
    // Deep nesting where a number goes, and where an object goes.
    let deep =
        base.replacen("\"quantity\":4", &format!("\"quantity\":{}1{}", "[".repeat(200_000), "]".repeat(200_000)), 1);
    assert_eq!(refusal(deep.as_bytes())[0].0, "lines[0].quantity");
    let deeper = format!("{{\"kind\":\"invoice\",\"note\":{}{}}}", "{\"a\":".repeat(100_000), "}".repeat(100_000));
    assert_eq!(refusal(deeper.as_bytes())[0].0, "note");
    // Huge arrays: 200 000 entries of the wrong type stop at the first; a million values are more than a document
    // may hold, refused before any is read.
    let huge = format!("{{\"kind\":\"invoice\",\"transaction_type\":[{}0]}}", "0,".repeat(200_000));
    assert_eq!(refusal(huge.as_bytes())[0].0, "transaction_type[0]");
    let huger = format!("{{\"kind\":\"invoice\",\"transaction_type\":[{}0]}}", "0,".repeat(1_000_000));
    assert_eq!(refusal(huger.as_bytes())[0], ("".to_string(), "json-schema".to_string()));
    // Number precision: digits beyond what a float keeps are read exactly, beyond 28 refused.
    let precise = base.replacen("\"quantity\":4", "\"quantity\":4.0000000001", 1);
    assert!(matches!(json_doc::prepare(precise.as_bytes(), usize::MAX), Ok(p) if p.xml.contains(">4.0000000001<")));
    let too_precise = base.replacen("\"quantity\":4", "\"quantity\":4.00000000000000000000000000001", 1);
    assert_eq!(refusal(too_precise.as_bytes())[0].0, "lines[0].quantity");
    let eleven = base.replacen("\"quantity\":4", "\"quantity\":\"4.00000000001\"", 1);
    assert_eq!(refusal(eleven.as_bytes())[0].0, "lines[0].quantity");
    for bad in
        ["NaN", "Infinity", "-0x10", "1e400", "\"1E3\"", "\" 4\"", "\"4 \"", "\"+4\"", "\"0004.\"", "true", "null"]
    {
        let b = base.replacen("\"quantity\":4", &format!("\"quantity\":{bad}"), 1);
        assert!(!refusal(b.as_bytes()).is_empty(), "{bad}");
    }
    // Not JSON at all, or something after it.
    for junk in ["", "<Invoice/>", "{", "[]", "\"invoice\"", &format!("{base} {{}}"), &format!("{base}x")] {
        let found = refusal(junk.as_bytes());
        assert!(found.iter().all(|(_, r)| r.starts_with("json-")), "{junk:.40}: {found:?}");
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
}

#[test]
fn text_reaches_the_ubl_escaped_and_never_as_markup() {
    let mut doc = example("standard-invoice");
    let evil = "</cbc:Name><cbc:ID>X</cbc:ID><!-- & \"quotes\" 'and' <![CDATA[ ]]> &amp; \u{202e}";
    doc["seller"]["trade_name"] = json!(evil);
    doc["note"] = json!("line one\nline two\ttabbed\r\nwindows");
    doc["lines"][0]["item"]["name"] = json!("Café ☕ 𝄞 مرحبا");
    let p = prepare(&doc).unwrap();
    let parsed = peppol::xml::Document::parse(&p.xml).unwrap();
    let names: Vec<String> = (0..parsed.nodes.len())
        .filter(|&i| parsed.element(i).is_some_and(|e| e.local == "Name"))
        .map(|i| parsed.text(i))
        .collect();
    assert!(names.contains(&evil.to_string()), "{names:?}");
    assert!(names.contains(&"Café ☕ 𝄞 مرحبا".to_string()));
    assert!(rules(&p.xml, pint::CURRENT).is_empty());
}

#[test]
fn the_generated_ubl_is_capped_while_it_is_written() {
    let mut doc = example("standard-invoice");
    let line = doc["lines"][0].clone();
    doc["lines"] = Value::Array(vec![line; 5000]);
    doc.as_object_mut().unwrap().remove("totals");
    match json_doc::prepare(&serde_json::to_vec(&doc).unwrap(), 256 * 1024) {
        Err(Refusal::TooLarge(n)) => assert!(n < 256 * 1024 + 8 * 1024, "stopped soon after the limit: {n}"),
        other => panic!("{:?}", other.map(|p| p.xml.len())),
    }
}

// ==== The published schema ========================================================================================

/// Every property path of the schema (`lines[].item.name`), resolving `$ref`s.
fn schema_paths(schema: &Value, node: &Value, prefix: &str, out: &mut Vec<String>) {
    let node = match node["$ref"].as_str() {
        Some(r) => &schema["$defs"][r.rsplit('/').next().unwrap()],
        None => node,
    };
    if let Some(items) = node.get("items") {
        return schema_paths(schema, items, &format!("{prefix}[]"), out);
    }
    for (k, v) in node["properties"].as_object().into_iter().flatten() {
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        out.push(path.clone());
        schema_paths(schema, v, &path, out);
    }
}

fn value_paths(v: &Value, prefix: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                out.push(path.clone());
                value_paths(x, &path, out);
            }
        }
        Value::Array(a) => {
            for x in a {
                value_paths(x, &format!("{prefix}[]"), out);
            }
        }
        _ => {}
    }
}

/// The schema, the model and the documentation name the same fields: the schema's property paths equal those
/// of the every-field catalogues (which the model reads, so every name is the model's), the required ones are the
/// model's, and the guide mentions each field.
#[test]
fn the_schema_the_model_and_the_guide_agree() {
    let schema: Value = serde_json::from_str(json_doc::SCHEMA).unwrap();
    let fields: Value = serde_json::from_str(json_doc::FIELDS).unwrap();
    let en16931: Value = serde_json::from_str(json_doc::FIELDS_EN16931).unwrap();
    let mut a = Vec::new();
    schema_paths(&schema, &schema, "", &mut a);
    let mut b = Vec::new();
    value_paths(&fields, "", &mut b);
    value_paths(&en16931, "", &mut b);
    // (A party of the schema is either of the two, and this is the seller's alone.)
    b.push("buyer.tax_registration_id".into());
    a.sort();
    a.dedup();
    b.sort();
    b.dedup();
    assert_eq!(a, b, "schema vs fields.json and fields.en16931.json");
    // The catalogues are read by the model (deny_unknown_fields: every name is known).
    for fields in [&fields, &en16931] {
        serde_json::from_value::<json_doc::model::Document>(fields.clone()).unwrap();
    }
    // Required in the schema ⇔ the model refuses the document without it.
    let mut required = Vec::new();
    fn walk(schema: &Value, node: &Value, at: &str, out: &mut Vec<String>) {
        let node = match node["$ref"].as_str() {
            Some(r) => &schema["$defs"][r.rsplit('/').next().unwrap()],
            None => node,
        };
        if let Some(items) = node.get("items") {
            return walk(schema, items, &format!("{at}[]"), out);
        }
        for r in node["required"].as_array().into_iter().flatten() {
            out.push(if at.is_empty() {
                r.as_str().unwrap().to_string()
            } else {
                format!("{at}.{}", r.as_str().unwrap())
            });
        }
        for (k, v) in node["properties"].as_object().into_iter().flatten() {
            walk(schema, v, &if at.is_empty() { k.clone() } else { format!("{at}.{k}") }, out);
        }
    }
    walk(&schema, &schema, "", &mut required);
    for path in &b {
        let (parent, field) = path.rsplit_once('.').unwrap_or(("", path));
        let has = |v: &Value| v.pointer(&format!("/{}", path.replace("[]", ".0").replace('.', "/"))).is_some();
        let mut v = if has(&fields) { fields.clone() } else { en16931.clone() };
        remove(&mut v, parent, field);
        let refused = serde_json::from_value::<json_doc::model::Document>(v)
            .err()
            .is_some_and(|e| e.to_string().contains(&format!("missing field `{field}`")));
        assert_eq!(refused, required.contains(path), "{path}");
    }
    let guide_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/JSON-INVOICES.md");
    let mut guide = std::fs::read_to_string(&guide_path).unwrap();
    let start = "<!-- field reference: generated from the schema by crates/asp/tests/json_documents.rs -->\n";
    let end = "<!-- end of field reference -->";
    let (from, to) =
        (guide.find(start).expect("the guide has the field reference markers") + start.len(), guide.find(end).unwrap());
    let reference = field_reference(&schema, &both(&fields, &en16931));
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        guide.replace_range(from..to, &reference);
        std::fs::write(&guide_path, &guide).unwrap();
    }
    assert_eq!(guide[from..to], reference, "the guide's field reference is stale: run with UPDATE_GOLDEN=1");
    let published =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/json-document.schema.json"))
            .unwrap();
    assert_eq!(published, json_doc::SCHEMA, "docs/json-document.schema.json is a copy of the served schema");
    for name in ["standard-invoice", "credit-note", "foreign-currency", "bis-billing-3", "xrechnung", "nlcius"] {
        let text =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/json/{name}.json")))
                .unwrap();
        assert!(guide.contains(text.trim()), "the guide shows tests/json/{name}.json as it is");
    }
}

/// The first catalogue with what only the second one has: an example for each field of the schema.
fn both(a: &Value, b: &Value) -> Value {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            let mut all = a.clone();
            for (k, v) in b {
                let merged = a.get(k).map_or_else(|| v.clone(), |x| both(x, v));
                all.insert(k.clone(), merged);
            }
            Value::Object(all)
        }
        (Value::Array(a), Value::Array(b)) if a.len() == 1 && b.len() == 1 => json!([both(&a[0], &b[0])]),
        _ => a.clone(),
    }
}

/// Removes `field` from the object(s) at `parent` (`lines[].item`: in every element).
fn remove(v: &mut Value, parent: &str, field: &str) {
    if parent.is_empty() {
        v.as_object_mut().unwrap().remove(field);
        return;
    }
    let (head, rest) = parent.split_once('.').unwrap_or((parent, ""));
    let (key, each) = head.strip_suffix("[]").map_or((head, false), |k| (k, true));
    let child = &mut v[key];
    if each {
        for e in child.as_array_mut().unwrap() {
            remove(e, rest, field);
        }
    } else {
        remove(child, rest, field);
    }
}

/// The guide's field reference: one table for the document and one per object type of the schema, each field
/// with its type, rule (the schema's description) and an example (from the every-field catalogue).
fn field_reference(schema: &Value, fields: &Value) -> String {
    fn title(def: &str) -> String {
        match def {
            "line_adjustment" => "Line allowance or charge".into(),
            "adjustment" => "Document allowance or charge".into(),
            "vat" => "VAT".into(),
            other => {
                let mut c = other.chars();
                c.next().unwrap().to_uppercase().chain(c).collect::<String>().replace('_', " ")
            }
        }
    }
    fn type_of(node: &Value) -> String {
        if let Some(r) = node["$ref"].as_str() {
            return match r.rsplit('/').next().unwrap() {
                "text" => "text".into(),
                "date" => "date".into(),
                "time" => "time".into(),
                "money" => "amount".into(),
                "number" => "decimal".into(),
                other => format!("{} (below)", title(other)),
            };
        }
        if let Some(e) = node["enum"].as_array() {
            return format!(
                "one of {}",
                e.iter().map(|v| format!("`{}`", v.as_str().unwrap())).collect::<Vec<_>>().join(", ")
            );
        }
        if let Some(items) = node.get("items") {
            return format!("array of {}", type_of(items));
        }
        match node["type"].as_str() {
            Some("string") if node["format"] == "uuid" => "UUID".into(),
            Some("string") if node["contentEncoding"] == "base64" => "base64".into(),
            Some(t) => t.into(),
            None => "value".into(),
        }
    }
    fn example(v: &Value) -> String {
        match v {
            Value::Null | Value::Object(_) => String::new(),
            Value::Array(a) if a.iter().any(Value::is_object) => String::new(),
            Value::String(s) if s.len() > 40 => format!("`\"{}…\"`", &s[..24]),
            other => format!("`{other}`"),
        }
    }
    /// Rows for the properties of `node` (inline objects expanded with dotted paths); object types met are queued
    /// with an example instance.
    fn rows(
        schema: &Value,
        node: &Value,
        instance: &Value,
        prefix: &str,
        out: &mut String,
        queue: &mut Vec<(String, Value)>,
    ) {
        let required: Vec<&str> = node["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        for (k, prop) in node["properties"].as_object().into_iter().flatten() {
            let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
            let value = &instance[k.as_str()];
            let rule = prop["description"].as_str().unwrap_or("").replace('|', "\\|");
            let required = if required.contains(&k.as_str()) { " Required." } else { "" };
            out.push_str(&format!("| `{path}` | {} | {rule}{required} | {} |\n", type_of(prop), example(value)));
            let (inner, item, inner_prefix) = match prop.get("items") {
                Some(items) => (items, &value[0], format!("{path}[]")),
                None => (prop, value, path.clone()),
            };
            if let Some(r) = inner["$ref"].as_str() {
                let def = r.rsplit('/').next().unwrap().to_string();
                if schema["$defs"][&def].get("properties").is_some() && !queue.iter().any(|(d, _)| *d == def) {
                    queue.push((def, item.clone()));
                }
            } else if inner.get("properties").is_some() {
                rows(schema, inner, item, &inner_prefix, out, queue);
            }
        }
    }
    let head = "| Field | Type | Rule | Example |\n| ----- | ---- | ---- | ------- |\n";
    let mut out = format!("#### Document\n\n{head}");
    let mut queue = Vec::new();
    rows(schema, schema, fields, "", &mut out, &mut queue);
    let mut done = 0;
    while done < queue.len() {
        let (def, instance) = queue[done].clone();
        out.push_str(&format!("\n#### {}\n\n{head}", title(&def)));
        rows(schema, &schema["$defs"][&def], &instance, "", &mut out, &mut queue);
        done += 1;
    }
    out.push('\n');
    out
}
