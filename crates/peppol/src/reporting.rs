//! Peppol Reporting: the monthly Transaction Statistics Report (TSR 1.0) and End User Statistics Report
//! (EUSR 1.1) every service provider sends to OpenPeppol (`9925:be0848934496`) within 15 days of month end
//! (docs.peppol.eu/edelivery/specs/reporting/, Peppol Reporting SP Operational Guideline 1.0.2).

use std::collections::{BTreeMap, BTreeSet};

use crate::sbdh::Id;
use crate::xml::{esc, esc_attr};

pub const TSR_NS: &str = "urn:fdc:peppol:transaction-statistics-report:1.0";
pub const EUSR_NS: &str = "urn:fdc:peppol:end-user-statistics-report:1.1";
pub const PROFILE: &str = "urn:fdc:peppol.eu:edec:bis:reporting:1.0";

pub fn tsr_document_type() -> Id {
    Id::new(
        "busdox-docid-qns",
        "urn:fdc:peppol:transaction-statistics-report:1.0::TransactionStatisticsReport##urn:fdc:peppol.eu:edec:trns:transaction-statistics-reporting:1.0::1.0",
    )
}

pub fn eusr_document_type() -> Id {
    Id::new(
        "busdox-docid-qns",
        "urn:fdc:peppol:end-user-statistics-report:1.1::EndUserStatisticsReport##urn:fdc:peppol.eu:edec:trns:end-user-statistics-report:1.1::1.1",
    )
}

pub fn process() -> Id {
    Id::new("cenbii-procid-ubl", PROFILE)
}

/// One transmission as recorded by the access point.
#[derive(Debug, Clone)]
pub struct Transmission {
    pub incoming: bool,
    /// The other access point's seat id (certificate CN, `PXX000000`).
    pub other_ap: String,
    pub doctype: Id,
    pub process: Id,
    pub transport: String,
    /// Sender (C1) and receiver (C4) countries; for incoming documents both are known.
    pub c1_country: Option<String>,
    pub c4_country: Option<String>,
    /// Our end user in this transmission (the sender for outgoing, the receiver for incoming) and its
    /// country; None for messages that involve no end user (MLS, the reports themselves).
    pub end_user: Option<(String, String)>,
    /// How many transmissions this one stands for (a month's rows grouped by all the fields above).
    pub count: u64,
}

fn key(meta: &str, scheme: &str, v: &str) -> String {
    format!("<Key metaSchemeID=\"{meta}\" schemeID=\"{}\">{}</Key>", esc_attr(scheme), esc(v))
}

fn header(ns: &str, root: &str, customization: &str, reporter: &str, start: &str, end: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<{root} xmlns=\"{ns}\"><CustomizationID>{customization}</CustomizationID><ProfileID>{PROFILE}</ProfileID><Header><ReportPeriod><StartDate>{}</StartDate><EndDate>{}</EndDate></ReportPeriod><ReporterID schemeID=\"CertSubjectCN\">{}</ReporterID></Header>",
        esc(start),
        esc(end),
        esc(reporter)
    )
}

#[derive(Default)]
struct Counts {
    incoming: u64,
    outgoing: u64,
}

fn counts(x: &Counts) -> String {
    format!("<Incoming>{}</Incoming><Outgoing>{}</Outgoing>", x.incoming, x.outgoing)
}

