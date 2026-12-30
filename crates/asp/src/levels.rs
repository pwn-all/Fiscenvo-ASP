//! The service levels of a month (`fiscenvo-asp service-report <YYYY-MM>`): what Peppol and the authorities of the UAE, Oman
//! and Slovakia ask of an access point by the clock, how many messages that applied to, how many kept it, and which did not.
//!
//! The times are kept with the document and its reports as they happen (migrations 0049 and 0054), so one pass over the
//! month's documents answers.
//! The sources: Peppol Network Policy 1.0.0, 4.2 and 4.3, with the Service Provider Operational Guideline on MLS 1.0.0, 5.4 and
//! 7; Peppol Service Level Requirements 1.0.1, 6 and 7; the authority requirements of the UAE (2025.06.10, annexure) and of
//! Oman (annex A); the Slovak solution architecture 1.2.2, appendix C.

use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;
use sqlx::{ConnectOptions, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{AppState, rfc3339};

pub struct Level {
    pub name: &'static str,
    pub what: &'static str,
    pub source: &'static str,
    /// Seconds.
    pub within: u32,
    /// So many of a thousand messages have to keep it.
    pub target: i64,
    /// One authority's: of no interest where there is no such message.
    pub national: bool,
    legs: &'static [Leg],
}

/// Messages that a level applies to, and from when to when they are measured: SQL about a document (`d`), about each of
/// the rows that `each` makes of it, or about each report to a tax authority about it (`a`).
struct Leg {
    whose: &'static str,
    applies: &'static str,
    from: &'static str,
    /// The first attempt, where the end is a later one.
    tried: &'static str,
    /// NULL: not yet. That counts, as not kept, once the time is over.
    to: &'static str,
    access_point: &'static str,
    each: &'static str,
    of_report: bool,
}

const RECEIVED: &str = "d.direction = 'inbound'";
const SENT: &str = "d.direction = 'outbound'";
const NEVER: &str = "NULL::timestamptz";

/// What a release before 2.1 has stored lacks some of its times, whoever sends or reports it since.
const MEASURED: &str = "d.envelope_bytes IS NOT NULL";

/// Its receiver has answered, and nobody knows when: an access point of release 2.0.1 took that status message, while
/// the services were rolled or after a rollback. (What its client has given up for want of an answer looks like a
/// refused one, but for the audit log.)
macro_rules! answered_sometime {
    () => {
        "(d.mls_received_at IS NULL AND NOT d.report_only
          AND (d.state = 'delivered' OR (d.mls_rejected OR d.report_stands) AND NOT d.undelivered AND NOT EXISTS (
                 SELECT 1 FROM audit_log given_up
                  WHERE given_up.client_id = d.client_id AND given_up.action = 'document.cancel'
                    AND given_up.target = d.id::text)))"
    };
}
pub(crate) use answered_sometime;

/// Nobody knows when our status message went out for the first time: a worker of that release was the first to send it.
macro_rules! tried_sometime {
    () => {
        "(d.mls_tried_at IS NULL AND d.mls_instance_id IS NOT NULL)"
    };
}

/// M2 is the AS4 timestamp of our status message, of "the first sending attempt" (guideline, 7.2 and 5.4). None as long
/// as nothing has gone out, for want of an address perhaps.
const MLS_TRIED: &str = "d.mls_tried_at";

/// Also once the operator has ended it: it was due.
macro_rules! mls_was_required {
    () => {
        "(d.mls_required OR d.mls_ended_at IS NOT NULL)"
    };
}

