//! What the person on call asks and does, without SQL (docs/OPERATIONS.md, "Operator commands" and "Incidents"): what needs
//! somebody now, where a document is, documents and status messages sent again or given up, clients, participants and their
//! removal, the monthly Peppol reports.
//!
//! PostgreSQL makes a JSON object of each row: a program gets them with `--json`, people get the same names and values as a
//! table. Nothing of what a document says is in either.

use std::collections::BTreeMap;

use futures_util::TryStreamExt;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::directory::{self, untold};
use crate::jobs::{open_job, present_transmission};
use crate::partner::audit;
use crate::pipeline::{self, JOB_MLS, Only};
use crate::{AppState, deadlines, end_user, metrics, national_smp, peppol_reporting, transport};

pub const CLI_USAGE: &str = "
  (what the person on call needs; each prints text for people, and JSON with --json)
  fiscenvo-asp status            (what needs somebody now, on one screen; exit code 1 when anything does)
  fiscenvo-asp document-find <number | UUID | SBDH instance id | AS4 message id | participant>
  fiscenvo-asp document-show <document-id>   (its way in time order, its messages with their ids, its jobs with the last error and the next attempt)
  fiscenvo-asp document-retry --failed-since <YYYY-MM-DD | RFC 3339 time> [--receiver <participant | access point>] [--yes]   (counts what was given up; with --yes sends it again)
  fiscenvo-asp document-retry --reports-unanswered [--until <time> --confirm-c5-missing --yes]   (counts the reports that corner 5 has not answered, and prints the command that sends them again, once it says that it does not have them)
  fiscenvo-asp mls-list [access point]   (our status messages that their access point does not take)
  fiscenvo-asp mls-send <document-id | access point>  |  mls-end <document-id | access point> <reason>   (now, or never; the client can read the reason)
  fiscenvo-asp client-list  |  client-show <client-id>
  fiscenvo-asp participant-list [--client <client-id>] [--status <status>] [--unpublished]
  fiscenvo-asp participant-remove <participant-id> <reason>   (deregisters it, whatever its client's keys may do; the client can read the reason)
  fiscenvo-asp directory-retry [--all]   (tells the Peppol Directory what it has not heard yet, however long ago that was; --all: also of every participant that it has)
  fiscenvo-asp peppol-reports [--resend <YYYY-MM>]";

pub const CLI_COMMANDS: [&str; 12] = [
    "status",
    "document-find",
    "document-show",
    "mls-list",
    "mls-send",
    "mls-end",
    "client-list",
    "client-show",
    "participant-list",
    "participant-remove",
    "directory-retry",
    "peppol-reports",
];

/// `document-retry` for many documents, or for a program; for the one document of a person it is in `cli`.
pub fn retries(cmd: &str, args: &[String]) -> bool {
    cmd == "document-retry"
        && args.iter().any(|a| matches!(a.as_str(), "--failed-since" | "--reports-unanswered" | "--json"))
}

/// Runs one of [`CLI_COMMANDS`], or [`retries`], for `actor` ([`crate::cli::actor`]); Ok is what to print.
pub async fn cli(st: &AppState, cmd: &str, args: &[String], actor: &str) -> Result<String, String> {
    let mut args = args.to_vec();
    let json = flag(&mut args, "--json");
    let usage = || format!("usage:{CLI_USAGE}");
    let id = |s: &str, what: &str| Uuid::parse_str(s).map_err(|_| format!("{what} id is a UUID"));
    match (cmd, &args[..]) {
        ("status", []) => {
            let (mut text, needs) = status(st, json).await?;
            if needs > 0 && !json {
                text += &format!("\n{needs} of these need somebody: docs/OPERATIONS.md, \"Incidents\"");
            }
            // (All of it on one stream: on Kubernetes the log has both, in no order.)
            crate::cli::print(&text)?;
            if needs == 0 { Ok(String::new()) } else { Err(String::new()) }
        }
        ("document-find", [what]) => {
            let columns = "document direction state fta_state kind number sender receiver created client";
            let found = find(st, what.trim()).await?;
            if found.is_empty() && !json {
                return Ok("no document has this number or id, nor a participant with documents (one that was refused when it was submitted has its own id only)".into());
            }
            let more =
                if found.len() as i64 == LISTED && !json { "\nThere may be more: these are the newest" } else { "" };
            Ok(listing(json, found, columns) + more)
        }
        ("document-show", [document]) => {
            let shown = show(st, id(document, "document")?).await?;
            Ok(if json { pretty(&shown) } else { document_text(&shown) })
        }
        ("document-retry", _) => retry(st, args, json, actor).await?.ok_or_else(usage),
        ("mls-list", of @ ([] | [_])) => {
            let columns = "document access_point sbdh_id mls_id attempts first_attempt next_attempt given_up reason";
            Ok(listing(json, unsent_mls(st, of.first().map(String::as_str)).await?, columns))
        }
        ("mls-send", [of]) => {
            let queued = mls_send(st, of, actor).await?;
            let text =
                format!("Status messages that go out now: {} (mls-list shows what becomes of them)", queued.len());
            Ok(if json { pretty(&json!({ "queued": queued })) } else { text })
        }
        ("mls-end", [of, reason @ ..]) if !reason.is_empty() => {
            let (ended, being_sent) = mls_end(st, of, &reason.join(" "), actor).await?;
            let mut text = format!("Status messages ended: {}", ended.len());
            if !being_sent.is_empty() {
                text += &format!("; left: {}, which a worker is sending at this moment: ", being_sent.len());
                text += "run the command again in a minute";
            }
            match json {
                _ if ended.is_empty() && !being_sent.is_empty() => Err(text),
                true => Ok(pretty(&json!({ "ended": ended, "being_sent": being_sent }))),
                false => Ok(text),
            }
        }
        ("client-list", []) => {
            Ok(listing(json, clients(st, None).await?, "client name account status partner registered created"))
        }
        ("client-show", [client]) => {
            let shown = client_with_all(st, id(client, "client")?).await?;
            Ok(if json { pretty(&shown) } else { client_text(&shown) })
        }
        ("participant-list", _) => {
            let client = option(&mut args, "--client")?.map(|c| id(&c, "client")).transpose()?;
            let (status, unpublished) = (option(&mut args, "--status")?, flag(&mut args, "--unpublished"));
            if !args.is_empty() {
                return Err(usage());
            }
            let columns = "participant identifier name client country specifications directory untold status detail";
            Ok(listing(json, participants(st, client, status.as_deref(), unpublished).await?, columns))
        }
        ("participant-remove", [participant, reason @ ..]) if !reason.is_empty() => {
            let removed = participant_remove(st, id(participant, "participant")?, &reason.join(" "), actor).await?;
            let (identifier, last_day) = (cell(&removed["identifier"]), cell(&removed["last_day"]));
            let text = match removed["status"] == "deleted" {
                true => format!("{identifier} is removed: it was never published"),
                false => format!(
                    "{identifier}: its removal is queued, its last day is {last_day}: participant-list --status deleting shows what it waits for"
                ),
            };
            Ok(if json { pretty(&removed) } else { text })
        }
        ("directory-retry", all @ ([] | [_])) if all.iter().all(|a| a == "--all") => {
            let told = directory_retry(st, !all.is_empty(), actor).await?;
            let text = format!("Participants that the Peppol Directory hears of now: {}", told.len());
            Ok(if json { pretty(&json!({ "queued": told })) } else { text })
        }
        ("peppol-reports", []) => {
            let columns = "period receiver tsr_sent eusr_sent attempts next_attempt reason";
            Ok(listing(json, peppol_reports(st).await?, columns))
        }
        ("peppol-reports", [option, period]) if option == "--resend" => {
            resend_report(st, period, actor).await?;
            let text = format!("the reports for {period} go out now: peppol-reports shows what becomes of them");
            Ok(if json { pretty(&json!({ "queued": period })) } else { text })
        }
        _ => Err(usage()),
    }
}

/// Takes `name` out of `args`.
fn flag(args: &mut Vec<String>, name: &str) -> bool {
    let before = args.len();
    args.retain(|a| a != name);
    args.len() < before
}

/// Takes `name` and its value out of `args`.
fn option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let Some(at) = args.iter().position(|a| a == name) else { return Ok(None) };
    let value = args.drain(at..args.len().min(at + 2)).nth(1);
    value.map(Some).ok_or_else(|| format!("{name} needs a value"))
}

// ---- answers --------------------------------------------------------------------------------------------------------

/// A time in UTC, to the second.
macro_rules! utc {
    ($time:literal) => {
        concat!("to_char(", $time, " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')")
    };
}

/// The queue with its history, where the finished jobs of more than a week ago are.
macro_rules! all_jobs {
    () => {
        "(SELECT id, kind, ref_id, created_at, attempts + woken AS attempts, first_attempt_at, run_at, done_at, waits_for, last_error FROM jobs
          UNION ALL
          SELECT id, kind, ref_id, created_at, attempts, NULL, run_at, done_at, NULL, last_error FROM job_history)"
    };
}

fn text(e: sqlx::Error) -> String {
    e.to_string()
}

/// Commits what the operator has changed, with its entry in the audit log.
async fn commit(
    st: &AppState,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    actor: &str,
    client: Option<Uuid>,
    action: &str,
    target: &str,
    detail: Value,
) -> Result<(), String> {
    audit(&mut tx, actor, None, client, action, target, detail).await.map_err(text)?;
    crate::audit::commit(tx, st).await.map_err(text)
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

/// Rows for a program, or a table of these fields for people.
fn listing(json: bool, rows: Vec<Value>, columns: &str) -> String {
    match (json, rows.is_empty()) {
        (true, _) => pretty(&Value::Array(rows)),
        (false, true) => "none".into(),
        (false, false) => table(&rows, columns),
    }
}

fn cell(v: &Value) -> String {
    let text = match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(cell).collect::<Vec<_>>().join(","),
        v => v.to_string(),
    };
    // An error may quote what somebody else's server said: nothing of that is for the terminal to act on.
    text.replace(char::is_control, " ")
}

