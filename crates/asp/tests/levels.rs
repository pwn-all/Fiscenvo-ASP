//! The service levels of a month (`fiscenvo-asp service-report`): a breach at each edge, what they are measured from as it
//! happens, and the plan of the one pass over the documents. And the client who hears of a delay within ten minutes,
//! whatever the job that sends its document is at.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.
mod common;

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use common::fault::Fault;
use common::*;
use fiscenvo_asp::{jobs, levels};
use peppol::mls::Code;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string())).execute(db).await.unwrap_or_else(|e| panic!("{e}: {sql}"));
}

async fn measured(db: &PgPool, period: &str) -> Value {
    levels::measure(db, period).await.unwrap().json()
}

/// The report of the month in which the oldest document was stored, which may have been the month before by now.
async fn measured_first(db: &PgPool) -> Value {
    let oldest: OffsetDateTime =
        sqlx::query_scalar("SELECT min(created_at) FROM documents").fetch_one(db).await.unwrap();
    measured(db, &period(oldest)).await
}

fn period(t: OffsetDateTime) -> String {
    format!("{:04}-{:02}", t.year(), t.month() as u8)
}

/// (messages, kept, met) of a level; None when the report leaves it out.
fn level(report: &Value, name: &str) -> Option<(i64, i64, Option<bool>)> {
    let l = of(report, name)?;
    Some((l["messages"].as_i64().unwrap(), l["kept"].as_i64().unwrap(), l["met"].as_bool()))
}

fn of<'a>(report: &'a Value, name: &str) -> Option<&'a Value> {
    report["levels"].as_array().unwrap().iter().find(|l| l["level"] == name)
}

/// A company's documents, stored with whatever times a test wants.
struct Stored {
    db: PgPool,
    client: Uuid,
}

impl Stored {
    async fn new(schema: &str) -> Option<Stored> {
        let db = db(schema).await?;
        let client = Uuid::new_v4();
        exec(&db, &format!("INSERT INTO clients (id, name) VALUES ('{client}', 'x')")).await;
        Some(Stored { db, client })
    }

    /// `count` documents of the direction, stored at `at` by this release; `set` are more columns, in SQL.
    async fn add(&self, count: u32, direction: &str, at: OffsetDateTime, set: &str) -> Vec<Uuid> {
        let sql = format!(
            "WITH new AS (
                INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                                       request_sha256, payload, sbdh_instance_id, peer_ap, retain_until, created_at,
                                       envelope_bytes)
                SELECT gen_random_uuid(), '{}', '{direction}', 'sent', 'not_required', 'invoice', '9914:s', '9914:r', 'd', 'p',
                       '\\x00', '\\x00', gen_random_uuid()::text, 'POP000333', now() + interval '8 years', $1, 1000
                  FROM generate_series(1, {count}) RETURNING id)
             SELECT id FROM new",
            self.client
        );
        let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(at).fetch_all(&self.db).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE documents SET {set} WHERE id = ANY($1)")))
            .bind(&ids)
            .execute(&self.db)
            .await
            .unwrap_or_else(|e| panic!("{e}: {set}"));
        ids
    }

    /// A report about the document, made when that was stored; `set` as above.
    async fn attempt(&self, document: Uuid, set: &str) {
        let sql = format!(
            "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, xml, created_at)
             SELECT id, 0, 'S', 'tdd', id::text, '\\x00', created_at FROM documents WHERE id = '{document}';
             UPDATE tdd_attempts SET {set} WHERE document_id = '{document}'"
        );
        exec(&self.db, &sql).await;
    }
}

#[tokio::test]
async fn a_month_has_a_breach_at_each_edge_and_none_before_it() {
    let s = need_db!(Stored::new("lv_edges").await);
    let now = OffsetDateTime::now_utc();
    let this = now.date().replace_day(1).unwrap();
    let last = this.previous_day().unwrap().replace_day(1).unwrap();
    let (first, end) = (last.midnight().assume_utc(), this.midnight().assume_utc());
    // For each level, what is measured (`$` is how long it took), its limit in seconds, and its country's participants.
    let received =
        "as4_timestamp = created_at, mls_required = true, envelope_bytes = 9999999, mls_tried_at = created_at + $";
    let sent =
        "as4_timestamp = created_at, sent_at = created_at, envelope_bytes = 9999999, mls_received_at = created_at + $";
    let told = "send_tried_at = created_at, sent_at = created_at + interval '1 hour', envelope_bytes = 1, delayed_at = created_at + $";
    let reported = "fta_state = 'accepted', tdd_dispatched_at = created_at, tdd_sent_at = created_at + $";
    let ae = "sender = '0235:1001234567', receiver = '0235:1007654321', positive_mls_expected = true";
    let om = "sender = '0248:OM1234567890', receiver = '0248:OM1345678901', positive_mls_expected = false";
    let consumer =
        "sender = '0248:OM1234567890', receiver = '0248:997770000099', report_only = true, state = 'validated'";
    let sk = "sender = '0245:2020317068', receiver = '0245:2020317079', positive_mls_expected = false";
    let arrived =
        "as4_timestamp = created_at, mls_required = true, mls_tried_at = created_at, mls_sent_at = created_at + $";
    let cases = [
        ("mls-sent", "inbound", received, 20 * 60, ""),
        ("mls-received", "outbound", sent, 25 * 60, ""),
        ("client-told", "outbound", told, 10 * 60, ""),
        ("ae-mls-sent", "inbound", arrived, 10 * 60, ae),
        ("ae-mls-received", "outbound", sent, 10 * 60, ae),
        ("ae-report", "outbound", reported, 15 * 60, ae),
        ("om-report", "outbound", reported, 15 * 60, om),
        ("om-report-consumer", "outbound", reported, 30 * 60, consumer),
        ("om-report-received", "inbound", reported, 15 * 60, om),
        ("sk-mls-sent", "inbound", received, 10 * 60, sk),
        ("sk-report", "outbound", reported, 15 * 60, sk),
    ];
    let mut broken = std::collections::HashMap::new();
    for (name, direction, set, limit, whose) in cases {
        let took = |how_long: &str| {
            let whose = if whose.is_empty() { String::new() } else { format!(", {whose}") };
            format!("{}{whose}", set.replace("created_at + $", how_long))
        };
        let within = |over: f64| took(&format!("created_at + make_interval(secs => {})", f64::from(limit) + over));
        // On the first and the last moment of the month: at the limit, and a moment later. And never.
        s.add(1, direction, first, &within(0.0)).await;
        let late = s.add(1, direction, end - Duration::from_micros(1), &within(0.000_001)).await[0];
        let never = match name {
            // The message counts that has come, whichever level it is; and nobody can say when the first attempt was.
            "mls-received" | "ae-mls-received" => None,
            _ => Some(s.add(1, direction, first + Duration::from_secs(7), &took("NULL")).await[0]),
        };
        // The months beside it have breaches of their own.
        s.add(1, direction, first - Duration::from_micros(1), &within(1.0)).await;
        s.add(1, direction, end, &within(1.0)).await;
        broken.insert(name, (late, never));
    }
    // UAE: a status message that never comes is late as well.
    let silent = s.add(1, "outbound", first, &format!("{}, {ae}", sent.replace("created_at + $", "NULL"))).await[0];
    broken.get_mut("ae-mls-received").unwrap().1 = Some(silent);
    // A receipt after two seconds, and after 2001 ms.
    s.add(1, "inbound", first, "envelope_bytes = 1").await;
    let slow = s.add(1, "inbound", first, "envelope_bytes = 1, receipt_ms = 2001").await[0];

    let report = measured(&s.db, &period(first)).await;
    let ids = |name: &str| -> Vec<Uuid> {
        let of = of(&report, name).unwrap_or_else(|| panic!("{name}: {report:#}"));
        of["breaches"].as_array().unwrap().iter().map(|b| b["document_id"].as_str().unwrap().parse().unwrap()).collect()
    };
    for (name, (late, never)) in &broken {
        assert!(ids(name).contains(late), "{name}: just over");
        assert!(never.is_none_or(|n| ids(name).contains(&n)), "{name}: never");
    }
    assert_eq!(ids("receipt"), [slow]);
    let b = &of(&report, "receipt").unwrap()["breaches"][0];
    assert!(b["to"] == b["stored_at"] && b["seconds"] == 2.001, "whoever looks for the cause looks before that: {b}");
    // Nothing else is broken but what a case for one level is for another as well: the UAE's never-tried status message (a
    // minute of its ten), and what took longer than another limit.
    for (name, messages, kept) in [
        ("client-told", 3, 1),
        ("ae-mls-sent", 3, 1),
        ("ae-report", 3, 1),
        ("om-report", 3, 1),
        ("om-report-consumer", 3, 1),
        ("om-report-received", 3, 1),
        ("sk-report", 3, 1),
    ] {
        assert_eq!(
            level(&report, name),
            Some((messages, kept, Some(false))),
            "{name}: {:#}",
            of(&report, name).unwrap()
        );
    }
    let b = of(&report, "ae-report").unwrap()["breaches"].as_array().unwrap();
    let late = b.iter().find(|b| b["document_id"] == json!(broken["ae-report"].0)).unwrap();
    assert!(late["seconds"].as_f64().unwrap() > 900.0 && late["first_attempt_at"] == late["from"], "{late}");
    let never = b.iter().find(|b| b["document_id"] == json!(broken["ae-report"].1.unwrap())).unwrap();
    assert!(never["to"].is_null() && never["seconds"].is_null(), "{never}");
    // The operator reads the same.
    let text = levels::measure(&s.db, &period(first)).await.unwrap().text();
    assert!(text.contains(&format!("{slow} POP000333")) && text.contains("receipt  NOT MET: "), "{text}");
    assert!(text.contains("Availability") && text.contains("asp_requests_shed_total"), "what it cannot know: {text}");
    assert!(levels::measure(&s.db, &period(now + time::Duration::days(40))).await.is_err_and(|e| e.contains("begun")));
    assert!(levels::measure(&s.db, "2026-13").await.is_err());
}