/// Our status message about a received document.
const OUR_MLS: Leg = Leg {
    whose: RECEIVED,
    applies: mls_was_required!(),
    from: "d.as4_timestamp",
    tried: MLS_TRIED,
    to: "d.mls_sent_at",
    access_point: "d.peer_ap",
    each: "",
    of_report: false,
};
/// The receiver's about a document of ours.
const THEIR_MLS: Leg = Leg { whose: SENT, tried: NEVER, to: "d.mls_received_at", ..OUR_MLS };
/// Corner 5's about a report.
const C5_MLS: Leg = Leg {
    whose: "true",
    from: "a.as4_timestamp",
    tried: NEVER,
    to: "a.mls_at",
    access_point: "a.peer_ap",
    of_report: true,
    ..OUR_MLS
};
/// The first report about a document, from its validation (or arrival) to corner 5's receipt, or its answer where that came
/// before it: the receipt may have been lost, and only a repeat has brought one, or none. Also when its document has been
/// sent again and cancelled since.
const REPORT: Leg = Leg {
    applies:
        "(d.fta_state <> 'not_required' OR d.tdd_sent_at IS NOT NULL
               OR EXISTS (SELECT 1 FROM tdd_attempts r
                           WHERE r.document_id = d.id AND r.kind <> 'W' AND coalesce(r.sent_at, r.mls_at) IS NOT NULL))",
    from: "d.created_at",
    tried: "CASE WHEN d.tdd_attempt = 0 THEN d.tdd_dispatched_at END",
    to: "CASE WHEN d.tdd_attempt = 0 AND d.tdd_sent_at < d.created_at + interval '15 minutes' THEN d.tdd_sent_at
              ELSE least(CASE WHEN d.tdd_attempt = 0 THEN d.tdd_sent_at END,
                         (SELECT min(least(r.sent_at, r.mls_at)) FROM tdd_attempts r
                           WHERE r.document_id = d.id AND r.kind <> 'W')) END",
    access_point: "CASE WHEN d.tdd_attempt = 0 THEN d.tdd_peer_ap
                       ELSE (SELECT r.peer_ap FROM tdd_attempts r
                              WHERE r.document_id = d.id AND r.kind <> 'W' AND coalesce(r.sent_at, r.mls_at) IS NOT NULL
                              ORDER BY least(r.sent_at, r.mls_at) LIMIT 1) END",
    ..OUR_MLS
};

const TESTBED: &str = "Slovak solution architecture 1.2.2, appendix C (the testbed's times; the law names none)";