/// These fields of `rows`, each under its name.
fn table(rows: &[Value], columns: &str) -> String {
    let columns: Vec<&str> = columns.split(' ').collect();
    let mut lines: Vec<Vec<String>> = vec![columns.iter().map(|c| c.replace('_', " ")).collect()];
    lines.extend(rows.iter().map(|r| columns.iter().map(|c| cell(&r[*c])).collect()));
    let widths: Vec<usize> =
        (0..columns.len()).map(|i| lines.iter().map(|l| l[i].chars().count()).max().unwrap_or(0)).collect();
    let line = |l: &Vec<String>| {
        let cells: Vec<String> = l.iter().zip(&widths).map(|(c, w)| format!("{c:<w$}")).collect();
        cells.join("  ").trim_end().to_string()
    };
    lines.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// One of `v`'s fields a line, without those that are not there.
fn fields(v: &Value, names: &str) -> String {
    let there = names.split(' ').filter(|n| !v[*n].is_null());
    there.map(|n| format!("{:<16}{}", n.replace('_', " "), cell(&v[n]))).collect::<Vec<_>>().join("\n")
}

fn count(rows: &[Value], of: &str) -> i64 {
    rows.iter().filter_map(|r| r[of].as_i64()).sum()
}

// ---- status ---------------------------------------------------------------------------------------------------------

/// One thing that `status` looks at. Rows that count documents have the `ids` of a hundred of them, and one as an example.
struct Part {
    name: &'static str,
    /// As an alert of deploy/prometheus/alerts.yml would say too.
    needs_somebody: bool,
    says: String,
    rows: Vec<Value>,
    columns: &'static str,
}

/// Rows of a part that fit on the one screen.
const SHOWN: usize = 8;

/// What needs somebody now, as text or JSON, and in how many of its parts.
pub async fn status(st: &AppState, json: bool) -> Result<(String, usize), String> {
    let parts = [
        queue(st).await?,
        waiting(st).await?,
        given_up(st).await?,
        overdue(st).await?,
        refused(st).await?,
        on_the_move(st).await?,
        unsent_reports(st).await?,
        certificates(st),
        end_users(st).await?,
    ];
    let needs = parts.iter().filter(|p| p.needs_somebody).count();
    let at = second(OffsetDateTime::now_utc());
    let stage = format!("{:?}", st.cfg.stage).to_lowercase();
    if json {
        let mut all = json!({ "at": at, "stage": stage, "spid": st.spid, "needs_somebody": needs > 0 });
        for p in parts {
            all[p.name] = json!({ "needs_somebody": p.needs_somebody, "says": p.says, "rows": p.rows });
        }
        return Ok((pretty(&all), needs));
    }
    let mut lines = vec![format!("{at}  {stage}  SPID {}", st.spid)];
    for p in &parts {
        lines.push(format!("{}  {}", if p.needs_somebody { "!!" } else { "ok" }, p.says));
        if !p.columns.is_empty() && !p.rows.is_empty() {
            let shown = &p.rows[..p.rows.len().min(SHOWN)];
            lines.extend(table(shown, p.columns).lines().map(|l| format!("      {l}")));
            if p.rows.len() > SHOWN {
                lines.push(format!("      … and {} more (--json)", p.rows.len() - SHOWN));
            }
        }
    }
    Ok((lines.join("\n"), needs))
}

/// As `utc!`.
pub(crate) fn second(at: OffsetDateTime) -> String {
    crate::rfc3339(at.replace_nanosecond(0).unwrap_or(at))
}

async fn queue(st: &AppState) -> Result<Part, String> {
    let c = &st.cfg.cluster;
    // (One moment for all figures, or they would not agree.)
    let mut tx = st.db.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY").await.map_err(text)?;
    let q = metrics::queue(&mut *tx, c.fta_reporting_deadline, c.mls_deadline).await;
    let q = q.ok_or("the queue cannot be read")?;
    let (leader, kinds): (Option<String>, Value) = sqlx::query_as(
        "SELECT (SELECT holder FROM leader_leases WHERE name = $1 AND expires_at > now()),
                (SELECT coalesce(jsonb_object_agg(kind, n), '{}')
                   FROM (SELECT kind, count(*) AS n FROM jobs WHERE done_at IS NULL GROUP BY kind) open)",
    )
    .bind(crate::periodic::LEASE)
    .fetch_one(&mut *tx)
    .await
    .map_err(text)?;
    tx.rollback().await.map_err(text)?;
    let by_kind = kinds.as_object().into_iter().flatten().map(|(kind, n)| format!("{kind} {n}"));
    let mut says = format!(
        "Queue: {} jobs open ({}), {} could run now, {} running",
        q.open,
        by_kind.collect::<Vec<_>>().join(", "),
        q.ready,
        q.running
    )
    .replace(" ()", "");
    let mut wrong = vec![];
    if leader.is_none() {
        wrong.push("no worker is running, or none reaches the database: nobody has the leader's lease".to_string());
    }
    if q.oldest_ready_secs > 300.0 {
        wrong.push(format!("work waits for {:.0} minutes: too few workers, or stuck ones", q.oldest_ready_secs / 60.0));
    }
    if q.partitions_ahead_days < 31.0 {
        let days = q.partitions_ahead_days;
        wrong.push(format!("in {days:.0} days there is no table for new events: run `fiscenvo-asp migrate`"));
    }
    for w in &wrong {
        says += &format!("; {w}");
    }
    let figures = json!({ "open": q.open, "ready": q.ready, "running": q.running, "open_by_kind": kinds, "leader": leader,
                          "oldest_ready_seconds": q.oldest_ready_secs.round(), "partitions_ahead_days": q.partitions_ahead_days.round() });
    Ok(Part { name: "queue", needs_somebody: !wrong.is_empty(), says, rows: vec![figures], columns: "" })
}

/// Who does not answer, and what else keeps a document, a report or a status message waiting. Those that have waited for a
/// day are somebody's to see to (`asp_documents_oldest_open_seconds`, `asp_mls_oldest_open_seconds`), and documents that have no
/// receipt after ten minutes (`asp_documents_delayed`).
async fn waiting(st: &AppState) -> Result<Part, String> {
    let rows: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) || jsonb_build_object('example', ids[1]) FROM (
           SELECT count(DISTINCT ref_id) AS waiting, string_agg(DISTINCT kind, ',') AS what, waits_for AS who, ",
        utc!("min(coalesce(first_attempt_at, created_at))"),
        " AS since, ",
        utc!("min(run_at)"),
        " AS next_attempt, (array_agg(ref_id ORDER BY created_at) FILTER (WHERE of_a_document))[1:100] AS ids,
                  (array_agg(why ORDER BY run_at DESC))[1] AS reason,
                  bool_or(of_a_document AND created_at < now() - interval '1 day') AS for_a_day, bool_or(delayed) AS delayed
             FROM (SELECT *, kind = 'send' AND created_at < now() - interval '10 minutes' AND waits_for IS DISTINCT FROM 'registration' AS delayed,
                          kind IN ('send', 'clear', 'report', 'report_withdraw', 'iras', 'mls') AS of_a_document,
                          coalesce(last_error, CASE kind
                                 WHEN 'report_withdraw' THEN 'the report that it takes back has not arrived yet, or corner 5 is busy with our other messages'
                                 WHEN 'clear' THEN 'MyInvois has not decided yet, or no worker has its connection'
                                 WHEN 'report' THEN 'the corner 5 of its tax authority is busy with our other messages, or no worker has it'
                                 WHEN 'iras' THEN 'no worker has the connection to IRAS'
                                 WHEN 'send' THEN 'its access point is busy with our other messages, or it was not tried yet'
                                 WHEN 'mls' THEN 'its access point is busy with our other messages, or it was not tried yet'
                                 ELSE 'not tried yet' END) AS why
                     FROM jobs j
                    WHERE done_at IS NULL AND kind NOT IN ('smp_register', 'smp_delete', 'peppol_report')
                      AND (last_error IS NOT NULL OR created_at < now() - CASE WHEN kind IN ('send', 'report') THEN interval '10 minutes' ELSE interval '1 day' END)
                      AND NOT EXISTS (SELECT 1 FROM clients c WHERE c.id = j.client_id AND c.sandbox)) j
            GROUP BY waits_for, CASE WHEN waits_for IS NULL OR waits_for = 'certificate' THEN why END
            ORDER BY for_a_day DESC, delayed DESC, bool_or(of_a_document) DESC, waiting DESC, since) t"
    ))
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    let any = |what: &str| rows.iter().any(|r| r[what] == true);
    let n = count(&rows, "waiting");
    let says = match (rows.len(), any("for_a_day"), any("delayed")) {
        (0, ..) => "Everybody answers, and no document waits for anybody".into(),
        (_, true, _) => format!("Waiting for somebody: {n}, some of them for more than a day"),
        (_, _, true) => format!("Waiting for somebody: {n}, documents among them for more than ten minutes"),
        _ => format!("Waiting for somebody, not for long yet: {n}"),
    };
    let columns = "waiting what who since next_attempt example reason";
    let needs_somebody = any("for_a_day") || any("delayed");
    Ok(Part { name: "waiting", needs_somebody, says, rows, columns })
}

