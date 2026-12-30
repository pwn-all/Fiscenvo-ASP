//! Singapore's submission to IRAS (`asp::iras`) against a stand-in that answers as "Invoice Data Submission API 2.0"
//! documents it.
mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::fault::{Fault, Proxy};
use common::samples::SAMPLES;
use common::*;
use fiscenvo_asp::AppState;
use fiscenvo_asp::config::{Config, Service, Stage};
use fiscenvo_asp::fake_peer::FakePeer;
use fiscenvo_asp::ubl::Kind;
use peppol::cert::Credentials;
use peppol::mls::Code;
use peppol::sbdh;
use peppol::testpki::self_signed;
use reqwest::Method as M;
use serde_json::{Value, json};

#[derive(Default)]
struct Authority {
    /// The envelopes it has, by sender and transmission.
    kept: Vec<((String, String), String)>,
    /// What the next submissions run into.
    script: VecDeque<&'static str>,
    /// What it says of the documents it has, instead of an acknowledgement.
    status: Option<Value>,
    calls: Vec<&'static str>,
    /// It takes so many submissions a second, and loses every fifth answer.
    limit: Option<usize>,
    second: (i64, usize),
    turned_away: usize,
}

type Iras = Arc<Mutex<Authority>>;

fn answer(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
}

fn refusal(code: &str, description: &str) -> Response {
    answer(
        400,
        json!({ "message": "Failed", "success": false, "progress": "Rejected", "errorCode": code,
        "errors": [{ "id": code, "description": description }], "code": 400 }),
    )
}

async fn submit(State(a): State<Iras>, headers: HeaderMap, body: String) -> Response {
    let mut a = a.lock().unwrap();
    if let Some(limit) = a.limit {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        a.second = if a.second.0 == now { (now, a.second.1 + 1) } else { (now, 1) };
        if a.second.1 > limit {
            a.turned_away += 1;
            return (StatusCode::TOO_MANY_REQUESTS, [("Retry-After", "1")]).into_response();
        }
    }
    a.calls.push("submit");
    assert!(headers["keyid"] == "key" && headers["content-type"] == "application/xml;charset=utf-8");
    let lost = a.limit.is_some() && a.calls.len().is_multiple_of(5);
    let does = a.script.pop_front().unwrap_or(if lost { "lose" } else { "accept" });
    match does {
        "401" => return answer(401, json!({ "message": "Unauthorised" })),
        "503" => return answer(503, json!({})),
        "wait" | "wait long" => {
            let after = if does == "wait" { "900" } else { "86400" };
            return (StatusCode::TOO_MANY_REQUESTS, [("Retry-After", after)]).into_response();
        }
        "refuse" => return refusal("IRASC5-008", "[IRASC5-008]-An Invoice MUST have a UUID value (BT-SG-003)."),
        _ => {}
    }
    let (h, _) = sbdh::parse(&body).unwrap();
    let key = (h.sender.value, h.instance_id);
    if a.kept.iter().any(|(k, _)| *k == key) {
        return refusal("DUPLICATE_RECORD", "The Instance identifier and Sender identifier MUST NOT be identical");
    }
    a.kept.push((key, body));
    let id = format!("250108-s{:03}", a.kept.len());
    match does {
        // It has it, and the answer never arrives.
        "lose" => answer(504, json!({})),
        _ => answer(
            200,
            json!({ "message": "Acknowledged.", "success": true, "acknowledgementId": id,
                          "progress": "ProcessingQueue", "code": 200 }),
        ),
    }
}

async fn status(State(a): State<Iras>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mut a = a.lock().unwrap();
    a.calls.push("status");
    let key = (q["senderId"].clone(), q["transmissionId"].clone());
    if let Some(status) = &a.status {
        return answer(200, json!({ "success": true, "documents": [status] }));
    }
    match a.kept.iter().position(|(k, _)| *k == key) {
        Some(n) => answer(
            200,
            json!({ "success": true, "documents": [{ "status": "Processing", "acknowledgementId": format!("250108-s{:03}", n + 1) }] }),
        ),
        None => answer(404, json!({ "success": false, "errorCode": "NO_RECORD" })),
    }
}

