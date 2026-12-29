//! What sets the documents of EN 16931 (BIS Billing 3.0, XRechnung, NLCIUS) apart from PINT AE ones: the fields that
//! one of the two has and the other has not, the reasons why no VAT is charged, and what XRechnung asks for beyond
//! them all, in our own words because its rules speak German.
use std::collections::{HashMap, HashSet};

use super::Problem;
use super::model::{Category, Document, Identifier, Kind, Line, Text, Vat};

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

/// What a category itself says of why there is no VAT (BR-AE-10, BR-IC-10, BR-G-10, BR-O-10): the code, which the VATEX
/// list has for this category only, and the words of those rules.
const OWN_REASONS: [(Category, &str, &str); 4] = [
    (Category::AE, "VATEX-EU-AE", "Reverse charge"),
    (Category::K, "VATEX-EU-IC", "Intra-community supply"),
    (Category::G, "VATEX-EU-G", "Export outside the EU"),
    (Category::O, "VATEX-EU-O", "Not subject to VAT"),
];

/// What the VATEX list of November 2026 has of a country's own for them, by its texts and the titles of the articles:
/// France's reverse charge, and of Spain a supply to another member state, exports with what its acts (VAT, IGIC, IPSI)
/// put on a level with them, and what is not subject to VAT.
const OWN_ABROAD: [(Category, &[&str]); 4] = [
    (Category::AE, &["VATEX-FR-AE"]),
    (Category::K, &["VATEX-ES-IVA25"]),
    (Category::G, &["VATEX-ES-IVA21", "VATEX-ES-IVA22", "VATEX-ES-IGIC11", "VATEX-ES-IGIC12", "VATEX-ES-IPSI8"]),
    (Category::O, &["VATEX-ES-N1", "VATEX-ES-N2"]),
];

/// The reasons that belong into the VAT breakdown, by category.
pub fn reasons(doc: &Document) -> HashMap<Category, Reason<'_>> {
    let mut found = HashMap::new();
    for (.., vat) in vats(doc) {
        if let Some(reason) = given(vat) {
            // (`check` has refused two different ones.)
            let one: &mut Reason<'_> = found.entry(vat.category).or_insert(reason);
            *one = (one.0.or(reason.0), one.1.or(reason.1));
        }
    }
    // As a code, which every language reads, or in words where the codes are not recommended (NLCIUS, BR-NL-35).
    for (category, code, words) in OWN_REASONS {
        let implied = if doc.specification.name == "nlcius" { (None, Some(words)) } else { (Some(code), None) };
        found.entry(category).or_insert(implied);
    }
    found
}

/// The reason that a line, an allowance or a charge gives.
pub fn given(vat: &Vat) -> Option<Reason<'_>> {
    let reason =
        (vat.exemption_reason_code.as_ref().map(Text::as_str), vat.exemption_reason.as_ref().map(Text::as_str));
    (reason != (None, None)).then_some(reason)
}

/// The creditor of a direct debit (BT-90) that the seller or the payee has as an identifier of its own (the scheme in
/// any case, as UBL-SR-29 counts them).
pub fn own_creditor(doc: &Document) -> Option<&Text> {
    let payee = doc.payee.as_ref().and_then(|p| p.identifier.as_ref());
    let sepa = |i: &&Identifier| i.scheme.as_ref().is_some_and(|s| s.as_str().eq_ignore_ascii_case("SEPA"));
    doc.seller.identifiers.iter().chain(payee).find(sepa).map(|i| &i.id)
}

/// The codes of UNCL 1001 for what the buyer issues instead of the seller (the EU's code lists for EN 16931, v18).
const SELF_BILLED: [&str; 8] = ["261", "389", "471", "473", "500", "501", "502", "527"];

