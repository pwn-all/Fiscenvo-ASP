//! Names the JSON field a refusal is about. Each rule the validator can raise on a generated document has the
//! fields it may concern (`CANDIDATES`); when there is more than one, or the field is in an array, the rule is
//! reproduced on variants of the client's document: the other candidates replaced by known-good values, and the
//! array cut down by halves to the first element that still raises it. The validator needs to know nothing of JSON.
use serde_json::Value;

use crate::ubl::Violation;

/// Rule → the fields it may concern, most likely first. `[]` marks an array whose element is searched for.
const CANDIDATES: &[(&str, &[&str])] = &[
    // Header and references.
    ("ibr-005", &["currency"]),
    ("ibr-cl-03", &["currency"]),
    ("ibr-cl-04", &["currency"]),
    ("ibr-055-ae", &["credit_note_reasons", "preceding_invoices"]),
    ("ibr-158-ae", &["credit_note_reasons"]),
    ("ibr-198-ae", &["credit_note_reasons"]),
    ("ibr-001-ae", &["credit_note_reasons[]"]),
    ("ibr-124-ae", &["tax_point_date"]),
    ("ibr-141-ae", &["tax_point_date"]),
    ("ibr-157-ae", &["transaction_type"]),
    ("ibr-138-ae", &["billing_period"]),
    ("ibr-007-ae", &["beneficiary_id"]),
    ("ibr-137-ae", &["principal_id"]),
    ("ibr-176-ae", &["principal_id"]),
    ("ibr-127-ae", &["due_date"]),
    ("ibr-191-ae", &["payment_means"]),
    ("ibr-160-ae", &["note"]),
    ("ibr-005-ae", &["billing_period.frequency"]),
    ("ibr-029", &["billing_period"]),
    ("ibr-co-19", &["billing_period"]),
    ("ibr-cl-07", &["invoiced_object.scheme"]),
    // Currency and exchange rate.
    ("ibr-159-ae", &["exchange_rate"]),
    ("ibr-002-ae", &["exchange_rate"]),
    ("ibr-084", &["exchange_rate"]),
    // Parties.
    ("asp-ibt-034", &["seller.endpoint"]),
    ("asp-ibt-049", &["buyer.endpoint"]),
    ("ibr-cl-25", &["seller.endpoint", "buyer.endpoint"]),
    ("ibr-134-ae", &["seller.trn"]),
    ("ibr-co-26", &["seller.trn"]),
    ("ibr-177-ae", &["seller.trn"]),
    ("ibr-148-ae", &["seller.tin"]),
    ("ibr-133-ae", &["seller.tin"]),
    ("ibr-132-ae", &["seller.trn", "buyer.trn", "tax_representative.trn", "principal_id"]),
    ("ibr-103-ae", &["buyer.trn"]),
    ("ibr-104", &["buyer.tin"]),
    ("ibr-179-ae", &["buyer.tin"]),
    ("ibr-136-ae", &["buyer.legal_registration"]),
    ("ibr-150-ae", &["seller.legal_registration"]),
    ("ibr-149-ae", &["buyer.legal_registration"]),
    ("ibr-143-ae", &["seller.address"]),
    ("ibr-144-ae", &["buyer.address"]),
    ("ibr-135-ae", &["buyer.endpoint"]),
    ("ibr-012-ae", &["seller.legal_registration.authority"]),
    ("ibr-010-ae", &["buyer.legal_registration.authority"]),
    ("ibr-172-ae", &["seller.legal_registration.authority"]),
    ("ibr-101-ae", &["buyer.legal_registration.authority"]),
    ("ibr-181-ae", &["seller.legal_registration.type"]),
    ("ibr-173-ae", &["seller.legal_registration.type"]),
    ("ibr-180-ae", &["buyer.legal_registration.type"]),
    ("ibr-183-ae", &["buyer.legal_registration.type"]),
    ("ibr-sr-16", &["buyer.identifiers"]),
    ("ibr-sr-69", &["seller.identifiers"]),
    ("ibr-017", &["payee.name"]),
    (
        "ibr-128-ae",
        &[
            "seller.address.subdivision",
            "buyer.address.subdivision",
            "tax_representative.address.subdivision",
            "delivery.address.subdivision",
        ],
    ),
    (
        "ibr-cl-14",
        &[
            "seller.address.country",
            "buyer.address.country",
            "tax_representative.address.country",
            "delivery.address.country",
        ],
    ),
    ("ibr-cl-10", &["seller.identifiers[].scheme", "buyer.identifiers[].scheme", "payee.identifier.scheme"]),
    ("ibr-cl-26", &["delivery.location.scheme"]),
    // Identifier check digits (by scheme), on whichever identifier carries the scheme.
    ("ibr-068", IDENTIFIERS),
    ("ibr-127", IDENTIFIERS),
    ("ibr-069", IDENTIFIERS),
    ("ibr-070", IDENTIFIERS),
    ("ibr-113", IDENTIFIERS),
    ("ibr-114", IDENTIFIERS),
    ("ibr-115", IDENTIFIERS),
    ("ibr-116", IDENTIFIERS),
    ("ibr-120", IDENTIFIERS),
    // Delivery and payment.
    ("ibr-142-ae", &["delivery.address"]),
    ("ibr-152-ae", &["delivery.address"]),
    ("ibr-cl-16", &["payment_means[].code"]),
    ("ibr-192-ae", &["payment_means[].account"]),
    ("ibr-066", &["payment_means"]),
    ("ibr-067", &["payment_means"]),
    // Document level allowances and charges.
    ("ibr-033", &["allowances[].reason"]),
    ("ibr-038", &["charges[].reason"]),
    ("ibr-042", &["lines[].allowances[].reason"]),
    ("ibr-044", &["lines[].charges[].reason", "charges[].reason"]),
    ("ibr-cl-19", &["allowances[].reason_code", "lines[].allowances[].reason_code"]),
    ("ibr-cl-20", &["charges[].reason_code", "lines[].charges[].reason_code"]),
    ("ibr-115-ae", &["allowances[].vat.category"]),
    // An additional VAT (N) breakdown counts lines only: an N allowance or charge (itself refused) upsets it.
    ("ibr-102-ae", &["allowances[].vat.category", "charges[].vat.category"]),
    ("ibr-114-ae", &["charges[].vat.category"]),
    ("ibr-168-ae", &["allowances[].vat.exemption_reason_code"]),
    ("ibr-169-ae", &["charges[].vat.exemption_reason_code"]),
    ("aligned-ibrp-s-06", &["allowances[].vat.rate"]),
    ("aligned-ibrp-s-07", &["charges[].vat.rate"]),
    ("aligned-ibrp-z-06", &["allowances[].vat.rate"]),
    ("aligned-ibrp-z-07", &["charges[].vat.rate"]),
    ("aligned-ibrp-e-06", &["allowances[].vat.rate"]),
    ("aligned-ibrp-e-07", &["charges[].vat.rate"]),
    ("aligned-ibrp-o-06", &["allowances[].vat.rate"]),
    ("aligned-ibrp-o-07", &["charges[].vat.rate"]),
    ("aligned-ibrp-ae-06", &["allowances[].vat.rate"]),
    ("aligned-ibrp-ae-07", &["charges[].vat.rate"]),
    // Lines.
    ("ibr-027", &["lines[].price"]),
    ("ibr-cl-23", &["lines[].unit_code"]),
    ("ibr-cl-15", &["lines[].item.origin_country"]),
    ("ibr-cl-13", &["lines[].item.classifications[].list_id"]),
    ("ibr-cl-21", &["lines[].item.standard_id.scheme"]),
    ("ibr-064", &["lines[].item.standard_id.scheme"]),
    ("ibr-006-ae", &["lines[].item.nature_code"]),
    ("ibr-166-ae", &["lines[].item.nature_code"]),
    ("ibr-174-ae", &["lines[].item.standard_id"]),
    ("ibr-125-ae", &["lines[].item.description"]),
    ("ibr-184-ae", &["lines[].item.classifications"]),
    ("ibr-186-ae", &["lines[].item.classifications"]),
    ("ibr-188-ae", &["lines[].item.classifications"]),
    ("ibr-185-ae", &["lines[].item.service_accounting_code"]),
    ("ibr-030", &["lines[].period"]),
    ("ibr-085", &["lines[].period.start_date"]),
    ("ibr-086", &["lines[].period.end_date"]),
    ("ibr-167-ae", &["lines[].vat.exemption_reason_code"]),
    ("ibr-111-ae", &["lines[].vat.rate"]),
    ("aligned-ibrp-s-05", &["lines[].vat.rate"]),
    ("aligned-ibrp-z-05", &["lines[].vat.rate"]),
    ("aligned-ibrp-e-05", &["lines[].vat.rate"]),
    ("aligned-ibrp-o-05", &["lines[].vat.rate"]),
    ("aligned-ibrp-ae-05-ae", &["lines[].vat.rate"]),
    ("aligned-ibrp-048", &["lines[].vat.rate", "allowances[].vat.rate", "charges[].vat.rate"]),
    ("aligned-ibrp-s-08", &["lines[].vat.rate"]),
    ("ibr-119-ae", &["lines[].vat.rate", "allowances[].vat.rate", "charges[].vat.rate"]),
    ("ibr-190-ae", &["lines[].vat.rate", "allowances[].vat.rate", "charges[].vat.rate"]),
    ("ibr-116-ae", CATEGORIES),
    ("ibr-122-ae", CATEGORIES),
    ("ibr-151-ae", &["lines"]),
    ("ibr-cl-24", &["attachments[].mime_code"]),
];

