//! What a country means for the operator (`COUNTRY`): a preset for the other settings, each of which can still be set by
//! hand, and what the software cannot settle: what the operator has to obtain, and what this release does not do.
//!
//! docs/COUNTRIES.md is written from this table (`the_document_is_this_table`), `fiscenvo-asp country` prints it. Facts of
//! 2026-12-26 from the authorities' own documents; the sources are in docs/ROADMAP.md.

use std::fmt::Write;

/// One country an operator can choose.
pub struct Country {
    /// ISO 3166-1 alpha-2.
    pub code: &'static str,
    pub name: &'static str,
    /// The default of `PEPPOL_SPECIFICATIONS`.
    pub specifications: &'static [&'static str],
    /// The identifier schemes its companies register under, the usual one first.
    pub schemes: &'static [&'static str],
    /// Its Peppol authority admits no others.
    pub only: bool,
    /// Those of them whose participants the authority wants in the Peppol Directory.
    pub directory: &'static [&'static str],
    /// The default of `MLS_TYPE`.
    pub mls_type: &'static str,
    /// What only the operator can obtain or do.
    pub operator: &'static [&'static str],
    /// Duties and rules of the country that this release does not cover.
    pub missing: &'static [&'static str],
}

const ALWAYS: &str = "ALWAYS_SEND";
/// What every operator on the Peppol network needs, whatever the country.
const EVERYWHERE: &str = "OpenPeppol membership, a service provider agreement with the country's Peppol authority, the OpenPeppol testbed (docs/TESTBED.md), production certificates, ISO/IEC 27001 or a recognised equivalent (from 2027-01-01 before the first production certificate, for everyone by 2027-10-01), and a checked record of every company you serve, checked again every year (docs/OPERATIONS.md, \"Who your end users are\")";

/// A country whose operators exchange BIS Billing 3.0 and have no tax reporting to do.
const fn bis(code: &'static str, name: &'static str, schemes: &'static [&'static str]) -> Country {
    Country {
        code,
        name,
        specifications: &["bis-billing-3"],
        schemes,
        only: false,
        directory: &[],
        mls_type: ALWAYS,
        operator: &[],
        missing: &[],
    }
}