#[tokio::test]
async fn only_what_a_level_is_about_counts_and_its_share_is_not_rounded_up() {
    let s = need_db!(Stored::new("lv_share").await);
    let now = OffsetDateTime::now_utc();
    let month = period(now);
    let in_time = "as4_timestamp = created_at, mls_required = true, envelope_bytes = 1000, mls_tried_at = created_at";
    let late = "as4_timestamp = created_at - interval '21 minutes', mls_required = true, envelope_bytes = 1000, mls_tried_at = created_at";
    s.add(198, "inbound", now, in_time).await;
    s.add(1, "inbound", now, late).await;
    let report = measured(&s.db, &month).await;
    assert_eq!(level(&report, "mls-sent"), Some((199, 198, Some(false))));
    assert_eq!(of(&report, "mls-sent").unwrap()["share_percent"], 99.49, "198 of 199 are 99.497 %");
    s.add(1, "inbound", now, in_time).await;
    let report = measured(&s.db, &month).await;
    assert_eq!(level(&report, "mls-sent"), Some((200, 199, Some(true))), "99.5 %, no more and no less");
    // None of these counts: 10 MB and more, no status message wanted, still in time, of an eDelivery partner, of the
    // sandbox. What an older release stored is named.
    s.add(1, "inbound", now, &late.replace("envelope_bytes = 1000", "envelope_bytes = 10000000")).await;
    s.add(1, "inbound", now, &late.replace("mls_required = true", "mls_required = false")).await;
    s.add(
        1,
        "inbound",
        now,
        &late.replace("21 minutes", "19 minutes").replace("mls_tried_at = created_at", "mls_tried_at = NULL"),
    )
    .await;
    s.add(1, "inbound", now, "envelope_bytes = 1000, receipt_ms = 5000, peer_ap = 'edelivery:x'").await;
    s.add(
        1,
        "outbound",
        now,
        "send_tried_at = created_at - interval '1 hour', state = 'validated', peer_ap = 'edelivery:x'",
    )
    .await;
    // Refused at once, or given up by its client; and then replaced by its correction, as in Oman and Slovakia.
    for state in ["failed", "rejected"] {
        s.add(1, "outbound", now, &format!("send_tried_at = created_at - interval '1 hour', state = '{state}'")).await;
    }
    s.add(3, "outbound", now, "sent_at = created_at").await;
    // Whatever became of it since: this one has all the times by which a document would break a level.
    let older = "envelope_bytes = NULL, as4_timestamp = created_at, sent_at = created_at,
                 mls_received_at = created_at + interval '1 hour', send_tried_at = created_at - interval '1 hour',
                 sender = '0235:1001234567', positive_mls_expected = true, fta_state = 'accepted',
                 tdd_instance_id = id::text, tdd_sent_at = created_at + interval '16 minutes'";
    let older = s.add(1, "outbound", now, older).await[0];
    s.attempt(older, "envelope_bytes = 1000, as4_timestamp = created_at, mls_at = created_at + interval '1 hour'")
        .await;
    let test = Stored { db: s.db.clone(), client: Uuid::new_v4() };
    exec(&s.db, &format!("INSERT INTO clients (id, name, sandbox) VALUES ('{}', 'x', true)", test.client)).await;
    test.add(1, "inbound", now, &format!("{late}, sandbox = true")).await;
    let report = measured(&s.db, &month).await;
    assert_eq!(level(&report, "mls-sent"), Some((200, 199, Some(true))), "{report:#}");
    assert_eq!(level(&report, "receipt"), Some((203, 203, Some(true))), "{report:#}");
    assert_eq!(level(&report, "client-told"), Some((0, 0, None)), "{report:#}");
    assert_eq!(level(&report, "ae-report"), None, "nobody asks for the UAE here");
    assert_eq!((&report["documents"], &report["documents_not_measured"]), (&json!(211), &json!(4)), "{report:#}");
    // Who heard of the delay before the first attempt, as the document waited behind others, heard in time.
    let told = "send_tried_at = created_at, delayed_at = created_at - interval '1 minute', sent_at = created_at + interval '1 hour'";
    s.add(1, "outbound", now, told).await;
    assert_eq!(level(&measured(&s.db, &month).await, "client-told"), Some((1, 1, Some(true))));
    // Corner 5 answered a report whose receipt was lost: it had it then, not when a repeat brought the receipt.
    let reported = "sender = '0235:1001234567', fta_state = 'accepted', tdd_instance_id = 'x', tdd_sent_at = created_at + interval '1 hour'";
    let id = s.add(1, "outbound", now, reported).await[0];
    let clock = "as4_timestamp = created_at, envelope_bytes = 1000";
    let answered =
        format!("{clock}, sent_at = created_at + interval '1 hour', mls_at = created_at + interval '1 minute'");
    s.attempt(id, &answered).await;
    assert_eq!(level(&measured(&s.db, &month).await, "ae-report"), Some((1, 1, Some(true))));
    // One that was late, whose document was sent again and cancelled before the next report went out: it was late.
    let cancelled = "sender = '0235:1001234567', fta_state = 'not_required', state = 'failed', tdd_attempt = 2";
    let id = s.add(1, "outbound", now, cancelled).await[0];
    s.attempt(id, &format!("{clock}, peer_ap = 'POP000773', sent_at = created_at + interval '16 minutes'")).await;
    let report = measured(&s.db, &month).await;
    assert_eq!(level(&report, "ae-report"), Some((2, 1, Some(false))), "{report:#}");
    assert_eq!(of(&report, "ae-report").unwrap()["breaches"][0]["access_point"], "POP000773", "{report:#}");
    assert_eq!(report["documents_not_measured"], 5, "{report:#}");
    // A worker of the older release has sent a report that this one had stored: nobody knows when. (The other receipt
    // was lost.)
    for (n, answered) in [(6, "sent_at = created_at, "), (7, "")] {
        let id =
            s.add(1, "outbound", now, "fta_state = 'accepted', tdd_instance_id = 'x', report_only = true").await[0];
        s.attempt(id, &format!("{answered}mls_at = created_at + interval '1 hour'")).await;
        assert_eq!(measured(&s.db, &month).await["documents_not_measured"], n);
    }
}

