//! What becomes of a report when its document does not reach its receiver: given up, cancelled by its issuer, or confirmed
//! after all, for each authority that takes reports over Peppol; and a buyer who is not on Peppol, told before anything is
//! stored. A document that the receiver refuses is in tests/pasr_edec.rs and tests/corner5.rs.
mod common;

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use common::samples::{SAMPLES, SLOVAK, Sample};
use common::*;
use fiscenvo_asp::fake_peer::FakePeer;
use fiscenvo_asp::ubl::Kind;
use peppol::cert::Credentials;
use peppol::mls::Code;
use peppol::sbdh;
use peppol::testpki::self_signed;
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

struct World {
    env: Env,
    /// The access point of every buyer.
    c3: FakePeer,
    key: String,
}

fn omani() -> &'static Sample {
    SAMPLES.iter().find(|s| s.spec == "pint-om" && !s.self_billed).unwrap()
}

fn document(country: &str, n: u32) -> String {
    match country {
        "AE" => invoice(n),
        "OM" => omani().document(Kind::Invoice, n).unwrap(),
        _ => SLOVAK.document(Kind::Invoice, n).unwrap(),
    }
}

/// A seller in each of the three countries, their buyers at another access point, and every authority's corner 5.
async fn world(schema: &str) -> Option<World> {
    world_with(schema, |_| {}).await
}

async fn world_with(schema: &str, change: impl FnOnce(&mut fiscenvo_asp::config::Config)) -> Option<World> {
    let (cert, key) = self_signed("POP000333");
    let c3 = FakePeer::new(Credentials::from_pem(&cert, &key).unwrap(), None);
    let (l, url) = bind().await;
    serve(l, c3.clone().router());
    let international = international().await;
    let env = setup_with(schema, |c| {
        change(c);
        international(c);
        c.specifications = fiscenvo_asp::spec::parse_list(["pint-ae", "pint-om", "bis-billing-3"].into_iter()).unwrap();
        c.c5 = ["AE", "OM", "SK"].map(|country| (country, "0242:000773".to_string())).into();
        let endpoints = fiscenvo_asp::corner5::AUTHORITIES.iter().flat_map(|a| a.report_only);
        c.report_only_endpoints = endpoints.map(|e| e.to_string()).collect();
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for buyer in [BUYER, omani().buyer.endpoint, SLOVAK.buyer.endpoint] {
            peers[buyer] = json!({ "url": format!("{url}/as4"), "cert_pem": cert });
        }
        std::fs::write(path, peers.to_string()).unwrap();
    })
    .await?;
    let (client, key) = env.client("Seller", ALL).await;
    env.registered(client, SELLER).await;
    for s in [&SLOVAK, omani()] {
        let id = env.registered(client, s.seller.endpoint).await;
        sqlx::query("UPDATE participants SET country = $2, specifications = ARRAY[$3] WHERE id = $1")
            .bind(id)
            .bind(s.seller.country)
            .bind(s.spec)
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    Some(World { env, c3, key })
}

impl World {
    async fn accepted(&self, xml: &str) -> String {
        let (code, v) = self.env.submit(&self.key, xml, None).await;
        assert_eq!(code, 202, "{v}");
        v["id"].as_str().unwrap().into()
    }

    async fn reaches(&self, id: &str, state: &str, fta: &str) -> Value {
        self.env
            .until(&format!("{state}, {fta}"), async || {
                let d = self.env.doc(&self.key, id).await;
                d["state"] == state && d["fta_state"] == fta
            })
            .await;
        self.env.doc(&self.key, id).await
    }

    /// The buyers' access point does not answer (or does again).
    fn down(&self, down: bool) {
        self.c3.down.store(down, Relaxed);
    }

    /// Corner 5's answer to the reports from now on.
    fn verdict(&self, code: Option<Code>) {
        *self.env.c5.verdict.lock().unwrap() = code;
    }

    async fn sql(&self, statement: &'static str, id: &str) {
        sqlx::query(statement).bind(Uuid::parse_str(id).unwrap()).execute(&self.env.st.db).await.unwrap();
    }

    /// The SBDH id of the transmission in `column` of the document.
    async fn instance(&self, id: &str, column: &'static str) -> String {
        let sql = format!("SELECT {column} FROM documents WHERE id = $1::uuid");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(id).fetch_one(&self.env.st.db).await.unwrap()
    }

    /// A status message about it, from `peer`.
    async fn say(&self, instance: &str, peer: &FakePeer, code: Code) {
        let spid = fiscenvo_asp::pipeline::spid_from_cn(&peer.creds.cert.common_name().unwrap());
        let (h, mls) = mls_message(&spid, instance, code);
        assert_eq!(self.env.as4_send(&peer.creds, &h, &mls, &new_message_id()).await.0, 200);
    }

    async fn answer(&self, id: &str, column: &'static str, peer: &FakePeer, code: Code) {
        self.say(&self.instance(id, column).await, peer, code).await;
    }

    /// The document's report or its withdrawal is the one with this SBDH id, and has its receipt.
    async fn has_evidence(&self, id: &str, part: &'static str, instance: &str) {
        let column = if part == "tdd" { "tdd_instance_id" } else { "tdd_withdraw_instance_id" };
        assert_eq!(self.instance(id, column).await, instance);
        let get = self.env.http.get(format!("{}/v1/documents/{id}/evidence?part={part}", self.env.api));
        let receipt = get.bearer_auth(&self.key).send().await.unwrap();
        assert_eq!(receipt.status().as_u16(), 200, "{}", receipt.text().await.unwrap());
    }

    /// One round of the workers beside the test, which does not wait for it.
    fn worker(&self) -> tokio::task::JoinHandle<usize> {
        let st = self.env.st.clone();
        tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&st).await.unwrap() })
    }

    /// Without running anything.
    async fn becomes(&self, id: &str, field: &str, value: &str) {
        for _ in 0..500 {
            if self.env.doc(&self.key, id).await[field] == value {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{field} does not become {value}: {}", self.env.doc(&self.key, id).await);
    }

    /// Waits until somebody waits for what `tx` has locked. (Not a test beside this one that builds an index: that waits for
    /// every transaction there is.)
    async fn waited_for(&self, tx: &mut sqlx::PgConnection) {
        let waits = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND locktype <> 'virtualxid'
                                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))";
        for _ in 0..500 {
            if sqlx::query_scalar(waits).fetch_one(&mut *tx).await.unwrap() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("nobody waits");
    }

    async fn receiver_says(&self, id: &str, code: Code) {
        self.answer(id, "sbdh_instance_id", &self.c3, code).await;
    }

    async fn cancel(&self, id: &str) -> (u16, String) {
        let body = Some(json!({ "reason": "wrong buyer" }));
        let (code, v) = self.env.call(&self.key, M::POST, &format!("/v1/documents/{id}/cancel"), body).await;
        (code, v.to_string())
    }

    /// The operator's `document-retry`.
    async fn retry(&self, id: &str) -> Result<(), String> {
        fiscenvo_asp::cli::command(&self.env.st, "document-retry", &[id.to_string()]).await
    }

    /// The same for a selection: which documents it has queued, and which of their jobs.
    async fn bulk(&self, selection: &[&str]) -> Vec<(String, Value)> {
        let args: Vec<String> = [selection, &["--yes", "--json"]].concat().iter().map(|a| a.to_string()).collect();
        let done = fiscenvo_asp::ops::cli(&self.env.st, "document-retry", &args, "operator").await.unwrap();
        let done: Value = serde_json::from_str(&done).unwrap();
        let queued = done["queued"].as_array().unwrap().iter();
        queued.map(|q| (q["document"].as_str().unwrap().to_string(), q["jobs"].clone())).collect()
    }

    /// The reports corner 5 has about this document, in their order: the letters of their type codes, and their UUIDs (the
    /// UAE's have none of their own: the first one in them is the invoice's).
    async fn reported(&self, id: &str) -> (String, Vec<String>) {
        let this = self.marks(id).await;
        let of = |xml: &str, tag: &str| {
            let from = xml.find(&format!(":{tag}>")).unwrap() + tag.len() + 2;
            xml[from..from + xml[from..].find('<').unwrap()].to_string()
        };
        let all = self.env.c5.received.lock().unwrap().clone();
        let reports =
            all.iter().filter(|sbd| this.iter().all(|m| sbd.contains(m))).map(|sbd| sbdh::parse(sbd).unwrap().1);
        reports
            .map(|xml| {
                let slovak = xml.contains("TaxDataTypeCode>");
                (of(&xml, if slovak { "TaxDataTypeCode" } else { "DocumentTypeCode" }), of(&xml, "UUID"))
            })
            .unzip()
    }

    /// How many times the buyers' access point has got this document.
    async fn arrived(&self, id: &str) -> usize {
        let this = self.marks(id).await;
        self.c3.received.lock().unwrap().iter().filter(|sbd| this.iter().all(|m| sbd.contains(m))).count()
    }

    /// Its number and its seller, as they stand in the document.
    async fn marks(&self, id: &str) -> [String; 2] {
        let d = self.env.doc(&self.key, id).await;
        let seller = d["sender"].as_str().unwrap().split_once(':').unwrap().1;
        [format!(">{}</cbc:ID>", d["number"].as_str().unwrap()), format!(">{seller}</cbc:EndpointID>")]
    }

    /// Some rounds of the workers, for what must not happen.
    async fn rounds(&self) {
        for _ in 0..4 {
            self.env.run_jobs().await;
        }
    }

    /// Reported and not delivered; then its last attempt fails, and nothing else runs.
    async fn given_up(&self, country: &str, n: u32, fta: &str) -> String {
        self.down(true);
        let id = self.accepted(&document(country, n)).await;
        self.reaches(&id, "validated", fta).await;
        self.last_attempt(&id).await;
        self.reaches(&id, "failed", fta).await;
        id
    }

    async fn last_attempt(&self, id: &str) {
        let now = "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE ref_id = $1 AND done_at IS NULL AND kind = 'send'";
        self.sql(now, id).await;
        fiscenvo_asp::jobs::run_due(&self.env.st).await.unwrap();
    }

    /// Corner 5 gets as many messages at once as it may, so that others wait (or again not).
    async fn c5_busy(&self, busy: bool) {
        let statement = if busy {
            "INSERT INTO quota_slots (key, slot, holder, expires_at)
             SELECT 'send:POP000773', s, gen_random_uuid(), now() + interval '10 minutes' FROM generate_series(0, 15) s
             ON CONFLICT (key, slot) DO UPDATE SET expires_at = EXCLUDED.expires_at"
        } else {
            "DELETE FROM quota_slots WHERE key = 'send:POP000773'"
        };
        sqlx::raw_sql(statement).execute(&self.env.st.db).await.unwrap();
    }

    /// Somebody is about to take every turn at corner 5: a worker that has a report ready waits until this is rolled back.
    async fn every_turn_at_c5(&self) -> sqlx::Transaction<'static, sqlx::Postgres> {
        while self.env.count("SELECT count(*) FROM quota_slots WHERE key = 'send:POP000773'").await > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut turns = self.env.st.db.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO quota_slots (key, slot, holder, expires_at)
             SELECT 'send:POP000773', s, gen_random_uuid(), now() FROM generate_series(0, $1 - 1) s",
        )
        .bind(self.env.st.cfg.cluster.peer_send_max_concurrent as i32)
        .execute(&mut *turns)
        .await
        .unwrap();
        turns
    }

    /// All that has become of the document and its report was an hour ago.
    async fn an_hour_ago(&self, id: &str) {
        self.sql("UPDATE documents SET tdd_sent_at = tdd_sent_at - interval '1 hour', updated_at = updated_at - interval '1 hour' WHERE id = $1", id)
            .await;
    }

    /// `document-retry --reports-unanswered`: until when it has counted; how many documents, and why they are left out, if they are.
    async fn unanswered(&self) -> (String, Vec<(Value, String)>) {
        let args = ["--reports-unanswered", "--json"].map(str::to_string);
        let rows = fiscenvo_asp::ops::cli(&self.env.st, "document-retry", &args, "operator").await.unwrap();
        let rows: Vec<Value> = serde_json::from_str(&rows).unwrap();
        let until = rows[0]["until"].as_str().unwrap().to_string();
        let why = |r: &Value| r["left_out"].as_str().unwrap_or_default().to_string();
        (until, rows.iter().map(|r| (r["documents"].clone(), why(r))).collect())
    }

    /// The operator says that corner 5 has not got what it does not answer.
    async fn retry_unanswered(&self, id: &str) -> Result<(), String> {
        self.sql("UPDATE documents SET tdd_sent_at = now() - interval '1 hour', tdd_withdraw_sent_at = now() - interval '1 hour' WHERE id = $1", id).await;
        fiscenvo_asp::cli::command(&self.env.st, "document-retry", &[id.to_string(), "--confirm-c5-missing".into()])
            .await
    }

    async fn events(&self, id: &str) -> String {
        self.env.doc(&self.key, id).await["events"].to_string()
    }
}