const IDENTIFIERS: &[&str] =
    &["seller.endpoint", "buyer.endpoint", "seller.identifiers[].id", "buyer.identifiers[].id", "payee.identifier.id"];
const CATEGORIES: &[&str] = &["lines[].vat.category", "allowances[].vat.category", "charges[].vat.category"];

/// Most variants validated per request, the UBL they may write in all (about one and a half of the largest
/// documents: finding the fields costs no more than a document's own checks, however large the document), and the
/// largest document searched (bigger ones get `[*]`).
const BUDGET: usize = 120;
const UBL_BUDGET: usize = 32 << 20;
const MAX_SEARCHED: usize = 512 * 1024;

/// What is left of a request's search: variants and bytes of UBL.
struct Budget {
    variants: usize,
    ubl: usize,
}

fn candidates(rule: &str) -> &'static [&'static str] {
    CANDIDATES.iter().find(|(r, _)| *r == rule).map_or(&[], |(_, c)| c)
}

#[derive(Clone, Copy)]
enum Seg<'a> {
    Key(&'a str),
    Each,
}

fn segments(template: &str) -> Vec<Seg<'_>> {
    let mut out = Vec::new();
    for part in template.split('.') {
        match part.strip_suffix("[]") {
            Some(k) => out.extend([Seg::Key(k), Seg::Each]),
            None => out.push(Seg::Key(part)),
        }
    }
    out
}