/// "Payload Size is measured per PNP Rule PT-1" (guideline on MLS 1.0.0, 7.1), of the envelope that the status message
/// is about: a report leaves out the scan that makes its invoice a large one.
#[tokio::test]
async fn the_answer_to_a_report_counts_by_the_size_of_the_report() {
    let s = need_db!(Stored::new("lv_sizes").await);
    let now = OffsetDateTime::now_utc();
    let mut ids = vec![];
    for (document, report) in [(12_000_000, 9_999_999), (9_999_999, 10_000_000)] {
        let set = format!(
            "envelope_bytes = {document}, tdd_instance_id = id::text, as4_timestamp = created_at, sent_at = created_at"
        );
        let id = s.add(1, "outbound", now, &set).await[0];
        let late = "as4_timestamp = created_at, mls_at = created_at + interval '30 minutes'";
        s.attempt(id, &format!("{late}, envelope_bytes = {report}")).await;
        ids.push(id);
    }
    let report = measured(&s.db, &period(now)).await;
    assert_eq!(level(&report, "mls-received"), Some((1, 0, Some(false))), "{report:#}");
    assert_eq!(of(&report, "mls-received").unwrap()["breaches"][0]["document_id"], json!(ids[0]));
}

/// A month among others is read by an index, and so is what belongs to its documents: no table is read whole.
#[tokio::test]
async fn the_report_reads_no_more_than_its_month() {
    let s = need_db!(Stored::new("lv_plan").await);
    let now = OffsetDateTime::now_utc();
    // 40 companies with 24 000 documents in a year, half of them reported.
    exec(&s.db, "INSERT INTO clients (id, name) SELECT gen_random_uuid(), 'c' FROM generate_series(1, 39)").await;
    s.add(
        24_000,
        "outbound",
        now,
        "created_at = now() - make_interval(mins => 22 * (random() * 24000)::int), tdd_instance_id = id::text,
          client_id = (SELECT id FROM clients ORDER BY hashtext(documents.id::text || clients.id::text) LIMIT 1)",
    )
    .await;
    exec(
        &s.db,
        "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, xml)
         SELECT id, 0, 'S', 'tdd', tdd_instance_id, '\\x00' FROM documents;
         INSERT INTO audit_log (actor, client_id, action, target)
         SELECT 'client_key:x', client_id, 'document.cancel', id FROM documents;
         ANALYZE documents, tdd_attempts, jobs, clients, audit_log",
    )
    .await;
    let clients: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM clients").fetch_all(&s.db).await.unwrap();
    let explain = format!("EXPLAIN (FORMAT JSON) {}", levels::statement());
    let day = now - time::Duration::days(100);
    let plan: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(explain))
        .bind(&clients)
        .bind(day)
        .bind(day + time::Duration::days(1))
        .fetch_one(&s.db)
        .await
        .unwrap();
    fn whole(plan: &Value, out: &mut Vec<String>) {
        if plan["Node Type"] == "Seq Scan" {
            out.push(plan["Relation Name"].as_str().unwrap().into());
        }
        plan["Plans"].as_array().into_iter().flatten().for_each(|p| whole(p, out));
    }
    let mut read = vec![];
    whole(&plan[0]["Plan"], &mut read);
    // (The queue is empty here.)
    read.retain(|table| table != "jobs");
    assert!(read.is_empty(), "{read:?}: {plan:#}");
}

/// An invoice that our access point sends to itself, until its receiver has confirmed it and both have reported it.
async fn exchanged(env: &Env) {
    let ((_, a), (_, b)) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&a, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.until("received", async || env.get(&b, "/v1/documents?direction=inbound").await.1["items"][0].is_object())
        .await;
    let got = env.get(&b, "/v1/documents?direction=inbound").await.1["items"][0]["id"].as_str().unwrap().to_string();
    env.call(&b, reqwest::Method::POST, &format!("/v1/documents/{got}/acknowledge"), None).await;
    env.until("confirmed, and reported by both", async || {
        let (x, y) = (env.doc(&a, &id).await, env.doc(&b, &got).await);
        x["state"] == "delivered" && x["fta_state"] == "accepted" && y["fta_state"] == "accepted"
    })
    .await;
}

/// While the services are rolled a node of the release before may store a document, and this release sends, answers and
/// reports it. Some of its times are missing, so none is measured.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_an_older_release_has_stored_is_not_measured_whoever_sends_it() {
    let env = need_db!(setup("lv_rolled").await);
    stored_by_2_0_1(&env.st.db).await;
    exchanged(&env).await;
    let report = measured_first(&env.st.db).await;
    assert_eq!((&report["documents"], &report["documents_not_measured"]), (&json!(2), &json!(2)), "{report:#}");
    assert!(report["levels"].as_array().unwrap().iter().all(|l| l["messages"] == 0), "{report:#}");
}

/// Until it is `false` again, answers are taken and status messages are sent by nodes of release 2.0.1, which do not
/// know the columns with their times.
async fn done_by_2_0_1(db: &PgPool, on: bool) {
    let sql = "CREATE FUNCTION done_by_2_0_1() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN
                   NEW.mls_received_at := OLD.mls_received_at; NEW.mls_tried_at := OLD.mls_tried_at; RETURN NEW;
               END $$;
               CREATE TRIGGER done_by_2_0_1 BEFORE UPDATE ON documents FOR EACH ROW EXECUTE FUNCTION done_by_2_0_1()";
    exec(db, if on { sql } else { "DROP FUNCTION done_by_2_0_1 CASCADE" }).await;
}

/// The access points are rolled last, and first on the way back: one of 2.0.1 may take the answer to a document that
/// this release has stored and sent. Nobody knows when that was, so it is no breach. That there was no answer is one,
/// also when the client has given the document up since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_that_an_older_node_has_taken_is_not_measured() {
    let env = need_db!(setup("lv_answered").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let mut ids = vec![];
    for n in 1..=3 {
        ids.push(submitted(&env, &a, n).await);
    }
    let sent = "SELECT count(*) FROM documents WHERE state = 'sent' AND fta_state = 'accepted'";
    env.until("sent and reported", async || env.count(sent).await == 3).await;
    let [confirmed, refused, silent] = &ids[..] else { unreachable!() };
    let ours =
        peppol::cert::Credentials::from_pem(&env.ap_cert_pem, env.st.cfg.ap_key_pem.as_deref().unwrap()).unwrap();
    let answer = async |id: &str, code: Code| {
        let instance = "SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid";
        let instance: String = sqlx::query_scalar(instance).bind(id).fetch_one(&env.st.db).await.unwrap();
        let (h, mls) = mls_message("000001", &instance, code);
        assert_eq!(env.as4_send(&ours, &h, &mls, &new_message_id()).await.0, 200);
    };
    done_by_2_0_1(&env.st.db, true).await;
    answer(confirmed, Code::Accepted).await;
    answer(refused, Code::Rejected).await;
    done_by_2_0_1(&env.st.db, false).await;
    // Its receipt was lost at first. Whether its client would have had to hear of that nobody knows either.
    exec(
        &env.st.db,
        &format!(
            "UPDATE documents
                SET created_at = created_at - interval '1 hour', send_tried_at = send_tried_at - interval '1 hour',
                    as4_timestamp = as4_timestamp - interval '1 hour', sent_at = sent_at - interval '59 minutes'
              WHERE direction = 'outbound';
             UPDATE documents SET sent_at = sent_at + interval '30 minutes' WHERE id = '{confirmed}'"
        ),
    )
    .await;
    let given_up = Some(json!({ "reason": "ordered twice" }));
    let (code, d) = env.call(&a, reqwest::Method::POST, &format!("/v1/documents/{silent}/cancel"), given_up).await;
    assert_eq!((code, &d["state"]), (202, &json!("failed")), "{d}");
    let states = [env.doc(&a, confirmed).await["state"].clone(), env.doc(&a, refused).await["state"].clone()];
    assert_eq!(states, ["delivered", "failed"]);

    let look = async || {
        let report = measured_first(&env.st.db).await;
        assert_eq!(level(&report, "client-told"), Some((0, 0, None)), "{report:#}");
        assert_eq!(report["documents_not_measured"], 2, "{report:#}");
        let breaches = of(&report, "ae-mls-received").unwrap()["breaches"].as_array().unwrap().clone();
        assert!(breaches.len() == 1 && breaches[0]["document_id"] == json!(silent), "{breaches:#?}");
        breaches[0]["to"].clone()
    };
    assert_eq!(look().await, Value::Null);
    // Another word of the same receivers is not the first one. For the third document it is.
    answer(confirmed, Code::Accepted).await;
    answer(refused, Code::Rejected).await;
    answer(silent, Code::Accepted).await;
    assert!(look().await.is_string(), "it came after an hour");
}

