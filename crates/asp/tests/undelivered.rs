//! What becomes of a report when its document does not reach its receiver: given up, cancelled by its issuer, or confirmed
//! after all, for each authority that takes reports over Peppol; and a buyer who is not on Peppol, told before anything is
//! stored. Why something has failed, as its client reads it, and what its client can do: have it sent again, as the same
//! message or as another one. A document that the receiver refuses is in tests/pasr_edec.rs and tests/corner5.rs.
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
        // (Of a country without reports.)
        "NO" => bis_invoice(n, NO_SELLER, SLOVAK.buyer.endpoint),
        _ => SLOVAK.document(Kind::Invoice, n).unwrap(),
    }
}

/// A seller in each of the four countries, their buyers at another access point, and every authority's corner 5.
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
    let of = |s: &Sample| (s.seller.endpoint, s.seller.country, s.spec);
    for (seller, country, spec) in [of(&SLOVAK), of(omani()), (NO_SELLER, "NO", "bis-billing-3")] {
        let id = env.registered(client, seller).await;
        sqlx::query("UPDATE participants SET country = $2, specifications = ARRAY[$3] WHERE id = $1")
            .bind(id)
            .bind(country)
            .bind(spec)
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

    /// The client's own word to have it sent again.
    async fn send_again(&self, id: &str) -> (u16, Value) {
        self.env.call(&self.key, M::POST, &format!("/v1/documents/{id}/retry"), None).await
    }

    /// Its client cannot have it sent again, hears `why`, and nothing is queued.
    async fn not_again(&self, id: &str, why: &str) {
        let open = "SELECT count(*) FROM jobs WHERE done_at IS NULL";
        let before = self.env.count(open).await;
        let (code, v) = self.send_again(id).await;
        assert!(code == 409 && v["message"].as_str().unwrap().contains(why), "{why}: {code} {v}");
        assert_eq!(self.env.count(open).await, before, "{why}");
    }

    /// Reported; then the receiver's access point refuses the document for good the first time that it gets it, and nothing
    /// else runs.
    async fn refused(&self, country: &str, n: u32, fta: &str) -> String {
        let id = self.accepted(&document(country, n)).await;
        let held = "UPDATE jobs SET locked_until = now() + interval '1 minute' WHERE ref_id = $1 AND kind = 'send'";
        self.sql(held, &id).await;
        self.reaches(&id, "validated", fta).await;
        // (`pending` it is from the start: one that has no report yet needs no withdrawal.)
        let unbuilt =
            "SELECT count(*) FROM documents WHERE state = 'validated' AND fta_state = 'pending' AND tdd IS NULL";
        self.env.until("its report is built", async || self.env.count(unbuilt).await == 0).await;
        self.c3.refuse.store(true, Relaxed);
        self.sql("UPDATE jobs SET locked_until = NULL, run_at = now() WHERE ref_id = $1 AND kind = 'send'", &id).await;
        fiscenvo_asp::jobs::run_due(&self.env.st).await.unwrap();
        self.c3.refuse.store(false, Relaxed);
        self.reaches(&id, "failed", fta).await;
        id
    }

    /// One attempt to send it, and nothing else.
    async fn attempt(&self, st: &fiscenvo_asp::AppState, id: &str) {
        self.sql("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE ref_id = $1 AND done_at IS NULL", id).await;
        self.sql("UPDATE jobs SET run_at = now() WHERE ref_id = $1 AND kind = 'send'", id).await;
        fiscenvo_asp::jobs::run_due(st).await.unwrap();
    }

    /// The `failure` that the client reads: the same in the document, in the list and in the last webhook, and nothing of this
    /// service's own troubles in it.
    async fn failure(&self, id: &str) -> Value {
        let shown = self.env.doc(&self.key, id).await["failure"].clone();
        let (_, list) = self.env.get(&self.key, "/v1/documents?limit=200").await;
        let listed = list["items"].as_array().unwrap().iter().find(|d| d["id"] == id).unwrap();
        assert_eq!(listed["failure"], shown, "the list");
        let (_, told) = self.env.get(&self.key, "/v1/webhook/deliveries?limit=200").await;
        let mut told = told["items"].as_array().unwrap().iter().filter(|e| e["data"]["id"] == id).peekable();
        let last = told.peek().unwrap_or_else(|| panic!("no webhook of {id}"))["created_at"].clone();
        for event in told.take_while(|e| e["created_at"] == last) {
            assert_eq!(event["data"]["failure"], shown, "{event}");
        }
        let text = shown.to_string();
        assert!(!["://", "127.0.0.1", "HTTP", "error sending", "blob"].iter().any(|s| text.contains(s)), "{text}");
        shown
    }

    /// This service with another directory.
    async fn finds(&self, schema: &str, change: impl Fn(&mut Value)) -> fiscenvo_asp::AppState {
        let mut cfg = (*self.env.st.cfg).clone();
        let fiscenvo_asp::config::Directory::Static { path } = &mut cfg.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(&*path).unwrap()).unwrap();
        change(&mut peers);
        let there = std::path::Path::new(&*path).with_file_name(format!("asp-peers-{}.json", Uuid::new_v4()));
        std::fs::write(&there, peers.to_string()).unwrap();
        *path = there.to_str().unwrap().into();
        fiscenvo_asp::AppState::with_pool(cfg, pool(schema).await).unwrap()
    }

    /// The access point that the buyers move to, and this service when it finds them there.
    async fn moved(&self, schema: &str) -> (FakePeer, fiscenvo_asp::AppState) {
        let (cert, key) = self_signed("POP000444");
        let next = FakePeer::new(Credentials::from_pem(&cert, &key).unwrap(), None);
        let (l, url) = bind().await;
        serve(l, next.clone().router());
        let there = self.finds(schema, |peers| {
            for buyer in [BUYER, omani().buyer.endpoint, SLOVAK.buyer.endpoint] {
                peers[buyer] = json!({ "url": format!("{url}/as4"), "cert_pem": cert });
            }
        });
        (next, there.await)
    }

    /// This service where it finds no connection to anybody.
    async fn cut_off(&self, schema: &str) -> fiscenvo_asp::AppState {
        let closed = |peers: &mut Value| {
            for participant in [BUYER, omani().buyer.endpoint, SLOVAK.buyer.endpoint, "0242:000773"] {
                peers[participant]["url"] = json!("http://127.0.0.1:9/as4");
            }
        };
        self.finds(schema, closed).await
    }

    /// Every part of its evidence.
    async fn evidence(&self, id: &str) -> Value {
        self.env.get(&self.key, &format!("/v1/documents/{id}/evidence?part=all")).await.1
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

    /// `service-report` of the month in which the documents were stored.
    async fn service_report(&self) -> Value {
        let month = "SELECT to_char(min(created_at) AT TIME ZONE 'UTC', 'YYYY-MM') FROM documents";
        let month: String = sqlx::query_scalar(month).fetch_one(&self.env.st.db).await.unwrap();
        fiscenvo_asp::levels::measure(&self.env.st.db, &month).await.unwrap().json()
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
    for (n, now, one) in
        [(1, "attempts = 1", true), (2, "attempts = 0, woken = 1", true), (3, untried, true), (4, untried, false)]
    {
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
        // The operator reads what has happened: the document goes again, and the report, which was asleep, now as well; or,
        // with many documents, only what was given up.
        let many = ["--failed-since", "2026-01-01", "--yes", "--json"].map(str::to_string);
        let args = if one { vec![id.clone(), "--json".into()] } else { many.to_vec() };
        let done = fiscenvo_asp::ops::cli(&w.env.st, "document-retry", &args, "operator").await.unwrap();
        let done: Value = serde_json::from_str(&done).unwrap();
        let (jobs, asleep) = if one { (json!(["send", "report"]), 0) } else { (json!(["send"]), 1) };
        assert_eq!((&done["queued"][0]["jobs"], done["queued"].as_array().unwrap().len()), (&jobs, 1), "{now}: {done}");
        let entry = "SELECT detail->'queued' FROM audit_log WHERE action = 'document.retry' AND target = $1 ORDER BY id DESC LIMIT 1";
        let entry: Value = sqlx::query_scalar(entry).bind(&id).fetch_one(&w.env.st.db).await.unwrap();
        assert_eq!(entry, json!(["send"]), "{now}");
        let report = format!("SELECT count(*) FROM jobs WHERE ref_id = '{id}' AND kind = 'report' AND run_at > now()");
        assert_eq!(w.env.count(&report).await, asleep, "{now}");
        assert_eq!(clock().await, began, "{now}");
        w.reaches(&id, "sent", "accepted").await;
        assert_eq!((clock().await, w.reported(&id).await.0.as_str()), (began, "S"), "{now}");
    }
}

/// Its receiver says that it is there again, or has moved: the operator need not wait for hours, whatever of the document
/// waits. Nothing is given up for that, and a client cannot do it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_waits_for_its_next_attempt_is_tried_now_at_the_operators_word() {
    let w = need_db!(world("und_now").await);
    w.down(true);
    let id = w.accepted(&document("AE", 1)).await;
    w.reaches(&id, "validated", "accepted").await;
    w.attempt(&w.env.st, &id).await;
    // The next attempt is the last one, and hours away; somebody's answer has woken it once.
    let asleep = "UPDATE jobs SET attempts = max_attempts - 1, woken = 1, run_at = date_trunc('second', now()) + interval '5 hours'
                   WHERE ref_id = $1 AND kind = 'send'";
    w.sql(asleep, &id).await;
    let job = async |what: &str| {
        let sql =
            format!("SELECT ({what})::text FROM jobs WHERE ref_id = $1::uuid AND kind = 'send' AND done_at IS NULL");
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql)).bind(&id).fetch_one(&w.env.st.db).await.unwrap()
    };
    let entries = async || -> Vec<Value> {
        let sql = "SELECT detail FROM audit_log WHERE action = 'document.retry' ORDER BY id";
        sqlx::query_scalar(sql).fetch_all(&w.env.st.db).await.unwrap()
    };
    let until = job("to_char(run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')").await;
    w.not_again(&id, "nothing of it has failed").await;
    assert_eq!((job("run_at > now()").await.as_str(), entries().await.len()), ("true", 0));
    let again = async |id: &str| -> Value {
        let args = [id.to_string(), "--json".into()];
        let done = fiscenvo_asp::ops::cli(&w.env.st, "document-retry", &args, "operator:Jane Doe").await.unwrap();
        serde_json::from_str(&done).unwrap()
    };
    let done = again(&id).await;
    let queued = json!([{ "document": id, "jobs": ["send"], "waited_until": { "send": until } }]);
    assert_eq!(done, json!({ "queued": queued, "left_out": [] }));
    assert_eq!(
        job("run_at <= now() AND woken = 1 AND waits_for = 'ap:POP000333' AND locked_until IS NULL").await,
        "true"
    );
    // (Not among what was sent again: a client has five of those an hour.)
    assert_eq!(entries().await, [json!({ "queued": [], "confirm_c5_missing": false, "changed": ["send"] })]);
    // He is still away: that was no reason to give it up.
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    assert_eq!(
        (w.env.doc(&w.key, &id).await["state"].as_str(), job("run_at > now()").await),
        (Some("validated"), "true".into())
    );
    // However often somebody asks: that costs none of the attempts, which last for three days.
    w.sql("UPDATE jobs SET attempts = 9 WHERE ref_id = $1 AND kind = 'send'", &id).await;
    for _ in 0..3 {
        again(&id).await;
        fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
        assert_eq!(job("(attempts, woken, run_at > now() + interval '2 hours')").await, "(9,1,t)");
    }
    // A worker has it in hand: it stays with that one, as it is.
    let taken = "UPDATE jobs SET locked_until = now() + interval '1 minute' WHERE ref_id = $1 AND kind = 'send'";
    w.sql(taken, &id).await;
    let as_it_is = async || (job("concat(run_at, lease, locked_until, attempts)").await, entries().await.len());
    let before = as_it_is().await;
    assert!(w.retry(&id).await.unwrap_err().contains("nothing to retry"));
    assert_eq!(as_it_is().await, before);
    w.sql("UPDATE jobs SET locked_until = NULL WHERE ref_id = $1 AND kind = 'send'", &id).await;
    w.down(false);
    w.retry(&id).await.unwrap();
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    assert_eq!((w.env.doc(&w.key, &id).await["state"].as_str(), w.arrived(&id).await), (Some("sent"), 1));
    assert!(w.retry(&id).await.unwrap_err().contains("nothing to retry"), "it has arrived");
    // Corner 5 owes the answer to the report of another one: that has to be asked for first, and keeps nothing else back.
    w.down(true);
    w.verdict(None);
    let another = w.accepted(&document("AE", 2)).await;
    w.reaches(&another, "validated", "reported").await;
    w.an_hour_ago(&another).await;
    let asleep = "UPDATE jobs SET run_at = now() + interval '5 hours' WHERE ref_id = $1 AND kind = 'send'";
    w.sql(asleep, &another).await;
    let done = again(&another).await;
    assert_eq!(done["queued"][0]["jobs"], json!(["send"]), "{done}");
    assert!(done["left_out"][0]["why"].as_str().unwrap().contains("no answer from corner 5"), "{done}");
    assert!(w.retry(&another).await.unwrap_err().contains("--confirm-c5-missing"));

    // Every kind of job about a document, but not what only waits for the client to hear of it; nor a status message whose
    // receiver still has time to accept the document, nor what a worker is writing down at this moment (IRAS's job
    // comes before its document there: whoever waited for it now would wait for ever).
    let kinds = ["clear", "iras", "mls", "report", "report_withdraw", "send"];
    let jobs = "DELETE FROM jobs WHERE ref_id = $1";
    w.sql(jobs, &id).await;
    let waiting = "INSERT INTO jobs (kind, ref_id, attempts, max_attempts, run_at)
                   SELECT kind, $1, 1, 22, now() + interval '1 hour'
                     FROM unnest(ARRAY['clear', 'delay', 'iras', 'mls', 'report', 'report_withdraw', 'send']) kind";
    w.sql(waiting, &id).await;
    let due = async || {
        let done = fiscenvo_asp::pipeline::retry_with(&w.env.st, id.parse().unwrap(), false, "operator");
        let done = tokio::time::timeout(Duration::from_secs(8), done).await.expect("it waits for the worker").unwrap();
        let mut kinds: Vec<String> = done.due.into_iter().map(|(kind, _)| kind).collect();
        kinds.sort();
        (done.queued, kinds)
    };
    assert_eq!(due().await, (vec![], kinds.map(str::to_string).to_vec()));
    assert_eq!(due().await, (vec![], vec![]), "all of it is due already");
    let later = "UPDATE jobs SET run_at = now() + interval '1 hour', attempts = 0 WHERE ref_id = $1 AND kind IN ('iras', 'mls')";
    w.sql(later, &id).await;
    let mut worker = w.env.st.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM jobs WHERE kind = 'iras' FOR UPDATE").execute(&mut *worker).await.unwrap();
    assert_eq!(due().await, (vec![], vec![]));
    worker.rollback().await.unwrap();
    assert_eq!(due().await, (vec![], vec!["iras".to_string()]));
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

    // One whose report corner 5 has refused, and which another one would go out with.
    w.verdict(Some(Code::Rejected));
    let id = w.given_up("AE", 4, "rejected").await;
    w.reaches(&id, "failed", "not_required").await;
    w.down(false);
    assert_eq!(w.bulk(&["--failed-since", &yesterday]).await, []);
    // Nor when corner 5 refuses it between the selection and its turn.
    let only = Some(fiscenvo_asp::pipeline::Only::GivenUp(&["send"]));
    let again = fiscenvo_asp::pipeline::retry_only(&w.env.st, id.parse().unwrap(), false, only, "operator");
    assert_eq!(again.await.unwrap().queued, Vec::<&str>::new());
    w.rounds().await;
    assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("S", 0));
    let count = ["--failed-since", &yesterday].map(str::to_string);
    let count = fiscenvo_asp::ops::cli(&w.env.st, "document-retry", &count, "operator").await.unwrap();
    assert!(count.contains("corner 5 has refused its report: see why first"), "{count}");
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

