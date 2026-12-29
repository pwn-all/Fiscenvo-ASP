//! What the person on call asks and does without SQL (`asp::ops`; docs/OPERATIONS.md, "Operator commands" and "Incidents"):
//! what needs somebody, where a document is, what goes out again or never, clients, participants and their removal, the
//! monthly reports.
mod common;

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use common::*;
use fiscenvo_asp::config::{Directory, Stage};
use fiscenvo_asp::fake_peer::FakePeer;
use fiscenvo_asp::{AppState, cli, jobs, metrics, ops, peppol_reporting, pipeline};
use peppol::cert::{Cert, Credentials};
use peppol::testpki::{TestCa, self_signed};
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

/// A company of ours that receives.
const OURS: &str = "0235:1005555555";
/// A buyer at the second access point.
const OTHER: &str = "0235:1006666666";

struct World {
    env: Env,
    /// The access points of the two buyers: POP000333 (`BUYER`) and POP000444 (`OTHER`).
    peers: [FakePeer; 2],
    client: Uuid,
    key: String,
}

/// A client that sells and receives, two buyers elsewhere, corner 5, and a worker that has the leader's lease.
async fn world(schema: &str) -> Option<World> {
    let (mut peers, mut routes) = (vec![], vec![]);
    for (cn, serves) in [("POP000333", [BUYER, "0242:000333"]), ("POP000444", [OTHER, "0242:000444"])] {
        let (cert, key) = self_signed(cn);
        let peer = FakePeer::new(Credentials::from_pem(&cert, &key).unwrap(), None);
        let (l, url) = bind().await;
        serve(l, peer.clone().router());
        routes.extend(serves.map(|who| (who, json!({ "url": format!("{url}/as4"), "cert_pem": cert }))));
        peers.push(peer);
    }
    let env = setup_with(schema, |c| {
        let Directory::Static { path } = &c.directory else { unreachable!() };
        let mut all: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for (who, route) in routes {
            all[who] = route;
        }
        std::fs::write(path, all.to_string()).unwrap();
    })
    .await?;
    let (client, key) = env.client("Falcon Trading", ALL).await;
    env.registered(client, SELLER).await;
    env.registered(client, OURS).await;
    let lease = "INSERT INTO leader_leases (name, holder, token, expires_at) VALUES ('periodic', 'me', 1, now() + interval '1 hour')";
    exec(&env, lease).await;
    fiscenvo_asp::partitions::ensure(&env.st.db).await.unwrap();
    Some(World { env, peers: peers.try_into().ok().unwrap(), client, key })
}

async fn exec(env: &Env, sql: &str) {
    let sql = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()));
    sql.execute(&env.st.db).await.unwrap();
}

/// What `fiscenvo-asp <cmd> <args>` prints.
async fn say(env: &Env, cmd: &str, args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    ops::cli(&env.st, cmd, &args, "operator").await
}

/// The same with `--json`.
async fn ask(env: &Env, cmd: &str, args: &[&str]) -> Value {
    let out = say(env, cmd, &[args, &["--json"]].concat()).await;
    serde_json::from_str(&out.unwrap_or_else(|e| panic!("{cmd} {args:?}: {e}"))).unwrap()
}

/// `status --json`, and which of its parts need somebody.
async fn status(st: &AppState) -> (Value, Vec<String>) {
    let (text, needs) = ops::status(st, true).await.unwrap();
    let all: Value = serde_json::from_str(&text).unwrap();
    let parts = all.as_object().unwrap().iter().filter(|(_, part)| part["needs_somebody"] == true);
    let parts: Vec<String> = parts.map(|(name, _)| name.clone()).collect();
    assert_eq!((parts.len(), all["needs_somebody"] == true), (needs, needs > 0), "{text}");
    (all, parts)
}

/// This field of every row.
fn all(rows: &Value, field: &str) -> Vec<String> {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    rows.as_array().unwrap().iter().map(|r| text(&r[field])).collect()
}

fn row<'a>(rows: &'a Value, field: &str, is: &str) -> &'a Value {
    rows.as_array().unwrap().iter().find(|r| r[field] == is).unwrap_or_else(|| panic!("no {field} {is}: {rows:#}"))
}

impl World {
    fn down(&self, down: bool) {
        self.peers.iter().for_each(|p| p.down.store(down, Relaxed));
    }

    async fn submit(&self, xml: &str) -> String {
        let (code, v) = self.env.submit(&self.key, xml, None).await;
        assert_eq!(code, 202, "{v}");
        v["id"].as_str().unwrap().into()
    }

    async fn reaches(&self, id: &str, state: &str, fta: &str) {
        let there = async || {
            let d = self.env.doc(&self.key, id).await;
            d["state"] == state && d["fta_state"] == fta
        };
        self.env.until(&format!("{state}, {fta}"), there).await;
    }

    /// These documents, tried in vain for the last time; `fta`: what becomes of their reports then.
    async fn given_up(&self, xmls: &[String], fta: &str) -> Vec<String> {
        self.down(true);
        let mut ids = vec![];
        for xml in xmls {
            ids.push(self.submit(xml).await);
            self.reaches(ids.last().unwrap(), "validated", "accepted").await;
        }
        exec(&self.env, "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE kind = 'send'").await;
        for id in &ids {
            self.reaches(id, "failed", fta).await;
        }
        ids
    }

    /// An invoice from the first buyer's access point to `OURS`, answered with a status message that is still to be sent.
    async fn received(&self, n: u32) -> (String, String, String) {
        let (h, message) = (invoice_header(SELLER, OURS, &Uuid::new_v4().to_string()), new_message_id());
        let (code, answer) = self.env.as4_send(&self.peers[0].creds, &h, &invoice_to(n, OURS), &message).await;
        assert!(code == 200 && answer.contains("Receipt"), "{answer}");
        let id: Uuid = sqlx::query_scalar("SELECT id FROM documents WHERE sbdh_instance_id = $1")
            .bind(&h.instance_id)
            .fetch_one(&self.env.st.db)
            .await
            .unwrap();
        self.env.call(&self.key, M::POST, &format!("/v1/documents/{id}/acknowledge"), None).await;
        (id.to_string(), h.instance_id, message)
    }

    /// One attempt of every open job, now.
    async fn attempt(&self) {
        exec(&self.env, "UPDATE jobs SET run_at = now() WHERE done_at IS NULL").await;
        jobs::run_due(&self.env.st).await.unwrap();
    }
}

/// From a quiet day to a receiver that does not answer, for a day and for good, and back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_names_what_needs_somebody_until_it_is_settled() {
    let w = need_db!(world("ops_status").await);
    let st = &w.env.st;
    let quiet = async |why: &str| {
        let (all, needs) = status(st).await;
        assert!(needs.is_empty(), "{why}: {all:#}");
        cli::command(st, "status", &[]).await.unwrap();
    };
    quiet("nothing has happened").await;

    w.down(true);
    let ids = [w.submit(&invoice(1)).await, w.submit(&invoice(2)).await];
    let tried = "SELECT count(*) FROM jobs WHERE kind = 'send' AND last_error IS NOT NULL";
    w.env.until("both were tried", async || w.env.count(tried).await == 2).await;
    for id in &ids {
        w.reaches(id, "validated", "accepted").await;
    }
    quiet("they are tried again").await;
    let waiting = status(st).await.0["waiting"]["rows"][0].clone();
    let mut documents = waiting["ids"].as_array().unwrap().clone();
    documents.sort_by_key(Value::to_string);
    let mut both = ids.to_vec();
    both.sort();
    assert_eq!((json!(documents), &waiting["example"]), (json!(both), &waiting["ids"][0]));
    assert_eq!((&waiting["waiting"], &waiting["what"]), (&json!(2), &json!("send")), "{waiting}");
    assert!(waiting["who"] == "ap:POP000333" && waiting["reason"].as_str().unwrap().contains("503"), "{waiting}");

    // Peppol wants somebody to look into a document that has no receipt after ten minutes; not into one whose receiver is not
    // on Peppol.
    exec(&w.env, "UPDATE jobs SET created_at = now() - interval '11 minutes' WHERE kind = 'send'").await;
    let (all, needs) = status(st).await;
    assert!(needs == ["waiting"] && all["waiting"]["says"].as_str().unwrap().ends_with("ten minutes"), "{all:#}");
    // Two providers with a certificate that is not valid: each has to hear of it.
    let lapsed = "UPDATE jobs SET waits_for = 'certificate', last_error = 'certificate of ' || id WHERE kind = 'send'";
    exec(&w.env, lapsed).await;
    assert_eq!(status(st).await.0["waiting"]["rows"].as_array().unwrap().len(), 2);
    exec(&w.env, "UPDATE jobs SET waits_for = 'registration' WHERE kind = 'send'").await;
    quiet("a Slovak buyer who is not on Peppol").await;
    exec(&w.env, "UPDATE jobs SET created_at = now() - interval '2 days' WHERE kind = 'send'").await;
    assert_eq!(status(st).await.1, ["waiting"], "a day is too long");
    let said = cli::command(st, "status", &[]).await.unwrap_err();
    assert!(said.contains("1 of these need somebody"), "{said}");

    exec(&w.env, "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE kind = 'send'").await;
    for id in &ids {
        w.reaches(id, "failed", "withdrawn").await;
    }
    let (all, needs) = status(st).await;
    assert_eq!(needs, ["given_up"], "{all:#}");
    let lost = &all["given_up"]["rows"][0];
    assert_eq!((&lost["given_up"], &lost["what"]), (&json!(2), &json!("send")), "{lost}");
    assert!(ids.iter().any(|id| lost["example"] == id.as_str()), "{lost}");
    assert!(lost["reason"].as_str().unwrap().contains("503"), "{lost}");

    // One is sent again, its client cancels the other.
    w.down(false);
    cli::command(st, "document-retry", &[ids[0].clone()]).await.unwrap();
    w.reaches(&ids[0], "sent", "accepted").await;
    let cancel = json!({ "reason": "wrong buyer" });
    assert_eq!(w.env.pcall(&w.key, M::POST, &format!("/v1/documents/{}/cancel", ids[1]), cancel).await.0, 202);
    quiet("both are settled").await;
}