/// The same of our own status message: a worker of 2.0.1 keeps only when there was a receipt for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_that_an_older_worker_tried_first_is_not_measured_by_its_first_attempt() {
    let (env, f) = need_db!(setup_faulty("lv_first_try", |c| c.fta_reporting = false).await);
    let (_, (_, key)) = env.seller_and_buyer().await;
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h, &invoice(1), &new_message_id()).await.0, 200);
    let id: Uuid = sqlx::query_scalar("SELECT id FROM documents").fetch_one(&f.direct).await.unwrap();
    env.call(&key, reqwest::Method::POST, &format!("/v1/documents/{id}/acknowledge"), None).await;
    f.c5.set(Fault::Down);
    done_by_2_0_1(&f.direct, true).await;
    jobs::run_due(&env.st).await.unwrap();
    done_by_2_0_1(&f.direct, false).await;
    let half_an_hour = "UPDATE documents SET created_at = created_at - interval '30 minutes',
                               as4_timestamp = as4_timestamp - interval '30 minutes';
                        UPDATE jobs SET run_at = now() WHERE done_at IS NULL";
    exec(&f.direct, half_an_hour).await;
    let of_the_first = async |what: &str| {
        let report = measured_first(&f.direct).await;
        assert_eq!(level(&report, "mls-sent"), Some((0, 0, None)), "{what}: {report:#}");
        assert_eq!(report["documents_not_measured"], 1, "{what}: {report:#}");
        // When it arrived is known.
        assert_eq!(level(&report, "ae-mls-sent"), Some((1, 0, Some(false))), "{what}: {report:#}");
    };
    of_the_first("tried by 2.0.1").await;
    f.c5.set(Fault::None);
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE mls_sent_at IS NOT NULL").await, 1);
    of_the_first("repeated by this release").await;
    exec(&f.direct, "UPDATE documents SET receiver = '0245:2020317079'").await;
    assert_eq!(level(&measured_first(&f.direct).await, "sk-mls-sent"), None);
}

/// Every time is kept on both sides, and is the same where it is one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_times_are_kept_as_they_happen() {
    let env = need_db!(setup("lv_kept").await);
    let before = OffsetDateTime::now_utc();
    exchanged(&env).await;
    type Times = (OffsetDateTime, i32, Option<OffsetDateTime>, Option<OffsetDateTime>, Option<OffsetDateTime>);
    let of = async |direction: &str| -> Times {
        let sql = "SELECT as4_timestamp, envelope_bytes, send_tried_at, mls_tried_at, mls_received_at FROM documents WHERE direction = $1";
        sqlx::query_as(sql).bind(direction).fetch_one(&env.st.db).await.unwrap()
    };
    let (sent, size, tried, _, answered) = of("outbound").await;
    let (theirs, their_size, _, answer, _) = of("inbound").await;
    assert_eq!((theirs, their_size), (sent.replace_millisecond(sent.millisecond()).unwrap(), size), "one message");
    assert!(size as usize > invoice(1).len(), "with its envelope");
    // Of each report to corner 5 its own.
    let mut reports: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT envelope_bytes, as4_timestamp <= dispatched_at AND as4_timestamp < mls_at FROM tdd_attempts",
    )
    .fetch_all(&env.st.db)
    .await
    .unwrap();
    let mut got: Vec<_> = env.c5.received.lock().unwrap().iter().map(|sbd| (sbd.len() as i32, true)).collect();
    reports.sort();
    got.sort();
    assert_eq!(reports, got);
    assert!(before < tried.unwrap() && tried.unwrap() <= sent && sent < answer.unwrap(), "{tried:?} {sent} {answer:?}");
    assert!(answer < answered, "{answer:?} {answered:?}");
    let report = measured_first(&env.st.db).await;
    let all = |n| Some((n, n, Some(true)));
    // Corner 5 has answered both reports.
    for (name, n) in
        [("mls-sent", 1), ("mls-received", 3), ("ae-mls-sent", 1), ("ae-mls-received", 3), ("ae-report", 1)]
    {
        assert_eq!(level(&report, name), all(n), "{name}: {report:#}");
    }
    // (Kept or not: that is the machine's.)
    assert_eq!(level(&report, "receipt").unwrap().0, 1);
    assert_eq!((level(&report, "client-told"), level(&report, "om-report")), (Some((0, 0, None)), None));
    assert_eq!(report["documents_not_measured"], 0);
    // A repeat of the answer is not another one.
    let instance: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE direction = 'outbound'")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let ours =
        peppol::cert::Credentials::from_pem(&env.ap_cert_pem, env.st.cfg.ap_key_pem.as_deref().unwrap()).unwrap();
    let (h, again) = mls_message("000001", &instance, Code::Accepted);
    assert_eq!(env.as4_send(&ours, &h, &again, &new_message_id()).await.0, 200);
    assert_eq!(of("outbound").await.4, answered);
}

/// "The reference point for timing milestone M2 MUST be the first sending attempt" (guideline on MLS 1.0.0, 5.4). The UAE
/// counts until the sender has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_that_took_three_attempts_counts_from_the_first() {
    let (env, f) = need_db!(setup_faulty("lv_three", |c| c.fta_reporting = false).await);
    let (_, (_, key)) = env.seller_and_buyer().await;
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h, &invoice(1), &new_message_id()).await.0, 200);
    let id: Uuid = sqlx::query_scalar("SELECT id FROM documents").fetch_one(&f.direct).await.unwrap();
    env.call(&key, reqwest::Method::POST, &format!("/v1/documents/{id}/acknowledge"), None).await;
    let earlier = |by: &str| {
        format!(
            "UPDATE documents SET created_at = created_at - interval '{by}', as4_timestamp = as4_timestamp - interval '{by}',
                    mls_tried_at = mls_tried_at - interval '{by}';
             UPDATE jobs SET first_attempt_at = first_attempt_at - interval '{by}', run_at = now() WHERE done_at IS NULL"
        )
    };
    // Its sender is away for half an hour, and first tried five minutes after it had sent the document.
    exec(&f.direct, &earlier("5 minutes")).await;
    f.c5.set(Fault::Down);
    jobs::run_due(&env.st).await.unwrap();
    exec(&f.direct, &earlier("3 minutes")).await;
    jobs::run_due(&env.st).await.unwrap();
    let report = measured_first(&f.direct).await;
    assert_eq!(level(&report, "mls-sent"), Some((1, 1, Some(true))), "tried after five minutes: {report:#}");
    assert_eq!(level(&report, "ae-mls-sent"), None, "it has two minutes left: {report:#}");
    exec(&f.direct, &earlier("22 minutes")).await;
    assert_eq!(
        level(&measured_first(&f.direct).await, "ae-mls-sent"),
        Some((1, 0, Some(false))),
        "not there after ten minutes"
    );
    f.c5.set(Fault::None);
    jobs::run_due(&env.st).await.unwrap();
    let report = measured_first(&f.direct).await;
    assert_eq!(level(&report, "mls-sent"), Some((1, 1, Some(true))), "{report:#}");
    let breach = &of(&report, "ae-mls-sent").unwrap()["breaches"][0];
    let minutes = |a: &str, b: &str| {
        let at = |name: &str| {
            use time::format_description::well_known::Rfc3339;
            OffsetDateTime::parse(breach[name].as_str().unwrap(), &Rfc3339).unwrap()
        };
        (at(b) - at(a)).whole_minutes()
    };
    assert_eq!((minutes("from", "first_attempt_at"), minutes("from", "to")), (5, 30), "{breach}");
    assert_eq!((&breach["document_id"], &breach["access_point"]), (&json!(id), &json!("POP000773")));
}

