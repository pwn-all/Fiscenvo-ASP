//! Line amounts, the VAT breakdown and the document totals as PINT AE / EN 16931 define them; the steps are in
//! docs/JSON-INVOICES.md ("How the totals are calculated") so that a client can reproduce every figure. Decimal
//! and checked throughout: an overflow is the client's error at the field, never a panic or a float.
use std::collections::HashMap;

use rust_decimal::{Decimal as D, RoundingStrategy};

use super::Problem;
use super::model::{Adjustment, Category, Document, LineAdjustment, Money, Num, Totals};

/// Rounds to 2 decimals as the PINT rules' XPath round() does: a half goes up (towards +∞).
pub fn round2(x: D) -> D {
    if x.is_sign_negative() { rounded(x, RoundingStrategy::MidpointTowardZero) } else { half_away(x) }
}

/// Rounds to 2 decimals, a half away from zero, so that a negative invoice takes back exactly what the invoice asked
/// for (BIS Billing 3.0, 5.6.2). Which way a negative half goes its text does not say, and its rules allow 0.02.
fn half_away(x: D) -> D {
    rounded(x, RoundingStrategy::MidpointAwayFromZero)
}

fn rounded(x: D, strategy: RoundingStrategy) -> D {
    let r = x.round_dp_with_strategy(2, strategy);
    if r.is_zero() { D::ZERO } else { r }
}

/// An amount as written in the UBL and our answers: exactly 2 decimals.
pub fn fixed2(x: D) -> String {
    let mut r = round2(x);
    r.rescale(2);
    r.to_string()
}

/// A category's VAT: |taxable| × rate / 100 rounded half up, with the taxable amount's sign (the PINT AE form of
/// EN 16931 BR-S-09, aligned-ibrp-s-09).
pub fn vat_of(taxable: D, rate: D) -> Option<D> {
    let v = round2(taxable.abs().checked_mul(rate)?.checked_div(D::ONE_HUNDRED)?);
    Some(if taxable.is_sign_negative() { -v } else { v })
}

pub struct LineAmounts {
    pub base_quantity: D,
    pub gross_price: D,
    pub discount: D,
    pub allowances: Vec<D>,
    pub charges: Vec<D>,
    pub net: D,
    /// The rate written for the line (`rate_written`).
    pub rate: Option<D>,
    /// PINT AE: BTAE-08 and BTAE-10, the line's VAT and its amount with VAT, in AED.
    pub aed: Option<(Option<D>, D)>,
}

pub struct Subtotal {
    pub category: Category,
    pub rate: Option<D>,
    pub taxable: D,
    pub tax: D,
}

pub struct Computed {
    pub lines: Vec<LineAmounts>,
    /// Document level allowances and charges: amount and the rate written.
    pub allowances: Vec<(D, Option<D>)>,
    pub charges: Vec<(D, Option<D>)>,
    pub breakdown: Vec<Subtotal>,
    pub line_total: D,
    pub allowance_total: D,
    pub charge_total: D,
    pub total_without_vat: D,
    pub vat_total: D,
    pub total_with_vat: D,
    pub paid: D,
    pub rounding: D,
    pub amount_due: D,
    /// AED per unit of the document currency, for a document in another currency.
    pub fx: Option<D>,
    pub vat_total_aed: Option<D>,
    pub total_with_vat_aed: Option<D>,
    /// The amounts written as PINT AE 1.0.4's artefacts compute them (`legacy_round`), by field.
    pub half_cents: Vec<String>,
}

impl Computed {
    pub fn totals(&self) -> Totals {
        let m = |d: D| Some(Money(d));
        Totals {
            line_total: m(self.line_total),
            allowance_total: m(self.allowance_total),
            charge_total: m(self.charge_total),
            total_without_vat: m(self.total_without_vat),
            vat_total: m(self.vat_total),
            total_with_vat: m(self.total_with_vat),
            amount_due: m(self.amount_due),
            vat_total_aed: self.vat_total_aed.map(Money),
            total_with_vat_aed: self.total_with_vat_aed.map(Money),
            vat_breakdown: Some(
                self.breakdown
                    .iter()
                    .map(|s| super::model::Breakdown {
                        category: s.category,
                        rate: s.rate.map(Num),
                        taxable_amount: Money(s.taxable),
                        tax_amount: Money(s.tax),
                    })
                    .collect(),
            ),
        }
    }
}

