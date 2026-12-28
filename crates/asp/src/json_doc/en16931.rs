//! What sets the documents of EN 16931 (BIS Billing 3.0) apart from PINT AE ones: the fields that one of the two has and
//! the other has not, and the reasons why no VAT is charged.
use std::collections::HashMap;

use super::Problem;
use super::model::{Category, Document, Kind, Line, Text, Vat};

/// The VAT of every line and of every allowance and charge of the document, with the list it is in and its place there.
fn vats(doc: &Document) -> impl Iterator<Item = (&'static str, usize, &Vat)> {
    let lines = doc.lines.iter().enumerate().map(|(i, l)| ("lines", i, &l.vat));
    let allowances = doc.allowances.iter().enumerate().map(|(i, a)| ("allowances", i, &a.vat));
    let charges = doc.charges.iter().enumerate().map(|(i, c)| ("charges", i, &c.vat));
    lines.chain(allowances).chain(charges)
}

/// The fields given that the document's specification does not have, and what to use instead.
pub fn foreign(doc: &Document) -> Vec<Problem> {
    let (uae, name) = (doc.specification.is_uae(), doc.specification.name);
    let mut p = Vec::new();
    let mut refuse = |path: &str, given: bool, instead: &str| {
        if given {
            let instead = if instead.is_empty() { String::new() } else { format!(": use {instead}") };
            p.push(Problem::new(path, "json-schema", format!("is not a field of {name}{instead}")));
        }
    };
    let parties = [("seller", &doc.seller), ("buyer", &doc.buyer)];
    let representative = doc.tax_representative.as_ref();
    if uae {
        refuse("type_code", doc.type_code.is_some(), "kind, self_billing and out_of_scope");
        refuse("tax_point_date_code", doc.tax_point_date_code.is_some(), "");
        refuse("vat_accounting", doc.vat_accounting.is_some(), "exchange_rate");
        for (at, party) in parties {
            refuse(&format!("{at}.vat_id"), party.vat_id.is_some(), "trn");
            refuse(&format!("{at}.tax_registration_id"), party.tax_registration_id.is_some(), "tin");
            let scheme = party.legal_registration.as_ref().is_some_and(|r| r.scheme.is_some());
            refuse(&format!("{at}.legal_registration.scheme"), scheme, "type");
        }
        let scheme = doc.payee.as_ref().is_some_and(|p| p.legal_registration_scheme.is_some());
        refuse("payee.legal_registration_scheme", scheme, "");
        refuse("tax_representative.vat_id", representative.is_some_and(|r| r.vat_id.is_some()), "trn");
        let creditor =
            doc.payment_means.iter().position(|m| m.mandate.as_ref().is_some_and(|d| d.creditor_id.is_some()));
        if let Some(i) = creditor {
            refuse(&format!("payment_means[{i}].mandate.creditor_id"), true, "");
        }
    } else {
        refuse("out_of_scope", doc.out_of_scope, "VAT category O");
        refuse("uuid", doc.uuid.is_some(), "");
        refuse("issue_time", doc.issue_time.is_some(), "");
        refuse("exchange_rate", doc.exchange_rate.is_some(), "vat_accounting");
        refuse("transaction_type", !doc.transaction_type.is_empty(), "");
        refuse("contract_value", doc.contract_value.is_some(), "");
        refuse("customs_reference", doc.customs_reference.is_some(), "");
        refuse("credit_note_reasons", !doc.credit_note_reasons.is_empty(), "note");
        let frequency = doc.billing_period.as_ref().is_some_and(|b| b.frequency.is_some());
        refuse("billing_period.frequency", frequency, "");
        for (at, party) in parties {
            refuse(&format!("{at}.trn"), party.trn.is_some(), "vat_id");
            refuse(&format!("{at}.tin"), party.tin.is_some(), if at == "seller" { "tax_registration_id" } else { "" });
            let registration = party.legal_registration.as_ref();
            let kind = registration.is_some_and(|r| r.kind.is_some());
            refuse(&format!("{at}.legal_registration.type"), kind, "scheme");
            let authority = registration.is_some_and(|r| r.authority.is_some());
            refuse(&format!("{at}.legal_registration.authority"), authority, "");
        }
        // The seller's only (BT-32, BT-33).
        refuse("buyer.tax_registration_id", doc.buyer.tax_registration_id.is_some(), "");
        refuse("buyer.legal_form", doc.buyer.legal_form.is_some(), "");
        refuse("tax_representative.trn", representative.is_some_and(|r| r.trn.is_some()), "vat_id");
        refuse("beneficiary_id", doc.beneficiary_id.is_some(), "");
        refuse("principal_id", doc.principal_id.is_some(), "");
        let delivery = doc.delivery.as_ref();
        refuse("delivery.party_id", delivery.is_some_and(|d| d.party_id.is_some()), "");
        refuse("delivery.incoterms", delivery.is_some_and(|d| d.incoterms.is_some()), "");
        let of_items: [(&str, fn(&Line) -> bool); 4] = [
            ("type", |l| l.item.kind.is_some()),
            ("service_accounting_code", |l| l.item.service_accounting_code.is_some()),
            ("nature_code", |l| l.item.nature_code.is_some()),
            ("batch_number", |l| l.item.batch_number.is_some()),
        ];
        for (field, given) in of_items {
            if let Some(i) = doc.lines.iter().position(given) {
                refuse(&format!("lines[{i}].item.{field}"), true, "");
            }
        }
        let totals = doc.totals.as_ref();
        refuse("totals.vat_total_aed", totals.is_some_and(|t| t.vat_total_aed.is_some()), "");
        refuse("totals.total_with_vat_aed", totals.is_some_and(|t| t.total_with_vat_aed.is_some()), "");
    }
    if let Some((list, i, vat)) = vats(doc).find(|(.., v)| !v.category.is_of(uae)) {
        let message = format!("{} is not a category of {name}", vat.category.code());
        p.push(Problem::new(&format!("{list}[{i}].vat.category"), "json-schema", message));
    }
    p
}

