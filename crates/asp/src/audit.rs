//! The audit log: who changed what, and whether anybody has touched the log since. [`crate::partner::audit`] writes an
//! entry in the transaction that makes the change, and [`commit`] ends that transaction: it gives the entry its place
//! in a chain, a MAC of the entry and of the one before it, with a key derived from ARCHIVE_KEYS, which the database
//! does not have. So `audit-verify` finds an entry that somebody with access to the database has changed, removed or
//! put in, and, told where the log had ended before, that its end was cut off (docs/OPERATIONS.md, "Who did what").

use futures_util::TryStreamExt;
use serde_json::{Value, json};
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::crypto::hex;
use crate::partner::audit;

/// Entries that one transaction seals at most: its own first (none writes as many), then those of nodes of the release
/// before.
const BATCH: i64 = 1000;
/// How long a change waits for the end of the chain. Whoever has it is about to commit, unless its host is gone: then
/// those who wait must not keep every connection of the pool, for one of which the others wait 10 s. PostgreSQL gives up,
/// not we, so that what this transaction has locked is free again.
const LOCK_WAIT: &str = "SET LOCAL lock_timeout = '5s'";
/// What is broken, `audit-verify` names so many times; it counts the rest.
const NAMED: usize = 50;
/// As what the purge seals the last entry that it has deleted.
const PURGED: &str = "audit log purged up to";

// ---- the chain ------------------------------------------------------------------------------------------------------

/// The end of the chain, and its beginning (`audit_head`).
#[derive(sqlx::FromRow)]
struct Head {
    after: i64,
    since: OffsetDateTime,
    n: i64,
    mac: Vec<u8>,
}

impl Head {
    /// What the first entry has for the one before it.
    fn beginning(&self) -> Vec<u8> {
        format!("{} {}", self.after, micros(self.since)).into_bytes()
    }
}

/// PostgreSQL's times are in microseconds.
fn micros(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1000) as i64
}

/// An entry, and whether another transaction than its own has sealed it.
#[derive(sqlx::FromRow)]
struct Entry {
    id: i64,
    at: OffsetDateTime,
    actor: String,
    partner_id: Option<Uuid>,
    client_id: Option<Uuid>,
    action: String,
    target: Option<String>,
    /// As PostgreSQL writes it.
    detail: Option<String>,
    late: bool,
}

impl Entry {
    /// Its MAC at the place `n`, with the key `key`, after the entry whose MAC is `before`. None: that key is not here.
    fn mac(&self, st: &AppState, key: &str, before: &[u8], n: i64) -> Option<[u8; 32]> {
        let Entry { id, at, actor, partner_id, client_id, action, target, detail, late } = self;
        let content = json!([n, late, id, micros(*at), actor, partner_id, client_id, action, target, detail]);
        st.vault.mac(key, "audit log", &[before, content.to_string().as_bytes()]).ok()
    }

    fn named(&self, n: Option<i64>) -> String {
        let place = n.map_or("no place in the chain".into(), |n| format!("entry {n}"));
        plain(&format!("{place} (id {}, {}, {} by {})", self.id, crate::rfc3339(self.at), self.action, self.actor))
    }
}