/// UAE SA 1.0.5, table 16.3, row 7; Oman the same with its own letter.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_report_of_a_document_that_never_arrives_is_taken_back_and_comes_anew_with_it() {
    let w = need_db!(world("und_back").await);
    for (country, back) in [("AE", "W"), ("OM", "D")] {
        w.down(true);
        let id = w.accepted(&document(country, 1)).await;
        let d = w.reaches(&id, "failed", "withdrawn").await;
        assert_eq!(d["status"], "failed", "{d}");
        let (story, uuids) = w.reported(&id).await;
        assert_eq!((story, &uuids[0]), (format!("S{back}"), &uuids[1]), "{country}");

        // The receiver is back, and so is the document: with a report of its own, as the first one is gone.
        w.down(false);
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "accepted").await;
        let (story, uuids) = w.reported(&id).await;
        assert_eq!((story, w.arrived(&id).await), (format!("S{back}S"), 1), "{country}");
        assert!(country == "AE" || uuids[2] != uuids[0], "{country}: {uuids:?}");

        // Refused now, for good: that report is taken back as well.
        w.receiver_says(&id, Code::Rejected).await;
        w.reaches(&id, "failed", "withdrawn").await;
        let (story, uuids) = w.reported(&id).await;
        assert_eq!((story, &uuids[3]), (format!("S{back}S{back}"), &uuids[2]), "{country}");
        assert!(w.retry(&id).await.unwrap_err().contains("nothing to retry"));
    }
}

/// Sent again before the withdrawal has begun, or before the report itself has arrived: the first report is the only one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_sent_again_at_once_keeps_its_report() {
    let w = need_db!(world("und_kept").await);
    // `accepted`: corner 5 has the report. `failed`: it was down as long as the receiver. `pending`: a worker that was about
    // to report found the document given up.
    for (n, fta) in [(1, "accepted"), (2, "failed"), (3, "pending")] {
        w.down(true);
        w.env.c5.down.store(fta == "failed", Relaxed);
        let id = w.accepted(&document("AE", n)).await;
        if fta == "accepted" {
            w.reaches(&id, "validated", fta).await;
        } else if fta == "pending" {
            w.sql("UPDATE jobs SET done_at = now() WHERE ref_id = $1 AND kind = 'report'", &id).await;
            w.sql("UPDATE documents SET tdd_instance_id = 'built' WHERE id = $1", &id).await;
        }
        if fta == "failed" {
            w.sql("UPDATE jobs SET max_attempts = attempts + 1, run_at = now() + CASE kind WHEN 'send' THEN '1 hour' ELSE '0' END::interval
                    WHERE ref_id = $1 AND done_at IS NULL", &id).await;
            fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
        }
        w.last_attempt(&id).await;
        let d = w.env.doc(&w.key, &id).await;
        assert_eq!((d["state"].as_str(), d["fta_state"].as_str()), (Some("failed"), Some(fta)), "{d}");
        w.down(false);
        w.env.c5.down.store(false, Relaxed);
        w.sql("UPDATE documents SET tdd_instance_id = NULL WHERE id = $1 AND tdd_instance_id = 'built'", &id).await;
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "accepted").await;
        w.rounds().await;
        assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("S", 1), "{fta}");
    }
}

/// Corner 5 may have the report since the first attempt, and its answer is due from there (`levels`). That the document is
/// sent again begins no other report, nor another clock, whatever the job of the report is at.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_on_its_way_keeps_its_clock_when_the_document_is_sent_again() {
    let w = need_db!(world("und_clock").await);
    // It sleeps after its first attempt. Or corner 5 has answered another one, which woke it. Or its worker was stopped
    // during that attempt, and the next one found no turn at corner 5: none counts then.
    let untried = "attempts = 0, first_attempt_at = NULL";
    for (n, now) in [(1, "attempts = 1"), (2, "attempts = 0, woken = 1"), (3, untried)] {
        w.down(true);
        w.env.c5.down.store(true, Relaxed);
        let id = w.accepted(&document("AE", n)).await;
        let clock = async || -> Option<time::OffsetDateTime> {
            let sql = "SELECT max(as4_timestamp) FROM tdd_attempts WHERE document_id = $1::uuid";
            sqlx::query_scalar(sql).bind(&id).fetch_one(&w.env.st.db).await.unwrap()
        };
        w.env.until("its report was tried", async || clock().await.is_some()).await;
        let asleep = format!(
            "UPDATE jobs SET {now}, run_at = now() + interval '1 hour' WHERE ref_id = '{id}' AND kind = 'report'"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(asleep)).execute(&w.env.st.db).await.unwrap();
        w.last_attempt(&id).await;
        w.reaches(&id, "failed", "pending").await;
        let began = clock().await;
        w.down(false);
        w.env.c5.down.store(false, Relaxed);
        w.retry(&id).await.unwrap();
        assert_eq!(clock().await, began, "{now}");
        w.reaches(&id, "sent", "accepted").await;
        assert_eq!((clock().await, w.reported(&id).await.0.as_str()), (began, "S"), "{now}");
    }
}

/// The receiver's access point refuses the message itself (a signed ebMS error) before the report has gone out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_that_never_went_out_is_not_taken_back() {
    let w = need_db!(world("und_none").await);
    w.c3.refuse.store(true, Relaxed);
    let id = w.accepted(&document("AE", 1)).await;
    w.sql("UPDATE jobs SET kind = 'held' WHERE ref_id = $1 AND kind = 'report'", &id).await;
    let d = w.reaches(&id, "failed", "not_required").await;
    assert!(d["events"].to_string().contains("not reported yet"), "{d}");
    w.sql("UPDATE jobs SET kind = 'report' WHERE ref_id = $1 AND kind = 'held'", &id).await;
    w.rounds().await;
    assert_eq!(w.reported(&id).await.0, "");
    w.c3.refuse.store(false, Relaxed);
    w.retry(&id).await.unwrap();
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("S", 1));
}

/// Slovakia (SA 1.2.2 §5.3): the report stands until the document is sent again, corrected or cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slovak_report_stands_while_its_document_waits_for_somebody_to_decide() {
    let w = need_db!(world("und_sk").await);
    w.down(true);
    let mut ids = vec![];
    for n in 1..=3 {
        ids.push(w.accepted(&document("SK", n)).await);
    }
    for id in &ids {
        let d = w.reaches(id, "failed", "accepted").await;
        assert!(d["events"].to_string().contains("stands until the document is sent again"), "{d}");
    }
    w.down(false);
    let [again, cancelled, corrected] = &ids[..] else { unreachable!() };
    w.retry(again).await.unwrap();
    w.reaches(again, "sent", "accepted").await;
    assert_eq!((w.reported(again).await.0.as_str(), w.arrived(again).await), ("S", 1));

    assert_eq!(w.cancel(cancelled).await.0, 202);
    w.reaches(cancelled, "failed", "withdrawn").await;
    assert_eq!((w.reported(cancelled).await.0.as_str(), w.arrived(cancelled).await), ("SD", 0));

    let new = w.accepted(&document("SK", 3).replace("Street 1", "Street 2")).await;
    w.reaches(&new, "sent", "accepted").await;
    assert_eq!(w.env.doc(&w.key, corrected).await["state"], "rejected");
    let (story, uuids) = w.reported(&new).await;
    assert_eq!((story.as_str(), &uuids[0]), ("SR", &uuids[1]));
}

/// `document-retry` for many: a report goes again without its document, a document without the report that corner 5 has
/// refused, and a withdrawal by itself. (For the one document that a person names it is all of it: the tests around
/// this.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bulk_retry_repeats_what_its_selection_says_and_nothing_else() {
    let w = need_db!(world("und_bulk").await);
    w.verdict(None);
    let unanswered = w.given_up("SK", 1, "reported").await;
    w.verdict(Some(Code::Rejected));
    let refused = w.given_up("SK", 2, "rejected").await;
    w.verdict(Some(Code::Accepted));
    w.down(false);

    // Corner 5 says that it does not have the first one's report. Nobody has said anything about its buyer.
    w.an_hour_ago(&unanswered).await;
    let counted = time::OffsetDateTime::now_utc() - time::Duration::MINUTE;
    let counted = counted.format(&time::format_description::well_known::Rfc3339).unwrap();
    let done = w.bulk(&["--reports-unanswered", "--until", &counted, "--confirm-c5-missing"]).await;
    assert_eq!(done, [(unanswered.clone(), json!(["report"]))]);
    w.reaches(&unanswered, "failed", "accepted").await;
    w.rounds().await;
    assert_eq!((w.reported(&unanswered).await.0.as_str(), w.arrived(&unanswered).await), ("SS", 0));

    // Both could not be delivered; what corner 5 has refused is still to be looked at.
    let mut done = w.bulk(&["--failed-since", "2026-01-01"]).await;
    done.sort_by_key(|(id, _)| *id == refused);
    assert_eq!(done, [&unanswered, &refused].map(|id| (id.clone(), json!(["send"]))));
    w.reaches(&unanswered, "sent", "accepted").await;
    w.reaches(&refused, "sent", "rejected").await;
    w.rounds().await;
    assert_eq!((w.reported(&refused).await.0.as_str(), w.arrived(&refused).await), ("S", 1));
    w.retry(&refused).await.unwrap();
    w.reaches(&refused, "sent", "accepted").await;
    assert_eq!(w.reported(&refused).await.0, "SR");

    // Its sending was given up long ago, the withdrawal of its report just now.
    let id = w.given_up("AE", 3, "accepted").await;
    w.env.c5.refuse.store(true, Relaxed);
    let open = "SELECT count(*) FROM jobs WHERE kind = 'report_withdraw' AND done_at IS NULL";
    w.env.until("the withdrawal is given up", async || w.env.count(open).await == 0).await;
    w.sql("UPDATE jobs SET done_at = now() - interval '2 days' WHERE ref_id = $1 AND kind = 'send'", &id).await;
    w.env.c5.refuse.store(false, Relaxed);
    w.down(false);
    let yesterday = (time::OffsetDateTime::now_utc() - time::Duration::DAY).date().to_string();
    assert_eq!(w.bulk(&["--failed-since", &yesterday]).await, [(id.clone(), json!(["report_withdraw"]))]);
    w.reaches(&id, "failed", "withdrawn").await;
    assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("SW", 0));
}