/// What nobody has to be woken for, and what only shows in one of the parts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_watches_the_workers_the_certificates_and_the_end_users_too() {
    let w = need_db!(world("ops_status_rest").await);
    let st = &w.env.st;
    // What a sandbox account tries out.
    let (_, partner) = w.env.partner("Desert ERP", false).await;
    let (_, sandbox) = w.env.sandbox_client(&partner, "Falcon (test)").await;
    assert_eq!(w.env.submit(&sandbox, &invoice(1), None).await.0, 202);
    for done in ["NULL", "now()"] {
        let failed = "UPDATE jobs SET last_error = 'x', created_at = now() - interval '2 days', run_at = now() + interval '1 hour'";
        exec(&w.env, &format!("{failed}, done_at = {done}")).await;
        let (all, needs) = status(st).await;
        assert!(needs.is_empty(), "{all:#}");
    }

    // What no worker takes, or waits for another authority, each with its reason.
    exec(
        &w.env,
        "INSERT INTO jobs (kind, ref_id, max_attempts, created_at, run_at)
                  SELECT kind, gen_random_uuid(), 9, now() - interval '2 days', now() + interval '1 hour'
                    FROM unnest(ARRAY['clear', 'report', 'iras', 'report_withdraw', 'send']) kind",
    )
    .await;
    let (all, needs) = status(st).await;
    assert_eq!(needs, ["waiting"], "{all:#}");
    for (kind, reason) in [
        ("clear", "MyInvois has not decided"),
        ("report", "corner 5 of its tax authority"),
        ("iras", "the connection to IRAS"),
        ("report_withdraw", "the report that it takes back"),
        ("send", "not tried yet"),
    ] {
        let row = row(&all["waiting"]["rows"], "what", kind);
        assert!(row["reason"].as_str().unwrap().contains(reason), "{row}");
    }
    // Two providers whose certificates have lapsed: somebody has to talk to both.
    exec(
        &w.env,
        "INSERT INTO jobs (kind, ref_id, max_attempts, run_at, waits_for, last_error)
         SELECT 'send', gen_random_uuid(), 9, now() + interval '1 hour', 'certificate', name || ' expired'
           FROM unnest(ARRAY['POP000333', 'POP000444']) name",
    )
    .await;
    let rows = &status(st).await.0["waiting"]["rows"];
    for expired in ["POP000333 expired", "POP000444 expired"] {
        assert_eq!(row(rows, "reason", expired)["who"], "certificate");
    }
    // A webhook that its client does not take is given up without a document.
    exec(
        &w.env,
        "DELETE FROM jobs;
         INSERT INTO jobs (kind, ref_id, max_attempts, done_at, last_error) VALUES ('webhook', gen_random_uuid(), 9, now(), 'HTTP 410')",
    )
    .await;
    let (all, needs) = status(st).await;
    let row = &all["given_up"]["rows"][0];
    assert!(needs == ["given_up"] && row["what"] == "webhook" && row["reason"] == "HTTP 410", "{all:#}");
    assert!(row["ids"].is_null() && row["example"].is_null(), "{row}");
    exec(&w.env, "DELETE FROM jobs").await;
    // What a tax authority has refused, without what a corrected document has replaced, and without a sale that IRAS
    // has refused: its seller corrects that elsewhere.
    let insert = "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process, request_sha256,
                                         payload, sbdh_instance_id, retain_until, tdd_withdraw_mls_rejected)
                  SELECT gen_random_uuid(), (SELECT id FROM clients WHERE NOT sandbox LIMIT 1), direction, state, 'rejected', 'invoice', sender,
                         '0235:1001234567', 'd', 'p', '', '', gen_random_uuid(), now(), back
                    FROM (VALUES ('outbound', 'sent', '0248:OM1100003554', false), ('outbound', 'failed', '0245:2020317068', true),
                                 ('outbound', 'rejected', '0245:2020317068', false), ('inbound', 'rejected', '0235:1009999999', false),
                                 ('inbound', 'validated', '0195:SGUEN202012345A', false), ('outbound', 'delivered', '0195:SGUEN202012345A', false))
                         v(direction, state, sender, back)";
    exec(&w.env, insert).await;
    let (all, needs) = status(st).await;
    let rows = all["refused"]["rows"].as_array().unwrap();
    let mut said: Vec<_> = rows.iter().map(|r| format!("{} {} {}", r["refused"], r["what"], r["who"])).collect();
    said.sort();
    let expected = [
        "1 \"report\" \"OTA\"",
        "1 \"withdrawal of a report\" \"Slovak Financial Administration\"",
        "2 \"report\" \"FTA\"",
    ];
    assert_eq!((needs.join(" ").as_str(), said), ("refused", expected.map(str::to_string).into()), "{all:#}");
    let queue =
        fiscenvo_asp::metrics::queue(&w.env.st.db, Duration::from_secs(60), Duration::from_secs(60)).await.unwrap();
    assert_eq!(queue.fta_refused, 4);
    exec(&w.env, "DELETE FROM documents").await;
    // A job that could run and does not.
    exec(
        &w.env,
        "INSERT INTO jobs (kind, ref_id, max_attempts, run_at) VALUES ('send', gen_random_uuid(), 9, now() - interval '10 minutes')",
    )
    .await;
    let (all, needs) = status(st).await;
    assert!(needs == ["queue"] && all["queue"]["says"].as_str().unwrap().contains("waits for 10 minutes"), "{all:#}");
    exec(&w.env, "DELETE FROM jobs").await;
    // No table for the events of the month after this one.
    exec(&w.env, "DO $$ DECLARE t text; BEGIN
                    FOR t IN SELECT partition FROM asp_partitions WHERE parent = 'transmissions' AND lower_bound > now() LOOP
                      EXECUTE 'DROP TABLE ' || t;
                    END LOOP; END $$").await;
    let (all, needs) = status(st).await;
    assert!(needs == ["queue"] && all["queue"]["says"].as_str().unwrap().contains("fiscenvo-asp migrate"), "{all:#}");
    fiscenvo_asp::partitions::ensure(&st.db).await.unwrap();
    // No worker.
    exec(&w.env, "UPDATE leader_leases SET expires_at = now()").await;
    let (text, needs) = ops::status(st, false).await.unwrap();
    assert!(needs == 1 && text.contains("!!  Queue") && text.contains("no worker is running"), "{text}");
    exec(&w.env, "UPDATE leader_leases SET expires_at = now() + interval '1 hour'").await;

    let now = fiscenvo_asp::now_secs() as i64;
    let soon = TestCa::new("Test CA").issue_with("POP000001", 1, None, Some((now - 86_400, now + 10 * 86_400 + 60)));
    let expiring = AppState { ap_cert: Cert::from_pem(&soon.0).unwrap(), ..st.clone() };
    let (all, needs) = status(&expiring).await;
    let says = all["certificates"]["says"].as_str().unwrap();
    assert!(needs == ["certificates"] && says.contains("ap for 10 days"), "{all:#}");
    // In production two registered companies that nobody has checked.
    let mut cfg = (*st.cfg).clone();
    cfg.stage = Stage::Production;
    let (all, needs) = status(&AppState { cfg: cfg.into(), ..st.clone() }).await;
    assert!(needs == ["end_users"] && all["end_users"]["rows"][0]["due"] == 2, "{all:#}");
}

/// `asp_fta_reports_overdue` and `asp_mls_overdue` in one list, by who has to answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_overdue_is_what_the_gauges_count_by_who_has_to_answer() {
    let w = need_db!(world("ops_overdue").await);
    // Each of them late, not late yet, and of a sandbox account. (The one that is `rejected` has been corrected: nobody
    // waits for the answer to its report.)
    let insert = "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                                request_sha256, payload, sbdh_instance_id, retain_until, peer_ap, sandbox, created_at, updated_at,
                                sent_at, tdd_sent_at, tdd_withdraw_requested_at, positive_mls_expected, mls_required)
         SELECT gen_random_uuid(), $1, direction, state, fta, 'invoice', sender, receiver, 'd', 'p', '\\x00', '\\x00',
                gen_random_uuid()::text, now() + interval '1 year', 'POP000333', sandbox, at, at, CASE state WHEN 'sent' THEN at END,
                CASE WHEN fta = 'reported' OR withdraw THEN at END, CASE WHEN withdraw THEN at END, answer AND direction = 'outbound',
                answer AND direction = 'inbound'
           FROM (VALUES ('outbound', 'delivered', 'pending',  '0235:1', '0235:2', false, false),
                        ('inbound',  'received',  'pending',  '0192:2', '0235:1', false, false),
                        ('outbound', 'failed',    'pending',  '0235:1', '0235:2', true,  false),
                        ('outbound', 'delivered', 'reported', '0248:1', '0192:2', false, false),
                        ('outbound', 'rejected',  'reported', '0245:1', '0245:2', false, false),
                        ('outbound', 'sent',      'accepted', '0235:1', '0235:2', false, true),
                        ('outbound', 'sent',      'accepted', '0248:1', '0248:2', false, true),
                        ('outbound', 'sent',      'accepted', '0235:1', '0192:2', false, true),
                        ('outbound', 'delivered', 'pending',  '0245:1', '0245:2', false, false),
                        ('outbound', 'sent',      'pending',  '0195:1', '0195:2', false, false),
                        ('outbound', 'validated', 'pending',  '0195:1', '0195:2', false, false),
                        ('inbound',  'received',  'accepted', '0192:2', '0235:1', false, true))
                d(direction, state, fta, sender, receiver, withdraw, answer),
                (VALUES (now() - interval '1 hour', false), (now(), false), (now() - interval '1 hour', true)) v(at, sandbox)";
    sqlx::query(insert).bind(w.client).execute(&w.env.st.db).await.unwrap();
    let (all, needs) = status(&w.env.st).await;
    assert_eq!(needs, ["overdue"], "{all:#}");
    let rows = all["overdue"]["rows"].as_array().unwrap();
    let mut said: Vec<_> = rows.iter().map(|r| format!("{} {} {}", r["overdue"], r["what"], r["who"])).collect();
    said.sort();
    assert_eq!(
        said,
        [
            "1 \"our status message not sent\" \"POP000333\"",
            "1 \"report not answered\" \"OTA\"",
            "1 \"report not delivered\" \"IRAS\"",
            "1 \"report not delivered\" \"Slovak Financial Administration\"",
            "1 \"withdrawal of a report not delivered\" \"FTA\"",
            "2 \"document not answered\" \"POP000333\"",
            "2 \"report not delivered\" \"FTA\"",
        ]
    );
    let minutes = |m: u64| Duration::from_secs(60 * m);
    let gauges = metrics::queue(&w.env.st.db, minutes(15), minutes(10)).await.unwrap();
    assert_eq!((gauges.fta_overdue, gauges.mls_overdue), (5, 4), "as many as the rows say");
    let unanswered = ask(&w.env, "document-retry", &["--reports-unanswered"]).await;
    assert_eq!(crate::all(&unanswered, "documents"), ["1"], "{unanswered:#}");
}