/// M2 is "set by C3 at the moment C3 initiates the AS4 send" (guideline on MLS 1.0.0, 7.2), not when a worker took it
/// up: it may wait for an SMP then, or behind other messages to the same access point.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_counts_from_when_it_went_out() {
    let env = need_db!(setup_with("lv_went_out", |c| c.fta_reporting = false).await);
    let (_, (_, key)) = env.seller_and_buyer().await;
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h, &invoice(1), &new_message_id()).await.0, 200);
    let id: Uuid = sqlx::query_scalar("SELECT id FROM documents").fetch_one(&env.st.db).await.unwrap();
    exec(
        &env.st.db,
        "INSERT INTO quota_slots (key, slot, holder, expires_at)
         SELECT 'send:POP000773', s, gen_random_uuid(), now() + interval '10 minutes' FROM generate_series(0, 15) s",
    )
    .await;
    env.call(&key, reqwest::Method::POST, &format!("/v1/documents/{id}/acknowledge"), None).await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE mls_tried_at IS NULL").await, 1, "it waits");
    // A worker had it a minute after the document was sent, and could send it twenty minutes later.
    exec(
        &env.st.db,
        "DELETE FROM quota_slots;
         UPDATE documents SET as4_timestamp = as4_timestamp - interval '21 minutes';
         UPDATE jobs SET attempts = 1, first_attempt_at = now() - interval '20 minutes', run_at = now()",
    )
    .await;
    jobs::run_due(&env.st).await.unwrap();
    let report = measured_first(&env.st.db).await;
    assert_eq!(level(&report, "mls-sent"), Some((1, 0, Some(false))), "{report:#}");
}

/// A status message whose sender has no address for it has not gone out, however often it was tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_that_finds_no_address_has_not_gone_out() {
    let env = need_db!(setup_with("lv_no_address", |c| c.fta_reporting = false).await);
    env.seller_and_buyer().await;
    let stranger = peppol::testpki::self_signed_credentials("POP000444");
    let bad = invoice(1).replace(">1050.00</cbc:TaxInclusiveAmount>", ">1051.00</cbc:TaxInclusiveAmount>");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&stranger, &h, &bad, &new_message_id()).await.0, 200);
    exec(&env.st.db, "UPDATE jobs SET run_at = now() WHERE kind = 'mls'").await;
    env.until("tried in vain", async || {
        env.count("SELECT count(*) FROM jobs WHERE kind = 'mls' AND last_error LIKE '%unavailable in SMP%'").await == 1
    })
    .await;
    assert_eq!(level(&measured_first(&env.st.db).await, "mls-sent"), Some((0, 0, None)), "it has some minutes");
    exec(&env.st.db, "UPDATE documents SET as4_timestamp = as4_timestamp - interval '1 hour'").await;
    // Nor once it is given up.
    for given_up in [
        "UPDATE jobs SET first_attempt_at = first_attempt_at - interval '45 minutes'",
        "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE kind = 'mls'",
    ] {
        exec(&env.st.db, given_up).await;
        jobs::run_due(&env.st).await.unwrap();
        let report = measured_first(&env.st.db).await;
        assert_eq!(level(&report, "mls-sent"), Some((1, 0, Some(false))), "{report:#}");
        assert!(of(&report, "mls-sent").unwrap()["breaches"][0]["first_attempt_at"].is_null(), "{report:#}");
    }
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'mls' AND done_at IS NULL").await, 0);
}