/// Why nobody has to see to a job `j` any more that was given up, whose document is `d`; NULL: somebody has to.
macro_rules! settled {
    () => {
        "CASE
           WHEN j.kind = 'send' AND d.state = 'rejected' THEN 'replaced by its correction'
           WHEN j.kind = 'send' AND d.state <> 'failed' THEN 'it has arrived'
           WHEN j.kind = 'send' AND (d.mls_rejected OR d.report_stands) AND NOT d.undelivered
             THEN 'refused by its receiver, or cancelled by its client'
           WHEN j.kind = 'send' AND EXISTS (SELECT 1 FROM clearances c WHERE c.document_id = d.id AND c.state = 'cancelled')
             THEN 'cancelled at the tax authority'
           WHEN j.kind = 'clear' AND d.state <> 'failed'
                AND NOT EXISTS (SELECT 1 FROM clearances c WHERE c.document_id = d.id AND c.state = 'valid' AND c.cancel_reason IS NOT NULL)
             THEN 'decided by the tax authority'
           WHEN j.kind IN ('report', 'iras') AND d.fta_state <> 'failed' THEN 'its report has arrived, or is not needed any more'
           WHEN j.kind = 'report_withdraw' AND (NOT d.mls_rejected OR d.tdd_withdraw_receipt IS NOT NULL OR d.fta_state IN ('withdrawn', 'not_required'))
             THEN 'its report is taken back, or counts again'
           WHEN j.kind = 'mls' AND (d.mls_sent_at IS NOT NULL OR NOT d.mls_required) THEN 'its status message is sent, or was ended'
         END"
    };
}

/// What the operator can do about a job `j` that no repeat of ours helps: a cancellation at MyInvois whose attempts ran
/// out (`myinvois::request_cancel`). NULL: it is another job. (With an `a`, so that it comes before each of `settled!`:
/// of several reasons to leave a document out the first by the alphabet is named.)
macro_rules! for_its_client {
    () => {
        "CASE WHEN j.kind = 'clear' AND EXISTS (SELECT 1 FROM clearances c WHERE c.document_id = d.id AND c.state = 'valid'
                                                                            AND c.cancel_reason IS NOT NULL)
              THEN 'ask its client to request the cancellation again, within 72 hours of the validation' END"
    };
}

/// Whom a job `j` about the document `d` was for: whom its last attempt waited for, or the access point that it went to
/// (as the document knows it: a job that was given up by a release before 2.1 may name an earlier one).
macro_rules! for_whom {
    () => {
        "CASE WHEN j.waits_for IS NULL OR starts_with(j.waits_for, 'ap:')
              THEN coalesce('ap:' || CASE j.kind WHEN 'report' THEN d.tdd_peer_ap WHEN 'report_withdraw' THEN d.tdd_withdraw_peer_ap
                                                 WHEN 'send' THEN d.peer_ap WHEN 'mls' THEN d.peer_ap END, j.waits_for, '')
              ELSE j.waits_for END"
    };
}

/// A later job of the same kind has taken the place of `j`.
macro_rules! repeated {
    () => {
        "EXISTS (SELECT 1 FROM jobs n WHERE n.kind = j.kind AND n.ref_id = j.ref_id AND n.id > j.id)"
    };
}

/// What was given up in the week that finished jobs stay in the queue (`asp_jobs_dead`) and nobody has settled since.
async fn given_up(st: &AppState) -> Result<Part, String> {
    let rows: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) || jsonb_build_object('example', ids[1]) FROM (
           SELECT count(*) AS given_up, j.kind AS what, j.waits_for AS who, ",
        utc!("max(j.done_at)"),
        " AS last, (array_agg(d.id ORDER BY j.done_at DESC) FILTER (WHERE d.id IS NOT NULL))[1:100] AS ids, concat_ws(': ', ",
        for_its_client!(),
        ", j.last_error) AS reason
             FROM jobs j LEFT JOIN LATERAL (SELECT * FROM documents WHERE id = j.ref_id LIMIT 1) d ON true
            WHERE j.done_at > now() - interval '7 days' AND j.last_error IS NOT NULL
              AND j.kind NOT IN ('smp_register', 'smp_delete', 'directory', 'peppol_report')
              AND NOT ",
        repeated!(),
        " AND ",
        settled!(),
        " IS NULL AND NOT EXISTS (SELECT 1 FROM clients c WHERE c.id = j.client_id AND c.sandbox)
            GROUP BY 2, 3, 6 ORDER BY j.kind = 'webhook', given_up DESC, last DESC) t"
    ))
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    let says = match count(&rows, "given_up") {
        0 => "Nothing was given up in the last 7 days".into(),
        n => format!("Given up in the last 7 days: {n} (document-retry --failed-since sends documents again)"),
    };
    let columns = "given_up what who last example reason";
    Ok(Part { name: "given_up", needs_somebody: !rows.is_empty(), says, rows, columns })
}

/// What `asp_fta_reports_overdue` and `asp_mls_overdue` count, by what it is and who has to answer. (Not the report of a
/// document whose correction has taken its place: the correction's stands for both.)
async fn overdue(st: &AppState) -> Result<Part, String> {
    let c = &st.cfg.cluster;
    let rows: Vec<Value> = sqlx::query_scalar(concat!(
        "WITH late AS (
           SELECT id, 'report not delivered' AS what, CASE direction WHEN 'outbound' THEN sender ELSE receiver END AS reporter, NULL AS peer,
                  CASE WHEN direction = 'outbound' AND starts_with(sender, '0195:') THEN sent_at
                       WHEN tdd_attempt > 0 OR mls_rejected THEN updated_at ELSE created_at END AS since, $1 AS allowed
             FROM documents
            WHERE fta_state = 'pending' AND (tdd_withdraw_requested_at IS NULL OR tdd_withdraw_sent_at IS NOT NULL) AND NOT sandbox
           UNION ALL
           SELECT id, 'withdrawal of a report not delivered', sender, NULL, tdd_withdraw_requested_at, $1
             FROM documents
            WHERE tdd_withdraw_requested_at IS NOT NULL AND tdd_withdraw_sent_at IS NULL AND fta_state NOT IN ('withdrawn', 'not_required')
              AND NOT sandbox
           UNION ALL
           SELECT id, 'report not answered', CASE direction WHEN 'outbound' THEN sender ELSE receiver END, NULL,
                  coalesce(tdd_withdraw_sent_at, tdd_sent_at, created_at), $2
             FROM documents WHERE fta_state = 'reported' AND NOT sandbox AND NOT (direction = 'outbound' AND state = 'rejected')
           UNION ALL
           SELECT id, 'document not answered', NULL, peer_ap, coalesce(sent_at, created_at), $2
             FROM documents
            WHERE direction = 'outbound' AND NOT report_only AND state = 'sent' AND NOT sandbox AND positive_mls_expected
              AND lower(receiver) LIKE '0235:%'
           UNION ALL
           SELECT id, 'document not answered', NULL, peer_ap, coalesce(sent_at, created_at), $2
             FROM documents
            WHERE direction = 'outbound' AND NOT report_only AND state = 'sent' AND NOT sandbox AND positive_mls_expected
              AND receiver LIKE '0248:%' AND sender LIKE '0248:%'
           UNION ALL
           SELECT id, 'our status message not sent', NULL, peer_ap, created_at, $2
             FROM documents WHERE direction = 'inbound' AND mls_required AND mls_sent_at IS NULL AND NOT sandbox)
         SELECT to_jsonb(t) || jsonb_build_object('example', ids[1]) FROM (
           SELECT count(*) AS overdue, what,
                  coalesce(peer, CASE split_part(reporter, ':', 1) WHEN '0235' THEN 'FTA' WHEN '0248' THEN 'OTA' WHEN '0195' THEN 'IRAS'
                                 WHEN '0245' THEN 'Slovak Financial Administration' END) AS who, ",
        utc!("min(since)"),
        " AS since, (array_agg(id ORDER BY since))[1:100] AS ids
             FROM late WHERE since < now() - make_interval(secs => allowed) GROUP BY 2, 3 ORDER BY overdue DESC, what, who) t"
    ))
    .bind(c.fta_reporting_deadline.as_secs_f64())
    .bind(c.mls_deadline.as_secs_f64())
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    let says = match count(&rows, "overdue") {
        0 => "No report and no status message is overdue".into(),
        n => format!("Overdue: {n}"),
    };
    Ok(Part {
        name: "overdue",
        needs_somebody: !rows.is_empty(),
        says,
        rows,
        columns: "overdue what who since example",
    })
}

/// Reports and withdrawals that a tax authority has refused, and nobody has mended (`asp_fta_reports_refused`). Of one
/// that a corrected document has replaced nobody has to think any more; and a sale that IRAS has refused is its
/// seller's to correct there, not ours (docs/API.md, "Singapore: IRAS afterwards").
async fn refused(st: &AppState) -> Result<Part, String> {
    let rows: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) || jsonb_build_object('example', ids[1]) FROM (
           SELECT count(*) AS refused, CASE WHEN tdd_withdraw_mls_rejected THEN 'withdrawal of a report' ELSE 'report' END AS what,
                  CASE split_part(CASE direction WHEN 'outbound' THEN sender ELSE receiver END, ':', 1)
                       WHEN '0235' THEN 'FTA' WHEN '0248' THEN 'OTA' WHEN '0245' THEN 'Slovak Financial Administration' END AS who, ",
        utc!("min(updated_at)"),
        " AS since, (array_agg(id ORDER BY created_at))[1:100] AS ids
             FROM documents
            WHERE fta_state = 'rejected' AND NOT sandbox
              AND NOT (direction = 'outbound' AND (state = 'rejected' OR starts_with(sender, '0195:')))
            GROUP BY 2, 3 ORDER BY refused DESC, what, who) t"
    ))
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    let says = match count(&rows, "refused") {
        0 => "No tax authority has refused a report that nobody has mended".into(),
        n => {
            format!("Refused by a tax authority: {n} (document-show has the reason, document-retry sends the next one)")
        }
    };
    let columns = "refused what who since example";
    Ok(Part { name: "refused", needs_somebody: !rows.is_empty(), says, rows, columns })
}

/// A participant that is being registered or removed, or could not be.
#[derive(sqlx::FromRow)]
struct Moving {
    id: Uuid,
    value: String,
    country: String,
    status: String,
    detail: Option<String>,
    /// When its registration was asked for the last time, or its removal the first time.
    asked: OffsetDateTime,
}