/// PINT AE 1.0.4's official artefacts compute a line's net amount and an allowance or charge from its percentage
/// in binary floating point (XPath doubles: `round(x * 100) div 100`), so at an exact half cent they can round
/// down where exact decimal arithmetic rounds up (1.0.5 computes exactly and accepts a difference of 0.02). Their
/// result, when it differs by a cent, is the one both releases' artefacts accept: we write it.
fn legacy_round(x: f64) -> Option<D> {
    let cents = (x * 100.0 + 0.5).floor();
    (cents.is_finite() && cents.abs() < 1e15).then(|| D::new(cents as i64, 2))
}

/// A decimal as the 1.0.4 artefacts read it (XPath number() of its text).
fn double(d: D) -> f64 {
    d.normalize().to_string().parse().unwrap_or(f64::NAN)
}

/// Collects problems; a failed checked operation is reported once at its field.
struct Calc {
    problems: Vec<Problem>,
    /// PINT AE, not EN 16931.
    uae: bool,
    /// Write the amounts PINT AE 1.0.4's artefacts accept at a half cent (`legacy_round`); off when the client's
    /// stated totals follow exact rounding throughout.
    interop: bool,
    /// Where it did.
    half_cents: Vec<String>,
}

impl Calc {
    fn round(&self, x: D) -> D {
        if self.uae { round2(x) } else { half_away(x) }
    }

    fn value(&mut self, v: Option<D>, path: &str) -> D {
        v.unwrap_or_else(|| {
            self.problems.push(Problem::new(path, "json-value", "the amounts are too large to calculate with"));
            D::ZERO
        })
    }

    fn add(&mut self, a: D, b: D, path: &str) -> D {
        self.value(a.checked_add(b), path)
    }

    fn sub(&mut self, a: D, b: D, path: &str) -> D {
        self.value(a.checked_sub(b), path)
    }

    /// The exact amount, or with `interop` the 1.0.4 artefacts' one when it is a cent away (`legacy_round`).
    fn interoperable(&mut self, exact: D, legacy: f64, path: String) -> D {
        match legacy_round(legacy) {
            Some(l)
                if self.interop && l.checked_sub(exact).is_some_and(|d| !d.is_zero() && d.abs() <= D::new(1, 2)) =>
            {
                self.half_cents.push(path);
                l
            }
            _ => exact,
        }
    }

    /// An allowance or charge amount: as given, or Base amount × Percentage / 100 rounded (which a given amount
    /// must then equal).
    fn adjustment(&mut self, amount: Option<Money>, base: Option<Money>, percent: Option<Num>, path: &str) -> D {
        match (amount, base, percent) {
            (amount, Some(b), Some(p)) => {
                let exact = b.0.checked_mul(p.0).and_then(|x| x.checked_div(D::ONE_HUNDRED)).map(|x| self.round(x));
                let exact = self.value(exact, &format!("{path}.base_amount"));
                let computed = self.interoperable(exact, double(b.0) * double(p.0) / 100.0, format!("{path}.amount"));
                match amount {
                    Some(a) if a.0 == exact || a.0 == computed => a.0,
                    Some(a) => {
                        self.problems.push(
                            Problem::new(
                                &format!("{path}.amount"),
                                "json-total",
                                format!("is {}, but base_amount × percent / 100 is {}", fixed2(a.0), fixed2(computed)),
                            )
                            .expected(fixed2(computed)),
                        );
                        computed
                    }
                    None => computed,
                }
            }
            (_, Some(_), None) => {
                self.problems.push(Problem::new(
                    &format!("{path}.percent"),
                    "json-schema",
                    "is required with base_amount",
                ));
                D::ZERO
            }
            (_, None, Some(_)) => {
                self.problems.push(Problem::new(
                    &format!("{path}.base_amount"),
                    "json-schema",
                    "is required with percent",
                ));
                D::ZERO
            }
            (Some(a), None, None) => a.0,
            (None, None, None) => {
                self.problems.push(Problem::new(
                    &format!("{path}.amount"),
                    "json-schema",
                    "is required (or base_amount with percent)",
                ));
                D::ZERO
            }
        }
    }