/// Corner 5 was asked about the one that the count had named. Meanwhile somebody sends the other document again, so that its
/// report is not taken back: it counts again, as old as it was, and nobody has asked about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_has_changed_since_the_count_is_not_confirmed_with_it() {
    let w = need_db!(world("und_confirmed").await);
    w.verdict(None);
    let asked = w.accepted(&document("AE", 1)).await;
    w.reaches(&asked, "sent", "reported").await;
    let other = w.given_up("AE", 2, "reported").await;
    for id in [&asked, &other] {
        w.an_hour_ago(id).await;
    }
    let (until, counted) = w.unanswered().await;
    assert_eq!(counted, [(json!(1), String::new()), (json!(1), "its withdrawal is still to go out".into())]);
    w.down(false);
    w.retry(&other).await.unwrap();
    let confirmed = ["--reports-unanswered", "--until", &until, "--confirm-c5-missing"];
    assert_eq!(w.bulk(&confirmed).await, [(asked.clone(), json!(["report"]))]);
    // Nor where it changes between the selection and its turn: it is asked itself, once it is locked.
    let until = time::OffsetDateTime::parse(&until, &time::format_description::well_known::Rfc3339).unwrap();
    let only = fiscenvo_asp::pipeline::Only::Unanswered(until);
    let again = fiscenvo_asp::pipeline::retry_only(&w.env.st, other.parse().unwrap(), true, Some(only), "operator");
    assert_eq!(again.await.unwrap().queued, Vec::<&str>::new());
    w.reaches(&other, "sent", "reported").await;
    // A change has the time at which it began, and a count does not see one that is still going on. So it is one of some
    // seconds ago, and leaves out what has changed since.
    w.sql("UPDATE documents SET updated_at = now() - interval '2 seconds' WHERE id = $1", &other).await;
    let (_, counted) = w.unanswered().await;
    assert!(counted.len() == 1 && counted[0].1.contains("changed since"), "{counted:?}");
    w.sql("UPDATE documents SET updated_at = now() - interval '1 minute' WHERE id = $1", &other).await;
    assert_eq!(w.unanswered().await.1, [(json!(1), String::new())], "the next one names it");
    assert_eq!((w.reported(&other).await.0.as_str(), w.arrived(&other).await), ("S", 1));
}

/// Corner 5 has the withdrawal, or may have it, and does not answer. The operator is too early, and all that the
/// command does is that the next attempt is now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawal_that_the_operator_hurries_is_in_the_audit_log() {
    let w = need_db!(world("und_hurried").await);
    let id = w.given_up("AE", 1, "accepted").await;
    w.env.c5.down.store(true, Relaxed);
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    let waits =
        "SELECT count(*) FROM jobs WHERE kind = 'report_withdraw' AND done_at IS NULL AND last_error IS NOT NULL
                    AND run_at > now()";
    assert_eq!(w.env.count(waits).await, 1);
    let audited = async || -> Vec<Value> {
        let sql = "SELECT detail FROM audit_log WHERE action = 'document.retry' AND target = $1 ORDER BY id";
        sqlx::query_scalar(sql).bind(&id).fetch_all(&w.env.st.db).await.unwrap()
    };
    // For many it only says so.
    assert_eq!(w.bulk(&["--failed-since", "2026-01-01"]).await, []);
    assert_eq!((w.env.count(waits).await, audited().await), (1, vec![]));
    assert!(w.retry(&id).await.unwrap_err().contains("being taken back"));
    let hurried = json!({ "queued": [], "changed": ["report_withdraw"], "confirm_c5_missing": false });
    assert_eq!((w.env.count(waits).await, audited().await), (0, vec![hurried.clone()]));
    // It is due already.
    assert!(w.retry(&id).await.unwrap_err().contains("being taken back"));
    assert_eq!(audited().await, [hurried], "nothing was changed");
    w.env.c5.down.store(false, Relaxed);
    w.reaches(&id, "failed", "withdrawn").await;
}

/// The receiver had it all the time, and only its answers were lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_confirmed_after_it_was_given_up_has_one_report_that_counts() {
    let w = need_db!(world("und_late").await);
    w.down(true);
    // Before the withdrawal has begun: the report stands.
    let id = w.accepted(&document("AE", 1)).await;
    w.reaches(&id, "validated", "accepted").await;
    w.env.until("given up", async || w.env.doc(&w.key, &id).await["state"] == "failed").await;
    w.receiver_says(&id, Code::Accepted).await;
    w.rounds().await;
    w.reaches(&id, "delivered", "accepted").await;
    assert_eq!(w.reported(&id).await.0, "S");

    // After it: a new one.
    let id = w.accepted(&document("AE", 2)).await;
    w.reaches(&id, "failed", "withdrawn").await;
    w.receiver_says(&id, Code::Accepted).await;
    w.reaches(&id, "delivered", "accepted").await;
    assert_eq!(w.reported(&id).await.0, "SWS");

    // In the middle of it: a new one once corner 5 has confirmed the withdrawal. Nothing is sent again meanwhile.
    let id = w.accepted(&document("AE", 3)).await;
    w.reaches(&id, "validated", "accepted").await;
    w.verdict(None);
    w.reaches(&id, "failed", "reported").await;
    assert!(w.retry(&id).await.unwrap_err().contains("being taken back"));
    w.receiver_says(&id, Code::Accepted).await;
    w.rounds().await;
    w.reaches(&id, "delivered", "reported").await;
    assert_eq!(w.reported(&id).await.0, "SW");
    w.verdict(Some(Code::Accepted));
    w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Accepted).await;
    w.reaches(&id, "delivered", "accepted").await;
    assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("SWS", 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_issuer_gives_up_a_document_that_has_not_arrived() {
    let w = need_db!(world("und_cancel").await);
    for (country, back) in [("AE", "W"), ("OM", "D"), ("SK", "D")] {
        w.down(true);
        let id = w.accepted(&document(country, 1)).await;
        w.reaches(&id, "validated", "accepted").await;
        // Not under the hands of a worker that is sending it.
        w.sql("UPDATE jobs SET locked_until = now() + interval '1 minute' WHERE ref_id = $1 AND kind = 'send'", &id)
            .await;
        let (code, v) = w.cancel(&id).await;
        assert!(code == 409 && v.contains("being sent at this moment"), "{country}: {code} {v}");
        w.sql("UPDATE jobs SET locked_until = NULL WHERE ref_id = $1 AND kind = 'send'", &id).await;
        let (code, v) = w.cancel(&id).await;
        assert_eq!(code, 202, "{country}: {v}");
        w.down(false);
        w.reaches(&id, "failed", "withdrawn").await;
        w.rounds().await;
        assert_eq!((w.reported(&id).await.0, w.arrived(&id).await), (format!("S{back}"), 0), "{country}");
        assert!(w.retry(&id).await.unwrap_err().contains("nothing to retry"), "{country}");
        let (code, v) = w.cancel(&id).await;
        assert!(code == 409 && v.contains("nothing is left to cancel"), "{country}: {code} {v}");
    }
    // Nobody has to be woken for it.
    let dead = "SELECT count(*) FROM jobs WHERE done_at IS NOT NULL AND last_error IS NOT NULL";
    assert_eq!(w.env.count(dead).await, 0);

    // Delivered, and the status message never comes (UAE SA 1.0.5 §3.1.3): cancelled once it is overdue. In Oman the two
    // access points settle it (SA 1.0.5 §5.6).
    for (country, allowed) in [("AE", true), ("OM", false)] {
        let id = w.accepted(&document(country, 2)).await;
        w.reaches(&id, "sent", "accepted").await;
        let (code, v) = w.cancel(&id).await;
        assert!(code == 409 && v.contains("to say what became of it") == allowed, "{country}: {code} {v}");
        w.sql("UPDATE documents SET sent_at = now() - interval '1 hour' WHERE id = $1", &id).await;
        assert_eq!(w.cancel(&id).await.0, if allowed { 202 } else { 409 }, "{country}");
        if allowed {
            let d = w.reaches(&id, "failed", "withdrawn").await;
            assert!(d["events"].to_string().contains("has to be told: wrong buyer"), "{d}");
        }
    }
    // Given up already, and so for the operator to send again: not any more once its issuer has cancelled it.
    for (country, back) in [("AE", "W"), ("OM", "D")] {
        w.down(true);
        for (n, fta) in [(4, "accepted"), (5, "withdrawn")] {
            let id = w.given_up(country, n, "accepted").await;
            w.reaches(&id, "failed", fta).await;
            let (code, v) = w.cancel(&id).await;
            assert_eq!(code, 202, "{country} {fta}: {v}");
            w.reaches(&id, "failed", "withdrawn").await;
            w.down(false);
            assert!(w.retry(&id).await.unwrap_err().contains("nothing to retry"), "{country} {fta}");
            w.rounds().await;
            assert_eq!((w.reported(&id).await.0, w.arrived(&id).await), (format!("S{back}"), 0), "{country} {fta}");
            // The receiver had it all the same: nothing changes any more, but its issuer hears of it.
            w.receiver_says(&id, Code::Accepted).await;
            w.reaches(&id, "failed", "withdrawn").await;
            let told = w.events(&id).await;
            assert!(told.contains("MLS AP: the receiver has this document, though it was cancelled"), "{told}");
        }
    }
    // Nor somebody else's.
    let (_, other) = w.env.client("Other", ALL).await;
    let id = w.accepted(&document("AE", 3)).await;
    let body = Some(json!({ "reason": "x" }));
    assert_eq!(w.env.call(&other, M::POST, &format!("/v1/documents/{id}/cancel"), body).await.0, 404);
}

/// The number would be taken and the sale reported before the sending finds nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_buyer_who_is_not_on_peppol_is_told_before_anything_is_stored() {
    let w = need_db!(world("und_nobody").await);
    let nobody = [
        (invoice_to(1, "0235:1999999999"), "0235:9900000098"),
        (
            document("OM", 1).replace(omani().buyer.endpoint.split_once(':').unwrap().1, "OM1999999999"),
            "0248:997770000095",
        ),
    ];
    for (xml, instead) in &nobody {
        let (code, v) = w.env.submit(&w.key, xml, Some("a key")).await;
        assert_eq!((code, v["error"].as_str()), (422, Some("receiver_not_on_peppol")), "{v}");
        assert!(v["message"].as_str().unwrap().contains(instead), "{v}");
    }
    w.rounds().await;
    assert_eq!(w.env.count("SELECT count(*) FROM documents").await, 0);
    assert_eq!(w.env.c5.received.lock().unwrap().len(), 0);
    // Under the same number, with the endpoint that the authority has for such a buyer: only reported.
    let id = w.accepted(&nobody[0].0.replace(">1999999999<", ">9900000098<")).await;
    w.reaches(&id, "validated", "accepted").await;
    // In Slovakia the report is due all the same.
    w.accepted(&document("SK", 1).replace(">2020317079<", ">2020317090<")).await;
}

/// The receiver's access point has signed for it, and the storage failed before that was recorded with the document.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_that_was_signed_for_is_not_cancelled() {
    let w = need_db!(world("und_signed").await);
    let broken = "CREATE FUNCTION broken() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'storage'; END $$;
                  CREATE TRIGGER broken BEFORE UPDATE ON documents FOR EACH ROW WHEN (NEW.receipt IS NOT NULL AND OLD.receipt IS NULL)
                      EXECUTE FUNCTION broken()";
    sqlx::raw_sql(broken).execute(&w.env.st.db).await.unwrap();
    let id = w.accepted(&document("AE", 1)).await;
    w.reaches(&id, "validated", "accepted").await;
    w.env.until("signed for", async || w.arrived(&id).await == 1).await;
    let (code, v) = w.cancel(&id).await;
    assert!(code == 409 && v.contains("has signed for it"), "{code} {v}");
    sqlx::raw_sql("DROP TRIGGER broken ON documents").execute(&w.env.st.db).await.unwrap();
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!(w.reported(&id).await.0, "S");
}