impl Moving {
    /// The last day on which its removal may still be open.
    /// shortcut: the day is that of UTC, so up to a day too early and some hours too late by the country's own; and only the
    /// UAE's holidays are known. Keep a calendar for each country when one of them counts the hours.
    fn last_day(&self, st: &AppState) -> Option<time::Date> {
        let removal = matches!(self.status.as_str(), "deleting" | "delete_failed");
        let holidays = &st.cfg.cluster.business_holidays;
        deadlines::last_day_of_removal(&self.country, self.asked.date(), holidays).filter(|_| removal)
    }

    fn overdue(&self, st: &AppState) -> bool {
        self.last_day(st).is_some_and(|day| OffsetDateTime::now_utc().date() > day)
    }
}

async fn moving(st: &AppState, status: &[&str]) -> Result<Vec<Moving>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT p.id, p.value, p.country, p.status, coalesce(j.why, p.status_detail) AS detail,
                coalesce(CASE WHEN p.status IN ('pending', 'failed') THEN j.last ELSE j.first END, p.updated_at) AS asked
           FROM participants p
          CROSS JOIN LATERAL (SELECT min(created_at) AS first, max(created_at) AS last,
                                     (array_agg(last_error ORDER BY id DESC))[1] AS why FROM ",
        all_jobs!(),
        " a WHERE a.ref_id = p.id
                      AND a.kind = CASE WHEN p.status IN ('pending', 'failed') THEN 'smp_register' ELSE 'smp_delete' END) j
          WHERE p.status = ANY($1) ORDER BY asked, p.id"
    ))
    .bind(status)
    .fetch_all(&st.db)
    .await
}

/// Removals that are not done within the days that their country allows. Every worker asks at each scrape, so not for the
/// thousands that may be on their way in.
pub(crate) async fn removals_overdue(st: &AppState) -> Result<usize, sqlx::Error> {
    Ok(moving(st, &["deleting", "delete_failed"]).await?.iter().filter(|p| p.overdue(st)).count())
}

/// Of whom the Peppol Directory has not heard everything, with nobody about to tell it: it did not answer for days, was
/// off, or a node of the release before has changed the participant. Where it is off nobody misses an entry.
async fn untold(st: &AppState) -> Result<Vec<Value>, String> {
    let missed: &[&str] = if directory::is_on(&st.cfg) { &["entry", "deletion"] } else { &["deletion"] };
    sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) - 'why' || jsonb_build_object(
                    'detail', 'the Peppol Directory has not taken its ' || untold || coalesce(': ' || why, ''))
           FROM (SELECT p.id AS participant, p.value AS identifier, p.status, ",
        untold!(),
        " AS untold, (SELECT replace(last_error, 'Peppol Directory: ', '') FROM ",
        all_jobs!(),
        " a WHERE a.kind = 'directory' AND a.ref_id = p.id ORDER BY a.id DESC LIMIT 1) AS why
             FROM participants p
            WHERE NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'directory' AND ref_id = p.id AND done_at IS NULL)) t
          WHERE untold = ANY($1) ORDER BY identifier, participant"
    ))
    .bind(missed)
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

/// Registered participants for whom our SMP names no document type (`ap::served`), as this service exchanges none of
/// their specifications. A row for each of these, with one participant as an example. (Not those of a national SMP.)
async fn unserved(st: &AppState) -> Result<Vec<Value>, String> {
    sqlx::query_scalar(
        "SELECT to_jsonb(t) FROM (
           SELECT (array_agg(id ORDER BY value))[1] AS participant, min(value) AS identifier, 'registered' AS status,
                  specifications, count(*) AS participants,
                  count(*) || ' registered for ' || array_to_string(specifications, ', ')
                      || ', not in PEPPOL_SPECIFICATIONS: with this setting our SMP publishes nothing for them' AS detail
             FROM participants
            WHERE status = 'registered' AND NOT specifications && $1 AND NOT split_part(value, ':', 1) = ANY($2)
            GROUP BY specifications ORDER BY participants DESC, specifications) t",
    )
    .bind(st.cfg.specifications.iter().map(|s| s.name).collect::<Vec<_>>())
    .bind(&national_smp::SCHEMES[..])
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

/// Participants on their way in or out, those that nobody finds or for whom nothing is published, and those that the
/// Peppol Directory has wrong.
async fn on_the_move(st: &AppState) -> Result<Part, String> {
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut rows = vec![];
    for p in moving(st, &["pending", "failed", "deleting", "delete_failed"]).await.map_err(text)? {
        let late = p.overdue(st);
        let what = match p.status.as_str() {
            _ if late => "past the last day of their removal",
            "pending" => "being registered",
            "deleting" => "being removed",
            "failed" => "not registered",
            _ => "not removed",
        };
        *counts.entry(what).or_default() += 1;
        // At a national SMP somebody has to do something first; ours takes that long only while the SML is down.
        let patience = if national_smp::has(&p.value) { time::Duration::HOUR } else { time::Duration::DAY };
        let failed = matches!(p.status.as_str(), "failed" | "delete_failed");
        if failed || late || p.asked < OffsetDateTime::now_utc() - patience {
            let last_day = p.last_day(st).map(|day| day.to_string());
            rows.push(
                json!({ "participant": p.id, "identifier": p.value, "status": p.status, "asked": second(p.asked),
                              "last_day": last_day, "detail": p.detail }),
            );
        }
    }
    let unpublished = participants(st, None, None, true).await?;
    if !unpublished.is_empty() {
        counts.insert("not in the SML's DNS", unpublished.len());
    }
    rows.extend(unpublished);
    let unserved = unserved(st).await?;
    if !unserved.is_empty() {
        let n = count(&unserved, "participants") as usize;
        counts.insert("for whom nothing is published (PEPPOL_SPECIFICATIONS)", n);
    }
    rows.extend(unserved);
    let untold = untold(st).await?;
    if !untold.is_empty() {
        counts.insert("of whom the Peppol Directory has to hear (directory-retry)", untold.len());
    }
    rows.extend(untold);
    let says = match counts.is_empty() {
        true => "Participants: nobody waits to be registered or removed, and the SML's DNS shows them all".into(),
        false => format!(
            "Participants: {}",
            counts.iter().map(|(what, n)| format!("{n} {what}")).collect::<Vec<_>>().join(", ")
        ),
    };
    let columns = "participant identifier status asked last_day detail";
    Ok(Part { name: "participants", needs_somebody: !rows.is_empty(), says, rows, columns })
}

async fn unsent_reports(st: &AppState) -> Result<Part, String> {
    let mut rows = peppol_reports(st).await?;
    let last = rows.iter().find(|r| r["sent"].is_string()).map(|r| cell(&r["period"]));
    rows.retain(|r| r["needs_somebody"] == true);
    let says = match (rows.len(), last) {
        (0, Some(period)) => format!("Peppol reports: sent up to {period}"),
        (0, None) => "Peppol reports: none is due".into(),
        (n, _) => format!("Peppol reports: {n} not sent (peppol-reports --resend sends one again)"),
    };
    let columns = "period receiver tsr_sent eusr_sent next_attempt reason";
    Ok(Part { name: "peppol_reports", needs_somebody: !rows.is_empty(), says, rows, columns })
}

fn certificates(st: &AppState) -> Part {
    let rows: Vec<Value> = crate::certificates(st)
        .into_iter()
        .map(|(which, cert)| {
            let until = OffsetDateTime::from_unix_timestamp(cert.validity().1 as i64).map(crate::rfc3339).ok();
            json!({ "certificate": which, "until": until, "days": (metrics::certificate_expiry(cert) / 86_400.0).floor() })
        })
        .collect();
    let days = |r: &Value| r["days"].as_f64().unwrap_or(0.0);
    let each = rows.iter().map(|r| format!("{} for {} days", cell(&r["certificate"]), days(r)));
    let says = format!("Certificates on this host: {}", each.collect::<Vec<_>>().join(", "));
    Part { name: "certificates", needs_somebody: rows.iter().any(|r| days(r) < 30.0), says, rows, columns: "" }
}

async fn end_users(st: &AppState) -> Result<Part, String> {
    let (incomplete, due) = end_user::to_do(st).await.map_err(text)?;
    let says = match (incomplete, due) {
        (0, 0) => "End users: nobody is due for a check".into(),
        _ => format!("End users: {due} due for a check, {incomplete} with an incomplete record (end-users-due)"),
    };
    let rows = vec![json!({ "incomplete": incomplete, "due": due })];
    Ok(Part { name: "end_users", needs_somebody: due > 0, says, rows, columns: "" })
}

// ---- documents ------------------------------------------------------------------------------------------------------

/// Documents that one answer lists, the newest first.
const LISTED: i64 = 100;

