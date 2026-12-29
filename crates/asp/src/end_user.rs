//! The end user behind a participant: who the company is, who speaks and signs for it, what it agreed to, and the
//! operator's checks of all that, for an authority that asks. OpenPeppol's Internal Regulations Part II 5.0.0, §3.3.1,
//! list what a service provider has to know of everybody it serves, and have it checked when somebody is taken on,
//! when it changes and once a year; the Service Provider Agreement 4.0.2, clause 9.2, asks for the contract and for
//! evidence of both.
//!
//! The client, its partner or the operator gives the record; only the operator checks it (`participant-verify`,
//! `participant-checked`). In production nobody is published before the record is complete and checked. Every version
//! and every check stays in `end_user_history`, sealed: the last version is the record.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::config::Stage;
use crate::error::{ApiError, ApiResult};

/// Each item is given whole or not at all. The numbers are those of the regulation; its items 4 and 5, what somebody
/// receives and all of its identifiers, are the participants themselves.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndUser {
    /// 1: its identifier in the country where it is based, and of what kind.
    legal_id: Option<LegalId>,
    /// 2: its name there.
    legal_name: Option<String>,
    /// 3: at least the country, and the territory where there are any.
    address: Option<Address>,
    /// 6: enough to reach somebody.
    contact: Option<Contact>,
    /// 7: what shows that the company itself gave all this.
    proof_of_ownership: Option<String>,
    /// Who signed for the company, and what shows that they may (authority requirements of Finland §2 and Norway §1).
    signatory: Option<Signatory>,
    /// 8: who stands between the company and us; nobody: an empty list.
    intermediaries: Option<Vec<Intermediary>>,
    /// To being registered on the network (authority requirements of the UAE, Singapore and Oman, §1).
    consent: Option<Consent>,
    /// Of the contract, with us or with an intermediary (Service Provider Agreement, clause 9.2).
    agreement_date: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegalId {
    /// "company registration number", "VAT number", …
    #[serde(rename = "type")]
    kind: String,
    value: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Address {
    text: Option<String>,
    territory: Option<String>,
    country: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contact {
    name: String,
    email: Option<String>,
    phone: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signatory {
    name: String,
    authority: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intermediary {
    legal_id: LegalId,
    legal_name: String,
    territory: Option<String>,
    country: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Consent {
    /// Which text was agreed to: its name and version, or where it is kept.
    text: String,
    given_on: String,
    given_by: String,
}

/// Every item of a complete record, and what the evidence calls it (with the regulation's number).
const ITEMS: [(&str, &str); 9] = [
    ("legal_id", "1. Legal identifier"),
    ("legal_name", "2. Legal name"),
    ("address", "3. Legal address"),
    ("contact", "6. Contact"),
    ("proof_of_ownership", "7. Proof of ownership"),
    ("signatory", "   Signatory"),
    ("intermediaries", "8. Intermediaries"),
    ("consent", "   Consent"),
    ("agreement_date", "   Agreement date"),
];

const MAX_TEXT: usize = 1000;
const MAX_INTERMEDIARIES: usize = 10;
/// Versions of one record in 24 hours by keys: each is a row that stays.
const MAX_CHANGES: i64 = 100;
/// The last entries of a history that one answer holds (`end-user-evidence` has them all).
const MAX_ANSWERED: i64 = 100;

/// Taken on by the operator and not gone yet. (One whose registration failed is registered again, or removed. One that
/// is being removed receives as long as a national SMP names us for it, and that may be weeks.)
const TAKEN_ON: &str = "p.status IN ('pending', 'registered', 'failed', 'deleting', 'delete_failed')";

fn names() -> Vec<&'static str> {
    ITEMS.iter().map(|(name, _)| *name).collect()
}

fn missing(items: &[String]) -> Vec<&'static str> {
    names().into_iter().filter(|name| !items.iter().any(|i| i == name)).collect()
}

/// What an answer says of a participant's record without showing it.
pub(crate) fn status(items: &[String], checked: Option<OffsetDateTime>, due: Option<OffsetDateTime>) -> Value {
    let at = |t: Option<OffsetDateTime>| t.map(crate::rfc3339);
    json!({ "missing": missing(items), "checked_at": at(checked), "check_due": at(due) })
}

/// Trims every text and drops what was given as null; an error names the place.
fn clean(v: &mut Value, at: &str) -> ApiResult<()> {
    match v {
        Value::Object(m) => {
            m.retain(|_, v| !v.is_null());
            m.iter_mut().try_for_each(|(k, v)| clean(v, &format!("{at}.{k}")))
        }
        Value::Array(a) => a.iter_mut().enumerate().try_for_each(|(i, v)| clean(v, &format!("{at}[{i}]"))),
        Value::String(s) => {
            *s = crate::partner::text(s, at, MAX_TEXT)?;
            let must = |what: &str| Err(ApiError::bad_request(format!("{at} must be {what}")));
            match at.rsplit('.').next() {
                Some("country") => {
                    s.make_ascii_uppercase();
                    if !crate::pint::codes::iso_country(s) {
                        return must("an ISO 3166-1 alpha-2 code");
                    }
                }
                Some("given_on" | "agreement_date") => {
                    // (It is tomorrow already in some places.)
                    let latest = OffsetDateTime::now_utc() + time::Duration::DAY;
                    if !crate::archive::date(s).is_ok_and(|day| day <= latest) {
                        return must("a day, YYYY-MM-DD, not in the future");
                    }
                }
                Some("email") if !s.contains('@') => return must("an e-mail address"),
                _ => {}
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

impl EndUser {
    /// The items given, as they are stored, for a participant of `country`.
    fn items(&self, country: &str, partner: bool) -> ApiResult<Map<String, Value>> {
        let mut v = json!(self);
        clean(&mut v, "end_user")?;
        let Value::Object(items) = v else { return Err(ApiError::internal("an end user is an object")) };
        if let Some(c) = items.get("contact") {
            let given = ["email", "phone"].iter().filter(|k| c.get(**k).is_some()).count();
            // A-NZ Peppol Framework Guidance Note 10, 3.vi: a confirmed e-mail address and a phone number.
            if given == 0 || given < 2 && matches!(country, "AU" | "NZ") {
                return Err(ApiError::bad_request(
                    "end_user.contact needs an email or a phone, in Australia and New Zealand both",
                ));
            }
        }
        match items.get("intermediaries").and_then(Value::as_array).map(Vec::len) {
            Some(n) if n > MAX_INTERMEDIARIES => {
                Err(ApiError::bad_request(format!("end_user.intermediaries are at most {MAX_INTERMEDIARIES}")))
            }
            Some(0) if partner => {
                Err(ApiError::bad_request("end_user.intermediaries: a partner's client has at least one, the partner"))
            }
            _ => Ok(items),
        }
    }
}

// ---- the history ----------------------------------------------------------------------------------------------------

struct Entry {
    /// Of a version of the record, the number by which a check names it.
    n: i64,
    at: OffsetDateTime,
    actor: String,
    event: String,
    content: Map<String, Value>,
}

fn context(participant: Uuid, id: Uuid) -> String {
    format!("participant:{participant}:end_user:{id}")
}

async fn add_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    participant: Uuid,
    actor: &str,
    event: &str,
    content: Value,
) -> Result<(), sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO end_user_history (id, participant_id, actor, event, content) VALUES ($1, $2, $3, $4, $5)")
        .bind(id)
        .bind(participant)
        .bind(actor)
        .bind(event)
        .bind(st.vault.seal(&context(participant, id), content.to_string().as_bytes()))
        .execute(conn)
        .await?;
    Ok(())
}

/// What happened to a participant's record, oldest first: its `last` so many entries (None: all), of one kind or both.
async fn history(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    participant: Uuid,
    event: Option<&str>,
    last: Option<i64>,
) -> Result<Vec<Entry>, sqlx::Error> {
    let rows: Vec<(Uuid, i64, OffsetDateTime, String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT id, n, at, actor, event, content FROM end_user_history
          WHERE participant_id = $1 AND ($2::text IS NULL OR event = $2) ORDER BY n DESC LIMIT $3",
    )
    .bind(participant)
    .bind(event)
    .bind(last)
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .rev()
        .map(|(id, n, at, actor, event, sealed)| {
            // Never an empty record in place of one that cannot be read.
            let plain =
                st.vault.open(&context(participant, id), &sealed).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
            let content = serde_json::from_slice(&plain).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
            Ok(Entry { n, at, actor, event, content })
        })
        .collect()
}

fn record(history: &[Entry]) -> Map<String, Value> {
    history.iter().rfind(|e| e.event == "record").map(|e| e.content.clone()).unwrap_or_default()
}

/// Begins a transaction that only reads, and all of it as it was at one moment: a record with the check of that
/// version.
const ONE_MOMENT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Completes or changes the record of a participant, for a key of `client` or its partner's (None: the operator does
/// it): each item given takes the place of the stored one. What had been checked is due for a check again; the
/// participant stays on the network meanwhile.
pub(crate) async fn change_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    participant: Uuid,
    client: Option<Uuid>,
    given: &EndUser,
    actor: &str,
) -> ApiResult<()> {
    let row: Option<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT p.client_id, p.country, c.partner_id FROM participants p JOIN clients c ON c.id = p.client_id
          WHERE p.id = $1 AND ($2::uuid IS NULL OR p.client_id = $2) AND p.status <> 'deleted'
            FOR NO KEY UPDATE OF p",
    )
    .bind(participant)
    .bind(client)
    .fetch_optional(&mut *conn)
    .await?;
    let (account, country, partner) = row.ok_or_else(ApiError::not_found)?;
    let given = given.items(&country, partner.is_some())?;
    // (Statements of their own: they see what somebody who held the lock before has stored.)
    let before = record(&history(conn, st, participant, Some("record"), Some(1)).await?);
    let changed: Vec<String> =
        given.iter().filter(|(k, v)| before.get(*k) != Some(*v)).map(|(k, _)| k.clone()).collect();
    if changed.is_empty() {
        return Ok(());
    }
    let today: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM end_user_history WHERE participant_id = $1 AND at > now() - interval '1 day'",
    )
    .bind(participant)
    .fetch_one(&mut *conn)
    .await?;
    if client.is_some() && today >= MAX_CHANGES {
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!("this record was changed {MAX_CHANGES} times in the last 24 hours; retry later"),
        ));
    }
    let mut now = before;
    now.extend(given);
    let items: Vec<&String> = now.keys().collect();
    // A deadline that the operator gave those nobody has checked yet stands. (`updated_at` is the status's:
    // `sml::check`.)
    sqlx::query(
        "UPDATE participants SET end_user_items = $2,
                check_due = CASE WHEN checked_at IS NULL THEN check_due ELSE now() END WHERE id = $1",
    )
    .bind(participant)
    .bind(items)
    .execute(&mut *conn)
    .await?;
    add_in(conn, st, participant, actor, "record", Value::Object(now)).await?;
    // (The names of the items: what they say is sealed.)
    let detail = json!({ "changed": changed });
    crate::partner::audit(conn, actor, partner, Some(account), "end_user.change", &participant.to_string(), detail)
        .await?;
    Ok(())
}