pub static COUNTRIES: [Country; 23] = [
    Country {
        code: "AE",
        name: "United Arab Emirates",
        specifications: &["pint-ae"],
        schemes: &["0235"],
        only: true,
        directory: &[],
        mls_type: ALWAYS,
        operator: &[
            "accreditation by the Ministry of Finance and the FTA (docs/ACCREDITATION.md)",
            "every client's explicit consent before it is registered, and a check of its TIN in EmaraTax",
        ],
        missing: &[
            "the EmaraTax end-user verification API of MD 168/2026 (it is not public yet): you check by hand who owns a TIN",
        ],
    },
    Country {
        // (The guidance note takes the Directory for mandatory, the PASR of 2025-03-20 does not, and neither does New
        // Zealand's: so the client has to say it.)
        operator: &[
            "the ATO's accreditation: due diligence, insurance, security questionnaire, yearly review",
            "an entry in the Peppol Directory for every client that agrees (A-NZ Guidance Note 09): \"directory\": true in its claim",
            "a documented process of identifying clients (A-NZ Guidance Note 10): the ABN active in the Australian Business Register, e-mail and phone, checked yearly",
        ],
        specifications: &["pint-aunz"],
        missing: &["the registration date on a business card, beside name and country (A-NZ Guidance Note 09)"],
        ..bis("AU", "Australia", &["0151"])
    },
    bis("AT", "Austria", &["9914", "9915"]),
    Country {
        // The B-PASR's second version (release candidate) lets a sender ask for errors only, and wants every end user in
        // the Directory, under this identifier.
        mls_type: "FAILURE_ONLY",
        directory: &["0208"],
        operator: &[
            "a service provider agreement with FPS Finance (Peppol authority from 2027-01-01)",
            "registration with the Centre for Cybersecurity Belgium (NIS2)",
        ],
        missing: &[
            "a company's other identifiers on its business card (PASR V2, a release candidate, wants one card for all of them)",
            "tax reporting from 2028: no specification is published yet",
        ],
        ..bis("BE", "Belgium", &["0208", "9925"])
    },
    Country {
        operator: &["the Danish register of access points where bookkeeping systems need Nemhandel"],
        missing: &["Nemhandel (OIOUBL 2.1 over its own eDelivery network)"],
        ..bis("DK", "Denmark", &["0184", "0198", "0096", "0088"])
    },
    bis("EE", "Estonia", &["0191", "9931"]),
    Country {
        only: true,
        operator: &[
            "public bodies: the Finnish ACL register",
            "a check of every business ID in the YTJ register, and of the signatory's right to represent the company by the trade register's extract or an equivalent document",
        ],
        ..bis("FI", "Finland", &["0216"])
    },
    Country {
        specifications: &["xrechnung", "bis-billing-3"],
        // Public bodies, whose identifier is the Leitweg-ID (PASR 1.1.1, a release candidate).
        directory: &["0204"],
        missing: &[
            "XRechnung in the CII syntax, the XRechnung Extension and ZUGFeRD",
            "the contact data that the authority recommends on a public body's business card, beside name and country",
        ],
        ..bis("DE", "Germany", &["9930", "0204", "0246"])
    },
    bis("IS", "Iceland", &["0196"]),
    Country {
        missing: &["reporting to Revenue from 2028-11-01: no specification is published yet"],
        ..bis("IE", "Ireland", &["9935"])
    },
    Country {
        specifications: &["pint-jp", "pint-jp-nontax"],
        operator: &["the Digital Agency's interview and agreement"],
        ..bis("JP", "Japan", &["0221", "0188"])
    },
    Country {
        missing: &[
            "filing invoice data with the tax service VID within 5 working days (its API description needs an account)",
        ],
        ..bis("LV", "Latvia", &["0218", "9939"])
    },
    bis("LT", "Lithuania", &["0200", "9937"]),
    bis("LU", "Luxembourg", &["0240", "9938", "9918"]),
    Country {
        specifications: &["pint-my"],
        operator: &[
            "MDEC's accreditation (a company of at least a year, paid-up capital, ISO/IEC 27001)",
            "an account at the Malaysian SMP: you register identifiers there, not at your own SMP; the service sees when one is published",
            "for MyInvois (MYINVOIS_CLIENT_ID): an ERP client id, every client's appointment of you as intermediary, a signing certificate of a licensed Malaysian CA",
        ],
        missing: &["registration at the Malaysian SMP from here (its interface is not public)"],
        ..bis("MY", "Malaysia", &["0230"])
    },
    Country {
        specifications: &["nlcius", "bis-billing-3"],
        operator: &["ISO/IEC 27001 or a registered IT auditor's memorandum, already required"],
        ..bis("NL", "Netherlands", &["0106", "0190", "9944"])
    },
    Country {
        specifications: &["pint-aunz"],
        operator: &[
            "MBIE's agreement and tests (shorter for a provider accredited in Australia)",
            "a documented process of identifying clients (A-NZ Guidance Note 10): the NZBN registered, e-mail and phone, checked yearly",
            "an entry in the Peppol Directory for every client that agrees (A-NZ Guidance Note 09): \"directory\": true in its claim",
        ],
        missing: &["the registration date on a business card, beside name and country (A-NZ Guidance Note 09)"],
        ..bis("NZ", "New Zealand", &["0088"])
    },
    Country {
        operator: &[
            "public bodies: the central SMP ELMA",
            "a check of every organisation number in the Brønnøysund register, again and again: who is deleted there has to be removed",
            "a power of attorney of whoever signs for a company",
        ],
        ..bis("NO", "Norway", &["0192"])
    },
    Country {
        specifications: &["pint-om"],
        only: true,
        operator: &[
            "the OTA's accreditation: an Omani commercial registration with an IT activity, two years of operation, paid-up capital of OMR 6,000, ISO/IEC 27001, the Omani test suite",
            "the participant identifier of the OTA's corner 5, for OM_C5_PARTICIPANT (reports are mandatory from 2027-04-01 for annual supplies above OMR 5 million, from 2027-10-01 for the others)",
            "every client connects its account to you in the Fawtara portal, which is its consent: only then can the service register it at the OTA's SMP",
        ],
        missing: &["the QR code and the seller's UUID of a consumer's receipt: your client's system makes them"],
        ..bis("OM", "Oman", &["0248"])
    },
    Country {
        specifications: &["pint-sg"],
        operator: &[
            "IMDA's accreditation, renewed yearly",
            "every client's explicit consent, and its Corppass check at the national SMP, before it is registered",
            "an account at the national SMP: you register identifiers there, not at your own SMP; the service sees when one is published",
            "for IRAS (IRAS_REPORTING): an API key of APEX, IRAS's admission to its API, and every client's activation of the submission at the national SMP",
        ],
        missing: &[
            "the data that IRAS wants beside the sales sent here over Peppol: purchases, sales to buyers outside Peppol, petty cash, and the correction of what IRAS refused",
            "registration at the national SMP from here (it has an API)",
            "SG Peppol BIS Billing 3.0, Invoice Response, Advanced Ordering and Order Balance, which IMDA tests",
        ],
        ..bis("SG", "Singapore", &["0195"])
    },
    Country {
        only: true,
        operator: &[
            "the Slovak accreditation as a digital postman: a company established in the EU, the Slovak testbed",
            "the participant identifier of the Financial Administration's corner 5, for SK_C5_PARTICIPANT (reports are mandatory from 2027-01-01)",
        ],
        missing: &[
            "registration at the national SMP from here (its interface and token are not public): you do it there, the service sees when an identifier is published",
        ],
        ..bis("SK", "Slovakia", &["0245"])
    },
    Country {
        missing: &["e-SLOG 2.0 and the duties of listed providers (from 2027-04-01)"],
        ..bis("SI", "Slovenia", &["9949"])
    },
    bis("SE", "Sweden", &["0007", "0088"]),
];