/// Whatever somebody quotes from their side, also before anybody has answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_is_found_by_everything_that_somebody_may_quote() {
    let w = need_db!(world("ops_find").await);
    let found = async |what: &str| all(&ask(&w.env, "document-find", &[what]).await, "document");
    let of = async |id: &str, column: &str| -> String {
        let sql = format!("SELECT {column}::text FROM documents WHERE id = '{id}'");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_one(&w.env.st.db).await.unwrap()
    };
    // The other side has its message in its log, and has answered nothing.
    w.down(true);
    let sent = w.submit(&invoice(1)).await;
    w.reaches(&sent, "validated", "accepted").await;
    let unanswered =
        ask(&w.env, "document-show", &[&sent]).await["messages"][0]["as4_id"].as_str().unwrap().to_string();
    assert_eq!(found(&unanswered).await, [sent.as_str()]);
    w.down(false);
    w.reaches(&sent, "sent", "accepted").await;
    assert_eq!(w.peers[0].message_ids.lock().unwrap().iter().collect::<Vec<_>>(), [&unanswered]);

    let uuid = of(&sent, "doc_uuid").await;
    let report = w.env.c5.message_ids.lock().unwrap().iter().next().unwrap().clone();
    let (sbdh, tdd) = (of(&sent, "sbdh_instance_id").await, of(&sent, "tdd_instance_id").await);
    for id in ["INV-2026-0001", &uuid, &uuid.to_uppercase(), &sent, &sbdh, &tdd, &unanswered, &report, BUYER] {
        assert_eq!(found(id).await, [sent.as_str()], "{id}");
    }

    // What its receiver's access point has said of it, from which no document has come yet.
    let (h, said) = mls_message("000333", &sbdh, peppol::mls::Code::Accepted);
    let their_message = new_message_id();
    assert_eq!(w.env.as4_send(&w.peers[0].creds, &h, &said, &their_message).await.0, 200);
    assert_eq!(found(&their_message).await, [sent.as_str()]);

    let (received, its_sbdh, its_as4) = w.received(7).await;
    w.attempt().await;
    let ours = w.peers[0].message_ids.lock().unwrap().iter().find(|id| **id != unanswered).unwrap().clone();
    let mls = of(&received, "mls_instance_id").await;
    let its_uuid = of(&received, "doc_uuid").await;
    for id in ["INV-2026-0007", &its_uuid, &its_uuid.to_uppercase(), &received, &its_sbdh, &its_as4, &mls, &ours] {
        assert_eq!(found(id).await, [received.as_str()], "{id}");
    }
    // Everything of a company of ours, the newest first.
    assert_eq!(found(SELLER).await, [received.as_str(), sent.as_str()]);
    assert_eq!(found(&OURS.to_uppercase()).await, [received.as_str()]);
    // What another client of ours sends to one shows too: it may not have arrived.
    let (buyer, _) = w.env.client("Oasis Retail", ALL).await;
    w.env.registered(buyer, BUYER).await;
    assert_eq!(found(BUYER).await, [sent.as_str()]);

    let (_, partner) = w.env.partner("Desert ERP", false).await;
    let (_, sandbox) = w.env.sandbox_client(&partner, "Falcon (test)").await;
    let (_, tried) = w.env.submit(&sandbox, &invoice(9), None).await;
    assert_eq!(found("INV-2026-0009").await, [tried["id"].as_str().unwrap()]);

    for nothing in ["INV-1", "0192:123456789", &Uuid::new_v4().to_string(), "' OR true --"] {
        assert!(found(nothing).await.is_empty(), "{nothing}");
        assert!(
            say(&w.env, "document-find", &[nothing]).await.unwrap().starts_with("no document has this"),
            "{nothing}"
        );
    }
    // Its correction has the number and a UUID of its own. Its receiver goes on quoting the first one.
    exec(&w.env, &format!("UPDATE documents SET state = 'rejected' WHERE id = '{sent}'")).await;
    for id in [&uuid, &uuid.to_uppercase()] {
        assert_eq!(found(id).await, [sent.as_str()], "{id}");
    }
    // One between two clients of ours is there twice, and each AS4 message id names both: that of the document, which came
    // to the one, and that of the status message, which came to the other.
    exec(&w.env, &format!("UPDATE documents SET sbdh_instance_id = '{its_sbdh}' WHERE id = '{sent}'")).await;
    for id in [&its_as4, &their_message] {
        assert_eq!(found(id).await, [received.as_str(), sent.as_str()], "{id}");
    }
    // More than one answer lists.
    exec(&w.env, "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                                         request_sha256, payload, sbdh_instance_id, retain_until)
                  SELECT gen_random_uuid(), client_id, direction, state, fta_state, kind, sender, '0192:991825827', doctype, process,
                         request_sha256, payload, gen_random_uuid()::text, retain_until
                    FROM documents, generate_series(1, 101) WHERE direction = 'inbound'").await;
    assert_eq!(found("0192:991825827").await.len(), 100);
    let text = say(&w.env, "document-find", &["0192:991825827"]).await.unwrap();
    assert!(text.ends_with("There may be more: these are the newest"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_way_of_a_document_is_shown_without_what_it_says() {
    let w = need_db!(world("ops_show").await);
    w.down(true);
    let id = w.submit(&invoice(1)).await;
    w.reaches(&id, "validated", "accepted").await;
    let tried = "SELECT count(*) FROM jobs WHERE kind = 'send' AND waits_for IS NOT NULL AND locked_until IS NULL";
    w.env.until("tried", async || w.env.count(tried).await == 1).await;
    let shown = ask(&w.env, "document-show", &[&id]).await;
    assert_eq!((&shown["client"]["name"], &shown["number"]), (&json!("Falcon Trading"), &json!("INV-2026-0001")));
    let at = all(&shown["events"], "at");
    assert!(at.len() > 3 && at.is_sorted(), "in time order: {at:?}");
    let send = row(&shown["jobs"], "job", "send");
    assert!(send["attempts"].as_i64() >= Some(1) && send["waits_for"] == "ap:POP000333", "{send}");
    assert!(send["last_error"].as_str().unwrap().contains("503"), "{send}");
    assert!(send["first_attempt"].is_string() && send["next_attempt"].is_string() && send["ended"].is_null(), "{send}");
    let report = row(&shown["messages"], "message", "report S");
    assert!(report["access_point"] == "POP000773" && report["answer"] == "AP", "{report}");
    let document = row(&shown["messages"], "message", "document");
    assert!(document["receipt"].is_null() && document["as4_id"].is_string(), "{document}");

    // What its client reads of a failure comes first.
    exec(&w.env, "UPDATE documents SET state = 'failed'").await;
    let shown = ask(&w.env, "document-show", &[&id]).await;
    assert_eq!((&shown["failure"]["code"], &shown["failure"]["repair"]), (&json!("not_delivered"), &json!("retry")));
    let text = say(&w.env, "document-show", &[&id]).await.unwrap();
    assert!(text.contains("not_delivered: It could not be delivered") && text.contains("retry"), "{text}");
    exec(&w.env, "UPDATE documents SET state = 'validated'").await;

    w.down(false);
    w.reaches(&id, "sent", "accepted").await;
    let shown = ask(&w.env, "document-show", &[&id]).await;
    let send = row(&shown["jobs"], "job", "send");
    assert!(send["ended"].is_string() && send["waits_for"].is_null(), "it waits for nobody any more: {send}");
    // A week later the finished jobs are in the history.
    exec(&w.env, "UPDATE jobs SET done_at = now() - interval '8 days' WHERE done_at IS NOT NULL").await;
    assert!(fiscenvo_asp::partitions::move_finished_jobs(&w.env.st.db).await.unwrap() > 0);
    let shown = ask(&w.env, "document-show", &[&id]).await;
    let send = row(&shown["jobs"], "job", "send");
    assert!(send["ended"].is_string() && send["next_attempt"].is_null(), "{send}");
    assert!(row(&shown["messages"], "message", "document")["receipt"].is_string(), "{shown:#}");
    let text = say(&w.env, "document-show", &[&id]).await.unwrap();
    for part in ["EVENTS", "MESSAGES", "JOBS", "Falcon Trading (", "INV-2026-0001", "POP000333", "POP000773"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    for said in ["1050", "Installation service", "Sheikh Zayed Road", "AE070331234567890123456", "PO-7781", "<cbc:"] {
        assert!(!text.contains(said) && !shown.to_string().contains(said), "{said}");
    }

    // What somebody else's server has said does nothing to the terminal.
    exec(&w.env, "INSERT INTO jobs (kind, ref_id, max_attempts, last_error) SELECT 'send', id, 9, E'\\x1b[2Jgone\\nat once' FROM documents").await;
    for text in [say(&w.env, "document-show", &[&id]).await.unwrap(), ops::status(&w.env.st, false).await.unwrap().0] {
        assert!(!text.contains('\u{1b}') && text.contains("[2Jgone at once"), "{text}");
    }
    assert!(say(&w.env, "document-show", &[&Uuid::new_v4().to_string()]).await.unwrap_err().contains("no document"));
}

/// What its receiver has said of a document, and when: beside it, as with the reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_answer_of_its_receiver_is_shown_with_the_document() {
    use peppol::mls::Code;
    let w = need_db!(world("ops_answers").await);
    let own =
        async |id: &str| row(&ask(&w.env, "document-show", &[id]).await["messages"], "message", "document").clone();
    let mut ids = vec![];
    for (n, code) in [(1, Code::Accepted), (2, Code::AcknowledgedOnly), (3, Code::Rejected)] {
        let id = w.submit(&invoice(n)).await;
        w.reaches(&id, "sent", "accepted").await;
        let before = own(&id).await;
        assert!(before["answer"].is_null() && before["answered"].is_null(), "{before}");
        let sbdh = before["sbdh_id"].as_str().unwrap();
        let (h, said) = mls_message("000333", sbdh, code);
        assert_eq!(w.env.as4_send(&w.peers[0].creds, &h, &said, &new_message_id()).await.0, 200);
        // Another one is not the answer any more.
        let (h, said) = mls_message("000333", sbdh, Code::Accepted);
        assert_eq!(w.env.as4_send(&w.peers[0].creds, &h, &said, &new_message_id()).await.0, 200);
        let at = "SELECT to_char(mls_received_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') FROM documents WHERE id = $1::uuid";
        let at: String = sqlx::query_scalar(at).bind(&id).fetch_one(&w.env.st.db).await.unwrap();
        let shown = own(&id).await;
        assert_eq!((&shown["answer"], &shown["answered"]), (&json!(code.as_str()), &json!(at)), "{shown}");
        let text = say(&w.env, "document-show", &[&id]).await.unwrap();
        let line = text.lines().find(|l| l.starts_with("document  ")).unwrap();
        assert!(line.ends_with(&format!("  {}      {at}", code.as_str())), "{text}");
        ids.push((id, shown));
    }
    // An access point of 2.0.1 has not kept the time with the document.
    exec(&w.env, "UPDATE documents SET mls_received_at = NULL").await;
    for (id, shown) in &ids {
        assert_eq!(own(id).await, *shown);
    }
    // What nobody has written down is not made up.
    exec(&w.env, "UPDATE documents SET mls_received_at = '2026-12-29 10:00+00'; DELETE FROM document_events").await;
    let shown = own(&ids[0].0).await;
    assert_eq!((&shown["answer"], &shown["answered"]), (&Value::Null, &json!("2026-12-29T10:00:00Z")), "{shown}");

    // Of a received document the answer is ours: a message of its own.
    let (received, ..) = w.received(7).await;
    w.attempt().await;
    let shown = ask(&w.env, "document-show", &[&received]).await;
    assert!(shown["events"].to_string().contains("MLS AP sent"), "{shown:#}");
    let document = row(&shown["messages"], "message", "document");
    assert!(document["answer"].is_null() && document["answered"].is_null(), "{document}");
    row(&shown["messages"], "message", "status message AP");
}

/// Counted first, then sent, and told why something stays behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_given_up_goes_out_again_together() {
    let w = need_db!(world("ops_retry").await);
    let xmls = [invoice(1), invoice(2), invoice_to(3, OTHER), invoice(4)];
    let ids = w.given_up(&xmls, "withdrawn").await;
    let cancel = json!({ "reason": "wrong buyer" });
    assert_eq!(w.env.pcall(&w.key, M::POST, &format!("/v1/documents/{}/cancel", ids[3]), cancel).await.0, 202);
    // Corner 5 does not answer the withdrawal of this one's report.
    let fifth = w.submit(&invoice(5)).await;
    w.reaches(&fifth, "validated", "accepted").await;
    *w.env.c5.verdict.lock().unwrap() = None;
    exec(&w.env, "UPDATE jobs SET max_attempts = attempts + 1, run_at = now() WHERE kind = 'send'").await;
    w.reaches(&fifth, "failed", "reported").await;

    let day = |d| (time::OffsetDateTime::now_utc() + time::Duration::days(d)).date().to_string();
    let (yesterday, tomorrow) = (day(-1), day(1));
    let since = async |more: &[&str]| {
        ask(&w.env, "document-retry", &[&["--failed-since", yesterday.as_str()], more].concat()).await
    };
    let counts = |rows: &Value| {
        let of = |r: &Value| (r["documents"].as_i64().unwrap(), r["who"].to_string(), r["left_out"].is_string());
        rows.as_array().unwrap().iter().map(of).collect::<Vec<_>>()
    };
    let (first, second) = ("\"ap:POP000333\"".to_string(), "\"ap:POP000444\"".to_string());
    let rows = since(&[]).await;
    assert_eq!(
        counts(&rows),
        [(3, first.clone(), false), (1, second.clone(), false), (1, first.clone(), true)],
        "{rows:#}"
    );
    assert!(rows[0]["what"] == "send" && rows[0]["reason"].as_str().unwrap().contains("503"), "{rows:#}");
    assert!(rows[2]["left_out"].as_str().unwrap().contains("cancelled by its client"), "{rows:#}");
    for (receiver, documents) in [("POP000333", 4), ("POP000444", 1), (BUYER, 4), (OTHER, 1), ("POP000999", 0)] {
        let rows = since(&["--receiver", receiver]).await;
        assert_eq!(counts(&rows).iter().map(|c| c.0).sum::<i64>(), documents, "{receiver}: {rows:#}");
    }
    assert_eq!(say(&w.env, "document-retry", &["--failed-since", &tomorrow]).await.unwrap(), "none");
    let text = say(&w.env, "document-retry", &["--failed-since", &format!("{yesterday}T00:00:00Z")]).await.unwrap();
    assert!(text.contains("5 documents, given up since") && text.contains("repeat the command with --yes"), "{text}");
    let open = "SELECT count(*) FROM jobs WHERE done_at IS NULL";
    assert_eq!(w.env.count(open).await, 0, "only counted so far");

    w.down(false);
    let done = since(&["--yes"]).await;
    let mut queued = all(&done["queued"], "document");
    queued.sort();
    let mut expected = ids[..3].to_vec();
    expected.sort();
    assert_eq!(queued, expected, "{done:#}");
    let why = |id: &str| row(&done["left_out"], "document", id)["why"].as_str().unwrap().to_string();
    assert!(why(&ids[3]).contains("cancelled by its client") && why(&fifth).contains("taken back"), "{done:#}");
    *w.env.c5.verdict.lock().unwrap() = Some(peppol::mls::Code::Accepted);
    for id in &ids[..3] {
        w.reaches(id, "sent", "accepted").await;
    }
    let again = since(&["--yes"]).await;
    assert!(again["queued"] == json!([]) && all(&again["left_out"], "document").len() == 2, "{again:#}");
    let audited = "SELECT count(*) FROM audit_log WHERE actor = 'operator' AND action = 'document.retry' AND target LIKE 'given up since %'";
    assert_eq!(w.env.count(audited).await, 2, "with --yes, not when it only counted");

    // One by its id, for a program.
    let one = ask(&w.env, "document-retry", &[&ids[3]]).await;
    assert!(one["queued"] == json!([]) && one["left_out"][0]["document"] == ids[3].as_str(), "{one:#}");

    for wrong in [
        &["--failed-since"][..],
        &["--failed-since", "yesterday"],
        &["--failed-since", &yesterday, "--reports-unanswered"],
        &["--failed-since", &yesterday, "--confirm-c5-missing"],
        &["--reports-unanswered", "--receiver", BUYER],
        &["--failed-since", &yesterday, "--until", &tomorrow],
        &["--failed-since", &yesterday, &fifth],
    ] {
        say(&w.env, "document-retry", wrong).await.unwrap_err();
    }
}

/// By the access point that it was for: a report goes to corner 5's, not to the buyer's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_given_up_is_selected_by_the_access_point_that_it_was_for() {
    let w = need_db!(world("ops_retry_ap").await);
    let id = w.submit(&invoice(1)).await;
    w.reaches(&id, "sent", "accepted").await;
    // The report was refused for good. (Its job says no more whom it waited for: `job_history` never does.)
    let refused = "UPDATE documents SET fta_state = 'failed', tdd_receipt = NULL;
                   UPDATE jobs SET last_error = 'refused' WHERE kind = 'report'";
    exec(&w.env, refused).await;
    let since = (time::OffsetDateTime::now_utc() - time::Duration::days(1)).date().to_string();
    let selected = async |receiver: &str| {
        let rows = ask(&w.env, "document-retry", &["--failed-since", &since, "--receiver", receiver]).await;
        let of = |r: &Value| (r["what"].as_str().unwrap().to_string(), r["who"].as_str().unwrap().to_string());
        rows.as_array().unwrap().iter().map(of).collect::<Vec<_>>()
    };
    let report = [("report".to_string(), "ap:POP000773".to_string())];
    for (receiver, found) in
        [("POP000773", &report[..]), ("ap:POP000773", &report), (BUYER, &report), ("POP000333", &[])]
    {
        assert_eq!(selected(receiver).await, found, "{receiver}");
    }
    // What is owed to a tax authority without an access point is nobody else's either.
    let iras = format!(
        "INSERT INTO jobs (kind, ref_id, max_attempts, done_at, last_error) VALUES ('iras', '{id}', 1, now(), 'no')"
    );
    exec(&w.env, &iras).await;
    assert_eq!(selected("POP000333").await, []);

    // It waited for its buyer's access point, which then refused the message: it waits for nobody any more.
    w.down(true);
    let refused = w.submit(&invoice(2)).await;
    let waits = "SELECT count(*) FROM jobs WHERE kind = 'send' AND waits_for = 'ap:POP000333'";
    w.env.until("waits", async || w.env.count(waits).await == 1).await;
    w.peers[0].refuse.store(true, Relaxed);
    w.down(false);
    w.reaches(&refused, "failed", "withdrawn").await;
    assert_eq!(w.env.count(waits).await, 0);
    let send = [("send".to_string(), "ap:POP000333".to_string())];
    assert_eq!(selected("POP000333").await, send);
    // (A worker of 2.0 left the access point of an earlier attempt there.)
    exec(&w.env, "UPDATE jobs SET waits_for = 'ap:POP000444' WHERE kind = 'send' AND last_error IS NOT NULL").await;
    assert_eq!((selected("POP000333").await, selected("POP000444").await), (send.to_vec(), vec![]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_without_an_answer_go_again_once_corner_5_says_that_it_has_none() {
    let w = need_db!(world("ops_unanswered").await);
    *w.env.c5.verdict.lock().unwrap() = None;
    let ids = [w.submit(&invoice(1)).await, w.submit(&invoice(2)).await];
    for id in &ids {
        w.reaches(id, "sent", "reported").await;
    }
    let unanswered =
        async |more: &[&str]| ask(&w.env, "document-retry", &[&["--reports-unanswered"], more].concat()).await;
    assert_eq!(unanswered(&[]).await, json!([]), "it has some minutes");
    let ago = |how_long: &str| {
        format!(
            "UPDATE documents SET (tdd_sent_at, updated_at) = (now() - interval '{how_long}', now() - interval '{how_long}')"
        )
    };
    exec(&w.env, &ago("1 hour")).await;
    // One of them is an Omani one: only the authority can repeat its answer.
    let omani = format!("UPDATE documents SET sender = '0248:1' WHERE id = '{}'", ids[1]);
    exec(&w.env, &omani).await;
    for more in [&[][..], &["--yes"]] {
        let rows = unanswered(more).await;
        assert_eq!(all(&rows, "documents"), ["1", "1"], "{rows:#}");
        assert!(rows[0]["left_out"].is_null() && rows[1]["left_out"].as_str().unwrap().contains("the OTA"), "{rows:#}");
    }
    // The command to repeat it with has the time of what it has counted.
    let text = say(&w.env, "document-retry", &["--reports-unanswered", "--yes"]).await.unwrap();
    let repeat = text.lines().last().unwrap().trim().strip_prefix("fiscenvo-asp document-retry ").unwrap();
    let [_, "--until", counted, "--confirm-c5-missing", "--yes"] = repeat.split(' ').collect::<Vec<_>>()[..] else {
        panic!("{text}")
    };
    assert!(text.contains("Ask corner 5 first"), "{text}");
    assert_eq!(unanswered(&["--until", counted]).await[0]["until"], counted);
    // One more has become overdue while corner 5 was asked about the others.
    let third = w.submit(&invoice(3)).await;
    w.reaches(&third, "sent", "reported").await;
    exec(&w.env, &format!("{} WHERE id = '{third}'", ago("12 minutes"))).await;
    assert_eq!(all(&unanswered(&[]).await, "documents"), ["2", "1"]);
    let before = |minutes| {
        let at = time::OffsetDateTime::now_utc() - time::Duration::minutes(minutes);
        at.format(&time::format_description::well_known::Rfc3339).unwrap()
    };
    let (asked, to_come) = (before(5), before(-5));
    for without in [&[][..], &["--until", "at noon"], &["--until", &to_come], &["--until"]] {
        let args = [&["--reports-unanswered", "--confirm-c5-missing", "--yes"], without].concat();
        let refused = say(&w.env, "document-retry", &args).await.unwrap_err();
        assert!(refused.contains("--until"), "{refused}");
    }
    assert_eq!(w.env.count("SELECT count(*) FROM jobs WHERE done_at IS NULL").await, 0, "nothing without all of it");
    *w.env.c5.verdict.lock().unwrap() = Some(peppol::mls::Code::Accepted);
    let done = unanswered(&["--until", &asked, "--confirm-c5-missing", "--yes"]).await;
    assert_eq!((&done["queued"][0]["document"], &done["queued"][0]["jobs"]), (&json!(ids[0]), &json!(["report"])));
    assert_eq!((all(&done["queued"], "document").len(), all(&done["left_out"], "document")), (1, vec![ids[1].clone()]));
    w.reaches(&ids[0], "sent", "accepted").await;
    // Whatever the selection was, the document itself is asked, once it is locked: somebody may have sent its report
    // again since.
    let only = pipeline::Only::Unanswered(time::OffsetDateTime::now_utc() - time::Duration::minutes(5));
    let again = pipeline::retry_only(&w.env.st, third.parse().unwrap(), true, Some(only), "operator").await.unwrap();
    assert!(again.queued.is_empty(), "{:?}", again.queued);
    let shown = ask(&w.env, "document-show", &[&third]).await;
    assert_eq!((&shown["fta_state"], shown.to_string().contains("--confirm-c5-missing")), (&json!("reported"), false));
}

/// docs/OPERATIONS.md, "Our status message does not reach the access point".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_is_listed_sent_at_once_or_ended() {
    let w = need_db!(world("ops_mls").await);
    let list = async |of: &[&str]| ask(&w.env, "mls-list", of).await;
    w.down(true);
    let (first, sbdh, _) = w.received(1).await;
    w.attempt().await;
    assert_eq!(list(&[]).await, json!([]), "it has some minutes");
    let (code, late) =
        (say(&w.env, "mls-send", &[&first]).await, "UPDATE documents SET created_at = now() - interval '1 hour'");
    assert!(code.unwrap_err().contains("overdue"));
    exec(&w.env, late).await;
    let rows = list(&[]).await;
    let mls = &rows[0];
    assert!(
        mls["document"] == first.as_str() && mls["access_point"] == "POP000333" && mls["sbdh_id"] == sbdh.as_str(),
        "{mls}"
    );
    assert!(mls["mls_id"].is_string() && mls["attempts"] == 1 && mls["next_attempt"].is_string(), "{mls}");
    assert!(mls["given_up"].is_null() && mls["reason"].as_str().unwrap().contains("503"), "{mls}");
    for (of, rows) in [("POP000333", 1), ("POP000444", 0), (&first, 1)] {
        assert_eq!(list(&[of]).await.as_array().unwrap().len(), rows, "{of}");
    }

    // They say that it works again.
    w.down(false);
    assert_eq!(ask(&w.env, "mls-send", &[&first]).await, json!({ "queued": [first] }));
    jobs::run_due(&w.env.st).await.unwrap();
    let answers =
        || w.peers[0].received.lock().unwrap().iter().filter(|sbd| sbd.contains("ApplicationResponse")).count();
    assert_eq!((answers(), list(&[]).await), (1, json!([])));

    // Refused for good, and settled with them: all of that access point.
    w.peers[0].refuse.store(true, Relaxed);
    let (second, third) = (w.received(2).await.0, w.received(3).await.0);
    w.attempt().await;
    exec(&w.env, late).await;
    assert!(all(&list(&[]).await, "given_up").iter().all(|at| at.ends_with('Z')), "{:#}", list(&[]).await);
    assert_eq!(status(&w.env.st).await.1, ["given_up", "overdue"]);
    w.peers[0].refuse.store(false, Relaxed);
    assert_eq!(ask(&w.env, "mls-send", &["POP000333"]).await["queued"].as_array().unwrap().len(), 2);
    // (`document-retry` for all that was given up has the same.)
    exec(&w.env, "DELETE FROM jobs WHERE kind = 'mls' AND done_at IS NULL").await;
    let given_up = ask(&w.env, "document-retry", &["--failed-since", "2026-01-01", "--yes"]).await;
    assert_eq!(all(&given_up["queued"], "jobs"), ["[\"mls\"]", "[\"mls\"]"], "{given_up:#}");
    jobs::run_due(&w.env.st).await.unwrap();
    assert_eq!((answers(), list(&[]).await), (3, json!([])));
    for id in [&second, &third] {
        assert!(w.env.doc(&w.key, id).await["events"].to_string().contains("queued again by the operator"));
    }

    // It is gone for good.
    w.down(true);
    let last = w.received(4).await.0;
    w.attempt().await;
    exec(&w.env, late).await;
    say(&w.env, "mls-end", &[&last]).await.unwrap_err();
    let ended = ask(&w.env, "mls-end", &[&last, "gone", "for", "good"]).await;
    assert_eq!(ended, json!({ "ended": [last], "being_sent": [] }));
    assert_eq!(list(&[]).await, json!([]));
    assert_eq!(w.env.count("SELECT count(*) FROM jobs WHERE kind = 'mls' AND done_at IS NULL").await, 0, "never");
    assert!(w.env.doc(&w.key, &last).await["events"].to_string().contains("ended by the operator: gone for good"));
    let (all, needs) = status(&w.env.st).await;
    assert!(needs.is_empty(), "{all:#}");
    say(&w.env, "mls-end", &[&last, "again"]).await.unwrap_err();
    let audited: Vec<(String, i64)> =
        sqlx::query_as("SELECT action, count(*) FROM audit_log WHERE actor = 'operator' GROUP BY 1 ORDER BY 1")
            .fetch_all(&w.env.st.db)
            .await
            .unwrap();
    assert_eq!(audited, [("document.retry".into(), 3), ("mls.end".into(), 1), ("mls.send".into(), 3)]);
    let of_client = format!("SELECT count(*) FROM audit_log WHERE action LIKE 'mls.%' AND client_id = '{}'", w.client);
    assert_eq!(w.env.count(&of_client).await, 4, "whose document it was");
}

/// One person sends the messages to an access point again while another one ends one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_that_was_ended_does_not_go_out_any_more() {
    let w = need_db!(world("ops_mls_ended").await);
    let db = &w.env.st.db;
    w.peers[0].refuse.store(true, Relaxed);
    let (first, second) = (w.received(1).await.0, w.received(2).await.0);
    w.attempt().await;
    w.peers[0].refuse.store(false, Relaxed);
    exec(&w.env, "UPDATE documents SET created_at = created_at - interval '1 hour'").await;
    // The first command has chosen both, and waits for the first document.
    let mut held = db.begin().await.unwrap();
    let hold = sqlx::query_scalar("SELECT pg_backend_pid() FROM documents WHERE id = $1::uuid FOR UPDATE").bind(&first);
    let pid: i32 = hold.fetch_one(&mut *held).await.unwrap();
    let st = w.env.st.clone();
    let sending =
        tokio::spawn(async move { ops::cli(&st, "mls-send", &["POP000333".into(), "--json".into()], "Ann").await });
    let waits = format!("SELECT count(*) FROM pg_stat_activity WHERE {pid} = ANY (pg_blocking_pids(pid))");
    while w.env.count(&waits).await == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ask(&w.env, "mls-end", &[&second, "they do not want it"]).await;
    held.commit().await.unwrap();
    let sent: Value = serde_json::from_str(&sending.await.unwrap().unwrap()).unwrap();
    assert_eq!(sent, json!({ "queued": [first] }));
    // Nor by a job that was queued at the same moment. It just ends, and `migrate` does not take that for a sending.
    pipeline::enqueue(&w.env.st, pipeline::JOB_MLS, second.parse().unwrap(), 0).await.unwrap();
    let open = "SELECT count(*) FROM jobs WHERE kind = 'mls' AND done_at IS NULL";
    w.env.until("both jobs over", async || w.env.count(open).await == 0).await;
    let answers = |sbds: &Vec<String>| sbds.iter().filter(|sbd| sbd.contains("ApplicationResponse")).count();
    assert_eq!(answers(&w.peers[0].received.lock().unwrap()), 1);
    migrate("ops_mls_ended", None).await;
    let sent = "SELECT count(*) FROM documents WHERE mls_sent_at IS NOT NULL";
    assert_eq!(w.env.count(sent).await, 1);
}

/// It would arrive, and count nowhere: not in the service report, nor in the statistics of the month.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_that_a_worker_is_sending_is_not_ended() {
    let w = need_db!(world("ops_mls_sending").await);
    w.down(true);
    let (first, second, third) = (w.received(1).await.0, w.received(2).await.0, w.received(3).await.0);
    w.attempt().await;
    w.down(false);
    exec(&w.env, "UPDATE documents SET created_at = created_at - interval '1 hour'").await;
    exec(&w.env, "UPDATE jobs SET run_at = now() + CASE kind WHEN 'mls' THEN '0' ELSE '1 hour' END::interval").await;
    // A worker has the first one in hand. Another has taken the third, and died.
    let hold = format!("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE ref_id = '{second}'");
    exec(&w.env, &hold).await;
    let taken = jobs::claim(&w.env.st, 9).await.unwrap();
    assert_eq!(taken.len(), 2);
    exec(&w.env, &format!("UPDATE jobs SET locked_until = now() WHERE ref_id = '{third}'")).await;
    let left = "Status messages ended: 0; left: 1, which a worker is sending at this moment: run the command again in a minute";
    assert_eq!(say(&w.env, "mls-end", &[&first, "gone", "for", "good"]).await.unwrap_err(), left);
    let mut ended = ask(&w.env, "mls-end", &["POP000333", "gone", "for", "good"]).await;
    ended["ended"].as_array_mut().unwrap().sort_by_key(|id| *id != second.as_str());
    assert_eq!(ended, json!({ "ended": [second, third], "being_sent": [first] }));

    let sending = taken.into_iter().find(|job| job.ref_id.to_string() == first).unwrap();
    jobs::run_one(&w.env.st, sending).await;
    let answers = w.peers[0].received.lock().unwrap().iter().filter(|sbd| sbd.contains("ApplicationResponse")).count();
    let counted = "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%ApplicationResponse%'";
    let recorded = "SELECT count(*) FROM documents WHERE mls_sent_at IS NOT NULL";
    assert_eq!((answers, w.env.count(counted).await, w.env.count(recorded).await), (1, 1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clients_and_participants_are_listed_without_a_secret() {
    let w = need_db!(world("ops_clients").await);
    let (partner, pkey) = w.env.partner("Desert ERP", true).await;
    let (sandbox, _) = w.env.sandbox_client(&pkey, "Falcon (test)").await;
    let (_, made) =
        w.env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "Oasis Retail", "sandbox": false })).await;
    let oasis = made["id"].as_str().unwrap();
    let path = format!("/v1/partner/clients/{oasis}/participants");
    w.env.pcall(&pkey, M::POST, &path, json!({ "identifier": BUYER, "name": "Oasis Retail LLC" })).await;
    op(&w.env, "client-suspend", &[oasis]).await;

    let clients = ask(&w.env, "client-list", &[]).await;
    let of = |id: &str| {
        let c = row(&clients, "client", id);
        [&c["account"], &c["status"], &c["partner"], &c["registered"]].map(|v| v.to_string().replace('"', ""))
    };
    assert_eq!(of(&w.client.to_string()), ["production", "active", "null", "2"]);
    assert_eq!(of(oasis), ["production", "suspended by the operator", "Desert ERP", "0"]);
    assert_eq!(of(&sandbox)[..2], ["sandbox", "active"]);

    w.submit(&invoice(1)).await;
    let id = w.client.to_string();
    let hook =
        "UPDATE clients SET webhook_url = 'https://erp.example/hook/t0ken?key=t0ken' WHERE name = 'Falcon Trading'";
    exec(&w.env, hook).await;
    let shown = ask(&w.env, "client-show", &[&id]).await;
    assert!(shown["webhook"] == "https://erp.example" && !shown.to_string().contains("t0ken"), "{shown:#}");
    assert_eq!(
        (all(&shown["participants"], "identifier"), all(&shown["keys"], "revoked")),
        (vec![SELLER.into(), OURS.into()], vec!["null".into()])
    );
    assert_eq!(all(&shown["documents_of_the_last_30_days"], "documents"), ["1"]);
    let text = say(&w.env, "client-show", &[&id]).await.unwrap();
    assert!(text.contains("KEYS") && text.contains("PARTICIPANTS") && !text.contains(&w.key), "{text}");
    let secret = w.key.rsplit('_').next().unwrap();
    assert!(!shown.to_string().contains(secret) && !text.contains(secret), "never the secret of a key");
    assert!(say(&w.env, "client-show", &[&partner.to_string()]).await.unwrap_err().contains("no client"));

    exec(&w.env, &format!("UPDATE participants SET unpublished = true WHERE value = '{OURS}'")).await;
    for (args, expected) in [
        (&[][..], vec![SELLER, SELLER, OURS, BUYER]),
        (&["--client", &id], vec![SELLER, OURS]),
        (&["--status", "unverified"], vec![BUYER]),
        (&["--unpublished"], vec![OURS]),
        (&["--unpublished", "--client", oasis], vec![]),
        (&["--status", "deleted"], vec![]),
    ] {
        let rows = ask(&w.env, "participant-list", args).await;
        let mut identifiers = all(&rows, "identifier");
        identifiers.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(identifiers, expected, "{args:?}: {rows:#}");
    }
    let (all, needs) = status(&w.env.st).await;
    assert!(needs == ["participants"] && all["participants"]["rows"][0]["identifier"] == OURS, "{all:#}");
    for wrong in [&["--status", "gone"][..], &["--client", "x"], &["--status"], &["x"]] {
        say(&w.env, "participant-list", wrong).await.unwrap_err();
    }
}

/// By the operator, also of a suspended client, and by the client's partner; and what takes longer than its country allows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_participant_is_taken_off_the_network_within_the_days_of_its_country() {
    let w = need_db!(world("ops_remove").await);
    let env = &w.env;
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let (_, stranger) = env.partner("Gulf Ledger", true).await;
    let (_, made) =
        env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "Oasis Retail", "sandbox": false })).await;
    let oasis = made["id"].as_str().unwrap().to_string();
    let theirs = [BUYER, OTHER].map(|value| env.registered(oasis.parse().unwrap(), value));
    let [buyer, other] = futures_util::future::join_all(theirs).await.try_into().unwrap();
    let detail = async |id: Uuid| -> (String, Option<String>) {
        let sql = "SELECT status, status_detail FROM participants WHERE id = $1";
        sqlx::query_as(sql).bind(id).fetch_one(&env.st.db).await.unwrap()
    };

    // The client is suspended, so no key of its own can do it.
    op(env, "client-suspend", &[&oasis]).await;
    let path = format!("/v1/partner/clients/{oasis}/participants/{buyer}");
    assert_eq!(env.call(&stranger, M::DELETE, &path, None).await.0, 404);
    let elsewhere = env.registered(w.client, "0235:1008888888").await;
    let not_its = format!("/v1/partner/clients/{oasis}/participants/{elsewhere}");
    assert_eq!(env.call(&pkey, M::DELETE, &not_its, None).await.0, 404);
    assert_eq!(env.call(&pkey, M::DELETE, &path, None).await.0, 202);
    assert_eq!(env.call(&pkey, M::DELETE, &path, None).await.0, 404, "once");
    assert_eq!((detail(buyer).await.0.as_str(), detail(elsewhere).await.0.as_str()), ("deleting", "registered"));

    let id = other.to_string();
    say(env, "participant-remove", &[&id]).await.unwrap_err();
    let removed = ask(env, "participant-remove", &[&id, "struck", "off", "the", "register"]).await;
    assert!(
        removed["identifier"] == OTHER && removed["status"] == "deleting" && removed["last_day"].is_string(),
        "{removed}"
    );
    // What the client and its partner read, whatever a worker says after that.
    let key = env.key(oasis.parse().unwrap(), &["participants:read"]).await;
    let reads = async |id: Uuid| -> String {
        op(env, "client-reactivate", &[&oasis]).await;
        let (_, own) = env.get(&key, &format!("/v1/participants/{id}")).await;
        let (_, theirs) = env.get(&pkey, &format!("/v1/partner/clients/{oasis}/participants")).await;
        let theirs = row(&theirs["items"], "id", &id.to_string());
        assert_eq!((&own["status"], &own["status_detail"]), (&theirs["status"], &theirs["status_detail"]));
        op(env, "client-suspend", &[&oasis]).await;
        format!("{}: {}", own["status"].as_str().unwrap(), own["status_detail"].as_str().unwrap_or_default())
    };
    let why = "removed by the operator: struck off the register";
    assert_eq!(reads(other).await, format!("deleting: {why}"));
    assert!(say(env, "participant-remove", &[&id, "again"]).await.unwrap_err().contains("under way"));
    let (_, claim) =
        env.pcall(&w.key, M::POST, "/v1/participants", json!({ "identifier": "0235:1009999999", "name": "x" })).await;
    let claim = claim["id"].as_str().unwrap();
    let text = say(env, "participant-remove", &[claim, "a mistake"]).await.unwrap();
    assert!(text.contains("it was never published"), "{text}");

    let audited: Vec<(String, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT split_part(actor, ':', 1), client_id, detail->>'identifier' FROM audit_log WHERE action = 'participant.remove' ORDER BY id",
    )
    .fetch_all(&env.st.db)
    .await
    .unwrap();
    let oasis: Option<Uuid> = oasis.parse().ok();
    let expected = [
        ("partner_key".into(), oasis, BUYER.into()),
        ("operator".into(), oasis, OTHER.into()),
        ("operator".into(), Some(w.client), "0235:1009999999".into()),
    ];
    assert_eq!(audited, expected);

    // Both wait: one for a fortnight, the other's last day is still to come.
    let gauge = async || {
        let (l, ops) = bind().await;
        serve(l, fiscenvo_asp::ops_router(env.st.clone()));
        let text = env.http.get(format!("{ops}/metrics")).send().await.unwrap().text().await.unwrap();
        text.lines().find_map(|l| l.strip_prefix("asp_participants_removal_overdue ").map(str::to_string)).unwrap()
    };
    let (all, needs) = status(&env.st).await;
    assert!(needs.is_empty() && all["participants"]["says"] == "Participants: 2 being removed", "{all:#}");
    assert_eq!(gauge().await, "0");
    let waits = "UPDATE jobs SET created_at = now() - interval '14 days', last_error = 'no answer from the SML'";
    exec(env, &format!("{waits} WHERE ref_id = '{buyer}'")).await;
    let (all, needs) = status(&env.st).await;
    assert_eq!((needs, gauge().await), (vec!["participants".to_string()], "1".into()), "{all:#}");
    let late = &all["participants"]["rows"][0];
    assert!(late["identifier"] == BUYER && late["last_day"].is_string(), "{late}");
    let listed = ask(env, "participant-list", &["--status", "deleting"]).await;
    for told in [late, row(&listed, "identifier", BUYER)] {
        assert_eq!(told["detail"], "no answer from the SML", "why it waits: {told}");
    }
    assert!(row(&listed, "identifier", OTHER)["detail"].as_str().unwrap().contains("struck off"), "{listed:#}");
    assert!(all["participants"]["says"].as_str().unwrap().contains("1 past the last day of their removal"), "{all:#}");
    // The SML has refused it, and it is asked again: that does not begin a new count.
    exec(env, &format!("UPDATE jobs SET done_at = now(), last_error = 'UnauthorizedFault' WHERE ref_id = '{buyer}'"))
        .await;
    exec(
        env,
        &format!(
            "UPDATE participants SET status = 'delete_failed', status_detail = 'UnauthorizedFault' WHERE id = '{buyer}'"
        ),
    )
    .await;
    let refused = ask(env, "participant-list", &["--status", "delete_failed"]).await;
    assert_eq!((common_field(&refused, "detail"), gauge().await), ("UnauthorizedFault".into(), "1".into()));
    ask(env, "participant-remove", &[&buyer.to_string(), "again"]).await;
    assert_eq!((detail(buyer).await.0.as_str(), gauge().await.as_str()), ("deleting", "1"));
    env.until("both are gone", async || detail(buyer).await.0 == "deleted" && detail(other).await.0 == "deleted").await;
    assert_eq!((status(&env.st).await.1.len(), gauge().await.as_str()), (0, "0"));
    for (id, why) in [(other, why), (buyer, "removed by the operator: again")] {
        let read = reads(id).await;
        assert!(read.starts_with(&format!("deleted: {why}; ")) && read.ends_with("recorded locally only"), "{read}");
    }
}

