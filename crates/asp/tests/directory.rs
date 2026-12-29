//! The Peppol Directory hears which of our participants have a business card (`asp::directory`), over mutual TLS with the SMP
//! certificate: a stand-in for its indexer beside that of the SML (`sml`), and OpenSSL for the way in which the real servers
//! ask for the certificate. The card itself: discovery.rs. Requires DATABASE_URL_TEST (but for the last one).
mod common;
#[path = "common/dns.rs"]
mod dns;
#[allow(dead_code)]
mod sml;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::fault::{Fault, Proxy};
use common::*;
use fiscenvo_asp::config::Config;
use fiscenvo_asp::{AppState, cli, directory, jobs, ops, partitions, pipeline};
use peppol::sbdh::Id;
use peppol::testpki::TestCa;
use reqwest::Method as M;
use serde_json::{Value, json};
use sml::Server;

const IP: &str = "192.0.2.1";
const FLEMISH: &str = "0208:0404616494";

async fn command(env: &Env, name: &str, args: &[&str]) -> Result<(), String> {
    cli::command(&env.st, name, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).await
}

/// `server`'s SMP `id`, registered there, for participants of the UAE and Belgium.
async fn smp(server: &Server, schema: &str, id: &str) -> Option<(Env, String)> {
    let international = international().await;
    let env = server.env_with(schema, id, international).await?;
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    Some((env, key))
}

async fn claim(env: &Env, key: &str, claim: Value) -> String {
    let (code, p) = env.pcall(key, M::POST, "/v1/participants", claim).await;
    assert_eq!(code, 201, "{p}");
    p["id"].as_str().unwrap().to_string()
}

async fn status(env: &Env, key: &str, id: &str) -> String {
    env.get(key, &format!("/v1/participants/{id}")).await.1["status"].as_str().unwrap().to_string()
}

async fn registered(env: &Env, key: &str, id: &str) {
    command(env, "participant-verify", &[id]).await.unwrap();
    env.until("registered", async || status(env, key, id).await == "registered").await;
}

/// Runs jobs until none about the Directory is left.
async fn told(env: &Env) {
    let open = "SELECT count(*) FROM jobs WHERE kind = 'directory' AND done_at IS NULL";
    env.until("the Directory was told", async || env.count(open).await == 0).await;
}

/// What the Directory was told since the last look, without the scheme of the identifiers.
fn since(server: &Server) -> Vec<(String, String, String)> {
    let told = std::mem::take(&mut server.state.lock().unwrap().told);
    told.into_iter().map(|(smp, m, id)| (smp, m, id.replace("iso6523-actorid-upis::", ""))).collect()
}

fn says(smp: &str, method: &str, participant: &str) -> Vec<(String, String, String)> {
    vec![(smp.into(), method.into(), participant.into())]
}

/// The service with other settings: another node, or this one after a restart.
fn with(env: &Env, change: impl FnOnce(&mut Config)) -> AppState {
    let mut cfg = (*env.st.cfg).clone();
    change(&mut cfg);
    AppState::with_pool(cfg, env.st.db.clone()).unwrap()
}

/// What the Directory has to hear and nobody is about to tell it, as `status` names it: identifiers, and `entry` or
/// `deletion`.
async fn unheard(st: &AppState) -> Vec<(String, String)> {
    let all: Value = serde_json::from_str(&ops::status(st, true).await.unwrap().0).unwrap();
    let part = &all["participants"];
    let rows: Vec<&Value> = part["rows"].as_array().unwrap().iter().filter(|r| r["untold"].is_string()).collect();
    assert_eq!(
        part["says"].as_str().unwrap().contains("the Peppol Directory has to hear"),
        !rows.is_empty(),
        "{part:#}"
    );
    assert!(rows.is_empty() || part["needs_somebody"] == true, "{part:#}");
    let text = |v: &Value| v.as_str().unwrap().to_string();
    rows.iter().map(|r| (text(&r["identifier"]), text(&r["untold"]))).collect()
}

/// `untold` of each participant that `participant-list` shows.
async fn listed_as(env: &Env) -> Vec<(String, Value)> {
    let rows = ops::cli(&env.st, "participant-list", &["--json".into()], "operator").await.unwrap();
    let rows: Vec<Value> = serde_json::from_str(&rows).unwrap();
    rows.iter().map(|r| (r["identifier"].as_str().unwrap().into(), r["untold"].clone())).collect()
}

async fn sql(env: &Env, sql: &str) {
    let sql = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()));
    sql.execute(&env.st.db).await.unwrap();
}

/// Until a statement waits for a lock of the database connection `holder`.
async fn until_blocked_by(env: &Env, holder: i32) {
    let waits = format!("SELECT count(*) FROM pg_stat_activity WHERE {holder} = ANY (pg_blocking_pids(pid))");
    let waiting = async {
        while env.count(&waits).await == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), waiting).await.expect("nothing waits for the lock");
}