/// Replaces the field(s) `segs` name in `v` by `known`'s (every element of an array by its first one's); a
/// field `known` lacks is removed.
fn neutralize(v: &mut Value, known: &Value, segs: &[Seg<'_>]) {
    match segs {
        [] => {}
        [Seg::Key(k)] => {
            if let Some(o) = v.as_object_mut() {
                match known.get(*k) {
                    Some(good) => {
                        o.insert(k.to_string(), good.clone());
                    }
                    None => {
                        o.remove(*k);
                    }
                }
            }
        }
        [Seg::Key(k), rest @ ..] => {
            if let Some(child) = v.get_mut(*k) {
                neutralize(child, known.get(*k).unwrap_or(&Value::Null), rest);
            }
        }
        [Seg::Each, rest @ ..] => {
            let first = known.as_array().and_then(|a| a.first()).unwrap_or(&Value::Null);
            for e in v.as_array_mut().into_iter().flatten() {
                neutralize(e, first, rest);
            }
        }
    }
}

enum Step {
    Key(String),
    Index(usize),
}

fn at<'v>(v: &'v mut Value, steps: &[Step]) -> Option<&'v mut Value> {
    steps.iter().try_fold(v, |v, s| match s {
        Step::Key(k) => v.get_mut(k.as_str()),
        Step::Index(i) => v.get_mut(*i),
    })
}