fn common_field(rows: &Value, field: &str) -> String {
    all(rows, field).join(",")
}

/// Registrations that stay behind: one that has failed at once, one that has waited for a day.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_names_participants_whose_registration_does_not_get_on() {
    let w = need_db!(world("ops_registrations").await);
    let set = async |status: &str| {
        exec(
            &w.env,
            &format!("UPDATE participants SET status = '{status}', status_detail = 'why' WHERE value = '{OURS}'"),
        )
        .await;
    };
    pipeline::enqueue(&w.env.st, pipeline::JOB_SMP_REGISTER, Uuid::new_v4(), 3600).await.unwrap();
    exec(&w.env, &format!("UPDATE jobs SET ref_id = (SELECT id FROM participants WHERE value = '{OURS}')")).await;
    set("pending").await;
    let (all, needs) = status(&w.env.st).await;
    assert!(needs.is_empty() && all["participants"]["says"] == "Participants: 1 being registered", "{all:#}");
    exec(&w.env, "UPDATE jobs SET created_at = now() - interval '25 hours'").await;
    assert_eq!(status(&w.env.st).await.1, ["participants"]);
    exec(&w.env, "UPDATE jobs SET created_at = now()").await;
    set("failed").await;
    let (all, needs) = status(&w.env.st).await;
    assert!(needs == ["participants"] && all["participants"]["rows"][0]["detail"] == "why", "{all:#}");
    // A national SMP registers nobody without somebody.
    exec(&w.env, &format!("UPDATE participants SET value = '0245:1' WHERE value = '{OURS}'")).await;
    exec(&w.env, "UPDATE participants SET status = 'pending' WHERE value = '0245:1'").await;
    exec(&w.env, "UPDATE jobs SET created_at = now() - interval '2 hours'").await;
    assert_eq!(status(&w.env.st).await.1, ["participants"]);
}