/// A participant's record as its client reads it, with who changed it and what it was checked against.
pub(crate) async fn view(st: &AppState, client: Uuid, participant: Uuid) -> ApiResult<Value> {
    let mut tx = st.db.begin_with(ONE_MOMENT).await?;
    let row: Option<(Vec<String>, Option<OffsetDateTime>, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT end_user_items, checked_at, check_due FROM participants WHERE id = $1 AND client_id = $2",
    )
    .bind(participant)
    .bind(client)
    .fetch_optional(&mut *tx)
    .await?;
    let (items, checked, due) = row.ok_or_else(ApiError::not_found)?;
    let mut v = status(&items, checked, due);
    // (On its own: the last version may be older than all of those entries.)
    v["record"] = record(&history(&mut tx, st, participant, Some("record"), Some(1)).await?).into();
    v["history"] = history(&mut tx, st, participant, None, Some(MAX_ANSWERED))
        .await?
        .into_iter()
        .map(|e| {
            let by = match e.actor.split(':').next() {
                Some("key") => "client",
                Some("partner_key") => "partner",
                // Not who of the operator's people it was.
                _ => "operator",
            };
            let mut entry = json!({ "at": crate::rfc3339(e.at), "by": by, "event": e.event });
            match e.event.as_str() {
                "record" => entry["record"] = e.content.into(),
                _ => entry["against"] = e.content.get("against").cloned().unwrap_or_default(),
            }
            entry
        })
        .collect();
    Ok(v)
}