/// Corner 5 may answer before the withdrawal goes out, or after the report counts again: it is heard both times.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corner_5_is_heard_about_a_report_that_was_nearly_taken_back() {
    let w = need_db!(world("und_heard").await);
    w.verdict(None);
    for (n, code, fta) in [(1, Code::Accepted, "accepted"), (2, Code::Rejected, "rejected")] {
        // The withdrawal is built, and waits for its turn at corner 5.
        w.c5_busy(true).await;
        w.down(true);
        let id = w.accepted(&document("AE", n)).await;
        w.c5_busy(false).await;
        w.reaches(&id, "validated", "reported").await;
        w.c5_busy(true).await;
        w.last_attempt(&id).await;
        w.rounds().await;
        w.receiver_says(&id, Code::Accepted).await;
        w.c5_busy(false).await;
        w.answer(&id, "tdd_instance_id", &w.env.c5, code).await;
        w.reaches(&id, "delivered", fta).await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, "S", "{fta}");
    }
    for (country, code, fta) in [("AE", Code::Accepted, "accepted"), ("OM", Code::Rejected, "rejected")] {
        let id = w.given_up(country, 3, "reported").await;
        w.answer(&id, "tdd_instance_id", &w.env.c5, code).await;
        w.receiver_says(&id, Code::Accepted).await;
        w.reaches(&id, "delivered", fta).await;
        assert!(w.events(&id).await.contains("counts again"), "{country}");
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, "S", "{country}");
    }
}

/// Corner 5 has the withdrawal and does not answer it, so the operator has it sent again: that one is still to go out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawal_that_corner_5_may_have_is_not_forgotten() {
    let w = need_db!(world("und_unanswered").await);
    for n in [1, 2] {
        w.verdict(Some(Code::Accepted));
        let id = w.given_up("AE", n, "accepted").await;
        w.verdict(None);
        w.reaches(&id, "failed", "reported").await;
        w.retry_unanswered(&id).await.unwrap();
        if n == 1 {
            assert!(w.retry(&id).await.unwrap_err().contains("being taken back"));
        }
        w.receiver_says(&id, Code::Accepted).await;
        w.reaches(&id, "delivered", "reported").await;
        assert_eq!(w.reported(&id).await.0, "SWW");
        w.verdict(Some(Code::Accepted));
        w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Accepted).await;
        w.reaches(&id, "delivered", "accepted").await;
        assert_eq!(w.reported(&id).await.0, "SWWS");
    }
    // Refused, it has taken back nothing: the first report counts for the document that goes out again, or has arrived.
    let id = w.given_up("AE", 3, "accepted").await;
    w.verdict(Some(Code::Rejected));
    w.reaches(&id, "failed", "rejected").await;
    w.down(false);
    w.retry(&id).await.unwrap();
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("SW", 1));
    w.verdict(Some(Code::Accepted));
    let id = w.given_up("AE", 4, "accepted").await;
    w.verdict(None);
    w.reaches(&id, "failed", "reported").await;
    w.receiver_says(&id, Code::Accepted).await;
    w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Rejected).await;
    w.reaches(&id, "delivered", "accepted").await;
    assert_eq!(w.reported(&id).await.0, "SW");
}

/// UAE SA 1.0.5, table 16.3, row 6: what corner 5 has refused it does not have.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_that_corner_5_refused_is_not_taken_back() {
    let w = need_db!(world("und_refused").await);
    for country in ["AE", "OM"] {
        w.verdict(Some(Code::Rejected));
        let id = w.given_up(country, 1, "rejected").await;
        let d = w.reaches(&id, "failed", "not_required").await;
        assert!(d["events"].to_string().contains("corner 5 has refused its Tax Data Document"), "{d}");
        w.verdict(Some(Code::Accepted));
        w.down(false);
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "accepted").await;
        assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("SS", 1), "{country}");

        // Refused by the receiver too, or cancelled.
        w.verdict(Some(Code::Rejected));
        let id = w.accepted(&document(country, 2)).await;
        w.reaches(&id, "sent", "rejected").await;
        w.receiver_says(&id, Code::Rejected).await;
        w.reaches(&id, "failed", "not_required").await;
        w.down(true);
        let id = w.accepted(&document(country, 3)).await;
        w.reaches(&id, "validated", "rejected").await;
        assert_eq!(w.cancel(&id).await.0, 202, "{country}");
        w.reaches(&id, "failed", "not_required").await;
        assert_eq!(w.reported(&id).await.0, "S", "{country}");
    }
    // Its number is free for the corrected one.
    w.verdict(Some(Code::Accepted));
    w.down(false);
    let id = w.accepted(&document("OM", 2).replace("Street 1", "Street 2")).await;
    w.reaches(&id, "sent", "accepted").await;
}

/// The confirmation comes while a worker ends the report's job, as the document had been given up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_report_of_a_document_that_arrived_after_all_is_not_lost_with_its_job() {
    let w = need_db!(world("und_job").await);
    let slow = "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(1.5); RETURN NEW; END $$;
                CREATE TRIGGER slow BEFORE UPDATE ON jobs FOR EACH ROW
                    WHEN (NEW.kind = 'report' AND NEW.done_at IS NOT NULL AND OLD.done_at IS NULL) EXECUTE FUNCTION slow()";
    sqlx::raw_sql(slow).execute(&w.env.st.db).await.unwrap();
    for n in [1, 2] {
        w.down(true);
        w.c5_busy(true).await;
        let id = w.accepted(&document("AE", n)).await;
        w.env.run_jobs().await;
        w.last_attempt(&id).await;
        w.sql("UPDATE jobs SET run_at = now() + CASE kind WHEN 'report' THEN '0' ELSE '1 hour' END::interval WHERE ref_id = $1 AND done_at IS NULL", &id).await;
        let worker = w.worker();
        tokio::time::sleep(Duration::from_millis(700)).await;
        w.down(false);
        if n == 1 {
            w.receiver_says(&id, Code::Accepted).await;
        } else {
            w.retry(&id).await.unwrap();
        }
        worker.await.unwrap();
        w.c5_busy(false).await;
        w.reaches(&id, if n == 1 { "delivered" } else { "sent" }, "accepted").await;
        assert_eq!(w.reported(&id).await.0, "S");
    }
}

/// The receipt comes after the document was given up and its withdrawal went out; the operator is faster than the worker
/// that records it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_retried_before_its_late_receipt_is_recorded_gets_its_new_report() {
    let w = need_db!(world("und_receipt").await);
    w.down(true);
    let id = w.accepted(&document("AE", 1)).await;
    w.reaches(&id, "validated", "accepted").await;
    w.verdict(None);
    w.down(false);
    w.c3.delay_ms.store(15_000, Relaxed);
    w.sql("UPDATE jobs SET run_at = now() WHERE ref_id = $1 AND done_at IS NULL", &id).await;
    let cut_off = w.worker();
    while w.arrived(&id).await == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Its worker is taken for dead in its last attempt: another one gives the document up and sends the withdrawal.
    let dead = "UPDATE jobs SET attempts = max_attempts, locked_until = now() - interval '1 second' WHERE ref_id = $1 AND kind = 'send'";
    w.sql(dead, &id).await;
    w.reaches(&id, "failed", "reported").await;
    w.c3.delay_ms.store(0, Relaxed);
    cut_off.await.unwrap();
    let went_out = async || w.instance(&id, "concat_ws(' and ', as4_timestamp, send_tried_at)").await;
    let first = went_out().await;
    assert!(first.contains(" and "), "{first}");
    w.retry(&id).await.unwrap();
    w.reaches(&id, "sent", "reported").await;
    assert_eq!(went_out().await, first, "it is not sent again");
    w.verdict(Some(Code::Accepted));
    w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Accepted).await;
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("SWS", 1));
}

/// Corner 5's answer to a withdrawal is here before its receipt. What follows waits for that one: the withdrawal keeps its
/// evidence, and its worker does not take the next one for its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_follows_a_withdrawal_waits_until_its_receipt_is_recorded() {
    let w = need_db!(world("und_early").await);
    for (n, code) in [(1, Code::Accepted), (2, Code::Accepted), (3, Code::Rejected)] {
        w.verdict(Some(Code::Accepted));
        let id = w.given_up("AE", n, "accepted").await;
        w.verdict(Some(code));
        w.env.c5.delay_ms.store(15_000, Relaxed);
        let worker = w.worker();
        w.becomes(&id, "fta_state", if n < 3 { "withdrawn" } else { "rejected" }).await;
        w.verdict(Some(Code::Accepted));
        if n == 1 {
            // Its operator is too early.
            assert!(w.retry(&id).await.unwrap_err().contains("being taken back"));
        } else {
            w.receiver_says(&id, Code::Accepted).await;
        }
        assert_eq!(w.reported(&id).await.0, "SW");
        w.env.c5.delay_ms.store(0, Relaxed);
        worker.await.unwrap();
        w.down(false);
        if n == 1 {
            w.retry(&id).await.unwrap();
        }
        w.reaches(&id, if n == 1 { "sent" } else { "delivered" }, "accepted").await;
        w.rounds().await;
        let story = w.reported(&id).await.0;
        assert_eq!(story, if n < 3 { "SWS" } else { "SW" });
        let signed = "SELECT count(*) FROM tdd_attempts WHERE receipt IS NOT NULL AND document_id = $1::uuid";
        let signed: i64 = sqlx::query_scalar(signed).bind(&id).fetch_one(&w.env.st.db).await.unwrap();
        assert_eq!(signed, story.len() as i64);
    }
}

/// UAE SA 1.0.5, table 16.3, row 6, for the second report of a document: what became of the first has no bearing on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_report_stands_or_falls_by_itself() {
    let w = need_db!(world("und_anew").await);
    for (country, back) in [("AE", "W"), ("OM", "D")] {
        // Accepted, taken back; the new one is refused, by corner 5 and by the receiver.
        w.verdict(Some(Code::Accepted));
        let id = w.given_up(country, 1, "accepted").await;
        w.reaches(&id, "failed", "withdrawn").await;
        w.verdict(Some(Code::Rejected));
        w.down(false);
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "rejected").await;
        w.receiver_says(&id, Code::Rejected).await;
        w.reaches(&id, "failed", "not_required").await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, format!("S{back}S"));

        // The first one is refused, and refused once more when the new one is on its way.
        let id = w.given_up(country, 2, "rejected").await;
        let first = w.instance(&id, "tdd_instance_id").await;
        w.reaches(&id, "failed", "not_required").await;
        w.verdict(None);
        w.down(false);
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "reported").await;
        w.say(&first, &w.env.c5, Code::Rejected).await;
        assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "reported", "{country}");
        w.answer(&id, "tdd_instance_id", &w.env.c5, Code::Accepted).await;
        w.reaches(&id, "sent", "accepted").await;

        // It has not gone out yet when its issuer cancels the document: nobody hears of it.
        w.verdict(Some(Code::Accepted));
        let id = w.given_up(country, 3, "accepted").await;
        w.reaches(&id, "failed", "withdrawn").await;
        w.c5_busy(true).await;
        w.retry(&id).await.unwrap();
        w.rounds().await;
        assert_eq!(w.cancel(&id).await.0, 202, "{country}");
        w.c5_busy(false).await;
        w.reaches(&id, "failed", "not_required").await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, format!("S{back}"));
    }
}