/// A specification is not in the settings any more, perhaps by mistake: its participants stay registered, and nobody can
/// send them anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_names_participants_for_whom_nothing_is_published() {
    let w = need_db!(world("ops_unserved").await);
    let norwegian = w.env.registered(w.client, "0192:900000111").await;
    // Not these: one that can still be found, those of a national SMP, those that are not registered, a sandbox account.
    for value in ["0192:900000222", "0192:900000333", "0192:900000444", "0192:900000555", "0245:2020317068"] {
        w.env.registered(w.client, value).await;
    }
    exec(
        &w.env,
        "UPDATE participants SET specifications = '{bis-billing-3}' WHERE value NOT LIKE '0235:%';
         UPDATE participants SET specifications = '{bis-billing-3,pint-ae}' WHERE value = '0192:900000333';
         UPDATE participants SET status = 'unverified' WHERE value = '0192:900000444';
         UPDATE participants SET status = 'sandbox' WHERE value = '0192:900000555'",
    )
    .await;
    let (all, needs) = status(&w.env.st).await;
    let part = &all["participants"];
    assert_eq!(needs, ["participants"], "{all:#}");
    assert_eq!(part["says"], "Participants: 2 for whom nothing is published (PEPPOL_SPECIFICATIONS)");
    let row = &part["rows"][0];
    assert_eq!((part["rows"].as_array().unwrap().len(), &row["participants"]), (1, &json!(2)), "{part:#}");
    assert_eq!((&row["participant"], &row["identifier"]), (&json!(norwegian), &json!("0192:900000111")), "{row}");
    assert_eq!(row["specifications"], json!(["bis-billing-3"]));
    let (text, _) = ops::status(&w.env.st, false).await.unwrap();
    assert!(text.contains("  2 registered for bis-billing-3, not in PEPPOL_SPECIFICATIONS: our SMP pub"), "{text}");
    // It is exchanged again.
    let mut cfg = (*w.env.st.cfg).clone();
    cfg.specifications = fiscenvo_asp::spec::parse_list(["pint-ae", "bis-billing-3"].into_iter()).unwrap();
    let (all, needs) = status(&AppState { cfg: cfg.into(), ..w.env.st.clone() }).await;
    assert!(needs.is_empty(), "{all:#}");
}