/// The receiver's access point has signed for it, and the storage failed before that was recorded with the document. The same
/// when it had refused it before, and it went as another message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_that_was_signed_for_is_not_cancelled() {
    let w = need_db!(world("und_signed").await);
    let broken = "CREATE FUNCTION broken() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'storage'; END $$;
                  CREATE TRIGGER broken BEFORE UPDATE ON documents FOR EACH ROW WHEN (NEW.receipt IS NOT NULL AND OLD.receipt IS NULL)
                      EXECUTE FUNCTION broken()";
    sqlx::raw_sql(broken).execute(&w.env.st.db).await.unwrap();
    let first = w.accepted(&document("AE", 1)).await;
    let another = w.refused("OM", 1, "accepted").await;
    assert_eq!(w.send_again(&another).await.0, 202);
    for id in [&first, &another] {
        w.reaches(id, "validated", "accepted").await;
        w.env.until("signed for", async || w.arrived(id).await == 1).await;
        let (code, v) = w.cancel(id).await;
        assert!(code == 409 && v.contains("has signed for it"), "{code} {v}");
        // Nor is it given up at its last attempt.
        w.last_attempt(id).await;
        assert_eq!(w.env.doc(&w.key, id).await["state"], "validated");
        w.sql("UPDATE jobs SET created_at = now() - interval '10 minutes' WHERE ref_id = $1", id).await;
    }
    w.rounds().await;
    sqlx::raw_sql("DROP TRIGGER broken ON documents").execute(&w.env.st.db).await.unwrap();
    for id in [&first, &another] {
        w.reaches(id, "sent", "accepted").await;
        assert_eq!((w.reported(id).await.0.as_str(), w.arrived(id).await), ("S", 1));
        assert!(!w.events(id).await.contains("delayed"), "it is with its receiver");
    }
    assert_eq!(w.c3.duplicates.load(Relaxed), 0);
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