/// The operator had the withdrawal sent again, and then corner 5 answers the first one: the report is gone, whatever it says
/// about the second.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_confirmation_of_the_first_withdrawal_counts() {
    let w = need_db!(world("und_late_back").await);
    for (n, arrived) in [(1, true), (2, false)] {
        w.verdict(Some(Code::Accepted));
        let id = w.given_up("AE", n, "accepted").await;
        w.verdict(None);
        w.reaches(&id, "failed", "reported").await;
        let first = w.instance(&id, "tdd_withdraw_instance_id").await;
        w.c5_busy(!arrived).await;
        w.retry_unanswered(&id).await.unwrap();
        if arrived {
            w.receiver_says(&id, Code::Accepted).await;
            w.reaches(&id, "delivered", "reported").await;
            w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Rejected).await;
            w.reaches(&id, "delivered", "rejected").await;
            w.verdict(Some(Code::Accepted));
            w.say(&first, &w.env.c5, Code::Accepted).await;
            w.reaches(&id, "delivered", "accepted").await;
            assert_eq!(w.reported(&id).await.0, "SWWS");
        } else {
            // The second had not gone out, and does not any more.
            w.rounds().await;
            w.say(&first, &w.env.c5, Code::Accepted).await;
            w.c5_busy(false).await;
            w.reaches(&id, "failed", "withdrawn").await;
            w.rounds().await;
            assert_eq!(w.reported(&id).await.0, "SW");
            w.has_evidence(&id, "tdd_withdraw", &first).await;
        }
    }
}

/// A report that went twice, as corner 5 did not answer the first one: that it has either of them settles the report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whichever_attempt_corner_5_accepts_the_report_stands() {
    let w = need_db!(world("und_either").await);
    w.verdict(None);
    // Sent, and not answered; then again, on its way or (`waits`) not yet.
    let twice = async |n: u32, waits: bool| {
        let id = w.accepted(&document("AE", n)).await;
        w.reaches(&id, "sent", "reported").await;
        let first = w.instance(&id, "tdd_instance_id").await;
        w.c5_busy(waits).await;
        w.retry_unanswered(&id).await.unwrap();
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, if waits { "S" } else { "SS" });
        (id, first)
    };
    // It takes the second one for a duplicate of the first, and says so before or after it accepts that one.
    for (n, first_word) in [(1, Code::Rejected), (2, Code::Accepted)] {
        let (id, first) = twice(n, false).await;
        let second = w.instance(&id, "tdd_instance_id").await;
        for code in [first_word, if first_word == Code::Accepted { Code::Rejected } else { Code::Accepted }] {
            w.say(if code == Code::Accepted { &first } else { &second }, &w.env.c5, code).await;
        }
        assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "accepted");
        // A refusal by the receiver: there is something to take back.
        w.receiver_says(&id, Code::Rejected).await;
        w.verdict(Some(Code::Accepted));
        w.reaches(&id, "failed", "withdrawn").await;
        assert_eq!(w.reported(&id).await.0, "SSW");
        w.verdict(None);
    }
    // The answer to the first one is here before the second one goes out: it stays here, also when the receiver refuses the
    // document meanwhile.
    for (n, code, state) in [(3, Code::Accepted, "accepted"), (4, Code::Rejected, "not_required")] {
        let (id, first) = twice(n, true).await;
        w.say(&first, &w.env.c5, code).await;
        if code == Code::Rejected {
            assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "rejected");
            w.receiver_says(&id, Code::Rejected).await;
        }
        w.c5_busy(false).await;
        w.reaches(&id, if code == Code::Rejected { "failed" } else { "sent" }, state).await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, "S");
        w.has_evidence(&id, "tdd", &first).await;
    }
    // The answer to the second one is lost, or its repeat refused; and then the first one is accepted, whose receipt we have.
    for (n, refused) in [(9, false), (10, true)] {
        let id = w.accepted(&document("AE", n)).await;
        w.reaches(&id, "sent", "reported").await;
        let first = w.instance(&id, "tdd_instance_id").await;
        w.env.c5.down.store(true, Relaxed);
        w.retry_unanswered(&id).await.unwrap();
        fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
        w.env.c5.down.store(false, Relaxed);
        w.env.c5.refuse.store(refused, Relaxed);
        if refused {
            w.reaches(&id, "sent", "failed").await;
        }
        w.say(&first, &w.env.c5, Code::Accepted).await;
        w.reaches(&id, "sent", "accepted").await;
        w.has_evidence(&id, "tdd", &first).await;
        w.env.c5.refuse.store(false, Relaxed);
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, "S");
    }
    // Of two without an answer it refuses the first, and the third is on its way: that one is no answer to the second.
    let (id, first) = twice(7, false).await;
    w.c5_busy(true).await;
    w.retry_unanswered(&id).await.unwrap();
    w.say(&first, &w.env.c5, Code::Rejected).await;
    w.c5_busy(false).await;
    w.reaches(&id, "sent", "reported").await;
    assert_eq!(w.reported(&id).await.0, "SSS");
    // It accepts the first one while the document is given up, and its receiver has it after all.
    w.down(true);
    for (n, gone_out) in [(5, true), (8, false)] {
        let id = w.accepted(&document("AE", n)).await;
        w.reaches(&id, "validated", "reported").await;
        let first = w.instance(&id, "tdd_instance_id").await;
        w.c5_busy(!gone_out).await;
        w.retry_unanswered(&id).await.unwrap();
        if gone_out {
            w.reaches(&id, "validated", "reported").await;
        }
        w.last_attempt(&id).await;
        w.say(&first, &w.env.c5, Code::Accepted).await;
        w.receiver_says(&id, Code::Accepted).await;
        w.c5_busy(false).await;
        w.reaches(&id, "delivered", "accepted").await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, if gone_out { "SS" } else { "S" });
        if !gone_out {
            w.has_evidence(&id, "tdd", &first).await;
        }
    }
    // Or refuses it then, while the second one has not gone out.
    let id = w.accepted(&document("AE", 6)).await;
    w.reaches(&id, "validated", "reported").await;
    let first = w.instance(&id, "tdd_instance_id").await;
    w.c5_busy(true).await;
    w.retry_unanswered(&id).await.unwrap();
    w.last_attempt(&id).await;
    w.say(&first, &w.env.c5, Code::Rejected).await;
    w.receiver_says(&id, Code::Accepted).await;
    w.c5_busy(false).await;
    w.reaches(&id, "delivered", "rejected").await;
    w.rounds().await;
    assert_eq!(w.reported(&id).await.0, "S");
}

/// Two withdrawals, and corner 5 refuses both, the first one last: the report counts again for the document that has arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_refusal_of_a_withdrawal_brings_the_report_back() {
    let w = need_db!(world("und_last_word").await);
    let id = w.given_up("AE", 1, "accepted").await;
    w.verdict(None);
    w.reaches(&id, "failed", "reported").await;
    let first = w.instance(&id, "tdd_withdraw_instance_id").await;
    w.retry_unanswered(&id).await.unwrap();
    w.receiver_says(&id, Code::Accepted).await;
    w.reaches(&id, "delivered", "reported").await;
    w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Rejected).await;
    assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "rejected");
    w.say(&first, &w.env.c5, Code::Rejected).await;
    w.reaches(&id, "delivered", "accepted").await;
    w.rounds().await;
    assert_eq!(w.reported(&id).await.0, "SWW");
}

/// Its access point has refused the report (a signed ebMS error), or corner 5 itself while the withdrawal did not get through:
/// it has nothing that could be taken back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawal_stops_when_there_is_nothing_at_corner_5() {
    let w = need_db!(world("und_nothing").await);
    for (n, country) in [(1, "AE"), (1, "OM"), (1, "SK")] {
        w.env.c5.refuse.store(true, Relaxed);
        let id = w.accepted(&document(country, n)).await;
        w.reaches(&id, "sent", "failed").await;
        // The operator tries it once more, and it is refused once more.
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "failed").await;
        w.env.c5.refuse.store(false, Relaxed);
        w.receiver_says(&id, Code::Rejected).await;
        if country == "SK" {
            assert_eq!(w.cancel(&id).await.0, 202);
        }
        w.reaches(&id, "failed", "not_required").await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, "", "{country}");
    }
    w.verdict(None);
    let id = w.given_up("AE", 2, "reported").await;
    w.env.c5.down.store(true, Relaxed);
    w.rounds().await;
    w.answer(&id, "tdd_instance_id", &w.env.c5, Code::Rejected).await;
    w.env.c5.down.store(false, Relaxed);
    w.reaches(&id, "failed", "not_required").await;
    w.rounds().await;
    assert_eq!(w.reported(&id).await.0, "S");
    // The receipt of the first time was lost, and the repeat refused: it may be there.
    w.verdict(Some(Code::Accepted));
    let w = need_db!(world_with("und_perhaps", |c| c.http_timeout = Duration::from_millis(900)).await);
    w.verdict(None);
    w.env.c5.delay_ms.store(1300, Relaxed);
    let id = w.accepted(&document("AE", 1)).await;
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    assert_eq!(w.reported(&id).await.0, "S");
    w.env.c5.delay_ms.store(0, Relaxed);
    w.env.c5.refuse.store(true, Relaxed);
    w.reaches(&id, "sent", "failed").await;
    w.env.c5.refuse.store(false, Relaxed);
    w.receiver_says(&id, Code::Rejected).await;
    w.verdict(Some(Code::Accepted));
    w.reaches(&id, "failed", "withdrawn").await;
    assert_eq!(w.reported(&id).await.0, "SW");
}

/// Corner 5 answers the first one when the worker has built the second and is about to send it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_stops_the_repeat_at_the_last_moment() {
    let w = need_db!(world("und_last_moment").await);
    for (n, back) in [(1, false), (2, true)] {
        let (column, part) =
            if back { ("tdd_withdraw_instance_id", "tdd_withdraw") } else { ("tdd_instance_id", "tdd") };
        let id = if back {
            w.verdict(Some(Code::Accepted));
            let id = w.given_up("AE", n, "accepted").await;
            w.verdict(None);
            w.reaches(&id, "failed", "reported").await;
            id
        } else {
            w.verdict(None);
            let id = w.accepted(&document("AE", n)).await;
            w.reaches(&id, "sent", "reported").await;
            id
        };
        let first = w.instance(&id, column).await;
        w.retry_unanswered(&id).await.unwrap();
        let mut turns = w.every_turn_at_c5().await;
        let worker = w.worker();
        w.waited_for(&mut turns).await;
        assert_ne!(w.instance(&id, column).await, first, "the second one is built");
        w.say(&first, &w.env.c5, Code::Accepted).await;
        turns.rollback().await.unwrap();
        worker.await.unwrap();
        w.reaches(&id, if back { "failed" } else { "sent" }, if back { "withdrawn" } else { "accepted" }).await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, if back { "SW" } else { "S" });
        w.has_evidence(&id, part, &first).await;
    }
}

/// An Omani issuer has cancelled the document and sent another one under its number, and then its receiver confirms it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_confirmation_of_a_replaced_document_is_told() {
    let w = need_db!(world("und_replaced").await);
    let id = w.given_up("OM", 1, "accepted").await;
    assert_eq!(w.cancel(&id).await.0, 202);
    w.reaches(&id, "failed", "withdrawn").await;
    w.down(false);
    let new = w.accepted(&document("OM", 1).replace("Street 1", "Street 2")).await;
    w.reaches(&new, "sent", "accepted").await;
    assert_eq!(w.env.doc(&w.key, &id).await["state"], "rejected");
    w.receiver_says(&id, Code::Accepted).await;
    assert_eq!(w.env.doc(&w.key, &id).await["state"], "rejected");
    let told = w.events(&id).await;
    assert!(told.contains("MLS AP: the receiver has this document, though it was cancelled"), "{told}");
}

/// Corner 5's access point refuses the withdrawal itself: the report stands, and the document can go out again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawal_refused_at_the_door_holds_nothing_up() {
    let w = need_db!(world("und_door").await);
    for n in [1, 2] {
        if n == 2 {
            // The database takes the refusal down and does not say so in time (10 s): it is told again, and counts once.
            let slow = "CREATE FUNCTION slowly() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(11); RETURN NULL; END $$;
                        CREATE TRIGGER slowly AFTER INSERT ON peer_refusals FOR EACH ROW EXECUTE FUNCTION slowly()";
            sqlx::raw_sql(slow).execute(&w.env.st.db).await.unwrap();
        }
        let id = w.given_up("AE", n, "accepted").await;
        w.env.c5.refuse.store(true, Relaxed);
        let open = "SELECT count(*) FROM jobs WHERE kind = 'report_withdraw' AND done_at IS NULL";
        w.env.until("refused", async || w.env.count(open).await == 0).await;
        w.env.c5.refuse.store(false, Relaxed);
        w.down(false);
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "accepted").await;
        w.rounds().await;
        assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("S", 1), "{n}");
    }
}