/// The documents that anybody may mean by `$1` (`$2`: as a UUID, `$3`: it is a participant's identifier), by the
/// indexes that there are: those of a client, of a sender or of an access point are asked for each of them. (An access
/// point that has sent us a status message need not have sent a document.)
const FIND: &str = "
    WITH RECURSIVE peers(ap) AS (
        (SELECT peer_ap FROM documents WHERE direction = 'inbound' ORDER BY peer_ap LIMIT 1)
      UNION ALL
        SELECT (SELECT peer_ap FROM documents WHERE direction = 'inbound' AND peer_ap > ap ORDER BY peer_ap LIMIT 1) FROM peers WHERE ap IS NOT NULL
    ), senders(ap) AS (
        (SELECT peer_ap FROM as4_received ORDER BY peer_ap LIMIT 1)
      UNION ALL
        SELECT (SELECT peer_ap FROM as4_received WHERE peer_ap > ap ORDER BY peer_ap LIMIT 1) FROM senders WHERE ap IS NOT NULL
    )
    SELECT id FROM documents WHERE id = $2
    UNION SELECT id FROM documents WHERE sbdh_instance_id = $1 AND direction = 'outbound'
    UNION SELECT document_id FROM earlier_transmissions WHERE instance_id = $1
    UNION SELECT d.id FROM peers JOIN documents d ON d.peer_ap = ap AND d.sbdh_instance_id = $1 AND d.direction = 'inbound'
    UNION SELECT r.document_id FROM senders JOIN as4_received r ON r.peer_ap = ap AND r.message_id = $1 WHERE r.document_id IS NOT NULL
    UNION SELECT document_id FROM tdd_attempts WHERE instance_id = $1
    UNION SELECT document_id FROM clearances WHERE authority_id = $1
    UNION SELECT d.id FROM clients c JOIN documents d ON d.client_id = c.id AND d.direction = 'outbound' AND d.state <> 'rejected'
                                                   AND d.doc_uuid IN ($1, lower($1), upper($1))
    UNION SELECT id FROM documents WHERE (direction = 'inbound' OR state = 'rejected') AND doc_uuid IN ($1, lower($1), upper($1))
    UNION SELECT d.id FROM clients c JOIN documents d ON d.client_id = c.id AND d.direction = 'inbound' AND d.number = $1
    UNION SELECT d.id FROM (SELECT DISTINCT lower(value) AS sender FROM participants) p CROSS JOIN (VALUES ('invoice'), ('credit_note')) k(kind)
                      JOIN documents d ON lower(d.sender) = p.sender AND d.kind = k.kind AND d.number = $1 AND d.direction = 'outbound'
                                      AND d.state <> 'rejected' AND NOT d.sandbox AND d.created_at >= '2026-12-16 00:00:00+00'
    UNION SELECT id FROM documents WHERE sandbox AND $1 IN (number, doc_uuid)
    UNION SELECT d.id FROM clearances c JOIN documents d ON d.id = c.document_id AND d.number = $1 WHERE c.state = 'invalid'
    UNION SELECT d.id FROM (SELECT DISTINCT client_id FROM participants WHERE lower(value) = lower($1)) c
         CROSS JOIN LATERAL (SELECT id FROM documents WHERE client_id = c.client_id AND lower($1) IN (lower(sender), lower(receiver))
                              ORDER BY created_at DESC, id DESC LIMIT 100) d
    UNION SELECT d.id FROM clients c
         CROSS JOIN LATERAL (SELECT id FROM documents WHERE client_id = c.id AND created_at > now() - interval '30 days'
                                                        AND lower($1) IN (lower(sender), lower(receiver))
                              ORDER BY created_at DESC, id DESC LIMIT 100) d
          WHERE $3";

async fn find(st: &AppState, what: &str) -> Result<Vec<Value>, String> {
    let participant = what.split_once(':').is_some_and(|(s, _)| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()));
    let mut ids: Vec<Uuid> = sqlx::query_scalar(FIND)
        .bind(what)
        .bind(Uuid::parse_str(what).ok())
        .bind(participant)
        .fetch_all(&st.db)
        .await
        .map_err(text)?;
    if ids.is_empty() {
        ids.extend(sent_under(st, what).await.map_err(text)?);
    }
    // One between two of our own clients is there twice.
    let other = "SELECT o.id FROM documents d JOIN documents o ON o.sbdh_instance_id = d.sbdh_instance_id AND o.direction = 'outbound'
                  WHERE d.id = ANY($1) AND d.direction = 'inbound'
                 UNION ALL
                 SELECT o.id FROM documents d JOIN documents o ON o.peer_ap = d.peer_ap AND o.sbdh_instance_id = d.sbdh_instance_id
                                                              AND o.direction = 'inbound'
                  WHERE d.id = ANY($1) AND d.direction = 'outbound'";
    ids.extend(sqlx::query_scalar::<_, Uuid>(other).bind(&ids).fetch_all(&st.db).await.map_err(text)?);
    sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (
           SELECT d.id AS document, d.direction, d.state, d.fta_state, d.kind, d.number, d.sender, d.receiver, ",
        utc!("d.created_at"),
        " AS created, c.name AS client, c.id AS client_id
             FROM documents d JOIN clients c ON c.id = d.client_id WHERE d.id = ANY($1) ORDER BY d.created_at DESC, d.id LIMIT $2) t"
    ))
    .bind(ids)
    .bind(LISTED)
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

/// The document that we sent something about under this id: the ebMS MessageId of the document, its report or its status
/// message, or the SBDH id of the last. They are not stored before somebody answers, and made from the document's id
/// ([`transport::message_id`]): every document is asked, some seconds for a million.
async fn sent_under(st: &AppState, id: &str) -> Result<Option<Uuid>, sqlx::Error> {
    const NAMES: [&str; 9] = ["document", "tdd", "tdd-w", "mls-AP", "mls-AB", "mls-RE", "AP", "AB", "RE"];
    let made = id.split('@').next().and_then(|id| Uuid::parse_str(id).ok()).filter(|id| id.get_version_num() == 5);
    let Some(made) = made else { return Ok(None) };
    // (Every transmission of a document but the last is among the earlier ones, unless it has not gone out.)
    let mut from = sqlx::query_as::<_, (Uuid, Option<String>)>(concat!(
        "SELECT document_id, transmission_key FROM tdd_attempts WHERE attempt_no > 0
         UNION ALL SELECT document_id, 'document-' || send_no FROM earlier_transmissions WHERE send_no > 0
         UNION ALL SELECT id, CASE WHEN send_no > 0 THEN ",
        present_transmission!(),
        " END FROM documents d"
    ))
    .fetch(&st.db);
    while let Some((document, name)) = from.try_next().await? {
        let is = |name: &str| Uuid::new_v5(&document, name.as_bytes()) == made;
        if name.is_some_and(|name| is(&name)) || NAMES.into_iter().any(is) {
            return Ok(Some(document));
        }
    }
    Ok(None)
}

/// A document as its client sees it, whose it is, its messages and its jobs.
async fn show(st: &AppState, id: Uuid) -> Result<Value, String> {
    let owner: Option<(Uuid, String)> =
        sqlx::query_as("SELECT c.id, c.name FROM documents d JOIN clients c ON c.id = d.client_id WHERE d.id = $1")
            .bind(id)
            .fetch_optional(&st.db)
            .await
            .map_err(text)?;
    let (client, name) =
        owner.ok_or("no document with this id (document-find looks for its number and its other ids)")?;
    let mut shown = pipeline::view(st, client, id, true).await.map_err(|e| e.message)?;
    // Without what its client's own list shows of the contents.
    if let Some(shown) = shown.as_object_mut() {
        shown.retain(|k, _| !["seller_name", "buyer_name", "currency", "amount_due", "due_date"].contains(&k.as_str()));
    }
    shown["client"] = json!({ "id": client, "name": name });
    // `answer`: what its receiver ([`answers`]), or corner 5, said of it in a status message. `refused`: nobody has
    // kept by which access point, so by the one that was asked last, and not by one that the receiver has left.
    let mut messages: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (
           SELECT m.message, m.transmission, coalesce(a.peer_ap, m.peer_ap) AS access_point, m.sbdh_id, coalesce(a.as4_message_id, m.as4_id) AS as4_id, ",
        utc!("coalesce(m.dispatched, a.accepted_at)"),
        " AS sent, ",
        utc!("coalesce(a.accepted_at, m.received)"),
        " AS receipt, ",
        utc!("CASE WHEN row_number() OVER (PARTITION BY m.transmission ORDER BY m.n DESC, m.at DESC NULLS LAST) = 1 THEN r.refused_at END"),
        " AS refused, m.answer, ",
        utc!("m.answered"),
        " AS answered
             FROM (SELECT 1 AS n, 'document' AS message, ",
        present_transmission!(),
        " AS transmission, peer_ap, sbdh_instance_id AS sbdh_id, as4_message_id AS as4_id,
                          NULL::timestamptz AS dispatched, CASE WHEN direction = 'inbound' THEN created_at WHEN receipt IS NOT NULL THEN sent_at END AS received,
                          NULL AS answer, mls_received_at AS answered, created_at AS at
                     FROM documents d WHERE id = $1
                   UNION ALL
                   SELECT 0, 'earlier document', CASE e.send_no WHEN 0 THEN 'document' ELSE 'document-' || e.send_no END, e.peer_ap, e.instance_id,
                          NULL, e.sent_at, NULL, NULL, e.confirmed_at, e.sent_at
                     FROM earlier_transmissions e JOIN documents d ON d.id = e.document_id
                    WHERE d.id = $1 AND (e.send_no, e.peer_ap) IS DISTINCT FROM (d.send_no, d.peer_ap)
                   UNION ALL
                   SELECT 2, 'report ' || kind, transmission_key, peer_ap, instance_id, as4_message_id, dispatched_at, sent_at, mls_code, mls_at, created_at
                     FROM tdd_attempts WHERE document_id = $1
                   UNION ALL
                   SELECT 3, 'status message ' || mls_outcome, 'mls-' || mls_outcome, peer_ap, mls_instance_id, NULL, NULL, mls_sent_at, NULL, NULL, created_at
                     FROM documents WHERE id = $1 AND mls_instance_id IS NOT NULL) m
             LEFT JOIN peer_acceptances a ON a.ref_id = $1 AND a.transmission = m.transmission AND (m.n > 0 OR a.peer_ap = m.peer_ap)
             LEFT JOIN peer_refusals r ON r.ref_id = $1 AND r.transmission = m.transmission
            ORDER BY m.n, m.at) t"
    ))
    .bind(id)
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    // The earlier ones come first: what the access point that the receiver has left has answered is not the next one's.
    let mut answers = answers(&shown);
    for m in &mut messages {
        let its = match m["message"].as_str() {
            Some("earlier document") => answers.iter().position(|(at, _)| m["answered"] == *at),
            Some("document") => (!answers.is_empty()).then_some(0),
            _ => None,
        };
        let Some((at, code)) = its.map(|i| answers.remove(i)) else { continue };
        (m["answered"], m["answer"]) = (json!(at), json!(code));
    }
    for m in messages.iter_mut().filter(|m| m["as4_id"].is_null()) {
        // What the other side's operator finds in its log, also when it has answered nothing.
        m["as4_id"] = json!(transport::message_id(st, (id, m["transmission"].as_str().unwrap_or_default())));
    }
    let jobs: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (
           SELECT kind AS job, attempts, ",
        utc!("first_attempt_at"),
        " AS first_attempt, ",
        utc!("CASE WHEN done_at IS NULL THEN run_at END"),
        " AS next_attempt, ",
        utc!("done_at"),
        " AS ended, CASE WHEN done_at IS NULL THEN waits_for END AS waits_for, last_error FROM ",
        all_jobs!(),
        " j WHERE ref_id = $1 AND kind = ANY($2) ORDER BY id) t"
    ))
    .bind(id)
    .bind(crate::jobs::KNOWN_JOB_KINDS)
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    (shown["messages"], shown["jobs"]) = (messages.into(), jobs.into());
    Ok(shown)
}

