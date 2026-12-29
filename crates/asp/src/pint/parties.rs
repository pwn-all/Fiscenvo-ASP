use super::codes::country;
use super::rules::{Node, Rules};
use crate::ubl::WS;
use std::collections::HashSet;

fn tin(s: &str) -> bool {
    s.len() == 10 && s.starts_with('1') && s.bytes().all(|b| b.is_ascii_digit())
}
fn trn(s: &str) -> bool {
    s.len() == 15 && s.starts_with('1') && s.ends_with("03") && s.bytes().all(|b| b.is_ascii_digit())
}

fn name_key(s: String) -> String {
    s.split(WS).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ").to_uppercase()
}

fn identifiers(p: Node<'_>, legal: bool) -> HashSet<(String, String)> {
    let (parent, field) = if legal { ("PartyLegalEntity", "CompanyID") } else { ("PartyIdentification", "ID") };
    p.path(parent, field)
        .filter_map(|id| {
            let scheme = name_key(id.attr("schemeID").unwrap_or_default().into());
            (legal || scheme != "SEPA")
                .then(|| (scheme, id.text().split(WS).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

impl Rules<'_> {
    pub fn parties(&mut self) {
        let root = self.root;
        let seller = root.group("AccountingSupplierParty").group("Party");
        let buyer = root.group("AccountingCustomerParty").group("Party");
        self.require(
            "ibr-134-ae",
            self.scope
                || seller
                    .groups("PartyTaxScheme")
                    .any(|t| t.group("TaxScheme").value("ID") == "VAT" && t.has("CompanyID")),
        );
        self.one(
            "aligned-ibrp-sr-12",
            seller
                .groups("PartyTaxScheme")
                .filter(|t| t.group("TaxScheme").value("ID").eq_ignore_ascii_case("VAT") && t.has("CompanyID")),
        );
        self.require("ibr-136-ae", !self.scope || buyer.path("PartyLegalEntity", "CompanyID").next().is_some());
        self.party(seller, true);
        self.party(buyer, false);
        self.representative(root.group("TaxRepresentativeParty"));
        self.payee(root.group("PayeeParty"), seller);
        if !self.legacy {
            for id in root.group("SellerSupplierParty").group("Party").path("PartyIdentification", "ID") {
                self.at(id);
                self.require("ibr-132-ae", trn(&id.text()));
            }
        }
        // Every party in the UAE: the buyer and seller, and the beneficiary, the agent and any other cac:Party.
        for p in self.all("Party") {
            let ae = p.group("PostalAddress").group("Country").value("IdentificationCode") == "AE";
            for tax in p.groups("PartyTaxScheme").filter(|t| ae && t.vat()) {
                for id in tax.fields("CompanyID") {
                    self.at(id);
                    self.require("ibr-132-ae", trn(&id.text()));
                }
            }
        }
        // 1.0.5 leaves out the tax representative's.
        for tax in self.all("PartyTaxScheme") {
            self.at(tax);
            self.require("ibr-sr-57", tax.has("CompanyID") || !self.legacy && tax.within("TaxRepresentativeParty"));
        }
        let has_tin = seller.path("PartyTaxScheme", "CompanyID").any(|id| tin(id.text().trim_matches(WS)));
        if !has_tin {
            for id in self.all("TaxScheme") {
                self.at(id);
                self.require("ibr-133-ae", !id.has("ID") || id.value("ID") == "VAT");
            }
        }
    }

    fn party(&mut self, p: Node<'_>, seller: bool) {
        let rule = |s, b| if seller { s } else { b };
        let legal = p.groups("PartyLegalEntity");
        let registrations: Vec<_> = p.path("PartyLegalEntity", "RegistrationName").collect();
        self.require(rule("ibr-006", "ibr-007"), registrations.iter().any(|n| !n.text().trim_matches(WS).is_empty()));
        self.require(rule("ibr-098", "ibr-102"), registrations.len() <= 1);
        self.require(rule("ibr-099", "ibr-112"), p.path("PartyName", "Name").count() <= 1);
        let companies: Vec<_> = p.path("PartyLegalEntity", "CompanyID").collect();
        self.require(rule("ibr-100", "ibr-103"), companies.len() <= 1);
        let address = p.group("PostalAddress");
        self.require(rule("ibr-008", "ibr-010"), address.exists());
        let ae = address.group("Country").value("IdentificationCode") == "AE";
        if address.exists() {
            self.require(
                rule("ibr-009", "ibr-011"),
                !address.group("Country").value("IdentificationCode").trim_matches(WS).is_empty(),
            );
            self.require(
                rule("ibr-143-ae", "ibr-144-ae"),
                address.has("StreetName") && address.has("CityName") && address.has("CountrySubentity"),
            );
            self.require(rule("ibr-sr-53", "ibr-sr-54"), address.path("AddressLine", "Line").count() <= 1);
        }
        if !p.exists() {
            return;
        }
        let endpoint = p.field("EndpointID");
        let scheme = endpoint.attr("schemeID");
        let uae = scheme == Some("0235");
        let value = endpoint.text();
        let outside = !self.legacy && !seller && uae && matches!(value.trim_matches(WS), "9900000098" | "9900000099");
        self.require(rule("ibr-081", "ibr-080"), endpoint.exists());
        // 1.0.5 checks an empty element only for ibr-079.
        self.require(
            rule("ibr-062", "ibr-063"),
            !endpoint.exists() || scheme.is_some() || !self.legacy && endpoint.empty(),
        );
        let typed = companies.iter().any(|id| id.attr("schemeAgencyID").is_some());
        let authority = companies.iter().any(|id| id.attr("schemeAgencyName").is_some());
        let mut allowed = false;
        for id in &companies {
            self.at(*id);
            let agency = id.attr("schemeAgencyID");
            allowed |=
                matches!(agency, Some("TL" | "EID" | "PAS" | "CD")) || (!seller && self.legacy && agency == Some("CL"));
            if agency == Some("PAS") {
                let issuer = id.attr("schemeAgencyName").unwrap_or_default();
                self.require(rule("ibr-012-ae", "ibr-010-ae"), country(issuer) && !matches!(issuer, "XI" | "1A"));
            }
            self.require(rule("ibr-172-ae", "ibr-101-ae"), agency != Some("TL") || authority || outside);
        }
        let taxes = p.path("PartyTaxScheme", "CompanyID").count();
        if seller {
            for id in p.groups("PartyTaxScheme").filter(|t| !t.vat()).flat_map(|t| t.fields("CompanyID")) {
                self.at(id);
                self.require("ibr-148-ae", tin(&id.text()));
            }
        }
        // Of the registrations' types: the first is as wrong as the others.
        if let Some(id) = companies.first() {
            self.at(*id);
        }
        self.require(rule("ibr-181-ae", "ibr-180-ae"), !uae || companies.is_empty() || outside || typed);
        if seller {
            self.require("ibr-101", legal.filter(|l| l.has("CompanyLegalForm")).count() <= 1);
            self.require("ibr-150-ae", !uae || !companies.is_empty());
            self.require("ibr-173-ae", !uae || !ae || companies.is_empty() || allowed);
            self.require("ibr-co-26", taxes > 0 || p.group("PartyIdentification").has("ID") || !companies.is_empty());
            self.require("ibr-177-ae", self.legacy && !self.flags[5] || taxes > 0);
            // One VAT number and one other: the second of either kind is at fault, and three always have one.
            let three = p.groups("PartyTaxScheme").nth(2).is_some();
            for vat in [true, false] {
                let scheme = |t: &Node<'_>| t.group("TaxScheme").value("ID");
                let kind = || p.groups("PartyTaxScheme").filter(|t| (scheme(t) == "VAT") == vat);
                self.one("ibr-178-ae", kind());
                if three {
                    self.one("ibr-sr-42", kind());
                }
                if !self.legacy {
                    let trimmed = |t: &Node<'_>| (scheme(t).trim_matches(WS) == "VAT") == vat;
                    self.one("ibr-sr-70", p.groups("PartyTaxScheme").filter(trimmed));
                }
            }
            if !self.legacy {
                self.one(
                    "ibr-sr-69",
                    p.path("PartyIdentification", "ID").filter(|id| {
                        id.attr("schemeID").is_some_and(|s| s.trim_matches(WS).eq_ignore_ascii_case("SEPA"))
                    }),
                );
            }
        } else {
            let prefix = value.trim_matches(WS).starts_with(['1', '9']);
            let valid = prefix
                && value.trim_matches(WS).len() == 10
                && value.trim_matches(WS).bytes().all(|b| b.is_ascii_digit());
            self.require(
                "ibr-149-ae",
                scheme.is_some_and(|s| s != "0235")
                    || if self.legacy { prefix || taxes > 0 } else { valid || !companies.is_empty() },
            );
            self.require(
                "ibr-183-ae",
                !uae || companies.is_empty()
                    || allowed
                    || outside
                    || if self.legacy { prefix } else { tin(value.trim_matches(WS)) },
            );
            self.require(
                "ibr-135-ae",
                !uae || self.flags[7] || tin(&value) || taxes > 0 || p.group("PartyIdentification").has("ID"),
            );
            self.require("ibr-sr-16", p.path("PartyIdentification", "ID").count() <= 1);
            // The VAT number is the one to keep, wherever it stands.
            let numbers = |vat| p.groups("PartyTaxScheme").filter(move |t| t.has("CompanyID") && t.vat() == vat);
            for rule in ["ibr-104", "ibr-179-ae"] {
                self.one(rule, numbers(true).chain(numbers(false)));
            }
        }
    }

    fn representative(&mut self, p: Node<'_>) {
        if !p.exists() || (!self.legacy && p.empty()) {
            return;
        }
        self.require("ibr-018", p.path("PartyName", "Name").any(|n| !n.text().trim_matches(WS).is_empty()));
        self.require("ibr-sr-22", p.path("PartyName", "Name").count() <= 1);
        let count = p.path("PartyTaxScheme", "CompanyID").count();
        if self.legacy {
            self.require("ibr-056", count != 0);
        } else {
            self.require("ibr-sr-64", p.groups("PartyTaxScheme").count() <= 1);
            self.require("ibr-sr-23", count <= 1);
        }
        let a = p.group("PostalAddress");
        self.require("ibr-019", a.exists());
        if a.exists() {
            self.require("ibr-020", !a.group("Country").value("IdentificationCode").trim_matches(WS).is_empty());
            self.require("ibr-sr-55", a.path("AddressLine", "Line").count() <= 1);
        }
        if !self.legacy && a.group("Country").value("IdentificationCode") == "AE" {
            for id in p.groups("PartyTaxScheme").filter(|t| t.vat()).flat_map(|t| t.fields("CompanyID")) {
                self.at(id);
                self.require("ibr-132-ae", trn(&id.text()));
            }
        }
    }
    fn payee(&mut self, p: Node<'_>, seller: Node<'_>) {
        if !p.exists() || (!self.legacy && p.empty()) {
            return;
        }
        let names: Vec<_> = p.path("PartyName", "Name").map(Node::text).collect();
        let legal = seller.group("PartyLegalEntity").value("RegistrationName");
        let same_name = names.contains(&legal);
        let distinct = if self.legacy {
            let trading: HashSet<_> = seller.path("PartyName", "Name").map(Node::text).collect();
            !names.iter().any(|n| trading.contains(n)) && {
                let ids: HashSet<_> = seller.path("PartyIdentification", "ID").map(Node::text).collect();
                !p.path("PartyIdentification", "ID").any(|id| ids.contains(&id.text()))
            }
        } else {
            let mut different = None;
            for by_company in [true, false] {
                let a = identifiers(seller, by_company);
                let b = identifiers(p, by_company);
                if !a.is_empty() && !b.is_empty() {
                    different = Some(a.is_disjoint(&b));
                    break;
                }
            }
            let legal: HashSet<_> =
                seller.path("PartyLegalEntity", "RegistrationName").map(|n| name_key(n.text())).collect();
            different.unwrap_or_else(|| names.iter().all(|n| !legal.contains(&name_key(n.clone()))))
        };
        self.require("ibr-017", distinct && names.iter().any(|n| self.legacy || !n.trim_matches(WS).is_empty()));
        if !(self.legacy && same_name) {
            self.one(
                "ibr-105",
                p.path("PartyIdentification", "ID").filter(|id| {
                    !id.attr("schemeID").unwrap_or_default().trim_matches(WS).eq_ignore_ascii_case("SEPA")
                }),
            );
            self.require("ibr-106", p.path("PartyLegalEntity", "CompanyID").count() <= 1);
            self.require("ibr-sr-19", names.len() <= 1);
        }
    }
}