/// VATEX code and words of a reason why no VAT is charged (BT-121, BT-120).
pub type Reason<'a> = (Option<&'a str>, Option<&'a str>);

/// The reasons that belong into the VAT breakdown, by category.
pub fn reasons(doc: &Document) -> HashMap<Category, Reason<'_>> {
    let mut found = HashMap::new();
    for (.., vat) in vats(doc) {
        if let Some(reason) = given(vat) {
            found.entry(vat.category).or_insert(reason);
        }
    }
    // What the category itself says (BR-AE-10, BR-IC-10, BR-G-10, BR-O-10), as a code, which every language reads.
    for (category, code) in [
        (Category::AE, "VATEX-EU-AE"),
        (Category::K, "VATEX-EU-IC"),
        (Category::G, "VATEX-EU-G"),
        (Category::O, "VATEX-EU-O"),
    ] {
        found.entry(category).or_insert((Some(code), None));
    }
    found
}

/// The reason that a line, an allowance or a charge gives.
pub fn given(vat: &Vat) -> Option<Reason<'_>> {
    let reason =
        (vat.exemption_reason_code.as_ref().map(Text::as_str), vat.exemption_reason.as_ref().map(Text::as_str));
    (reason != (None, None)).then_some(reason)
}

/// What the UBL of an EN 16931 document needs and neither the schema nor the official rules say at the field.
pub fn check(doc: &Document, p: &mut Vec<Problem>) {
    let name = doc.specification.name;
    if doc.self_billing && !doc.specification.has(true) {
        p.push(Problem::new("self_billing", "json-value", format!("{name} has no self-billing document")));
    }
    if doc.kind == Kind::CreditNote && doc.due_date.is_some() && doc.payment_means.is_empty() {
        let message = "needs payment_means (UBL carries the due date of a credit note there)";
        p.push(Problem::new("due_date", "json-schema", message));
    }
    // Written once, with whoever is paid (BT-90): another one would be lost.
    let mandates = doc.payment_means.iter().map(|m| m.mandate.as_ref());
    let mut creditors = mandates.enumerate().filter_map(|(i, m)| Some((i, m?.creditor_id.as_ref()?)));
    if let Some((_, first)) = creditors.next()
        && let Some((i, _)) = creditors.find(|(_, other)| *other != first)
    {
        let path = format!("payment_means[{i}].mandate.creditor_id");
        p.push(Problem::new(&path, "json-schema", "is another one than the first: a document has one"));
    }
    if doc.tax_representative.as_ref().is_some_and(|r| r.vat_id.is_none() && r.trn.is_none()) {
        p.push(Problem::new("tax_representative.vat_id", "json-schema", "is required"));
    }
    // One breakdown, and so one reason, for all of a category (BR-E-01, BR-AE-01, ...).
    let mut reasons: HashMap<Category, Reason<'_>> = HashMap::new();
    let mut exempt = None;
    for (list, i, vat) in vats(doc) {
        let category = vat.category;
        let mut say = |field: &str, message: String| {
            p.push(Problem::new(&format!("{list}[{i}].vat.{field}"), "json-schema", message));
        };
        if matches!(category, Category::S | Category::L | Category::M) && vat.rate.is_none() {
            say("rate", format!("is required for category {}", category.code()));
        }
        if category == Category::E {
            exempt.get_or_insert((list, i));
        }
        let Some(reason) = given(vat) else { continue };
        let field = if reason.0.is_some() { "exemption_reason_code" } else { "exemption_reason" };
        if matches!(category, Category::S | Category::Z | Category::L | Category::M) {
            say(field, format!("is not for category {} (only for E, AE, K, G and O)", category.code()));
        } else if *reasons.entry(category).or_insert(reason) != reason {
            let code = category.code();
            say(
                field,
                format!("is another reason than the first one of category {code}: {name} has one for all of it"),
            );
        }
    }
    if let Some((list, i)) = exempt.filter(|_| !reasons.contains_key(&Category::E)) {
        let path = format!("{list}[{i}].vat.exemption_reason_code");
        p.push(Problem::new(
            &path,
            "json-schema",
            "is required for category E (or exemption_reason: EN 16931 BR-E-10)",
        ));
    }
}