/// UAE SA 1.0.5, table 16.3, row 6: what corner 5 has refused it does not have. Another one goes there with the
/// document, and somebody has to see first why the last one was refused: that is the operator's word, not the client's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_that_corner_5_refused_is_not_taken_back() {
    let w = need_db!(world("und_refused").await);
    let hook = json!({ "url": w.env.hook_url });
    assert_eq!(w.env.call(&w.key, M::PUT, "/v1/webhook", Some(hook)).await.0, 200);
    let refused = "the tax authority has refused its report: your service provider has to look at that first";
    for country in ["AE", "OM"] {
        w.verdict(Some(Code::Rejected));
        let id = w.given_up(country, 1, "rejected").await;
        for fta in ["rejected", "not_required"] {
            w.reaches(&id, "failed", fta).await;
            let failure = w.failure(&id).await;
            assert_eq!((&failure["code"], &failure["repair"]), (&json!("not_delivered"), &json!("operator")), "{fta}");
            w.not_again(&id, refused).await;
        }
        let d = w.env.doc(&w.key, &id).await;
        assert!(d["events"].to_string().contains("corner 5 has not taken its Tax Data Document"), "{d}");
        w.verdict(Some(Code::Accepted));
        w.down(false);
        w.rounds().await;
        assert_eq!((w.reported(&id).await.0.as_str(), w.arrived(&id).await), ("S", 0), "{country}");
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

/// Corner 5 has as many reports in hand as it may, for minutes. The others stand in line: they do not keep the worker busy
/// with nothing else, however many they are, and as soon as there is room the oldest goes first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_waits_for_a_busy_receiver_stands_in_line() {
    let w = need_db!(world_with("und_line", |c| c.cluster.peer_send_max_concurrent = 2).await);
    w.c5_busy(true).await;
    for n in 1..=20 {
        w.accepted(&document("AE", n)).await;
    }
    // (Whatever kept them from corner 5 the last time is over.)
    let before =
        "UPDATE jobs SET attempts = 3, waits_for = 'smp:elsewhere', last_error = 'no SMP' WHERE kind = 'report'";
    sqlx::query(before).execute(&w.env.st.db).await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(fiscenvo_asp::jobs::worker(w.env.st.clone(), stopped));
    let until = async |what: &str, n: i64, documents: &str| {
        for _ in 0..150 {
            if w.env.count(&format!("SELECT count(*) FROM documents WHERE {documents}")).await == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("not all {what}");
    };
    // Their buyers' access point has two places too, and is quick.
    until("sent", 20, "state = 'sent' AND fta_state = 'pending'").await;
    let in_line = "SELECT count(*) FROM jobs WHERE kind = 'report' AND waits_for IS NULL AND last_error IS NULL AND attempts IN (3, 4)";
    for waited in 0.. {
        if w.env.count(in_line).await == 20 {
            break;
        }
        assert!(waited < 300, "not all of them know that they stand in line");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let in_vain = || w.env.st.metrics.jobs_deferred.load(Relaxed);
    let (before, since) = (in_vain(), std::time::Instant::now());
    for waited in 0.. {
        if in_vain() > before {
            break;
        }
        assert!(waited < 300, "nobody in line asks any more");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    // For each of the two places at corner 5 four times a second, however many they are.
    let (asked, seconds) = (in_vain() - before, since.elapsed().as_secs_f64());
    assert!((asked as f64) < 4.0 + 8.0 * seconds, "{asked} in {seconds} s");
    for (age, shown) in [("9 minutes", None), ("11 minutes", Some(false)), ("2 days", Some(true))] {
        let since = format!("UPDATE jobs SET created_at = now() - interval '{age}' WHERE kind = 'report'");
        sqlx::query(sqlx::AssertSqlSafe(since)).execute(&w.env.st.db).await.unwrap();
        let status: Value = serde_json::from_str(&fiscenvo_asp::ops::status(&w.env.st, true).await.unwrap().0).unwrap();
        let waiting = status["waiting"]["rows"].as_array().unwrap().iter().find(|row| row["what"] == "report");
        assert_eq!(waiting.map(|row| row["for_a_day"] == true), shown, "{age}: {status}");
        let Some(row) = waiting else { continue };
        assert_eq!((&row["waiting"], &row["who"]), (&json!(20), &Value::Null), "{age}");
        assert!(row["reason"].as_str().unwrap().contains("is busy with our other messages"), "{row}");
    }
    // As if none would ask by itself again for almost a minute. But whoever gives a place back calls the next one.
    let soon =
        "kind = 'report' AND done_at IS NULL AND (locked_until IS NOT NULL OR run_at < now() + interval '40 seconds')";
    while w.env.count(&format!("SELECT count(*) FROM jobs WHERE {soon}")).await > 0 {
        let later =
            format!("UPDATE jobs SET run_at = now() + interval '55 seconds' WHERE locked_until IS NULL AND {soon}");
        sqlx::query(sqlx::AssertSqlSafe(later)).execute(&w.env.st.db).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // (But for one that another worker has tried since, in vain: that one waits for its next attempt. And for one that the operator
    // has put aside: docs/DEPLOYMENT.md, "Back to 2.1 or 2.0.1".)
    let failed = "UPDATE jobs SET last_error = 'no answer', wake_from = now() + interval '3 minutes'
                   WHERE id = (SELECT max(id) FROM jobs WHERE kind = 'report')";
    sqlx::query(failed).execute(&w.env.st.db).await.unwrap();
    let aside = "UPDATE jobs SET run_at = now() + interval '1 year', waits_for = NULL
                  WHERE id = (SELECT min(id) FROM jobs WHERE kind = 'report')";
    sqlx::query(aside).execute(&w.env.st.db).await.unwrap();
    w.c5_busy(false).await;
    let first = w.accepted(&document("AE", 21)).await;
    until("reported", 19, "state = 'sent' AND fta_state = 'accepted'").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let waits = "SELECT count(*) FROM jobs WHERE kind = 'report' AND done_at IS NULL AND run_at > now() + interval '10 seconds'";
    assert_eq!(w.env.count(waits).await, 2);
    let out_of_turn = format!(
        "SELECT count(*) FROM (SELECT tdd_sent_at < lag(tdd_sent_at) OVER (ORDER BY created_at) AS early
                                 FROM documents WHERE id <> '{first}') d WHERE early"
    );
    assert_eq!(w.env.count(&out_of_turn).await, 0);
    stop.send(true).unwrap();
    worker.await.unwrap();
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
    assert!(w.retry(&id).await.unwrap_err().contains("or it is being tried, or about to be"));
    let later =
        "UPDATE jobs SET run_at = now() + interval '1 hour' WHERE ref_id = $1 AND kind = 'send' AND done_at IS NULL";
    w.sql(later, &id).await;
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
    // It accepts both, and no receipt can be had for the second one any more, as its repeat is refused: the first one has one.
    let id = w.accepted(&document("AE", 11)).await;
    w.reaches(&id, "sent", "reported").await;
    let first = w.instance(&id, "tdd_instance_id").await;
    w.env.c5.loses_receipts.store(true, Relaxed);
    w.retry_unanswered(&id).await.unwrap();
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    w.env.c5.loses_receipts.store(false, Relaxed);
    for report in [&w.instance(&id, "tdd_instance_id").await, &first] {
        w.say(report, &w.env.c5, Code::Accepted).await;
    }
    w.env.c5.refuse.store(true, Relaxed);
    let open = "SELECT count(*) FROM jobs WHERE kind = 'report' AND done_at IS NULL";
    w.env.until("refused", async || w.env.count(open).await == 0).await;
    w.env.c5.refuse.store(false, Relaxed);
    assert_eq!(
        (w.env.doc(&w.key, &id).await["fta_state"].as_str(), w.reported(&id).await.0.as_str()),
        (Some("accepted"), "SS")
    );
    w.has_evidence(&id, "tdd", &first).await;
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
    w.not_again(&id, "the tax authority has refused its report").await;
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
            // (And once more, in other words, which count as little as any after the first.)
            let (h, mls) = mls_message("000773", &first, Code::Rejected);
            let mls = mls.replace("The document failed validation", "Rejected");
            assert_eq!(w.env.as4_send(&w.env.c5.creds, &h, &mls, &new_message_id()).await.0, 200);
            w.env.c5.delay_ms.store(0, Relaxed);
            worker.await.unwrap();
        } else {
            w.reaches(&id, "sent", "failed").await;
            w.say(&first, &w.env.c5, Code::Rejected).await;
        }
        w.env.c5.refuse.store(false, Relaxed);
        let d = w.env.doc(&w.key, &id).await;
        assert_eq!(d["fta_state"], "rejected");
        assert_eq!(d["failure"]["reasons"][0]["text"], "The document failed validation", "{n}");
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
    for (country, reported, fta, repair) in
        [("AE", "accepted", "withdrawn", "credit_note"), ("NO", "not_required", "not_required", "correct")]
    {
        let id = w.given_up(country, 1, reported).await;
        w.reaches(&id, "failed", fta).await;
        w.sql("UPDATE documents SET as4_timestamp = as4_timestamp - interval '3 days' WHERE id = $1", &id).await;
        for _ in 0..2 {
            w.receiver_says(&id, Code::Rejected).await;
            assert_eq!(w.events(&id).await.matches("MLS RE").count(), 1, "{country}");
        }
        // That status message has come, and three days late.
        let month = w.service_report().await;
        let levels = month["levels"].as_array().unwrap();
        let answers = levels.iter().find(|l| l["level"] == "mls-received").unwrap();
        let late = answers["breaches"].as_array().unwrap().iter().find(|b| b["document_id"] == id.as_str());
        let late = late.unwrap_or_else(|| panic!("{country}: {month:#}"));
        assert!(late["seconds"].as_f64().unwrap() > 250_000.0 && late["access_point"] == "POP000333", "{late}");
        assert_eq!(month["documents_not_measured"], 0, "{month:#}");
        let failure = &w.env.doc(&w.key, &id).await["failure"];
        assert_eq!(
            (&failure["code"], &failure["repair"]),
            (&json!("refused_by_receiver"), &json!(repair)),
            "{failure}"
        );
        assert!(w.retry(&id).await.unwrap_err().contains("nothing to retry"), "{country}");
    }
}

/// Why a document or its report has failed, and what helps: for software, for people, and in the other side's own words.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whatever_fails_says_why_and_what_helps() {
    let w = need_db!(world("und_why").await);
    let hook = json!({ "url": w.env.hook_url });
    assert_eq!(w.env.call(&w.key, M::PUT, "/v1/webhook", Some(hook)).await.0, 200);
    let says = async |id: &str, code: &str, repair: Value, words: &str| {
        let failure = w.failure(id).await;
        assert_eq!((&failure["code"], &failure["repair"]), (&json!(code), &repair), "{failure}");
        assert!(failure["message"].as_str().unwrap().contains(words), "{failure}");
        failure["reasons"].clone()
    };
    let reason = |code: Option<&str>, text: &str, location: Option<&str>| json!({ "code": code, "text": text, "location": location });

    // On its way nothing has failed. Then its receiver's access point has not answered for three days.
    w.down(true);
    let id = w.accepted(&document("OM", 1)).await;
    w.reaches(&id, "validated", "accepted").await;
    assert_eq!(w.failure(&id).await, Value::Null);
    w.last_attempt(&id).await;
    let words = "in three days: the receiver's access point POP000333 does not answer";
    assert_eq!(says(&id, "not_delivered", json!("retry"), words).await, json!([]));
    // An older release has kept nothing, and a later one may know more codes.
    for kept in
        ["UPDATE documents SET failure = NULL WHERE id = $1", "UPDATE documents SET failure = 'x' WHERE id = $1"]
    {
        w.sql(kept, &id).await;
        let failure = &w.env.doc(&w.key, &id).await["failure"];
        assert_eq!((&failure["code"], &failure["repair"]), (&json!("not_delivered"), &json!("retry")), "{failure}");
        assert!(failure["message"].as_str().unwrap().ends_with("its events say more"), "{failure}");
    }
    assert_eq!(w.cancel(&id).await.0, 202);
    assert_eq!(says(&id, "cancelled", json!("correct"), "cancelled by its issuer").await, json!([]));
    w.down(false);

    // Its receiver refuses it: the number of an Emirati document stays taken.
    for (country, n, repair) in [("AE", 1, "credit_note"), ("OM", 2, "correct")] {
        let id = w.accepted(&document(country, n)).await;
        w.reaches(&id, "sent", "accepted").await;
        let (h, mls) = mls_message("000333", &w.instance(&id, "sbdh_instance_id").await, Code::Rejected);
        let issue = |code: &str, text: &str, at: &str| {
            format!(
                "<cac:LineResponse><cac:LineReference><cbc:LineID>{at}</cbc:LineID></cac:LineReference><cac:Response><cbc:Description>{text}</cbc:Description><cac:Status><cbc:StatusReasonCode>{code}</cbc:StatusReasonCode></cac:Status></cac:Response></cac:LineResponse>"
            )
        };
        let issues = issue("BV", "[BR-02] no number", "/Invoice/cbc:ID")
            + &issue("SV", "not UBL", "NA")
            + "</cac:DocumentResponse>";
        let mls = mls.replace("</cac:DocumentResponse>", &issues);
        assert_eq!(w.env.as4_send(&w.c3.creds, &h, &mls, &new_message_id()).await.0, 200);
        let reasons = says(&id, "refused_by_receiver", json!(repair), "refused the document").await;
        let said = [
            reason(None, "The document failed validation", None),
            reason(Some("BV"), "[BR-02] no number", Some("/Invoice/cbc:ID")),
            reason(Some("SV"), "not UBL", None),
        ];
        assert_eq!(reasons, json!(said), "{country}");
    }

    // Its access point refuses the message, whatever is in it.
    let id = w.refused("SK", 1, "accepted").await;
    let reasons = says(&id, "refused_by_access_point", json!("retry"), "does not take the message").await;
    assert_eq!(reasons, json!([reason(Some("EBMS:0003"), "refused", None)]));
    // Nobody has it on Peppol.
    let id = w.accepted(&bis_invoice(1, NO_SELLER, "9914:ATU99999999")).await;
    w.reaches(&id, "failed", "not_required").await;
    says(&id, "receiver_not_on_peppol", json!("retry"), "not on Peppol").await;
    // This service cannot read what it has stored.
    let id = w.accepted(&document("NO", 2)).await;
    w.sql("UPDATE documents SET payload = 'x' WHERE id = $1", &id).await;
    w.last_attempt(&id).await;
    says(&id, "service_error", json!("operator"), "a problem of this service").await;

    // Its report, while the document is with its receiver: refused by the authority, or never delivered there.
    w.verdict(Some(Code::Rejected));
    let id = w.accepted(&document("AE", 2)).await;
    w.reaches(&id, "sent", "rejected").await;
    let reasons = says(&id, "report_refused", json!("operator"), "refused by the FTA").await;
    let said = [reason(None, "The tax data document was rejected", None), reason(Some("BV"), "[FTA] rejected", None)];
    assert_eq!(reasons, json!(said));
    w.env.c5.down.store(true, Relaxed);
    let id = w.accepted(&document("OM", 3)).await;
    w.reaches(&id, "sent", "pending").await;
    w.sql("UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE ref_id = $1 AND kind = 'report'", &id)
        .await;
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    assert_eq!(says(&id, "report_not_delivered", json!("retry"), "delivered to the OTA").await, json!([]));
}

/// What the operator could do its client can: have a document sent again that was not delivered, a few times an hour. Not one
/// that is on its way, refused, cancelled or somebody else's, and it hears why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_has_its_document_sent_again() {
    let w = need_db!(world("und_client").await);
    let refused = async |id: &str, why: &str| {
        let (code, v) = w.send_again(id).await;
        assert!(code == 409 && v["message"].as_str().unwrap().contains(why), "{why}: {code} {v}");
    };
    w.down(true);
    let id = w.accepted(&document("AE", 1)).await;
    refused(&id, "nothing of it has failed").await;
    w.reaches(&id, "validated", "accepted").await;
    w.last_attempt(&id).await;
    // Somebody else, with a key that only reads, or of nothing.
    let (_, other) = w.env.client("Other", ALL).await;
    let client: Uuid = sqlx::query_scalar("SELECT client_id FROM documents").fetch_one(&w.env.st.db).await.unwrap();
    let reads = w.env.key(client, &["documents:read"]).await;
    for (key, id, code) in [(&other, id.as_str(), 404), (&reads, &id, 403), (&w.key, "not-an-id", 404)] {
        assert_eq!(w.env.call(key, M::POST, &format!("/v1/documents/{id}/retry"), None).await.0, code);
    }
    // Five times within an hour, and no more until that is over.
    for n in 1..=5 {
        let (code, d) = w.send_again(&id).await;
        assert_eq!((code, &d["state"], &d["failure"]), (202, &json!("validated"), &Value::Null), "{n}: {d}");
        refused(&id, "nothing of it has failed").await;
        w.last_attempt(&id).await;
    }
    let (code, v) = w.send_again(&id).await;
    assert_eq!((code, &v["error"]), (429, &json!("rate_limited")), "{v}");
    let an_hour_later = "ALTER TABLE audit_log DISABLE TRIGGER audit_log_stays;
                         UPDATE audit_log SET at = at - interval '61 minutes'";
    sqlx::raw_sql(an_hour_later).execute(&w.env.st.db).await.unwrap();
    w.down(false);
    assert_eq!(w.send_again(&id).await.0, 202);
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!((w.arrived(&id).await, w.reported(&id).await.0.as_str()), (1, "S"));
    assert!(w.events(&id).await.contains("retried by the client after the attempts ran out"));
    refused(&id, "nothing of it has failed").await;

    // Its report is being taken back: too early. However often its client asks, corner 5 gets nothing sooner for that. The
    // operator's word has it go on at once, also what it waits for itself.
    w.env.c5.down.store(true, Relaxed);
    let id = w.refused("AE", 4, "pending").await;
    w.env.run_jobs().await;
    let later = "UPDATE jobs SET run_at = now() + interval '5 hours' WHERE ref_id = $1 AND done_at IS NULL";
    w.sql(later, &id).await;
    let due =
        "SELECT count(*) FROM jobs WHERE kind IN ('report', 'report_withdraw') AND done_at IS NULL AND run_at <= now()";
    let entries = "SELECT count(*) FROM audit_log WHERE action = 'document.retry'";
    let before = w.env.count(entries).await;
    for _ in 0..6 {
        refused(&id, "is being taken back").await;
    }
    assert_eq!((w.env.count(due).await, w.env.count(entries).await), (0, before));
    assert!(w.retry(&id).await.unwrap_err().contains("is being taken back"));
    assert_eq!((w.env.count(due).await, w.env.count(entries).await), (2, before + 1));
    w.env.c5.down.store(false, Relaxed);
    w.reaches(&id, "failed", "withdrawn").await;
    let id = w.given_up("AE", 2, "accepted").await;
    w.env.c5.delay_ms.store(15_000, Relaxed);
    let worker = w.worker();
    let there =
        "SELECT count(*) FROM documents WHERE tdd_withdraw_peer_ap IS NOT NULL AND tdd_withdraw_receipt IS NULL";
    while w.env.count(there).await == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    refused(&id, "is being taken back: send it again once its fta_state is withdrawn").await;
    w.env.c5.delay_ms.store(0, Relaxed);
    worker.await.unwrap();
    w.reaches(&id, "failed", "withdrawn").await;
    w.down(false);
    assert_eq!(w.send_again(&id).await.0, 202);
    w.reaches(&id, "sent", "accepted").await;

    // The withdrawal was given up, and corner 5 may have it all the same: only that goes again now, and not the document yet.
    w.verdict(None);
    let id = w.given_up("AE", 5, "reported").await;
    w.env.c5.loses_receipts.store(true, Relaxed);
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    w.env.c5.loses_receipts.store(false, Relaxed);
    w.env.c5.refuse.store(true, Relaxed);
    let open = "SELECT count(*) FROM jobs WHERE kind = 'report_withdraw' AND done_at IS NULL";
    w.env.until("refused", async || w.env.count(open).await == 0).await;
    w.env.c5.refuse.store(false, Relaxed);
    refused(&id, "is being taken back").await;
    w.verdict(Some(Code::Accepted));
    w.answer(&id, "tdd_withdraw_instance_id", &w.env.c5, Code::Accepted).await;
    w.env.until("its receipt", async || w.env.count(open).await == 0).await;
    w.down(false);
    assert_eq!(w.send_again(&id).await.0, 202);
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!((w.arrived(&id).await, w.reported(&id).await.0.as_str()), (1, "SWS"));

    // The document goes, and not the report that corner 5 has refused: somebody has to see why first.
    w.verdict(Some(Code::Rejected));
    let slovak = w.given_up("SK", 2, "rejected").await;
    w.down(false);
    assert_eq!(w.send_again(&slovak).await.0, 202);
    w.reaches(&slovak, "sent", "rejected").await;
    w.rounds().await;
    assert_eq!((w.arrived(&slovak).await, w.reported(&slovak).await.0.as_str()), (1, "S"));
    w.verdict(Some(Code::Accepted));

    // Refused by its receiver, cancelled, or its report refused.
    w.receiver_says(&id, Code::Rejected).await;
    refused(&id, "its number stays taken").await;
    let id = w.accepted(&document("OM", 1)).await;
    w.reaches(&id, "sent", "accepted").await;
    w.receiver_says(&id, Code::Rejected).await;
    refused(&id, "submit the corrected document under the same number").await;
    let id = w.given_up("SK", 1, "accepted").await;
    assert_eq!(w.cancel(&id).await.0, 202);
    refused(&id, "it was cancelled").await;
    w.down(false);
    w.verdict(Some(Code::Rejected));
    let id = w.accepted(&document("AE", 3)).await;
    w.reaches(&id, "sent", "rejected").await;
    refused(&id, "your service provider has to look at that first").await;
}