/// The participant of an eDelivery partner.
const OUTSIDE: &str = "0195:SGUEN53012345F";

struct World {
    env: Env,
    c3: FakePeer,
    iras: Iras,
    key: String,
}

/// A Singaporean seller whose sales go to IRAS, and its buyer at another access point.
async fn world(schema: &str) -> Option<World> {
    let (cert, key) = self_signed("POP000333");
    let c3 = FakePeer::new(Credentials::from_pem(&cert, &key).unwrap(), None);
    let (l, url) = bind().await;
    serve(l, c3.clone().router());
    let iras = Iras::default();
    let (l, api) = bind().await;
    let routes = Router::new().route("/v1/submit", post(submit)).route("/v1/status", get(status));
    serve(l, routes.with_state(iras.clone()));
    let international = international().await;
    let env = setup_with(schema, |c| {
        international(c);
        c.country = "SG".into();
        c.specifications = fiscenvo_asp::spec::parse_list(["pint-sg"].into_iter()).unwrap();
        c.iras = Some(fiscenvo_asp::iras::Connection { api, key: "key".into() });
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        peers[buyer()] = json!({ "url": format!("{url}/as4"), "cert_pem": cert });
        std::fs::write(path, peers.to_string()).unwrap();
        // A partner outside Peppol; nothing is sent to it here.
        std::fs::write(format!("{path}.pem"), &cert).unwrap();
        let party = |name: &str| json!({ "value": name, "type": "t" });
        let partner = json!([{ "name": "blue", "url": "https://blue.example/msh", "cert_path": format!("{path}.pem"),
            "party": party("blue"), "own_party": party("us"), "participants": [OUTSIDE] }]);
        std::fs::write(format!("{path}.partners.json"), partner.to_string()).unwrap();
        c.edelivery =
            fiscenvo_asp::edelivery::load(&format!("{path}.partners.json"), Stage::Test, Service::All).unwrap();
    })
    .await?;
    let (_, key) = env.client("Lion", ALL).await;
    let body = json!({ "identifier": seller(), "name": "n", "tax_id": "M90367395P" });
    let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
    assert_eq!((code, v["country"].as_str(), v["tax_id"].as_str()), (201, Some("SG"), Some("M90367395P")), "{v}");
    sqlx::query("UPDATE participants SET status = 'registered'").execute(&env.st.db).await.unwrap();
    Some(World { env, c3, iras, key })
}

fn sample() -> &'static samples::Sample {
    SAMPLES.iter().find(|s| s.spec == "pint-sg").unwrap()
}

fn seller() -> &'static str {
    sample().seller.endpoint
}

fn buyer() -> &'static str {
    sample().buyer.endpoint
}