pub fn of(code: &str) -> Option<&'static Country> {
    COUNTRIES.iter().find(|c| c.code == code)
}

/// Whether the Peppol authority of a participant's country wants the participant in the Peppol Directory.
pub fn wants_card(country: &str, participant: &str) -> bool {
    let scheme = participant.split(':').next().unwrap_or_default();
    of(country).is_some_and(|c| c.directory.contains(&scheme))
}

impl Country {
    /// `fiscenvo-asp country XX`.
    pub fn describe(&self) -> String {
        let list = |schemes: &[&str]| schemes.iter().map(|s| format!("{s}:…")).collect::<Vec<_>>().join(", ");
        let mut out = format!(
            "{} ({})\n\nSet by COUNTRY={}:\n  PEPPOL_SPECIFICATIONS={}\n  MLS_TYPE={}\n  participants: {} {}\n",
            self.name,
            self.code,
            self.code,
            self.specifications.join(","),
            self.mls_type,
            if self.only { "only" } else { "usually" },
            list(self.schemes),
        );
        if !self.directory.is_empty() {
            let _ = writeln!(out, "  in the Peppol Directory: {}", list(self.directory));
        }
        let _ = write!(out, "\nYou have to obtain or do:\n  - {EVERYWHERE}\n");
        for item in self.operator {
            let _ = writeln!(out, "  - {item}");
        }
        if !self.missing.is_empty() {
            out.push_str("\nThis release does not do:\n");
            for item in self.missing {
                let _ = writeln!(out, "  - {item}");
            }
        }
        out
    }
}