/// Corner 5 accepts the report of a Slovak correction late, while the operator has it sent again: the second one is refused at
/// the door, or has not gone out and does not any more. The report is there, and a cancellation takes it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_correction_that_corner_5_accepts_late_can_be_cancelled() {
    let w = need_db!(world("und_correction").await);
    for (n, goes_out, code) in [(1, true, Code::Accepted), (2, false, Code::Accepted), (3, false, Code::Rejected)] {
        w.verdict(Some(Code::Accepted));
        let old = w.accepted(&document("SK", n)).await;
        w.reaches(&old, "sent", "accepted").await;
        w.receiver_says(&old, Code::Rejected).await;
        w.verdict(None);
        let id = w.accepted(&document("SK", n)).await;
        w.reaches(&id, "sent", "reported").await;
        w.receiver_says(&id, Code::Rejected).await;
        let first = w.instance(&id, "tdd_instance_id").await;
        w.retry_unanswered(&id).await.unwrap();
        if goes_out {
            w.env.c5.refuse.store(true, Relaxed);
            w.env.c5.delay_ms.store(15_000, Relaxed);
            let worker = w.worker();
            let on_its_way = "SELECT count(*) FROM documents WHERE state = 'failed' AND tdd_peer_ap IS NOT NULL AND tdd_receipt IS NULL";
            while w.env.count(on_its_way).await == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            w.say(&first, &w.env.c5, Code::Accepted).await;
            w.env.c5.delay_ms.store(0, Relaxed);
            worker.await.unwrap();
            w.env.c5.refuse.store(false, Relaxed);
            assert_eq!(w.cancel(&id).await.0, 202);
        } else {
            let mut turns = w.every_turn_at_c5().await;
            let worker = w.worker();
            w.waited_for(&mut turns).await;
            assert_eq!(w.cancel(&id).await.0, 202);
            w.say(&first, &w.env.c5, code).await;
            turns.rollback().await.unwrap();
            worker.await.unwrap();
        }
        w.has_evidence(&id, "tdd", &first).await;
        w.verdict(Some(Code::Accepted));
        w.reaches(&id, "failed", "withdrawn").await;
        assert_eq!(w.reported(&id).await.0, "SRD", "{n}");
    }
}

/// Corner 5 refuses the report by a status message that comes late, when its access point has refused the repeat already or while it
/// does so: the report is corrected (`R`), not repeated.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_refusal_counts_when_the_repeat_never_got_there() {
    let w = need_db!(world("und_late_refusal").await);
    for (n, meanwhile) in [(1, false), (2, true)] {
        w.verdict(None);
        let id = w.accepted(&document("AE", n)).await;
        w.reaches(&id, "sent", "reported").await;
        let first = w.instance(&id, "tdd_instance_id").await;
        w.retry_unanswered(&id).await.unwrap();
        w.env.c5.refuse.store(true, Relaxed);
        if meanwhile {
            w.env.c5.delay_ms.store(15_000, Relaxed);
            let worker = w.worker();
            let on_its_way = "SELECT count(*) FROM documents WHERE fta_state = 'pending' AND tdd_peer_ap IS NOT NULL AND tdd_receipt IS NULL";
            while w.env.count(on_its_way).await == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            w.say(&first, &w.env.c5, Code::Rejected).await;
            w.env.c5.delay_ms.store(0, Relaxed);
            worker.await.unwrap();
        } else {
            w.reaches(&id, "sent", "failed").await;
            w.say(&first, &w.env.c5, Code::Rejected).await;
        }
        w.env.c5.refuse.store(false, Relaxed);
        assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "rejected");
        w.has_evidence(&id, "tdd", &first).await;
        w.verdict(Some(Code::Accepted));
        w.retry(&id).await.unwrap();
        w.reaches(&id, "sent", "accepted").await;
        assert_eq!(w.reported(&id).await.0, "SR", "{n}");
    }
}

/// Its receiver refuses the document, corner 5's answer to the report is overdue, and so the withdrawal goes out; then corner 5
/// refuses the report. There is nothing to take back, whether it answers the withdrawal before, after or never, and the number of an
/// Omani document is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_refusal_of_the_report_ends_its_withdrawal() {
    let w = need_db!(world("und_moot").await);
    for (country, n, on_its_way, word) in [
        ("OM", 1, false, None),
        ("OM", 2, true, None),
        ("AE", 1, false, Some((Code::Rejected, true))),
        ("AE", 2, false, Some((Code::Rejected, false))),
    ] {
        w.verdict(None);
        let id = w.accepted(&document(country, n)).await;
        w.reaches(&id, "sent", "reported").await;
        let report = w.instance(&id, "tdd_instance_id").await;
        let overdue = "UPDATE tdd_attempts SET dispatched_at = now() - interval '1 hour', sent_at = now() - interval '1 hour' WHERE document_id = $1";
        w.sql(overdue, &id).await;
        w.receiver_says(&id, Code::Rejected).await;
        if on_its_way {
            w.env.c5.delay_ms.store(15_000, Relaxed);
            let worker = w.worker();
            let there = "SELECT count(*) FROM documents WHERE tdd_withdraw_peer_ap IS NOT NULL AND tdd_withdraw_receipt IS NULL";
            while w.env.count(there).await == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            w.say(&report, &w.env.c5, Code::Rejected).await;
            w.env.c5.delay_ms.store(0, Relaxed);
            worker.await.unwrap();
        } else {
            w.env.until("the withdrawal is there", async || w.reported(&id).await.0.len() == 2).await;
            if let Some((code, true)) = word {
                w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, code).await;
            }
            w.say(&report, &w.env.c5, Code::Rejected).await;
            if let Some((code, false)) = word {
                w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, code).await;
            }
        }
        let d = w.env.doc(&w.key, &id).await;
        assert_eq!((d["state"].as_str(), d["fta_state"].as_str()), (Some("failed"), Some("not_required")), "{d}");
        assert_eq!(w.reported(&id).await.0, if country == "OM" { "SD" } else { "SW" });
        if country == "OM" {
            w.accepted(&document(country, n)).await;
        }
    }
}

/// Release 2.0.0 wrote it down only with the attempt when corner 5 accepted an earlier one than the one that it had refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_that_the_release_before_left_aside_counts() {
    let w = need_db!(world("und_left_aside").await);
    w.verdict(None);
    let id = w.accepted(&document("AE", 1)).await;
    w.reaches(&id, "sent", "reported").await;
    let first = w.instance(&id, "tdd_instance_id").await;
    w.retry_unanswered(&id).await.unwrap();
    w.reaches(&id, "sent", "reported").await;
    w.answer(&id, "tdd_instance_id", &w.env.c5, Code::Rejected).await;
    w.sql("UPDATE tdd_attempts SET mls_code = 'AP' WHERE document_id = $1 AND attempt_no = 0", &id).await;
    assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "rejected");
    w.retry(&id).await.unwrap();
    w.reaches(&id, "sent", "accepted").await;
    w.has_evidence(&id, "tdd", &first).await;
    assert_eq!(w.reported(&id).await.0, "SS");

    // Corner 5 refuses the later one only now.
    let id = w.accepted(&document("AE", 3)).await;
    w.reaches(&id, "sent", "reported").await;
    w.retry_unanswered(&id).await.unwrap();
    w.reaches(&id, "sent", "reported").await;
    w.sql("UPDATE tdd_attempts SET mls_code = 'AP' WHERE document_id = $1 AND attempt_no = 0", &id).await;
    w.answer(&id, "tdd_instance_id", &w.env.c5, Code::Rejected).await;
    assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "accepted");

    // The same of a withdrawal.
    w.verdict(Some(Code::Accepted));
    let id = w.given_up("AE", 2, "accepted").await;
    w.verdict(None);
    w.reaches(&id, "failed", "reported").await;
    let first = w.instance(&id, "tdd_withdraw_instance_id").await;
    w.retry_unanswered(&id).await.unwrap();
    w.reaches(&id, "failed", "reported").await;
    w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Rejected).await;
    w.sql("UPDATE tdd_attempts SET mls_code = 'AP' WHERE document_id = $1 AND kind = 'W' AND attempt_no = 0", &id)
        .await;
    assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "rejected");
    w.retry(&id).await.unwrap();
    w.reaches(&id, "failed", "withdrawn").await;
    w.has_evidence(&id, "tdd_withdraw", &first).await;
    assert_eq!(w.reported(&id).await.0, "SWW");
}

/// Corner 5's access point has signed for a repeat, and a worker still has to write that down (the object store was away) when
/// corner 5 answers the attempt before, or refuses a withdrawal: nothing of it is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receipt_that_is_still_to_be_recorded_is_kept() {
    let w = need_db!(world("und_unrecorded").await);
    let unrecorded = async |id: &str| {
        for statement in [
            "UPDATE documents SET tdd_receipt = NULL, tdd_sent_at = NULL WHERE id = $1 AND NOT mls_rejected",
            "UPDATE documents SET tdd_withdraw_receipt = NULL, tdd_withdraw_sent_at = NULL WHERE id = $1 AND mls_rejected",
            "UPDATE tdd_attempts SET receipt = NULL, sent_at = NULL
              WHERE id = (SELECT id FROM tdd_attempts WHERE document_id = $1 ORDER BY created_at DESC LIMIT 1)",
            "UPDATE jobs SET done_at = NULL, attempts = 1, run_at = now() + interval '1 hour'
              WHERE id = (SELECT max(id) FROM jobs WHERE ref_id = $1 AND kind IN ('report', 'report_withdraw'))",
        ] {
            w.sql(statement, id).await;
        }
    };
    let receipts = async |id: &str| {
        let sql = "SELECT count(receipt) FROM tdd_attempts WHERE document_id = $1::uuid";
        sqlx::query_scalar::<_, i64>(sql).bind(id).fetch_one(&w.env.st.db).await.unwrap()
    };
    for (n, back) in [(1, false), (2, true)] {
        w.verdict(Some(Code::Accepted));
        let (id, state, column) = if back {
            (w.given_up("AE", n, "accepted").await, "failed", "tdd_withdraw_instance_id")
        } else {
            w.verdict(None);
            (w.accepted(&document("AE", n)).await, "sent", "tdd_instance_id")
        };
        w.verdict(None);
        w.reaches(&id, state, "reported").await;
        let first = w.instance(&id, column).await;
        w.retry_unanswered(&id).await.unwrap();
        w.reaches(&id, state, "reported").await;
        unrecorded(&id).await;
        w.say(&first, &w.env.c5, Code::Accepted).await;
        w.rounds().await;
        assert_eq!(receipts(&id).await, if back { 3 } else { 2 }, "{n}");
        w.reaches(&id, state, if back { "withdrawn" } else { "accepted" }).await;
    }
    // Refused, and then the document goes out again: its first report counts.
    w.verdict(Some(Code::Accepted));
    let id = w.given_up("AE", 3, "accepted").await;
    w.verdict(None);
    w.reaches(&id, "failed", "reported").await;
    unrecorded(&id).await;
    w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Rejected).await;
    w.down(false);
    w.retry(&id).await.unwrap();
    w.rounds().await;
    w.retry(&id).await.unwrap();
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!((receipts(&id).await, w.reported(&id).await.0.as_str(), w.arrived(&id).await), (2, "SW", 1));
}