/// The report of a received document is its receiver's, also that of one which was refused here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_report_of_a_received_document_is_sent_again_by_its_receiver() {
    let env = need_db!(setup("und_received").await);
    let (_, (_, key)) = env.seller_and_buyer().await;
    let (cert, private) = self_signed("POP000222");
    let sender = Credentials::from_pem(&cert, &private).unwrap();
    let wrong =
        |xml: String| xml.replace("AED\">1050.00</cbc:TaxInclusiveAmount", "AED\">1051.00</cbc:TaxInclusiveAmount");
    for (n, xml, state, status) in
        [(1, invoice(1), "validated", "failed"), (2, wrong(invoice(2)), "rejected", "rejected")]
    {
        env.c5.down.store(true, Relaxed);
        let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
        assert_eq!(env.as4_send(&sender, &h, &xml, &new_message_id()).await.0, 200);
        let list = env.get(&key, "/v1/documents?direction=inbound&limit=1").await.1;
        let id = list["items"][0]["id"].as_str().unwrap().to_string();
        let last = "UPDATE jobs SET max_attempts = attempts + 1 WHERE kind = 'report' AND done_at IS NULL";
        sqlx::query(last).execute(&env.st.db).await.unwrap();
        env.until("given up", async || env.doc(&key, &id).await["fta_state"] == "failed").await;
        let d = env.doc(&key, &id).await;
        assert_eq!((d["state"].as_str(), d["status"].as_str()), (Some(state), Some(status)), "{n}: {d}");
        let failure = &d["failure"];
        assert_eq!((&failure["code"], &failure["repair"]), (&json!("report_not_delivered"), &json!("retry")), "{d}");
        env.c5.down.store(false, Relaxed);
        let (code, d) = env.call(&key, M::POST, &format!("/v1/documents/{id}/retry"), None).await;
        assert_eq!((code, &d["failure"]), (202, &Value::Null), "{d}");
        env.until("reported", async || env.doc(&key, &id).await["fta_state"] == "accepted").await;
    }
}

/// An access point has refused the document each time that it went out, and remembers its MessageId: sent again it is another
/// message, which arrives once. Its first report counts, but for the UAE's, which names the message. Whoever looks for either
/// message finds the document.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_refused_each_time_goes_again_as_another_message() {
    let w = need_db!(world("und_another").await);
    w.c3.remembers.store(true, Relaxed);
    let ask = async |command: &str, what: &str| -> Value {
        let args = [what.to_string(), "--json".into()];
        serde_json::from_str(&fiscenvo_asp::ops::cli(&w.env.st, command, &args, "operator").await.unwrap()).unwrap()
    };
    for (n, country) in [(1, "AE"), (2, "OM"), (3, "SK"), (4, "NO")] {
        let fta = if country == "NO" { "not_required" } else { "accepted" };
        let id = w.refused(country, n, fta).await;
        let first = w.instance(&id, "sbdh_instance_id").await;
        let story = if country == "AE" {
            let (code, v) = w.send_again(&id).await;
            assert!(code == 409 && v["message"].as_str().unwrap().contains("being taken back"), "{v}");
            w.reaches(&id, "failed", "withdrawn").await;
            "SWS"
        } else {
            if country == "NO" { "" } else { "S" }
        };
        assert_eq!(w.send_again(&id).await.0, 202, "{country}");
        w.reaches(&id, "sent", fta).await;
        let second = w.instance(&id, "sbdh_instance_id").await;
        assert_ne!(first, second);
        assert_eq!((w.arrived(&id).await, w.reported(&id).await.0.as_str()), (1, story), "{country}");
        assert!(w.events(&id).await.contains("sent again by the client, as another message"), "{country}");
        if country == "AE" {
            let names = |report: &str| report.contains(&format!("TransportHeaderID>{second}</"));
            let reports = w.env.c5.received.lock().unwrap().clone();
            assert_eq!(reports.iter().map(|r| names(r)).collect::<Vec<_>>(), [false, false, true]);
        }

        let evidence = w.evidence(&id).await;
        let earlier = &evidence["earlier_transmissions"];
        assert_eq!(earlier.as_array().map(Vec::len), Some(1), "{earlier}");
        assert_eq!((&earlier[0]["instance_id"], &earlier[0]["peer_ap"]), (&json!(first), &json!("POP000333")));
        assert!(earlier[0]["sent_at"].is_string() && earlier[0]["confirmed_at"].is_null(), "{earlier}");
        let today = time::OffsetDateTime::now_utc().date();
        let export = format!("{}/v1/archive/export?from={today}&to={}", w.env.api, today.next_day().unwrap());
        let export = w.env.http.get(export).bearer_auth(&w.key).send().await.unwrap().text().await.unwrap();
        let line = export.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|l| l["id"] == id).unwrap();
        assert_eq!(&line["earlier_transmissions"], earlier);

        let (old, new) = (earlier[0]["as4_message_id"].as_str().unwrap(), evidence["as4_message_id"].as_str().unwrap());
        assert_ne!(old, new);
        for quoted in [&first, &second, old, new] {
            let found = ask("document-find", quoted).await;
            assert_eq!((found.as_array().map(Vec::len), &found[0]["document"]), (Some(1), &json!(id)), "{quoted}");
        }
        let shown = ask("document-show", &id).await;
        let messages = shown["messages"].as_array().unwrap();
        let of = |name: &str| messages.iter().find(|m| m["message"] == name).unwrap();
        let (was, is) = (of("earlier document"), of("document"));
        assert_eq!((&was["as4_id"], &is["as4_id"]), (&json!(old), &json!(new)));
        assert!(was["refused"].is_string() && was["receipt"].is_null() && is["refused"].is_null(), "{shown:#}");
        assert!(is["receipt"].is_string(), "{shown:#}");
        let received = "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND other_ap = 'POP000333'";
        assert_eq!(w.env.count(received).await, i64::from(n), "Peppol's statistics");
        // The answer to the second one is the one that counts.
        w.receiver_says(&id, Code::Accepted).await;
        assert_eq!(w.env.doc(&w.key, &id).await["state"], "delivered");
    }
    // Refused once more: a third message.
    let id = w.refused("NO", 5, "not_required").await;
    assert_eq!(w.send_again(&id).await.0, 202);
    w.c3.refuse.store(true, Relaxed);
    w.attempt(&w.env.st, &id).await;
    w.c3.refuse.store(false, Relaxed);
    assert_eq!(w.send_again(&id).await.0, 202);
    w.reaches(&id, "sent", "not_required").await;
    let earlier = w.evidence(&id).await["earlier_transmissions"].clone();
    assert_eq!((earlier.as_array().map(Vec::len), w.arrived(&id).await), (Some(2), 1), "{earlier}");
    for message in earlier.as_array().unwrap() {
        for quoted in ["instance_id", "as4_message_id"] {
            let found = ask("document-find", message[quoted].as_str().unwrap()).await;
            assert_eq!(found[0]["document"], id, "{message}");
        }
    }
    // Cancelled instead: its receiver does not have it, and nobody has to be told.
    let id = w.refused("OM", 6, "accepted").await;
    assert_eq!(w.cancel(&id).await.0, 202);
    assert!(!w.events(&id).await.contains("may have the document all the same"));
    w.reaches(&id, "failed", "withdrawn").await;
}