/// Has `st`, another node of `env`, run its jobs until none is open.
async fn worked_off(env: &Env, st: &AppState) {
    for _ in 0..200 {
        sql(env, "UPDATE jobs SET run_at = now() WHERE done_at IS NULL").await;
        jobs::run_due(st).await.unwrap();
        if env.count("SELECT count(*) FROM jobs WHERE done_at IS NULL").await == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("jobs are still open");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_directory_hears_of_who_agreed_to_it_once_registered_and_until_removed() {
    let server = Server::start().await;
    let (env, key) = need_db!(smp(&server, "dir_life", "old").await);
    let silent = claim(&env, &key, json!({ "identifier": BUYER, "name": "Oasis Retail" })).await;
    let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon Trading", "directory": true })).await;
    let shown = async |id: &str| env.get(&key, &format!("/v1/participants/{id}")).await.1["directory"].clone();
    assert_eq!((shown(&silent).await, shown(&id).await), (json!(false), json!(true)));
    let pending = op(&env, "participant-pending", &[]).await;
    let public: Vec<bool> = pending.lines().map(|l| l.contains("\tPeppol Directory\t")).collect();
    assert_eq!(public, [false, true], "the operator sees what a verification publishes: {pending}");
    registered(&env, &key, &silent).await;
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'directory'").await, 0);

    command(&env, "participant-verify", &[&id]).await.unwrap();
    env.run_jobs().await;
    assert_eq!((status(&env, &key, &id).await.as_str(), since(&server)), ("registered", vec![]), "the SML comes first");
    told(&env).await;
    assert_eq!(since(&server), says("old", "PUT", SELLER));

    // The operator changes it, and repeats it.
    for (on, method) in [("off", "DELETE"), ("on", "PUT"), ("on", "PUT")] {
        command(&env, "participant-directory", &[&id, on]).await.unwrap();
        assert_eq!(shown(&id).await, json!(on == "on"));
        told(&env).await;
        assert_eq!(since(&server), says("old", method, SELLER), "{on}");
    }
    let audited = "SELECT count(*) FROM audit_log WHERE action = 'participant.directory' AND actor = 'operator'
                     AND detail->>'identifier' = '0235:1001234567' AND target <> ''";
    assert_eq!(env.count(audited).await, 3);
    assert!(command(&env, "participant-directory", &[&id, "maybe"]).await.unwrap_err().contains("on or off"));
    assert!(command(&env, "participant-directory", &[&uuid::Uuid::nil().to_string(), "on"]).await.is_err());

    for id in [&silent, &id] {
        assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
        env.until("removed", async || status(&env, &key, id).await == "deleted").await;
    }
    told(&env).await;
    assert_eq!(since(&server), says("old", "DELETE", SELLER));
    assert!(server.state.lock().unwrap().listed.is_empty());
}

/// Belgium wants every end user in the Directory, Germany its public bodies; a national SMP does it itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_rules_of_a_country_decide_where_nothing_was_asked() {
    let server = Server::start().await;
    let (env, key) = need_db!(smp(&server, "dir_rules", "old").await);
    let ask = async |identifier: &str, country: &str, directory: Value| {
        let claim = json!({ "identifier": identifier, "name": "n", "country": country, "directory": directory });
        env.pcall(&key, M::POST, "/v1/participants", claim).await
    };
    for (identifier, country, listed) in [
        (FLEMISH, "BE", true),
        ("9925:BE0404616494", "BE", false),
        ("0204:991-1234512345-06", "DE", true),
        ("9930:DE811152493", "DE", false),
        (NO_SELLER, "NO", false),
    ] {
        let (code, p) = ask(identifier, country, Value::Null).await;
        assert_eq!((code, &p["directory"]), (201, &json!(listed)), "{p}");
    }
    let (code, p) = ask("0208:0886776275", "be", json!(false)).await;
    assert_eq!(code, 400, "{p}");
    assert!(p["message"].as_str().unwrap().contains("BE wants 0208:0886776275 in the Peppol Directory"), "{p}");
    let (code, p) = ask("0245:2020317068", "SK", json!(true)).await;
    assert_eq!(code, 400, "{p}");
    assert!(p["message"].as_str().unwrap().contains("published by its country's SMP"), "{p}");
    let (code, p) = ask("0245:2020317068", "SK", Value::Null).await;
    assert_eq!((code, &p["directory"]), (201, &json!(false)), "{p}");
    let national = command(&env, "participant-directory", &[p["id"].as_str().unwrap(), "on"]).await.unwrap_err();
    assert!(national.contains("published by its country's SMP"), "{national}");
    assert_eq!(env.count("SELECT count(*) FROM participants WHERE directory").await, 2);

    // The operator decides all the same, before the registration too.
    let flemish = "SELECT id::text FROM participants WHERE value = '0208:0404616494'";
    let flemish: String = sqlx::query_scalar(flemish).fetch_one(&env.st.db).await.unwrap();
    command(&env, "participant-directory", &[&flemish, "off"]).await.unwrap();
    registered(&env, &key, &flemish).await;
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'directory'").await, 0);

    // A partner asks for its client in the same way; in the sandbox nothing leaves.
    let (_, partner) = env.partner("ERP", false).await;
    let (_, c) = env.pcall(&partner, M::POST, "/v1/partner/clients", json!({ "name": "Dupont" })).await;
    let of_client = format!("/v1/partner/clients/{}/participants", c["id"].as_str().unwrap());
    let body = json!({ "identifier": NO_SELLER, "name": "n", "country": "NO", "directory": true });
    let (code, p) = env.pcall(&partner, M::POST, &of_client, body).await;
    assert_eq!((code, &p["directory"], &p["status"]), (201, &json!(true), &json!("registered")), "{p}");
    assert_eq!(env.get(&partner, &of_client).await.1["items"][0]["directory"], true);
    let sandbox = command(&env, "participant-directory", &[p["id"].as_str().unwrap(), "on"]).await.unwrap_err();
    assert!(sandbox.contains("outside the sandbox"), "{sandbox}");
    env.run_jobs().await;
    assert_eq!((since(&server), env.count("SELECT count(*) FROM jobs WHERE kind = 'directory'").await), (vec![], 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_trouble_with_the_directory_touches_a_registration() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let international = international().await;
    let env = need_db!(
        server
            .env_with("dir_trouble", "old", |c| {
                international(c);
                c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
                c.http_timeout = Duration::from_secs(1);
            })
            .await
    );
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    let id = claim(&env, &key, json!({ "identifier": FLEMISH, "name": "Dupont", "country": "BE" })).await;
    registered(&env, &key, &id).await;
    let before = env.get(&key, &format!("/v1/participants/{id}")).await.1;
    let job = async || -> (i32, Option<String>, bool) {
        sqlx::query_as("SELECT attempts, last_error, done_at IS NOT NULL FROM jobs WHERE kind = 'directory' ORDER BY id DESC LIMIT 1")
            .fetch_one(&env.st.db)
            .await
            .unwrap()
    };
    let mut attempts = 0;
    let mut fails = async |what: &str, why: &str| {
        env.run_jobs().await;
        attempts += 1;
        let (n, error, done) = job().await;
        assert!(n == attempts && !done && error.as_deref().is_some_and(|e| e.contains(why)), "{what}: {n} {error:?}");
        assert_eq!(env.get(&key, &format!("/v1/participants/{id}")).await.1, before, "{what}");
    };
    for (what, fault, why) in [
        ("refuses connections", Fault::Down, "Peppol Directory: "),
        ("never answers", Fault::Hang, "no answer in time"),
        ("speaks no TLS", fault::http("200 OK", "text/html", "<html/>"), "Peppol Directory: TLS: "),
    ] {
        line.set(fault);
        fails(what, why).await;
    }
    line.set(Fault::None);
    for (code, page) in [(500, "index is locked"), (403, ""), (302, ""), (200, "<html>maintenance</html>")] {
        server.state.lock().unwrap().indexer_says = Some((code, page));
        fails(page, &format!("Peppol Directory: answered {code}: {page}")).await;
    }
    // Repeated by the operator it goes now, with all its attempts, not when the next one was due: in half an hour.
    command(&env, "participant-directory", &[&id, "on"]).await.unwrap();
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(job().await.0, 1);
    // Its attempts are used up: the operator hears of it from `status` and has it repeated (docs/OPERATIONS.md).
    sqlx::query("UPDATE jobs SET attempts = max_attempts - 1 WHERE kind = 'directory'")
        .execute(&env.st.db)
        .await
        .unwrap();
    env.run_jobs().await;
    assert!(job().await.2);
    assert_eq!(env.get(&key, &format!("/v1/participants/{id}")).await.1, before);
    server.state.lock().unwrap().indexer_says = None;
    assert_eq!(unheard(&env.st).await, [(FLEMISH.into(), "entry".into())]);
    let status = ops::status(&env.st, false).await.unwrap().0;
    let why = "the Peppol Directory has not taken its entry: answered 200: <html>maintenance</html>";
    assert!(status.contains(why), "{status}");
    for (args, goes) in [(&[][..], true), (&[], false), (&["--all"], true)] {
        command(&env, "directory-retry", args).await.unwrap();
        told(&env).await;
        assert_eq!(since(&server), if goes { says("old", "PUT", FLEMISH) } else { vec![] }, "{args:?}");
        assert!(unheard(&env.st).await.is_empty());
    }
    assert!(command(&env, "directory-retry", &["all"]).await.is_err());

    // Turned off, or without the SML, nobody is told, and no job is left behind. What it still has is not forgotten.
    for off in [|c: &mut Config| c.directory_api_url = None, |c: &mut Config| c.sml_smp_id = None] {
        let st = with(&env, off);
        command(&env, "participant-directory", &[&id, "on"]).await.unwrap();
        told(&env).await;
        assert_eq!(since(&server), says("old", "PUT", FLEMISH));
        command(&env, "participant-directory", &[&id, "off"]).await.unwrap();
        jobs::run_due(&st).await.unwrap();
        assert_eq!((job().await.2, since(&server)), (true, vec![]));
        for st in [&st, &env.st] {
            assert_eq!(unheard(st).await, [(FLEMISH.into(), "deletion".into())]);
        }
        let refused = cli::command(&st, "directory-retry", &[]).await.unwrap_err();
        assert!(refused.contains("DIRECTORY_API_URL"), "{refused}");
        command(&env, "directory-retry", &[]).await.unwrap();
        told(&env).await;
        assert_eq!(since(&server), says("old", "DELETE", FLEMISH));
        assert!(unheard(&env.st).await.is_empty());
    }
}

/// What it has to hear follows from the participant and not from a job: that one is given up after three days, and out
/// of the queue a week later; it is ended for a rollback, runs where the Directory is off, or was never there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_directory_has_not_heard_is_told_however_long_ago_that_was() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let front = |c: &mut Config| c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
    let env = need_db!(server.env_with("dir_unheard", "old", front).await);
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    let off = with(&env, |c| c.directory_api_url = None);
    let claimed = async || {
        let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
        registered(&env, &key, &id).await;
        id
    };
    let entered = async || {
        let id = claimed().await;
        told(&env).await;
        assert_eq!(since(&server), says("old", "PUT", SELLER));
        id
    };
    let removed = async |id: &str| {
        assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
        env.until("removed", async || status(&env, &key, id).await == "deleted").await;
    };
    let last_attempt = "UPDATE jobs SET attempts = max_attempts - 1 WHERE kind = 'directory' AND done_at IS NULL";
    for way in ["given up", "ended for a rollback", "turned off", "a node of 2.0.1", "no answer to the entry"] {
        // (The Directory takes that one, and nobody here hears of it.)
        let unheard_of = way == "no answer to the entry";
        server.state.lock().unwrap().indexer_unheard = unheard_of;
        let id = if unheard_of { claimed().await } else { entered().await };
        if unheard_of {
            jobs::run_due(&env.st).await.unwrap();
            assert_eq!(since(&server), says("old", "PUT", SELLER));
            server.state.lock().unwrap().indexer_unheard = false;
        }
        line.set(Fault::Down);
        match way {
            "given up" => {
                removed(&id).await;
                sql(&env, last_attempt).await;
                told(&env).await;
                assert_eq!(unheard(&env.st).await, [(SELLER.into(), "deletion".into())]);
                sql(&env, "UPDATE jobs SET done_at = done_at - interval '8 days' WHERE done_at IS NOT NULL").await;
                partitions::move_finished_jobs(&env.st.db).await.unwrap();
                assert_eq!(env.count("SELECT count(*) FROM jobs").await, 0);
            }
            "ended for a rollback" => {
                removed(&id).await;
                let end = "UPDATE jobs SET done_at = now() WHERE kind IN ('delay', 'directory') AND done_at IS NULL";
                let guide = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/DEPLOYMENT.md"));
                assert!(guide.unwrap().split_whitespace().collect::<Vec<_>>().join(" ").contains(end));
                sql(&env, end).await;
            }
            "turned off" => {
                assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
                worked_off(&env, &off).await;
            }
            // Its API and its worker: what becomes of the row, and nothing else.
            "a node of 2.0.1" => {
                sql(&env, &format!("UPDATE participants SET status = 'deleted', updated_at = now() WHERE id = '{id}'"))
                    .await;
            }
            _ => {
                removed(&id).await;
                sql(&env, last_attempt).await;
                told(&env).await;
            }
        }
        line.set(Fault::None);
        assert_eq!((status(&env, &key, &id).await.as_str(), since(&server)), ("deleted", vec![]), "{way}");
        assert!(!server.state.lock().unwrap().listed.is_empty(), "{way}: its name is still public");
        assert_eq!(unheard(&env.st).await, [(SELLER.into(), "deletion".into())], "{way}");
        assert_eq!(listed_as(&env).await, [(SELLER.into(), json!("deletion"))], "{way}");
        command(&env, "directory-retry", &[]).await.unwrap();
        told(&env).await;
        assert_eq!(since(&server), says("old", "DELETE", SELLER), "{way}");
        assert_eq!((unheard(&env.st).await, listed_as(&env).await), (vec![], vec![]), "{way}");
        assert!(server.state.lock().unwrap().listed.is_empty(), "{way}");
    }

    // The API of 2.0.1 and a worker of this release, which takes the participant out of the SML: by itself.
    let id = entered().await;
    sql(&env, &format!("UPDATE participants SET status = 'deleting', updated_at = now() WHERE id = '{id}'")).await;
    pipeline::enqueue(&env.st, pipeline::JOB_SMP_DELETE, id.parse().unwrap(), 0).await.unwrap();
    env.until("removed", async || status(&env, &key, &id).await == "deleted").await;
    told(&env).await;
    assert_eq!(since(&server), says("old", "DELETE", SELLER));

    // An entry of which the worker of 2.0.1 knew nothing. With the Directory off nobody misses it; and one that it
    // never had is nothing to delete.
    for forgotten in [false, true] {
        let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
        sql(&env, &format!("UPDATE participants SET status = 'registered' WHERE id = '{id}'")).await;
        assert_eq!(unheard(&off).await, []);
        assert_eq!(unheard(&env.st).await, [(SELLER.into(), "entry".into())]);
        assert_eq!(listed_as(&env).await, [(SELLER.into(), json!("entry"))]);
        if !forgotten {
            command(&env, "directory-retry", &[]).await.unwrap();
            told(&env).await;
            assert_eq!((since(&server), unheard(&env.st).await), (says("old", "PUT", SELLER), vec![]));
        }
        removed(&id).await;
        told(&env).await;
        assert_eq!(since(&server), if forgotten { vec![] } else { says("old", "DELETE", SELLER) });
        assert_eq!(unheard(&env.st).await, []);
    }
}

/// The Directory has made the entry, and the worker does not live to write that down. Before another one takes the job
/// over the company leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_entry_of_which_only_a_dead_worker_knew_goes_with_its_participant() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let env = need_db!(
        server
            .env_with("dir_dies", "old", |c| {
                c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
                c.http_timeout = Duration::from_secs(20);
            })
            .await
    );
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
    registered(&env, &key, &id).await;
    line.set(Fault::StallAt(vec![22, 3, 1])); // the start of a TLS handshake
    let st = env.st.clone();
    let worker = tokio::spawn(async move { jobs::run_due(&st).await.unwrap() });
    line.stalled().await;
    // It dies with the answer in its hand: held up where it would write it down.
    let mut held = env.st.db.begin().await.unwrap();
    let hold = "SELECT pg_backend_pid() FROM participants WHERE id = $1::uuid FOR UPDATE";
    let holder: i32 = sqlx::query_scalar(hold).bind(&id).fetch_one(&mut *held).await.unwrap();
    line.set(Fault::None);
    until_blocked_by(&env, holder).await;
    assert_eq!(since(&server), says("old", "PUT", SELLER));
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    held.rollback().await.unwrap();

    assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
    env.until("removed", async || status(&env, &key, &id).await == "deleted").await;
    assert_eq!(listed_as(&env).await, [(SELLER.into(), json!("deletion"))]);
    let lapsed = "UPDATE jobs SET locked_until = now() - interval '1 s' WHERE kind = 'directory' AND done_at IS NULL";
    sql(&env, lapsed).await;
    told(&env).await;
    assert_eq!((since(&server), unheard(&env.st).await), (says("old", "DELETE", SELLER), vec![]));
    assert!(server.state.lock().unwrap().listed.is_empty());
}