/// TSR for `start..=end` (YYYY-MM-DD). A missing C1 country counts as `ZZ` (operational guideline).
pub fn tsr(reporter: &str, start: &str, end: &str, txs: &[Transmission]) -> String {
    let mut total = Counts::default();
    let mut per_tp: BTreeMap<&str, Counts> = BTreeMap::new();
    let mut per_sp: BTreeMap<(&str, &Id, &Id), Counts> = BTreeMap::new();
    let mut per_cc: BTreeMap<(&str, &Id, &Id, String, String), Counts> = BTreeMap::new();
    for t in txs {
        let bump = |c: &mut Counts| if t.incoming { c.incoming += t.count } else { c.outgoing += t.count };
        bump(&mut total);
        bump(per_tp.entry(&t.transport).or_default());
        bump(per_sp.entry((&t.other_ap, &t.doctype, &t.process)).or_default());
        if t.incoming {
            let c1 = t.c1_country.clone().unwrap_or_else(|| "ZZ".into());
            let c4 = t.c4_country.clone().unwrap_or_else(|| "ZZ".into());
            bump(per_cc.entry((&t.other_ap, &t.doctype, &t.process, c1, c4)).or_default());
        }
    }
    let mut x = header(
        TSR_NS,
        "TransactionStatisticsReport",
        "urn:fdc:peppol.eu:edec:trns:transaction-statistics-reporting:1.0",
        reporter,
        start,
        end,
    );
    x += &format!("<Total>{}</Total>", counts(&total));
    for (tp, c) in &per_tp {
        x += &format!("<Subtotal type=\"PerTP\">{}{}</Subtotal>", key("TP", "Peppol", tp), counts(c));
    }
    for ((sp, dt, pr), c) in &per_sp {
        x += &format!(
            "<Subtotal type=\"PerSP-DT-PR\">{}{}{}{}</Subtotal>",
            key("SP", "CertSubjectCN", sp),
            key("DT", &dt.scheme, &dt.value),
            key("PR", &pr.scheme, &pr.value),
            counts(c)
        );
    }
    for ((sp, dt, pr, c1, c4), c) in &per_cc {
        x += &format!(
            "<Subtotal type=\"PerSP-DT-PR-CC\">{}{}{}{}{}<Incoming>{}</Incoming><Outgoing>0</Outgoing></Subtotal>",
            key("SP", "CertSubjectCN", sp),
            key("DT", &dt.scheme, &dt.value),
            key("PR", &pr.scheme, &pr.value),
            key("CC", "SenderCountry", c1),
            key("CC", "ReceiverCountry", c4),
            c.incoming
        );
    }
    x + "</TransactionStatisticsReport>\n"
}

#[derive(Default)]
struct Users<'a> {
    sending: BTreeSet<&'a str>,
    receiving: BTreeSet<&'a str>,
}

impl Users<'_> {
    fn xml(&self) -> String {
        let either: BTreeSet<&&str> = self.sending.iter().chain(self.receiving.iter()).collect();
        format!(
            "<SendingEndUsers>{}</SendingEndUsers><ReceivingEndUsers>{}</ReceivingEndUsers><SendingOrReceivingEndUsers>{}</SendingOrReceivingEndUsers>",
            self.sending.len(),
            self.receiving.len(),
            either.len()
        )
    }
}

/// EUSR for `start..=end`: distinct end users that sent and received, overall and per document type,
/// process and end-user country.
pub fn eusr(reporter: &str, start: &str, end: &str, txs: &[Transmission]) -> String {
    let mut full = Users::default();
    let mut per_dt_pr: BTreeMap<(&Id, &Id), Users> = BTreeMap::new();
    let mut per_dt_pr_c: BTreeMap<(&Id, &Id, &str), Users> = BTreeMap::new();
    let mut per_dt_c: BTreeMap<(&Id, &str), Users> = BTreeMap::new();
    let mut per_c: BTreeMap<&str, Users> = BTreeMap::new();
    for t in txs {
        let Some((user, country)) = &t.end_user else { continue };
        for u in [
            &mut full,
            per_dt_pr.entry((&t.doctype, &t.process)).or_default(),
            per_dt_pr_c.entry((&t.doctype, &t.process, country)).or_default(),
            per_dt_c.entry((&t.doctype, country)).or_default(),
            per_c.entry(country).or_default(),
        ] {
            if t.incoming {
                u.receiving.insert(user);
            } else {
                u.sending.insert(user);
            }
        }
    }
    let mut x = header(
        EUSR_NS,
        "EndUserStatisticsReport",
        "urn:fdc:peppol.eu:edec:trns:end-user-statistics-report:1.1",
        reporter,
        start,
        end,
    );
    x += &format!("<FullSet>{}</FullSet>", full.xml());
    for ((dt, pr), u) in &per_dt_pr {
        x += &format!(
            "<Subset type=\"PerDT-PR\">{}{}{}</Subset>",
            key("DT", &dt.scheme, &dt.value),
            key("PR", &pr.scheme, &pr.value),
            u.xml()
        );
    }
    for ((dt, pr, c), u) in &per_dt_pr_c {
        x += &format!(
            "<Subset type=\"PerDT-PR-EUC\">{}{}{}{}</Subset>",
            key("DT", &dt.scheme, &dt.value),
            key("PR", &pr.scheme, &pr.value),
            key("CC", "EndUserCountry", c),
            u.xml()
        );
    }
    for ((dt, c), u) in &per_dt_c {
        x += &format!(
            "<Subset type=\"PerDT-EUC\">{}{}{}</Subset>",
            key("DT", &dt.scheme, &dt.value),
            key("CC", "EndUserCountry", c),
            u.xml()
        );
    }
    for (c, u) in &per_c {
        x += &format!("<Subset type=\"PerEUC\">{}{}</Subset>", key("CC", "EndUserCountry", c), u.xml());
    }
    x + "</EndUserStatisticsReport>\n"
}