struct Finder<'a, 'b> {
    version: &'static str,
    rule: &'a str,
    budget: &'b mut Budget,
}

impl Finder<'_, '_> {
    /// Does the variant raise the rule? (Its totals are not checked: they do not fit a cut-down document.)
    fn fires(&mut self, v: &Value) -> bool {
        if self.budget.variants == 0 || self.budget.ubl == 0 {
            return false;
        }
        self.budget.variants -= 1;
        let Ok(bytes) = serde_json::to_vec(v) else { return false };
        let p = match super::prepare(&bytes, self.budget.ubl) {
            Ok(p) => p,
            Err(super::Refusal::TooLarge(_)) => {
                self.budget.ubl = 0;
                return false;
            }
            Err(super::Refusal::Invalid(_)) => return false,
        };
        self.budget.ubl -= p.xml.len();
        match crate::ubl::parse(&p.xml) {
            Ok((u, d)) => crate::pint::check(self.version, &u, &d).iter().any(|x| x.rule == self.rule),
            Err(found) => found.iter().any(|x| x.rule == self.rule),
        }
    }

    /// The concrete path of `template` in `v` whose element raises the rule: each array is halved down to the
    /// first element that raises it on its own.
    fn search(&mut self, mut v: Value, template: &str) -> Option<String> {
        if !self.fires(&v) {
            return None;
        }
        let mut steps = Vec::new();
        let mut path = String::new();
        for seg in segments(template) {
            match seg {
                Seg::Key(k) => {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(k);
                    steps.push(Step::Key(k.to_string()));
                }
                Seg::Each => {
                    let all = at(&mut v, &steps)?.as_array()?.clone();
                    let (mut lo, mut hi) = (0, all.len());
                    while hi - lo > 1 {
                        let mid = (lo + hi) / 2;
                        let mut half = v.clone();
                        *at(&mut half, &steps)? = Value::Array(all[lo..mid].to_vec());
                        if self.fires(&half) { hi = mid } else { lo = mid }
                    }
                    *at(&mut v, &steps)? = Value::Array(vec![all.get(lo)?.clone()]);
                    if !self.fires(&v) {
                        return None;
                    }
                    path.push_str(&format!("[{lo}]"));
                    steps.push(Step::Index(0));
                }
            }
        }
        Some(path)
    }
}

/// Fractional JSON numbers as strings in plain notation (every decimal field takes either): serde_json would write
/// 0.0000001 back as 1e-7, which the model refuses, and the search would end at `[*]`.
fn plain(v: &mut Value) {
    match v {
        Value::Number(n) if n.is_f64() => *v = Value::String(n.as_f64().unwrap_or_default().to_string()),
        Value::Array(a) => a.iter_mut().for_each(plain),
        Value::Object(o) => o.values_mut().for_each(plain),
        _ => {}
    }
}

/// The field of each violation of a JSON submission (`body`) the table knows, validating variants under
/// `version` (the version whose violations these are) where the field must be found.
pub fn locate(body: &[u8], violations: &[Violation], version: &'static str) -> Vec<Option<String>> {
    locate_within(body, violations, version, &mut Budget { variants: BUDGET, ubl: UBL_BUDGET })
}