/// The first attempt had no answer, and the second one was refused: the receiver may have the document, and here he has. It goes
/// as the same message for as long as it takes, so that he does not book it twice, and he has the last word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_that_may_be_there_goes_again_as_it_was() {
    let w = need_db!(world_with("und_maybe_there", |c| c.http_timeout = Duration::from_millis(900)).await);
    w.c3.remembers.store(true, Relaxed);
    // By a node of the release before, which did not count: before one of ours did, or after one that had found no connection.
    for (n, country, counted) in [(1, "AE", "1"), (2, "SK", "NULL"), (3, "SK", "0")] {
        let id = w.accepted(&document(country, n)).await;
        w.c3.delay_ms.store(1300, Relaxed);
        w.attempt(&w.env.st, &id).await;
        w.c3.delay_ms.store(0, Relaxed);
        match counted {
            "NULL" => w.sql("UPDATE documents SET send_unanswered = NULL WHERE id = $1", &id).await,
            "0" => w.sql("UPDATE documents SET send_unanswered = 0 WHERE id = $1", &id).await,
            _ => {}
        }
        w.c3.refuse.store(true, Relaxed);
        w.attempt(&w.env.st, &id).await;
        w.c3.refuse.store(false, Relaxed);
        let first = w.instance(&id, "sbdh_instance_id").await;
        for said in ["EBMS:0003", "EBMS:4001"] {
            let d = w.env.doc(&w.key, &id).await;
            let failure = &d["failure"];
            assert_eq!(
                (&failure["code"], &failure["repair"]),
                (&json!("refused_by_access_point"), &json!("operator")),
                "{d}"
            );
            assert_eq!(failure["reasons"][0]["code"], said, "{d}");
            assert_eq!(w.send_again(&id).await.0, 202, "{country}");
            w.attempt(&w.env.st, &id).await;
        }
        let events = w.events(&id).await;
        assert_eq!(events.matches("sent again by the client, as the same message").count(), 2, "{events}");
        assert!(!events.contains("the attempts ran out"), "it was refused: {events}");
        assert_eq!((w.instance(&id, "sbdh_instance_id").await, w.arrived(&id).await), (first, 1), "{country}");
        assert_eq!(w.evidence(&id).await["earlier_transmissions"], json!([]));
        w.receiver_says(&id, Code::Accepted).await;
        w.reaches(&id, "delivered", "accepted").await;
        assert_eq!(w.arrived(&id).await, 1);
    }
}

/// Corner 5's access point has refused a report each time, a correction or the withdrawal, and remembers it: sent again it is
/// another message of the same kind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_refused_each_time_goes_again_as_another_message() {
    let w = need_db!(world("und_report_again").await);
    w.env.c5.remembers.store(true, Relaxed);
    let refuse = |refuse: bool| w.env.c5.refuse.store(refuse, Relaxed);
    for (n, country) in [(1, "AE"), (2, "OM"), (3, "SK")] {
        refuse(true);
        let id = w.accepted(&document(country, n)).await;
        w.reaches(&id, "sent", "failed").await;
        let failure = &w.env.doc(&w.key, &id).await["failure"];
        assert_eq!(
            (&failure["code"], &failure["repair"]),
            (&json!("report_not_delivered"), &json!("retry")),
            "{failure}"
        );
        assert_eq!(failure["reasons"][0]["code"], "EBMS:0003", "{failure}");
        refuse(false);
        assert_eq!(w.send_again(&id).await.0, 202);
        w.reaches(&id, "sent", "accepted").await;
        assert_eq!(w.reported(&id).await.0, "S", "{country}");
        let kept = w.evidence(&id).await["tdd_attempts"].clone();
        assert_eq!((kept.as_array().map(Vec::len), &kept[0]["mls_code"]), (Some(2), &Value::Null), "{kept}");
        assert_ne!(kept[0]["instance_id"], kept[1]["instance_id"]);
    }
    // The document has not arrived either: both go again, or its receiver confirms it after all.
    for (n, country, confirmed) in [(4, "OM", false), (5, "SK", false), (6, "SK", true)] {
        refuse(true);
        w.down(true);
        let id = w.accepted(&document(country, n)).await;
        w.reaches(&id, "validated", "failed").await;
        w.last_attempt(&id).await;
        refuse(false);
        w.down(false);
        if confirmed {
            w.receiver_says(&id, Code::Accepted).await;
        } else {
            assert_eq!(w.send_again(&id).await.0, 202, "{country}");
        }
        w.reaches(&id, if confirmed { "delivered" } else { "sent" }, "accepted").await;
        assert_eq!(w.reported(&id).await.0, "S", "{country}");
    }
    // The correction of a report that corner 5 has rejected.
    w.verdict(Some(Code::Rejected));
    let id = w.accepted(&document("AE", 4)).await;
    w.reaches(&id, "sent", "rejected").await;
    w.verdict(Some(Code::Accepted));
    refuse(true);
    w.retry(&id).await.unwrap();
    w.reaches(&id, "sent", "failed").await;
    refuse(false);
    assert_eq!(w.send_again(&id).await.0, 202);
    w.reaches(&id, "sent", "accepted").await;
    assert_eq!(w.reported(&id).await.0, "SR");
    // The withdrawal of a cancelled document, which only the operator repeats.
    let id = w.given_up("AE", 5, "accepted").await;
    refuse(true);
    assert_eq!(w.cancel(&id).await.0, 202);
    let open = "SELECT count(*) FROM jobs WHERE kind = 'report_withdraw' AND done_at IS NULL";
    w.env.until("refused", async || w.env.count(open).await == 0).await;
    refuse(false);
    w.retry(&id).await.unwrap();
    w.reaches(&id, "failed", "withdrawn").await;
    assert_eq!(w.reported(&id).await.0, "SW");
    // Or it was refused before, and the issuer cancels the document since.
    let id = w.given_up("AE", 7, "accepted").await;
    refuse(true);
    w.env.until("refused", async || w.env.count(open).await == 0).await;
    refuse(false);
    assert_eq!(w.cancel(&id).await.0, 202);
    w.reaches(&id, "failed", "withdrawn").await;
    assert_eq!(w.reported(&id).await.0, "SW");
}

/// Corner 5's access point has not answered the first attempt at a report, and refuses the next one: it may be there.
/// It goes again as it was, and is refused as a repeat until somebody there has looked: its client reads whose that is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_that_may_be_there_is_for_the_operator() {
    let w = need_db!(world_with("und_report_there", |c| c.http_timeout = Duration::from_millis(900)).await);
    w.env.c5.remembers.store(true, Relaxed);
    let id = w.accepted(&document("SK", 1)).await;
    w.env.c5.delay_ms.store(1300, Relaxed);
    w.verdict(None);
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    assert_eq!(w.reported(&id).await.0, "S");
    w.env.c5.delay_ms.store(0, Relaxed);
    w.env.c5.refuse.store(true, Relaxed);
    w.reaches(&id, "sent", "failed").await;
    w.env.c5.refuse.store(false, Relaxed);
    for said in ["EBMS:0003", "EBMS:4001"] {
        let failure = &w.env.doc(&w.key, &id).await["failure"];
        let (code, repair) = (&failure["code"], &failure["repair"]);
        assert_eq!((code, repair), (&json!("report_not_delivered"), &json!("operator")), "{failure}");
        assert_eq!(failure["reasons"][0]["code"], said, "{failure}");
        assert_eq!(w.send_again(&id).await.0, 202, "{said}");
        w.reaches(&id, "sent", "failed").await;
    }
    // Release 2.1.0 has kept no reason.
    w.sql("UPDATE documents SET fta_failure = NULL WHERE id = $1", &id).await;
    assert_eq!(w.env.doc(&w.key, &id).await["failure"]["repair"], "operator");
    w.env.c5.refused.lock().unwrap().clear();
    assert_eq!(w.send_again(&id).await.0, 202);
    w.reaches(&id, "sent", "reported").await;
    assert_eq!(w.reported(&id).await.0, "S");
}

/// "It's always the first received valid MLS message that is relevant" (guideline on MLS 1.0.0, 6.3.2): the client
/// reads what corner 5 has said first of the attempt that counts, whatever it says later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_report_keeps_the_reasons_that_came_first() {
    let w = need_db!(world("und_first_word").await);
    w.verdict(None);
    let id = w.accepted(&document("AE", 1)).await;
    w.reaches(&id, "sent", "reported").await;
    let first = w.instance(&id, "tdd_instance_id").await;
    w.retry_unanswered(&id).await.unwrap();
    w.reaches(&id, "sent", "reported").await;
    let second = w.instance(&id, "tdd_instance_id").await;
    let counts = "the seller is unknown";
    for (report, why) in [(&second, counts), (&second, "its repeat says something else"), (&first, "so does the first")]
    {
        let (h, mls) = mls_message("000773", report, Code::Rejected);
        let mls = mls.replace("The document failed validation", why);
        assert_eq!(w.env.as4_send(&w.env.c5.creds, &h, &mls, &new_message_id()).await.0, 200);
        let failure = &w.env.doc(&w.key, &id).await["failure"];
        let (code, said) = (&failure["code"], &failure["reasons"][0]["text"]);
        assert_eq!((code, said), (&json!("report_refused"), &json!(counts)), "{why}");
    }
}

