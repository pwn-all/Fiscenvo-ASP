//! Namespace-aware selectors. An absent parent produces an empty path.
//! Existence and non-empty text are different predicates in PINT.
use std::collections::{BTreeMap, HashSet};

use peppol::xml::{Document, NodeId};
use rust_decimal::Decimal;

use crate::ubl::{CAC, CBC, Kind, Ubl, Violation, WS, deepest, fatal, place};

/// Where each rule looks, and what is wrong when it fails.
const TEXTS: &str = include_str!("texts.txt");

#[derive(Clone, Copy)]
pub(super) struct Node<'a> {
    doc: &'a Document,
    id: Option<NodeId>,
}
impl<'a> Node<'a> {
    pub fn new(doc: &'a Document, id: NodeId) -> Self {
        Self { doc, id: Some(id) }
    }
    pub fn exists(self) -> bool {
        self.id.is_some()
    }
    pub fn name(self) -> &'a str {
        self.id.map_or("", |i| self.doc.el(i).local.as_str())
    }
    /// Whether an ancestor has this name (XPath `ancestor::`).
    pub fn within(self, name: &str) -> bool {
        let mut n = self.parent();
        while n.exists() {
            if n.name() == name {
                return true;
            }
            n = n.parent();
        }
        false
    }
    pub fn parent(self) -> Self {
        Self { id: self.id.and_then(|i| self.doc.parent(i)), ..self }
    }
    pub fn text(self) -> String {
        self.id.map(|i| self.doc.text(i)).unwrap_or_default()
    }
    pub fn attr(self, key: &str) -> Option<&'a str> {
        self.id.and_then(|i| self.doc.attr(i, None, key))
    }
    pub fn group(self, name: &str) -> Self {
        Self { id: self.id.and_then(|i| self.doc.child(i, CAC, name)), ..self }
    }
    pub fn field(self, name: &str) -> Self {
        Self { id: self.id.and_then(|i| self.doc.child(i, CBC, name)), ..self }
    }
    pub fn has(self, name: &str) -> bool {
        self.field(name).exists()
    }
    pub fn value(self, name: &str) -> String {
        self.field(name).text()
    }
    /// The element's own text as xs:decimal (castable after the white space facet).
    pub fn num_text(self) -> Option<Decimal> {
        Decimal::from_str_exact(self.text().trim_matches(WS)).ok()
    }
    pub fn num(self, name: &str) -> Option<Decimal> {
        Decimal::from_str_exact(self.value(name).trim_matches(WS)).ok()
    }
    pub fn groups(self, name: &'static str) -> impl Iterator<Item = Self> {
        self.id
            .into_iter()
            .flat_map(move |i| self.doc.children_named(i, CAC, name))
            .map(move |i| Self::new(self.doc, i))
    }
    pub fn fields(self, name: &'static str) -> impl Iterator<Item = Self> {
        self.id
            .into_iter()
            .flat_map(move |i| self.doc.children_named(i, CBC, name))
            .map(move |i| Self::new(self.doc, i))
    }
    pub fn path(self, group: &'static str, field: &'static str) -> impl Iterator<Item = Self> {
        self.groups(group).flat_map(move |g| g.fields(field))
    }
    pub fn empty(self) -> bool {
        self.id.is_some_and(|i| self.doc.children(i).next().is_none() && self.doc.text(i).trim_matches(WS).is_empty())
    }
    pub fn vat(self) -> bool {
        self.group("TaxScheme").value("ID").trim_matches(WS).eq_ignore_ascii_case("VAT")
    }
}

pub(super) struct Rules<'a> {
    pub root: Node<'a>,
    pub u: &'a Ubl,
    pub legacy: bool,
    pub flags: [bool; 8],
    pub scope: bool,
    pub invoice: bool,
    /// The type and currency codes as written: most rules compare them without normalize-space.
    pub type_code: String,
    pub currency: String,
    /// Each rule that failed, with the first element of the document in which it did.
    errors: BTreeMap<&'static str, NodeId>,
    /// The element that the rules look at.
    at: NodeId,
}