/// "M1 is extracted from the AS4 message received by C3" (guideline on MLS 1.0.0, 7.1). When its receipt is lost that
/// is the first one, and the repeat that brings a receipt changes nothing, whether the answer comes after it or was
/// there before. What the operator sends again after it had failed is another transmission.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_counts_from_the_first_transmission_until_the_operator_sends_another() {
    let (env, f) = need_db!(setup_faulty("lv_repeats", |_| {}).await);
    let ((_, a), (_, b)) = env.seller_and_buyer().await;
    // The buyer's access point takes the invoice and corner 5 the reports, and all the receipts are lost.
    f.peer.set(Fault::Truncate(20));
    f.c5.set(Fault::Truncate(20));
    let id = submitted(&env, &a, 1).await;
    let of_it = format!("document_id = '{id}'");
    let answered =
        format!("SELECT count(*) FROM tdd_attempts WHERE {of_it} AND receipt IS NULL AND mls_at IS NOT NULL");
    env.until("answered without a receipt", async || env.count(&answered).await == 1).await;
    let inbound = "SELECT count(*) FROM documents WHERE direction = 'inbound'";
    env.until("received without a receipt", async || env.count(inbound).await == 1).await;
    // Ten and a quarter minutes ago, the answer of corner 5 aside. (The jobs first, as whoever works on them locks them.)
    let earlier = "- interval '10 minutes 15 seconds'";
    exec(
        &f.direct,
        &format!(
            "UPDATE jobs SET created_at = created_at {earlier};
             UPDATE documents SET created_at = created_at {earlier};
             UPDATE documents SET as4_timestamp = as4_timestamp {earlier} WHERE id = '{id}';
             UPDATE tdd_attempts SET as4_timestamp = as4_timestamp {earlier} WHERE {of_it}"
        ),
    )
    .await;
    f.peer.set(Fault::None);
    f.c5.set(Fault::None);
    let repeated = "SELECT count(*) FROM documents
                     WHERE direction = 'outbound' AND receipt IS NOT NULL AND tdd_receipt IS NOT NULL";
    env.until("repeated", async || env.count(repeated).await == 1).await;
    let got = env.get(&b, "/v1/documents?direction=inbound").await.1["items"][0]["id"].as_str().unwrap().to_string();
    env.call(&b, reqwest::Method::POST, &format!("/v1/documents/{got}/acknowledge"), None).await;
    env.until("confirmed", async || env.doc(&a, &id).await["state"] == "delivered").await;
    let report = measured_first(&f.direct).await;
    // (The third is the answer to the buyer's report.)
    assert_eq!(level(&report, "ae-mls-received"), Some((3, 1, Some(false))), "{report:#}");
    for breach in of(&report, "ae-mls-received").unwrap()["breaches"].as_array().unwrap() {
        assert!(breach["document_id"] == json!(id) && breach["seconds"].as_f64().unwrap() > 614.0, "{breach}");
    }

    // Corner 5 refuses the report about one invoice, and another one fails as the buyer's access point is away for
    // long.
    let reaches = async |id: &str, state: &str, fta: &str| {
        env.until(&format!("{state}, {fta}"), async || {
            let d = env.doc(&a, id).await;
            d["state"] == state && d["fta_state"] == fta
        })
        .await;
    };
    env.c5.refuse.store(true, Relaxed);
    let refused = submitted(&env, &a, 2).await;
    reaches(&refused, "sent", "failed").await;
    env.c5.refuse.store(false, Relaxed);
    f.peer.set(Fault::Down);
    let undelivered = submitted(&env, &a, 3).await;
    reaches(&undelivered, "validated", "accepted").await;
    exec(
        &f.direct,
        "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE kind = 'send' AND done_at IS NULL",
    )
    .await;
    reaches(&undelivered, "failed", "withdrawn").await;
    f.peer.set(Fault::None);
    // The operator sends both again, one at once and one after three days: the clock is that of the new sending.
    for (id, ago) in [(&refused, 0), (&undelivered, 3)] {
        let old = format!("SET as4_timestamp = now() - interval '{ago} days'");
        let of_both =
            format!("UPDATE documents {old} WHERE id = '{id}'; UPDATE tdd_attempts {old} WHERE document_id = '{id}'");
        exec(&f.direct, &of_both).await;
        let clocks = async || -> (Option<OffsetDateTime>, Option<OffsetDateTime>) {
            let sql =
                "SELECT as4_timestamp, (SELECT as4_timestamp FROM tdd_attempts WHERE instance_id = tdd_instance_id)
                         FROM documents WHERE id = $1::uuid";
            sqlx::query_as(sql).bind(id).fetch_one(&f.direct).await.unwrap()
        };
        let (document, report) = clocks().await;
        fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(id)).await.unwrap();
        // (Its client may hear of a delay before it goes out: `delay`.)
        let told = "UPDATE documents SET delayed_at = now(), send_tried_at = now() WHERE id =";
        exec(&f.direct, &format!("{told} '{id}'")).await;
        reaches(id, "sent", "accepted").await;
        let now = clocks().await;
        assert!(now.1 > report && (now.0 > document) == (id == &undelivered), "{ago}: {document:?} {report:?} {now:?}");
    }

    // Another one had arrived all the same, and its receiver says so when it is about to go out again: after three days,
    // whatever goes out later.
    f.peer.set(Fault::Down);
    let confirmed = submitted(&env, &a, 4).await;
    reaches(&confirmed, "validated", "accepted").await;
    let last = "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE kind = 'send' AND done_at IS NULL";
    exec(&f.direct, last).await;
    reaches(&confirmed, "failed", "withdrawn").await;
    f.peer.set(Fault::None);
    let old = "UPDATE documents SET as4_timestamp = now() - interval '3 days' WHERE id =";
    exec(&f.direct, &format!("{old} '{confirmed}'")).await;
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&confirmed)).await.unwrap();
    let instance = format!("SELECT sbdh_instance_id FROM documents WHERE id = '{confirmed}'");
    let instance: String = sqlx::query_scalar(sqlx::AssertSqlSafe(instance)).fetch_one(&f.direct).await.unwrap();
    let ours =
        peppol::cert::Credentials::from_pem(&env.ap_cert_pem, env.st.cfg.ap_key_pem.as_deref().unwrap()).unwrap();
    let (h, mls) = mls_message("000001", &instance, Code::Accepted);
    assert_eq!(env.as4_send(&ours, &h, &mls, &new_message_id()).await.0, 200);
    let sent = format!("SELECT count(*) FROM documents WHERE id = '{confirmed}' AND receipt IS NOT NULL");
    env.until("sent again", async || env.count(&sent).await == 1).await;
    let late = format!(
        "SELECT count(*) FROM documents WHERE id = '{confirmed}' AND mls_received_at > as4_timestamp + interval '2 days'"
    );
    assert_eq!(env.count(&late).await, 1);
}

/// "M1 ... is part of the AS4 message received by C3" (7.2): an attempt that finds nobody there starts no clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attempt_that_reaches_nobody_starts_no_clock() {
    // The ports of the buyer's access point and of corner 5, taken, but nobody listens yet.
    let closed = || {
        let s = tokio::net::TcpSocket::new_v4().unwrap();
        s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        s
    };
    let (buyers, c5) = (closed(), closed());
    let elsewhere = |c: &mut fiscenvo_asp::config::Config| {
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut known: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for (who, port) in [(BUYER, &buyers), ("0242:000773", &c5)] {
            known[who]["url"] = json!(format!("http://{}/as4", port.local_addr().unwrap()));
        }
        std::fs::write(path, known.to_string()).unwrap();
    };
    let env = need_db!(setup_with("lv_nobody", elsewhere).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    submitted(&env, &a, 1).await;
    let in_vain = "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND last_error LIKE '%AS4 POST%'";
    env.until("tried in vain", async || env.count(in_vain).await == 2).await;
    let begun = "SELECT count(*) FROM documents d JOIN tdd_attempts r ON r.document_id = d.id
                  WHERE d.send_tried_at IS NOT NULL AND r.dispatched_at IS NOT NULL";
    assert_eq!(env.count(&format!("{begun} AND d.as4_timestamp IS NULL AND r.as4_timestamp IS NULL")).await, 1);

    serve(buyers.listen(64).unwrap(), fiscenvo_asp::ap::as4_router(env.st.clone()));
    serve(c5.listen(64).unwrap(), env.c5.clone().router());
    exec(&env.st.db, "UPDATE jobs SET run_at = now() WHERE done_at IS NULL").await;
    let there = format!("{begun} AND d.receipt IS NOT NULL AND r.receipt IS NOT NULL");
    env.until("there", async || env.count(&there).await == 1).await;
    let clocks = "d.as4_timestamp > d.send_tried_at AND r.as4_timestamp > d.send_tried_at";
    assert_eq!(env.count(&format!("{there} AND {clocks}")).await, 1);
}

/// Peppol allows two seconds from the last byte to our receipt. What takes longer is counted and kept with the document.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receipt_that_takes_longer_than_two_seconds_is_a_breach() {
    let (env, f) = need_db!(setup_faulty("lv_receipt", |c| c.fta_reporting = false).await);
    env.seller_and_buyer().await;
    let send = async || {
        let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
        let (code, answer) = env.as4_send(&env.c5.creds, &h, &invoice(1), &new_message_id()).await;
        assert!(code == 200 && answer.contains("Receipt"), "{answer}");
        h.instance_id
    };
    let first = send().await;
    // (One already, where the machine is busy.)
    let late = || env.st.metrics.as4_receipts_late.load(Relaxed) as i64;
    let before = late();
    let kept = async |id: &str| -> Option<i32> {
        let kept = "SELECT receipt_ms FROM documents WHERE sbdh_instance_id = $1";
        sqlx::query_scalar(kept).bind(id).fetch_one(&f.direct).await.unwrap()
    };
    if before > 0 {
        env.until("kept", async || kept(&first).await.is_some()).await;
    }
    let of_first = kept(&first).await;
    // Corner 5's word on its report: a message of its own.
    let reported = "UPDATE documents SET tdd_instance_id = 'its report' WHERE sbdh_instance_id = $1";
    sqlx::query(reported).bind(&first).execute(&f.direct).await.unwrap();
    let (h, mls) = mls_message("000773", "its report", peppol::mls::Code::Accepted);
    f.db.set(Fault::Latency(Duration::from_millis(100)));
    let (code, answer) = env.as4_send(&env.c5.creds, &h, &mls, &new_message_id()).await;
    assert!(code == 200 && answer.contains("Receipt"), "{answer}");
    f.db.set(Fault::Latency(Duration::from_millis(250)));
    let slow = send().await;
    f.db.set(Fault::None);
    env.until("kept", async || kept(&slow).await.is_some_and(|ms| ms > 2000)).await;
    assert_eq!((late(), kept(&first).await), (before + 2, of_first));
    let report = measured_first(&f.direct).await;
    assert_eq!(level(&report, "receipt"), Some((2, 1 - before, Some(false))), "{report:#}");
}