/// A Directory that does not know our certificate has nothing of ours, so nobody has to see to it that it is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_directory_has_refused_is_not_asked_back() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let front = |c: &mut Config| c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
    let env = need_db!(server.env_with("dir_refused", "old", front).await);
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    for (fault, says) in [(Fault::None, Some((403, ""))), (Fault::Down, None)] {
        line.set(fault);
        server.state.lock().unwrap().indexer_says = says;
        let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
        registered(&env, &key, &id).await;
        env.run_jobs().await;
        assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'directory' AND last_error IS NOT NULL").await, 1);
        assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
        env.until("removed", async || status(&env, &key, &id).await == "deleted").await;
        told(&env).await;
        assert_eq!((unheard(&env.st).await, listed_as(&env).await), (vec![], vec![]));
        sql(&env, "DELETE FROM jobs").await;
    }
}

/// The deletion waits for days, the company does not: it is somebody else's customer by then, and in the Directory for
/// them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_that_comes_late_does_not_take_out_the_entry_of_the_next_provider() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let front = |c: &mut Config| c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
    let old = need_db!(server.env_with("dir_late", "old", front).await);
    let (new, b) = smp(&server, "dir_late_new", "new").await.unwrap();
    command(&old, "sml-smp-register", &[IP]).await.unwrap();
    let a = old.client("Company", ALL).await.1;
    let body = json!({ "identifier": SELLER, "name": "Falcon", "directory": true });
    let id = claim(&old, &a, body.clone()).await;
    registered(&old, &a, &id).await;
    told(&old).await;
    line.set(Fault::Down);
    assert_eq!(old.call(&a, M::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
    old.until("removed", async || status(&old, &a, &id).await == "deleted").await;
    let there = claim(&new, &b, body).await;
    registered(&new, &b, &there).await;
    told(&new).await;
    assert_eq!(since(&server), [says("old", "PUT", SELLER), says("new", "PUT", SELLER)].concat());

    line.set(Fault::None);
    // (A node whose resolver has not looked it up before.)
    let late = with(&old, |_| ());
    worked_off(&old, &late).await;
    assert_eq!((since(&server), unheard(&old.st).await), (vec![], vec![]));
    let listed = server.state.lock().unwrap().listed.clone();
    assert_eq!(listed.into_values().collect::<Vec<_>>(), ["new"]);
}

/// The Directory knows us by the certificate of our SMP, and by no other.
#[tokio::test]
async fn an_smp_that_the_directory_does_not_know_is_told_so() {
    let server = Server::start().await;
    let env = need_db!(server.env("dir_stranger", "unknown").await);
    let p = Id::participant(SELLER);
    assert_eq!(directory::tell(&env.st, &p, true).await, Err((false, "answered 403: ".into())));
    let mut cfg = (*env.st.cfg).clone();
    cfg.sml_test_ca_pem = Some(TestCa::new("Another CA").pem);
    let st = AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    let (perhaps, e) = directory::tell(&st, &p, true).await.unwrap_err();
    assert!(!perhaps && e.contains("TLS: Certificate is untrusted"), "a server that is not the Directory's: {e}");
    assert!(server.state.lock().unwrap().told.is_empty());
}

/// The switch is turned while a worker tells the Directory the opposite: its job is open, so that no other is queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_changes_while_the_directory_is_told_is_told_as_well() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let env = need_db!(
        server
            .env_with("dir_change", "old", |c| {
                c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
                c.http_timeout = Duration::from_secs(20);
            })
            .await
    );
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
    registered(&env, &key, &id).await;
    line.set(Fault::StallAt(vec![22, 3, 1])); // the start of a TLS handshake
    let st = env.st.clone();
    let worker = tokio::spawn(async move { jobs::run_due(&st).await.unwrap() });
    line.stalled().await;
    command(&env, "participant-directory", &[&id, "off"]).await.unwrap();
    line.set(Fault::None);
    worker.await.unwrap();
    assert_eq!(since(&server), says("old", "PUT", SELLER));
    told(&env).await;
    assert_eq!(since(&server), says("old", "DELETE", SELLER));
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'directory'").await, 1);

    // The same in the moment in which the job looks whether anything has changed: it waits for one not complete yet.
    command(&env, "participant-directory", &[&id, "on"]).await.unwrap();
    line.set(Fault::StallAt(vec![22, 3, 1]));
    let st = env.st.clone();
    let worker = tokio::spawn(async move { jobs::run_due(&st).await.unwrap() });
    line.stalled().await;
    let mut change = env.st.db.begin().await.unwrap();
    let off = "UPDATE participants SET directory = false WHERE id = $1::uuid RETURNING pg_backend_pid()";
    let changing: i32 = sqlx::query_scalar(off).bind(&id).fetch_one(&mut *change).await.unwrap();
    line.set(Fault::None);
    until_blocked_by(&env, changing).await;
    change.commit().await.unwrap();
    worker.await.unwrap();
    told(&env).await;
    assert_eq!(since(&server), [says("old", "PUT", SELLER), says("old", "DELETE", SELLER)].concat());

    // Removed while the Directory is away, and claimed anew: it must not hear of the removal last.
    command(&env, "participant-directory", &[&id, "on"]).await.unwrap();
    told(&env).await;
    since(&server);
    line.set(Fault::Down);
    assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
    env.until("removed", async || status(&env, &key, &id).await == "deleted").await;
    let again = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
    registered(&env, &key, &again).await;
    line.set(Fault::None);
    told(&env).await;
    // (Once, or by the jobs of both claims at the same time.)
    let heard = since(&server);
    assert!(!heard.is_empty() && heard.iter().all(|h| [h.clone()] == *says("old", "PUT", SELLER)), "{heard:?}");
    assert!(unheard(&env.st).await.is_empty());
}