/// What the UBL of an EN 16931 document needs and neither the schema nor the official rules say at the field.
pub fn check(doc: &Document, p: &mut Vec<Problem>) {
    let name = doc.specification.name;
    if doc.self_billing && !doc.specification.has(true) {
        p.push(Problem::new("self_billing", "json-value", format!("{name} has no self-billing document")));
    }
    // It would go out in the seller's name.
    let code = doc.type_code.as_ref().map(Text::as_str).filter(|c| SELF_BILLED.contains(c));
    if let Some(code) = code.filter(|_| !doc.self_billing) {
        let instead = if doc.specification.has(true) { "" } else { " in bis-billing-3, which has such documents" };
        let message = format!("{code} is of a document that the buyer issues: use self_billing{instead}");
        p.push(Problem::new("type_code", "json-value", message));
    }
    if doc.kind == Kind::CreditNote && doc.due_date.is_some() && doc.payment_means.is_empty() {
        let message = "needs payment_means (UBL carries the due date of a credit note there)";
        p.push(Problem::new("due_date", "json-schema", message));
    }
    // Written once, with whoever is paid (BT-90): another one would be lost.
    let mandates = doc.payment_means.iter().map(|m| m.mandate.as_ref());
    let mut creditors = mandates.enumerate().filter_map(|(i, m)| Some((i, m?.creditor_id.as_ref()?)));
    let (first, whose) = match own_creditor(doc) {
        Some(own) => (Some(own), "the seller or the payee has as identifier"),
        None => (creditors.next().map(|(_, id)| id), "the first"),
    };
    if let Some(first) = first
        && let Some((i, _)) = creditors.find(|(_, other)| *other != first)
    {
        let path = format!("payment_means[{i}].mandate.creditor_id");
        p.push(Problem::new(&path, "json-schema", format!("is another one than {whose}: a document has one")));
    }
    if doc.tax_representative.as_ref().is_some_and(|r| r.vat_id.is_none() && r.trn.is_none()) {
        p.push(Problem::new("tax_representative.vat_id", "json-schema", "is required"));
    }
    let payee = doc.payee.as_ref();
    if payee.is_some_and(|p| p.legal_registration_scheme.is_some() && p.legal_registration_id.is_none()) {
        p.push(Problem::new("payee.legal_registration_scheme", "json-schema", "needs legal_registration_id"));
    }
    // The published BR-IC-11 is content with the VAT point code (BT-8), which UBL has in the period.
    let dated = doc.delivery.as_ref().is_some_and(|d| d.date.is_some())
        || doc.billing_period.as_ref().is_some_and(|b| b.start_date.is_some() || b.end_date.is_some());
    if !dated && vats(doc).any(|(.., v)| v.category == Category::K) {
        let message = "is required for category K, or a billing_period (EN 16931 BR-IC-11)";
        p.push(Problem::new("delivery.date", "json-schema", message));
    }
    // BT-126 names one line. One without it goes out with the number of its place.
    let places = doc.lines.iter().enumerate().filter(|(_, l)| l.id.is_none()).map(|(i, _)| (i + 1).to_string());
    let mut ids: HashSet<String> = places.collect();
    for (i, id) in doc.lines.iter().enumerate().filter_map(|(i, l)| Some((i, l.id.as_ref()?))) {
        if !ids.insert(id.0.clone()) {
            let message = "is another line's too (a line without one has the number of its place)";
            p.push(Problem::new(&format!("lines[{i}].id"), "json-value", message));
        }
    }
    // One breakdown, and so one reason, for all of a category (BR-E-01, BR-AE-01, ...). A code here and words there are
    // one where a third place says both.
    let both = |v: &Vat| v.exemption_reason_code.is_some() && v.exemption_reason.is_some();
    let tied: HashSet<Category> = vats(doc).filter(|(.., v)| both(v)).map(|(.., v)| v.category).collect();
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
        let field = |code: bool| if code { "exemption_reason_code" } else { "exemption_reason" };
        if matches!(category, Category::S | Category::Z | Category::L | Category::M) {
            let message = format!("is not for category {} (only for E, AE, K, G and O)", category.code());
            say(field(reason.0.is_some()), message);
            continue;
        }
        // (BR-AE-10, BR-IC-10, BR-G-10 and BR-O-10 want one that says so; what is published of them looks for any.)
        let abroad = |code: &str| OWN_ABROAD.iter().any(|(of, codes)| *of == category && codes.contains(&code));
        let code = reason.0.map(str::to_ascii_uppercase).filter(|code| !abroad(code));
        let another = |code| OWN_REASONS.iter().find(|(of, own, _)| (*of == category) != (*own == code));
        if let Some((of, own, _)) = code.as_deref().and_then(another) {
            let (category, of) = (category.code(), of.code());
            say(field(true), format!("does not go with category {category}: {own} is the one of category {of}"));
        }
        let one = reasons.entry(category).or_insert(reason);
        // Whether it is the same (None: not both of them say it). The published rules read a code in any case.
        let code = one.0.zip(reason.0).map(|(a, b)| a.eq_ignore_ascii_case(b));
        let words = one.1.zip(reason.1).map(|(a, b)| a == b);
        let common = code.is_some() || words.is_some() || tied.contains(&category);
        if common && code != Some(false) && words != Some(false) {
            *one = (one.0.or(reason.0), one.1.or(reason.1));
        } else {
            let message = format!(
                "is another reason than the first one of category {}: {name} has one for all of it",
                category.code()
            );
            say(field(reason.0.is_some() && code != Some(true)), message);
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
    if name == "xrechnung" {
        xrechnung(doc, p);
    }
}

/// XRechnung 3.0.2, 12.6 "Ergänzende nationale Geschäftsregeln".
fn xrechnung(doc: &Document, p: &mut Vec<Problem>) {
    let mut say = |wrong: bool, path: &str, message: &str| {
        if wrong {
            p.push(Problem::new(path, "json-schema", message));
        }
    };
    let leitweg = "is required by xrechnung (BR-DE-15): the Leitweg-ID that a public buyer has given you, or the \
                   reference that another buyer asks for";
    say(doc.buyer_reference.is_none(), "buyer_reference", leitweg);
    let seller = &doc.seller;
    match &seller.contact {
        None => say(true, "seller.contact", "is required by xrechnung (BR-DE-2): name, telephone and email"),
        Some(c) => {
            say(c.name.is_none(), "seller.contact.name", "is required by xrechnung (BR-DE-5)");
            say(c.telephone.is_none(), "seller.contact.telephone", "is required by xrechnung (BR-DE-6)");
            say(c.email.is_none(), "seller.contact.email", "is required by xrechnung (BR-DE-7)");
        }
    }
    let untaxed = vats(doc).all(|(.., v)| v.category == Category::O);
    let known = seller.vat_id.is_some() || seller.tax_registration_id.is_some() || doc.tax_representative.is_some();
    let tax_id = "is required by xrechnung (BR-DE-16), or seller.tax_registration_id, or tax_representative";
    say(!untaxed && !known, "seller.vat_id", tax_id);
    let delivery = doc.delivery.as_ref().and_then(|d| d.address.as_ref());
    for (at, address, city, postal_code) in [
        ("seller.address", Some(&seller.address), 3, 4),
        ("buyer.address", Some(&doc.buyer.address), 8, 9),
        ("delivery.address", delivery, 10, 11),
    ] {
        let Some(a) = address else { continue };
        let required = |rule| format!("is required by xrechnung (BR-DE-{rule})");
        say(a.city.is_none(), &format!("{at}.city"), &required(city));
        say(a.postal_code.is_none(), &format!("{at}.postal_code"), &required(postal_code));
    }
    say(doc.payment_means.is_empty(), "payment_means", "is required by xrechnung (BR-DE-1)");
    let no_creditor = own_creditor(doc).is_none();
    for (i, m) in doc.payment_means.iter().enumerate() {
        let at = |field: &str| format!("payment_means[{i}].{field}");
        let code = m.code.as_str();
        // (What is paid how, the group that says where, and the rule.)
        let wanted = match code {
            "30" | "58" => Some(("account", 23)),
            "48" | "54" | "55" => Some(("card", 24)),
            "59" => Some(("mandate", 25)),
            _ => None,
        };
        let groups = [("account", m.account.is_some()), ("card", m.card.is_some()), ("mandate", m.mandate.is_some())];
        for (group, given) in groups {
            let Some((only, rule)) = wanted else { break };
            let what = if group == only { "is required" } else { "must be left out" };
            say((group == only) != given, &at(group), &format!("{what} with code {code} (xrechnung BR-DE-{rule})"));
        }
        if let Some(d) = &m.mandate {
            let creditor = "is required by xrechnung (BR-DE-30)";
            say(no_creditor && d.creditor_id.is_none(), &at("mandate.creditor_id"), creditor);
            say(d.payer_account.is_none(), &at("mandate.payer_account"), "is required by xrechnung (BR-DE-31)");
        }
    }
    let terms = doc.payment_terms.as_ref().map_or("", Text::as_str);
    let discounts = terms.lines().map(str::trim).filter(|l| l.starts_with('#'));
    let spelt = "has a line that begins with # and is no cash discount as xrechnung spells it (BR-DE-18): \
                 #SKONTO#TAGE=14#PROZENT=2.25#, with #BASISBETRAG=357.93# at its end for a part of the amount";
    say(!discounts.into_iter().all(is_discount), "payment_terms", spelt);
    let mut names = HashSet::new();
    for (i, a) in doc.attachments.iter().enumerate() {
        let repeated = a.filename.as_ref().is_some_and(|f| !names.insert(f.as_str()));
        let filename = "is the name of an attachment before it: xrechnung wants each once (BR-DE-22)";
        say(repeated, &format!("attachments[{i}].filename"), filename);
        let relative = a.uri.as_ref().is_some_and(|u| !is_absolute(u.as_str()));
        let uri = "must be an absolute URL, such as https://seller.example/timesheet.pdf (xrechnung BR-TMP-2)";
        say(relative, &format!("attachments[{i}].uri"), uri);
    }
}

/// `#SKONTO#TAGE=14#PROZENT=2.25#`, or with `BASISBETRAG=357.93#` after it.
fn is_discount(line: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let places = |s: &str| s.split_once('.').is_some_and(|(a, b)| digits(a) && digits(b) && b.len() == 2);
    let parts: Vec<&str> = line.split('#').collect();
    let (days, percent, base) = match parts[..] {
        ["", "SKONTO", days, percent, ""] => (days, percent, None),
        ["", "SKONTO", days, percent, base, ""] => (days, percent, Some(base)),
        _ => return false,
    };
    days.strip_prefix("TAGE=").is_some_and(digits)
        && percent.strip_prefix("PROZENT=").is_some_and(places)
        && base.is_none_or(|b| b.strip_prefix("BASISBETRAG=").is_some_and(|b| places(b.strip_prefix('-').unwrap_or(b))))
}

/// Whether it begins with a scheme.
fn is_absolute(uri: &str) -> bool {
    uri.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    })
}