fn locate_within(
    body: &[u8],
    violations: &[Violation],
    version: &'static str,
    budget: &mut Budget,
) -> Vec<Option<String>> {
    // shortcut: variants go through serde_json::Value, so a JSON number longer than an f64 holds is rounded in the
    // variants (never in the document submitted); exact enough to find a field. Upgrade: arbitrary_precision.
    let parsed = if body.len() <= MAX_SEARCHED { serde_json::from_slice::<Value>(body).ok() } else { None };
    let known: Value = serde_json::from_str(super::FIELDS).unwrap_or_default();
    let mut doc = parsed.map(|mut v| {
        plain(&mut v);
        // Stated totals do not fit a cut-down variant.
        neutralize(&mut v, &Value::Null, &segments("totals"));
        neutralize(&mut v, &Value::Null, &segments("lines[].net_amount"));
        v
    });
    violations
        .iter()
        .map(|violation| {
            let cands = candidates(&violation.rule);
            let first = cands.first()?;
            let fallback = first.replace("[]", "[*]");
            let Some(v) = doc.as_mut() else { return Some(fallback) };
            if cands.len() == 1 && !first.contains("[]") {
                return Some(first.to_string());
            }
            let mut f = Finder { version, rule: &violation.rule, budget: &mut *budget };
            let mut found = None;
            for (i, template) in cands.iter().enumerate() {
                let mut variant = v.clone();
                for (j, other) in cands.iter().enumerate() {
                    if i != j {
                        neutralize(&mut variant, &known, &segments(other));
                    }
                }
                found = if template.contains("[]") {
                    f.search(variant, template)
                } else {
                    f.fires(&variant).then(|| template.to_string())
                };
                if found.is_some() {
                    break;
                }
            }
            Some(found.unwrap_or(fallback))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_search_writes_at_most_its_ubl_budget_however_large_the_document() {
        // 1 200 lines (240 KB, under the size searched) and violations of rules that name several fields: each
        // variant is megabytes of UBL, so the search stops at its byte budget, not after 120 full validations.
        let mut doc: Value = serde_json::from_str(include_str!("../../tests/json/standard-invoice.json")).unwrap();
        doc["lines"] = Value::Array(vec![doc["lines"][0].clone(); 1200]);
        doc.as_object_mut().unwrap().remove("totals");
        let body = serde_json::to_vec(&doc).unwrap();
        assert!(body.len() <= MAX_SEARCHED);
        let ubl = super::super::prepare(&body, usize::MAX).unwrap().xml.len();
        let rules = ["ibr-068", "ibr-127", "ibr-069", "ibr-070", "ibr-113", "ibr-114", "ibr-115", "ibr-116"];
        let violations: Vec<_> = rules
            .iter()
            .cycle()
            .take(30)
            .map(|r| Violation { rule: r.to_string(), severity: "fatal", message: String::new() })
            .collect();
        let mut budget = Budget { variants: BUDGET, ubl: UBL_BUDGET };
        let paths = locate_within(&body, &violations, "1.0.5", &mut budget);
        let validated = BUDGET - budget.variants;
        assert!(validated <= UBL_BUDGET / ubl + 1, "{validated} variants of {} KiB each", ubl >> 10);
        // Every violation still gets a field: the rule's first candidate when the search could not decide.
        assert!(paths.iter().all(|p| p.as_deref() == Some("seller.endpoint")), "{paths:?}");
    }

    #[test]
    fn every_template_names_a_field_of_the_model() {
        let known: Value = serde_json::from_str(super::super::FIELDS).unwrap();
        for (rule, templates) in CANDIDATES {
            for t in *templates {
                let mut v = known.clone();
                let mut steps = Vec::new();
                for seg in segments(t) {
                    steps.push(match seg {
                        Seg::Key(k) => Step::Key(k.into()),
                        Seg::Each => Step::Index(0),
                    });
                }
                assert!(at(&mut v, &steps).is_some(), "{rule}: {t} is not in the complete example");
            }
        }
        let mut rules: Vec<_> = CANDIDATES.iter().map(|(r, _)| r).collect();
        rules.sort();
        let n = rules.len();
        rules.dedup();
        assert_eq!(rules.len(), n, "a rule is listed twice");
    }

    /// A small decimal written as a JSON number (0.0000001) stays in plain notation in the variants, so the field is
    /// still found (serde_json would write it as 1e-7, which the model refuses).
    #[test]
    fn small_json_numbers_do_not_stop_the_search() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/json/standard-invoice.json");
        let mut d: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let line = d["lines"][0].clone();
        let mut bad = line.clone();
        bad["unit_code"] = Value::from("XXX");
        d["lines"] = Value::Array(vec![line, bad]);
        let body = d.to_string().replacen(r#""price":"250""#, r#""price":0.0000001"#, 1);
        assert!(body.contains("0.0000001"));
        let v = crate::ubl::Violation { rule: "ibr-cl-23".into(), severity: "fatal", message: String::new() };
        assert_eq!(locate(body.as_bytes(), &[v], crate::pint::CURRENT), [Some("lines[1].unit_code".to_string())]);
    }
}