/// The old SMP takes a participant out, then the new one puts it in (Peppol Directory 1.1.1, §6.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_participant_that_moves_is_taken_out_by_one_smp_and_put_in_by_the_other() {
    let server = Server::start().await;
    let (old, a) = need_db!(smp(&server, "dir_from", "old").await);
    let (new, b) = smp(&server, "dir_to", "new").await.unwrap();
    let body = json!({ "identifier": FLEMISH, "name": "Dupont", "country": "BE" });
    let (from, to) = (claim(&old, &a, body.clone()).await, claim(&new, &b, body).await);
    registered(&old, &a, &from).await;
    told(&old).await;
    assert_eq!(since(&server), says("old", "PUT", FLEMISH));
    // It is told again, and no worker has got to that yet.
    command(&old, "participant-directory", &[&from, "on"]).await.unwrap();
    command(&old, "participant-migrate-out", &[&from]).await.unwrap();
    assert_eq!(since(&server), says("old", "DELETE", FLEMISH), "before the key is handed over");
    let open = "SELECT count(*) FROM jobs WHERE kind = 'directory' AND done_at IS NULL";
    assert_eq!((old.count(open).await, unheard(&old.st).await), (0, vec![]), "and never again");
    let (_, p) = old.get(&a, &format!("/v1/participants/{from}")).await;
    assert_eq!((&p["status"], &p["directory"]), (&json!("registered"), &json!(false)), "{p}");

    let file = std::env::temp_dir().join(format!("dir-{}", uuid::Uuid::new_v4()));
    std::fs::write(&file, &server.state.lock().unwrap().keys[FLEMISH]).unwrap();
    let moved = command(&new, "participant-migrate-in", &[&to, file.to_str().unwrap()]).await;
    std::fs::remove_file(&file).unwrap();
    moved.unwrap();
    told(&new).await;
    assert_eq!(since(&server), says("new", "PUT", FLEMISH));
    let fresh = AppState::with_pool((*old.st.cfg).clone(), old.st.db.clone()).unwrap();
    let finish = [from, "https://new.example".into()];
    cli::command(&fresh, "participant-migrate-finish", &finish).await.unwrap();
    old.run_jobs().await;
    assert_eq!((since(&server), unheard(&old.st).await), (vec![], vec![]));
    assert_eq!(server.state.lock().unwrap().listed.len(), 1);
}