/// What the receiver of a document of ours has answered in its status messages, and when, to the second. Only their
/// events have the code ("MLS AP: …"; those about a report are `fta_…`, or begin otherwise), and of what an access
/// point of 2.0.1 took the time as well.
fn answers(document: &Value) -> Vec<(String, String)> {
    if document["direction"] != pipeline::OUTBOUND {
        return vec![];
    }
    let answer = |e: &Value| {
        let of_document = matches!(e["event"].as_str()?, "delivered" | "failed" | "note");
        let code = e["detail"].as_str()?.strip_prefix("MLS ")?.get(..2)?;
        let at = e["at"].as_str()?.get(..19)?;
        (of_document && ["AP", "AB", "RE"].contains(&code)).then(|| (format!("{at}Z"), code.to_string()))
    };
    document["events"].as_array().into_iter().flatten().filter_map(answer).collect()
}

fn document_text(d: &Value) -> String {
    let mut head = d.clone();
    head["client"] = json!(format!("{} ({})", cell(&d["client"]["name"]), cell(&d["client"]["id"])));
    let failure = &d["failure"];
    if !failure.is_null() {
        head["failure"] = json!(format!("{}: {}", cell(&failure["code"]), cell(&failure["message"])));
        head["repair"] = failure["repair"].clone();
    }
    let names = "id client direction state fta_state failure repair kind number uuid issue_date sender receiver document_type acknowledged_at";
    let mut said = String::new();
    if failure["reasons"].as_array().is_some_and(|r| !r.is_empty()) {
        said = section(failure, "reasons", "code text location");
    }
    let parts = [
        fields(&head, names),
        said,
        section(d, "events", "at event detail"),
        section(d, "messages", "message access_point sbdh_id as4_id sent receipt refused answer answered"),
        section(d, "jobs", "job attempts first_attempt next_attempt ended waits_for last_error"),
    ];
    parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n")
}

/// The list `name` of `v` under its name.
fn section(v: &Value, name: &str, columns: &str) -> String {
    let rows = v[name].as_array().map(Vec::as_slice).unwrap_or_default();
    let rows = if rows.is_empty() { "none".into() } else { table(rows, columns) };
    format!("{}\n{rows}", name.replace('_', " ").to_uppercase())
}

/// A document of a selection: what was given up or waits for an answer, and why it is left out, if it is.
#[derive(sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    what: String,
    who: String,
    reason: Option<String>,
    left_out: Option<String>,
}

const NOT_AGAIN: &str = "nothing to send again: it is on its way already, has arrived, or was cancelled (or corner 5 has refused its report meanwhile; or its company in Singapore has left, or is exempt now, and IRAS would not get it; or MyInvois is not connected here any more)";

/// The value of an option that is a time.
fn moment(option: &str, value: &str) -> Result<OffsetDateTime, String> {
    let rfc3339 = &time::format_description::well_known::Rfc3339;
    let at = crate::archive::date(value).ok().or_else(|| OffsetDateTime::parse(value, rfc3339).ok());
    at.ok_or_else(|| format!("{option} is a day (YYYY-MM-DD, from midnight UTC) or an RFC 3339 time"))
}

/// `document-retry` for a selection: what there is and, with `--yes`, of each of them what was selected and nothing
/// else ([`pipeline::Only`]). Whoever stops it in the middle repeats the command: what is queued is no longer in the
/// selection. For one document that is named: at once.
async fn retry(st: &AppState, mut args: Vec<String>, json: bool, actor: &str) -> Result<Option<String>, String> {
    let (since, receiver) = (option(&mut args, "--failed-since")?, option(&mut args, "--receiver")?);
    // (As `status` names an access point, too.)
    let receiver = receiver.map(|r| r.trim_start_matches("ap:").trim_end_matches(transport::TOO_LARGE).to_string());
    let (unanswered, confirmed) = (flag(&mut args, "--reports-unanswered"), flag(&mut args, "--confirm-c5-missing"));
    let (until, yes) = (option(&mut args, "--until")?, flag(&mut args, "--yes"));
    let mut by = None;
    let (selection, candidates) = match (&since, unanswered, &args[..]) {
        (Some(since), false, []) if !confirmed && until.is_none() => {
            let at = moment("--failed-since", since)?;
            let of = receiver.as_ref().map(|r| format!(" for {r}")).unwrap_or_default();
            (format!("given up since {since}{of}"), given_up_since(st, at, receiver.as_deref()).await?)
        }
        (None, true, []) if receiver.is_none() => {
            // Corner 5 was asked about what was overdue when somebody counted, not about what is by now. (By the clock
            // of the database, as the times of the reports.)
            let now = "SELECT date_trunc('second', now())";
            let now: OffsetDateTime = sqlx::query_scalar(now).fetch_one(&st.db).await.map_err(text)?;
            let at = match until {
                Some(until) => moment("--until", &until)?,
                // A moment ago, as `updated_at` is when a change began, and this count sees none that is still going on.
                // shortcut: no change of a document takes 10 s, compare snapshots if one ever does.
                None if !confirmed => now - time::Duration::seconds(10),
                None => return Err(
                    "--confirm-c5-missing wants --until <time> here: without either this command counts what is overdue, and prints the time".into(),
                ),
            };
            if at > now {
                return Err("--until is the time of a count: it cannot be still to come".into());
            }
            by = Some(at);
            let selection = format!("reports without an answer from corner 5 by {}", second(at));
            (selection, unanswered_reports(st, at).await?)
        }
        (None, false, [id]) if receiver.is_none() && until.is_none() => {
            let id = Uuid::parse_str(id).map_err(|_| "document id is a UUID")?;
            let one = Candidate { id, what: String::new(), who: String::new(), reason: None, left_out: None };
            (id.to_string(), vec![one])
        }
        _ => return Ok(None),
    };
    if args.is_empty() && (!yes || unanswered && !confirmed) {
        let mut groups = BTreeMap::<(&str, &str, &str, &str), i64>::new();
        for c in &candidates {
            let left_out = c.left_out.as_deref().unwrap_or_default();
            *groups.entry((left_out, &c.what, &c.who, c.reason.as_deref().unwrap_or_default())).or_default() += 1;
        }
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        let mut rows: Vec<Value> = groups
            .into_iter()
            .map(|((left_out, what, who, reason), n)| {
                let mut row = json!({ "documents": n, "what": what, "who": who, "reason": some(reason), "left_out": some(left_out) });
                if let Some(by) = by {
                    row["until"] = json!(second(by));
                }
                row
            })
            .collect();
        rows.sort_by_key(|r| (r["left_out"].is_string(), std::cmp::Reverse(r["documents"].as_i64())));
        if json || rows.is_empty() {
            return Ok(Some(listing(json, rows, "")));
        }
        let next = match by {
            Some(by) => format!(
                "Ask corner 5 first. Once it says that it does not have them, send them again with\n  fiscenvo-asp document-retry --reports-unanswered --until {} --confirm-c5-missing --yes",
                second(by)
            ),
            None => "Nothing is queued yet: repeat the command with --yes.".into(),
        };
        let rows = table(&rows, "documents what who reason left_out");
        return Ok(Some(format!("{} documents, {selection}\n{rows}\n{next}", candidates.len())));
    }
    // (Each document has an entry of its own as well.)
    if args.is_empty() {
        let tx = st.db.begin().await.map_err(text)?;
        let detail = json!({ "documents": candidates.len() });
        commit(st, tx, actor, None, "document.retry", &selection, detail).await?;
    }
    let (mut queued, mut left_out) = (vec![], vec![]);
    for batch in candidates.chunks(500) {
        for c in batch {
            // (Of the one that is named by itself, whatever there is.)
            let kinds: Vec<&str> = c.what.split(',').collect();
            let only = args.is_empty().then(|| by.map_or(Only::GivenUp(&kinds), Only::Unanswered));
            let why = match &c.left_out {
                Some(why) => why.clone(),
                None => match pipeline::retry_only(st, c.id, confirmed, only, actor).await {
                    Ok(done) => {
                        let waited: BTreeMap<_, _> = done.due.iter().map(|(job, at)| (job, second(*at))).collect();
                        let jobs: Vec<&str> =
                            done.queued.into_iter().chain(waited.keys().map(|j| j.as_str())).collect();
                        let nothing = jobs.is_empty();
                        if !nothing {
                            let mut goes = json!({ "document": c.id, "jobs": jobs });
                            if !waited.is_empty() {
                                goes["waited_until"] = json!(waited);
                            }
                            queued.push(goes);
                        }
                        // Why the rest of it stays behind.
                        match done.uncorrectable {
                            _ if done.withdrawing => {
                                "its report is being taken back: send it again once that is over".into()
                            }
                            _ if done.needs_c5_confirmation => {
                                "its report has no answer from corner 5: --reports-unanswered".into()
                            }
                            Some(why) => format!("its refused report cannot be corrected: {why}"),
                            None if nothing => NOT_AGAIN.into(),
                            None => continue,
                        }
                    }
                    // (A mistyped one is no document that needs nothing.)
                    Err(e @ pipeline::RetryError::Unknown) if !args.is_empty() => return Err(e.to_string()),
                    Err(pipeline::RetryError::Db(e)) => {
                        return Err(format!("{e}; {} documents were queued before: repeat the command", queued.len()));
                    }
                    // One that cannot be read does not keep the others.
                    Err(e) => e.to_string(),
                },
            };
            left_out.push(json!({ "document": c.id, "why": why }));
        }
        if !json {
            crate::cli::note(&format!("{} queued, {} left out, of {}", queued.len(), left_out.len(), candidates.len()));
        }
    }
    if json {
        return Ok(Some(pretty(&json!({ "queued": queued, "left_out": left_out }))));
    }
    let mut lines = vec![format!("{} of {} documents queued again", queued.len(), candidates.len())];
    if !left_out.is_empty() {
        lines.push(format!("{} left out:", left_out.len()));
        lines.push(table(&left_out, "document why"));
    }
    Ok(Some(lines.join("\n")))
}