impl<'a> Rules<'a> {
    pub fn new(version: &str, u: &'a Ubl, doc: &'a Document) -> Self {
        let root = Node::new(doc, doc.root);
        let mut flags = [false; 8];
        let f = root.value("ProfileExecutionID");
        let binary = f.len() == 8 && f.bytes().all(|b| matches!(b, b'0' | b'1'));
        if binary {
            for (dst, b) in flags.iter_mut().zip(f.bytes()) {
                *dst = b == b'1';
            }
        }
        let invoice = u.kind == Kind::Invoice;
        let type_code = root.value(if invoice { "InvoiceTypeCode" } else { "CreditNoteTypeCode" });
        let mut rules = Self {
            root,
            u,
            legacy: version == "1.0.4",
            flags,
            scope: matches!(type_code.as_str(), "480" | "81"),
            invoice,
            type_code,
            currency: root.value("DocumentCurrencyCode"),
            errors: BTreeMap::new(),
            at: doc.root,
        };
        rules.require("ibr-154-ae", binary);
        rules
    }
    pub fn all(&self, name: &'static str) -> impl Iterator<Item = Node<'a>> + use<'a> {
        let doc = self.root.doc;
        (0..doc.nodes.len()).filter(move |&id| doc.is(id, CAC, name)).map(move |id| Node::new(doc, id))
    }
    /// The rules that follow look at `n`: a failure is in it, or where texts.txt leads from it.
    pub fn at(&mut self, n: Node<'_>) {
        self.at = n.id.unwrap_or(self.root.doc.root);
    }
    pub fn require(&mut self, rule: &'static str, valid: bool) {
        if !valid {
            // (The rules do not go through the document in its order; the numbers of its nodes are in it.)
            let first = self.errors.entry(rule).or_insert(self.at);
            *first = self.at.min(*first);
        }
    }
    /// At most one of `these` is there: the rule fails at a second one, not at another element of the same name.
    pub fn one<'n>(&mut self, rule: &'static str, mut these: impl Iterator<Item = Node<'n>>) {
        if let Some(second) = these.nth(1) {
            let at = self.at;
            self.at(second);
            self.require(rule, false);
            self.at = at;
        }
    }
    /// What failed, with the page of each rule: `pages` is where its release has them.
    pub fn finish(self, pages: &str) -> Vec<Violation> {
        let doc = self.root.doc;
        let profile = if self.u.self_billed { "pint-ae-sb" } else { "pint-ae" };
        let transaction = if self.invoice { "trn-invoice" } else { "trn-creditnote" };
        let found = self.errors.into_iter().map(|(rule, at)| {
            let row = TEXTS.lines().find_map(|l| l.strip_prefix(rule)?.strip_prefix(' ')?.split_once(' '));
            let (steps, text) = row.unwrap_or_default();
            let (from, steps) = steps.strip_prefix('/').map_or((at, steps), |steps| (doc.root, steps));
            let link = format!("{pages}/{profile}/{transaction}/rule/{rule}/");
            (Some(deepest(doc, from, steps)), Violation { link: Some(link.into()), ..fatal(rule, text) })
        });
        place(doc, found.collect())
    }
    pub fn header(&mut self) {
        let r = self.root;
        let u = self.u;
        let spec = &u.customization_id;
        self.require("ibr-001", !spec.is_empty());
        self.require("ibr-sr-63", !spec.contains('*'));
        let self_billing = spec.starts_with(crate::ubl::SELF_BILLING);
        self.require("aligned-ibrp-001-ae", spec.starts_with(crate::ubl::BILLING) || self_billing);
        let sb = u.profile_id.starts_with("urn:peppol:bis:selfbilling");
        self.require("ibr-076", r.has("ProfileID"));
        self.require("aligned-ibrp-002-ae", sb || u.profile_id.starts_with("urn:peppol:bis:billing"));
        self.require("ibr-002", !u.number.is_empty());
        self.require("ibr-193-ae", r.has("UUID"));
        self.require("ibr-004", !u.type_code.is_empty());
        if r.has("InvoiceTypeCode") || r.has("CreditNoteTypeCode") {
            let self_billed = self_billing || (!spec.starts_with(crate::ubl::BILLING) && sb);
            let normal = match (self.invoice, self_billed) {
                (true, true) => "389",
                (true, false) => "380",
                (false, true) => "261",
                (false, false) => "381",
            };
            self.require("ibr-cl-01", u.type_code == normal || u.type_code == if self.invoice { "480" } else { "81" });
        }
        self.require("ibr-005", !u.currency.is_empty());
        let credit = matches!(self.type_code.as_str(), "381" | "81");
        let codes: Vec<_> = r.path("DiscrepancyResponse", "ResponseCode").map(Node::text).collect();
        let reference = r.group("BillingReference").exists();
        self.require("ibr-055-ae", !credit || codes.iter().any(|c| (c != "VD") == reference));
        self.require("ibr-158-ae", self.type_code != "381" || !codes.is_empty());
        self.require("ibr-198-ae", self.legacy || codes.len() <= 1);
        // Credit note lines carry reason codes too.
        for code in self.all("DiscrepancyResponse").flat_map(|d| d.fields("ResponseCode")) {
            self.at(code);
            self.require(
                "ibr-001-ae",
                matches!(
                    code.text().trim_matches(WS),
                    "VD" | "DL8.61.1.A" | "DL8.61.1.B" | "DL8.61.1.C" | "DL8.61.1.D" | "DL8.61.1.E"
                ),
            );
        }
        self.require("ibr-124-ae", !credit || !r.has("TaxPointDate"));
        self.require("ibr-141-ae", !r.has("TaxPointDate") || r.value("TaxPointDate") < u.issue_date);
        let f = self.flags;
        self.require("ibr-157-ae", !self.scope || !(f[1] || f[2] || f[3]));
        self.require("ibr-138-ae", !f[3] || r.group("InvoicePeriod").exists());
        self.require(
            "ibr-007-ae",
            !f[0] || r.group("BuyerCustomerParty").group("Party").group("PartyIdentification").has("ID"),
        );
        let agents: Vec<_> = r.group("SellerSupplierParty").group("Party").path("PartyIdentification", "ID").collect();
        self.require("ibr-137-ae", !f[5] || !agents.is_empty());
        let supplier = r.group("AccountingSupplierParty").group("Party");
        // XPath != between two sequences: some pair differs, which is anything but one value on both sides (read
        // once each into sets: thousands of repeated ids compared pair by pair would take minutes).
        self.require(
            "ibr-176-ae",
            !f[5] || {
                let ids: HashSet<String> = supplier.path("PartyTaxScheme", "CompanyID").map(Node::text).collect();
                let agents: HashSet<String> = agents.iter().map(|a| a.text()).collect();
                !ids.is_empty() && !agents.is_empty() && (ids.len() > 1 || ids != agents)
            },
        );
        let exempt = credit || self.type_code == "261" || f[1];
        self.require("ibr-127-ae", exempt || u.payable.is_none_or(|x| x <= Decimal::ZERO) || r.has("DueDate"));
        self.require("ibr-191-ae", exempt || r.path("PaymentMeans", "PaymentMeansCode").next().is_some());
        self.require(
            "ibr-160-ae",
            r.has("Note") || !r.path("InvoicePeriod", "DescriptionCode").any(|n| n.text() == "OTH"),
        );
    }
}
