//! The Peppol billing specifications this service can exchange (`PEPPOL_SPECIFICATIONS`, by default those of
//! `COUNTRY`), with the identifiers of the OpenPeppol document type code list 9.8. PINT AE's rules are `pint`; every
//! other one is checked by its official rules (`rules`, or the service at `VALIDATOR_URL`), never less.
//!
//! What a UAE participant (scheme 0235) issues is PINT AE and nothing else, and an Omani one (0248) PINT OM ([`check`]), so
//! no other specification is a way around the report to the tax authority.

use peppol::sbdh::Id;
use peppol::smp::WILDCARD;

use crate::ubl::{self, Kind, Ubl, Violation};

/// One specification: billing and, where it exists, self-billing.
#[derive(Debug, PartialEq, Eq)]
pub struct Spec {
    /// Its name in `PEPPOL_SPECIFICATIONS`, the API and `participants.specifications`.
    pub name: &'static str,
    /// The scheme of its document type identifiers.
    pub scheme: &'static str,
    /// CustomizationID and ProfileID.
    billing: (&'static str, &'static str),
    self_billing: Option<(&'static str, &'static str)>,
    credit_notes: bool,
}

const BIS_PROCESS: &str = "urn:fdc:peppol.eu:2017:poacc:billing:01:1.0";
const PINT_BILLING: &str = "urn:peppol:bis:billing";
const PINT_SELF_BILLING: &str = "urn:peppol:bis:selfbilling";

pub static PINT_AE: Spec = Spec {
    name: "pint-ae",
    scheme: WILDCARD,
    billing: (ubl::BILLING, PINT_BILLING),
    self_billing: Some((ubl::SELF_BILLING, PINT_SELF_BILLING)),
    credit_notes: true,
};

static OTHERS: [Spec; 10] = [
    Spec {
        name: "bis-billing-3",
        scheme: "busdox-docid-qns",
        billing: ("urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:billing:3.0", BIS_PROCESS),
        self_billing: Some((
            "urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:selfbilling:3.0",
            "urn:fdc:peppol.eu:2017:poacc:selfbilling:01:1.0",
        )),
        credit_notes: true,
    },
    // Germany's and the Netherlands' usage specifications of EN 16931, in UBL.
    cius("xrechnung", "urn:cen.eu:en16931:2017#compliant#urn:xeinkauf.de:kosit:xrechnung_3.0"),
    cius("nlcius", "urn:cen.eu:en16931:2017#compliant#urn:fdc:nen.nl:nlcius:v1.0"),
    pint("pint-eu", "urn:peppol:pint:billing-1@eu-1", None, true),
    pint("pint-sg", "urn:peppol:pint:billing-1@sg-1", None, true),
    pint("pint-my", "urn:peppol:pint:billing-1@my-1", Some("urn:peppol:pint:selfbilling-1@my-1"), true),
    pint("pint-om", "urn:peppol:pint:billing-1@om-1", Some("urn:peppol:pint:selfbilling-1@om-1"), true),
    pint("pint-aunz", "urn:peppol:pint:billing-1@aunz-1", Some("urn:peppol:pint:selfbilling-1@aunz-1"), true),
    pint("pint-jp", "urn:peppol:pint:billing-1@jp-1", Some("urn:peppol:pint:selfbilling-1@jp-1"), false),
    // Businesses that are not registered for Japan's consumption tax.
    pint("pint-jp-nontax", "urn:peppol:pint:nontaxinvoice-1@jp-1", None, false),
];

const fn cius(name: &'static str, customization: &'static str) -> Spec {
    Spec {
        name,
        scheme: "busdox-docid-qns",
        billing: (customization, BIS_PROCESS),
        self_billing: None,
        credit_notes: true,
    }
}

const fn pint(
    name: &'static str,
    billing: &'static str,
    self_billing: Option<&'static str>,
    credit_notes: bool,
) -> Spec {
    let self_billing = match self_billing {
        Some(c) => Some((c, PINT_SELF_BILLING)),
        None => None,
    };
    Spec { name, scheme: WILDCARD, billing: (billing, PINT_BILLING), self_billing, credit_notes }
}

pub fn all() -> impl Iterator<Item = &'static Spec> {
    std::iter::once(&PINT_AE).chain(&OTHERS)
}