/// Its clock is no reason to refuse a sender's message, and must not keep the operator from the month's report either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sender_whose_clock_makes_no_sense_gets_its_receipt_and_is_not_measured() {
    let env = need_db!(setup_with("lv_clock", |c| c.fta_reporting = false).await);
    env.seller_and_buyer().await;
    // (The last two are no times of the calendar once they are in UTC.)
    for clock in ["yesterday", "9999-12-31T23:59:59-00:01", "0000-01-01T00:00:00+00:01"] {
        let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
        let sbd = peppol::sbdh::wrap(&h, &invoice(1));
        let (code, answer) = env.as4_send_at(&env.c5.creds, &h, sbd.as_bytes(), &new_message_id(), clock.into()).await;
        assert!(code == 200 && answer.contains("Receipt"), "{clock}: {code} {answer}");
    }
    let report = measured_first(&env.st.db).await;
    assert_eq!((&report["documents"], level(&report, "mls-sent")), (&json!(3), Some((0, 0, None))), "{report:#}");
    assert_eq!(report["documents_not_measured"], 3, "{report:#}");
}

// ---------------------------------------------------------------------------------------------------------------
// A document that has no receipt ten minutes after its sending began

/// As if the sending had begun so much earlier; the `send` job sleeps on for hours.
async fn later(db: &PgPool, minutes: f64) {
    let by = format!("make_interval(secs => {})", minutes * 60.0);
    exec(
        db,
        &format!(
            "UPDATE documents SET created_at = created_at - {by}, send_tried_at = send_tried_at - {by}, delayed_at = delayed_at - {by};
             UPDATE jobs SET created_at = created_at - {by}, first_attempt_at = first_attempt_at - {by},
                    run_at = CASE WHEN kind = 'send' THEN now() + interval '5 hours' ELSE run_at - {by} END
              WHERE kind IN ('send', 'delay') AND done_at IS NULL"
        ),
    )
    .await;
}

/// The details of a document's `delayed` events.
async fn told(env: &Env, key: &str, id: &str) -> Vec<String> {
    let d = env.doc(key, id).await;
    let events = d["events"].as_array().unwrap().iter().filter(|e| e["event"] == "delayed");
    events.map(|e| e["detail"].as_str().unwrap().to_string()).collect()
}

async fn submitted(env: &Env, key: &str, n: u32) -> String {
    let (code, d) = env.submit(key, &invoice(n), None).await;
    assert_eq!(code, 202, "{d}");
    d["id"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_hears_of_a_delay_once_and_in_time_although_the_job_sleeps_longer() {
    let (env, f) = need_db!(setup_faulty("lv_delay", |c| c.fta_reporting = false).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    assert_eq!(env.call(&a, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await.0, 200);
    f.peer.set(Fault::Down);
    let id = submitted(&env, &a, 1).await;
    jobs::run_due(&env.st).await.unwrap();
    // The next attempt is hours away. Nothing is said after eight and a half minutes.
    later(&f.direct, 8.5).await;
    jobs::run_due(&env.st).await.unwrap();
    assert!(told(&env, &a, &id).await.is_empty(), "too early");
    assert!(env.doc(&a, &id).await["delay"].is_null());
    // At nine they are told, with a minute left for the webhook.
    later(&f.direct, 0.5).await;
    jobs::run_due(&env.st).await.unwrap();
    let said = told(&env, &a, &id).await;
    assert_eq!(said.len(), 1, "told");
    assert!(
        said[0].starts_with("not delivered yet: the receiver's access point POP000001 does not answer"),
        "{said:?}"
    );
    let next: OffsetDateTime =
        sqlx::query_scalar("SELECT run_at FROM jobs WHERE kind = 'send'").fetch_one(&f.direct).await.unwrap();
    let next = fiscenvo_asp::rfc3339(next);
    assert!(said[0].ends_with(&format!("; the next attempt is at {}Z", &next[..19])), "{said:?} {next}");
    let d = env.doc(&a, &id).await;
    assert_eq!((&d["state"], &d["status"]), (&json!("validated"), &json!("submitted")));
    assert_eq!(d["delay"]["next_attempt_at"], json!(next), "{d}");
    // Neither says where the access point is, nor what the network said.
    let shown = format!("{said:?}{}", d["delay"]);
    assert!(!["http", "127.0.0.1", "AS4", "refused", "error sending"].iter().any(|w| shown.contains(w)), "{shown}");
    assert!(env.get(&a, "/v1/documents").await.1["items"][0].get("delay").is_none(), "not in a list");
    env.until("the webhook", async || {
        env.hooks.lock().unwrap().iter().any(|(_, body)| {
            let v: Value = serde_json::from_slice(body).unwrap();
            v["data"]["event"] == "delayed" && v["data"]["id"] == json!(id) && v["data"]["detail"] == json!(said[0])
        })
    })
    .await;
    // One that is overdue, as every worker is busy, is due now and not some minutes ago.
    exec(&f.direct, "UPDATE jobs SET run_at = now() - interval '5 minutes' WHERE kind = 'send'").await;
    let next = env.doc(&a, &id).await["delay"]["next_attempt_at"].as_str().unwrap().to_string();
    let next = OffsetDateTime::parse(&next, &time::format_description::well_known::Rfc3339).unwrap();
    assert!(next > OffsetDateTime::now_utc() - Duration::from_secs(60), "{next}");
    // Once, however often it fails after that.
    for _ in 0..3 {
        exec(&f.direct, "UPDATE jobs SET run_at = now() WHERE done_at IS NULL AND kind IN ('send', 'delay')").await;
        jobs::run_due(&env.st).await.unwrap();
        later(&f.direct, 20.0).await;
    }
    assert_eq!(told(&env, &a, &id).await.len(), 1);
    // Nor when an attempt ends, or goes on for long, just as the client is being told: it does not see that yet, and
    // has another job watch.
    exec(
        &f.direct,
        "INSERT INTO jobs (kind, ref_id, max_attempts, client_id)
         SELECT kind, ref_id, max_attempts, client_id FROM jobs WHERE kind = 'delay' LIMIT 1",
    )
    .await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'delay' AND done_at IS NULL").await, 0);
    assert_eq!(told(&env, &a, &id).await.len(), 1);
    let gauge = fiscenvo_asp::metrics::queue(&f.direct, Duration::ZERO, Duration::ZERO).await.unwrap();
    assert_eq!(gauge.documents_delayed, 1, "the operator has to look into it");
    let report = measured_first(&f.direct).await;
    assert_eq!(level(&report, "client-told"), Some((1, 1, Some(true))), "{report:#}");
    // It arrives: the delay is over.
    f.peer.set(Fault::None);
    env.until("sent", async || env.doc(&a, &id).await["state"] == "sent").await;
    assert!(env.doc(&a, &id).await["delay"].is_null());
}

/// The receiver takes the message and never answers, and the attempt goes on past the ten minutes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_hears_of_a_delay_while_the_attempt_hangs() {
    let (env, f) = need_db!(
        setup_faulty("lv_hangs", |c| {
            c.fta_reporting = false;
            c.http_timeout = Duration::from_secs(300);
            c.cluster.job_lease = Duration::from_secs(6);
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let (silent, _) = bind().await;
    *f.peer.upstreams.lock().unwrap() = vec![silent.local_addr().unwrap()];
    let id = submitted(&env, &a, 1).await;
    exec(&f.direct, "UPDATE jobs SET created_at = created_at - interval '9 minutes 10 seconds'").await;
    let st = env.st.clone();
    let hangs = tokio::spawn(async move { jobs::run_due(&st).await });
    while env.count("SELECT count(*) FROM jobs WHERE locked_until IS NOT NULL").await == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut said = vec![];
    for _ in 0..200 {
        jobs::run_due(&env.st).await.unwrap();
        said = told(&env, &a, &id).await;
        if !said.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!hangs.is_finished(), "the attempt is still under way");
    let expected =
        "not delivered yet: the receiver's access point has not taken it yet; it is being tried at this moment";
    assert_eq!(said, [expected]);
    assert!(env.doc(&a, &id).await["delay"]["next_attempt_at"].is_null());
    hangs.abort();
}

/// The receiver's access point has as many of our messages as it may, so this one has not even been tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_hears_of_a_document_that_waits_behind_others() {
    let env = need_db!(setup_with("lv_behind", |c| c.fta_reporting = false).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    exec(
        &env.st.db,
        "INSERT INTO quota_slots (key, slot, holder, expires_at)
         SELECT 'send:POP000001', s, gen_random_uuid(), now() + interval '10 minutes' FROM generate_series(0, 15) s",
    )
    .await;
    let id = submitted(&env, &a, 1).await;
    jobs::run_due(&env.st).await.unwrap();
    let watched = "SELECT count(*) FROM jobs WHERE kind = 'delay'";
    assert_eq!(env.count(watched).await, 0, "a moment behind others costs nothing");
    exec(&env.st.db, "UPDATE jobs SET created_at = created_at - interval '9 minutes', run_at = now()").await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.count(watched).await, 1);
    jobs::run_due(&env.st).await.unwrap();
    let said = told(&env, &a, &id).await;
    assert!(said.len() == 1 && said[0].contains("has not taken it yet; the next attempt is at "), "{said:?}");
    exec(&env.st.db, "DELETE FROM quota_slots").await;
    env.until("sent", async || env.doc(&a, &id).await["state"] == "sent").await;
}

/// What arrives in time, is refused or given up is no delay; what the operator has sent anew may be one again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_hears_of_a_delay_that_is_over_and_a_new_sending_has_its_own() {
    let (env, f) = need_db!(setup_faulty("lv_over", |c| c.fta_reporting = false).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    f.peer.set(Fault::Down);
    let (arrives, fails) = (submitted(&env, &a, 1).await, submitted(&env, &a, 2).await);
    let confirmed = submitted(&env, &a, 3).await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'delay' AND done_at IS NULL").await, 3);
    let this = |id: &str, set: &str| {
        format!("UPDATE jobs SET {set} WHERE kind = 'send' AND ref_id = '{id}' AND done_at IS NULL")
    };
    // Its receiver's status message has come, and only the receipt is missing.
    exec(&f.direct, &format!("UPDATE documents SET state = 'delivered' WHERE id = '{confirmed}'")).await;
    exec(&f.direct, &this(&confirmed, "wake_from = 'infinity'")).await;
    exec(&f.direct, &this(&fails, "max_attempts = attempts + 1, run_at = now()")).await;
    exec(&f.direct, &this(&arrives, "run_at = now() + interval '1 hour'")).await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&a, &fails).await["state"], "failed");
    f.peer.set(Fault::None);
    exec(&f.direct, &this(&arrives, "run_at = now()")).await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&a, &arrives).await["state"], "sent");
    later(&f.direct, 10.0).await;
    jobs::run_due(&env.st).await.unwrap();
    for id in [&arrives, &fails, &confirmed] {
        assert!(told(&env, &a, id).await.is_empty(), "{}", env.doc(&a, id).await);
    }
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'delay' AND done_at IS NULL").await, 0);
    // Once told, then given up, and sent again by the operator.
    f.peer.set(Fault::Down);
    let retry = async || {
        fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&fails)).await.unwrap();
        jobs::run_due(&env.st).await.unwrap();
    };
    retry().await;
    later(&f.direct, 9.0).await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(told(&env, &a, &fails).await.len(), 1);
    exec(&f.direct, &this(&fails, "max_attempts = attempts + 1, run_at = now()")).await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&a, &fails).await["state"], "failed");
    retry().await;
    assert!(env.doc(&a, &fails).await["delay"].is_null(), "a new sending");
    later(&f.direct, 9.0).await;
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(told(&env, &a, &fails).await.len(), 2);
}