    fn line_adjustments(&mut self, list: &[LineAdjustment], path: &str) -> Vec<D> {
        list.iter()
            .enumerate()
            .map(|(k, a)| self.adjustment(a.amount, a.base_amount, a.percent, &format!("{path}[{k}]")))
            .collect()
    }

    fn document_adjustments(&mut self, list: &[Adjustment], path: &str) -> Vec<(D, Option<D>)> {
        list.iter()
            .enumerate()
            .map(|(k, a)| {
                let amount = self.adjustment(a.amount, a.base_amount, a.percent, &format!("{path}[{k}]"));
                (amount, rate_written(self.uae, a.vat.category, a.vat.rate, true))
            })
            .collect()
    }
}

/// The rate written for a category: a zero-rated line or allowance without one gets 0, and so does an exempt
/// document level allowance or charge (PINT AE wants 0 there and no rate on exempt lines). EN 16931 wants 0 for every
/// category without VAT, but none for O.
fn rate_written(uae: bool, category: Category, rate: Option<Num>, document_level: bool) -> Option<D> {
    match (category, rate) {
        (_, Some(r)) => Some(r.0),
        (Category::Z, None) => Some(D::ZERO),
        (Category::E, None) if document_level || !uae => Some(D::ZERO),
        (Category::AE | Category::K | Category::G, None) if !uae => Some(D::ZERO),
        _ => None,
    }
}

/// Whether an invoice charges VAT (or the tax that stands for it) in this category.
fn taxed(category: Category) -> bool {
    matches!(category, Category::S | Category::L | Category::M)
}

/// The breakdown key: standard and additional rates are grouped per rate, every other category once.
fn key(category: Category, rate: Option<D>) -> (Category, Option<D>) {
    (category, if taxed(category) || category == Category::N { rate.map(|r| r.normalize()) } else { None })
}

