//! Names the JSON field a refusal is about. Each rule the validator can raise on a generated document has the
//! fields it may concern (`CANDIDATES`); when there is more than one, or the field is in an array, the rule is
//! reproduced on variants of the client's document: the other candidates replaced by known-good values, and the
//! array cut down by halves to the first element that still raises it. The validator needs to know nothing of JSON.
mod official;

use std::collections::HashMap;

use einvoice_xpath_eval::WorkLimit;
use serde_json::Value;

use crate::ubl::{Found, Violation};

/// What the violations of a submission come from, and so what its variants are checked against.
#[derive(Clone, Copy)]
pub struct Judge<'a> {
    /// The PINT AE version.
    pub version: &'static str,
    /// The official rules of the other specifications, those in force on `day` (or, for a warning of what a later
    /// release refuses, on the first day of that one).
    pub official: &'a crate::rules::Rules,
    pub day: time::Date,
}

impl<'a> Judge<'a> {
    pub fn today(version: &'static str, official: &'a crate::rules::Rules) -> Judge<'a> {
        Judge { version, official, day: time::OffsetDateTime::now_utc().date() }
    }
}

/// Rule → the fields it may concern, most likely first. `[]` marks an array whose element is searched for. The official
/// rules of the other specifications: `official::CANDIDATES`.
const CANDIDATES: &[(&str, &[&str])] = &[
    // Another specification than the issuer's country or a Slovak sale has.
    ("asp-uae-issuer", &["specification"]),
    ("asp-issuer", &["specification"]),
    ("asp-sk-specification", &["specification"]),
    // Header and references.
    ("asp-id-length", &["number"]),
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
/// Units of work that the official rules may take on the variants (`rules::MAX_WORK` counts the same): a fifth of what
/// one stylesheet may take on the document itself, whatever the document makes them compare.
const WORK_BUDGET: u32 = 100_000_000;

/// What is left of a request's search: variants, bytes of UBL and the official rules' work.
struct Budget {
    variants: usize,
    ubl: usize,
    work: u32,
}

fn candidates(rule: &str) -> &'static [&'static str] {
    let mut all = CANDIDATES.iter().chain(official::CANDIDATES);
    all.find(|(rules, _)| rules.split(' ').any(|r| r == rule)).map_or(&[], |(_, c)| c)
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
        [Seg::Each] => {
            if let (Some(all), Some(good)) = (v.as_array_mut(), known.as_array().and_then(|a| a.first())) {
                all.fill(good.clone());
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
    judge: Judge<'a>,
    rule: &'a str,
    budget: &'b mut Budget,
}

impl Finder<'_, '_> {
    /// Nothing is left to try a variant with: making one of a large document takes time too.
    fn spent(&self) -> bool {
        self.budget.variants == 0 || self.budget.ubl == 0 || self.budget.work == 0
    }

    /// Does the variant raise the rule? (Its totals are not checked, which do not fit a cut-down document, nor is what
    /// the document has passed: one line may give the reason why another one is exempt.)
    fn fires(&mut self, v: &Value) -> bool {
        if self.spent() {
            return false;
        }
        self.budget.variants -= 1;
        let Ok(bytes) = serde_json::to_vec(v) else { return false };
        let Ok(doc) = super::parse(&bytes) else { return false };
        let p = match super::written(&doc, vec![], self.budget.ubl) {
            Ok(p) => p,
            Err(super::Refusal::TooLarge(_)) => {
                self.budget.ubl = 0;
                return false;
            }
            Err(super::Refusal::Invalid(_)) => return false,
        };
        self.budget.ubl -= p.xml.len();
        let Judge { version, official, day } = self.judge;
        let found = match crate::ubl::parse(&p.xml) {
            Ok((u, d)) => match u.spec().filter(|s| !s.is_uae()) {
                None => crate::pint::check(version, &u, &d),
                Some(spec) => {
                    let work = WorkLimit::from_here(0);
                    let found = official.check_within(spec, u.self_billed, day, &p.xml, self.budget.work);
                    let used = u32::try_from(work.used()).unwrap_or(u32::MAX);
                    self.budget.work = self.budget.work.saturating_sub(used);
                    let Found { mut errors, warnings } = found.unwrap_or_default();
                    errors.extend(warnings);
                    errors
                }
            },
            Err(found) => found,
        };
        found.iter().any(|x| x.rule == self.rule)
    }

    /// The same with only `part` of the array at `steps`.
    fn fires_with(&mut self, v: &Value, steps: &[Step], part: &[Value]) -> Option<bool> {
        if self.spent() {
            return Some(false);
        }
        let mut cut = v.clone();
        *at(&mut cut, steps)? = Value::Array(part.to_vec());
        Some(self.fires(&cut))
    }

    /// The concrete path of `template` in `v`, which raises the rule, down to the element that does: the first one of
    /// each array when it raises it on its own (a mistake is often in all of them), else the array is halved down to
    /// the first that does.
    fn search(&mut self, mut v: Value, template: &str) -> Option<String> {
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
                    let first = self.fires_with(&v, &steps, all.get(..1)?)?;
                    let (mut lo, mut hi) = (0, if first { 1 } else { all.len() });
                    while hi - lo > 1 {
                        let mid = (lo + hi) / 2;
                        if self.fires_with(&v, &steps, &all[lo..mid])? { hi = mid } else { lo = mid }
                    }
                    if !first && !self.fires_with(&v, &steps, &all[lo..=lo])? {
                        return None;
                    }
                    *at(&mut v, &steps)? = Value::Array(vec![all[lo].clone()]);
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

/// The field of each violation of a JSON submission (`body`) the table knows, validating variants by `judge` (whose
/// violations these are) where the field must be found.
pub fn locate(body: &[u8], violations: &[Violation], judge: Judge<'_>) -> Vec<Option<String>> {
    locate_within(body, violations, judge, &mut Budget { variants: BUDGET, ubl: UBL_BUDGET, work: WORK_BUDGET })
}

fn locate_within(body: &[u8], violations: &[Violation], judge: Judge<'_>, budget: &mut Budget) -> Vec<Option<String>> {
    // shortcut: variants go through serde_json::Value, so a JSON number longer than an f64 holds is rounded in the
    // variants (never in the document submitted); exact enough to find a field. Upgrade: arbitrary_precision.
    let parsed = if body.len() <= MAX_SEARCHED { serde_json::from_slice::<Value>(body).ok() } else { None };
    let uae = parsed.as_ref().is_none_or(|v| v["specification"].as_str().is_none_or(|s| s == "pint-ae"));
    let known = if uae { super::FIELDS } else { super::FIELDS_EN16931 };
    let known: Value = serde_json::from_str(known).unwrap_or_default();
    let doc = parsed.map(|mut v| {
        plain(&mut v);
        // Stated totals do not fit a cut-down variant.
        neutralize(&mut v, &Value::Null, &segments("totals"));
        neutralize(&mut v, &Value::Null, &segments("lines[].net_amount"));
        v
    });
    // Its first line alone, for the official rules that are not about lines: they take their time on thousands of them.
    let short = doc.clone().filter(|_| !uae).and_then(|mut v| {
        let lines = v["lines"].as_array_mut().filter(|lines| lines.len() > 1)?;
        lines.truncate(1);
        Some(v)
    });
    // Each rule once: an official one is there for each text, which may name a value of the line. Those about lines
    // last, because on thousands of lines they use the budget up.
    let mut rules: Vec<_> = violations.iter().map(|v| (v.rule.as_str(), v.mandatory_from)).collect();
    rules.sort_by_key(|(rule, _)| of_lines(rule));
    let mut located: HashMap<_, Option<String>> = HashMap::new();
    for (rule, from) in rules {
        let judge = Judge { day: from.unwrap_or(judge.day), ..judge };
        let find = || field(rule, doc.as_ref(), short.as_ref(), &known, judge, budget);
        located.entry((rule, from)).or_insert_with(find);
    }
    violations.iter().map(|v| located.get(&(v.rule.as_str(), v.mandatory_from)).cloned().flatten()).collect()
}

/// Whether the rule may be about something of a line.
fn of_lines(rule: &str) -> bool {
    candidates(rule).iter().any(|c| c.starts_with("lines"))
}

/// Whether `v` has the object or the array element that the field `segs` is one of.
fn has_place(v: &Value, segs: &[Seg<'_>]) -> bool {
    match segs {
        [] | [Seg::Key(_)] => true,
        [Seg::Key(k), rest @ ..] => v.get(*k).is_some_and(|child| !child.is_null() && has_place(child, rest)),
        [Seg::Each, rest @ ..] => v.as_array().is_some_and(|all| all.iter().any(|e| has_place(e, rest))),
    }
}

/// The field that `rule` is about in the document that raises it (`short`: the same with fewer lines).
fn field(
    rule: &str,
    doc: Option<&Value>,
    short: Option<&Value>,
    known: &Value,
    judge: Judge<'_>,
    budget: &mut Budget,
) -> Option<String> {
    // Whether the rule wants the field left out, and the field.
    let template = |c: &'static str| c.strip_prefix('-').map_or((false, c), |t| (true, t));
    let mut cands: Vec<(bool, &str)> = candidates(rule).iter().map(|c| template(c)).collect();
    // What the document has a place for, unless it has none for any: no charge's reason is wrong without charges.
    let possible = |(_, t): &(bool, &str)| doc.is_none_or(|v| has_place(v, &segments(t)));
    let any = cands.iter().any(possible);
    cands.retain(|c| !any || possible(c));
    let (_, first) = cands.first()?;
    // When the search does not decide between several: the likeliest of PINT AE's, but none of the official rules'.
    let decided = cands.len() == 1 || !any || CANDIDATES.iter().any(|(r, _)| *r == rule);
    let fallback = decided.then(|| first.replace("[]", "[*]"));
    let Some(v) = doc else { return fallback };
    if cands.len() == 1 && !first.contains("[]") {
        return fallback;
    }
    let mut f = Finder { judge, rule, budget };
    let v = short.filter(|short| !of_lines(rule) && f.fires(short)).unwrap_or(v);
    for (i, (_, template)) in cands.iter().enumerate() {
        if f.spent() {
            break;
        }
        let mut variant = v.clone();
        for (j, (unwanted, other)) in cands.iter().enumerate() {
            if i != j {
                neutralize(&mut variant, if *unwanted { &Value::Null } else { known }, &segments(other));
            }
        }
        // (With one candidate nothing was swapped: it is the document that raised the rule.)
        if cands.len() > 1 && !f.fires(&variant) {
            continue;
        }
        let found = if template.contains("[]") { f.search(variant, template) } else { Some(template.to_string()) };
        if found.is_some() {
            return found;
        }
    }
    fallback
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
        let violations: Vec<_> = rules.iter().cycle().take(30).map(|r| crate::ubl::fatal(r, "")).collect();
        let mut budget = Budget { variants: BUDGET, ubl: UBL_BUDGET, work: WORK_BUDGET };
        let paths = locate_within(&body, &violations, Judge::today("1.0.5", &Default::default()), &mut budget);
        let validated = BUDGET - budget.variants;
        assert!(validated <= UBL_BUDGET / ubl + 1, "{validated} variants of {} KiB each", ubl >> 10);
        // Every violation still gets a field: the rule's first candidate when the search could not decide.
        assert!(paths.iter().all(|p| p.as_deref() == Some("seller.endpoint")), "{paths:?}");
    }

    /// Where a validation service of the operator refused the document there are no rules here to decide with.
    #[test]
    fn a_field_that_nothing_decides_is_not_guessed() {
        let mut doc: Value = serde_json::from_str(include_str!("../../tests/json/bis-intra-community.json")).unwrap();
        let official = Default::default();
        let judge = Judge::today(crate::pint::CURRENT, &official);
        let located = |doc: &Value, rule: &str| {
            locate(doc.to_string().as_bytes(), &[crate::ubl::fatal(rule, "")], judge).remove(0)
        };
        assert_eq!(located(&doc, "BR-CO-09"), None, "the seller's or the buyer's");
        assert_eq!(located(&doc, "BR-CL-20").as_deref(), Some("charges[*].reason_code"), "no line has a charge");
        let charges = doc.as_object_mut().unwrap().remove("charges").unwrap();
        doc["lines"][0]["charges"] = charges;
        assert_eq!(located(&doc, "BR-CL-20").as_deref(), Some("lines[*].charges[*].reason_code"));
        doc["delivery"] = Value::Null;
        assert_eq!(located(&doc, "BR-IC-12").as_deref(), Some("delivery.address"), "what is missing");
        doc["note"] = Value::from("x".repeat(MAX_SEARCHED));
        assert_eq!(located(&doc, "BR-CO-09"), None, "too large to be searched");
        assert_eq!(located(&doc, "BR-CL-23").as_deref(), Some("lines[*].unit_code"));
    }

    #[test]
    fn every_template_names_a_field_of_the_model() {
        let catalogue = |text: &str| -> Value { serde_json::from_str(text).unwrap() };
        let (uae, en16931) = (catalogue(super::super::FIELDS), catalogue(super::super::FIELDS_EN16931));
        let all = CANDIDATES.iter().map(|c| (&uae, c)).chain(official::CANDIDATES.iter().map(|c| (&en16931, c)));
        for (known, (rule, templates)) in all.clone() {
            for t in *templates {
                let t = t.trim_start_matches('-');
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
        let mut rules: Vec<_> = all.flat_map(|(_, (rules, _))| rules.split(' ')).collect();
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
        let v = crate::ubl::fatal("ibr-cl-23", "");
        let paths = locate(body.as_bytes(), &[v], Judge::today(crate::pint::CURRENT, &Default::default()));
        assert_eq!(paths, [Some("lines[1].unit_code".to_string())]);
    }
}