pub static LEVELS: [Level; 12] = [
    Level {
        name: "mls-sent",
        what: "Our status message first goes out within 20 minutes after the document's AS4 timestamp (below 10 MB)",
        source: "Peppol Network Policy 1.0.0, SLR MLS-1",
        within: 20 * 60,
        target: 995,
        national: false,
        legs: &[Leg {
            applies: concat!(mls_was_required!(), " AND d.envelope_bytes < 10000000 AND NOT ", tried_sometime!()),
            to: MLS_TRIED,
            ..OUR_MLS
        }],
    },
    Level {
        name: "mls-received",
        what: "A status message arrives here within 25 minutes after our AS4 timestamp (documents and reports below 10 MB)",
        source: "Peppol Network Policy 1.0.0, SLR MLS-2",
        within: 25 * 60,
        target: 995,
        national: false,
        legs: &[
            Leg { applies: "d.mls_received_at IS NOT NULL AND d.envelope_bytes < 10000000", ..THEIR_MLS },
            Leg { applies: "a.mls_at IS NOT NULL AND a.envelope_bytes < 10000000", ..C5_MLS },
        ],
    },
    Level {
        name: "receipt",
        what: "A document gets our receipt within 2 seconds after its last byte",
        source: "Peppol Service Level Requirements 1.0.1, 6",
        within: 2,
        target: 1000,
        national: false,
        legs: &[Leg {
            applies: "NOT starts_with(d.peer_ap, 'edelivery:')",
            // (It is stored at the end of whatever it waited for, but for the storing itself: `created_at` is when that began.)
            from: "d.created_at - make_interval(secs => coalesce(d.receipt_ms, 0) / 1000.0)",
            tried: NEVER,
            to: "d.created_at",
            ..OUR_MLS
        }],
    },
    Level {
        name: "client-told",
        what: "A client hears within 10 minutes after the first attempt that its document has no receipt",
        source: "Peppol Service Level Requirements 1.0.1, 7",
        within: 10 * 60,
        target: 1000,
        national: false,
        // One that has failed without a delay was refused at once, or given up by its client (`rejected`: a correction
        // has taken its place since).
        legs: &[
            Leg {
                applies: concat!(
                    "NOT d.report_only AND NOT starts_with(coalesce(d.peer_ap, ''), 'edelivery:')
                          AND (d.delayed_at IS NOT NULL OR d.state NOT IN ('failed', 'rejected') AND NOT ",
                    answered_sometime!(),
                    ") AND coalesce(least(d.sent_at, d.mls_received_at), 'infinity')
                              > d.send_tried_at + interval '10 minutes'"
                ),
                from: "d.send_tried_at",
                to: "d.delayed_at",
                ..THEIR_MLS
            },
            // The sendings before the operator had it sent again.
            Leg {
                each: "FROM generate_series(1, cardinality(d.sendings), 2) i",
                applies: "d.sendings IS NOT NULL AND NOT starts_with(coalesce(d.peer_ap, ''), 'edelivery:')",
                from: "d.sendings[i]",
                to: "d.sendings[i + 1]",
                ..THEIR_MLS
            },
        ],
    },
    Level {
        name: "ae-mls-sent",
        what: "UAE: our status message is with the sender's access point within 10 minutes after the document's AS4 timestamp",
        source: "UAE authority requirements 2025.06.10, annexure, 1",
        within: 10 * 60,
        target: 1000,
        national: true,
        legs: &[Leg { whose: "d.direction = 'inbound' AND starts_with(d.receiver, '0235:')", ..OUR_MLS }],
    },
    Level {
        name: "ae-mls-received",
        what: "UAE: the status message of the receiver's access point, or of corner 5, arrives here within 10 minutes",
        source: "UAE authority requirements 2025.06.10, annexure, 1",
        within: 10 * 60,
        target: 1000,
        national: true,
        legs: &[
            Leg {
                whose: "d.direction = 'outbound' AND starts_with(d.sender, '0235:')",
                applies: concat!(
                    "d.positive_mls_expected AND coalesce(d.sent_at, d.mls_received_at) IS NOT NULL AND NOT ",
                    answered_sometime!()
                ),
                ..THEIR_MLS
            },
            Leg {
                whose: "starts_with(CASE d.direction WHEN 'outbound' THEN d.sender ELSE d.receiver END, '0235:')",
                applies: "coalesce(a.sent_at, a.mls_at) IS NOT NULL",
                ..C5_MLS
            },
        ],
    },
    Level {
        name: "ae-report",
        what: "UAE: corner 5 has the report within 15 minutes after the validation of a document that we send",
        source: "UAE authority requirements 2025.06.10, annexure, 2 to 4",
        within: 15 * 60,
        target: 1000,
        national: true,
        legs: &[Leg { whose: "d.direction = 'outbound' AND starts_with(d.sender, '0235:')", ..REPORT }],
    },
    Level {
        name: "om-report",
        what: "Oman: corner 5 has the report within 15 minutes after the validation of a sale to a business or a public body",
        source: "Oman authority requirements, annex A, 1",
        within: 15 * 60,
        target: 1000,
        national: true,
        legs: &[Leg {
            whose: "d.direction = 'outbound' AND starts_with(d.sender, '0248:') AND d.receiver <> '0248:997770000099'",
            ..REPORT
        }],
    },
    Level {
        name: "om-report-consumer",
        what: "Oman: the same of a sale to a consumer (0248:997770000099), within 30 minutes",
        source: "Oman authority requirements, annex A, 2",
        within: 30 * 60,
        target: 1000,
        national: true,
        legs: &[Leg {
            whose: "d.direction = 'outbound' AND starts_with(d.sender, '0248:') AND d.receiver = '0248:997770000099'",
            ..REPORT
        }],
    },
    Level {
        name: "om-report-received",
        what: "Oman: corner 5 has the report about a received document within 15 minutes after its arrival",
        source: "Oman authority requirements, annex A, 3",
        within: 15 * 60,
        target: 1000,
        national: true,
        legs: &[Leg { whose: "d.direction = 'inbound' AND starts_with(d.receiver, '0248:')", ..REPORT }],
    },
    Level {
        name: "sk-mls-sent",
        what: "Slovakia: our status message goes out within 10 minutes after the arrival of the document",
        source: TESTBED,
        within: 10 * 60,
        target: 1000,
        national: true,
        legs: &[Leg {
            whose: "d.direction = 'inbound' AND starts_with(d.receiver, '0245:')",
            applies: concat!(mls_was_required!(), " AND NOT ", tried_sometime!()),
            from: "d.created_at",
            to: MLS_TRIED,
            ..OUR_MLS
        }],
    },
    Level {
        name: "sk-report",
        what: "Slovakia: corner 5 has the report within 15 minutes after the document was submitted",
        source: TESTBED,
        within: 15 * 60,
        target: 1000,
        national: true,
        legs: &[Leg { whose: "d.direction = 'outbound' AND starts_with(d.sender, '0245:')", ..REPORT }],
    },
];

/// What the report cannot know, and where it is found.
const NOT_MEASURED: [&str; 4] = [
    "Availability (99.5 % of the month; Service Level Requirements 1.0.1, 3 and 4): a service does not notice its own absence. Have the access point and the SMP asked from outside, every few seconds.",
    "Messages that got no receipt at all, as they were answered 503 or broken off: asp_requests_shed_total, asp_slow_clients_cut_total and the log.",
    "Patience of 120 seconds and documents of 100 MB (1 and 2): settings. The services name at their start what is below that.",
    "Backups every 24 hours, announcements and answers to incidents (11 to 14): your own records.",
];

/// The levels of the documents that the clients `$1` had from `$2` to `$3`: a row for the messages that kept a level, and one for
/// each that did not. A name that is no level counts documents.
pub fn statement() -> String {
    let legs = |of_report: bool| -> String {
        let legs = LEVELS.iter().flat_map(|l| l.legs.iter().map(move |leg| (l, leg)));
        legs.filter(|(_, leg)| leg.of_report == of_report)
            .map(|(level, l)| {
                format!(
                    "UNION ALL SELECT '{}', {}, {}, {}, {}, {} {} WHERE {MEASURED} AND {} AND {}\n",
                    level.name, l.from, l.tried, l.to, level.within, l.access_point, l.each, l.whose, l.applies
                )
            })
            .collect()
    };
    format!(
        "SELECT m.level, CASE WHEN NOT m.kept THEN d.id END AS document, count(*) AS messages, min(d.created_at) AS stored_at,
                min(m.start) AS start, min(m.tried) AS tried, min(m.done) AS done, min(m.access_point) AS access_point
           FROM documents d
          CROSS JOIN LATERAL (
                SELECT l.*, (l.done - l.start <= make_interval(secs => l.within)) IS TRUE AS kept
                  FROM (SELECT 'documents', d.created_at, {NEVER}, d.created_at, 0, d.peer_ap
                        UNION ALL SELECT 'unmeasured', d.created_at, {NEVER}, d.created_at, 0, d.peer_ap
                         WHERE NOT {MEASURED}
                            OR d.as4_timestamp IS NULL AND coalesce(d.sent_at, d.mls_sent_at) IS NOT NULL
                            OR (d.tdd_instance_id IS NOT NULL OR d.tdd_attempt > 0) AND EXISTS (
                                 SELECT 1 FROM tdd_attempts r WHERE r.document_id = d.id AND r.as4_timestamp IS NULL
                                                                AND coalesce(r.sent_at, r.mls_at) IS NOT NULL)
                            OR d.direction = 'inbound' AND d.as4_timestamp IS NULL AND {}
                            OR {} OR {}
                        {}
                        UNION ALL SELECT r.* FROM tdd_attempts a CROSS JOIN LATERAL (
                            SELECT '', {NEVER}, {NEVER}, {NEVER}, 0, '' WHERE false {}) r
                         WHERE a.document_id = d.id AND (d.tdd_instance_id IS NOT NULL OR d.tdd_attempt > 0)
                       ) l (level, start, tried, done, within, access_point)
                 WHERE l.start IS NOT NULL AND (l.done IS NOT NULL OR now() - l.start > make_interval(secs => l.within))
               ) m
          WHERE d.client_id = ANY($1) AND d.created_at >= $2 AND d.created_at < $3
          GROUP BY m.level, CASE WHEN NOT m.kept THEN d.id END, CASE WHEN NOT m.kept THEN m.start END",
        mls_was_required!(),
        answered_sometime!(),
        tried_sometime!(),
        legs(false),
        legs(true),
    )
}

#[derive(sqlx::FromRow)]
struct Row {
    level: String,
    document: Option<Uuid>,
    messages: i64,
    stored_at: OffsetDateTime,
    start: OffsetDateTime,
    tried: Option<OffsetDateTime>,
    done: Option<OffsetDateTime>,
    access_point: Option<String>,
}

pub struct Report {
    period: String,
    as_of: OffsetDateTime,
    documents: i64,
    /// Stored or exchanged by an older release, or with a timestamp that is none.
    unmeasured: i64,
    /// Each with the messages that kept it, and those that did not.
    levels: Vec<(&'static Level, i64, Vec<Row>)>,
}

/// The database would compile the statement first, which takes longer than its day does.
const NOT_COMPILED: &str = "BEGIN; SET LOCAL jit = off";

/// Measures the month `period` (YYYY-MM, UTC) in `db`, day by day: a statement that runs for long keeps the primary from
/// cleaning up behind its queue, and a replica cancels it.
pub async fn measure(db: &PgPool, period: &str) -> Result<Report, String> {
    let (mut day, last) = crate::peppol_reporting::month(period).ok_or("the month is YYYY-MM")?;
    let as_of = OffsetDateTime::now_utc();
    if day > as_of.date() {
        return Err(format!("{period} has not begun"));
    }
    let e = |e: sqlx::Error| e.to_string();
    // Sandbox accounts never have anything else.
    let clients: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM clients WHERE NOT sandbox").fetch_all(db).await.map_err(e)?;
    let statement = statement();
    let mut report = Report {
        period: period.into(),
        as_of,
        documents: 0,
        unmeasured: 0,
        levels: LEVELS.iter().map(|l| (l, 0, vec![])).collect(),
    };
    while day <= last.min(as_of.date()) {
        let next = day.next_day().ok_or("date overflow")?;
        let mut tx = db.begin_with(NOT_COMPILED).await.map_err(e)?;
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(statement.as_str()))
            .bind(&clients)
            .bind(day.midnight().assume_utc())
            .bind(next.midnight().assume_utc())
            .fetch_all(&mut *tx)
            .await
            .map_err(e)?;
        tx.commit().await.map_err(e)?;
        for row in rows {
            match report.levels.iter_mut().find(|(l, ..)| l.name == row.level) {
                Some((_, _, broken)) if row.document.is_some() => broken.push(row),
                Some((_, kept, _)) => *kept += row.messages,
                None if row.level == "documents" => report.documents += row.messages,
                None => report.unmeasured += row.messages,
            }
        }
        day = next;
    }
    for (_, _, broken) in &mut report.levels {
        broken.sort_by_key(|row| (row.start, row.document));
    }
    report.levels.retain(|(l, kept, broken)| !l.national || kept + broken.len() as i64 > 0);
    Ok(report)
}

/// In hundredths of a per cent, rounded down: 99.4999 is not 99.5.
fn share(kept: i64, all: i64) -> Option<f64> {
    (all > 0).then(|| (kept * 10_000 / all) as f64 / 100.0)
}

impl Report {
    pub fn json(&self) -> Value {
        let at = |t: Option<OffsetDateTime>| t.map(rfc3339);
        let levels = self.levels.iter().map(|(l, kept, broken)| {
            let all = kept + broken.len() as i64;
            let broken = broken.iter().map(|b| {
                json!({ "document_id": b.document, "access_point": b.access_point, "stored_at": rfc3339(b.stored_at),
                        "from": rfc3339(b.start), "first_attempt_at": at(b.tried), "to": at(b.done),
                        "seconds": b.done.map(|done| (done - b.start).as_seconds_f64()) })
            });
            json!({ "level": l.name, "what": l.what, "source": l.source, "within_seconds": l.within,
                    "target_percent": l.target as f64 / 10.0, "messages": all, "kept": kept, "share_percent": share(*kept, all),
                    "met": (all > 0).then_some(kept * 1000 >= l.target * all), "breaches": broken.collect::<Vec<_>>() })
        });
        json!({ "period": self.period, "as_of": rfc3339(self.as_of), "documents": self.documents,
                "documents_not_measured": self.unmeasured, "levels": levels.collect::<Vec<_>>(), "not_measured": NOT_MEASURED })
    }

    pub fn text(&self) -> String {
        let secs = |t: OffsetDateTime| rfc3339(t.replace_nanosecond(0).unwrap_or(t));
        let at = |t: Option<OffsetDateTime>| t.map_or("-".into(), secs);
        let mut out = format!(
            "Service levels of {} (UTC), as of {}: {} documents, {} of them not measured\n",
            self.period,
            secs(self.as_of),
            self.documents,
            self.unmeasured
        );
        for (l, kept, broken) in &self.levels {
            let all = kept + broken.len() as i64;
            let verdict = match share(*kept, all) {
                None => "no message".into(),
                Some(share) => format!(
                    "{}: {kept} of {all} ({share:.2} %, {} % asked for)",
                    if kept * 1000 >= l.target * all { "met" } else { "NOT MET" },
                    l.target as f64 / 10.0
                ),
            };
            out += &format!("\n{}  {verdict}\n  {} ({})\n", l.name, l.what, l.source);
            for b in broken {
                out += &format!(
                    "  {} {} stored {} from {} tried {} to {} {}\n",
                    b.document.unwrap_or_default(),
                    b.access_point.as_deref().unwrap_or("-"),
                    secs(b.stored_at),
                    secs(b.start),
                    at(b.tried),
                    at(b.done),
                    b.done.map_or("not yet".into(), |done| format!("{:.3} s", (done - b.start).as_seconds_f64())),
                );
            }
        }
        out + "\nNot measured here:\n* " + &NOT_MEASURED.join("\n* ")
    }
}

/// `service-report <YYYY-MM> [--json]`, from the read replica where there is one.
pub async fn cli(st: &AppState, args: &[String]) -> Result<String, String> {
    let (period, as_json) = match args {
        [period] => (period, false),
        [period, flag] | [flag, period] if flag == "--json" => (period, true),
        _ => return Err("usage: fiscenvo-asp service-report <YYYY-MM> [--json]".into()),
    };
    let url = st.cfg.cluster.database_read_url.as_ref().map_or(&st.cfg.database_url, |url| &url.0);
    // A day of many documents takes longer than the second after which sqlx writes the whole statement into the log.
    let quiet = url.parse::<PgConnectOptions>().map_err(|e| e.to_string())?.disable_statement_logging();
    let db = crate::options(&st.cfg.cluster, false).connect_with(quiet).await.map_err(|e| format!("database: {e}"))?;
    let report = measure(&db, period).await?;
    Ok(if as_json { format!("{:#}", report.json()) } else { report.text() })
}