/// The names of all specifications.
pub fn names() -> impl Iterator<Item = &'static str> {
    all().map(|s| s.name)
}

fn fatal(rule: &str, message: String) -> Violation {
    Violation { rule: rule.into(), severity: "fatal", message }
}

/// Reads a list of names (`PEPPOL_SPECIFICATIONS`, a participant's `specifications`): known ones, each once, at
/// least one.
pub fn parse_list<'a>(names: impl Iterator<Item = &'a str>) -> Result<Vec<&'static Spec>, String> {
    let mut out: Vec<&'static Spec> = Vec::new();
    for name in names {
        let spec = all().find(|s| s.name == name).ok_or_else(|| {
            format!("{name:?} is not a specification ({})", self::names().collect::<Vec<_>>().join(", "))
        })?;
        if out.contains(&spec) {
            return Err(format!("{name} is listed twice"));
        }
        out.push(spec);
    }
    if out.is_empty() { Err("at least one specification is required".into()) } else { Ok(out) }
}

/// The specification of a CustomizationID, and whether it is its self-billing one.
pub fn of_customization(id: &str) -> Option<(&'static Spec, bool)> {
    // PINT AE by prefix, as its official rules compare it; the others exactly.
    if id.starts_with(ubl::SELF_BILLING) {
        return Some((&PINT_AE, true));
    }
    if id.starts_with(ubl::BILLING) {
        return Some((&PINT_AE, false));
    }
    OTHERS.iter().find_map(|s| {
        if s.billing.0 == id {
            Some((s, false))
        } else {
            s.self_billing.is_some_and(|(c, _)| c == id).then_some((s, true))
        }
    })
}

/// The specification of a transmission: PINT AE by the document type's value (some senders leave the scheme out;
/// the process is compared with the document), any other by document type and process as our SMP publishes them.
pub fn of_transmission(doctype: &Id, process: &Id) -> Option<&'static Spec> {
    if crate::pipeline::is_pint_ae(doctype) {
        return Some(&PINT_AE);
    }
    OTHERS.iter().find(|s| s.registrations().any(|(d, p)| d == *doctype && p == *process))
}

impl Spec {
    pub fn is_uae(&self) -> bool {
        self == &PINT_AE
    }

    /// Whether it has a billing (`false`) or a self-billing (`true`) document.
    pub fn has(&self, self_billed: bool) -> bool {
        !self_billed || self.self_billing.is_some()
    }

    pub fn self_bills_with(&self, process: &Id) -> bool {
        self.self_billing.is_some_and(|(_, p)| p == process.value)
    }

    /// The CustomizationID and ProfileID of its billing or self-billing document, where it has one.
    pub fn identifiers(&self, self_billed: bool) -> Option<(&'static str, &'static str)> {
        if self_billed { self.self_billing } else { Some(self.billing) }
    }

    /// Document type and process of an invoice or credit note, self-billed or not; None when the specification has
    /// no such document.
    pub fn document_type(&self, kind: Kind, self_billed: bool) -> Option<(Id, Id)> {
        let (customization, process) = self.identifiers(self_billed)?;
        let (ns, root) = match kind {
            Kind::Invoice => (ubl::INVOICE_NS, "Invoice"),
            Kind::CreditNote if self.credit_notes => (ubl::CREDIT_NOTE_NS, "CreditNote"),
            Kind::CreditNote => return None,
        };
        let value = format!("{ns}::{root}##{customization}::2.1");
        Some((Id::new(self.scheme, &value), Id::new("cenbii-procid-ubl", process)))
    }

    /// The document types and processes our SMP publishes for a participant of this specification: with the
    /// wildcard for PINT AE (any `@` part after it is received too), exactly for the others.
    pub fn registrations(&self) -> impl Iterator<Item = (Id, Id)> {
        [(Kind::Invoice, false), (Kind::CreditNote, false), (Kind::Invoice, true), (Kind::CreditNote, true)]
            .into_iter()
            .filter_map(|(kind, self_billed)| self.document_type(kind, self_billed))
            .map(|(mut d, p)| {
                if self.is_uae() {
                    d.value = d.value.replace("::2.1", "*::2.1");
                }
                (d, p)
            })
    }
}

