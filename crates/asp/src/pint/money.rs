//! XPath rounds halfway cases towards positive infinity. Never use Decimal's
//! arithmetic operators on document values. Missing operands and overflow fail
//! the equation, including when both sides are absent.
use rust_decimal::{Decimal as D, RoundingStrategy};

use super::rules::{Node, Rules};
use crate::ubl::WS;

fn round(x: D, places: u32) -> D {
    let strategy = if x.is_sign_negative() {
        RoundingStrategy::MidpointTowardZero
    } else {
        RoundingStrategy::MidpointAwayFromZero
    };
    x.round_dp_with_strategy(places, strategy)
}

/// 1.0.4 does this arithmetic in IEEE doubles (`number()`, `div`, `round()`): emulated exactly for that release.
fn double(n: Node<'_>, name: &str) -> f64 {
    n.value(name).trim_matches(WS).parse().unwrap_or(f64::NAN)
}

/// XPath round(): the nearest integer, halves towards positive infinity.
fn round_double(x: f64) -> f64 {
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1.0 } else { floor }
}

pub(super) fn close(a: D, b: D) -> bool {
    a.checked_sub(b).is_some_and(|x| x.abs() <= D::new(2, 2))
}

pub(super) fn percent(amount: D, rate: D) -> Option<D> {
    amount.checked_mul(rate)?.checked_div(D::ONE_HUNDRED)
}

pub(super) fn vat_amount(base: D, rate: D) -> Option<D> {
    percent(base.abs(), rate).map(|d| round(d, 2))
}
fn scale(field: Node<'_>, legacy: bool) -> u32 {
    if legacy {
        return 2;
    }
    match field.attr("currencyID").unwrap_or_default().trim_matches(WS) {
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        "CLF" | "UYW" => 4,
        _ => 2,
    }
}
fn valid_scale(field: Node<'_>, legacy: bool) -> bool {
    let s = field.text();
    (legacy || !s.contains(char::is_whitespace))
        && s.split_once('.').is_none_or(|(_, fraction)| fraction.len() <= scale(field, legacy) as usize)
}

fn matches_total(group: Node<'_>, field: &str, total: Option<D>, legacy: bool) -> bool {
    total.is_some_and(|amount| group.num(field) == Some(round(amount, scale(group.field(field), legacy))))
}

fn adjustments(parent: Node<'_>, charge: bool) -> Option<D> {
    parent
        .groups("AllowanceCharge")
        .filter(|ac| {
            let flag = ac.value("ChargeIndicator");
            if parent.name().ends_with("Line") {
                flag == if charge { "true" } else { "false" }
            } else {
                matches!(flag.trim_matches(WS), "true" | "1") == charge
            }
        })
        .try_fold(D::ZERO, |sum, ac| sum.checked_add(ac.num("Amount")?))
}