/// Whatever goes out anew stays in the evidence, so a client can do that so often and no more, however it is spread
/// over the document, its reports and their withdrawals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_has_a_document_go_out_anew_twenty_times_at_most() {
    let w = need_db!(world("und_often").await);
    let id = w.refused("NO", 1, "not_required").await;
    let repair = async || w.env.doc(&w.key, &id).await["failure"]["repair"].clone();
    w.sql("UPDATE documents SET send_no = 8, tdd_attempt = 7, tdd_withdraw_attempt = 5 WHERE id = $1", &id).await;
    assert_eq!(repair().await, "operator");
    w.not_again(&id, "too often: your service provider has to look at it first").await;
    w.sql("UPDATE documents SET send_no = 7 WHERE id = $1", &id).await;
    assert_eq!(repair().await, "retry");
    assert_eq!(w.send_again(&id).await.0, 202);
    w.c3.refuse.store(true, Relaxed);
    w.attempt(&w.env.st, &id).await;
    w.c3.refuse.store(false, Relaxed);
    assert_eq!(repair().await, "operator");
    w.not_again(&id, "too often").await;
    w.retry(&id).await.unwrap();
    w.reaches(&id, "sent", "not_required").await;
}

/// Release 2.1.0 writes no reason down when it cancels a document, and leaves the one of a failure before that: the
/// audit log says what became of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_release_before_has_cancelled_was_not_refused() {
    let w = need_db!(world("und_cancelled_before").await);
    for (country, n, failed_by, repair) in [
        ("AE", 1, "2.1.0", Value::Null),
        ("AE", 2, "this release", Value::Null),
        ("OM", 1, "2.1.0", json!("correct")),
        ("SK", 1, "this release", json!("correct")),
    ] {
        // (Of these only a Slovak one can still be cancelled when its receiver has refused it.)
        let id = if country == "SK" {
            w.down(false);
            let id = w.accepted(&document(country, n)).await;
            w.reaches(&id, "sent", "accepted").await;
            w.receiver_says(&id, Code::Rejected).await;
            id
        } else {
            w.given_up(country, n, "accepted").await
        };
        let kept = "SELECT failure FROM documents WHERE id = $1::uuid";
        let kept: Vec<u8> = sqlx::query_scalar(kept).bind(&id).fetch_one(&w.env.st.db).await.unwrap();
        assert_eq!(w.cancel(&id).await.0, 202);
        let left = "UPDATE documents SET failure = $2 WHERE id = $1::uuid";
        let left = sqlx::query(left).bind(&id).bind((failed_by != "2.1.0").then_some(kept));
        left.execute(&w.env.st.db).await.unwrap();
        w.reaches(&id, "failed", "withdrawn").await;
        let failure = &w.env.doc(&w.key, &id).await["failure"];
        assert_eq!((&failure["code"], &failure["repair"]), (&json!("cancelled"), &repair), "{country} {n}: {failure}");
        w.not_again(&id, "it was cancelled").await;
    }
    // What neither the row nor the audit log knows stays open. (What was asked of MyInvois is another cancellation.)
    w.down(false);
    let id = w.accepted(&document("AE", 3)).await;
    w.reaches(&id, "sent", "accepted").await;
    w.receiver_says(&id, Code::Rejected).await;
    w.sql("UPDATE documents SET failure = NULL WHERE id = $1", &id).await;
    let asked = r#"INSERT INTO audit_log (actor, client_id, action, target, detail)
                   SELECT 'client_key:x', client_id, 'document.cancel', id, '{"authority": "MyInvois"}' FROM documents WHERE id = $1"#;
    w.sql(asked, &id).await;
    let failure = &w.env.doc(&w.key, &id).await["failure"];
    assert_eq!((&failure["code"], &failure["repair"]), (&json!("refused_by_receiver"), &json!("credit_note")));
    assert!(failure["message"].as_str().unwrap().contains("or it was cancelled"), "{failure}");
}

/// An attempt that found no connection is none: what is refused after it is not there, and what nobody has refused goes again
/// as it was, with its report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attempt_that_reached_nobody_does_not_count() {
    let schema = "und_unreached";
    let w = need_db!(world(schema).await);
    let nobody = w.cut_off(schema).await;
    w.c3.remembers.store(true, Relaxed);
    let again = async |id: &str| {
        let first = w.instance(id, "sbdh_instance_id").await;
        assert_eq!(w.send_again(id).await.0, 202);
        w.reaches(id, "sent", "accepted").await;
        assert_eq!((w.arrived(id).await, w.reported(id).await.0.as_str()), (1, "S"));
        first == w.instance(id, "sbdh_instance_id").await
    };
    let held = "UPDATE jobs SET locked_until = now() + interval '1 minute' WHERE ref_id = $1 AND kind = 'send'";
    for refused in [true, false] {
        let id = w.accepted(&document("SK", 1 + u32::from(refused))).await;
        w.sql(held, &id).await;
        w.reaches(&id, "validated", "accepted").await;
        w.sql("UPDATE jobs SET locked_until = NULL WHERE ref_id = $1 AND kind = 'send'", &id).await;
        for _ in 0..2 {
            w.attempt(&nobody, &id).await;
        }
        assert_eq!(w.env.doc(&w.key, &id).await["state"], "validated");
        w.sql("UPDATE jobs SET max_attempts = attempts + 1 WHERE ref_id = $1 AND kind = 'send'", &id).await;
        w.c3.refuse.store(refused, Relaxed);
        w.attempt(if refused { &w.env.st } else { &nobody }, &id).await;
        w.c3.refuse.store(false, Relaxed);
        let failure = &w.env.doc(&w.key, &id).await["failure"];
        let code = if refused { "refused_by_access_point" } else { "not_delivered" };
        assert_eq!((&failure["code"], &failure["repair"]), (&json!(code), &json!("retry")), "{failure}");
        assert_eq!(again(&id).await, !refused, "{code}");
    }
    // Nor is a report at corner 5 that never got there: it does not go out once its document was refused.
    let id = w.accepted(&document("AE", 1)).await;
    fiscenvo_asp::jobs::run_due(&nobody).await.unwrap();
    let tried = "SELECT count(*) FROM tdd_attempts WHERE dispatched_at IS NOT NULL AND unanswered = 0 AND kind = 'S'
                    AND receipt IS NULL";
    assert_eq!(w.env.count(tried).await, 1);
    let send = "UPDATE jobs SET run_at = now() + CASE kind WHEN 'send' THEN '0' ELSE '1 hour' END::interval
                 WHERE ref_id = $1 AND done_at IS NULL";
    w.sql(send, &id).await;
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    w.receiver_says(&id, Code::Rejected).await;
    w.reaches(&id, "failed", "not_required").await;
    assert_eq!(w.reported(&id).await.0, "");
}

/// Our receipt was lost, and the receiver has moved to another access point since: that the one which he has left confirms the
/// document counts, and nobody else gets it any more. What it refuses is not the last word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_access_point_that_a_receiver_has_left_may_have_the_document() {
    let schema = "und_moved";
    let w = need_db!(world_with(schema, |c| c.http_timeout = Duration::from_millis(900)).await);
    let (next, mut moved) = w.moved(schema).await;
    let mut patient = (*moved.cfg).clone();
    patient.http_timeout = Duration::from_secs(15);
    moved.cfg = std::sync::Arc::new(patient);
    let received = async |ap: &str| {
        let sql = "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND other_ap = $1";
        sqlx::query_scalar::<_, i64>(sql).bind(ap).fetch_one(&w.env.st.db).await.unwrap()
    };
    let got = || next.received.lock().unwrap().len() as i64;
    for (n, then, code) in [
        (1, "is away", Code::Accepted),
        (2, "is away for three days", Code::Accepted),
        (3, "has it too", Code::Accepted),
        (4, "has it too", Code::Rejected),
        (5, "is taking it", Code::Accepted),
    ] {
        let id = w.accepted(&document("AE", n)).await;
        w.c3.delay_ms.store(1300, Relaxed);
        w.attempt(&w.env.st, &id).await;
        w.c3.delay_ms.store(0, Relaxed);
        let before = (received("POP000333").await, received("POP000444").await, got());
        let there = !then.starts_with("is away");
        next.down.store(!there, Relaxed);
        if then == "is taking it" {
            next.delay_ms.store(15_000, Relaxed);
            let meanwhile = async {
                let on_its_way = "SELECT count(*) FROM documents WHERE peer_ap = 'POP000444' AND receipt IS NULL";
                while w.env.count(on_its_way).await == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                w.receiver_says(&id, code).await;
                next.delay_ms.store(0, Relaxed);
            };
            tokio::join!(w.attempt(&moved, &id), meanwhile);
        } else {
            if then == "is away for three days" {
                w.sql("UPDATE jobs SET max_attempts = attempts + 1 WHERE ref_id = $1 AND kind = 'send'", &id).await;
            }
            w.attempt(&moved, &id).await;
            next.down.store(false, Relaxed);
            for _ in 0..2 {
                w.receiver_says(&id, code).await;
            }
        }
        let earlier = w.evidence(&id).await["earlier_transmissions"].clone();
        assert_eq!(earlier.as_array().map(Vec::len), Some(1), "{then}: {earlier}");
        // Without a receipt from the next one, the one that has confirmed it is the one that counts.
        assert_eq!(earlier[0]["peer_ap"], if there { "POP000333" } else { "POP000444" }, "{then}");
        let from_the_first = code == Code::Accepted;
        assert_eq!(earlier[0]["confirmed_at"].is_string(), there && from_the_first, "{then}: {earlier}");
        if code == Code::Rejected {
            assert_eq!(w.env.doc(&w.key, &id).await["state"], "sent", "{then}");
            w.answer(&id, "sbdh_instance_id", &next, Code::Accepted).await;
        }
        assert_eq!(w.env.doc(&w.key, &id).await["state"], "delivered", "{then}");
        for _ in 0..4 {
            sqlx::query("UPDATE jobs SET run_at = now() WHERE done_at IS NULL").execute(&w.env.st.db).await.unwrap();
            fiscenvo_asp::jobs::run_due(&moved).await.unwrap();
        }
        w.reaches(&id, "delivered", "accepted").await;
        let open = "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report', 'report_withdraw') AND done_at IS NULL";
        assert_eq!(w.env.count(open).await, 0, "{then}");
        // Each access point that has the document counts once in Peppol's statistics.
        let has = i64::from(there);
        let after = (received("POP000333").await, received("POP000444").await, got());
        assert_eq!(after, (before.0 + i64::from(from_the_first), before.1 + has, before.2 + has), "{then}");
        assert_eq!(w.arrived(&id).await, 1, "{then}");
        // In the month's report the document is the next one's, once that has signed for it. When the first one has
        // answered is no time of the next one's.
        let timed = w.instance(&id, "concat(mls_received_at)").await;
        assert_eq!(timed.is_empty(), there && from_the_first, "{then}: {timed}");
        // Nor is what it has said the next one's answer.
        let shown = fiscenvo_asp::ops::cli(&w.env.st, "document-show", &[id, "--json".into()], "operator").await;
        let shown: Value = serde_json::from_str(&shown.unwrap()).unwrap();
        let messages = shown["messages"].as_array().unwrap().iter();
        let answered =
            messages.filter(|m| m["message"].as_str().unwrap().ends_with("document") && !m["answer"].is_null());
        let answered: Vec<_> =
            answered.map(|m| (&m["access_point"], &m["answer"], m["answered"].is_string())).collect();
        let who = json!(if from_the_first { "POP000333" } else { "POP000444" });
        assert_eq!(answered, [(&who, &json!("AP"), true)], "{then}: {shown:#}");
        // Nor has anybody signed for it whose receipt never came, although it is known to be there.
        let signed = "SELECT count(*) FROM documents WHERE id = $1::uuid AND receipt IS NOT NULL";
        let signed: i64 = sqlx::query_scalar(signed).bind(shown["id"].as_str()).fetch_one(&w.env.st.db).await.unwrap();
        let its = shown["messages"].as_array().unwrap().iter().find(|m| m["message"] == "document").unwrap();
        assert_eq!(its["receipt"].is_string(), signed == 1, "{then}: {shown:#}");
    }
    assert_eq!(w.service_report().await["documents_not_measured"], 2);
}