/// The amounts of `doc`. With `interop`, a line net amount or a percentage allowance of a PINT AE document at an exact
/// half cent is written as 1.0.4's artefacts compute it (`legacy_round`).
pub fn compute(doc: &Document, interop: bool) -> Result<Computed, Vec<Problem>> {
    let uae = doc.specification.is_uae();
    let mut c = Calc { problems: Vec::new(), uae, interop: interop && uae, half_cents: Vec::new() };
    let foreign = uae && doc.currency.as_str() != "AED";
    let fx = match (foreign, doc.exchange_rate) {
        (true, Some(r)) if r.0 > D::ZERO => Some(r.0),
        (true, Some(_)) => {
            c.problems.push(Problem::new("exchange_rate", "json-value", "must be greater than zero"));
            None
        }
        (true, None) => {
            c.problems.push(Problem::new(
                "exchange_rate",
                "json-schema",
                "is required when the currency is not AED (AED per unit of the currency, BTAE-04)",
            ));
            None
        }
        (false, Some(_)) if uae => {
            c.problems.push(Problem::new("exchange_rate", "json-schema", "is only for a currency other than AED"));
            None
        }
        (false, _) => None,
    };
    let rate_aed = fx.unwrap_or(D::ONE);
    let mut lines = Vec::with_capacity(doc.lines.len());
    let mut groups: HashMap<(Category, Option<D>), usize> = HashMap::new();
    let mut breakdown: Vec<Subtotal> = Vec::new();
    let mut group = |category: Category, rate: Option<D>| {
        *groups.entry(key(category, rate)).or_insert_with(|| {
            let rate = match category {
                Category::E | Category::O if uae => None,
                Category::Z => Some(D::ZERO),
                _ if uae || taxed(category) => rate.map(|r| r.normalize()),
                // O too: BR-48 lets it be left out, the German rules do not (BR-DE-14, DE-R-014).
                _ => Some(D::ZERO),
            };
            breakdown.push(Subtotal { category, rate, taxable: D::ZERO, tax: D::ZERO });
            breakdown.len() - 1
        })
    };
    let mut line_total = D::ZERO;
    let mut contributions: Vec<(usize, D, &'static str)> = Vec::new();
    for (i, l) in doc.lines.iter().enumerate() {
        let path = format!("lines[{i}]");
        let base_quantity = l.base_quantity.map_or(D::ONE, |b| b.0);
        if base_quantity <= D::ZERO {
            c.problems.push(Problem::new(&format!("{path}.base_quantity"), "json-value", "must be greater than zero"));
            continue;
        }
        if l.price.0 < D::ZERO {
            let rule = if uae { "PINT AE ibr-027" } else { "EN 16931 BR-27" };
            c.problems.push(Problem::new(
                &format!("{path}.price"),
                "json-value",
                format!("must not be negative ({rule})"),
            ));
        }
        let gross_price = l.gross_price.map_or(l.price.0, |g| g.0);
        let discount = c.sub(gross_price, l.price.0, &format!("{path}.gross_price"));
        if discount < D::ZERO {
            c.problems.push(Problem::new(
                &format!("{path}.gross_price"),
                "json-value",
                "must not be lower than price (price is the net price after the price discount)",
            ));
        }
        // ("Item net price" ÷ base quantity) × quantity, rounded on its own (PINT AE 4.1.3, BIS Billing 3.0 10.2.2).
        let base = l.quantity.0.checked_mul(l.price.0).and_then(|x| x.checked_div(base_quantity)).map(|x| c.round(x));
        let base = c.value(base, &format!("{path}.quantity"));
        let allowances = c.line_adjustments(&l.allowances, &format!("{path}.allowances"));
        let charges = c.line_adjustments(&l.charges, &format!("{path}.charges"));
        let mut net = base;
        for a in &charges {
            net = c.add(net, *a, &path);
        }
        for a in &allowances {
            net = c.add(net, -*a, &path);
        }
        let exact = net;
        let sum = |list: &[D]| list.iter().fold(0.0, |s, a| s + double(*a));
        let legacy =
            double(l.quantity.0) * (double(l.price.0) / double(base_quantity)) + sum(&charges) - sum(&allowances);
        net = c.interoperable(net, legacy, format!("{path}.net_amount"));
        if let Some(stated) = l.net_amount.filter(|n| n.0 == exact) {
            net = stated.0;
        }
        let rate = rate_written(uae, l.vat.category, l.vat.rate, false);
        let aed = uae.then(|| {
            let vat = match l.vat.category {
                Category::E => None,
                Category::S => Some(c.value(vat_of(net, rate.unwrap_or_default()), &format!("{path}.vat.rate"))),
                _ => Some(D::ZERO),
            };
            let vat_aed = vat.map(|v| c.value(v.checked_mul(rate_aed).map(round2), &path));
            let gross = c.add(net, vat.unwrap_or_default(), &path);
            (vat_aed, c.value(gross.checked_mul(rate_aed).map(round2), &path))
        });
        if let Some(stated) = l.net_amount.filter(|n| n.0 != net) {
            c.problems.push(
                Problem::new(
                    &format!("{path}.net_amount"),
                    "json-total",
                    format!("is {}, but the line's net amount is {}", fixed2(stated.0), fixed2(net)),
                )
                .expected(fixed2(net)),
            );
        }
        line_total = c.add(line_total, net, "lines");
        contributions.push((group(l.vat.category, rate), net, "lines"));
        lines.push(LineAmounts { base_quantity, gross_price, discount, allowances, charges, net, rate, aed });
    }
    let allowances = c.document_adjustments(&doc.allowances, "allowances");
    let charges = c.document_adjustments(&doc.charges, "charges");
    let mut allowance_total = D::ZERO;
    for ((amount, rate), a) in allowances.iter().zip(&doc.allowances) {
        allowance_total = c.add(allowance_total, *amount, "allowances");
        contributions.push((group(a.vat.category, *rate), -*amount, "allowances"));
    }
    let mut charge_total = D::ZERO;
    for ((amount, rate), a) in charges.iter().zip(&doc.charges) {
        charge_total = c.add(charge_total, *amount, "charges");
        contributions.push((group(a.vat.category, *rate), *amount, "charges"));
    }
    for (g, amount, path) in contributions {
        breakdown[g].taxable = c.add(breakdown[g].taxable, amount, path);
    }
    let mut vat_total = D::ZERO;
    for s in &mut breakdown {
        if taxed(s.category) {
            s.tax = c.value(vat_of(s.taxable, s.rate.unwrap_or_default()), "lines");
        }
        vat_total = c.add(vat_total, s.tax, "lines");
    }
    // (0 goes with either sign: PEPPOL-EN16931-R055, which the Dutch rules do not have.)
    let opposite = |a: D| !a.is_zero() && !vat_total.is_zero() && a.is_sign_negative() != vat_total.is_sign_negative();
    if doc.vat_accounting.as_ref().is_some_and(|a| !uae && opposite(a.vat_total.0)) {
        let vat = format!("the VAT in {}, which is {}", doc.currency.as_str(), fixed2(vat_total));
        c.problems.push(Problem::new("vat_accounting.vat_total", "json-value", format!("must have the sign of {vat}")));
    }
    let adjustments = c.sub(charge_total, allowance_total, "allowances");
    let total_without_vat = c.add(line_total, adjustments, "lines");
    let total_with_vat = c.add(total_without_vat, vat_total, "lines");
    let paid = doc.paid_amount.map_or(D::ZERO, |p| p.0);
    let rounding = doc.rounding_amount.map_or(D::ZERO, |r| r.0);
    let unpaid = c.sub(rounding, paid, "paid_amount");
    let amount_due = c.add(total_with_vat, unpaid, "paid_amount");
    let aed = |c: &mut Calc, v: D| fx.map(|r| c.value(v.checked_mul(r).map(round2), "exchange_rate"));
    let vat_total_aed = aed(&mut c, vat_total);
    let total_with_vat_aed = aed(&mut c, total_with_vat);
    let computed = Computed {
        lines,
        allowances,
        charges,
        breakdown,
        line_total,
        allowance_total,
        charge_total,
        total_without_vat,
        vat_total,
        total_with_vat,
        paid,
        rounding,
        amount_due,
        fx,
        vat_total_aed,
        total_with_vat_aed,
        half_cents: std::mem::take(&mut c.half_cents),
    };
    if let Some(stated) = &doc.totals {
        compare(&mut c.problems, uae, stated, &computed);
    }
    if c.problems.is_empty() { Ok(computed) } else { Err(c.problems) }
}

/// Every total the client stated must equal ours.
fn compare(problems: &mut Vec<Problem>, uae: bool, stated: &Totals, ours: &Computed) {
    let mut check = |field: &str, stated: Option<Money>, ours: Option<D>| {
        let Some(s) = stated else { return };
        match ours {
            Some(o) if o == s.0 => {}
            Some(o) => problems.push(
                Problem::new(
                    &format!("totals.{field}"),
                    "json-total",
                    format!("is {}, but it is {}", fixed2(s.0), fixed2(o)),
                )
                .expected(fixed2(o)),
            ),
            // (Another specification does not have the field at all: `en16931::foreign`.)
            None if !uae => {}
            None => problems.push(Problem::new(
                &format!("totals.{field}"),
                "json-total",
                "is only for a document in a currency other than AED",
            )),
        }
    };
    check("line_total", stated.line_total, Some(ours.line_total));
    check("allowance_total", stated.allowance_total, Some(ours.allowance_total));
    check("charge_total", stated.charge_total, Some(ours.charge_total));
    check("total_without_vat", stated.total_without_vat, Some(ours.total_without_vat));
    check("vat_total", stated.vat_total, Some(ours.vat_total));
    check("total_with_vat", stated.total_with_vat, Some(ours.total_with_vat));
    check("amount_due", stated.amount_due, Some(ours.amount_due));
    check("vat_total_aed", stated.vat_total_aed, ours.vat_total_aed);
    check("total_with_vat_aed", stated.total_with_vat_aed, ours.total_with_vat_aed);
    let Some(groups) = &stated.vat_breakdown else { return };
    // Each of ours, and whether one of theirs is it.
    let mut known: HashMap<_, _> = ours.breakdown.iter().map(|s| (key(s.category, s.rate), (s, false))).collect();
    for (k, g) in groups.iter().enumerate() {
        let rate = g.rate.map(|r| r.0);
        let group = format!("{} group{}", g.category.code(), rate_text(rate));
        match known.get_mut(&key(g.category, rate)) {
            None => problems.push(Problem::new(
                &format!("totals.vat_breakdown[{k}]"),
                "json-total",
                format!("there is no {group} in this document"),
            )),
            Some((_, true)) => problems.push(Problem::new(
                &format!("totals.vat_breakdown[{k}]"),
                "json-total",
                format!("is the {group} once more"),
            )),
            Some((s, seen)) => {
                *seen = true;
                // (The key says nothing of the rate where a category is one group whatever its rate.)
                let ours = s.rate.unwrap_or_default().normalize();
                if let Some(rate) = rate.filter(|r| *r != ours) {
                    let message = format!("is {}, but it is {ours}", rate.normalize());
                    let path = format!("totals.vat_breakdown[{k}].rate");
                    problems.push(Problem::new(&path, "json-total", message).expected(ours.to_string()));
                }
                for (field, stated, ours) in
                    [("taxable_amount", g.taxable_amount, s.taxable), ("tax_amount", g.tax_amount, s.tax)]
                {
                    if stated.0 != ours {
                        problems.push(
                            Problem::new(
                                &format!("totals.vat_breakdown[{k}].{field}"),
                                "json-total",
                                format!("is {}, but it is {}", fixed2(stated.0), fixed2(ours)),
                            )
                            .expected(fixed2(ours)),
                        );
                    }
                }
            }
        }
    }
    for s in &ours.breakdown {
        if !known[&key(s.category, s.rate)].1 {
            problems.push(Problem::new(
                "totals.vat_breakdown",
                "json-total",
                format!(
                    "misses the {} group{} (taxable {}, VAT {})",
                    s.category.code(),
                    rate_text(s.rate),
                    fixed2(s.taxable),
                    fixed2(s.tax)
                ),
            ));
        }
    }
}

fn rate_text(rate: Option<D>) -> String {
    rate.map(|r| format!(" at {}%", r.normalize())).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> D {
        s.parse().unwrap()
    }

    #[test]
    fn halves_round_up_and_vat_keeps_the_sign() {
        assert_eq!(round2(d("0.005")), d("0.01"));
        assert_eq!(round2(d("0.004999")), d("0.00"));
        assert_eq!(round2(d("-0.005")), D::ZERO, "XPath round(): towards +∞");
        assert_eq!(round2(d("-0.015")), d("-0.01"));
        assert_eq!(fixed2(d("-0.001")), "0.00", "no negative zero");
        assert_eq!(fixed2(d("1050")), "1050.00");
        assert_eq!(vat_of(d("0.10"), d("5")), Some(d("0.01")), "0.005 rounds up");
        assert_eq!(vat_of(d("-0.10"), d("5")), Some(d("-0.01")), "the magnitude rounds up, the sign follows");
        assert_eq!(vat_of(d("0.09"), d("5")), Some(d("0.00")));
        assert_eq!(vat_of(D::MAX, D::MAX), None);
        // EN 16931: what is taken back is what was asked for.
        assert_eq!((half_away(d("1.005")), half_away(d("-1.005"))), (d("1.01"), d("-1.01")));
        assert_eq!(fixed2(half_away(d("-0.001"))), "0.00", "no negative zero");
    }
}