/// The documents about which something was given up since then, as far back as finished jobs are kept
/// (`RETENTION_OPERATIONAL_DAYS`), and not repeated. Of what was given up about one, what is settled, is its client's
/// to do or has to be looked at first (another report would go out with the document) counts only if all of it is.
async fn given_up_since(st: &AppState, since: OffsetDateTime, of: Option<&str>) -> Result<Vec<Candidate>, String> {
    sqlx::query_as(concat!(
        "SELECT id, string_agg(DISTINCT kind, ',') AS what, min(who) AS who, (array_agg(last_error ORDER BY done_at DESC))[1] AS reason,
                min(settled) AS left_out
           FROM (SELECT *, bool_and(settled IS NOT NULL) OVER (PARTITION BY id) AS nothing_open
                   FROM (SELECT d.id, j.kind, j.last_error, j.done_at, ",
        for_whom!(),
        " AS who, coalesce(",
        for_its_client!(),
        ", ",
        settled!(),
        ", CASE WHEN j.kind = 'clear' AND $3 THEN 'MyInvois is not connected here any more'
                WHEN $4 AND (j.kind = 'iras' OR j.kind = 'send' AND starts_with(d.sender, '0195:') AND d.fta_state = 'pending')
                  THEN 'IRAS is not connected here any more'
                WHEN j.kind = 'send' AND d.undelivered AND d.mls_rejected AND (
                               SELECT bool_and(a.mls_code = 'RE') FROM tdd_attempts a
                                WHERE a.document_id = d.id AND a.report_no = d.tdd_report_no AND a.kind <> 'W')
                             THEN 'corner 5 has refused its report: see why first, then document-retry <document-id>' END) AS settled
                   FROM ",
        all_jobs!(),
        " j CROSS JOIN LATERAL (SELECT * FROM documents WHERE id = j.ref_id LIMIT 1) d
                  WHERE j.done_at >= $1 AND j.last_error IS NOT NULL AND NOT d.sandbox
                    AND ($2::text IS NULL OR lower(d.receiver) = lower($2) OR 'ap:' || $2 = ",
        for_whom!(),
        ") AND NOT ",
        repeated!(),
        ") given_up) of_each
          WHERE settled IS NULL OR nothing_open GROUP BY id ORDER BY id"
    ))
    .bind(since)
    .bind(of)
    .bind(st.cfg.myinvois.is_none())
    .bind(st.cfg.iras.is_none())
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

/// The reports that corner 5 should have answered `by` then, and has not ([`overdue`]). An Omani one is never sent again
/// without an answer, and nobody has asked corner 5 about one that has changed since.
async fn unanswered_reports(st: &AppState, by: OffsetDateTime) -> Result<Vec<Candidate>, String> {
    sqlx::query_as(
        "SELECT id, CASE WHEN mls_rejected THEN 'report_withdraw' ELSE 'report' END AS what,
                coalesce(CASE WHEN mls_rejected THEN tdd_withdraw_peer_ap ELSE tdd_peer_ap END, '') AS who, NULL AS reason,
                CASE WHEN starts_with(CASE direction WHEN 'outbound' THEN sender ELSE receiver END, '0248:')
                     THEN 'the OTA has to repeat its answer: its architecture forbids a second report without one'
                     WHEN mls_rejected AND tdd_withdraw_receipt IS NULL THEN 'its withdrawal is still to go out'
                     WHEN updated_at > $2 THEN 'it has changed since that time: count again, and ask about it' END AS left_out
           FROM documents
          WHERE fta_state = 'reported' AND NOT sandbox AND NOT (direction = 'outbound' AND state = 'rejected')
            AND coalesce(tdd_withdraw_sent_at, tdd_sent_at, created_at) < $2 - make_interval(secs => $1)
          ORDER BY id",
    )
    .bind(st.cfg.cluster.mls_deadline.as_secs_f64())
    .bind(by)
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

// ---- status messages (MLS) ------------------------------------------------------------------------------------------

/// Our status messages that should have reached the sender's access point by now: all, those to an access point, or that
/// about a document.
async fn unsent_mls(st: &AppState, of: Option<&str>) -> Result<Vec<Value>, String> {
    sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (
           SELECT d.id AS document, d.peer_ap AS access_point, d.sbdh_instance_id AS sbdh_id, d.mls_instance_id AS mls_id, j.attempts, ",
        utc!("j.first_attempt_at"),
        " AS first_attempt, ",
        utc!("CASE WHEN j.done_at IS NULL THEN j.run_at END"),
        " AS next_attempt, ",
        utc!("j.done_at"),
        " AS given_up, j.last_error AS reason
             FROM documents d
             LEFT JOIN LATERAL (SELECT * FROM ",
        all_jobs!(),
        " a WHERE a.kind = 'mls' AND a.ref_id = d.id ORDER BY a.id DESC LIMIT 1) j ON true
            WHERE d.direction = 'inbound' AND d.mls_required AND d.mls_sent_at IS NULL AND NOT d.sandbox
              AND d.created_at < now() - make_interval(secs => $1)
              AND ($2::text IS NULL OR d.peer_ap = $2 OR d.id::text = lower($2))
            ORDER BY d.peer_ap, d.created_at) t"
    ))
    .bind(st.cfg.cluster.mls_deadline.as_secs_f64())
    .bind(of)
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

/// The documents whose status messages are meant: one, or those from an access point.
async fn chosen_mls(st: &AppState, of: &str) -> Result<Vec<Uuid>, String> {
    let rows = unsent_mls(st, Some(of)).await?;
    let ids: Vec<Uuid> = rows.iter().filter_map(|r| r["document"].as_str()?.parse().ok()).collect();
    match ids.is_empty() {
        true => Err(format!("no status message about or to {of} is overdue (mls-list)")),
        false => Ok(ids),
    }
}

/// Whose document it is.
async fn client_of(conn: &mut pipeline::Conn, document: Uuid) -> Result<Option<Uuid>, String> {
    let client = sqlx::query_scalar("SELECT client_id FROM documents WHERE id = $1").bind(document);
    client.fetch_optional(conn).await.map_err(text)
}

/// Now, whatever its next attempt was; also one that its access point has refused. Not one that has arrived, or that
/// somebody has ended, since they were chosen.
async fn mls_send(st: &AppState, of: &str, actor: &str) -> Result<Vec<Uuid>, String> {
    let mut queued = vec![];
    for id in chosen_mls(st, of).await? {
        let mut tx = st.db.begin().await.map_err(text)?;
        // The job before its document, as the workers lock them.
        let now = concat!("UPDATE jobs SET run_at = now() WHERE kind = 'mls' AND ref_id = $1 AND ", open_job!());
        let open = sqlx::query(now).bind(id).execute(&mut *tx).await.map_err(text)?.rows_affected() > 0;
        let wanted = "SELECT 1 FROM documents WHERE id = $1 AND mls_required AND mls_sent_at IS NULL FOR UPDATE";
        if sqlx::query(wanted).bind(id).fetch_optional(&mut *tx).await.map_err(text)?.is_none() {
            continue;
        }
        if !open {
            pipeline::enqueue_in(&mut tx, JOB_MLS, id, 0).await.map_err(text)?;
            let note = "status message (MLS) queued again by the operator";
            pipeline::record_event_in(&mut tx, st, id, "note", Some(note)).await.map_err(text)?;
        }
        let client = client_of(&mut tx, id).await?;
        commit(st, tx, actor, client, "mls.send", &id.to_string(), json!({ "given": of })).await?;
        queued.push(id);
    }
    Ok(queued)
}

/// Never: the access point is gone for good, or does not want the message (Service Provider Operational Guideline on MLS
/// 1.0.0, 5.5). That it was due stays with the document (`levels`). Its job is deleted: with an error it would count as
/// given up. Not one that has arrived, and whose receipt its job is about to record; nor one that a worker is sending
/// (the second list): without its job nobody would record that it arrived.
async fn mls_end(st: &AppState, of: &str, reason: &str, actor: &str) -> Result<(Vec<Uuid>, Vec<Uuid>), String> {
    let (mut ended, mut being_sent) = (vec![], vec![]);
    for id in chosen_mls(st, of).await? {
        let mut tx = st.db.begin().await.map_err(text)?;
        // The job before its document, as the workers lock them; and until it is deleted none of them takes it.
        let job = concat!(
            "SELECT id, coalesce(locked_until > now(), false) FROM jobs WHERE kind = 'mls' AND ref_id = $1 AND ",
            open_job!(),
            " FOR UPDATE"
        );
        let job: Option<(i64, bool)> = sqlx::query_as(job).bind(id).fetch_optional(&mut *tx).await.map_err(text)?;
        if let Some((job, taken)) = job {
            if taken {
                being_sent.push(id);
                continue;
            }
            sqlx::query("DELETE FROM jobs WHERE id = $1").bind(job).execute(&mut *tx).await.map_err(text)?;
        }
        let open = "UPDATE documents SET mls_required = false, mls_ended_at = now()
                     WHERE id = $1 AND mls_required AND mls_sent_at IS NULL
                       AND NOT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = $1 AND transmission LIKE 'mls-%')";
        if sqlx::query(open).bind(id).execute(&mut *tx).await.map_err(text)?.rows_affected() == 0 {
            continue;
        }
        let note = format!("status message (MLS) ended by the operator: {reason}");
        pipeline::record_event_in(&mut tx, st, id, "note", Some(&note)).await.map_err(text)?;
        let client = client_of(&mut tx, id).await?;
        commit(st, tx, actor, client, "mls.end", &id.to_string(), json!({ "given": of, "reason": reason })).await?;
        ended.push(id);
    }
    Ok((ended, being_sent))
}

// ---- clients and participants ---------------------------------------------------------------------------------------

async fn clients(st: &AppState, one: Option<Uuid>) -> Result<Vec<Value>, String> {
    sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (
           SELECT c.id AS client, c.name, CASE WHEN c.sandbox THEN 'sandbox' ELSE 'production' END AS account,
                  CASE WHEN c.operator_suspended THEN 'suspended by the operator' WHEN c.disabled THEN 'suspended by its partner' ELSE 'active' END AS status,
                  t.name AS partner, c.partner_id, substring(c.webhook_url FROM '^[a-z]+://[^/?#]+') AS webhook,
                  (SELECT count(*) FROM participants p WHERE p.client_id = c.id AND p.status = 'registered') AS registered, ",
        utc!("c.created_at"),
        " AS created
             FROM clients c LEFT JOIN partners t ON t.id = c.partner_id
            WHERE $1::uuid IS NULL OR c.id = $1 ORDER BY c.created_at, c.id) t"
    ))
    .bind(one)
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

/// A client with its keys (never a secret: nor the path of its webhook, which may hold one), its participants, and what became
/// of its documents of the last 30 days.
async fn client_with_all(st: &AppState, id: Uuid) -> Result<Value, String> {
    let mut client = clients(st, Some(id)).await?.pop().ok_or("no client with this id")?;
    let keys: Vec<Value> = sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (SELECT id AS key, label, scopes, ",
        utc!("created_at"),
        " AS created, ",
        utc!("last_used_at"),
        " AS last_used, ",
        utc!("revoked_at"),
        " AS revoked FROM api_keys WHERE client_id = $1 ORDER BY created_at, id) t"
    ))
    .bind(id)
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    let documents: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(t) FROM (SELECT count(*) AS documents, direction, state, fta_state FROM documents
                                   WHERE client_id = $1 AND created_at > now() - interval '30 days'
                                   GROUP BY 2, 3, 4 ORDER BY 2 DESC, 1 DESC) t",
    )
    .bind(id)
    .fetch_all(&st.db)
    .await
    .map_err(text)?;
    client["keys"] = keys.into();
    client["participants"] = participants(st, Some(id), None, false).await?.into();
    client["documents_of_the_last_30_days"] = documents.into();
    Ok(client)
}

