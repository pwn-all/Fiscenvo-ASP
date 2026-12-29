//! The audit log (`asp::audit`, docs/OPERATIONS.md "Who did what"): every command that changes something is run under a
//! name and leaves an entry with it, and so does what a client changes with its key; the entries are a chain that shows
//! what somebody with access to the database has changed, removed, put in or cut off; nodes of the release before go on
//! writing during an upgrade; retention takes the oldest and nothing else.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;
#[path = "common/dns.rs"]
mod dns;
#[allow(dead_code)] // (sml_emulator.rs uses the rest of it.)
mod sml;

use common::*;
use fiscenvo_asp::config::Stage;
use fiscenvo_asp::{AppState, archive, audit, cli, leader, periodic};
use reqwest::Method as M;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// How release 2.0.0 writes an entry (`partner::audit` there).
const OF_2_0: &str =
    "INSERT INTO audit_log (actor, partner_id, client_id, action, target, detail) VALUES ($1, $2, $3, $4, $5, $6)";

async fn of_2_0(env: &Env, action: &str) {
    let q = sqlx::query(OF_2_0).bind("operator").bind(None::<Uuid>).bind(None::<Uuid>).bind(action).bind("");
    q.bind(json!({ "b": 1, "a": "\u{e9}" })).execute(&env.st.db).await.unwrap();
}

/// What `audit-verify` prints; Err: it has found something (or could not look).
async fn verify(env: &Env, head: Option<&str>) -> Result<String, String> {
    verify_with(&env.st, head).await
}

async fn verify_with(st: &AppState, head: Option<&str>) -> Result<String, String> {
    let (said, amiss) = audit::verify(st, head).await?;
    if amiss == 0 { Ok(said) } else { Err(said) }
}

/// The head in what `audit-verify` has printed.
fn head(said: &str) -> String {
    said.lines().last().unwrap().strip_prefix("head ").unwrap().to_string()
}

async fn sql(env: &Env, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(&env.st.db)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// (actor, action) of every entry, in the order of the log.
async fn entries(env: &Env) -> Vec<(String, String)> {
    sqlx::query_as("SELECT actor, action FROM audit_log ORDER BY id").fetch_all(&env.st.db).await.unwrap()
}

async fn command(st: &AppState, cmd: &str, args: &[&str]) -> Result<(), String> {
    cli::command(st, cmd, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).await
}

fn in_production(env: &Env, operator: Option<&str>) -> AppState {
    let mut st = env.st.clone();
    let cfg = Arc::make_mut(&mut st.cfg);
    (cfg.stage, cfg.operator) = (Stage::Production, operator.map(str::to_string));
    st
}

/// Whoever adds a command that changes nothing adds it here too; any other asks for a name by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_production_every_command_that_changes_something_wants_a_name() {
    let env = need_db!(setup("audit_names").await);
    let nameless = BTreeSet::from([
        "serve",
        "migrate",
        "report-preview",
        "testbed-send",
        "service-report",
        "sml-smp-read",
        "partner-list",
        "partner-show",
        "partner-audit",
        "participant-pending",
        "end-users-due",
        "end-user-evidence",
        "status",
        "document-find",
        "document-show",
        "mls-list",
        "client-list",
        "client-show",
        "participant-list",
        "audit-log",
        "audit-verify",
        "audit-export",
        // (Until it is told to send one again.)
        "peppol-reports",
    ]);
    let (nobody, somebody) = (in_production(&env, None), in_production(&env, Some("Omar Said")));
    for cmd in cli::commands() {
        let asked = cli::actor(&nobody, cmd, &[]);
        assert_eq!(asked.is_ok(), nameless.contains(cmd), "{cmd}: {asked:?}");
        if let Err(e) = asked {
            assert!(e.contains("--by \"<your name>\"") && e.contains("OPERATOR"), "{e}");
            // Before anything else, whatever its other arguments are.
            assert_eq!(command(&nobody, cmd, &["x", "y"]).await, Err(e));
        }
    }
    // Whoever only counts is asked for none either, and changes nothing.
    let id = Uuid::new_v4().to_string();
    let selections = [
        &["document-retry", "--failed-since", "2026-01-01"][..],
        &["document-retry", "--reports-unanswered"],
        &["peppol-reports"],
        // (`--confirm-c5-missing` is missing.)
        &["document-retry", "--reports-unanswered", "--yes"],
    ];
    for words in selections {
        command(&nobody, words[0], &words[1..]).await.unwrap_or_else(|e| panic!("{words:?}: {e}"));
    }
    for words in [
        &[selections[0], &["--yes"]].concat()[..],
        &[selections[1], &["--until", "2026-12-29T14:05:00Z", "--confirm-c5-missing", "--yes"]].concat(),
        &[selections[2], &["--resend", "2026-11"]].concat(),
        &["document-retry", &id],
        &["document-retry", &id, "--json"],
    ] {
        let refused = command(&nobody, words[0], &words[1..]).await.unwrap_err();
        assert!(refused.contains("say who you are with --by"), "{words:?}: {refused}");
    }
    // The usage names each of them, and nothing else does more than print (or serve a development).
    let usage = cli::usage();
    let words = usage.split("fiscenvo-asp ").skip(1).map(|w| w.split_whitespace().next().unwrap());
    let shown: BTreeSet<&str> =
        words.chain(usage.split("  |  ").skip(1).map(|w| w.split(' ').next().unwrap())).collect();
    let all: BTreeSet<&str> = cli::commands().chain(["keygen", "country", "--version", "fake-peer", "ready"]).collect();
    assert_eq!(shown, all);

    // The option wins over the environment, wherever it stands, and is no argument of the command.
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let actor = |st: &AppState, a: &[&str]| cli::actor(st, "client-create", &args(a));
    assert_eq!(actor(&somebody, &["Falcon"]), Ok(("operator:Omar Said".into(), args(&["Falcon"]))));
    let by_option = Ok(("operator:Jane Doe".into(), args(&["Falcon", "sandbox"])));
    assert_eq!(actor(&somebody, &["Falcon", "--by", " Jane Doe ", "sandbox"]), by_option);
    assert_eq!(actor(&nobody, &["Falcon", "sandbox", "--by", "Jane Doe"]), by_option);
    assert_eq!(actor(&env.st, &["Falcon"]), Ok(("operator".into(), args(&["Falcon"]))), "the test stage asks nobody");
    for bad in [&["Falcon", "--by"][..], &["--by", " "], &["--by", "a\nb"], &["--by", &"x".repeat(301)]] {
        assert!(actor(&somebody, bad).is_err(), "{bad:?}");
    }
    assert_eq!(entries(&env).await, []);
}

