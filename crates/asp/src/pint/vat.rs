//! Aggregate line bases and document adjustments once. Subtotals use a lookup,
//! even for a document with a separate rate and subtotal for every line.
use std::collections::{HashMap, HashSet};

use rust_decimal::Decimal as D;

use super::money::{close, vat_amount};
use super::rules::{Node, Rules};
use crate::ubl::WS;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Category {
    Standard,
    Zero,
    Exempt,
    Outside,
    Reverse,
    Additional,
}
use Category::*;

fn category(s: &str) -> Option<Category> {
    match s.trim_matches(WS) {
        "S" => Some(Standard),
        "Z" => Some(Zero),
        "E" => Some(Exempt),
        "O" => Some(Outside),
        "AE" => Some(Reverse),
        "N" => Some(Additional),
        _ => None,
    }
}

type Key = (Category, Option<D>);
fn key(code: Category, rate: Option<D>) -> Key {
    (code, if matches!(code, Standard | Additional) { rate } else { None })
}

#[derive(Default)]
struct Breakdown {
    bases: HashMap<Key, Option<D>>,
    used: HashSet<Category>,
    subtotals: HashMap<Category, usize>,
    non_exempt: bool,
}

impl Breakdown {
    fn add(&mut self, k: Key, base: D, subtract: bool) {
        let sum = self.bases.entry(k).or_insert(Some(D::ZERO));
        *sum = sum.and_then(|total| if subtract { total.checked_sub(base) } else { total.checked_add(base) });
    }
    fn count(&self, c: Category) -> usize {
        self.subtotals.get(&c).copied().unwrap_or_default()
    }
}