/// Text of the database as one line: somebody may have put in what would look like lines of ours.
fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Seals what this transaction has written, and what others have left without a seal; returns how much that was, and
/// the end of the chain. The last thing that a transaction does: it has the end of the chain locked until it commits,
/// and waits for nobody any more.
async fn seal_in(conn: &mut PgConnection, st: &AppState) -> Result<(i64, i64, Vec<u8>), sqlx::Error> {
    sqlx::query(LOCK_WAIT).execute(&mut *conn).await?;
    let head: Head =
        sqlx::query_as("SELECT after, since, n, mac FROM audit_head FOR UPDATE").fetch_one(&mut *conn).await?;
    // (A statement of its own: it sees what the holder before has committed. The trigger has written a chain row with
    // its entry, so `xmin` tells whose it is. The limit is inside: with statistics from a time when many were open,
    // PostgreSQL would else read the whole log here, while everybody waits.)
    let open: Vec<Entry> = sqlx::query_as(
        "SELECT a.id, a.at, a.actor, a.partner_id, a.client_id, a.action, a.target, a.detail::text AS detail, c.late
           FROM (SELECT entry, xmin <> pg_current_xact_id()::xid AS late FROM audit_chain WHERE n IS NULL
                  ORDER BY late, entry LIMIT $1) c JOIN audit_log a ON a.id = c.entry ORDER BY c.late, a.id",
    )
    .bind(BATCH)
    .fetch_all(&mut *conn)
    .await?;
    let key = st.vault.current_key_id();
    let mut mac = if head.n == 0 { head.beginning() } else { head.mac };
    let mut macs = Vec::with_capacity(open.len());
    for (entry, n) in open.iter().zip(head.n + 1..) {
        mac = entry.mac(st, key, &mac, n).expect("the current key").to_vec();
        macs.push(mac.clone());
    }
    let sealed = open.len() as i64;
    if sealed > 0 {
        sqlx::query(
            "WITH sealed AS (UPDATE audit_chain c SET n = $1 + s.i, key = $2, mac = s.mac, late = s.late
                               FROM unnest($3::bigint[], $4::bytea[], $5::boolean[])
                                    WITH ORDINALITY AS s (entry, mac, late, i)
                              WHERE c.entry = s.entry)
             UPDATE audit_head SET n = $1 + $6, mac = $7",
        )
        .bind(head.n)
        .bind(key)
        .bind(open.iter().map(|e| e.id).collect::<Vec<_>>())
        .bind(&macs)
        .bind(open.iter().map(|e| e.late).collect::<Vec<_>>())
        .bind(sealed)
        .bind(&mac)
        .execute(conn)
        .await?;
    }
    Ok((sealed, head.n + sealed, mac))
}

/// Commits a transaction that has written entries ([`crate::partner::audit`]), with their places in the chain.
pub async fn commit(mut tx: sqlx::Transaction<'_, sqlx::Postgres>, st: &AppState) -> Result<(), sqlx::Error> {
    seal_in(&mut tx, st).await?;
    tx.commit().await
}

/// An entry of its own, for what changes nothing in this database.
pub async fn record(
    st: &AppState,
    actor: &str,
    client: Option<Uuid>,
    action: &str,
    target: &str,
    detail: Value,
) -> Result<(), sqlx::Error> {
    let mut tx = st.db.begin().await?;
    audit(&mut tx, actor, None, client, action, target, detail).await?;
    commit(tx, st).await
}

/// Makes a change outside this database, or one of many transactions: with an entry before it, and one after it that
/// says how it ended.
pub async fn outside<T>(
    st: &AppState,
    actor: &str,
    client: Option<Uuid>,
    action: &str,
    target: &str,
    detail: Value,
    change: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let step = |step: &str, why: Option<&String>| {
        let mut detail = detail.clone();
        detail["step"] = json!(step);
        if let Some(why) = why {
            detail["why"] = why.chars().take(500).collect::<String>().into();
        }
        record(st, actor, client, action, target, detail)
    };
    step("begins", None).await.map_err(|e| format!("the audit log: {e}"))?;
    let done = change.await;
    let noted = match &done {
        Ok(_) => step("done", None).await,
        Err(why) => step("failed", Some(why)).await,
    };
    match noted {
        Err(e) if done.is_ok() => Err(format!("done, but the audit log does not say so: {e}")),
        _ => done,
    }
}

/// Seals what nodes of the release before have written since anybody wrote here, and puts the end of the chain into the
/// service's own log, where the database's administrators cannot change it. Hourly, by the leader.
pub(crate) async fn seal(st: &AppState) -> Result<(), sqlx::Error> {
    loop {
        let mut tx = st.db.begin().await?;
        let (sealed, n, mac) = seal_in(&mut tx, st).await?;
        tx.commit().await?;
        if sealed < BATCH {
            if n > 0 {
                tracing::info!(head = format!("{n}:{}", hex(&mac)), "the audit log ends here (audit-verify)");
            }
            return Ok(());
        }
    }
}