// ---- the operator's checks ------------------------------------------------------------------------------------------

/// Who checks a record, as the audit log names them (`cli::actor`), against what, and which version of it they have
/// looked at.
pub struct Check {
    pub actor: String,
    pub against: Option<String>,
    pub record: Option<i64>,
}

impl Default for Check {
    fn default() -> Check {
        Check { actor: "operator".into(), against: None, record: None }
    }
}

impl Check {
    /// `--against <register or document>` and `--record <n>`, of a command that records a check.
    pub fn from_args(args: &[String], actor: &str) -> Result<Check, String> {
        let mut check = Check { actor: actor.into(), ..Default::default() };
        for option in args.chunks(2) {
            match (option[0].as_str(), option.get(1)) {
                (name @ "--against", Some(given)) => {
                    check.against = Some(crate::partner::text(given, name, 300).map_err(|e| e.message)?);
                }
                ("--record", Some(given)) => {
                    check.record =
                        Some(given.parse().map_err(|_| "--record is the number of a version of the record")?);
                }
                (name @ ("--against" | "--record"), None) => return Err(format!("{name} needs a value")),
                (name, _) => return Err(format!("{name:?} is no option of this command")),
            }
        }
        Ok(check)
    }
}

/// Records the operator's check of a participant, in the transaction that has its row locked; says what was recorded.
/// In production the record has to be complete, and the check has to name what it was made against and which version of
/// the record: its client may have changed it since somebody looked. Without that only a participant goes on whose last
/// check still stands: a registration that failed is repeated so.
pub(crate) async fn check_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    participant: Uuid,
    check: &Check,
) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let (items, stands, record): (Vec<String>, bool, Option<i64>) = sqlx::query_as(
        "SELECT end_user_items, checked_at IS NOT NULL AND check_due > now(),
                (SELECT max(n) FROM end_user_history WHERE participant_id = $1 AND event = 'record')
           FROM participants WHERE id = $1",
    )
    .bind(participant)
    .fetch_one(&mut *conn)
    .await
    .map_err(e)?;
    let missing = missing(&items);
    let production = st.cfg.stage == Stage::Production;
    if production && !missing.is_empty() {
        return Err(format!(
            "the end user's record lacks {}: its client or partner completes it (PATCH …/end-user), or you do \
             (end-user-set)",
            missing.join(", ")
        ));
    }
    if let Some(n) = check.record.filter(|n| record != Some(*n)) {
        return Err(format!("the end user's record is another version than {n} now: look at it (end-user-evidence)"));
    }
    let Some(against) = &check.against else {
        return match production && !stands {
            true => Err("say what the end user's record was checked against: --against <register or document>".into()),
            false => Ok(String::new()),
        };
    };
    if production && check.record.is_none() {
        return Err("say which version of the end user's record was checked: --record <n>, the number that \
                    end-user-evidence prints with it"
            .into());
    }
    add_in(conn, st, participant, &check.actor, "check", json!({ "against": against })).await.map_err(e)?;
    let (client, partner, due, version): (Uuid, Option<Uuid>, OffsetDateTime, Option<OffsetDateTime>) = sqlx::query_as(
        "UPDATE participants p SET checked_at = now(), check_due = now() + interval '1 year'
           FROM clients c WHERE p.id = $1 AND c.id = p.client_id
         RETURNING c.id, c.partner_id, p.check_due,
                   (SELECT at FROM end_user_history WHERE participant_id = $1 AND event = 'record'
                     ORDER BY n DESC LIMIT 1)",
    )
    .bind(participant)
    .fetch_one(&mut *conn)
    .await
    .map_err(e)?;
    let due = crate::rfc3339(due);
    let (actor, target) = (&check.actor, participant.to_string());
    crate::partner::audit(conn, actor, partner, Some(client), "end_user.check", &target, json!({ "due": due }))
        .await
        .map_err(e)?;
    let version = version.map_or("no record".into(), |at| format!("the record of {}", crate::rfc3339(at)));
    Ok(format!("{version} checked against {against}, again by {due}"))
}