fn sale(n: u32) -> String {
    sample().document(Kind::Invoice, n).unwrap()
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

    fn next(&self, script: &[&'static str]) {
        self.iras.lock().unwrap().script.extend(script);
    }

    fn kept(&self) -> usize {
        self.iras.lock().unwrap().kept.len()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn iras_gets_the_envelope_the_receiver_signed_for() {
    let w = need_db!(world("iras_sale").await);
    let id = w.accepted(&sale(1)).await;
    let d = w.reaches(&id, "sent", "accepted").await;
    assert!(d["events"].to_string().contains("acknowledged by IRAS: 250108-s001"), "{d}");
    let (theirs, receivers) = (w.iras.lock().unwrap().kept[0].1.clone(), w.c3.received.lock().unwrap()[0].clone());
    assert_eq!(theirs, receivers);

    // The key is wrong, IRAS is down, the answer is lost: one submission, and its acknowledgement in the end.
    w.next(&["401", "503", "lose"]);
    let id = w.accepted(&sale(2)).await;
    let d = w.reaches(&id, "sent", "accepted").await;
    assert!(d["events"].to_string().contains("acknowledged by IRAS: 250108-s002"), "{d}");
    assert_eq!((w.kept(), w.iras.lock().unwrap().calls.last()), (2, Some(&"status")));

    // What IRAS refuses is with the buyer all the same.
    w.next(&["refuse"]);
    let id = w.accepted(&sale(3)).await;
    let d = w.reaches(&id, "sent", "rejected").await;
    assert!(d["events"].to_string().contains("IRASC5-008"), "{d}");
    let failure = &d["failure"];
    assert_eq!((&failure["code"], &failure["repair"]), (&json!("report_refused"), &Value::Null), "{failure}");
    assert!(failure["reasons"][0]["text"].as_str().unwrap().contains("IRASC5-008"), "{failure}");
    let (code, e) = w.env.call(&w.key, M::POST, &format!("/v1/documents/{id}/retry"), None).await;
    assert!(code == 409 && e["message"].as_str().unwrap().contains("corrected at IRAS itself"), "{code} {e}");

    // Its answer was lost, and then it gave the document up or refused it: nothing that a repeat could change.
    for (n, status, fta, says) in [
        (6, json!({ "status": "Aborted" }), "rejected", "ask IRAS's support before it is submitted again"),
        (
            11,
            json!({ "status": "Aborted", "acknowledgementId": "A-1" }),
            "accepted",
            "A-1; IRAS then aborted its processing",
        ),
        (12, json!({ "status": "Rejected", "errorCode": "E7", "errorDetail": "no UEN" }), "rejected", "[E7] no UEN"),
    ] {
        w.next(&["lose"]);
        w.iras.lock().unwrap().status = Some(status);
        let id = w.accepted(&sale(n)).await;
        let d = w.reaches(&id, "sent", fta).await;
        assert!(d["events"].to_string().contains(says), "{d}");
    }
    w.iras.lock().unwrap().status = None;

    // However long IRAS is away: the sale waits for it.
    w.next(&["503"; 60]);
    let id = w.accepted(&sale(4)).await;
    let d = w.reaches(&id, "sent", "accepted").await;
    assert!(!d["events"].to_string().contains("fta_failed"), "{d}");

    // Every receipt of the buyer's access point was lost, and its status message comes after the last attempt or before
    // it: IRAS still gets the sale, Peppol's statistics count it, and the buyer's next access point does not get it.
    let sent = "SELECT count(*) FROM transmissions WHERE direction = 'tx'";
    for (n, open) in [(9, false), (10, true)] {
        w.next(&["503"]);
        let id = w.accepted(&sale(n)).await;
        w.reaches(&id, "sent", "pending").await;
        let (kept, counted) = (w.kept(), w.env.count(sent).await);
        for lost in [
            "DELETE FROM jobs WHERE kind = 'iras' AND ref_id = $1::uuid",
            "DELETE FROM peer_acceptances WHERE ref_id = $1::uuid",
            "UPDATE documents SET state = 'failed', receipt = NULL, sent_at = NULL WHERE id = $1::uuid",
        ] {
            sqlx::query(lost).bind(&id).execute(&w.env.st.db).await.unwrap();
        }
        if open {
            sqlx::query("UPDATE jobs SET done_at = NULL WHERE kind = 'send' AND ref_id = $1::uuid")
                .bind(&id)
                .execute(&w.env.st.db)
                .await
                .unwrap();
        }
        let sbdh: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&w.env.st.db)
            .await
            .unwrap();
        let (h, xml) = mls_message("000333", &sbdh, Code::Accepted);
        assert_eq!(w.env.as4_send(&w.c3.creds, &h, &xml, &new_message_id()).await.0, 200);
        // It was sent there; the directory names another one now.
        sqlx::query("UPDATE documents SET peer_ap = 'POP000334' WHERE id = $1::uuid")
            .bind(&id)
            .execute(&w.env.st.db)
            .await
            .unwrap();
        let received = w.c3.received.lock().unwrap().len();
        let d = w.reaches(&id, "delivered", "accepted").await;
        assert_eq!((w.kept(), w.env.count(sent).await), (kept + 1, counted + 1));
        assert_eq!(w.c3.received.lock().unwrap().len(), received);
        assert_eq!(d["events"].to_string().contains("moved to another access point"), open, "{d}");
        // A receipt that comes after all counts nothing twice.
        for again in [
            "UPDATE documents SET peer_ap = 'POP000333' WHERE id = $1::uuid",
            "UPDATE jobs SET done_at = NULL, attempts = 0 WHERE kind = 'send' AND ref_id = $1::uuid",
        ] {
            sqlx::query(again).bind(&id).execute(&w.env.st.db).await.unwrap();
        }
        w.env
            .until("receipt", async || {
                w.env.count("SELECT count(*) FROM documents WHERE state = 'delivered' AND receipt IS NULL").await == 0
            })
            .await;
        assert_eq!((w.kept(), w.env.count(sent).await), (kept + 1, counted + 1));
    }

    // Sent by a worker without the connection: said, and repeated once there is one.
    let mut off = w.env.st.clone();
    off.cfg = Arc::new(Config { iras: None, ..(*off.cfg).clone() });
    let id = w.accepted(&sale(5)).await;
    fiscenvo_asp::jobs::run_due(&off).await.unwrap();
    let d = w.env.doc(&w.key, &id).await;
    assert!(d["fta_state"] == "failed" && d["events"].to_string().contains("IRAS_REPORTING is off"), "{d}");
    assert_eq!((&d["failure"]["code"], &d["failure"]["repair"]), (&json!("service_error"), &json!("operator")), "{d}");
    // Its client is not told that it is on its way, as long as there is none.
    let client = sqlx::query_scalar("SELECT client_id FROM documents LIMIT 1").fetch_one(&w.env.st.db).await.unwrap();
    let e = fiscenvo_asp::pipeline::retry_for(&off, client, id.parse().unwrap(), "key:1").await.unwrap_err();
    assert!(e.status == 409 && e.message.contains("your service provider"), "{e:?}");
    fiscenvo_asp::cli::command(&w.env.st, "document-retry", std::slice::from_ref(&id)).await.unwrap();
    w.reaches(&id, "sent", "accepted").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_trouble_on_the_line_to_iras_loses_or_doubles_a_sale() {
    const LIMIT: Duration = Duration::from_secs(1);
    let mut w = need_db!(world("iras_troubles").await);
    let mut cfg = (*w.env.st.cfg).clone();
    cfg.http_timeout = LIMIT;
    let connection = cfg.iras.as_mut().unwrap();
    let line = Proxy::to(&connection.api).await;
    connection.api = line.url();
    w.env.st = AppState::with_pool(cfg, w.env.st.db.clone()).unwrap();
    let mut ids = vec![];
    for (n, (what, trouble)) in fault::troubles(LIMIT).into_iter().enumerate() {
        line.set(trouble);
        ids.push(w.accepted(&sale(n as u32 + 1)).await);
        // The buyer has it: that does not wait for IRAS.
        w.reaches(ids.last().unwrap(), "sent", "pending").await;
        for _ in 0..2 {
            w.env.run_jobs().await;
        }
        for id in &ids {
            let d = w.env.doc(&w.key, id).await;
            assert_eq!(d["fta_state"], "pending", "IRAS {what}: {d}");
        }
    }
    line.set(Fault::None);
    for id in &ids {
        w.reaches(id, "sent", "accepted").await;
    }
    assert_eq!((w.kept(), w.c3.received.lock().unwrap().len()), (ids.len(), ids.len()));
}

/// Three workers, and an IRAS that takes a few requests a second and loses some answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_workers_at_once_and_a_busy_iras_make_one_record_of_each_sale() {
    const N: u32 = 40;
    let w = need_db!(world("iras_three").await);
    w.iras.lock().unwrap().limit = Some(5);
    for n in 1..=N {
        w.accepted(&sale(n)).await;
    }
    three_workers(&w.env, "iras_three", async || {
        w.env.count("SELECT count(*) FROM documents WHERE state = 'sent' AND fta_state = 'accepted'").await
            == i64::from(N)
    })
    .await;
    assert_eq!((w.kept(), w.c3.received.lock().unwrap().len()), (N as usize, N as usize));
    let a = w.iras.lock().unwrap();
    assert!(a.turned_away > 0 && a.calls.contains(&"status"), "{} {:?}", a.turned_away, a.calls);
}

/// The worker dies between IRAS's answer and its record of it, and another one takes over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_lost_after_the_answer_of_iras_reports_nothing_twice() {
    const SCHEMA: &str = "iras_lost_worker";
    let w = need_db!(world(SCHEMA).await);
    let id = w.accepted(&sale(1)).await;
    w.reaches(&id, "sent", "pending").await;
    let db = Proxy::start(vec![db_addr()]).await;
    db.set(Fault::StallAt(b"SET state = $2, fta_state = $3".to_vec()));
    let first =
        AppState::with_pool((*w.env.st.cfg).clone(), pool_through(SCHEMA, &db, &w.env.st.cfg.cluster).await).unwrap();
    let lost = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&first).await });
    db.stalled().await;
    db.set(Fault::Down);
    lost.abort();
    assert_eq!((w.kept(), w.env.doc(&w.key, &id).await["fta_state"].as_str()), (1, Some("pending")));
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 minute' WHERE locked_until IS NOT NULL")
        .execute(&w.env.st.db)
        .await
        .unwrap();
    let d = w.reaches(&id, "sent", "accepted").await;
    assert_eq!(d["events"].to_string().matches("acknowledged by IRAS").count(), 1, "{d}");
    assert_eq!((w.kept(), w.iras.lock().unwrap().calls.clone()), (1, vec!["submit", "submit", "status"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn iras_is_asked_again_when_it_says_so_and_after_an_hour_at_the_latest() {
    let w = need_db!(world("iras_wait").await);
    w.next(&["wait", "wait long"]);
    let id = w.accepted(&sale(1)).await;
    for (asked, seconds) in [(1, 900), (2, 3600)] {
        w.env.until("asked", async || w.iras.lock().unwrap().calls.len() == asked).await;
        let (attempts, after): (i32, f64) = sqlx::query_as(
            "SELECT attempts, extract(epoch FROM run_at - now())::float8 FROM jobs WHERE kind = 'iras' AND done_at IS NULL",
        )
        .fetch_one(&w.env.st.db)
        .await
        .unwrap();
        assert_eq!(attempts, asked as i32, "it counts as an attempt");
        assert!(after > f64::from(seconds) - 60.0 && after <= f64::from(seconds), "{after}");
    }
    // Another sale gets through: IRAS has asked for its time all the same.
    let other = w.accepted(&sale(2)).await;
    for _ in 0..3 {
        fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    }
    assert_eq!(w.env.doc(&w.key, &other).await["fta_state"], "accepted");
    let waits =
        "SELECT count(*) FROM jobs WHERE kind = 'iras' AND done_at IS NULL AND run_at > now() + interval '50 minutes'";
    assert_eq!(w.env.count(waits).await, 1);
    w.reaches(&id, "sent", "accepted").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn iras_gets_nothing_that_was_not_delivered_and_the_correction_of_what_was_refused() {
    let w = need_db!(world("iras_order").await);
    let nowhere = w.accepted(&sale(1).replace("SGUEN53012345D", "SGUEN53012345E")).await;
    let d = w.reaches(&nowhere, "failed", "pending").await;
    assert_eq!(d["failure"]["code"], "receiver_not_on_peppol", "{d}");
    assert!(w.iras.lock().unwrap().calls.is_empty());

    let first = w.accepted(&sale(2)).await;
    w.reaches(&first, "sent", "accepted").await;
    let sbdh_id = w.iras.lock().unwrap().kept[0].0.1.clone();
    let (h, xml) = mls_message("000333", &sbdh_id, Code::Rejected);
    assert_eq!(w.env.as4_send(&w.c3.creds, &h, &xml, &new_message_id()).await.0, 200);
    w.reaches(&first, "failed", "accepted").await;
    assert_eq!(w.env.count("SELECT count(*) FROM jobs WHERE kind = 'report_withdraw'").await, 0);
    // The same number and UUID: IRAS takes the last one.
    let second = w.accepted(&sale(2).replace("Street 1", "Street 2")).await;
    w.reaches(&second, "sent", "accepted").await;
    assert_eq!((w.kept(), w.env.doc(&w.key, &first).await["state"].as_str()), (2, Some("rejected")));

    // A sale of another UUID would be another one to IRAS, and one that is on its way there could arrive last.
    let third = w.accepted(&sale(4)).await;
    w.reaches(&third, "sent", "accepted").await;
    refuse(&w, &third).await;
    let uuid = w.env.doc(&w.key, &third).await["uuid"].as_str().unwrap().to_string();
    let other = sale(4).replace(&uuid, "9c5b94b1-35ad-49bb-b118-8e8fc24abf80");
    conflict(&w, &other, &format!("has to keep its UUID {uuid}")).await;
    let (code, v) = submit_as(&w, "?iras=false", &sale(4)).await;
    assert!(code == 409 && v.to_string().contains("submit it without iras=false"), "{code} {v}");
    // Also when the worker that sends it has stopped answering.
    sqlx::query("UPDATE jobs SET done_at = NULL, locked_until = now() - interval '1 minute' WHERE kind = 'iras' AND ref_id = $1::uuid")
        .bind(&third)
        .execute(&w.env.st.db)
        .await
        .unwrap();
    conflict(&w, &sale(4), "not recorded yet").await;
    // One that waits is not sent any more: its correction is.
    sqlx::query("UPDATE jobs SET locked_until = NULL WHERE kind = 'iras' AND done_at IS NULL")
        .execute(&w.env.st.db)
        .await
        .unwrap();
    let corrected = w.accepted(&sale(4)).await;
    w.reaches(&corrected, "sent", "accepted").await;
    assert_eq!(w.kept(), 4);

    // Refused by the buyer's access point after the attempts to reach IRAS ran out: the operator may still send it.
    let given_up = async |n: u32| {
        w.next(&["503"]);
        let id = w.accepted(&sale(n)).await;
        w.reaches(&id, "sent", "pending").await;
        sqlx::query("UPDATE jobs SET max_attempts = 1 WHERE kind = 'iras' AND ref_id = $1::uuid")
            .bind(&id)
            .execute(&w.env.st.db)
            .await
            .unwrap();
        let d = w.reaches(&id, "sent", "failed").await;
        assert_eq!((&d["failure"]["code"], &d["failure"]["repair"]), (&json!("report_not_delivered"), &json!("retry")));
        id
    };
    let late = given_up(5).await;
    refuse(&w, &late).await;
    let all = ["--failed-since", "2026-01-01", "--yes"].map(str::to_string);
    fiscenvo_asp::cli::command(&w.env.st, "document-retry", &all).await.unwrap();
    w.reaches(&late, "failed", "accepted").await;
    // Not refused: its client can have it sent again as well.
    let again = given_up(9).await;
    let (code, d) = w.env.call(&w.key, M::POST, &format!("/v1/documents/{again}/retry"), None).await;
    assert_eq!((code, &d["failure"]), (202, &Value::Null), "{d}");
    w.reaches(&again, "sent", "accepted").await;

    // The seller knows which sales IRAS wants.
    let (code, v) = submit_as(&w, "?iras=false", &sale(6)).await;
    assert_eq!(code, 202, "{v}");
    w.reaches(v["id"].as_str().unwrap(), "sent", "not_required").await;

    // IRAS wants another package for a sale outside Peppol.
    let outside = sale(8).replace("SGUEN53012345D", &OUTSIDE[5..]);
    let (code, v) = submit_as(&w, "", &outside).await;
    assert!(code == 403 && v.to_string().contains("submit it with iras=false"), "{code} {v}");
    let (code, v) = submit_as(&w, "?iras=false", &outside).await;
    assert_eq!(code, 202, "{v}");
    // Also as the correction of a sale that IRAS has: there it is corrected from the accounting system.
    sqlx::query("UPDATE jobs SET done_at = now() WHERE ref_id = $1::uuid")
        .bind(v["id"].as_str())
        .execute(&w.env.st.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE documents SET state = 'failed', mls_rejected = true, fta_state = 'accepted' WHERE id = $1::uuid",
    )
    .bind(v["id"].as_str())
    .execute(&w.env.st.db)
    .await
    .unwrap();
    let (code, v) = submit_as(&w, "?iras=false", &outside).await;
    assert_eq!(code, 202, "{v}");

    // Its data goes nowhere once it is not activated any more.
    w.next(&["503"]);
    let id = w.accepted(&sale(7)).await;
    w.env
        .until("waits", async || {
            w.env.count("SELECT count(*) FROM jobs WHERE kind = 'iras' AND done_at IS NULL AND attempts = 1").await == 1
        })
        .await;
    fiscenvo_asp::cli::command(&w.env.st, "participant-tax-id", &[participant(&w).await, "exempt".into()])
        .await
        .unwrap();
    let d = w.reaches(&id, "sent", "failed").await;
    assert!(d.to_string().contains("no longer for IRAS"), "{d}");
    assert_eq!(w.kept(), 6);

    // Nothing is due for an exempt seller.
    fiscenvo_asp::cli::command(&w.env.st, "participant-tax-id", &[participant(&w).await, "exempt".into()])
        .await
        .unwrap();
    let id = w.accepted(&sale(3)).await;
    w.reaches(&id, "sent", "not_required").await;
    assert_eq!(w.kept(), 6);
}

/// The buyer's access point refuses the document.
async fn refuse(w: &World, id: &str) {
    let sbdh: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(&w.env.st.db)
        .await
        .unwrap();
    let (h, xml) = mls_message("000333", &sbdh, Code::Rejected);
    assert_eq!(w.env.as4_send(&w.c3.creds, &h, &xml, &new_message_id()).await.0, 200);
}

async fn submit_as(w: &World, query: &str, xml: &str) -> (u16, Value) {
    let req = w.env.http.post(format!("{}/v1/documents{query}", w.env.api)).bearer_auth(&w.key);
    let res = req.header("Content-Type", "application/xml").body(xml.to_string()).send().await.unwrap();
    (res.status().as_u16(), res.json().await.unwrap())
}

async fn conflict(w: &World, xml: &str, why: &str) {
    let (code, v) = submit_as(w, "", xml).await;
    assert!(code == 409 && v.to_string().contains(why), "{code} {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_service_does_not_start_without_iras_while_sales_are_owed_to_it() {
    let w = need_db!(world("iras_start").await);
    let mut cfg = (*w.env.st.cfg).clone();
    cfg.database_url = url_for("iras_start").unwrap().0;
    cfg.validator_url = Some("http://127.0.0.1:9".into());
    let start = async |cfg: &Config| AppState::connect(cfg.clone(), Service::Worker).await.err();
    assert_eq!(start(&cfg).await, None);
    cfg.iras = None;
    assert!(start(&cfg).await.unwrap().contains("IRAS_REPORTING is not set"));
    sqlx::query("UPDATE participants SET tax_id = 'exempt'").execute(&w.env.st.db).await.unwrap();
    assert_eq!(start(&cfg).await, None);
}

async fn participant(w: &World) -> String {
    sqlx::query_scalar("SELECT id::text FROM participants").fetch_one(&w.env.st.db).await.unwrap()
}

/// What a company sold before it leaves still goes to its buyer and to IRAS, and only then does it leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_company_leaves_when_its_last_sales_have_gone_to_iras() {
    let w = need_db!(world("iras_leaves").await);
    w.c3.down.store(true, std::sync::atomic::Ordering::Relaxed);
    let id = w.accepted(&sale(1)).await;
    let of = format!("/v1/participants/{}", participant(&w).await);
    assert_eq!(w.env.call(&w.key, M::DELETE, &of, None).await.0, 202);
    let shown = async || {
        let v = w.env.get(&w.key, &of).await.1;
        (v["status"].as_str().unwrap().to_string(), v["status_detail"].as_str().unwrap_or("").to_string())
    };
    for _ in 0..3 {
        w.env.run_jobs().await;
    }
    assert_eq!(shown().await, ("deleting".into(), "its last sales still go to IRAS".into()));
    let (code, v) = w.env.submit(&w.key, &sale(2), None).await;
    assert!((400..500).contains(&code), "nothing new: {code} {v}");
    // The buyer has it, and IRAS is away.
    w.next(&["503"]);
    w.c3.down.store(false, std::sync::atomic::Ordering::Relaxed);
    w.reaches(&id, "sent", "pending").await;
    w.env.run_jobs().await;
    assert_eq!(shown().await.0, "deleting");
    w.reaches(&id, "sent", "accepted").await;
    w.env.until("it has left", async || shown().await.0 == "deleted").await;
    assert_eq!(w.kept(), 1);

    // One that never reached its buyer does not go there any more, as IRAS would not get it.
    let given_up = "UPDATE documents SET state = 'failed', receipt = NULL, fta_state = 'pending'";
    sqlx::query(given_up).execute(&w.env.st.db).await.unwrap();
    sqlx::query("DELETE FROM peer_acceptances").execute(&w.env.st.db).await.unwrap();
    let open = "SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL";
    let retry = async || {
        fiscenvo_asp::ops::cli(&w.env.st, "document-retry", std::slice::from_ref(&id), "operator").await.unwrap()
    };
    let said = retry().await;
    assert!(said.contains("its company in Singapore has left"), "{said}");
    assert_eq!(w.env.count(open).await, 0);
    // An operator who ends the connection finds it before, however long ago it failed (DEPLOYMENT.md, "To turn one off").
    let guide = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/DEPLOYMENT.md")).unwrap();
    let query = guide.split("**To turn one off**").nth(1).unwrap().split("```sql\n").nth(1).unwrap();
    let query = format!("SELECT count(*) FROM ({}) q", query.split(';').next().unwrap());
    // (And one that has arrived and whose report was given up.)
    for (state, fta, found) in [("sent", "failed", 1), ("sent", "accepted", 0), ("failed", "pending", 1)] {
        let now = format!("UPDATE documents SET state = '{state}', fta_state = '{fta}'");
        sqlx::query(sqlx::AssertSqlSafe(now)).execute(&w.env.st.db).await.unwrap();
        assert_eq!(w.env.count(&query).await, found, "{state} {fta}");
    }
    // Nor when the company is exempt now. It would as long as IRAS takes its sales from here.
    let exempt = "UPDATE participants SET status = 'delete_failed', tax_id = 'exempt'";
    sqlx::query(exempt).execute(&w.env.st.db).await.unwrap();
    let id = std::slice::from_ref(&id);
    let refused = fiscenvo_asp::cli::command(&w.env.st, "document-retry", id).await.unwrap_err();
    assert!(refused.contains("or is exempt now"), "{refused}");
    sqlx::query("UPDATE participants SET tax_id = 'M90367395P'").execute(&w.env.st.db).await.unwrap();
    retry().await;
    assert_eq!(w.env.count(open).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_singaporean_participant_says_whether_iras_wants_its_sales() {
    let mut env = need_db!(
        setup_with("iras_participants", |c| {
            c.country = "SG".into();
            c.specifications = fiscenvo_asp::spec::parse_list(["pint-sg"].into_iter()).unwrap();
            c.validator_url = Some("http://127.0.0.1:9".into());
        })
        .await
    );
    let (client, key) = env.client("Lion", ALL).await;
    for (tax_id, mentions) in [
        (json!(null), "tax_id is required: the participant's GST registration number"),
        (json!("M9 1"), "tax_id is the participant's GST"),
        (json!("M90367395P"), "not connected to IRAS"),
    ] {
        let body = json!({ "identifier": seller(), "name": "n", "tax_id": tax_id });
        let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
        assert!(code == 400 && v.to_string().contains(mentions), "{code} {v}");
    }
    let body = json!({ "identifier": seller(), "name": "n", "tax_id": "exempt" });
    assert_eq!(env.pcall(&key, M::POST, "/v1/participants", body).await.0, 201);
    // A worker without the connection leaves the submissions to those that have it.
    sqlx::query("INSERT INTO jobs (kind, ref_id, client_id, max_attempts) VALUES ('iras', gen_random_uuid(), $1, 1)")
        .bind(client)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert!(fiscenvo_asp::jobs::claim(&env.st, 9).await.unwrap().is_empty());
    let iras = Some(fiscenvo_asp::iras::Connection { api: String::new(), key: String::new() });
    env.st.cfg = Arc::new(fiscenvo_asp::config::Config { iras, ..(*env.st.cfg).clone() });
    assert_eq!(fiscenvo_asp::jobs::claim(&env.st, 9).await.unwrap().len(), 1);
}