// ---- its check ------------------------------------------------------------------------------------------------------

/// A row of the chain with its entry.
#[derive(sqlx::FromRow)]
struct Sealed {
    n: i64,
    key: Option<String>,
    mac: Option<Vec<u8>>,
    removed: bool,
    #[sqlx(flatten)]
    entry: Entry,
}

/// What a walk along the chain has seen.
struct Walk {
    /// Entries before this one are gone after their time.
    first: i64,
    last: i64,
    mac: Vec<u8>,
    entries: i64,
    /// When the youngest was written.
    youngest: OffsetDateTime,
    found: Vec<String>,
    /// Those that another transaction than their own has sealed.
    late: Vec<String>,
}

/// Follows the chain from its beginning up to the place `to`. `known`: where the log had ended before; whoever has kept
/// that has seen which entries before it were sealed late.
async fn walk(
    conn: &mut PgConnection,
    st: &AppState,
    head: &Head,
    to: i64,
    known: Option<(i64, &str)>,
) -> Result<Walk, sqlx::Error> {
    // The purge has sealed up to where it went. (That its entry is in the chain would not do: somebody's trigger can add
    // one to a transaction of ours, and what he deletes would count as gone after its time.)
    let purges: Vec<Option<String>> =
        sqlx::query_scalar("SELECT detail->>'sealed' FROM audit_log WHERE action = 'audit.purge'")
            .fetch_all(&mut *conn)
            .await?;
    let said = |sealed: &String| {
        let last = st.vault.open_string(PURGED, &unhex(sealed)?).ok()?;
        let (n, mac) = last.split_once(':')?;
        Some((n.parse().ok()?, unhex(mac)?)).filter(|p: &(i64, _)| p.0 > 0)
    };
    let (gone, mut mac) = purges.iter().flatten().filter_map(said).max().unwrap_or_else(|| (0, head.beginning()));
    let (mut last, mut entries, mut youngest) = (gone, 0, OffsetDateTime::UNIX_EPOCH);
    let (mut found, mut late) = (vec![], vec![]);
    let mut rows = sqlx::query_as::<_, Sealed>(
        "SELECT c.n, c.key, c.mac, a.id IS NULL AS removed, c.entry AS id, coalesce(a.at, 'epoch') AS at,
                coalesce(a.actor, '') AS actor, a.partner_id, a.client_id, coalesce(a.action, '') AS action, a.target,
                a.detail::text AS detail, c.late
           FROM audit_chain c LEFT JOIN audit_log a ON a.id = c.entry WHERE c.n <= $1 ORDER BY c.n",
    )
    .bind(to)
    .fetch(conn);
    while let Some(row) = rows.try_next().await? {
        let (n, entry) = (row.n, &row.entry);
        let (key, sealed) = (row.key.unwrap_or_default(), row.mac.unwrap_or_default());
        if n <= last {
            found.push(format!("{} does not belong there: that part of the log is gone", entry.named(Some(n))));
            continue;
        }
        if n > last + 1 {
            let (from, to) = (last + 1, n - 1);
            found.push(format!("removed: entries {from} to {to}; without them entry {n} cannot be checked"));
        } else if row.removed {
            found.push(format!("removed: entry {n} (id {})", entry.id));
        } else {
            match entry.mac(st, &key, &mac, n) {
                Some(right) if right[..] == sealed[..] => {}
                Some(_) => found.push(format!("not as it was written: {}", entry.named(Some(n)))),
                None => found.push(format!("cannot be checked without the key {key:?} in ARCHIVE_KEYS: entry {n}")),
            }
        }
        if entry.late && known.is_none_or(|k| n > k.0) {
            late.push(entry.named(Some(n)));
        }
        if known.is_some_and(|k| n == k.0 && hex(&sealed) != k.1) {
            found.push(format!("entry {n} is not the one that was there: the log was written anew"));
        }
        (last, mac, youngest) = (n, sealed, youngest.max(entry.at));
        entries += 1;
    }
    Ok(Walk { first: gone + 1, last, mac, entries, youngest, found, late })
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    s.is_ascii()
        .then(|| s.as_bytes().chunks(2))?
        .map(|b| u8::from_str_radix(std::str::from_utf8(b).ok()?, 16).ok())
        .collect()
}