/// `document-show`: nobody has kept which access point has refused a message, but it was asked last. The one that the
/// receiver has left had not answered, or refused it for a reason that passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_is_shown_with_the_access_point_that_was_asked_last() {
    let schema = "und_who_refused";
    let w = need_db!(world_with(schema, |c| c.http_timeout = Duration::from_millis(900)).await);
    let (next, moved) = w.moved(schema).await;
    for (n, answers) in [(1, false), (2, true)] {
        let id = w.accepted(&document("SK", n)).await;
        w.c3.delay_ms.store(if answers { 0 } else { 1300 }, Relaxed);
        w.c3.cannot_decrypt.store(answers, Relaxed);
        w.attempt(&w.env.st, &id).await;
        next.refuse.store(true, Relaxed);
        w.attempt(&moved, &id).await;
        next.refuse.store(false, Relaxed);
        assert_eq!(w.env.doc(&w.key, &id).await["failure"]["code"], "refused_by_access_point");
        if answers {
            // Refused each time that it went out: it goes to the next one as another message.
            assert_eq!(w.send_again(&id).await.0, 202);
            w.attempt(&moved, &id).await;
        }
        let shown = fiscenvo_asp::ops::cli(&w.env.st, "document-show", &[id, "--json".into()], "operator").await;
        let shown: Value = serde_json::from_str(&shown.unwrap()).unwrap();
        let of = |name: &str| -> Vec<(String, bool)> {
            let these = shown["messages"].as_array().unwrap().iter().filter(|m| m["message"] == name);
            these.map(|m| (m["access_point"].as_str().unwrap().into(), m["refused"].is_string())).collect()
        };
        let (left, next) = (("POP000333".to_string(), false), "POP000444".to_string());
        let earlier = if answers { vec![left, (next.clone(), true)] } else { vec![left] };
        assert_eq!((of("earlier document"), of("document")), (earlier, vec![(next, !answers)]), "{shown:#}");
    }
}

/// Corner 5's access point has refused the report each time, for a reason that passes, when the document is refused or cancelled:
/// nothing is there, and nothing goes there any more, not even what a worker has ready by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_that_is_nowhere_does_not_go_out_after_its_document() {
    let w = need_db!(world("und_nowhere").await);
    // (`busy`: corner 5 takes no more messages at once, so that no worker gets as far as the last look before the POST.)
    for (n, country, cancelled, ready, busy) in [
        (1, "AE", false, false, true),
        (2, "OM", false, false, false),
        (3, "AE", true, false, true),
        (4, "SK", true, true, false),
    ] {
        w.down(cancelled);
        w.env.c5.cannot_decrypt.store(true, Relaxed);
        let id = w.accepted(&document(country, n)).await;
        let state = if cancelled { "validated" } else { "sent" };
        w.env
            .until("refused at the door", async || {
                let kept = w.evidence(&id).await["tdd_attempts"].clone();
                w.env.doc(&w.key, &id).await["state"] == state && kept[0]["dispatched_at"].is_string()
            })
            .await;
        w.env.c5.cannot_decrypt.store(false, Relaxed);
        w.c5_busy(busy).await;
        if ready {
            let only = "UPDATE jobs SET run_at = now() + CASE kind WHEN 'report' THEN '0' ELSE '1 hour' END::interval
                         WHERE ref_id = $1 AND done_at IS NULL";
            w.sql(only, &id).await;
            let mut turns = w.every_turn_at_c5().await;
            let worker = w.worker();
            w.waited_for(&mut turns).await;
            assert_eq!(w.cancel(&id).await.0, 202);
            turns.rollback().await.unwrap();
            worker.await.unwrap();
        } else {
            // Its next attempt was hours away: the withdrawal does not wait for that.
            w.sql("UPDATE jobs SET run_at = now() + interval '5 hours' WHERE ref_id = $1 AND done_at IS NULL", &id)
                .await;
            if cancelled {
                assert_eq!(w.cancel(&id).await.0, 202);
            } else {
                w.receiver_says(&id, Code::Rejected).await;
            }
            let due = "SELECT count(*) FROM jobs WHERE kind = 'report' AND done_at IS NULL AND run_at <= now()";
            assert_eq!(w.env.count(due).await, 1, "{n}");
        }
        w.reaches(&id, "failed", "not_required").await;
        w.c5_busy(false).await;
        w.rounds().await;
        assert_eq!(w.reported(&id).await.0, "", "{n}");
    }
}

/// A worker is writing down that the withdrawal is over, and wants the document next, when its issuer cancels it: the
/// cancellation has the document, and does not wait for the worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancellation_does_not_wait_for_the_worker_of_the_withdrawal() {
    let w = need_db!(world("und_deadlock").await);
    let id = w.given_up("AE", 1, "accepted").await;
    let mut worker = w.env.st.db.begin().await.unwrap();
    let over = "UPDATE jobs SET done_at = now() WHERE ref_id = $1 AND kind = 'report_withdraw' AND done_at IS NULL";
    let uuid = Uuid::parse_str(&id).unwrap();
    assert_eq!(sqlx::query(over).bind(uuid).execute(&mut *worker).await.unwrap().rows_affected(), 1);
    let cancelled = tokio::time::timeout(Duration::from_secs(8), w.cancel(&id)).await;
    assert_eq!(cancelled.expect("it waits for the worker").0, 202);
    worker.rollback().await.unwrap();
    w.reaches(&id, "failed", "withdrawn").await;
    assert_eq!(w.reported(&id).await.0, "SW");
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

/// docs/DEPLOYMENT.md, "Back to 2.1 or 2.0.1": its query names what an older worker cannot do as long as that is still to be done,
/// and nothing that may wait; and what nobody takes can be put aside until the newer release is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_way_back_waits_for_what_an_older_worker_cannot_do_and_for_nothing_else() {
    let w = need_db!(world("und_way_back").await);
    let guide = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/DEPLOYMENT.md")).unwrap();
    let back = guide.split("\n### Back to 2.1 or 2.0.1\n").nth(1).unwrap().split("\n## ").next().unwrap();
    let sql: Vec<_> = back.split("```sql\n").skip(1).map(|block| block.split("```").next().unwrap()).collect();
    let [query, aside] = sql[..] else { panic!("{sql:?}") };
    let not_yet = async || -> std::collections::BTreeSet<String> {
        let ids = format!("SELECT kind || ' ' || document FROM ({}) q", query.trim_end().trim_end_matches(';'));
        let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(ids)).fetch_all(&w.env.st.db).await.unwrap();
        ids.into_iter().collect()
    };
    let another = w.refused("NO", 1, "not_required").await;
    assert!(not_yet().await.is_empty(), "nothing of it is to be done");
    w.down(true);
    assert_eq!(w.send_again(&another).await.0, 202);
    let (small, large) = (w.accepted(&document("NO", 2)).await, w.accepted(&document("NO", 3)).await);
    for id in [&another, &small, &large] {
        w.attempt(&w.env.st, id).await;
    }
    w.sql("UPDATE documents SET envelope_bytes = 5000001 WHERE id = $1", &large).await;
    let sending = |id: &String| format!("send {id}");
    assert_eq!(not_yet().await, [&another, &large].map(sending).into());

    let put_aside = async || -> Vec<Uuid> {
        let sql = sqlx::AssertSqlSafe(aside.trim_end().trim_end_matches(';').replace("<document>", &another));
        sqlx::query_scalar(sql).fetch_all(&w.env.st.db).await.unwrap()
    };
    let told = "SELECT count(*) FROM jobs WHERE kind = 'delay' AND done_at IS NULL";
    let words = w.env.count(told).await;
    w.sql("UPDATE jobs SET locked_until = now() + interval '1 minute' WHERE ref_id = $1 AND kind = 'send'", &another)
        .await;
    assert_eq!((put_aside().await.len(), w.env.count(told).await), (0, words), "it is being tried");
    w.sql("UPDATE jobs SET locked_until = NULL WHERE ref_id = $1", &another).await;
    assert_eq!((put_aside().await.len(), w.env.count(told).await), (1, words - 1), "and the word to its client");
    assert_eq!(not_yet().await, [&large].map(sending).into());
    // Its receiver is there again: the first success has what waits for it go out, and not what was put aside.
    w.down(false);
    w.sql("UPDATE jobs SET wake_from = now(), run_at = now() + interval '5 hours' WHERE ref_id = $1", &large).await;
    w.attempt(&w.env.st, &small).await;
    while fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap() > 0 {}
    let state = async |id: &str| w.env.doc(&w.key, id).await["state"].as_str().unwrap().to_string();
    assert_eq!((state(&small).await, state(&large).await), ("sent".into(), "sent".into()));
    assert_eq!((state(&another).await, not_yet().await.len()), ("validated".into(), 0));
    w.retry(&another).await.unwrap();
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    assert_eq!((state(&another).await, w.arrived(&another).await), ("sent".into(), 1));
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