/// Of the participants taken on, how many have an incomplete record and how many are due for a check (never checked,
/// changed since, or a year ago). None outside production, where nobody has to be known.
pub(crate) async fn to_do(st: &AppState) -> Result<(i64, i64), sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FILTER (WHERE NOT p.end_user_items @> $1),
                count(*) FILTER (WHERE coalesce(p.check_due <= now(), true))
           FROM participants p WHERE {TAKEN_ON} AND $2"
    )))
    .bind(names())
    .bind(st.cfg.stage == Stage::Production)
    .fetch_one(&st.db)
    .await
}

/// Deletes what is known of end users whose participant was removed longer ago than documents are kept.
pub(crate) async fn purge(st: &AppState) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH gone AS (SELECT id FROM participants
                        WHERE status = 'deleted' AND updated_at < now() - make_interval(days => $1)),
              history AS (DELETE FROM end_user_history WHERE participant_id IN (SELECT id FROM gone))
         UPDATE participants SET end_user_items = '{}', evidence = NULL
          WHERE id IN (SELECT id FROM gone) AND (end_user_items <> '{}' OR evidence IS NOT NULL)",
    )
    .bind(366 * st.cfg.retention_years as i32)
    .execute(&st.db)
    .await?;
    Ok(())
}

/// Deletes what sandbox accounts tried out longer ago than their documents are kept (`sandbox::cleanup`).
pub(crate) async fn purge_sandbox(st: &AppState) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH old AS (DELETE FROM end_user_history h USING participants p JOIN clients c ON c.id = p.client_id
                       WHERE h.participant_id = p.id AND c.sandbox AND h.at < now() - make_interval(days => $1)
                      RETURNING h.participant_id)
         UPDATE participants p SET end_user_items = '{}'
          WHERE id IN (SELECT participant_id FROM old)
            AND NOT EXISTS (SELECT 1 FROM end_user_history h
                             WHERE h.participant_id = p.id AND h.at >= now() - make_interval(days => $1))",
    )
    .bind(st.cfg.cluster.sandbox_retention_days as i32)
    .execute(&st.db)
    .await?;
    Ok(())
}