/// Whether every entry is there and as it was written: what to print, and how much of it somebody has to look at (0:
/// every one is). `known`: a head that this has printed before.
pub async fn verify(st: &AppState, known: Option<&str>) -> Result<(String, usize), String> {
    let e = |e: sqlx::Error| e.to_string();
    let known = known
        .map(|k| k.split_once(':').and_then(|(n, mac)| Some((n.parse().ok()?, mac))).ok_or("a head is <number>:<MAC>"))
        .transpose()?;
    // One picture of the log: the services go on writing into it.
    let mut tx = st.db.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.map_err(e)?;
    let head: Head =
        sqlx::query_as("SELECT after, since, n, mac FROM audit_head").fetch_one(&mut *tx).await.map_err(e)?;
    let walk = walk(&mut tx, st, &head, i64::MAX, known).await.map_err(e)?;
    let Walk { first, last, mac, entries, mut found, mut late, .. } = walk;
    let end = if head.n == 0 { head.beginning() } else { head.mac };
    if head.n > last {
        found.push(format!("the end was cut off: the log ends with entry {last}, there was an entry {}", head.n));
    } else if (head.n, &end) != (last, &mac) {
        found.push(format!("the log ends with entry {last}, and not as the service had left it (audit_head)"));
    }
    match known {
        Some((n, _)) if n > last.max(head.n) => {
            found.push(format!("the end was cut off: the log ends with entry {last}, there was an entry {n}"));
        }
        Some((n, _)) if n > 0 && n < first => {
            found.push(format!("entry {n} is gone after its time: compare with a head that is younger"));
        }
        _ => {}
    }
    // Those from before are the ones that the migration has found: none of them has a row in the chain, and once the
    // first entries of the chain are gone after their time, so are they.
    let from_before = if first == 1 { head.after } else { 0 };
    let outside: Vec<Entry> = sqlx::query_as(
        "SELECT a.id, a.at, a.actor, a.partner_id, a.client_id, a.action, a.target, a.detail::text AS detail,
                true AS late
           FROM audit_log a LEFT JOIN audit_chain c ON c.entry = a.id
          WHERE c.n IS NULL AND (a.id > $1 OR c.entry IS NOT NULL) ORDER BY a.id",
    )
    .bind(from_before)
    .fetch_all(&mut *tx)
    .await
    .map_err(e)?;
    late.extend(outside.iter().map(|entry| entry.named(None)));
    let before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log a
          WHERE id <= $1 AND NOT EXISTS (SELECT 1 FROM audit_chain c WHERE c.entry = a.id)",
    )
    .bind(from_before)
    .fetch_one(&mut *tx)
    .await
    .map_err(e)?;
    let mut said = vec![];
    if before > 0 {
        said.push(format!(
            "the chain begins at {}: nothing shows whether the {before} entries from before are as they were written",
            crate::rfc3339(head.since)
        ));
    }
    if first > 1 {
        said.push(format!("entries 1 to {} are gone after their time (RETENTION_YEARS)", first - 1));
    }
    let end = format!("head {last}:{}", hex(&mac));
    let amiss = found.len() + late.len();
    if amiss == 0 {
        said.push(format!("{entries} entries, every one there and as it was written"));
    }
    let more = found.len().saturating_sub(NAMED);
    said.extend(found.into_iter().take(NAMED));
    if more > 0 {
        said.push(format!("and {more} more"));
    }
    // Every one: whoever goes on with the head below says that somebody has looked at each of them.
    said.extend(late.iter().map(|entry| format!("not sealed by who wrote it: {entry}")));
    said.push(end);
    Ok((said.join("\n"), amiss))
}