/// docs/OPERATIONS.md, "A monthly Peppol report not sent".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_monthly_report_that_openpeppol_has_refused_goes_again_when_it_is_settled() {
    let w = need_db!(world("ops_reports").await);
    let st = &w.env.st;
    // OpenPeppol has the one before the last; it has refused the last.
    exec(&w.env, "INSERT INTO peppol_reports (id, period, receiver, sent_at, created_at)
                  SELECT gen_random_uuid(), to_char(now() - make_interval(months => m), 'YYYY-MM'), 'old', CASE m WHEN 2 THEN now() END,
                         now() - interval '2 days' FROM generate_series(1, 2) m;
                  INSERT INTO jobs (kind, ref_id, attempts, max_attempts, done_at, last_error)
                  SELECT 'peppol_report', id, 2, 30, now(), CASE WHEN sent_at IS NULL THEN 'EBMS:0004 no such reporter' END FROM peppol_reports;
                  INSERT INTO peer_refusals (ref_id, transmission) SELECT id, 'TransactionStatisticsReport' FROM peppol_reports WHERE sent_at IS NULL").await;
    let rows = ask(&w.env, "peppol-reports", &[]).await;
    let (last, before) =
        (rows[0]["period"].as_str().unwrap().to_string(), rows[1]["period"].as_str().unwrap().to_string());
    assert!(last > before && rows[0]["sent"].is_null() && rows[1]["sent"].is_string(), "{rows:#}");
    assert!(rows[0]["reason"].as_str().unwrap().contains("no such reporter"), "{rows:#}");
    let (all, needs) = status(st).await;
    assert!(needs == ["peppol_reports"] && all["peppol_reports"]["rows"][0]["period"] == last.as_str(), "{all:#}");
    // Each day the leader queues what is missing again, but not this one.
    let open = "SELECT count(*) FROM jobs WHERE kind = 'peppol_report' AND done_at IS NULL AND run_at <= now()";
    let mut conn = st.db.acquire().await.unwrap();
    peppol_reporting::schedule_in(&mut conn, "9925:be0848934496").await.unwrap();
    drop(conn);
    assert_eq!(w.env.count(open).await, 0);

    assert!(say(&w.env, "peppol-reports", &["--resend", &before]).await.unwrap_err().contains("has had the reports"));
    assert!(say(&w.env, "peppol-reports", &["--resend", "1999-12"]).await.unwrap_err().contains("no report for"));
    assert_eq!(ask(&w.env, "peppol-reports", &["--resend", &last]).await, json!({ "queued": last }));
    assert_eq!(w.env.count(open).await, 1);
    // To where the setting says today, as nothing of it is there.
    let rows = ask(&w.env, "peppol-reports", &[]).await;
    assert!(rows[0]["receiver"] == "9925:be0848934496" && rows[0]["next_attempt"].is_string(), "{rows:#}");
    // One that waits for its next attempt goes now.
    exec(&w.env, "UPDATE jobs SET run_at = now() + interval '6 hours' WHERE done_at IS NULL").await;
    ask(&w.env, "peppol-reports", &["--resend", &last]).await;
    assert_eq!(w.env.count(open).await, 1);
    // While a worker records what became of it: the command waits for the job, and not with the report locked.
    let mut worker = st.db.begin().await.unwrap();
    let job = "SELECT pg_backend_pid() FROM jobs WHERE kind = 'peppol_report' AND done_at IS NULL FOR UPDATE";
    let pid: i32 = sqlx::query_scalar(job).fetch_one(&mut *worker).await.unwrap();
    let recorded = async {
        let waits = format!("SELECT count(*) FROM pg_stat_activity WHERE {pid} = ANY (pg_blocking_pids(pid))");
        while w.env.count(&waits).await == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let report = "SELECT 1 FROM peppol_reports WHERE sent_at IS NULL FOR UPDATE NOWAIT";
        sqlx::query(report).execute(&mut *worker).await.expect("the report is free");
        worker.commit().await.unwrap();
    };
    let resend = ["--resend", last.as_str()];
    tokio::join!(ask(&w.env, "peppol-reports", &resend), recorded);
    let audited = "SELECT count(*) FROM audit_log WHERE actor = 'operator' AND action = 'peppol_report.resend'";
    assert_eq!(w.env.count(audited).await, 3);
}