/// A Slovak document that did not get through, no more than its report, and that a corrected one has replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_left_to_do_for_a_replaced_document() {
    let w = need_db!(world("und_nothing_left").await);
    w.down(true);
    w.env.c5.refuse.store(true, Relaxed);
    let old = w.accepted(&document("SK", 1)).await;
    w.reaches(&old, "validated", "failed").await;
    w.last_attempt(&old).await;
    w.down(false);
    w.env.c5.refuse.store(false, Relaxed);
    let new = w.accepted(&document("SK", 1)).await;
    w.reaches(&new, "sent", "accepted").await;
    assert!(w.retry(&old).await.unwrap_err().contains("nothing to retry"));
    let d = w.env.doc(&w.key, &old).await;
    assert_eq!((d["state"].as_str(), d["fta_state"].as_str()), (Some("rejected"), Some("failed")), "{d}");
}

/// Corner 5 refuses the report while a worker prepares its withdrawal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawal_is_not_sent_once_corner_5_has_refused_the_report() {
    let w = need_db!(world("und_meanwhile").await);
    w.verdict(None);
    let id = w.given_up("AE", 1, "reported").await;
    let meanwhile = "CREATE FUNCTION meanwhile() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                         UPDATE tdd_attempts SET mls_code = 'RE' WHERE document_id = NEW.document_id AND kind = 'S';
                         UPDATE documents SET fta_state = 'rejected', fta_mls_rejected = true WHERE id = NEW.document_id;
                         RETURN NULL; END $$;
                     CREATE TRIGGER meanwhile AFTER INSERT ON tdd_attempts FOR EACH ROW WHEN (NEW.kind = 'W')
                         EXECUTE FUNCTION meanwhile()";
    sqlx::raw_sql(meanwhile).execute(&w.env.st.db).await.unwrap();
    w.reaches(&id, "failed", "not_required").await;
    w.rounds().await;
    assert_eq!(w.reported(&id).await.0, "S");
}

/// Its receiver refuses a document that had been given up: its issuer hears that nobody can send it again any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_after_a_document_was_given_up_is_told() {
    let w = need_db!(world("und_refused_late").await);
    let id = w.given_up("AE", 1, "accepted").await;
    w.reaches(&id, "failed", "withdrawn").await;
    for _ in 0..2 {
        w.receiver_says(&id, Code::Rejected).await;
        assert_eq!(w.events(&id).await.matches("MLS RE").count(), 1);
    }
    assert!(w.retry(&id).await.unwrap_err().contains("nothing to retry"));
}

/// Refused by its receiver, and only the receipt is missing: it is not sent to somebody else for that, nor after its issuer
/// has cancelled it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_document_is_not_sent_anew_for_a_receipt() {
    let w = need_db!(world_with("und_receipt_only", |c| c.http_timeout = Duration::from_millis(900)).await);
    for n in [1, 2, 3] {
        w.c3.delay_ms.store(1300, Relaxed);
        let id = w.accepted(&document("SK", n)).await;
        fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
        assert_eq!(w.env.doc(&w.key, &id).await["state"], "validated");
        w.receiver_says(&id, Code::Rejected).await;
        assert_eq!(w.env.doc(&w.key, &id).await["state"], "failed");
        w.c3.delay_ms.store(0, Relaxed);
        let before = w.c3.duplicates.load(Relaxed);
        if n == 1 {
            w.sql(
                "UPDATE jobs SET locked_until = now() + interval '1 minute' WHERE ref_id = $1 AND kind = 'send'",
                &id,
            )
            .await;
            assert_eq!(w.cancel(&id).await.0, 409);
            w.sql("UPDATE jobs SET locked_until = NULL WHERE ref_id = $1 AND kind = 'send'", &id).await;
            assert_eq!(w.cancel(&id).await.0, 202);
            w.reaches(&id, "failed", "withdrawn").await;
        } else if n == 2 {
            // Its receiver has moved since.
            w.sql("UPDATE documents SET peer_ap = 'POP000999' WHERE id = $1", &id).await;
        } else {
            // Or is on nobody's list: the document was sent, and is not one that is only reported.
            w.sql("UPDATE documents SET receiver = '0245:2020317090' WHERE id = $1", &id).await;
        }
        w.rounds().await;
        let sent_again = w.c3.duplicates.load(Relaxed) - before;
        assert_eq!(
            (sent_again, w.arrived(&id).await, w.env.doc(&w.key, &id).await["state"].as_str()),
            (0, 1, Some("failed"))
        );
        assert_eq!(w.cancel(&id).await.0, if n == 1 { 409 } else { 202 });
    }
    // Not refused, and on nobody's list since it went out: given up like any other, and its issuer decides.
    w.c3.delay_ms.store(1300, Relaxed);
    let id = w.accepted(&document("SK", 4)).await;
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    w.sql("UPDATE documents SET receiver = '0245:2020317090' WHERE id = $1", &id).await;
    w.reaches(&id, "failed", "accepted").await;
    assert_eq!(w.cancel(&id).await.0, 202);
    w.reaches(&id, "failed", "withdrawn").await;
}

/// The operator has it sent again at the same moment: the issuer's cancellation waits, and does not end the new job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancellation_sees_a_job_that_is_queued_while_it_waits() {
    let w = need_db!(world("und_race").await);
    let id = w.given_up("AE", 1, "accepted").await;
    w.reaches(&id, "failed", "withdrawn").await;
    let mut tx = w.env.st.db.begin().await.unwrap();
    let uuid = Uuid::parse_str(&id).unwrap();
    sqlx::query("SELECT 1 FROM documents WHERE id = $1 FOR UPDATE").bind(uuid).execute(&mut *tx).await.unwrap();
    let retry = async {
        w.waited_for(&mut tx).await;
        for sql in [
            "UPDATE documents SET state = 'validated', undelivered = false, mls_rejected = false, fta_state = 'pending' WHERE id = $1",
            "INSERT INTO jobs (kind, ref_id, max_attempts, lease, locked_until)
             VALUES ('send', $1, 22, gen_random_uuid(), now() + interval '1 minute')",
        ] {
            sqlx::query(sql).bind(uuid).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    };
    let ((code, v), ()) = tokio::join!(w.cancel(&id), retry);
    assert!(code == 409 && v.contains("being sent at this moment"), "{code} {v}");
    let open = "SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL";
    assert_eq!(w.env.count(open).await, 1);
}

/// Jobs before their document, as the workers and the operator's retry lock them: else the two would wait for each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_waits_for_the_jobs_before_it_locks_the_document() {
    let w = need_db!(world("und_order").await);
    w.c5_busy(true).await;
    let id = w.accepted(&document("AE", 1)).await;
    w.reaches(&id, "sent", "pending").await;
    let mut tx = w.env.st.db.begin().await.unwrap();
    let uuid = Uuid::parse_str(&id).unwrap();
    let report = "SELECT 1 FROM jobs WHERE ref_id = $1 AND kind = 'report' AND done_at IS NULL FOR UPDATE";
    assert_eq!(sqlx::query(report).bind(uuid).execute(&mut *tx).await.unwrap().rows_affected(), 1);
    let holder = async {
        w.waited_for(&mut tx).await;
        let document = "SELECT 1 FROM documents WHERE id = $1 FOR UPDATE NOWAIT";
        sqlx::query(document).bind(uuid).execute(&mut *tx).await.expect("the document is free");
        tx.commit().await.unwrap();
    };
    tokio::join!(w.receiver_says(&id, Code::Accepted), holder);
    assert_eq!(w.env.doc(&w.key, &id).await["state"], "delivered");
}

/// While release 2.0.0 still runs beside this one, or with ENABLE_TDD_WITHDRAW=false.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn during_an_upgrade_the_operator_can_mend_what_an_old_node_leaves() {
    let mut w = need_db!(world("und_upgrade").await);
    let id = w.given_up("AE", 1, "accepted").await;
    w.verdict(None);
    w.reaches(&id, "failed", "reported").await;
    w.receiver_says(&id, Code::Accepted).await;
    let (code, v) = w.cancel(&id).await;
    assert!(code == 409 && !v.contains("nothing is left to cancel"), "{code} {v}");
    // Corner 5's answer comes to an access point that does not know what is to follow.
    w.sql("UPDATE documents SET fta_state = 'withdrawn' WHERE id = $1", &id).await;
    w.verdict(Some(Code::Accepted));
    w.retry(&id).await.unwrap();
    w.reaches(&id, "delivered", "accepted").await;
    assert_eq!(w.reported(&id).await.0, "SWS");

    let on = w.env.st.cfg.clone();
    let mut off = (*on).clone();
    off.enable_tdd_withdraw = false;
    w.env.st.cfg = std::sync::Arc::new(off);
    let id = w.given_up("AE", 2, "accepted").await;
    assert!(w.events(&id).await.contains("cancel the document to have its report withdrawn"));
    w.env.st.cfg = on;
    assert_eq!(w.cancel(&id).await.0, 202);
    w.reaches(&id, "failed", "withdrawn").await;
}

/// The buyer writes the invoice, and its seller is not on Peppol: other endpoints, or none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_self_billing_buyer_is_told_what_goes_for_the_seller() {
    let w = need_db!(world("und_self_billed").await);
    let om = SAMPLES.iter().find(|s| s.spec == "pint-om" && s.self_billed).unwrap();
    let client: Uuid =
        sqlx::query_scalar("SELECT client_id FROM participants LIMIT 1").fetch_one(&w.env.st.db).await.unwrap();
    let buyer = w.env.registered(client, om.buyer.endpoint).await;
    let omani = "UPDATE participants SET country = 'OM', specifications = ARRAY['pint-om'] WHERE id = $1";
    sqlx::query(omani).bind(buyer).execute(&w.env.st.db).await.unwrap();
    w.env.registered(client, BUYER).await;
    let seller = |s: &str| format!(">{}</cbc:EndpointID>", s.split_once(':').unwrap().1);
    let import = om.document(Kind::Invoice, 1).unwrap();
    let nobody = common::samples::own_uuid(&import.replace(&seller(om.seller.endpoint), &seller("0248:OM1999999999")));
    let emirati = invoice(1)
        .replace("urn:peppol:pint:billing-1@ae-1", "urn:peppol:pint:selfbilling-1@ae-1")
        .replace("urn:peppol:bis:billing", "urn:peppol:bis:selfbilling")
        .replace(">380</cbc:InvoiceTypeCode>", ">389</cbc:InvoiceTypeCode>")
        .replace(&seller(SELLER), &seller("0235:1999999999"));
    for (xml, says) in [(nobody, "0248:997770000098"), (emirati, "needs a seller who is on Peppol")] {
        let (code, v) = w.env.submit(&w.key, &xml, None).await;
        assert_eq!((code, v["error"].as_str()), (422, Some("receiver_not_on_peppol")), "{v}");
        let message = v["message"].as_str().unwrap();
        assert!(message.contains(says) && !message.contains("997770000097") && !message.contains("9900000098"), "{v}");
    }
}