// ---- retention ------------------------------------------------------------------------------------------------------

/// Deletes the entries that are older than documents are kept, and says up to where in an entry of its own: that is
/// what `audit-verify` begins with then. The chain stays in one piece, so an old entry stays while a younger one is
/// before it. Where something is wrong nothing is deleted: it would be the evidence. How old an entry is must be so by
/// our clock too, give or take a day: the database's may be wrong, or somebody may have made it so.
/// shortcut: a partner's suspension that is as old counts as the operator's afterwards
/// (`partner::partner_suspension_stands` reads it from the log); keep it with the client when somebody has one.
pub(crate) async fn purge(st: &AppState) -> Result<(), sqlx::Error> {
    let mut tx = st.db.begin().await?;
    let days = 366 * st.cfg.retention_years as i32;
    let head: Head = sqlx::query_as("SELECT after, since, n, mac FROM audit_head").fetch_one(&mut *tx).await?;
    let up_to: Option<i64> = sqlx::query_scalar(
        "SELECT max(n) FROM audit_chain
          WHERE n < (SELECT c.n FROM audit_chain c JOIN audit_log a ON a.id = c.entry
                      WHERE a.at >= now() - make_interval(days => $1) ORDER BY c.n LIMIT 1)",
    )
    .bind(days)
    .fetch_one(&mut *tx)
    .await?;
    let seen = walk(&mut tx, st, &head, up_to.unwrap_or(0), Some((i64::MAX, ""))).await?;
    let young = seen.youngest > OffsetDateTime::now_utc() - time::Duration::days(i64::from(days) - 1);
    if young || !seen.found.is_empty() {
        let found = seen.found.len();
        tracing::error!(
            found,
            young,
            "the audit log is not as it was written, or not that old: nothing of it is purged"
        );
        return Ok(());
    }
    sqlx::query("SELECT set_config('asp.purge', 'audit_log', true)").execute(&mut *tx).await?;
    let sealed = "WITH sealed AS (DELETE FROM audit_chain WHERE n <= $1 RETURNING entry)
                  DELETE FROM audit_log WHERE id IN (SELECT entry FROM sealed)";
    let sealed = sqlx::query(sealed).bind(seen.last).execute(&mut *tx).await?.rows_affected();
    let before = "DELETE FROM audit_log WHERE id <= $1 AND at < now() - make_interval(days => $2)";
    let before = sqlx::query(before).bind(head.after).bind(days).execute(&mut *tx).await?.rows_affected();
    if sealed + before == 0 {
        return Ok(());
    }
    let gone = st.vault.seal(PURGED, format!("{}:{}", seen.last, hex(&seen.mac)).as_bytes());
    let detail = json!({ "entries": sealed + before, "up_to": seen.last, "sealed": hex(&gone) });
    audit(&mut tx, "system", None, None, "audit.purge", "", detail).await?;
    commit(tx, st).await
}

// ---- the operator's commands ----------------------------------------------------------------------------------------

pub const CLI_COMMANDS: [&str; 3] = ["audit-log", "audit-verify", "audit-export"];

/// Runs one of [`CLI_COMMANDS`]; Ok is what to print. (`audit-export` prints as it goes, `audit-verify` also what is
/// wrong.)
pub async fn cli(st: &AppState, cmd: &str, args: &[String]) -> Result<String, String> {
    match (cmd, args) {
        ("audit-log", [whose, id, count @ ..]) if count.len() < 2 => list(st, whose, id, count.first()).await,
        ("audit-verify", head @ ([] | [_])) => {
            let (said, amiss) = verify(st, head.first().map(String::as_str)).await?;
            crate::cli::print(&said)?;
            match amiss {
                0 => Ok(String::new()),
                n => Err(format!(
                    "{n} of these need somebody: docs/OPERATIONS.md, \"See whether somebody has touched it\""
                )),
            }
        }
        ("audit-export", [from, to]) => {
            let day = |d: &String| crate::archive::date(d).map_err(|e| e.message);
            let (from, to, mut after) = (day(from)?, day(to)?, 0);
            loop {
                let page = page(st, from, to, after).await.map_err(|e| e.to_string())?;
                let Some((last, _)) = page.last() else { return Ok(String::new()) };
                after = *last;
                use std::io::Write;
                let lines: String = page.into_iter().map(|(_, line)| line + "\n").collect();
                std::io::stdout().write_all(lines.as_bytes()).map_err(|e| e.to_string())?;
            }
        }
        _ => Err(crate::cli::usage()),
    }
}