/// The key comes only once the old entry is gone: a deletion that came after the new one would take that out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_is_prepared_only_when_the_directory_has_deleted_the_entry() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let front = |c: &mut Config| c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
    let env = need_db!(server.env_with("dir_move", "old", front).await);
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
    registered(&env, &key, &id).await;
    let out = async || command(&env, "participant-migrate-out", &[&id]).await;
    let off = with(&env, |c| c.directory_api_url = None);
    let out_with_it_off =
        async |id: &String| cli::command(&off, "participant-migrate-out", std::slice::from_ref(id)).await;
    let prepared = || server.state.lock().unwrap().keys.contains_key(SELLER);
    let shown = async || env.get(&key, &format!("/v1/participants/{id}")).await.1;
    let before = shown().await;

    // A worker is telling it at that moment: it could be heard after us.
    line.set(Fault::StallAt(vec![22, 3, 1])); // the start of a TLS handshake
    let st = env.st.clone();
    let worker = tokio::spawn(async move { jobs::run_due(&st).await.unwrap() });
    line.stalled().await;
    for refused in [out().await, out_with_it_off(&id).await] {
        let refused = refused.unwrap_err();
        assert!(refused.contains("at this moment"), "{refused}");
    }
    line.set(Fault::None);
    worker.await.unwrap();
    assert_eq!((since(&server), prepared()), (says("old", "PUT", SELLER), false));

    // The Directory is away or refuses: nothing has changed, and it is repeated later. After an error of its own nobody
    // knows whether it has deleted the entry.
    let entry = [(SELLER.to_string(), "entry".to_string())];
    for (fault, says, unknown) in [
        (Fault::Down, None, &[][..]),
        (Fault::None, Some((403, "")), &[]),
        (Fault::None, Some((500, "index is locked")), &entry),
    ] {
        line.set(fault);
        server.state.lock().unwrap().indexer_says = says;
        let refused = out().await.unwrap_err();
        assert!(refused.contains("Peppol Directory") && refused.contains("again"), "{refused}");
        assert_eq!((prepared(), shown().await), (false, before.clone()));
        assert_eq!(unheard(&env.st).await, unknown, "{refused}");
    }
    line.set(Fault::None);
    server.state.lock().unwrap().indexer_says = None;
    let file = std::env::temp_dir().join(format!("dir-{}", uuid::Uuid::new_v4()));
    std::fs::write(&file, "no key").unwrap();
    let refused = command(&env, "participant-migrate-out", &[&id, file.to_str().unwrap()]).await.unwrap_err();
    std::fs::remove_file(&file).unwrap();
    assert!(refused.contains("invalid SML migration key"), "{refused}");
    assert_eq!(since(&server), [], "nothing is deleted for a key that is none");

    // The SML refuses after the Directory has deleted the entry: that is known, and mended by the command that it
    // names.
    server.state.lock().unwrap().next = Some(sml::Failure::Internal);
    let refused = out().await.unwrap_err();
    assert!(refused.contains("InternalErrorFault") && refused.contains("directory-retry"), "{refused}");
    assert_eq!((since(&server), prepared()), (says("old", "DELETE", SELLER), false));
    assert_eq!(unheard(&env.st).await, entry);
    command(&env, "directory-retry", &[]).await.unwrap();
    told(&env).await;
    assert_eq!((since(&server), shown().await), (says("old", "PUT", SELLER), before));

    // With the Directory off nobody can have the entry deleted: it would stay for ever if the next provider makes none.
    let refused = out_with_it_off(&id).await.unwrap_err();
    assert!(refused.contains("DIRECTORY_API_URL") && refused.contains("6.4"), "{refused}");
    assert_eq!((since(&server), prepared(), unheard(&off).await), (vec![], false, vec![]));
    out().await.unwrap();
    assert_eq!((since(&server), prepared()), (says("old", "DELETE", SELLER), true));
    // (As a node of 2.0.1 would have prepared it, which knows nothing of the Directory. That is not forgotten.)
    sql(&env, "UPDATE participants SET in_directory = true").await;
    server.zone.lock().unwrap().insert(dns::bdxl(SELLER), "https://new.example".into());
    let finish = [id, "https://new.example".into()];
    cli::command(&with(&env, |_| ()), "participant-migrate-finish", &finish).await.unwrap();
    assert_eq!(unheard(&env.st).await, [(SELLER.into(), "deletion".into())]);

    // Who was never in it is not taken out of it, and moves whether it is on or not.
    for (n, silent) in [BUYER, "0235:1008880001"].into_iter().enumerate() {
        let silent = claim(&env, &key, json!({ "identifier": silent, "name": "Oasis" })).await;
        registered(&env, &key, &silent).await;
        match n {
            0 => command(&env, "participant-migrate-out", &[&silent]).await.unwrap(),
            _ => out_with_it_off(&silent).await.unwrap(),
        }
    }
    assert_eq!((since(&server), server.state.lock().unwrap().keys.len()), (vec![], 3));
}