impl Rules<'_> {
    pub fn money(&mut self) {
        let root = self.root;
        let totals = root.group("LegalMonetaryTotal");
        let u = self.u;
        for (field, id) in [
            ("LineExtensionAmount", "ibr-012"),
            ("TaxExclusiveAmount", "ibr-013"),
            ("TaxInclusiveAmount", "ibr-014"),
            ("PayableAmount", "ibr-015"),
        ] {
            self.require(id, totals.has(field));
        }
        for (field, id) in [
            ("AllowanceTotalAmount", "ibr-121"),
            ("ChargeTotalAmount", "ibr-122"),
            ("TaxExclusiveAmount", "ibr-123"),
            ("TaxInclusiveAmount", "ibr-125"),
            ("PayableAmount", "ibr-091"),
        ] {
            self.require(id, valid_scale(totals.field(field), self.legacy));
        }
        let lines = root
            .groups(if self.invoice { "InvoiceLine" } else { "CreditNoteLine" })
            .try_fold(D::ZERO, |sum, l| sum.checked_add(l.num("LineExtensionAmount").unwrap_or_default()));
        self.require("ibr-co-10", matches_total(totals, "LineExtensionAmount", lines, self.legacy));
        for (charge, field, id) in
            [(false, "AllowanceTotalAmount", "ibr-co-11"), (true, "ChargeTotalAmount", "ibr-co-12")]
        {
            let exists = root
                .groups("AllowanceCharge")
                .any(|a| matches!(a.value("ChargeIndicator").trim_matches(WS), "true" | "1") == charge);
            self.require(
                id,
                !exists && !totals.has(field) || matches_total(totals, field, adjustments(root, charge), self.legacy),
            );
        }
        let included =
            root.groups("TaxTotal").any(|t| matches!(t.value("TaxIncludedIndicator").trim_matches(WS), "true" | "1"));
        if !included {
            let extended = totals.num("LineExtensionAmount");
            let ex = if totals.has("AllowanceTotalAmount") || totals.has("ChargeTotalAmount") {
                let expected = extended
                    .and_then(|x| x.checked_add(totals.num("ChargeTotalAmount").unwrap_or_default()))
                    .and_then(|x| x.checked_sub(totals.num("AllowanceTotalAmount").unwrap_or_default()));
                matches_total(totals, "TaxExclusiveAmount", expected, self.legacy)
            } else {
                extended.is_some() && extended == totals.num("TaxExclusiveAmount")
            };
            self.require("ibr-co-13", ex);
            let tax = u
                .tax_totals
                .iter()
                .take(if self.legacy { 1 } else { usize::MAX })
                .find(|(code, _)| code == &self.currency);
            let gross = tax.and_then(|(_, vat)| totals.num("TaxExclusiveAmount")?.checked_add(*vat));
            self.require("ibr-co-15", matches_total(totals, "TaxInclusiveAmount", gross, self.legacy));
        }
        let decimals = scale(totals.field("PayableAmount"), self.legacy);
        let net = |value: D, deduction: D| {
            if deduction.is_zero() { Some(value) } else { value.checked_sub(deduction).map(|v| round(v, decimals)) }
        };
        let prepaid = totals.num("PrepaidAmount").unwrap_or_default();
        let delta = totals.num("PayableRoundingAmount").unwrap_or_default();
        let due = u.tax_inclusive.and_then(|inc| net(inc, prepaid));
        self.require("ibr-co-16", due.is_some() && u.payable.and_then(|p| net(p, delta)) == due);
        self.require("ibr-093", !root.group("PrepaidPayment").exists() || totals.has("PrepaidAmount"));
        self.exchange();
        for t in root.groups("TaxTotal") {
            self.at(t);
            // The 1.0.4 artefacts' credit-note selector does not match UBL TaxTotal, so they check no credit note's
            // VAT amounts. Kept for the decimals (ibr-124); not for ibr-co-14 (EN 16931 BR-CO-14, fixed in 1.0.5):
            // a VAT breakdown that does not add up to the VAT total is refused in every release, on purpose.
            if self.invoice || !self.legacy {
                self.require("ibr-124", valid_scale(t.field("TaxAmount"), self.legacy));
            }
            let sum = t.groups("TaxSubtotal").try_fold(D::ZERO, |sum, n| sum.checked_add(n.num("TaxAmount")?));
            self.require(
                "ibr-co-14",
                !t.group("TaxSubtotal").exists() || matches_total(t, "TaxAmount", sum, self.legacy),
            );
        }
        for a in self.all("AllowanceCharge") {
            self.adjustment(a);
        }
    }

    fn exchange(&mut self) {
        let r = self.root;
        let u = self.u;
        let tc = r.value("TaxCurrencyCode");
        let stated = r.has("TaxCurrencyCode");
        let fx = r.group("TaxExchangeRate");
        let currency = self.currency.clone();
        let foreign = r.has("DocumentCurrencyCode") && currency != "AED";
        self.require("ibr-140-ae", !stated || tc == "AED");
        self.require("ibr-077", !stated || tc.trim_matches(WS) != u.currency);
        self.require("ibr-159-ae", currency == "AED" || foreign && fx.has("CalculationRate"));
        self.require(
            "ibr-153-ae",
            !(foreign && tc == "AED")
                || fx.value("SourceCurrencyCode") == currency
                    && fx.value("TargetCurrencyCode") == tc
                    && fx.has("CalculationRate"),
        );
        let in_aed =
            || r.groups("AdditionalDocumentReference").filter(|g| g.value("DocumentTypeCode") == "aedtotal-incl-vat");
        let described = in_aed().any(|g| g.has("DocumentDescription"));
        // At the reference that lacks its amount, else at the document, as `ubl::place_fields` has asp-btae-20.
        self.at(in_aed().next().filter(|_| !described).unwrap_or(r));
        self.require(
            "ibr-175-ae",
            currency == "AED" || foreign && tc == "AED" && u.tax_totals.iter().any(|(c, _)| c == "AED") && described,
        );
        // The document's n-th VAT total in a currency, or the document, which lacks it.
        let total = |code: &str, n: usize| {
            r.groups("TaxTotal").filter(|t| t.field("TaxAmount").attr("currencyID") == Some(code)).nth(n).unwrap_or(r)
        };
        if stated {
            self.require(
                "ibr-053",
                self.all("TaxTotal").any(|t| t.field("TaxAmount").attr("currencyID") == Some(tc.as_str())),
            );
            let signs = |c: &str| {
                u.tax_totals.iter().filter(|(k, _)| k == c).fold(0u8, |mask, (_, amt)| {
                    mask | if amt.is_zero() {
                        3
                    } else if amt.is_sign_negative() {
                        1
                    } else {
                        2
                    }
                })
            };
            let own = signs(&u.currency);
            // At the second one, whose sign is another, or at the document when it lacks either.
            self.at(if own == 0 { r } else { total(tc.trim_matches(WS), 0) });
            self.require("ibr-084", signs(tc.trim_matches(WS)) & own != 0);
        }
        if !self.legacy {
            self.at(total(&u.currency, 1));
            self.require("ibr-sr-65", u.tax_totals.iter().filter(|(c, _)| c == &u.currency).count() == 1);
            self.at(total(tc.trim_matches(WS), 1));
            self.require("ibr-sr-66", u.tax_totals.iter().filter(|(c, _)| c == tc.trim_matches(WS)).count() <= 1);
        }
    }

    fn adjustment(&mut self, a: Node<'_>) {
        self.at(a);
        let parent = a.parent();
        let flag = a.value("ChargeIndicator");
        let charge = matches!(flag.trim_matches(WS), "true" | "1");
        let price = parent.name() == "Price";
        let doc = matches!(parent.name(), "Invoice" | "CreditNote");
        if !self.legacy {
            self.require("ibr-082", matches!(flag.trim_matches(WS), "true" | "false"));
        }
        let rule = |discount, fee| if charge { fee } else { discount };
        // The reason code list and the exemption reason count apply at every level, the price's too.
        if a.has("AllowanceChargeReasonCode") {
            let reason = a.value("AllowanceChargeReasonCode");
            let valid = if charge {
                super::codes::charge_reason(reason.trim_matches(WS))
            } else {
                matches!(
                    reason.trim_matches(WS),
                    "41" | "42"
                        | "60"
                        | "62"
                        | "63"
                        | "64"
                        | "65"
                        | "66"
                        | "67"
                        | "68"
                        | "70"
                        | "71"
                        | "88"
                        | "95"
                        | "100"
                        | "102"
                        | "103"
                        | "104"
                        | "105"
                )
            };
            self.require(rule("ibr-cl-19", "ibr-cl-20"), valid);
        }
        for cat in a.groups("TaxCategory") {
            self.at(cat);
            self.require("ibr-sr-61", cat.fields("TaxExemptionReason").count() <= 1);
        }
        self.at(a);
        if price {
            self.require("ibr-083", flag.trim_matches(WS) == "false");
            if let Some(base) = a.num("BaseAmount") {
                let net = a.num("Amount").and_then(|v| base.checked_sub(v));
                self.require("aligned-ibrp-004", net.is_some() && parent.num("PriceAmount") == net);
            }
            return;
        }
        let why = a.has("AllowanceChargeReasonCode") || a.has("AllowanceChargeReason");
        self.require(rule("ibr-sr-30", "ibr-sr-31"), a.fields("AllowanceChargeReason").count() <= 1);
        self.require(if doc { rule("ibr-033", "ibr-038") } else { rule("ibr-042", "ibr-044") }, why);
        if charge && self.legacy {
            self.require("ibr-044", why);
        }
        self.require(
            rule("aligned-ibrp-032", "aligned-ibrp-037"),
            !doc || a.groups("TaxCategory").any(|c| c.vat() && c.has("ID")),
        );
        self.require(
            rule("aligned-ibrp-057", "aligned-ibrp-058"),
            a.has("MultiplierFactorNumeric") == a.has("BaseAmount"),
        );
        if self.legacy && a.has("BaseAmount") && a.has("MultiplierFactorNumeric") {
            let v = double(a, "BaseAmount") * double(a, "MultiplierFactorNumeric") / 100.0;
            let amount = double(a, "Amount");
            self.require(rule("ibr-131-ae", "ibr-146-ae"), amount == v || amount == round_double(v * 100.0) / 100.0);
        } else if let (Some(base), Some(rate), Some(amt)) =
            (a.num("BaseAmount"), a.num("MultiplierFactorNumeric"), a.num("Amount"))
        {
            self.require(rule("ibr-131-ae", "ibr-146-ae"), percent(base, rate).is_some_and(|v| close(v, amt)));
        }
        let reason = if self.legacy {
            a.has("AllowanceChargeReasonCode")
        } else {
            a.path("TaxCategory", "TaxExemptionReasonCode").next().is_some()
        };
        for cat in a.groups("TaxCategory") {
            self.at(cat);
            self.require(rule("ibr-115-ae", "ibr-114-ae"), cat.value("ID") != "N");
            self.require(rule("ibr-168-ae", "ibr-169-ae"), cat.value("ID") != "E" || reason);
        }
    }
    /// Every price, sub-lines' too.
    pub fn price(&mut self, price: Node<'_>) {
        self.at(price);
        let base = price.field("BaseQuantity");
        let line = price.parent();
        let units: Vec<_> =
            ["InvoicedQuantity", "CreditedQuantity"].iter().filter_map(|q| line.field(q).attr("unitCode")).collect();
        let quantity = line.has("InvoicedQuantity") || line.has("CreditedQuantity");
        self.require("ibr-088", base.attr("unitCode").is_none_or(|u| !quantity || units.contains(&u)));
        self.require("ibr-126-ae", base.exists() && price.path("AllowanceCharge", "BaseAmount").next().is_some());
    }
    pub fn line_amounts(&mut self, l: Node<'_>) {
        self.at(l);
        let price = l.group("Price");
        let quantity = if self.invoice { "InvoicedQuantity" } else { "CreditedQuantity" };
        let qty = l.field(quantity);
        self.require("ibr-022", qty.exists());
        self.require("ibr-023", qty.attr("unitCode").is_some());
        self.require("ibr-024", l.has("LineExtensionAmount"));
        self.require("ibr-026", price.has("PriceAmount"));
        self.require("ibr-027", price.num("PriceAmount").is_some_and(|v| v >= D::ZERO));
        self.require(
            "ibr-028",
            price.groups("AllowanceCharge").all(|a| a.num("BaseAmount").is_none_or(|v| v >= D::ZERO)),
        );
        self.require("ibr-087", price.num("BaseQuantity").is_none_or(|v| v > D::ZERO));
        self.require("ibr-111", price.path("AllowanceCharge", "Amount").count() <= 1);
        let expected = || {
            l.num(quantity)?
                .checked_mul(price.num("PriceAmount")?)?
                .checked_div(price.num("BaseQuantity")?)?
                .checked_add(adjustments(l, true)?)?
                .checked_sub(adjustments(l, false)?)
        };
        let ok = if self.legacy {
            let sum = |flag: &str| {
                l.groups("AllowanceCharge")
                    .filter(|ac| ac.value("ChargeIndicator") == flag)
                    .map(|ac| double(ac, "Amount"))
                    .sum::<f64>()
            };
            let x = double(l, quantity) * (double(price, "PriceAmount") / double(price, "BaseQuantity")) + sum("true")
                - sum("false");
            let y = double(l, "LineExtensionAmount");
            round_double(y * 100.0) / 100.0 == round_double(x * 100.0) / 100.0
        } else {
            expected().zip(l.num("LineExtensionAmount")).is_some_and(|(x, y)| close(x, y))
        };
        self.require("ibr-147-ae", ok);
    }
}

#[test]
fn rounding_and_slack_boundaries() {
    assert_eq!(round(D::new(-1005, 3), 2), -D::ONE);
    assert_eq!(round(D::new(1005, 3), 2), D::new(101, 2));
    assert!(close(D::ZERO, D::new(-2, 2)));
    assert!(!close(D::MAX, D::MIN));
    assert_eq!(percent(D::MAX, D::MAX), None);
}