/// The entries about somebody or something, or by a person, the newest first.
/// shortcut: the log is read from its end until there are `count` of them, for a rare one as a whole (a million
/// entries: some tenths of a second); give `target` and `actor` an index when that takes too long.
pub(crate) async fn list(st: &AppState, whose: &str, id: &str, count: Option<&String>) -> Result<String, String> {
    let of = match whose {
        "client" => "client_id = $1::uuid",
        "partner" => "partner_id = $1::uuid",
        "participant" | "document" => "target = $1",
        "person" => "actor IN ($1, 'operator:' || $1)",
        _ => return Err(crate::cli::usage()),
    };
    let id = match whose {
        "person" => id.to_string(),
        _ => Uuid::parse_str(id).map_err(|_| format!("{whose} id is a UUID"))?.to_string(),
    };
    let count: i64 = count.map(|n| n.parse().map_err(|_| "count is a number")).transpose()?.unwrap_or(50);
    let sql = format!(
        "SELECT at, actor, client_id, action, target, detail FROM audit_log WHERE {of} ORDER BY id DESC LIMIT $2"
    );
    type Row = (OffsetDateTime, String, Option<Uuid>, String, Option<String>, Option<Value>);
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(count.clamp(1, 10_000))
        .fetch_all(&st.db)
        .await
        .map_err(|e| e.to_string())?;
    let line = |(at, actor, client, action, target, detail): Row| {
        let client = client.map_or("-".into(), |c| c.to_string());
        let detail = detail.map(|d| d.to_string()).unwrap_or_default();
        let texts = [actor, client, action, target.unwrap_or_default(), detail].map(|text| plain(&text));
        format!("{}\t{}", crate::rfc3339(at), texts.join("\t"))
    };
    Ok(rows.into_iter().map(line).collect::<Vec<_>>().join("\n"))
}

/// The next entries of some days, after the one with the id `after`: each with its id, as a line of JSON.
pub async fn page(
    st: &AppState,
    from: OffsetDateTime,
    to: OffsetDateTime,
    after: i64,
) -> Result<Vec<(i64, String)>, sqlx::Error> {
    type Row = (
        i64,
        OffsetDateTime,
        String,
        Option<Uuid>,
        Option<Uuid>,
        String,
        Option<String>,
        Option<Value>,
        Option<i64>,
        Option<bool>,
        Option<Vec<u8>>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT a.id, a.at, a.actor, a.partner_id, a.client_id, a.action, a.target, a.detail, c.n, c.late, c.mac
           FROM audit_log a LEFT JOIN audit_chain c ON c.entry = a.id
          WHERE a.at >= $1 AND a.at < $2 AND a.id > $3 ORDER BY a.id LIMIT 1000",
    )
    .bind(from)
    .bind(to)
    .bind(after)
    .fetch_all(&st.db)
    .await?;
    let line = |(id, at, actor, partner, client, action, target, detail, n, late, mac): Row| {
        let line = json!({ "id": id, "at": crate::rfc3339(at), "actor": actor, "partner_id": partner,
                           "client_id": client, "action": action, "target": target, "detail": detail,
                           "n": n, "late": late, "mac": mac.as_deref().map(hex) });
        (id, line.to_string())
    };
    Ok(rows.into_iter().map(line).collect())
}