/// None of them reads all documents: they are for a database with millions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_commands_read_the_documents_by_their_indexes() {
    let w = need_db!(world("ops_indexes").await);
    exec(
        &w.env,
        "INSERT INTO clients (id, name) SELECT md5('c' || g)::uuid, 'Client ' || g FROM generate_series(1, 40) g",
    )
    .await;
    exec(&w.env, "INSERT INTO participants (id, client_id, scheme, value, name, status)
                  SELECT gen_random_uuid(), md5('c' || g)::uuid, '0235', '0235:10000' || g, 'n', 'registered' FROM generate_series(1, 40) g").await;
    exec(&w.env, "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, sender, receiver, doctype, process,
                                         request_sha256, payload, sbdh_instance_id, created_at, retain_until, peer_ap)
                  SELECT md5('d' || g)::uuid, md5('c' || (1 + g % 40))::uuid, CASE g % 3 WHEN 0 THEN 'inbound' ELSE 'outbound' END,
                         CASE g % 100 WHEN 1 THEN 'rejected' ELSE 'delivered' END, 'accepted', 'invoice', 'N-' || g, md5('u' || g)::uuid::text,
                         '0235:10000' || (1 + g % 40), '0192:' || g % 500, 'd', 'p',
                         '\\x00', '\\x00', md5('s' || g)::uuid::text, now() - g * interval '1 minute', now() + interval '7 years', 'POP000' || 100 + g % 9
                    FROM generate_series(1, 40000) g").await;
    exec(&w.env, "ANALYZE clients, participants, documents, jobs").await;
    // One session, which can be asked what it has read (so past PgBouncer).
    let (service, direct) = url_for("ops_indexes").unwrap();
    let one = sqlx::postgres::PgPoolOptions::new().max_connections(1);
    let db = one.connect(&direct.unwrap_or(service)).await.unwrap();
    let st = AppState::with_pool((*w.env.st.cfg).clone(), db.clone()).unwrap();
    let scans = async |table: &str| -> i64 {
        sqlx::query("SELECT pg_stat_force_next_flush()").execute(&db).await.unwrap();
        let scans = "SELECT seq_scan FROM pg_stat_user_tables WHERE relid = $1::regclass";
        sqlx::query_scalar(scans).bind(table).fetch_one(&db).await.unwrap()
    };
    let ids = "SELECT md5('d1')::uuid::text, md5('u1')::uuid::text, md5('c1')::uuid::text";
    let (document, uuid, client): (String, String, String) = sqlx::query_as(ids).fetch_one(&db).await.unwrap();
    let mut before = scans("documents").await;
    for command in [
        "status",
        "document-find N-1",
        "document-find N-3",
        "document-find nothing",
        "document-find 7d0f2f2e-0000-4000-8000-000000000000",
        "document-find 0235:100001",
        "document-find 0192:1",
        &format!("document-find {document}"),
        &format!("document-find {uuid}"),
        &format!("document-show {document}"),
        "document-retry --failed-since 2026-01-01",
        "document-retry --reports-unanswered",
        "mls-list",
        "mls-list POP000101",
        "client-list",
        &format!("client-show {client}"),
        "participant-list",
        "peppol-reports",
    ] {
        let mut words = command.split(' ').map(str::to_string);
        let (cmd, args) = (words.next().unwrap(), words.collect::<Vec<_>>());
        // (There is one connection: a command that asked for a second one while it reads would wait for ever.)
        let answer = ops::cli(&st, &cmd, &args, "operator");
        tokio::time::timeout(Duration::from_secs(60), answer)
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("{command}: {e}"));
        let now = scans("documents").await;
        assert_eq!(now, before, "{command} has read all documents");
        before = now;
    }
    // Nor all finished jobs: once for each document that goes again, and for a report that OpenPeppol has refused.
    // (Before PostgreSQL 18 no index of them serves a statement that does not name the kind.)
    exec(
        &w.env,
        "INSERT INTO jobs (kind, ref_id, max_attempts, done_at)
         SELECT (ARRAY['send', 'report', 'webhook'])[1 + g % 3], gen_random_uuid(), 9, now() FROM generate_series(1, 40000) g;
         UPDATE documents SET state = 'failed' WHERE id = md5('d1')::uuid;
         INSERT INTO peppol_reports (id, period, receiver)
         VALUES (md5('r')::uuid, to_char(now() - interval '1 month', 'YYYY-MM'), '9925:be');
         INSERT INTO peer_refusals (ref_id, transmission) VALUES (md5('r')::uuid, 'TransactionStatisticsReport')",
    )
    .await;
    exec(&w.env, "ANALYZE jobs").await;
    // Nor does a page of the API's list read all reports, for what it says of those that have failed.
    exec(
        &w.env,
        "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, xml)
         SELECT id, 0, 'S', 'tdd', id, '\\x00' FROM documents;
         UPDATE documents SET fta_state = 'failed' WHERE number LIKE '%2';
         ANALYZE documents, tdd_attempts",
    )
    .await;
    let page = concat!(
        "EXPLAIN SELECT ",
        fiscenvo_asp::view_columns!(),
        " FROM documents WHERE client_id = md5('c1')::uuid ORDER BY created_at DESC, id DESC LIMIT 200"
    );
    let plan = sqlx::query_scalar::<_, String>(page).fetch_all(&db).await.unwrap().join("\n");
    assert!(!plan.contains("Seq Scan"), "{plan}");
    let before = scans("jobs").await;
    let again = ops::cli(&st, "document-retry", &[document, "--json".into()], "operator").await.unwrap();
    assert!(again.contains("\"send\""), "{again}");
    assert_eq!(scans("jobs").await, before, "document-retry has read all jobs");
    peppol_reporting::schedule_in(&mut db.acquire().await.unwrap(), "9925:be").await.unwrap();
    assert_eq!(scans("jobs").await, before, "the reports of the month have read all jobs");
}