fn client_text(c: &Value) -> String {
    [
        fields(c, "client name account status partner partner_id webhook created"),
        section(c, "keys", "key label created last_used revoked scopes"),
        section(c, "participants", "participant identifier name status detail"),
        section(c, "documents_of_the_last_30_days", "documents direction state fta_state"),
    ]
    .join("\n\n")
}

/// Those with this status (none given: all that are not removed, for the Peppol Directory either), of this client, not
/// in the SML's DNS.
async fn participants(
    st: &AppState,
    client: Option<Uuid>,
    status: Option<&str>,
    unpublished: bool,
) -> Result<Vec<Value>, String> {
    const STATUSES: [&str; 8] =
        ["unverified", "pending", "registered", "failed", "deleting", "delete_failed", "deleted", "sandbox"];
    if status.is_some_and(|s| !STATUSES.contains(&s)) {
        return Err(format!("a participant's status is one of {}", STATUSES.join(", ")));
    }
    sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (
           SELECT p.id AS participant, p.value AS identifier, p.name, c.name AS client, c.id AS client_id, p.country, p.specifications, p.directory, ",
        untold!(),
        " AS untold, p.status, CASE WHEN p.unpublished AND p.status = 'registered' THEN 'the SML''s DNS does not name our SMP for it'
                                 ELSE coalesce((SELECT last_error FROM jobs WHERE ref_id = p.id AND done_at IS NULL AND p.status IN ('pending', 'deleting')
                                                    AND kind = CASE p.status WHEN 'pending' THEN 'smp_register' ELSE 'smp_delete' END),
                                               nullif(concat_ws('; ', p.removed_why, p.status_detail), '')) END AS detail, ",
        utc!("p.created_at"),
        " AS created
             FROM participants p JOIN clients c ON c.id = p.client_id
            WHERE ($1::uuid IS NULL OR p.client_id = $1) AND CASE WHEN $2::text IS NULL THEN p.status <> 'deleted' OR ",
        untold!(),
        " IS NOT NULL ELSE p.status = $2 END
              AND (NOT $3 OR p.unpublished AND p.status = 'registered')
            ORDER BY p.value, p.created_at) t"
    ))
    .bind(client)
    .bind(status)
    .bind(unpublished)
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

/// Takes a participant off the network, whatever its client's keys may do.
async fn participant_remove(st: &AppState, id: Uuid, reason: &str, actor: &str) -> Result<Value, String> {
    let mut tx = st.db.begin().await.map_err(text)?;
    let removed = crate::api::remove_participant_in(&mut tx, None, id).await.map_err(text)?;
    let (client, value, answer) = removed.ok_or("no participant with this id, or its removal is under way already")?;
    // (Beside `status_detail`, in which the worker writes how it goes.)
    sqlx::query("UPDATE participants SET removed_why = $2, status_detail = NULL WHERE id = $1")
        .bind(id)
        .bind(format!("removed by the operator: {reason}"))
        .execute(&mut *tx)
        .await
        .map_err(text)?;
    let detail = json!({ "identifier": value, "reason": reason });
    commit(st, tx, actor, Some(client), "participant.remove", &id.to_string(), detail).await?;
    let leaving = moving(st, &["deleting"]).await.map_err(text)?;
    let last_day = leaving.iter().find(|p| p.id == id).and_then(|p| p.last_day(st));
    let status = if answer == axum::http::StatusCode::NO_CONTENT { "deleted" } else { "deleting" };
    Ok(
        json!({ "participant": id, "identifier": value, "status": status, "last_day": last_day.map(|day| day.to_string()) }),
    )
}

/// Tells the Peppol Directory what it has not heard yet, whatever became of the job that was to tell it; of `all` that
/// it has, once more.
async fn directory_retry(st: &AppState, all: bool, actor: &str) -> Result<Vec<Uuid>, String> {
    if !directory::is_on(&st.cfg) {
        return Err(
            "nobody tells the Peppol Directory anything here: DIRECTORY_API_URL is off, or SML_SMP_ID not set".into()
        );
    }
    let mut tx = st.db.begin().await.map_err(text)?;
    let again =
        "UPDATE participants SET in_directory = NULL WHERE $1 AND in_directory AND directory AND status = 'registered'";
    sqlx::query(again).bind(all).execute(&mut *tx).await.map_err(text)?;
    let untold: Vec<Uuid> =
        sqlx::query_scalar(concat!("SELECT p.id FROM participants p WHERE ", untold!(), " IS NOT NULL"))
            .fetch_all(&mut *tx)
            .await
            .map_err(text)?;
    for id in &untold {
        pipeline::tell_directory_in(&mut tx, *id).await.map_err(text)?;
    }
    commit(st, tx, actor, None, "directory.retry", "", json!({ "participants": untold.len(), "all": all })).await?;
    Ok(untold)
}

// ---- the monthly Peppol reports -------------------------------------------------------------------------------------

/// The newest first, each with the last job that was to send it.
async fn peppol_reports(st: &AppState) -> Result<Vec<Value>, String> {
    sqlx::query_scalar(concat!(
        "SELECT to_jsonb(t) FROM (
           SELECT r.period, r.receiver, ",
        utc!("r.tsr_sent_at"),
        " AS tsr_sent, ",
        utc!("r.eusr_sent_at"),
        " AS eusr_sent, ",
        utc!("r.sent_at"),
        " AS sent, j.attempts, ",
        utc!("CASE WHEN j.done_at IS NULL THEN j.run_at END"),
        " AS next_attempt, j.last_error AS reason,
                  r.sent_at IS NULL AND r.period >= to_char(now() - interval '12 months', 'YYYY-MM')
                    AND (j.id IS NULL OR j.done_at IS NOT NULL OR r.created_at < now() - interval '1 day') AS needs_somebody
             FROM peppol_reports r
             LEFT JOIN LATERAL (SELECT * FROM ",
        all_jobs!(),
        " a WHERE a.kind = 'peppol_report' AND a.ref_id = r.id ORDER BY a.id DESC LIMIT 1) j ON true
            ORDER BY r.period DESC) t"
    ))
    .fetch_all(&st.db)
    .await
    .map_err(text)
}

async fn resend_report(st: &AppState, period: &str, actor: &str) -> Result<(), String> {
    let mut tx = st.db.begin().await.map_err(text)?;
    // The job before its report, as the workers lock them.
    let due = sqlx::query(
        "UPDATE jobs SET run_at = now() WHERE kind = 'peppol_report' AND done_at IS NULL
            AND ref_id = (SELECT id FROM peppol_reports WHERE period = $1)",
    )
    .bind(period)
    .execute(&mut *tx)
    .await
    .map_err(text)?;
    let sent: Option<Option<OffsetDateTime>> =
        sqlx::query_scalar("SELECT sent_at FROM peppol_reports WHERE period = $1 FOR UPDATE")
            .bind(period)
            .fetch_optional(&mut *tx)
            .await
            .map_err(text)?;
    match sent {
        None => return Err(format!("there is no report for {period} (a month as YYYY-MM: peppol-reports lists them)")),
        Some(Some(at)) => {
            return Err(format!("OpenPeppol has had the reports for {period} since {}", crate::rfc3339(at)));
        }
        Some(None) => {}
    }
    if due.rows_affected() == 0 {
        let receiver = &st.cfg.peppol_reporting_receiver;
        peppol_reporting::queue_unsent_in(&mut tx, receiver, Some(period)).await.map_err(text)?;
    }
    commit(st, tx, actor, None, "peppol_report.resend", period, json!({})).await
}