// ---- the operator's commands ----------------------------------------------------------------------------------------

pub const CLI_COMMANDS: [&str; 5] =
    ["participant-checked", "end-user-set", "end-user-evidence", "end-users-due", "end-users-deadline"];

fn id(s: &str) -> Result<Uuid, String> {
    Uuid::parse_str(s).map_err(|_| "participant id is a UUID".into())
}

/// Runs one of [`CLI_COMMANDS`] for `actor`; Ok is what to print.
pub async fn cli(st: &AppState, cmd: &str, args: &[String], actor: &str) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    // Before the transaction: somebody may be typing it, and the database ends one that says nothing for two leases.
    let given: EndUser = match (cmd, args) {
        ("end-user-set", [_, path]) => {
            let file = crate::cli::input(path).and_then(std::io::read_to_string).map_err(|e| format!("{path}: {e}"))?;
            serde_json::from_str(&file).map_err(|e| format!("{path}: {e}"))?
        }
        _ => EndUser::default(),
    };
    let begin = if crate::cli::changes(cmd, args) { "BEGIN" } else { ONE_MOMENT };
    let mut tx = st.db.begin_with(begin).await.map_err(e)?;
    let out = match (cmd, args) {
        ("participant-checked", [participant, options @ ..]) => {
            let (participant, check) = (id(participant)?, Check::from_args(options, actor)?);
            if check.against.is_none() {
                return Err("say what it was checked against: --against <register or document>".into());
            }
            let locked = format!("SELECT p.id FROM participants p WHERE p.id = $1 AND {TAKEN_ON} FOR NO KEY UPDATE");
            let taken_on: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(locked))
                .bind(participant)
                .fetch_optional(&mut *tx)
                .await
                .map_err(e)?;
            taken_on.ok_or("no participant with this id was taken on (a claim is checked by participant-verify)")?;
            check_in(&mut tx, st, participant, &check).await?
        }
        ("end-user-set", [participant, _]) => {
            let participant = id(participant)?;
            let changed = change_in(&mut tx, st, participant, None, &given, actor).await;
            changed.map_err(|e| format!("{participant}: {}", e.message))?;
            let items: Vec<String> = sqlx::query_scalar("SELECT end_user_items FROM participants WHERE id = $1")
                .bind(participant)
                .fetch_one(&mut *tx)
                .await
                .map_err(e)?;
            lacks(None, &items)
        }
        ("end-user-evidence", [participant]) => evidence(&mut tx, st, id(participant)?).await?,
        ("end-users-due", []) => {
            let rows: Vec<(Uuid, String, String, Uuid, String, String, Option<OffsetDateTime>, bool, Vec<String>)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT p.id, p.value, p.name, c.id, c.name, p.status, p.check_due, p.checked_at IS NULL,
                            p.end_user_items
                       FROM participants p JOIN clients c ON c.id = p.client_id
                      WHERE {TAKEN_ON} AND (NOT p.end_user_items @> $1 OR p.checked_at IS NULL
                                            OR coalesce(p.check_due < now() + interval '30 days', true))
                      ORDER BY p.check_due NULLS FIRST, p.value"
                )))
                .bind(names())
                .fetch_all(&mut *tx)
                .await
                .map_err(e)?;
            rows.iter()
                .map(|(id, value, name, client, client_name, status, due, unchecked, items)| {
                    let due =
                        due.map_or("now".into(), crate::rfc3339) + if *unchecked { ", never checked" } else { "" };
                    let lacks = lacks(None, items);
                    format!(
                        "{id}\t{value}\t{name}\tclient {client} ({client_name})\t{status}\tcheck due {due}\t{lacks}"
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        ("end-users-deadline", [day]) => {
            let at = crate::archive::date(day).map_err(|_| "the deadline is a day, YYYY-MM-DD")?;
            if at > OffsetDateTime::now_utc() + time::Duration::days(366) {
                return Err("everybody has to be checked once a year: name a day within a year".into());
            }
            let sql = format!("UPDATE participants p SET check_due = $1 WHERE p.checked_at IS NULL AND {TAKEN_ON}");
            let n = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(at).execute(&mut *tx).await.map_err(e)?.rows_affected();
            let detail = json!({ "participants": n });
            crate::partner::audit(&mut tx, actor, None, None, "end_users.deadline", day, detail).await.map_err(e)?;
            format!("{n} participants that nobody has checked yet are due on {day}")
        }
        _ => return Err(crate::cli::usage()),
    };
    if crate::cli::changes(cmd, args) {
        crate::audit::commit(tx, st).await.map_err(e)?;
    }
    Ok(out)
}

/// What a record lacks, in the words of the operator's lists; `n`: the number of its version, for whoever is about to
/// check it.
pub(crate) fn lacks(n: Option<i64>, items: &[String]) -> String {
    let record = n.map_or("record".into(), |n| format!("record {n}"));
    let missing = missing(items);
    if missing.is_empty() { format!("{record} complete") } else { format!("{record} lacks {}", missing.join(", ")) }
}

/// A value of the record in one line.
fn words(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) if a.is_empty() => "none".into(),
        Value::Array(a) => a.iter().map(words).collect::<Vec<_>>().join("; "),
        Value::Object(m) => {
            let word = |(k, v): (&String, &Value)| match v {
                Value::Object(_) => format!("{k} ({})", words(v)),
                _ => format!("{k} {}", words(v)),
            };
            m.iter().map(word).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

/// Everything known of the end user behind a participant, for an authority.
async fn evidence(conn: &mut sqlx::PgConnection, st: &AppState, participant: Uuid) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let row: Option<(
        String,
        String,
        Vec<String>,
        Vec<String>,
        Option<OffsetDateTime>,
        Option<OffsetDateTime>,
        Uuid,
        String,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT p.value, p.status, p.specifications, p.end_user_items, p.checked_at, p.check_due, c.id, c.name, t.name
           FROM participants p JOIN clients c ON c.id = p.client_id LEFT JOIN partners t ON t.id = c.partner_id
          WHERE p.id = $1",
    )
    .bind(participant)
    .fetch_optional(&mut *conn)
    .await
    .map_err(e)?;
    let (value, status, specifications, items, checked, due, client, client_name, partner) =
        row.ok_or("no participant with this id")?;
    let identifiers: Vec<(String, String, String)> =
        sqlx::query_as("SELECT value, name, status FROM participants WHERE client_id = $1 ORDER BY created_at, id")
            .bind(client)
            .fetch_all(&mut *conn)
            .await
            .map_err(e)?;
    let history = history(conn, st, participant, None, None).await.map_err(e)?;
    let (record, n) = (record(&history), history.iter().rfind(|h| h.event == "record").map(|h| h.n));
    let mut out = vec![
        format!(
            "End user of {value} (participant {participant}, {status}), {}",
            crate::rfc3339(OffsetDateTime::now_utc())
        ),
        "By the items of OpenPeppol's Internal Regulations Part II 5.0.0, §3.3.1".into(),
        String::new(),
    ];
    for (name, title) in ITEMS {
        if name == "contact" {
            let types = crate::national_smp::types(&st.cfg, &specifications);
            // (Whether that one has self-billing is not kept: `national_smp::shown` lets it be missing.)
            let national = crate::national_smp::has(&value);
            let except = if national { " (receives self-billing only if the national SMP has it)" } else { "" };
            let does = match status.as_str() {
                "registered" => "Receives and sends",
                "unverified" | "pending" | "failed" => "Is to receive and send",
                "deleting" | "delete_failed" if national => "Sends no more, and receives until it has left",
                _ => "Neither receives nor sends any more, and was set up for",
            };
            out.push(format!("4. {does}{except}:"));
            out.extend(types.iter().map(|(doctype, _)| format!("     {}", doctype.uri())));
            out.push("5. Identifiers here, with the name behind each:".into());
            out.extend(identifiers.iter().map(|(value, name, status)| format!("     {value}  {name} ({status})")));
        }
        out.push(format!("{title}: {}", record.get(name).map_or("MISSING".into(), words)));
    }
    let when = |t: Option<OffsetDateTime>, never: &str| t.map_or(never.to_string(), crate::rfc3339);
    out.extend([
        String::new(),
        format!("Account: {client_name} ({client}){}", partner.map(|p| format!(", through {p}")).unwrap_or_default()),
        format!("Last check: {}; next: {}; {}", when(checked, "never"), when(due, "due now"), lacks(n, &items)),
        String::new(),
        "History:".into(),
    ]);
    out.extend(history.iter().map(|h| {
        format!("{}  {}  {}: {}", crate::rfc3339(h.at), h.actor, h.event, words(&Value::Object(h.content.clone())))
    }));
    Ok(out.join("\n"))
}