/// Outages, refusals, lost and late answers, the operator's and the issuers' commands, retries and corrections, all at random
/// and at once, between access points that remember what they have refused. In the end every document that has reached its
/// receiver has done so once, and has a report that counts at corner 5, and no other has (in Slovakia it stands).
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
    // No client has it sent again too often.
    let long_ago = "CREATE FUNCTION long_ago() RETURNS trigger LANGUAGE plpgsql AS $$
                        BEGIN NEW.at := NEW.at - interval '2 hours'; RETURN NEW; END $$;
                    CREATE TRIGGER long_ago BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION long_ago()";
    sqlx::raw_sql(long_ago).execute(&w.env.st.db).await.unwrap();
    // In some storms the receivers are moving to another access point, and one of the workers finds them there. In some
    // another one finds no connection to anybody, until the weather is fair.
    let (moving, cut_off) = (roll(3) == 0, roll(3) == 0);
    let (next, moved) = w.moved(schema).await;
    let nobody = w.cut_off(schema).await;
    let receivers = [&w.c3, &next];
    for peer in [&w.c3, &next, &w.env.c5] {
        peer.remembers.store(true, Relaxed);
    }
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
    // The messages of it that have arrived: which of the receivers' access points has it, and its SBDH id.
    let messages = async |id: &str| -> Vec<(usize, String)> {
        let sent = "SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid
                    UNION SELECT instance_id FROM earlier_transmissions WHERE document_id = $1::uuid";
        let sent: Vec<String> = sqlx::query_scalar(sent).bind(id).fetch_all(&w.env.st.db).await.unwrap();
        let got = receivers.iter().enumerate().flat_map(|(at, peer)| {
            let got = peer.received.lock().unwrap().clone();
            got.into_iter().map(move |sbd| (at, sbdh::parse(&sbd).unwrap().0.instance_id))
        });
        got.filter(|(_, id)| sent.contains(id)).collect()
    };
    let arrived = async |id: &str| messages(id).await.len();
    // Their receiver is hardly ever there, or often enough to refuse some; or it is, and its access point refuses the most.
    let (away, refuses) = [(9, 8), (5, 8), (1, 2)][roll(3) as usize];
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let (fair, no_longer) = tokio::sync::watch::channel(false);
    let mut workers = tokio::task::JoinSet::new();
    for n in 0..3 {
        let (cfg, stopped) = match n {
            0 if moving => (&moved.cfg, &stopped),
            1 if cut_off => (&nobody.cfg, &no_longer),
            _ => (&w.env.st.cfg, &stopped),
        };
        let st = fiscenvo_asp::AppState::with_pool((**cfg).clone(), pool(schema).await).unwrap();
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
    let mut weather: Option<std::time::Instant> = None;
    let mut of = 0;
    while begun.elapsed() < Duration::from_secs(12) {
        if weather.is_none_or(|since| since.elapsed() > Duration::from_millis(200)) {
            weather = Some(std::time::Instant::now());
            // The receiver is there now and then: with a receipt, with one that is lost or comes too late, or with a refusal.
            for peer in receivers {
                peer.down.store(roll(10) < away, Relaxed);
                peer.delay_ms.store(if roll(3) == 0 { 1300 } else { 0 }, Relaxed);
                peer.loses_receipts.store(roll(3) == 0, Relaxed);
                peer.refuse.store(roll(refuses) == 0, Relaxed);
                peer.cannot_decrypt.store(roll(8) == 0, Relaxed);
            }
            w.env.c5.down.store(roll(8) == 0, Relaxed);
            w.env.c5.loses_receipts.store(roll(8) == 0, Relaxed);
            w.env.c5.refuse.store(roll(refuses) == 0, Relaxed);
            w.env.c5.cannot_decrypt.store(roll(8) == 0, Relaxed);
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
                // (Both access points would not say the same, and the one that has been left cannot refuse it any more.)
                let code = if moving || roll(10) < away { Code::Accepted } else { Code::Rejected };
                let there = messages(&id).await;
                let (at, message) = &there[roll(there.len() as u64) as usize];
                w.say(message, receivers[*at], code).await;
                sent[of].said = Some(code);
            }
            3 | 4 => {
                // The client looks for what has failed.
                let failed =
                    "SELECT id::text FROM documents WHERE state = 'failed' OR fta_state IN ('failed', 'rejected')
                               ORDER BY number, sender";
                let failed: Vec<String> = sqlx::query_scalar(failed).fetch_all(&w.env.st.db).await.unwrap();
                let one = roll(2 * failed.len().max(1) as u64) as usize;
                let (code, v) = w.send_again(failed.get(one).unwrap_or(&id)).await;
                assert!([202, 409].contains(&code), "{code} {v}");
            }
            5..=7 => {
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
    // Fair weather. The operator goes through what corner 5 has refused, and in every other storm the clients have the rest sent
    // again.
    let again = roll(2) == 0;
    fair.send(true).unwrap();
    for peer in [&w.c3, &next, &w.env.c5] {
        for trouble in [&peer.down, &peer.loses_receipts, &peer.refuse, &peer.cannot_decrypt] {
            trouble.store(false, Relaxed);
        }
        peer.delay_ms.store(0, Relaxed);
    }
    // The access points are asked to forget what they have refused and may have all the same: it goes again as it was. What they
    // have refused each time has to get there without that.
    let forget = async || {
        let perhaps = "SELECT document_id, transmission_key FROM tdd_attempts WHERE unanswered > 0
                       UNION ALL SELECT id, CASE send_no WHEN 0 THEN 'document' ELSE 'document-' || send_no END
                                   FROM documents WHERE send_unanswered > 0";
        let perhaps: Vec<(Uuid, String)> = sqlx::query_as(perhaps).fetch_all(&w.env.st.db).await.unwrap();
        for (id, key) in perhaps {
            let message = format!("{}@{}", Uuid::new_v5(&id, key.as_bytes()), w.env.st.cfg.message_domain);
            for peer in [&w.c3, &next, &w.env.c5] {
                peer.refused.lock().unwrap().remove(&message);
            }
        }
    };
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
            forget().await;
            let failed = "SELECT id::text FROM documents WHERE $1 AND state = 'failed'";
            let failed: Vec<String> = sqlx::query_scalar(failed).bind(again).fetch_all(&w.env.st.db).await.unwrap();
            for id in failed {
                let (code, v) = w.send_again(&id).await;
                assert!([202, 409].contains(&code), "{code} {v}");
            }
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
    let seen = "SELECT format('moving: %s; cut off: %s; refused each time: %s documents, %s reports, %s withdrawals; sent again by a client: %s; replaced: %s',
                    $1, $2, (SELECT count(DISTINCT (document_id, send_no)) FROM earlier_transmissions e
                          WHERE (document_id, send_no) NOT IN (SELECT id, send_no FROM documents)),
                    (SELECT count(*) FROM tdd_attempts WHERE kind <> 'W' AND receipt IS NULL AND dispatched_at IS NOT NULL AND unanswered = 0),
                    (SELECT count(*) FROM tdd_attempts WHERE kind = 'W' AND receipt IS NULL AND dispatched_at IS NOT NULL AND unanswered = 0),
                    (SELECT count(*) FROM audit_log WHERE action = 'document.retry' AND actor LIKE 'key:%'),
                    (SELECT count(*) FROM documents WHERE state = 'rejected'))";
    let seen = sqlx::query_scalar::<_, String>(seen).bind(moving).bind(cut_off).fetch_one(&w.env.st.db);
    println!("{}", seen.await.unwrap());
    let mut wrong = vec![];
    // What has a receipt here, and was refused each time: the refusal was lost on the way, and its repeat is a duplicate for
    // the other side. Nobody can tell that from a lost receipt. But one that was heard here is no delivery.
    let signed = "SELECT p.ref_id::text, p.as4_message_id, CASE WHEN p.transmission LIKE 'tdd%' THEN a.refusal ELSE d.send_refusal END IS NOT NULL
                    FROM peer_acceptances p JOIN documents d ON d.id = p.ref_id
                    LEFT JOIN tdd_attempts a ON a.document_id = p.ref_id AND a.transmission_key = p.transmission";
    let signed: Vec<(String, String, bool)> = sqlx::query_as(signed).fetch_all(&w.env.st.db).await.unwrap();
    let mut unheard = std::collections::HashSet::new();
    for (id, message, heard) in signed {
        if [&w.c3, &next, &w.env.c5].iter().any(|peer| peer.message_ids.lock().unwrap().contains(&message)) {
            continue;
        }
        if heard {
            wrong.push(format!("{id}: the refusal of {message} counts as a receipt"));
        }
        unheard.insert(id);
    }
    println!("refusals that were lost: {}", unheard.len());
    for (id, before) in &replaced {
        if before.is_some() && Some(arrived(id).await) > *before {
            wrong.push(format!("{id} was replaced and arrives"));
        }
    }
    for id in replaced.iter().map(|(id, _)| id).chain(sent.iter().map(|s| &s.id)) {
        let there = messages(id).await;
        if (0..receivers.len()).any(|at| there.iter().filter(|m| m.0 == at).count() > 1) {
            wrong.push(format!("{id} has arrived more than once"));
        }
    }
    for Sent { id, country, said, cancelled, .. } in sent.iter().filter(|s| !unheard.contains(&s.id)) {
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
        let arrived = arrived(id).await;
        let right = match state {
            "sent" | "delivered" => {
                arrived > 0
                    && standing.len() == 1
                    && fta == "accepted"
                    && cancelled.is_none()
                    && *said != Some(Code::Rejected)
            }
            "failed" if stands => standing.len() == usize::from(fta == "accepted"),
            "failed" => {
                standing.is_empty()
                    && ["withdrawn", "not_required"].contains(&fta)
                    && (cancelled.is_some() || *said != Some(Code::Accepted))
            }
            _ => false,
        };
        // Whoever of them confirms it, however late, is heard.
        let heard = *said != Some(Code::Accepted) || cancelled.is_some() || state == "delivered";
        if !right || !heard || cancelled.is_some_and(|before| arrived > before) {
            wrong.push(format!("{country} said={said:?} cancelled={cancelled:?} corner 5: {story:?}\n{d:#}"));
        }
    }
    // Whatever corner 5 has signed for has its receipt with the attempt, and what it has accepted shows one. Peppol's statistics
    // count each access point that has a document once.
    let unsigned = "SELECT p.ref_id::text || ' ' || p.transmission FROM peer_acceptances p
                     WHERE p.transmission LIKE 'tdd%' AND NOT EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = p.ref_id
                                                                         AND a.transmission_key = p.transmission AND a.receipt IS NOT NULL)
                    UNION ALL
                    SELECT d.id::text || ' pending, and nothing will come of it' FROM documents d WHERE d.fta_state = 'pending'
                    UNION ALL
                    SELECT d.id::text || ' accepted' FROM documents d
                     WHERE d.fta_state = 'accepted' AND d.tdd_receipt IS NULL
                       AND EXISTS (SELECT 1 FROM tdd_attempts a WHERE a.document_id = d.id AND a.report_no = d.tdd_report_no
                                      AND a.kind <> 'W' AND a.mls_code <> 'RE' AND a.receipt IS NOT NULL)
                    UNION ALL
                    SELECT 'statistics: ' || counted || ' documents, not ' || received
                      FROM (SELECT count(*) AS counted FROM transmissions WHERE direction = 'tx' AND other_ap <> 'POP000773') t,
                           (SELECT count(sent_at) + (SELECT count(*) FROM earlier_transmissions e JOIN documents d ON d.id = e.document_id
                                                      WHERE confirmed_at IS NOT NULL
                                                        AND (e.send_no, e.peer_ap) IS DISTINCT FROM (d.send_no, d.peer_ap)) AS received
                              FROM documents) d
                     WHERE counted <> received";
    wrong.extend(sqlx::query_scalar::<_, String>(unsigned).fetch_all(&w.env.st.db).await.unwrap());
    assert!(
        wrong.is_empty() && w.env.count(open).await == 0,
        "STORM_SEED={seed}: {} wrong\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