/// One call of every command that changes something. A new one has to be added here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_command_that_changes_something_leaves_its_entry() {
    let server = sml::Server::start().await;
    let mut env = need_db!(server.env("audit_walk", "old").await);
    let new = server.env("audit_walk_new", "new").await.unwrap();
    Arc::make_mut(&mut env.st.cfg).om_smp_api_url = Some("http://127.0.0.1:9".into());
    let walked = std::cell::RefCell::new(BTreeSet::new());
    // Runs it by name; the entries that it has left.
    let run = async |env: &Env, cmd: &'static str, args: &[&str]| -> Vec<(String, Value)> {
        let before: i64 = env.count("SELECT coalesce(max(id), 0) FROM audit_log").await;
        // (A state of its own: the resolver of another one remembers answers.)
        let st = AppState::with_pool((*env.st.cfg).clone(), env.st.db.clone()).unwrap();
        command(&st, cmd, &[args, &["--by", "Jane Doe"]].concat()).await.unwrap_or_else(|e| panic!("{cmd}: {e}"));
        let left = "SELECT action, detail FROM audit_log WHERE id > $1 AND actor = 'operator:Jane Doe' ORDER BY id";
        let left: Vec<(String, Value)> = sqlx::query_as(left).bind(before).fetch_all(&env.st.db).await.unwrap();
        assert!(!left.is_empty(), "{cmd} leaves no entry");
        walked.borrow_mut().insert(cmd);
        left
    };
    let one = async |env: &Env, sql: &str| -> String {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).fetch_one(&env.st.db).await.unwrap()
    };
    let actions_of = |left: &[(String, Value)]| left.iter().map(|(action, _)| action.clone()).collect::<Vec<_>>();
    let steps = |left: &[(String, Value)], action: &str| {
        let of = left.iter().filter(|(a, _)| a == action);
        of.map(|(_, detail)| detail["step"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>()
    };

    // Partners, accounts and keys.
    run(&env, "partner-create", &["Desert ERP"]).await;
    let partner = one(&env, "SELECT id::text FROM partners").await;
    run(&env, "partner-set", &[&partner, "production", "on"]).await;
    run(&env, "partner-key-create", &[&partner]).await;
    run(&env, "partner-key-revoke", &[&one(&env, "SELECT id FROM partner_keys").await]).await;
    run(&env, "client-create", &["Falcon Trading", "production", &partner]).await;
    let client = one(&env, "SELECT id::text FROM clients").await;
    run(&env, "client-suspend", &[&client]).await;
    run(&env, "client-reactivate", &[&client]).await;
    run(&env, "key-create", &[&client]).await;
    run(&env, "key-revoke", &[&one(&env, "SELECT id FROM api_keys").await]).await;
    run(&env, "sandbox-cleanup", &[]).await;

    // Our SMP and our own address in the SML: before and after.
    let left = run(&env, "sml-smp-register", &["192.0.2.1"]).await;
    assert_eq!(steps(&left, "sml.smp_register"), ["begins", "done"]);
    assert_eq!(left[1].1["address"], "192.0.2.1");
    let again = command(&env.st, "sml-smp-register", &["192.0.2.1", "--by", "Omar Said"]).await.unwrap_err();
    let why = "SELECT detail->>'why' FROM audit_log WHERE actor = 'operator:Omar Said' AND detail->>'step' = 'failed'";
    assert!(again.contains("BadRequestFault") && one(&env, why).await == again, "{again}");
    run(&env, "sml-smp-update", &["192.0.2.2"]).await;
    run(&env, "sml-address-register", &[]).await;
    run(&env, "sml-address-delete", &[]).await;
    let dir = std::env::temp_dir().join(format!("asp-audit-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, text: &str| {
        std::fs::write(dir.join(name), text).unwrap();
        dir.join(name).to_str().unwrap().to_string()
    };
    run(&env, "sml-smp-certificate", &[&file("smp.pem", &server.smp_ca.issue("old", 11).0)]).await;

    // Participants.
    let owner = Uuid::parse_str(&client).unwrap();
    let refused = env.registered(owner, "0235:1003333333").await.to_string();
    let seller = env.registered(owner, SELLER).await.to_string();
    sql(&env, "UPDATE participants SET status = 'unverified'").await;
    run(&env, "participant-reject", &[&refused.to_uppercase(), "not", "the", "owner"]).await;
    run(&env, "participant-verify", &[&seller, "--against", "EmaraTax"]).await;
    env.run_jobs().await;
    assert_eq!(one(&env, "SELECT status FROM participants WHERE value LIKE '%4567'").await, "registered");
    run(&env, "participant-checked", &[&seller, "--against", "EmaraTax, 27 December"]).await;
    run(&env, "end-user-set", &[&seller, &file("record.json", r#"{"legal_name":"Falcon Holding"}"#)]).await;
    run(&env, "participant-directory", &[&seller, "on"]).await;
    run(&env, "end-users-deadline", &[&(time::OffsetDateTime::now_utc().date().to_string())]).await;
    let singaporean = env.registered(owner, "0195:SGUEN202012345A").await.to_string();
    sql(&env, "UPDATE participants SET country = 'SG', specifications = '{pint-sg}' WHERE value LIKE '0195:%'").await;
    let left = run(&env, "participant-tax-id", &[&singaporean, "exempt"]).await;
    assert_eq!(left, [("participant.tax_id".into(), json!({ "from": null, "to": "exempt" }))]);
    run(&env, "participants-republish", &[]).await;

    // One moves to another provider.
    let key = "azAZ12@=azAZ12@=";
    let key_file = file("migration.key", key);
    let left = run(&env, "participant-migrate-out", &[&seller, &key_file]).await;
    assert_eq!(steps(&left, "participant.migrate_out"), ["begins", "done"]);
    command(&new.st, "sml-smp-register", &["192.0.2.3"]).await.unwrap();
    let (there, _) = new.client("Falcon Trading", ALL).await;
    let arriving = new.registered(there, SELLER).await.to_string();
    sql(&new, "UPDATE participants SET status = 'unverified'").await;
    let left = run(&new, "participant-migrate-in", &[&arriving, &key_file, "--against", "EmaraTax"]).await;
    assert_eq!(steps(&left, "participant.migrate_in"), ["begins", "done"]);
    assert!(left.iter().any(|(action, _)| action == "end_user.check"), "{left:?}");
    run(&env, "participant-migrate-finish", &[&seller, "https://new.example"]).await;
    run(&env, "sml-smp-delete", &[]).await;

    // The person on call: status messages that nobody takes, the Directory, a monthly report, a company that has closed.
    let [late, unwanted] = [Uuid::new_v4(), Uuid::new_v4()];
    for id in [late, unwanted] {
        let received = "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                                               request_sha256, payload, sbdh_instance_id, retain_until, peer_ap, mls_required, created_at)
                        VALUES ($1, $2, 'inbound', 'validated', 'not_required', 'invoice', $3, $4, 'd',
                                'p', '', '', $1::text, now(), 'POP000333', true, now() - interval '1 day')";
        let received = sqlx::query(received).bind(id).bind(owner).bind(BUYER).bind(SELLER);
        received.execute(&env.st.db).await.unwrap();
    }
    assert_eq!(actions_of(&run(&env, "mls-send", &[&late.to_string()]).await), ["mls.send"]);
    assert_eq!(actions_of(&run(&env, "mls-end", &[&unwanted.to_string(), "it", "is", "gone"]).await), ["mls.end"]);
    assert_eq!(actions_of(&run(&env, "directory-retry", &["--all"]).await), ["directory.retry"]);
    sql(&env, "INSERT INTO peppol_reports (id, period, receiver) VALUES (gen_random_uuid(), '2026-11', '9925:be')")
        .await;
    assert_eq!(actions_of(&run(&env, "peppol-reports", &["--resend", "2026-11"]).await), ["peppol_report.resend"]);
    let left = run(&env, "participant-remove", &[&singaporean, "the", "company", "has", "closed"]).await;
    assert_eq!(left[0].1["reason"], "the company has closed", "{left:?}");

    // A document that could not be sent.
    let document = Uuid::new_v4();
    let failed = "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype,
                                         process, request_sha256, payload, sbdh_instance_id, retain_until)
                  VALUES ($1, $2, 'outbound', 'failed', 'not_required', 'invoice', $3, $4, 'd',
                          'p', '', '', 'i', now())";
    let failed = sqlx::query(failed).bind(document).bind(owner).bind(SELLER).bind(BUYER);
    failed.execute(&env.st.db).await.unwrap();
    let left = run(&env, "document-retry", &[&document.to_string()]).await;
    assert_eq!(left, [("document.retry".into(), json!({ "queued": ["send"], "confirm_c5_missing": false }))]);
    let said = command(&env.st, "document-retry", &[&document.to_string()]).await.unwrap_err();
    assert!(said.contains("nothing to retry"), "{said}");
    // (Only the official archives are stored, which are not in this repository: that one leaves its entry is read in the
    // source.)
    let said = command(&env.st, "rules-import", &[&key_file]).await.unwrap_err();
    assert!(said.contains("is not that of an archive this release uses"), "{said}");
    let source: String = include_str!("../src/cli.rs").split_whitespace().collect();
    let entry = r#"rules::import(&mut*tx,&jar).await?;audit(&muttx,actor,None,None,"rules.import",&name,"#;
    assert!(source.contains(entry), "rules-import leaves no entry");
    walked.borrow_mut().insert("rules-import");
    std::fs::remove_dir_all(&dir).unwrap();

    let live = in_production(&env, None);
    let resend = ["--resend".to_string()];
    let wanted: BTreeSet<&str> = cli::commands().filter(|cmd| cli::actor(&live, cmd, &resend).is_err()).collect();
    assert_eq!(*walked.borrow(), wanted, "every one of them");
    for env in [&env, &new] {
        // No entry was left to others to seal, and none has a secret in it, or what a record was checked against.
        let said = verify(env, None).await.unwrap();
        assert!(said.contains("every one there and as it was written"), "{said}");
        let log = one(env, "SELECT string_agg(l::text, ' ') FROM audit_log l").await;
        for secret in [key, "27 December", "Falcon Holding"] {
            assert!(!log.contains(secret), "{secret}: {log}");
        }
    }
    // What happened to one participant, a document, a client, and what one person did.
    let log = async |whose: &str, id: &str| {
        audit::cli(&env.st, "audit-log", &[whose.into(), id.into(), "100".into()]).await.unwrap()
    };
    let actions = |said: String| said.lines().map(|l| l.split('\t').nth(3).unwrap().to_string()).collect::<Vec<_>>();
    let of_seller = [
        "participant.migrate_finish",
        "participant.migrate_out",
        "participant.migrate_out",
        "participant.directory",
        "end_user.change",
        "end_user.check",
        "participant.verify",
        "end_user.check",
    ];
    assert_eq!(actions(log("participant", &seller.to_uppercase()).await), of_seller, "the newest first");
    assert_eq!(actions(log("participant", &refused).await), ["participant.reject"]);
    assert_eq!(actions(log("document", &document.to_string()).await), ["document.retry"]);
    assert_eq!(actions(log("client", &client).await).len(), 19, "with those about its documents");
    assert_eq!(actions(log("partner", &partner).await).len(), 23, "with those of its client");
    assert_eq!(actions(log("person", "Omar Said").await), ["sml.smp_register", "sml.smp_register"]);
    assert_eq!(
        log("person", "Jane Doe").await.lines().count() as i64,
        env.count("SELECT count(*) - 2 FROM audit_log").await
    );
    let newest = audit::cli(&env.st, "audit-log", &["person".into(), "Jane Doe".into(), "1".into()]).await.unwrap();
    assert_eq!(actions(newest), ["document.retry"]);
    for bad in
        [&["person"][..], &["nobody", "x"], &["client", "x"], &["person", "x", "many"], &["person", "x", "1", "2"]]
    {
        let bad: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
        assert!(audit::cli(&env.st, "audit-log", &bad).await.is_err(), "{bad:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_client_changes_with_its_key_is_recorded_with_the_key() {
    let env = need_db!(setup("audit_keys").await);
    let (partner, _) = env.partner("Desert ERP", true).await;
    let ((client, key), _) = env.seller_and_buyer().await;
    let actor = format!("key:{}", &key[5..17]);
    let call = async |method: M, path: &str, body: Option<Value>| {
        let (code, v) = env.call(&key, method, path, body).await;
        assert!((200..300).contains(&code), "{path}: {code} {v}");
        v
    };
    let recorded = async || {
        let of = "SELECT action, target, detail, client_id FROM audit_log WHERE actor = $1 ORDER BY id";
        let rows: Vec<(String, String, Value, Uuid)> =
            sqlx::query_as(of).bind(&actor).fetch_all(&env.st.db).await.unwrap();
        assert!(rows.iter().all(|r| r.3 == client));
        rows.into_iter().map(|(action, target, detail, _)| (action, target, detail)).collect::<Vec<_>>()
    };
    let claim = json!({ "identifier": "0235:1002222222", "name": "Branch" });
    let p = call(M::POST, "/v1/participants", Some(claim)).await["id"].as_str().unwrap().to_string();
    let contact = json!({ "contact": { "name": "Mariam Haddad", "phone": "+971 4 1" } });
    call(M::PATCH, &format!("/v1/participants/{p}/end-user"), Some(contact)).await;
    call(M::DELETE, &format!("/v1/participants/{p}"), None).await;
    call(M::PUT, "/v1/webhook", Some(json!({ "url": format!("{}/a-secret?token=another", env.hook_url) }))).await;
    call(M::DELETE, "/v1/webhook", None).await;
    let (code, _) = env.get(&key, &format!("/v1/archive/export?{}", around_now())).await;
    assert_eq!(code, 200);
    let (code, d) = env.submit(&key, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let d = d["id"].as_str().unwrap();
    sql(&env, "UPDATE jobs SET done_at = now() WHERE kind = 'send'; UPDATE documents SET state = 'failed'").await;
    call(M::POST, &format!("/v1/documents/{d}/retry"), None).await;
    call(M::POST, &format!("/v1/documents/{d}/cancel"), Some(json!({ "reason": "Mariam said so" }))).await;
    let days = url::form_urlencoded::parse(around_now().as_bytes()).into_owned().collect::<Vec<_>>();
    let host = env.hook_url.strip_suffix("/hook").unwrap();
    assert_eq!(
        recorded().await,
        [
            ("participant.submit", p.as_str(), json!({ "identifier": "0235:1002222222", "evidence": false })),
            ("end_user.change", &p, json!({ "changed": ["contact"] })),
            ("participant.remove", &p, json!({ "identifier": "0235:1002222222" })),
            ("webhook.set", host, json!({})),
            ("webhook.delete", "", json!({})),
            ("archive.export", "", json!({ "from": days[0].1, "to": days[1].1 })),
            ("document.retry", d, json!({ "queued": ["send"], "confirm_c5_missing": false })),
            ("document.cancel", d, json!({})),
        ]
        .map(|(action, target, detail)| (action.to_string(), target.to_string(), detail))
    );
    // What only reads leaves nothing, and neither does what is refused.
    for path in ["/v1/me", "/v1/participants", "/v1/documents", "/v1/webhook/deliveries"] {
        call(M::GET, path, None).await;
    }
    assert_eq!(env.call(&key, M::DELETE, &format!("/v1/participants/{p}"), None).await.0, 404);
    assert_eq!(env.call(&key, M::PUT, "/v1/webhook", Some(json!({ "url": "ftp://x" }))).await.0, 400);
    assert_eq!(env.get(&key, "/v1/archive/export?from=2026-01-01&to=2025-01-01").await.0, 400);
    assert_eq!(env.call(&key, M::POST, &format!("/v1/documents/{d}/retry"), None).await.0, 409);
    assert_eq!(recorded().await.len(), 8);
    verify(&env, None).await.unwrap();
    // A partner's client: its partner finds the entry too.
    let customer = op(&env, "client-create", &["Oasis Retail", "production", &partner.to_string()]).await;
    let key = env.key(customer.parse().unwrap(), ALL).await;
    assert_eq!(env.call(&key, M::DELETE, "/v1/webhook", None).await.0, 204);
    let newest = op(&env, "partner-audit", &[&partner.to_string(), "1"]).await;
    assert!(newest.contains(&format!("\tkey:{}\t{customer}\twebhook.delete\t", &key[5..17])), "{newest}");
}

/// Every call of the partner API that changes something, and a sandbox company that has used up its day.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_partner_changes_is_sealed_with_the_change() {
    let env = need_db!(setup_with("audit_partner", |c| c.cluster.sandbox_daily_documents = 1).await);
    let (_, key) = env.partner("Desert ERP", true).await;
    let call = async |method: M, path: &str, body: Value| {
        let (code, v) = env.pcall(&key, method, &format!("/v1/partner/{path}"), body).await;
        assert!((200..300).contains(&code), "{path}: {code} {v}");
        v
    };
    let id = |v: Value| v["id"].as_str().unwrap().to_string();
    let client = id(call(M::POST, "clients", json!({ "name": "Falcon Trading", "sandbox": false })).await);
    let of = |what: &str| format!("clients/{client}{what}");
    call(M::PATCH, &of(""), json!({ "name": "Falcon Holding" })).await;
    call(M::POST, &of("/suspend"), json!({})).await;
    call(M::POST, &of("/reactivate"), json!({})).await;
    let first = id(call(M::POST, &of("/keys"), json!({ "scopes": ["documents:read"] })).await);
    let next = id(call(M::POST, &of(&format!("/keys/{first}/rotate")), json!({})).await);
    call(M::DELETE, &of(&format!("/keys/{next}")), json!({})).await;
    let claim = json!({ "identifier": SELLER, "name": "Falcon" });
    let participant = id(call(M::POST, &of("/participants"), claim).await);
    let record = json!({ "legal_name": "Falcon L.L.C" });
    call(M::PATCH, &of(&format!("/participants/{participant}/end-user")), record).await;
    call(M::PUT, "webhook", json!({ "url": format!("{}?token=a-secret", env.hook_url) })).await;
    call(M::DELETE, "webhook", json!({})).await;
    let (_, sandbox) = env.sandbox_client(&key, "Try").await;
    let codes = [env.submit(&sandbox, &invoice(1), None).await.0, env.submit(&sandbox, &invoice(2), None).await.0];
    assert_eq!(codes, [202, 429]);

    let actor = format!("partner_key:{}", &key[13..25]);
    let actions: Vec<String> = entries(&env).await.into_iter().filter(|e| e.0 == actor).map(|e| e.1).collect();
    let of_sandbox = ["client.create", "key.create"];
    let of_client =
        ["client.create", "client.update", "client.suspended", "client.reactivated", "key.create", "key.revoke"];
    let rest = ["key.create", "key.revoke", "participant.submit", "end_user.change", "webhook.set", "webhook.delete"];
    assert_eq!(actions, [&of_client[..], &rest, &of_sandbox].concat());
    assert_eq!(
        env.count("SELECT count(*) FROM audit_log WHERE actor = 'system' AND action = 'quota.reached'").await,
        1
    );
    assert_eq!(env.count("SELECT count(*) FROM audit_log l WHERE l::text LIKE '%a-secret%'").await, 0);
    verify(&env, None).await.unwrap();
}

/// `tx.commit()` would leave an entry to others to seal, as if somebody had put it into the database.
#[test]
fn whoever_writes_an_entry_commits_it_with_its_seal() {
    let writers =
        ["audit", "create_client_in", "set_suspended_in", "issue_key_in", "revoke_key_in", "change_in", "check_in"];
    let mut found = 0;
    for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
        let file = file.unwrap().path();
        let Ok(source) = std::fs::read_to_string(&file) else { continue };
        for function in source.split("async fn ").skip(1) {
            let code: String = function.split_whitespace().collect();
            let writes = writers.iter().any(|w| code.contains(&format!("{w}(&muttx,")));
            if !writes && !code.contains("INSERTINTOaudit_log") {
                continue;
            }
            let name = function.split(['(', '<']).next().unwrap();
            assert!(!code.contains("tx.commit()"), "{}: {name} has to end with audit::commit", file.display());
            found += usize::from(code.contains("audit::commit(tx,") || code.contains("commit(tx,st)"));
        }
    }
    assert!(found >= 20, "found the places ({found})");
}

/// Six entries, and the head after them.
async fn six(env: &Env) -> String {
    let partner = op(env, "partner-create", &["Desert ERP"]).await;
    op(env, "partner-set", &[&partner, "production", "on"]).await;
    let client = op(env, "client-create", &["Falcon Trading", "production", &partner]).await;
    op(env, "client-suspend", &[&client]).await;
    op(env, "client-reactivate", &[&client]).await;
    op(env, "key-create", &[&client]).await;
    let said = verify(env, None).await.unwrap();
    assert!(said.starts_with("6 entries, every one there and as it was written\nhead 6:"), "{said}");
    head(&said)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_somebody_with_the_database_does_to_the_log_is_found() {
    let env = need_db!(setup("audit_tampered").await);
    let kept = six(&env).await;
    assert!(verify(&env, Some(&kept)).await.is_ok());
    let second: String = sqlx::query_scalar("SELECT '2:' || encode(mac, 'hex') FROM audit_chain WHERE n = 2")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(verify(&env, Some(&second)).await.is_ok(), "an older head");
    // Somebody who owns the tables turns the triggers off.
    let off = "ALTER TABLE audit_log DISABLE TRIGGER USER";
    sql(&env, off).await;
    let copies = ["audit_log", "audit_chain", "audit_head"].map(|t| (t, format!("copy_of_{t}")));
    for (table, copy) in &copies {
        sql(&env, &format!("CREATE TABLE {copy} AS TABLE {table}")).await;
    }
    let id = |n: i64| format!("(SELECT entry FROM audit_chain WHERE n = {n})");
    let forged = "INSERT INTO audit_log (actor, action) VALUES ('operator:Jane Doe', 'client.create')";
    let cut = format!("DELETE FROM audit_log WHERE id >= {}; DELETE FROM audit_chain WHERE n >= 5", id(5));
    let and_the_head = "UPDATE audit_head SET n = 4, mac = (SELECT mac FROM audit_chain WHERE n = 4)";
    let changed = |n: i64| format!("not as it was written: entry {n} (id ");
    for (what, done, found) in [
        ("another name", format!("UPDATE audit_log SET actor = 'operator:Jane Doe' WHERE id = {}", id(3)), changed(3)),
        ("another time", format!("UPDATE audit_log SET at = at - interval '1 us' WHERE id = {}", id(3)), changed(3)),
        ("another action", format!("UPDATE audit_log SET action = 'client.update' WHERE id = {}", id(4)), changed(4)),
        ("another client", format!("UPDATE audit_log SET client_id = NULL WHERE id = {}", id(4)), changed(4)),
        ("another partner", format!("UPDATE audit_log SET partner_id = NULL WHERE id = {}", id(4)), changed(4)),
        ("another target", format!("UPDATE audit_log SET target = 'x' WHERE id = {}", id(6)), changed(6)),
        ("another detail", format!("UPDATE audit_log SET detail = '{{}}' WHERE id = {}", id(1)), changed(1)),
        ("another seal", "UPDATE audit_chain SET mac = sha256(mac) WHERE n = 6".into(), changed(6)),
        ("removed", format!("DELETE FROM audit_log WHERE id = {}", id(3)), "removed: entry 3 (id ".into()),
        (
            "removed, and its place too",
            format!("DELETE FROM audit_log WHERE id = {}; DELETE FROM audit_chain WHERE n = 3", id(3)),
            "removed: entries 3 to 3".into(),
        ),
        (
            "removed, and the others moved up",
            format!(
                "DELETE FROM audit_log WHERE id = {}; DELETE FROM audit_chain WHERE n = 3;
                 UPDATE audit_chain SET n = 3 WHERE n = 4; UPDATE audit_chain SET n = 4 WHERE n = 5;
                 UPDATE audit_chain SET n = 5 WHERE n = 6; UPDATE audit_head SET n = 5",
                id(3)
            ),
            changed(3),
        ),
        (
            "the beginning removed",
            format!("DELETE FROM audit_log WHERE id <= {}; DELETE FROM audit_chain WHERE n <= 2", id(2)),
            "removed: entries 1 to 2".into(),
        ),
        ("the end cut off", cut.clone(), "the end was cut off: the log ends with entry 4, there was an entry 6".into()),
        ("put in", forged.into(), "not sealed by who wrote it: no place in the chain (id ".into()),
        (
            "put in, with lines and a screen of its own",
            "INSERT INTO audit_log (actor, action) VALUES (E'x\\nhead 6:00\\n', E'\\u001b[2J\\u009b2J')".into(),
            "not sealed by who wrote it: no place in the chain (id ".into(),
        ),
        (
            "put in, with a seal made up",
            format!(
                "{forged};
                 INSERT INTO audit_chain (entry, n, key, mac) SELECT max(id), 7, 't1', sha256('') FROM audit_log;
                 UPDATE audit_head SET n = 7, mac = sha256('')"
            ),
            changed(7),
        ),
        (
            "said to be from before the chain",
            format!("{forged}; UPDATE audit_head SET after = (SELECT max(id) FROM audit_log)"),
            changed(1),
        ),
        (
            "said to be gone after its time",
            format!(
                "DELETE FROM audit_log WHERE id <= {}; DELETE FROM audit_chain WHERE n <= 2;
                 INSERT INTO audit_log (actor, action, detail)
                 SELECT 'system', 'audit.purge', jsonb_build_object('up_to', 2, 'mac', substr('{second}', 3));
                 INSERT INTO audit_chain (entry) SELECT max(id) FROM audit_log",
                id(2)
            ),
            "removed: entries 1 to 2".into(),
        ),
    ] {
        sql(&env, &done).await;
        let said = verify(&env, Some(&kept)).await.expect_err(what);
        assert!(said.contains(&found), "{what}: {found} is not in\n{said}");
        let heads = said.lines().filter(|l| l.starts_with("head ")).count();
        assert!(heads == 1 && !said.contains(|c: char| c.is_control() && c != '\n'), "{what}: {said:?}");
        for actor in ["x\nhead 6:00\n", "operator:Jane Doe"] {
            let listed = audit::cli(&env.st, "audit-log", &["person".into(), actor.into()]).await.unwrap();
            assert!(listed.lines().all(|l| l.split('\t').count() == 6), "{what}: {listed:?}");
        }
        for (table, copy) in &copies {
            sql(&env, &format!("DELETE FROM {table}; INSERT INTO {table} SELECT * FROM {copy}")).await;
        }
        assert!(verify(&env, Some(&kept)).await.is_ok(), "{what}: everything is as it was again");
    }
    // Whoever cuts the end off so that nothing here shows it does not know what the operator has kept.
    sql(&env, &format!("{cut}; {and_the_head}")).await;
    assert!(verify(&env, None).await.is_ok());
    let said = verify(&env, Some(&kept)).await.unwrap_err();
    assert!(said.contains("the end was cut off: the log ends with entry 4, there was an entry 6"), "{said}");
    sql(&env, "ALTER TABLE audit_log ENABLE TRIGGER USER").await;
    op(&env, "client-create", &["Oasis Retail"]).await;
    op(&env, "client-create", &["Gulf Ledger"]).await;
    let said = verify(&env, Some(&kept)).await.unwrap_err();
    assert!(said.contains("entry 6 is not the one that was there: the log was written anew"), "{said}");
    for bad in ["", "6", "six:00", ":00"] {
        assert!(verify(&env, Some(bad)).await.unwrap_err().contains("a head is"), "{bad}");
    }
    // Another key than the one that sealed it: neither right nor wrong.
    let mut cfg = (*env.st.cfg).clone();
    cfg.archive_keys = vec![("t2".into(), [8; 32])];
    let other = AppState::with_pool(cfg.clone(), env.st.db.clone()).unwrap();
    let said = verify_with(&other, None).await.unwrap_err();
    assert!(said.contains("cannot be checked without the key \"t1\" in ARCHIVE_KEYS: entry 1"), "{said}");
    // While ARCHIVE_KEYS are rotated both are there, and the chain goes on with the new one.
    cfg.archive_keys.push(("t1".into(), [9; 32]));
    let rotated = Env { st: AppState::with_pool(cfg, env.st.db.clone()).unwrap(), ..env };
    op(&rotated, "client-create", &["Falcon Trading"]).await;
    assert_eq!(rotated.count("SELECT count(DISTINCT key) FROM audit_chain").await, 2);
    assert!(verify(&rotated, None).await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_entry_is_neither_changed_nor_deleted_but_when_its_time_is_over() {
    let env = need_db!(setup_with("audit_retention", |c| (c.purge_expired, c.retention_years) = (true, 2)).await);
    // Two entries of three years ago, one of a year and a half ago, one of three years ago after it, as a node of the
    // release before had written them.
    for days in [1100, 1099, 500, 1098] {
        let old =
            "INSERT INTO audit_log (at, actor, action) VALUES (now() - make_interval(days => $1), 'operator', 'old')";
        sqlx::query(old).bind(days).execute(&env.st.db).await.unwrap();
    }
    audit::commit(env.st.db.begin().await.unwrap(), &env.st).await.unwrap();
    let kept = six_more(&env).await;
    for refused in [
        "UPDATE audit_log SET actor = 'operator:Jane Doe'",
        "DELETE FROM audit_log",
        "DELETE FROM audit_log WHERE at < now() - interval '3 years'",
        "TRUNCATE audit_log",
        "BEGIN; SET LOCAL asp.purge = 'audit_log'; DELETE FROM audit_log; COMMIT",
        "BEGIN; SET LOCAL asp.purge = 'audit_log'; UPDATE audit_log SET actor = 'x'; COMMIT",
    ] {
        let mut own = env.st.db.acquire().await.unwrap().detach();
        let e = sqlx::raw_sql(refused).execute(&mut own).await.unwrap_err();
        assert!(e.to_string().contains("neither changed nor deleted"), "{refused}: {e}");
    }
    assert_eq!(env.count("SELECT count(*) FROM audit_log").await, 10);

    // Somebody makes a young entry old, so that the service itself would take it away.
    let aged = |by: &str| {
        format!(
            "ALTER TABLE audit_log DISABLE TRIGGER USER; UPDATE audit_log SET at = at {by} interval '700 days'
               WHERE id = (SELECT entry FROM audit_chain WHERE n = 3); ALTER TABLE audit_log ENABLE TRIGGER USER"
        )
    };
    sql(&env, &aged("-")).await;
    archive::purge_expired(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM audit_log").await, 10, "nothing goes that is evidence");
    sql(&env, &aged("+")).await;

    // Or has the database say that two years are a day: the third entry is due then. (Behind PgBouncer nobody chooses a
    // search_path.)
    if pgbouncer().is_none() {
        let url = format!("{},pg_catalog", url_for("audit_retention").unwrap().0);
        let st = AppState::with_pool((*env.st.cfg).clone(), connect(&url).await).unwrap();
        let a_day =
            "CREATE FUNCTION make_interval(days int) RETURNS interval LANGUAGE sql AS $$ SELECT interval '1 day' $$";
        sql(&env, a_day).await;
        archive::purge_expired(&st).await.unwrap();
        assert_eq!(env.count("SELECT count(*) FROM audit_log").await, 10, "how old it is says our clock too");
        sql(&env, "DROP FUNCTION make_interval(int)").await;
    }

    archive::purge_expired(&env.st).await.unwrap();
    // The two at the beginning are gone. The chain is in one piece: the third, still young, keeps the fourth.
    let said = verify(&env, Some(&kept)).await.unwrap();
    assert!(
        said.starts_with("entries 1 to 2 are gone after their time (RETENTION_YEARS)\n9 entries, every one"),
        "{said}"
    );
    let purged = "SELECT detail->>'entries' FROM audit_log WHERE actor = 'system' AND action = 'audit.purge'";
    let purged: Vec<String> = sqlx::query_scalar(purged).fetch_all(&env.st.db).await.unwrap();
    assert_eq!(purged, ["2"]);
    archive::purge_expired(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM audit_log").await, 9, "nothing to do leaves no entry");
    let older = verify(&env, Some("2:00")).await.unwrap_err();
    assert!(older.contains("entry 2 is gone after its time"), "{older}");
    // Put into the part that is gone: by its place in the chain, or as if it were from before all of it.
    let forged = "ALTER TABLE audit_log DISABLE TRIGGER USER;
                  INSERT INTO audit_log (actor, action) VALUES ('operator', 'forged')";
    let undo =
        "DELETE FROM audit_chain WHERE entry IN (SELECT id FROM audit_log WHERE action = 'forged' OR detail = '{}');
                DELETE FROM audit_log WHERE action = 'forged' OR detail = '{}';
                ALTER TABLE audit_log ENABLE TRIGGER USER";
    for (so, found) in [
        ("INSERT INTO audit_chain (entry, n) SELECT max(id), 1 FROM audit_log", "does not belong there"),
        ("UPDATE audit_head SET after = (SELECT max(id) FROM audit_log)", "no place in the chain (id "),
        (
            "INSERT INTO audit_log (actor, action, detail) VALUES ('system', 'audit.purge', '{}')",
            "audit.purge by system)",
        ),
    ] {
        sql(&env, &format!("{forged}; {so}")).await;
        let said = verify(&env, Some(&kept)).await.unwrap_err();
        assert!(said.contains(found) && !said.contains("removed: "), "{found}: {said}");
        sql(&env, undo).await;
    }
    // More of the beginning than the purge has said.
    let fourth: String = sqlx::query_scalar("SELECT encode(mac, 'hex') FROM audit_chain WHERE n = 4")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let without_triggers = |done: &str| {
        format!("ALTER TABLE audit_log DISABLE TRIGGER USER; {done}; ALTER TABLE audit_log ENABLE TRIGGER USER")
    };
    let removed = "DELETE FROM audit_log WHERE action = 'old'; DELETE FROM audit_chain WHERE n <= 4";
    sql(&env, &without_triggers(removed)).await;
    let found = async || verify(&env, Some(&kept)).await.unwrap_err().contains("removed: entries 3 to 4");
    assert!(found().await);
    // To say it in the purge's place does not help: not where the leader's next purge would go on from it,
    let forged = format!(
        "INSERT INTO audit_log (actor, action, detail)
         SELECT 'system', 'audit.purge', detail || '{{\"up_to\": 4, \"mac\": \"{fourth}\"}}'
           FROM audit_log WHERE action = 'audit.purge' LIMIT 1"
    );
    let as_if_sealed = "INSERT INTO audit_chain (entry, n, key, mac) SELECT max(id), 1000, 't1', '' FROM audit_log";
    let something_due =
        "INSERT INTO audit_log (id, at, actor, action) VALUES (0, now() - interval '3 years', 'x', 'old')";
    sql(&env, &without_triggers(&format!("{forged}; {as_if_sealed}; {something_due}"))).await;
    archive::purge_expired(&env.st).await.unwrap();
    let undo = "DELETE FROM audit_log WHERE id = 0 OR id = (SELECT entry FROM audit_chain WHERE n = 1000);
                DELETE FROM audit_chain WHERE n = 1000";
    sql(&env, &without_triggers(undo)).await;
    assert!(found().await, "the purge vouches for nothing that it has not checked");
    // and not in a transaction of the service, which seals it with its own entry.
    let trigger = format!(
        "CREATE FUNCTION forged() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {forged}; RETURN NULL; END $$;
         CREATE TRIGGER forged AFTER INSERT ON audit_log FOR EACH ROW WHEN (NEW.action <> 'audit.purge')
         EXECUTE FUNCTION forged()"
    );
    sql(&env, &trigger).await;
    op(&env, "client-create", &["Falcon Trading"]).await;
    assert_eq!(env.count("SELECT count(*) FROM audit_log WHERE detail->>'up_to' = '4'").await, 1);
    assert!(found().await);
}

/// Six entries after others that somebody has looked at; the head after them.
async fn six_more(env: &Env) -> String {
    let partner = op(env, "partner-create", &["Desert ERP"]).await;
    for value in ["on", "off", "on", "off", "on"] {
        op(env, "partner-set", &[&partner, "production", value]).await;
    }
    head(&verify(env, None).await.unwrap_err())
}

/// A node of 2.0.0 knows nothing of the chain. Its entries are noted, sealed by whoever writes next, or by the leader,
/// and told apart: anybody with the database could have put them in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entries_of_the_release_before_are_sealed_by_the_next_node_and_named() {
    let env = need_db!(setup("audit_upgrade").await);
    of_2_0(&env, "key.create").await;
    let waits = verify(&env, None).await.unwrap_err();
    assert!(waits.contains("not sealed by who wrote it: no place in the chain (id "), "{waits}");
    assert!(waits.contains("key.create by operator)"), "{waits}");
    op(&env, "client-create", &["Falcon Trading"]).await;
    let late = "SELECT string_agg(a.action || CASE WHEN c.late THEN ' late' ELSE '' END, ', ' ORDER BY c.n)
                  FROM audit_chain c JOIN audit_log a ON a.id = c.entry";
    let late = async || sqlx::query_scalar::<_, String>(late).fetch_one(&env.st.db).await.unwrap();
    assert_eq!(late().await, "client.create, key.create late");
    let said = verify(&env, None).await.unwrap_err();
    assert!(said.contains("not sealed by who wrote it: entry 2 (id ") && said.lines().count() == 2, "{said}");
    // Whoever has looked at it keeps the head. What comes after it is news.
    assert!(verify(&env, Some(&head(&said))).await.is_ok());
    let seen = head(&said);
    sql(&env, "UPDATE audit_chain SET late = false WHERE late").await;
    assert!(
        verify(&env, Some(&seen)).await.unwrap_err().contains("not as it was written: entry 2"),
        "nor can it be hidden"
    );
    sql(&env, "UPDATE audit_chain SET late = true WHERE n = 2").await;

    // Nobody writes any more: the leader does it within the hour, however many there are.
    let many =
        "INSERT INTO audit_log (actor, action, detail) SELECT 'operator', 'key.revoke', jsonb_build_object('n', n)
                  FROM generate_series(1, 2500) n";
    sql(&env, many).await;
    let housekeeping = periodic::TASKS.iter().find(|t| t.name == "housekeeping").unwrap();
    let lease = leader::acquire(&env.st.db, periodic::LEASE, &env.st.instance, Duration::from_secs(60)).await;
    let token = lease.unwrap().unwrap();
    assert!(periodic::run_task(&env.st, housekeeping, token, fiscenvo_asp::now_secs()).await.unwrap());
    assert_eq!(env.count("SELECT count(*) FROM audit_chain WHERE n IS NULL").await, 0);
    // Somebody has to look at each of them, as the head that is printed with them stands for that.
    let said = verify(&env, Some(&seen)).await.unwrap_err();
    let named = said.lines().filter_map(|l| l.strip_prefix("not sealed by who wrote it: entry ")?.split(' ').next());
    assert!(named.eq((3..=2502).map(|n| n.to_string())) && said.lines().count() == 2501, "{said}");
    assert!(verify(&env, Some(&head(&said))).await.is_ok());
    // What is broken is broken: some fifty of them say so.
    let changed =
        "ALTER TABLE audit_log DISABLE TRIGGER USER; UPDATE audit_log SET actor = 'x' WHERE action = 'key.revoke';
                   ALTER TABLE audit_log ENABLE TRIGGER USER";
    sql(&env, changed).await;
    let said = verify(&env, Some(&seen)).await.unwrap_err();
    let count = |what: &str| said.lines().filter(|l| l.starts_with(what)).count();
    assert_eq!((count("not as it was written: "), count("not sealed by who wrote it: ")), (50, 2500), "{said}");
    assert!(said.contains("\nand 2450 more\n"), "{said}");
    // Thousands that wait do not keep a new entry from its own seal.
    sql(&env, many).await;
    op(&env, "client-create", &["Oasis Retail"]).await;
    let sealed = "SELECT count(*) FROM audit_chain c JOIN audit_log a ON a.id = c.entry
                   WHERE a.action = 'client.create' AND NOT late";
    assert_eq!(env.count(sealed).await, 2);
    assert_eq!(env.count("SELECT count(*) FROM audit_chain WHERE n IS NULL").await, 1501);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chain_begins_with_the_upgrade_and_says_so() {
    let old = need_db!(empty_db("audit_begins").await);
    migrate("audit_begins", Some(49)).await;
    // That release has a partner's whole webhook address in it.
    let entry = async |action: &str, target: &str| {
        let q = sqlx::query(OF_2_0).bind("operator").bind(None::<Uuid>).bind(None::<Uuid>).bind(action).bind(target);
        q.bind(json!({})).execute(&old).await.unwrap();
    };
    let hook = "https://erp.example:8443/hooks/t0ken?key=t0ken";
    for (action, target) in [("partner.create", "https://erp.example/a"), ("webhook.set", hook), ("webhook.delete", "")]
    {
        entry(action, target).await;
    }
    migrate("audit_begins", None).await;
    let (cert, key) = peppol::testpki::self_signed("POP000001");
    let dir = std::env::temp_dir().join(format!("asp-audit-{}.json", Uuid::new_v4()));
    std::fs::write(&dir, "{}").unwrap();
    let cfg = config(&cert, &key, "http://127.0.0.1:9/as4", dir.to_str().unwrap());
    let st = AppState::with_pool(cfg, old.clone()).unwrap();
    let said = async |known: Option<String>| verify_with(&st, known.as_deref()).await;
    let empty = said(None).await.unwrap();
    assert!(empty.contains("0 entries, every one there"), "{empty}");
    assert_eq!(said(Some(head(&empty))).await, Ok(empty), "the head of an empty chain");
    command(&st, "client-create", &["Falcon Trading"]).await.unwrap();
    let begun = said(None).await.unwrap();
    assert!(
        begun.starts_with("the chain begins at 2")
            && begun.contains(" the 3 entries from before ")
            && begun.contains("\n1 entries, every one"),
        "{begun}"
    );
    // Its nodes go on writing during the upgrade. Of a webhook's address the host is left, before anybody seals it.
    entry("webhook.set", "https://erp.example?t0ken").await;
    command(&st, "client-create", &["Oasis Retail"]).await.unwrap();
    let hooks = "SELECT string_agg(target, ' ' ORDER BY id) FROM audit_log WHERE target LIKE 'https:%'";
    let hooks: String = sqlx::query_scalar(hooks).fetch_one(&old).await.unwrap();
    assert_eq!(hooks, "https://erp.example/a https://erp.example:8443 https://erp.example");
    let during = said(None).await.unwrap_err();
    assert!(during.contains(", webhook.set by operator)") && said(Some(head(&during))).await.is_ok(), "{during}");
    // One put in among them since then has a row in the chain, or is counted.
    sqlx::raw_sql("INSERT INTO audit_log (id, actor, action) VALUES (0, 'operator', 'client.create')")
        .execute(&st.db)
        .await
        .unwrap();
    assert!(said(None).await.unwrap_err().contains("not sealed by who wrote it: no place in the chain (id 0, "));
    std::fs::remove_file(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_at_the_same_moment_make_one_chain() {
    let env = need_db!(setup("audit_at_once").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let mut clients = vec![];
    for n in 0..8 {
        let id = op(&env, "client-create", &[&format!("Client {n}"), "production", &partner.to_string()]).await;
        clients.push((env.key(id.parse().unwrap(), ALL).await, id));
    }
    // Each client by its own key and by its partner's, the operator, and a node of the release before.
    for suspend in ["suspend", "reactivate"].repeat(4) {
        let calls = clients.iter().map(async |(key, id)| {
            let (suspend, id) = (format!("/v1/partner/clients/{id}/{suspend}"), [id.as_str()]);
            let (own, theirs, (), _) = tokio::join!(
                env.call(key, M::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))),
                env.call(&pkey, M::POST, &suspend, None),
                of_2_0(&env, "key.create"),
                op(&env, "key-create", &id),
            );
            // (401: its partner has just suspended it.)
            assert!(matches!(own.0, 200 | 401) && theirs.0 == 200, "{own:?} {theirs:?}");
        });
        futures_util::future::join_all(calls).await;
    }
    op(&env, "partner-set", &[&partner.to_string(), "production", "off"]).await;
    assert_eq!(env.count("SELECT count(*) FROM audit_chain WHERE n IS NULL").await, 0);
    let entries = env.count("SELECT count(*) FROM audit_log").await;
    assert_eq!(env.count("SELECT max(n) FROM audit_chain").await, entries);
    let said = verify(&env, None).await.unwrap_err();
    let (late, others): (Vec<&str>, Vec<&str>) =
        said.lines().partition(|l| l.starts_with("not sealed by who wrote it: entry "));
    assert_eq!((late.len(), others.len()), (64, 1), "only those of the release before, each of them: {said}");
    assert!(verify(&env, Some(&head(&said))).await.is_ok(), "{said}");
}

/// The host of a node vanished in the moment in which it was adding to the chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_that_cannot_be_sealed_is_not_made() {
    let env = need_db!(setup("audit_stuck").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let mut gone = env.st.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM audit_head FOR UPDATE").execute(&mut *gone).await.unwrap();
    let (hook, export) = (json!({ "url": env.hook_url }), format!("/v1/archive/export?{}", around_now()));
    let change = || env.call(&key, M::PUT, "/v1/webhook", Some(hook.clone()));
    // Nor does an archive go out that nobody would know of. (One of the changes waits for what the other has locked.)
    let reads = command(&env.st, "partner-list", &[]);
    let calls = tokio::join!(change(), change(), env.get(&key, &export), reads);
    for (code, v) in [calls.0, calls.1, calls.2] {
        assert_eq!((code, v["error"].as_str()), (503, Some("unavailable")), "{v}");
    }
    assert_eq!(calls.3, Ok(()), "what only reads waits for nobody");
    assert_eq!(env.get(&key, "/v1/me").await.1["webhook_url"], Value::Null, "nothing was changed");
    drop(gone);
    assert_eq!(change().await.0, 200);
    assert_eq!(entries(&env).await.len(), 1);
    verify(&env, None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_export_has_every_entry_of_its_days_once_with_its_seal() {
    let env = need_db!(setup("audit_export").await);
    six(&env).await;
    let many = "INSERT INTO audit_log (at, actor, action, detail)
                SELECT now() - interval '2 days', 'operator', 'old', jsonb_build_object('n', n)
                  FROM generate_series(1, 2100) n";
    sql(&env, many).await;
    let days = |from: i64, to: i64| {
        let today = time::OffsetDateTime::now_utc().replace_time(time::Time::MIDNIGHT);
        (today + time::Duration::days(from), today + time::Duration::days(to))
    };
    let export = async |(from, to)| {
        let (mut all, mut after): (Vec<Value>, i64) = (vec![], 0);
        loop {
            let page = audit::page(&env.st, from, to, after).await.unwrap();
            let Some((last, _)) = page.last() else { return all };
            after = *last;
            all.extend(page.iter().map(|(_, line)| serde_json::from_str::<Value>(line).unwrap()));
        }
    };
    // (Midnight may pass meanwhile.)
    let recent = export(days(-1, 3)).await;
    assert_eq!(recent.len(), 6);
    let first = &recent[0];
    assert_eq!((&first["n"], &first["late"], &first["action"]), (&json!(1), &json!(false), &json!("partner.create")));
    assert_eq!((&first["actor"], &first["detail"]), (&json!("operator"), &json!({ "name": "Desert ERP" })));
    assert_eq!(first["target"], first["partner_id"]);
    assert_eq!(first["mac"].as_str().map(str::len), Some(64));
    let ids: BTreeSet<i64> = export(days(-4, 3)).await.iter().map(|e| e["id"].as_i64().unwrap()).collect();
    assert_eq!(ids.len(), 2106);
    assert_eq!(export(days(-4, -3)).await.len(), 0);
}

/// Measurement, not a check (docs/ARCHITECTURE.md, "The audit log"): how long a change by a client's key takes with its
/// entry sealed, alone and with 32 at a time, beside the same transaction without the seal; and `audit-verify` of 200
/// 000 entries.
/// `cargo test -p fiscenvo-asp --release --test audit -- --ignored --nocapture sealed_changes_a_second`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; run explicitly"]
async fn sealed_changes_a_second() {
    let env = need_db!(setup_with("audit_measure", |c| c.cluster.db_max_connections = 40).await);
    let st = AppState::with_pool((*env.st.cfg).clone(), pool("audit_measure").await).unwrap();
    let change = async |sealed: bool| {
        let mut tx = st.db.begin().await.unwrap();
        let detail = json!({ "identifier": SELLER, "evidence": false });
        let target = "7d0ab64a-0f2c-4c5b-9d9f-0e6b0f8f5a11";
        fiscenvo_asp::partner::audit(&mut tx, "key:0123456789ab", None, None, "participant.submit", target, detail)
            .await
            .unwrap();
        if sealed { audit::commit(tx, &st).await.unwrap() } else { tx.commit().await.unwrap() }
    };
    for (at_once, sealed) in [(1, false), (1, true), (32, false), (32, true)] {
        let started = std::time::Instant::now();
        let took: Vec<Duration> = futures_util::future::join_all((0..at_once).map(async |_| {
            let mut took = vec![];
            for _ in 0..3200 / at_once {
                let one = std::time::Instant::now();
                change(sealed).await;
                took.push(one.elapsed());
            }
            took
        }))
        .await
        .concat();
        let (mut took, secs) = (took, started.elapsed().as_secs_f64());
        took.sort();
        let of = |share: f64| took[(took.len() as f64 * share) as usize].as_secs_f64() * 1000.0;
        let kind = if sealed { "sealed" } else { "not sealed" };
        println!(
            "{at_once} at a time, {kind}: {:.0}/s, median {:.2} ms, p95 {:.2} ms",
            took.len() as f64 / secs,
            of(0.5),
            of(0.95)
        );
        sql(&env, "DELETE FROM audit_chain WHERE n IS NULL").await;
    }
    let many = "INSERT INTO audit_log (actor, action, target, detail)
                SELECT 'operator:Jane Doe', 'key.create', md5(n::text), jsonb_build_object('n', n)
                  FROM generate_series(1, 200000) n";
    sql(&env, many).await;
    let started = std::time::Instant::now();
    while env.count("SELECT count(*) FROM audit_chain WHERE n IS NULL").await > 0 {
        change(true).await;
    }
    println!("200 000 entries of others sealed in {:.1} s", started.elapsed().as_secs_f64());
    let started = std::time::Instant::now();
    let said = verify(&env, None).await.unwrap_err();
    println!("checked in {:.1} s: {}", started.elapsed().as_secs_f64(), said.lines().rev().nth(1).unwrap());
    for (whose, id) in [("person", "Jane Doe"), ("person", "nobody"), ("document", &Uuid::new_v4().to_string())] {
        let started = std::time::Instant::now();
        audit::cli(&env.st, "audit-log", &[whose.into(), id.into()]).await.unwrap();
        println!("audit-log {whose} {id}: {:.0} ms", started.elapsed().as_secs_f64() * 1000.0);
    }
}