/// `fiscenvo-asp country`: the countries to choose from.
pub fn list() -> String {
    COUNTRIES.iter().fold("COUNTRY is one of (fiscenvo-asp country <code> says more):\n".into(), |out, c| {
        format!("{out}  {}  {:<22} {}\n", c.code, c.name, c.specifications.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> String {
        let mut out = format!(
            "# Countries\n\nWhat `COUNTRY` presets, what the operator has to obtain, and what this release does not do. Written from\n`asp::country`; `fiscenvo-asp country <code>` prints the same. The plan for the rest is [ROADMAP.md](ROADMAP.md), the\nsettings are in [CONFIGURATION.md](CONFIGURATION.md#country), the way through the Testbed is [TESTBED.md](TESTBED.md).\n\nEverywhere: {EVERYWHERE}.\n\nDocuments come in as UBL; those of `pint-ae`, `bis-billing-3`, `xrechnung` and `nlcius` also as JSON\n([JSON-INVOICES.md](JSON-INVOICES.md)).\n"
        );
        for c in &COUNTRIES {
            let code = |l: &[&str]| l.iter().map(|x| format!("`{x}`")).collect::<Vec<_>>().join(", ");
            let _ = write!(
                out,
                "\n## {} (`{}`)\n\n* Specifications: {}. MLS: `{}`.\n* Participants: {}{}.{}\n",
                c.name,
                c.code,
                code(c.specifications),
                c.mls_type,
                code(c.schemes),
                if c.only { " only" } else { "" },
                match c.directory {
                    [] => String::new(),
                    listed => format!(" In the Peppol Directory: {}.", code(listed)),
                }
            );
            for (title, items) in [("The operator obtains or does", c.operator), ("Not in this release", c.missing)] {
                if !items.is_empty() {
                    let _ = writeln!(
                        out,
                        "* {title}:\n{}",
                        items.iter().map(|i| format!("  * {i}")).collect::<Vec<_>>().join("\n")
                    );
                }
            }
        }
        out
    }

    /// `UPDATE_DOCS=1 cargo test -p fiscenvo-asp the_document_is_this_table` writes it.
    #[test]
    fn the_document_is_this_table() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/COUNTRIES.md");
        if std::env::var_os("UPDATE_DOCS").is_some() {
            std::fs::write(path, document()).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), document(), "UPDATE_DOCS=1 writes docs/COUNTRIES.md");
    }

    #[test]
    fn every_country_names_things_that_exist() {
        for c in &COUNTRIES {
            assert!(crate::pint::codes::iso_country(c.code), "{}", c.code);
            let specs = crate::spec::parse_list(c.specifications.iter().copied()).unwrap();
            assert!(specs.iter().all(|s| s.is_uae() == (c.code == "AE")), "{}", c.code);
            assert!(!c.schemes.is_empty() && matches!(c.mls_type, "ALWAYS_SEND" | "FAILURE_ONLY"));
            for s in c.schemes {
                let known = *s == "0235" || crate::ubl::valid_foreign_participant(&format!("{s}:1"));
                assert!(known, "{}: {s} is not an active scheme", c.code);
            }
            for s in c.directory {
                assert!(c.schemes.contains(s) && !crate::national_smp::publishes(s), "{}: {s}", c.code);
            }
            assert_eq!(COUNTRIES.iter().filter(|x| x.code == c.code).count(), 1);
        }
        let dk = of("DK").unwrap().describe();
        assert!(dk.contains("COUNTRY=DK") && dk.contains("0184:…") && dk.contains("Nemhandel"), "{dk}");
        assert!(list().contains("NO  Norway") && of("XX").is_none());
        assert!(
            of("BE").unwrap().describe().contains("in the Peppol Directory: 0208:…\n") && !dk.contains("Directory")
        );
        let wanted = |country, participant| wants_card(country, participant);
        assert!(wanted("BE", "0208:0404616494") && wanted("DE", "0204:991-1234512345-06"));
        assert!(!wanted("BE", "9925:BE0404616494") && !wanted("DE", "9930:DE811152493") && !wanted("FR", "0208:1"));
    }
}