/// The refusal of a document of a specification this service does not exchange (PINT AE's own rules say it, when
/// PINT AE is enabled).
pub fn not_enabled(u: &Ubl, enabled: &[&'static Spec]) -> Violation {
    let names = enabled.iter().map(|s| s.name).collect::<Vec<_>>().join(", ");
    fatal("asp-specification", format!("CustomizationID {:?} is not of {names}", u.customization_id))
}

/// What this service checks itself in a document of another specification than PINT AE, before the official
/// artefacts: the document type exists, the process is its own, the issue date is of the common era (the XSD knows
/// earlier ones), and nobody sells or issues with it whose country has its own.
pub fn check(spec: &Spec, u: &Ubl) -> Vec<Violation> {
    let mut v = Vec::new();
    match spec.document_type(u.kind, u.self_billed) {
        None => v.push(fatal("asp-specification", format!("{} has no {}", spec.name, u.root_name()))),
        Some((_, process)) if process.value != u.profile_id => {
            v.push(fatal("asp-process", format!("The ProfileID of {} is {}", spec.name, process.value)))
        }
        Some(_) => {}
    }
    if u.issue_date.starts_with('-') {
        v.push(fatal("asp-issue-date", format!("The issue date {} is before the common era", u.issue_date)));
    }
    let own = |p: &ubl::Party| {
        p.endpoint.as_deref().and_then(crate::corner5::of).filter(|a| a.specification.is_some_and(|s| s != spec.name))
    };
    match own(&u.seller).or_else(|| own(u.sender_receiver().0)) {
        Some(a) if a.country == "AE" => v.push(fatal(
            "asp-uae-issuer",
            format!("A UAE participant sells and issues with PINT AE only, not with {}", spec.name),
        )),
        Some(a) => v.push(fatal(
            "asp-issuer",
            format!(
                "A participant of scheme {} sells and issues with {} only, not with {}",
                a.scheme,
                a.specification.unwrap_or_default(),
                spec.name
            ),
        )),
        None => {}
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_those_of_the_code_list() {
        let ids = |name: &str| -> Vec<String> {
            let spec = parse_list([name].into_iter()).unwrap()[0];
            let named = |(d, p): (Id, Id)| {
                assert_eq!(p.scheme, "cenbii-procid-ubl");
                format!("{} {}", d.uri(), p.value)
            };
            spec.registrations().map(named).collect()
        };
        const NS: &str = "urn:oasis:names:specification:ubl:schema:xsd:";
        assert_eq!(
            ids("bis-billing-3"),
            [
                format!(
                    "busdox-docid-qns::{NS}Invoice-2::Invoice##urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:billing:3.0::2.1 urn:fdc:peppol.eu:2017:poacc:billing:01:1.0"
                ),
                format!(
                    "busdox-docid-qns::{NS}CreditNote-2::CreditNote##urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:billing:3.0::2.1 urn:fdc:peppol.eu:2017:poacc:billing:01:1.0"
                ),
                format!(
                    "busdox-docid-qns::{NS}Invoice-2::Invoice##urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:selfbilling:3.0::2.1 urn:fdc:peppol.eu:2017:poacc:selfbilling:01:1.0"
                ),
                format!(
                    "busdox-docid-qns::{NS}CreditNote-2::CreditNote##urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:selfbilling:3.0::2.1 urn:fdc:peppol.eu:2017:poacc:selfbilling:01:1.0"
                ),
            ]
        );
        assert_eq!(
            ids("pint-jp"),
            [
                format!(
                    "peppol-doctype-wildcard::{NS}Invoice-2::Invoice##urn:peppol:pint:billing-1@jp-1::2.1 urn:peppol:bis:billing"
                ),
                format!(
                    "peppol-doctype-wildcard::{NS}Invoice-2::Invoice##urn:peppol:pint:selfbilling-1@jp-1::2.1 urn:peppol:bis:selfbilling"
                ),
            ]
        );
        for (name, region, self_billed) in [
            ("pint-eu", "eu-1", false),
            ("pint-sg", "sg-1", false),
            ("pint-my", "my-1", true),
            ("pint-om", "om-1", true),
            ("pint-aunz", "aunz-1", true),
        ] {
            let mut expected = vec![];
            for billing in if self_billed { &["billing", "selfbilling"][..] } else { &["billing"] } {
                for root in ["Invoice", "CreditNote"] {
                    expected.push(format!(
                        "peppol-doctype-wildcard::{NS}{root}-2::{root}##urn:peppol:pint:{billing}-1@{region}::2.1 urn:peppol:bis:{billing}"
                    ));
                }
            }
            assert_eq!(ids(name), expected);
        }
        assert_eq!(ids("pint-ae").len(), 4);
        assert!(ids("pint-ae").iter().all(|i| i.contains("@ae-1*::2.1 ")), "UAE participants as before");
    }

    #[test]
    fn every_document_type_is_read_back_as_its_specification() {
        for spec in all() {
            for (kind, sb) in
                [(Kind::Invoice, false), (Kind::CreditNote, false), (Kind::Invoice, true), (Kind::CreditNote, true)]
            {
                let Some((d, p)) = spec.document_type(kind, sb) else { continue };
                assert_eq!(of_transmission(&d, &p), Some(spec), "{}", d.uri());
                let customization = if sb { spec.self_billing.unwrap().0 } else { spec.billing.0 };
                assert_eq!(of_customization(customization), Some((spec, sb)), "{} {sb}", spec.name);
            }
        }
        assert_eq!(of_customization("urn:peppol:pint:billing-1@sa-1"), None);
        let (bis, p) = OTHERS[0].document_type(Kind::Invoice, false).unwrap();
        assert_eq!(of_transmission(&Id::new(WILDCARD, "x"), &p), None);
        assert_eq!(of_transmission(&Id::new(WILDCARD, &bis.value), &p), None, "BIS has no wildcard scheme");
        assert_eq!(of_transmission(&bis, &Id::new("x", &p.value)), None, "another process scheme");
        assert_eq!(of_transmission(&bis, &Id::new(&p.scheme, PINT_BILLING)), None, "another process");
        let (jp, p) = parse_list(["pint-jp"].into_iter()).unwrap()[0].document_type(Kind::Invoice, false).unwrap();
        assert!(of_transmission(&jp, &p).is_some());
        let credit_note = jp.value.replace("Invoice-2::Invoice", "CreditNote-2::CreditNote");
        assert_eq!(of_transmission(&Id::new(WILDCARD, &credit_note), &p), None, "Japan has no credit note");
    }

    #[test]
    fn a_document_its_specification_does_not_have_is_refused() {
        let jp = parse_list(["pint-jp"].into_iter()).unwrap()[0];
        let x = include_str!("../tests/fixtures/credit-note.xml");
        let (mut u, _) = ubl::read(x).unwrap();
        u.customization_id = jp.billing.0.into();
        u.seller.endpoint = Some("0188:1234567890123".into());
        assert_eq!(check(jp, &u)[0].message, "pint-jp has no CreditNote");
        let refused = not_enabled(&u, &[&PINT_AE, &OTHERS[0]]);
        assert!(refused.message.ends_with("is not of pint-ae, bis-billing-3"));
        u.kind = Kind::Invoice;
        u.profile_id = PINT_BILLING.into();
        assert!(check(jp, &u).is_empty());
        u.seller.endpoint = Some("0235:1001234567".into());
        assert_eq!(check(jp, &u)[0].rule, "asp-uae-issuer");
        u.seller.endpoint = Some("0248:OM1100003554".into());
        assert_eq!(check(jp, &u)[0].rule, "asp-issuer");
        u.seller.endpoint = Some("0245:2020317068".into());
        assert!(check(jp, &u).is_empty(), "Slovakia has no specification of its own");
    }

    #[test]
    fn lists() {
        let names = |l: &str| parse_list(l.split(',')).map(|v| v.iter().map(|s| s.name).collect::<Vec<_>>());
        assert_eq!(names("pint-ae,bis-billing-3").unwrap(), ["pint-ae", "bis-billing-3"]);
        assert!(names("pint-ae,pint-ae").unwrap_err().contains("twice"));
        assert!(names("pint-sa").unwrap_err().contains("bis-billing-3"));
        assert!(names("").is_err() && parse_list([].into_iter()).is_err());
    }
}