/// A month's report says of what has happened the same before and after the operator has done something about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_has_happened_stays_measured_whatever_the_operator_does_about_it() {
    let (env, f) = need_db!(setup_faulty("lv_stays", |c| c.fta_reporting = false).await);
    let ((_, a), (_, b)) = env.seller_and_buyer().await;
    let command = async |cmd: &str, args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        fiscenvo_asp::cli::command(&env.st, cmd, &args).await.unwrap();
    };
    // Two buyers' access points are away. One client is told after nine minutes, the other one after eleven and a half.
    f.peer.set(Fault::Down);
    let (in_time, late) = (submitted(&env, &a, 1).await, submitted(&env, &a, 2).await);
    jobs::run_due(&env.st).await.unwrap();
    later(&f.direct, 9.0).await;
    let tell = |id: &str, at: &str| format!("UPDATE jobs SET run_at = {at} WHERE kind = 'delay' AND ref_id = '{id}'");
    exec(&f.direct, &tell(&late, "now() + interval '1 hour'")).await;
    jobs::run_due(&env.st).await.unwrap();
    later(&f.direct, 2.5).await;
    exec(&f.direct, &tell(&late, "now()")).await;
    exec(&f.direct, "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE kind = 'send'").await;
    env.until("given up", async || {
        env.count("SELECT count(*) FROM documents WHERE state = 'failed' AND delayed_at IS NOT NULL").await == 2
    })
    .await;
    // An access point has sent a document and is gone, and our status message went out after twenty-five minutes.
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h, &invoice(3), &new_message_id()).await.0, 200);
    let received: Uuid =
        sqlx::query_scalar("SELECT id FROM documents WHERE direction = 'inbound'").fetch_one(&f.direct).await.unwrap();
    f.c5.set(Fault::Down);
    // (All of them were stored in the same month.)
    exec(
        &f.direct,
        "UPDATE documents SET as4_timestamp = as4_timestamp - interval '25 minutes' WHERE direction = 'inbound';
         UPDATE documents SET created_at = now() - interval '1 hour'",
    )
    .await;
    env.call(&b, reqwest::Method::POST, &format!("/v1/documents/{received}/acknowledge"), None).await;
    jobs::run_due(&env.st).await.unwrap();

    let before = measured_first(&f.direct).await;
    for (name, counts) in [("client-told", (2, 1)), ("mls-sent", (1, 0)), ("ae-mls-sent", (1, 0))] {
        assert_eq!(level(&before, name), Some((counts.0, counts.1, Some(false))), "{name}: {before:#}");
    }
    assert!(of(&before, "ae-mls-sent").unwrap()["breaches"][0]["first_attempt_at"].is_string(), "{before:#}");
    command("mls-end", &[&received.to_string(), "gone for good"]).await;
    f.peer.set(Fault::None);
    for id in [&in_time, &late] {
        command("document-retry", &[id]).await;
        env.until("sent after all", async || env.doc(&a, id).await["state"] == "sent").await;
    }
    let after = measured_first(&f.direct).await;
    for name in ["client-told", "mls-sent", "ae-mls-sent"] {
        assert_eq!(of(&before, name), of(&after, name), "{name}");
    }
    // And once more, as if the second sending had failed like the first, and its client heard of it at once.
    let failed = "state = 'failed', receipt = NULL, sent_at = NULL, delayed_at = send_tried_at";
    exec(&f.direct, &format!("UPDATE documents SET {failed} WHERE id = '{late}'; DELETE FROM peer_acceptances")).await;
    command("document-retry", &[&late]).await;
    assert_eq!(level(&measured_first(&f.direct).await, "client-told"), Some((3, 2, Some(false))));
}