/// Outages, refusals, lost and late answers, the operator's and the issuers' commands and corrections, all at random and at
/// once. In the end every document that has reached its receiver has a report that counts at corner 5, and no other has (in
/// Slovakia it stands).
/// `STORM_SEED` repeats one storm, as far as three workers let it be repeated.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whatever_happens_the_reports_match_what_has_arrived() {
    let schema = "und_storm";
    let w = need_db!(
        world_with(schema, |c| {
            c.http_timeout = Duration::from_millis(900);
            c.cluster.mls_deadline = Duration::from_secs(1);
            c.cluster.worker_poll = Duration::from_millis(100);
        })
        .await
    );
    let seed = std::env::var("STORM_SEED").ok().and_then(|s| s.parse().ok());
    let seed = seed.unwrap_or_else(|| u64::from(std::process::id()));
    println!("STORM_SEED={seed}");
    let mut state = seed;
    // splitmix64
    let mut roll = move |sides: u64| {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % sides
    };
    // Documents are given up soon, reports never.
    let few = "CREATE FUNCTION few() RETURNS trigger LANGUAGE plpgsql AS $$
                   BEGIN NEW.max_attempts := CASE NEW.kind WHEN 'send' THEN 3 ELSE 100000 END; RETURN NEW; END $$;
               CREATE TRIGGER few BEFORE INSERT ON jobs FOR EACH ROW
                   WHEN (NEW.kind IN ('send', 'report', 'report_withdraw')) EXECUTE FUNCTION few()";
    sqlx::raw_sql(few).execute(&w.env.st.db).await.unwrap();
    // Now and then a receipt cannot be recorded, as when the object store is away.
    let away = "CREATE TABLE store (away boolean NOT NULL);
                INSERT INTO store VALUES (false);
                CREATE FUNCTION away() RETURNS trigger LANGUAGE plpgsql AS $$
                    BEGIN IF (SELECT s.away FROM store s) THEN RAISE 'the store is away'; END IF; RETURN NEW; END $$;
                CREATE TRIGGER away BEFORE UPDATE OF receipt ON tdd_attempts FOR EACH ROW WHEN (NEW.receipt IS NOT NULL)
                    EXECUTE FUNCTION away()";
    sqlx::raw_sql(away).execute(&w.env.st.db).await.unwrap();
    let store = async |away: bool| {
        sqlx::query("UPDATE store SET away = $1").bind(away).execute(&w.env.st.db).await.unwrap();
    };
    /// The latest document of a number: what its receiver has said, and how often it had arrived when it was cancelled.
    struct Sent {
        id: String,
        country: &'static str,
        n: u32,
        said: Option<Code>,
        cancelled: Option<usize>,
    }
    let mut sent = vec![];
    for (country, number) in [("AE", 5), ("OM", 5), ("SK", 5)] {
        for n in 1..=number {
            sent.push(Sent { id: w.accepted(&document(country, n)).await, country, n, said: None, cancelled: None });
        }
    }
    // Those that a corrected one has replaced, and how often they had arrived if they had been cancelled.
    let mut replaced: Vec<(String, Option<usize>)> = vec![];
    let arrived = async |id: &str| {
        let instance = w.instance(id, "sbdh_instance_id").await;
        let got = w.c3.received.lock().unwrap().clone();
        got.iter().filter(|sbd| sbdh::parse(sbd).unwrap().0.instance_id == instance).count()
    };
    // Their receiver is hardly ever there, or often enough to refuse some.
    let away = [9, 5][roll(2) as usize];
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..3 {
        let st = fiscenvo_asp::AppState::with_pool((*w.env.st.cfg).clone(), pool(schema).await).unwrap();
        workers.spawn(fiscenvo_asp::jobs::worker(st, stopped.clone()));
    }
    // No waiting for hours: whatever nobody holds is due.
    let hurry = "UPDATE jobs SET run_at = now() WHERE done_at IS NULL AND run_at > now() + interval '300 ms'
                    AND locked_until IS NULL AND kind <> 'mls'";
    // Corner 5 answers what it has got and not decided yet (of one document), and says what it has said before once more.
    let answers = async |only: Option<&str>, code: Code| {
        let marks = match only {
            Some(id) => w.marks(id).await.to_vec(),
            None => vec![],
        };
        let got = w.env.c5.received.lock().unwrap().clone();
        for sbd in got.iter().filter(|sbd| marks.iter().all(|m| sbd.contains(m))) {
            let instance = sbdh::parse(sbd).unwrap().0.instance_id;
            let decided = w.env.c5.verdicts.lock().unwrap().get(&instance).copied();
            let code = decided.unwrap_or(code);
            let (h, mls) = mls_message("000773", &instance, code);
            // (A busy access point takes it another time.)
            if decided.is_none() && w.env.as4_send(&w.env.c5.creds, &h, &mls, &new_message_id()).await.0 == 200 {
                w.env.c5.verdicts.lock().unwrap().insert(instance, code);
            } else if decided.is_some() && only.is_some() {
                w.env.as4_send(&w.env.c5.creds, &h, &mls, &new_message_id()).await;
            }
        }
    };
    let begun = std::time::Instant::now();
    let mut weather = begun;
    let mut of = 0;
    while begun.elapsed() < Duration::from_secs(12) {
        if weather.elapsed() > Duration::from_millis(200) {
            weather = std::time::Instant::now();
            // The receiver is there now and then: with a receipt, with one that comes too late, or with a refusal.
            w.down(roll(10) < away);
            w.c3.delay_ms.store(if roll(3) == 0 { 1300 } else { 0 }, Relaxed);
            w.c3.refuse.store(roll(8) == 0, Relaxed);
            w.env.c5.down.store(roll(8) == 0, Relaxed);
            w.env.c5.refuse.store(roll(8) == 0, Relaxed);
            // Its status message is here before its receipt.
            w.env.c5.delay_ms.store(if roll(4) == 0 { 500 } else { 0 }, Relaxed);
            w.c5_busy(roll(3) == 0).await;
            store(roll(5) == 0).await;
            w.verdict(match roll(8) {
                0 => Some(Code::Rejected),
                1..=4 => None,
                _ => Some(Code::Accepted),
            });
            sqlx::query(hurry).execute(&w.env.st.db).await.unwrap();
        }
        // Mostly the same one again: what matters is what comes shortly after what.
        if roll(4) == 0 {
            of = roll(sent.len() as u64) as usize;
        }
        let id = sent[of].id.clone();
        match roll(12) {
            0..=2 if sent[of].said.is_none() && arrived(&id).await > 0 => {
                let code = if roll(10) < away { Code::Accepted } else { Code::Rejected };
                w.receiver_says(&id, code).await;
                sent[of].said = Some(code);
            }
            3..=7 => {
                let old = roll(4 * replaced.len().max(1) as u64) as usize;
                let id = Uuid::parse_str(replaced.get(old).map_or(&id, |(old, _)| old)).unwrap();
                fiscenvo_asp::pipeline::retry_with(&w.env.st, id, roll(3) == 0, "operator").await.unwrap();
            }
            8 if roll(4) == 0 => {
                if w.cancel(&id).await.0 == 202 {
                    sent[of].cancelled = Some(arrived(&id).await);
                }
            }
            11 if sent[of].said == Some(Code::Rejected) || sent[of].cancelled.is_some() => {
                let (code, v) = w.env.submit(&w.key, &document(sent[of].country, sent[of].n), None).await;
                assert!([202, 409].contains(&code), "{v}");
                if code == 202 {
                    replaced.push((id, sent[of].cancelled));
                    sent[of] = Sent { id: v["id"].as_str().unwrap().into(), said: None, cancelled: None, ..sent[of] };
                }
            }
            9 | 10 => answers(Some(&id), if roll(4) == 0 { Code::Rejected } else { Code::Accepted }).await,
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(roll(20))).await;
    }
    // Fair weather. The operator goes through what corner 5 has refused.
    w.down(false);
    w.c3.refuse.store(false, Relaxed);
    w.c3.delay_ms.store(0, Relaxed);
    w.env.c5.down.store(false, Relaxed);
    w.env.c5.refuse.store(false, Relaxed);
    w.env.c5.delay_ms.store(0, Relaxed);
    w.c5_busy(false).await;
    store(false).await;
    w.verdict(Some(Code::Accepted));
    let open = "SELECT count(*) FROM jobs WHERE done_at IS NULL AND kind NOT IN ('mls', 'webhook')";
    let refused = "SELECT id FROM documents WHERE fta_state IN ('rejected', 'failed')
                    UNION SELECT ref_id FROM jobs WHERE kind = 'report_withdraw' AND done_at IS NOT NULL AND last_error IS NOT NULL";
    let mut quiet = 0;
    for round in 0..200 {
        sqlx::query(hurry).execute(&w.env.st.db).await.unwrap();
        answers(None, Code::Accepted).await;
        if round % 5 == 4 {
            for id in sqlx::query_scalar(refused).fetch_all(&w.env.st.db).await.unwrap() {
                fiscenvo_asp::pipeline::retry_with(&w.env.st, id, false, "operator").await.unwrap();
            }
        }
        quiet = if w.env.count(open).await == 0 { quiet + 1 } else { 0 };
        if quiet > 12 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    stop.send(true).unwrap();
    while workers.join_next().await.is_some() {}
    let mut wrong = vec![];
    for (id, before) in &replaced {
        if before.is_some() && Some(arrived(id).await) > *before {
            wrong.push(format!("{id} was replaced and arrives"));
        }
    }
    for Sent { id, country, said, cancelled, .. } in &sent {
        let d = w.env.doc(&w.key, id).await;
        let (state, fta) = (d["state"].as_str().unwrap(), d["fta_state"].as_str().unwrap());
        // Corner 5's own books: a report that it accepted stands under its UUID until it accepts the withdrawal of that one.
        let verdicts = w.env.c5.verdicts.lock().unwrap().clone();
        let accepted = |sbd: &str| verdicts.get(&sbdh::parse(sbd).unwrap().0.instance_id) == Some(&Code::Accepted);
        let this = w.marks(id).await;
        let got = w.env.c5.received.lock().unwrap().clone();
        let got = got.iter().filter(|sbd| this.iter().all(|m| sbd.contains(m)));
        let (letters, uuids) = w.reported(id).await;
        let story: Vec<(char, String, bool)> =
            letters.chars().zip(uuids).zip(got).map(|((letter, uuid), sbd)| (letter, uuid, accepted(sbd))).collect();
        let mut standing = std::collections::BTreeSet::new();
        for (letter, uuid, _) in story.iter().filter(|(_, _, accepted)| *accepted) {
            if "SR".contains(*letter) {
                standing.insert(uuid)
            } else {
                standing.remove(&uuid)
            };
        }
        let stands = *country == "SK" && cancelled.is_none();
        let right = match state {
            "sent" | "delivered" => {
                standing.len() == 1 && fta == "accepted" && cancelled.is_none() && *said != Some(Code::Rejected)
            }
            "failed" if stands => standing.len() == usize::from(fta == "accepted"),
            "failed" => {
                standing.is_empty()
                    && ["withdrawn", "not_required"].contains(&fta)
                    && (cancelled.is_some() || *said != Some(Code::Accepted))
            }
            _ => false,
        };
        let arrived = arrived(id).await;
        if !right || cancelled.is_some_and(|before| arrived > before) {
            wrong.push(format!("{country} said={said:?} cancelled={cancelled:?} corner 5: {story:?}\n{d:#}"));
        }
    }
    // Whatever corner 5 has signed for has its receipt with the attempt, and what it has accepted shows one.
    let unsigned = "SELECT p.ref_id::text || ' ' || p.transmission FROM peer_acceptances p
                     WHERE p.transmission LIKE 'tdd%' AND NOT EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = p.ref_id
                                                                         AND a.transmission_key = p.transmission AND a.receipt IS NOT NULL)
                    UNION ALL
                    SELECT d.id::text || ' pending, and nothing will come of it' FROM documents d WHERE d.fta_state = 'pending'
                    UNION ALL
                    SELECT d.id::text || ' accepted' FROM documents d
                     WHERE d.fta_state = 'accepted' AND d.tdd_receipt IS NULL
                       AND EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = d.id AND a.report_no = d.tdd_report_no
                                      AND a.kind <> 'W' AND a.mls_code <> 'RE' AND a.receipt IS NOT NULL)";
    wrong.extend(sqlx::query_scalar::<_, String>(unsigned).fetch_all(&w.env.st.db).await.unwrap());
    assert!(
        wrong.is_empty() && w.env.count(open).await == 0,
        "STORM_SEED={seed}: {} wrong\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