/// The deletion of an earlier claim on the same identifier still waits when the company moves on: that one would take
/// out the new entry as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_leaves_nothing_to_tell_about_an_earlier_claim_either() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let front = |c: &mut Config| c.directory_api_url = c.directory_api_url.as_deref().map(|url| line.front(url));
    let env = need_db!(server.env_with("dir_claims", "old", front).await);
    command(&env, "sml-smp-register", &[IP]).await.unwrap();
    let key = env.client("Company", ALL).await.1;
    let entered = async || {
        let id = claim(&env, &key, json!({ "identifier": SELLER, "name": "Falcon", "directory": true })).await;
        registered(&env, &key, &id).await;
        id
    };
    let first = entered().await;
    told(&env).await;
    line.set(Fault::Down);
    assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{first}"), None).await.0, 202);
    env.until("removed", async || status(&env, &key, &first).await == "deleted").await;
    let second = entered().await;
    line.set(Fault::None);
    since(&server);
    let open = "SELECT count(*) FROM jobs WHERE kind = 'directory' AND done_at IS NULL";
    assert_eq!(env.count(open).await, 2);
    let off = with(&env, |c| c.directory_api_url = None);
    let refused = cli::command(&off, "participant-migrate-out", std::slice::from_ref(&second)).await.unwrap_err();
    assert!(refused.contains("DIRECTORY_API_URL"), "{refused}");
    command(&env, "participant-migrate-out", &[&second]).await.unwrap();
    assert_eq!((since(&server), env.count(open).await), (says("old", "DELETE", SELLER), 0));
    assert!(unheard(&env.st).await.is_empty());
}