impl Rules<'_> {
    pub fn vat(&mut self) {
        let mut b = Breakdown::default();
        let buyer_tax = self
            .root
            .group("AccountingCustomerParty")
            .group("Party")
            .path("PartyTaxScheme", "CompanyID")
            .next()
            .is_some();
        for l in self.root.groups(if self.invoice { "InvoiceLine" } else { "CreditNoteLine" }) {
            self.line_tax(&mut b, l, buyer_tax);
        }
        for a in self.all("AllowanceCharge") {
            self.adjustment_tax(&mut b, a);
        }
        // Categories in use, wherever they are: standard rate on items and allowances or charges; the others with
        // the VAT scheme on any category, the breakdown's own included (aligned-ibrp-*-01).
        let all: Vec<_> = self.all("ClassifiedTaxCategory").chain(self.all("TaxCategory")).collect();
        for cat in &all {
            match category(&cat.value("ID")) {
                Some(Standard) if cat.name() == "ClassifiedTaxCategory" || cat.parent().name() == "AllowanceCharge" => {
                    b.used.insert(Standard);
                }
                Some(c) if c != Standard && cat.vat() => {
                    b.used.insert(c);
                }
                _ => {}
            }
        }
        for subtotal in self.all("TaxSubtotal") {
            self.any_subtotal(subtotal);
        }
        for subtotal in self.root.groups("TaxTotal").flat_map(|t| t.groups("TaxSubtotal")) {
            self.subtotal(&mut b, subtotal);
        }
        for cat in all.iter().filter(|c| c.name() == "TaxCategory" && c.value("ID") == "S") {
            self.at(*cat);
            self.require("ibr-190-ae", cat.fields("Percent").all(|p| p.num_text() == Some(D::from(5))));
        }
        self.require("ibr-151-ae", !matches!(self.type_code.as_str(), "380" | "381") || b.non_exempt);
        self.require("aligned-ibrp-s-01", b.used.contains(&Standard) == (b.count(Standard) > 0));
        for (c, id) in [(Zero, "aligned-ibrp-z-01"), (Exempt, "aligned-ibrp-e-01"), (Outside, "aligned-ibrp-o-01")] {
            self.require(id, b.count(c) == 1 || !b.used.contains(&c) && b.count(c) == 0);
        }
        self.require("aligned-ibrp-ae-01-ae", !b.used.contains(&Reverse) || b.count(Reverse) > 0);
        let additional =
            all.iter().any(|c| c.name() == "TaxCategory" && c.vat() && c.value("ID").trim_matches(WS) == "N");
        let breakdowns = self.all("TaxSubtotal").filter(|s| s.group("TaxCategory").value("ID") == "N").count();
        self.require("ibr-105-ae", !additional || breakdowns == 1);
    }

    fn line_tax(&mut self, b: &mut Breakdown, l: Node<'_>, buyer_tax: bool) {
        self.at(l);
        let item = l.group("Item");
        let cats: Vec<_> = item.groups("ClassifiedTaxCategory").collect();
        let extension = l.group("ItemPriceExtension");
        let has_tax = extension.path("TaxTotal", "TaxAmount").next().is_some();
        let zero_tax = extension.groups("TaxTotal").any(|t| t.num("TaxAmount") == Some(D::ZERO));
        let base = l.num("LineExtensionAmount").unwrap_or_default();
        let reason = cats.iter().any(|c| c.has("TaxExemptionReasonCode"));
        self.require("ibr-145-ae", if self.legacy { !cats.is_empty() } else { cats.iter().any(|c| c.has("ID")) });
        self.require("ibr-123-ae", self.scope != self.legacy || cats.len() == 1);
        self.require("ibr-194-ae", extension.has("Amount"));
        self.require("ibr-sr-38", item.path("ClassifiedTaxCategory", "TaxExemptionReason").count() <= 1);
        let mut seen = HashSet::new();
        let standard = item.group("StandardItemIdentification").field("ID");
        let mut additional = false;
        let mut positive = false;
        for cat in cats {
            self.at(cat);
            let raw = cat.value("ID");
            let code = category(&raw);
            let rate = cat.num("Percent");
            self.require("ibr-sr-58", self.legacy && !self.invoice || cat.has("ID"));
            self.require("ibr-104-ae", code == Some(Exempt) || has_tax && extension.has("Amount"));
            b.non_exempt |= !matches!(code, Some(Exempt | Outside));
            additional |= raw == "N";
            positive |= rate.is_some_and(|r| r > D::ZERO);
            self.require("ibr-167-ae", raw != "E" || reason);
            let Some(c) = code else { continue };
            let k = key(c, rate);
            if seen.insert(k) {
                b.add(k, base, false);
            }
            if !cat.vat() {
                continue;
            }
            match c {
                Standard => self.require("aligned-ibrp-s-05", rate.is_some_and(|r| r > D::ZERO)),
                Zero => {
                    self.require("aligned-ibrp-z-05", rate == Some(D::ZERO));
                    self.require("ibr-165-ae", zero_tax);
                }
                Exempt => {
                    self.require("aligned-ibrp-e-05", rate.is_none());
                    self.require("ibr-163-ae", !has_tax);
                }
                Outside => self.require("aligned-ibrp-o-05", rate.is_none()),
                Reverse => {
                    self.require("aligned-ibrp-ae-05-ae", rate.is_some());
                    self.require("ibr-103-ae", buyer_tax);
                    self.require("ibr-162-ae", zero_tax);
                    self.require(
                        "ibr-174-ae",
                        standard.exists() && standard.attr("schemeID").is_none_or(|s| s == "0160"),
                    );
                }
                Additional => {}
            }
        }
        self.at(l);
        self.require("ibr-111-ae", !additional || positive);
    }

    fn adjustment_tax(&mut self, b: &mut Breakdown, a: Node<'_>) {
        let charge = matches!(a.value("ChargeIndicator").trim_matches(WS), "true" | "1");
        let rule = |discount, fee| if charge { fee } else { discount };
        let amount = a.num("Amount").unwrap_or_default();
        let document = matches!(a.parent().name(), "Invoice" | "CreditNote");
        let mut seen = HashSet::new();
        for cat in a.groups("TaxCategory") {
            self.at(cat);
            let raw = cat.value("ID");
            let Some(c) = category(&raw) else { continue };
            let rate = cat.num("Percent");
            let k = key(c, rate);
            if document && c != Additional && seen.insert(k) {
                b.add(k, amount, !charge);
            } else if c == Standard {
                // A standard rated allowance or charge anywhere makes its rate one of the breakdown's (s-08 adds
                // only the document level ones).
                b.bases.entry(k).or_insert(Some(D::ZERO));
            }
            if !cat.vat() {
                continue;
            }
            match c {
                Standard => {
                    self.require(rule("aligned-ibrp-s-06", "aligned-ibrp-s-07"), rate.is_some_and(|r| r > D::ZERO))
                }
                Zero => self.require(rule("aligned-ibrp-z-06", "aligned-ibrp-z-07"), rate == Some(D::ZERO)),
                Exempt => self.require(rule("aligned-ibrp-e-06", "aligned-ibrp-e-07"), rate == Some(D::ZERO)),
                Outside => self.require(rule("aligned-ibrp-o-06", "aligned-ibrp-o-07"), rate.is_none()),
                Reverse => self.require(
                    rule("aligned-ibrp-ae-06", "aligned-ibrp-ae-07"),
                    rate.is_some_and(|r| if self.legacy { r.is_zero() } else { r > D::ZERO }),
                ),
                Additional => {}
            }
        }
    }

    /// Every VAT breakdown, a line's or an item price's too.
    fn any_subtotal(&mut self, s: Node<'_>) {
        self.at(s);
        let cat = s.group("TaxCategory");
        let raw = cat.value("ID");
        self.require("aligned-ibrp-045", s.has("TaxableAmount"));
        self.require("aligned-ibrp-046", s.has("TaxAmount"));
        self.require("aligned-ibrp-047", cat.vat() && cat.has("ID"));
        self.require(
            "aligned-ibrp-048",
            cat.vat() && (cat.has("Percent") || matches!(category(&raw), Some(Outside | Exempt))),
        );
        self.require("ibr-119-ae", matches!(raw.as_str(), "O" | "E") != cat.has("Percent"));
        self.require("ibr-sr-32", cat.fields("TaxExemptionReason").count() <= 1);
    }

    fn subtotal(&mut self, b: &mut Breakdown, s: Node<'_>) {
        self.at(s);
        let cat = s.group("TaxCategory");
        let raw = cat.value("ID");
        let code = category(&raw);
        let rate = cat.num("Percent");
        let base = s.num("TaxableAmount");
        let tax = s.num("TaxAmount");
        let Some(c) = code else { return };
        if cat.vat() || c == Standard {
            *b.subtotals.entry(c).or_default() += 1;
        }
        if !cat.vat() {
            return;
        }
        let bucket = b.bases.get(&key(c, rate));
        if matches!(c, Standard | Additional) {
            let ok = rate.is_some() && bucket.copied().flatten().zip(base).is_some_and(|(x, y)| close(x, y));
            if c == Additional {
                self.require("ibr-102-ae", ok);
                self.require("ibr-108-ae", tax == Some(D::ZERO));
            } else {
                self.require("aligned-ibrp-s-08", ok);
                let computed = base.zip(rate).and_then(|(x, r)| vat_amount(x, r));
                self.require("aligned-ibrp-s-09", computed.zip(tax).is_some_and(|(x, y)| close(x, y.abs())));
                self.require("aligned-ibrp-s-10", !cat.has("TaxExemptionReason") && !cat.has("TaxExemptionReasonCode"));
            }
            return;
        }
        let (base_rule, tax_rule) = match c {
            Zero => {
                self.require("ibr-120-ae", rate == Some(D::ZERO));
                ("aligned-ibrp-z-08", "aligned-ibrp-z-09")
            }
            Exempt => {
                self.require("ibr-121-ae", rate.is_none());
                ("aligned-ibrp-e-08", "aligned-ibrp-e-09")
            }
            Outside => {
                self.require("aligned-ibrp-o-11-ae", rate.is_none());
                ("aligned-ibrp-o-08", "aligned-ibrp-o-09")
            }
            Reverse => ("aligned-ibrp-ae-08-ae", "aligned-ibrp-ae-09-ae"),
            _ => return,
        };
        self.require(base_rule, base.is_some() && base == bucket.copied().unwrap_or(Some(D::ZERO)));
        self.require(tax_rule, tax == Some(D::ZERO));
    }
}
