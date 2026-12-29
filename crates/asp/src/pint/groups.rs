//! Optional groups, reference cardinalities and line item information.
use super::rules::{Node, Rules};
use crate::ubl::WS;

impl Rules<'_> {
    pub fn groups(&mut self) {
        let r = self.root;
        for (group, id) in [
            ("ProjectReference", "ibr-sr-39"),
            ("ReceiptDocumentReference", "ibr-095"),
            ("DespatchDocumentReference", "ibr-096"),
            ("ContractDocumentReference", "ibr-094"),
            ("OriginatorDocumentReference", "ibr-sr-52"),
        ] {
            self.require(id, r.path(group, "ID").count() <= 1);
        }
        self.require("ibr-sr-51", r.fields("Note").count() <= 1);
        self.require("ibr-097", r.groups("InvoicePeriod").count() <= 1);
        self.require("ibr-sr-49", r.path("InvoicePeriod", "DescriptionCode").count() <= 1);
        for b in self.all("BillingReference") {
            self.at(b);
            if self.legacy || !b.empty() {
                let id = b.group("InvoiceDocumentReference").has("ID");
                self.require("ibr-055", id);
                self.require("ibr-sr-07", id);
            }
        }
        let mut objects = 0;
        let mut projects = 0;
        // Wherever they are (also in a billing reference); the counts are the document's own.
        for a in self.all("AdditionalDocumentReference") {
            self.at(a);
            self.require("ibr-052", !a.value("ID").trim_matches(WS).is_empty());
            self.require("ibr-sr-33", a.fields("DocumentDescription").count() <= 1);
            let top = matches!(a.parent().name(), "Invoice" | "CreditNote");
            match a.value("DocumentTypeCode").as_str() {
                "130" => {
                    objects += usize::from(top);
                    self.require("ibr-078", objects <= 1);
                    self.require("ibr-071", !a.group("Attachment").exists());
                    self.require("ibr-072", !a.has("DocumentDescription"));
                }
                "50" => projects += usize::from(top),
                _ => {}
            }
        }
        self.require("ibr-090", projects <= 1 && r.groups("ProjectReference").count() <= 1);
        let mut cards = 0;
        let mut mandates = 0;
        for payment in self.all("PaymentMeans") {
            self.at(payment);
            if matches!(payment.parent().name(), "Invoice" | "CreditNote") {
                cards += payment.groups("CardAccount").count();
                mandates += payment.groups("PaymentMandate").count();
            }
            let account = payment.group("PayeeFinancialAccount");
            self.require("ibr-192-ae", payment.value("PaymentMeansCode") != "30" || account.has("ID"));
            self.require(
                "ibr-sr-59",
                account.group("FinancialInstitutionBranch").group("Address").path("AddressLine", "Line").count() <= 1,
            );
        }
        self.require("ibr-066", cards <= 1);
        self.require("ibr-067", mandates <= 1);
        for t in self.all("PaymentTerms") {
            self.at(t);
            self.require("ibr-sr-05", t.fields("Note").count() <= 1);
            self.require("ibr-sr-60", t.fields("PaymentMeansID").count() <= 1);
        }
        self.require("ibr-107", r.groups("Delivery").count() <= 1);
        let mut complete = false;
        let mut domestic = false;
        for d in self.all("Delivery") {
            self.at(d);
            self.require("ibr-108", d.group("DeliveryParty").path("PartyName", "Name").count() <= 1);
            let a = d.group("DeliveryLocation").group("Address");
            if a.exists() {
                self.require("ibr-057", a.group("Country").has("IdentificationCode"));
                self.require("ibr-sr-56", a.path("AddressLine", "Line").count() <= 1);
                if matches!(d.parent().name(), "Invoice" | "CreditNote") {
                    complete |= a.has("StreetName") && a.has("CityName") && a.has("CountrySubentity");
                    domestic |= a.group("Country").value("IdentificationCode") == "AE";
                }
            }
        }
        for t in self.all("DeliveryTerms") {
            self.at(t);
            self.require("ibr-196-ae", t.has("ID"));
        }
        self.require("ibr-142-ae", !self.flags[6] || complete);
        self.require("ibr-152-ae", !self.flags[7] || domestic || complete);
        let period = r.group("InvoicePeriod");
        let from = period.value("StartDate");
        let to = period.value("EndDate");
        for p in self.all("InvoicePeriod") {
            self.at(p);
            if !self.legacy && p.empty() {
                continue;
            }
            let start = p.value("StartDate");
            let end = p.value("EndDate");
            let ordered = start.is_empty() || end.is_empty() || start <= end;
            let dated = !start.is_empty() || !end.is_empty();
            if matches!(p.parent().name(), "InvoiceLine" | "CreditNoteLine") {
                self.require("ibr-030", ordered);
                self.require("ibr-co-20", dated);
                self.require("ibr-085", start.is_empty() || from.is_empty() || start >= from);
                self.require("ibr-086", end.is_empty() || to.is_empty() || end <= to);
            } else {
                self.require("ibr-029", ordered);
                self.require("ibr-co-19", dated || p.has("DescriptionCode"));
            }
        }
        let despatched = r.group("DespatchDocumentReference").exists();
        for l in r.groups(if self.invoice { "InvoiceLine" } else { "CreditNoteLine" }) {
            self.line_amounts(l);
            self.line(l, despatched);
        }
        // Every price, item and item property, sub-lines' too.
        for p in self.all("Price") {
            self.price(p);
        }
        for item in self.all("Item") {
            self.item(item);
        }
        for prop in self.all("AdditionalItemProperty") {
            self.at(prop);
            self.require("ibr-054", prop.has("Name") && prop.has("Value"));
        }
    }

    fn line(&mut self, l: Node<'_>, despatched: bool) {
        self.at(l);
        self.require("ibr-021", !l.value("ID").trim_matches(WS).is_empty());
        self.require("ibr-sr-34", l.fields("Note").count() <= 1);
        self.require("ibr-110", l.groups("InvoicePeriod").count() <= 1);
        self.require("ibr-109", l.path("OrderLineReference", "LineID").count() <= 1);
        self.require(
            "ibr-092",
            !despatched
                || !l.groups("DespatchLineReference").any(|d| {
                    let id = d.group("DocumentReference").field("ID");
                    id.exists() && !id.empty()
                }),
        );
        self.require("ibr-sr-67", self.legacy || l.groups("DespatchLineReference").count() <= 1);
        let mut objects = 0;
        let mut other = 0;
        for d in l.groups("DocumentReference") {
            let code = d.value("DocumentTypeCode");
            if self.legacy && d.has("DocumentTypeCode") {
                // 1.0.4 compares the code with the number 130: a code that is no number stops its validation.
                match code.trim_matches(WS).parse::<f64>() {
                    Ok(n) if code.bytes().all(|b| b.is_ascii_digit() || b" \t\r\n.+-eE".contains(&b)) => {
                        if n == 130.0 {
                            objects += 1
                        } else {
                            other += 1
                        }
                    }
                    _ => objects += 2,
                }
            } else if code.trim_matches(WS) == "130" {
                objects += 1
            } else {
                other += 1
            }
            self.at(d);
            self.require("ibr-089", objects <= 1);
            self.require("ibr-sr-68", self.legacy || other <= 1);
        }
        self.at(l);
        let item = l.group("Item");
        self.require("ibr-025", !item.value("Name").trim_matches(WS).is_empty());
        self.require("ibr-sr-50", item.fields("Description").count() <= 1);
        // 1.0.5 checks an empty element only for ibr-079.
        let legacy = self.legacy;
        let checked = |n: Node<'_>| n.exists() && (legacy || !n.empty());
        let standard = item.group("StandardItemIdentification").field("ID");
        self.require("ibr-064", !checked(standard) || standard.attr("schemeID").is_some());
        for code in item.path("CommodityClassification", "ItemClassificationCode") {
            self.at(code);
            self.require("ibr-065", !checked(code) || code.attr("listID").is_some());
        }
    }

    fn item(&mut self, item: Node<'_>) {
        self.at(item);
        self.require("ibr-125-ae", item.has("Description"));
        let nature = item.path("CommodityClassification", "NatureCode").next().is_some();
        self.require("ibr-166-ae", !item.path("ClassifiedTaxCategory", "ID").any(|id| id.text() == "AE") || nature);
        let service = item.path("AdditionalItemIdentification", "ID").next().is_some();
        let sac = item.path("AdditionalItemIdentification", "ID").any(|id| id.attr("schemeID") == Some("SAC"));
        self.require("ibr-189-ae", !service || sac);
        let mut classified = false;
        let mut hs = false;
        for code in item.path("CommodityClassification", "ItemClassificationCode") {
            classified = true;
            hs |= code.attr("listID") == Some("HS");
        }
        self.require("ibr-188-ae", !classified || hs);
        for kind in item.path("CommodityClassification", "CommodityCode") {
            match kind.text().as_str() {
                "S" if self.legacy => self.require("ibr-185-ae", service),
                "G" => self.require("ibr-184-ae", classified),
                "B" => self.require("ibr-186-ae", classified && (!self.legacy || service)),
                _ => {}
            }
        }
    }
}