/// `openssl s_server`, which asks for the client's certificate when it is told to: a renegotiation, as the servers of the
/// Peppol Directory begin one after they have read the path (Apache with TLS 1.2). What it prints is every message.
struct Apache {
    child: std::process::Child,
    said: Arc<Mutex<String>>,
}

impl Apache {
    fn start(port: u16, cert: &str, key: &str, smp_ca: &str) -> Apache {
        let mut child = Command::new("openssl")
            .args(["s_server", "-accept", &format!("127.0.0.1:{port}"), "-tls1_2", "-msg", "-naccept", "1"])
            .arg("-verify_return_error")
            .args(["-cert", cert, "-key", key, "-CAfile", smp_ca])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (mut out, said) = (child.stdout.take().unwrap(), Arc::new(Mutex::new(String::new())));
        let all = said.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = out.read(&mut buf) {
                all.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Apache { child, said }
    }

    async fn until(&self, what: &str) -> String {
        for _ in 0..1500 {
            let said = self.said.lock().unwrap().clone();
            if said.contains(what) {
                return said;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no {what} in {}", self.said.lock().unwrap());
    }

    fn types(&mut self, text: &str) {
        self.child.stdin.as_mut().unwrap().write_all(text.as_bytes()).unwrap();
    }
}

impl Drop for Apache {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_directory_gets_our_certificate_when_it_asks_for_it_by_renegotiation() {
    if Command::new("openssl").arg("version").output().is_err() {
        return eprintln!("no openssl here, skipping");
    }
    let dir = std::env::temp_dir().join(format!("asp-dir-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let file = |name: &str, text: &str| {
        let path = dir.join(name).to_string_lossy().into_owned();
        std::fs::write(&path, text).unwrap();
        path
    };
    let own = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (cert, key) = (file("cert.pem", &own.cert.pem()), file("key.pem", &own.signing_key.serialize_pem()));
    let (ca, another) = (TestCa::new("Test SMP CA"), TestCa::new("Another CA"));
    let (smp_cert, smp_key) = ca.issue("PBE000001", 1);
    for (smp_ca, known) in [(&ca, true), (&another, false)] {
        let port = free_port();
        let mut server = Apache::start(port, &cert, &key, &file("ca.pem", &smp_ca.pem));
        server.until("ACCEPT").await;
        let (ap_cert, ap_key) = peppol::testpki::self_signed("PBE000001");
        let mut cfg = config(&ap_cert, &ap_key, "http://127.0.0.1:1/as4", "");
        cfg.directory = fiscenvo_asp::config::Directory::Sml { zone: "test.local".into() };
        (cfg.smp_cert_pem, cfg.smp_key_pem) = (Some(smp_cert.clone()), Some(smp_key.clone()));
        (cfg.sml_smp_id, cfg.sml_test_ca_pem) = (Some("SMP".into()), Some(own.cert.pem()));
        cfg.directory_api_url = Some(format!("https://localhost:{port}/indexer/1.0"));
        let nowhere = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
        let st = AppState::with_pool(cfg, nowhere).unwrap();
        let telling = tokio::spawn(async move { directory::tell(&st, &Id::participant(FLEMISH), true).await });

        let said = server.until("iso6523-actorid-upis::0208:0404616494").await;
        assert!(said.contains("PUT /indexer/1.0/ HTTP/1.1") && !said.contains("CertificateRequest"), "{said}");
        server.types("R\n");
        server.until("CertificateRequest").await;
        if known {
            server.until("CertificateVerify").await;
            // (As from a server that leaves out the words behind the number.)
            server.types("HTTP/1.1 204\r\nConnection: close\r\n\r\n");
            assert_eq!(telling.await.unwrap(), Ok(()));
        } else {
            assert_eq!(telling.await.unwrap(), Err((false, "TLS alert UnknownCA".into())));
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
