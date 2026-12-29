//! The register of end users (`asp::end_user`, docs/OPERATIONS.md "Who your end users are"): in production nobody is
//! published before the record is complete and checked; those from before stay on the network and are on the
//! operator's list; a change and a year make a new check due; the record is sealed, and an authority gets all of it.
//! The migration of a participant, with the SML: sml_emulator.rs.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use common::*;
use fiscenvo_asp::config::Stage;
use reqwest::Method as M;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const EVERY_ITEM: &str =
    "legal_id, legal_name, address, contact, proof_of_ownership, signatory, intermediaries, consent, agreement_date";

/// A complete record, as the client gives it.
fn complete() -> Value {
    json!({
        "legal_id": { "type": "trade licence", "value": "CN-1234567" },
        "legal_name": "Falcon Holding L.L.C",
        "address": { "text": "Office 512, Sheikh Zayed Road", "territory": "Dubai", "country": "AE" },
        "contact": { "name": "Mariam Haddad", "email": "mariam@falcon.example", "phone": "+971 4 000 0000" },
        "proof_of_ownership": "Confirmed from the address in the commercial register",
        "signatory": { "name": "Ahmed Al Mansoori", "authority": "Manager, by the trade licence" },
        "intermediaries": [],
        "consent": { "text": "Terms 2026-10, clause 4", "given_on": "2026-12-01", "given_by": "Ahmed Al Mansoori" },
        "agreement_date": "2026-12-01"
    })
}

async fn production(schema: &str) -> Option<Env> {
    setup_with(schema, |c| (c.stage, c.operator) = (Stage::Production, Some("Omar Said".into()))).await
}

async fn command(env: &Env, cmd: &str, args: &[&str]) -> Result<(), String> {
    fiscenvo_asp::cli::command(&env.st, cmd, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).await
}

/// What a command of the register prints.
async fn said(env: &Env, cmd: &str, args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let (actor, args) = fiscenvo_asp::cli::actor(&env.st, cmd, &args)?;
    fiscenvo_asp::end_user::cli(&env.st, cmd, &args, &actor).await
}

async fn change(env: &Env, key: &str, id: &str, body: Value) -> (u16, Value) {
    env.call(key, M::PATCH, &format!("/v1/participants/{id}/end-user"), Some(body)).await
}

/// The number of the present version of a record.
async fn version(env: &Env, id: &str) -> String {
    let sql = "SELECT max(n)::text FROM end_user_history WHERE participant_id = $1::uuid AND event = 'record'";
    sqlx::query_scalar(sql).bind(id).fetch_one(&env.st.db).await.unwrap()
}

/// (asp_end_users_incomplete, asp_end_users_due) as a worker exports them.
async fn gauges(env: &Env) -> (i64, i64) {
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(env.st.clone()));
    let text = env.http.get(format!("{ops}/metrics")).send().await.unwrap().text().await.unwrap();
    let value = |name: &str| {
        let line = text.lines().find(|l| l.starts_with(&format!("{name} "))).unwrap_or_else(|| panic!("no {name}"));
        line.split(' ').nth(1).unwrap().parse().unwrap()
    };
    (value("asp_end_users_incomplete"), value("asp_end_users_due"))
}

/// The day `n` days from now.
fn day(n: i64) -> String {
    (OffsetDateTime::now_utc() + Duration::days(n)).date().to_string()
}

fn time(v: &Value) -> OffsetDateTime {
    OffsetDateTime::parse(v.as_str().unwrap(), &time::format_description::well_known::Rfc3339).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_production_nobody_is_published_before_the_record_is_complete_and_checked() {
    let env = need_db!(production("eu_gate").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let claim = json!({ "identifier": SELLER, "name": "Falcon",
                        "end_user": { "legal_name": "Falcon Holding L.L.C", "intermediaries": [] } });
    let (code, p) = env.call(&key, M::POST, "/v1/participants", Some(claim)).await;
    assert_eq!((code, p["status"].as_str()), (201, Some("unverified")), "{p}");
    let missing = "legal_id, address, contact, proof_of_ownership, signatory, consent, agreement_date";
    let status = &p["end_user_status"];
    assert_eq!(status["missing"], json!(missing.split(", ").collect::<Vec<_>>()));
    assert_eq!((&status["checked_at"], &status["check_due"]), (&Value::Null, &Value::Null));
    let id = p["id"].as_str().unwrap();

    // Neither the operator's word nor a register replaces what is missing; the refusal and the list of claims name it.
    assert!(op(&env, "participant-pending", &[]).await.ends_with(&format!("\trecord 1 lacks {missing}")));
    for args in [vec![id], vec![id, "--against", "EmaraTax"]] {
        let e = command(&env, "participant-verify", &args).await.unwrap_err();
        assert!(e.contains(&format!("lacks {missing}:")), "{e}");
    }
    let (code, p) = change(&env, &key, id, complete()).await;
    assert_eq!((code, &p["end_user_status"]["missing"]), (200, &json!([])), "{p}");
    assert!(op(&env, "participant-pending", &[]).await.ends_with("\trecord 2 complete"));
    // Complete, and nobody has compared it with anything.
    let e = command(&env, "participant-verify", &[id]).await.unwrap_err();
    assert!(e.contains("--against <register or document>"), "{e}");
    for bad in [
        &[id, "--against"][..],
        &[id, "--against", " "],
        &[id, "--agianst", "EmaraTax"],
        &[id, "EmaraTax"],
        &[id, "--against", "EmaraTax", "--record"],
        &[id, "--against", "EmaraTax", "--record", "two"],
    ] {
        assert!(command(&env, "participant-verify", bad).await.is_err(), "{bad:?}");
    }
    // Which version was compared: not the one from before the client completed it.
    let e = command(&env, "participant-verify", &[id, "--against", "EmaraTax"]).await.unwrap_err();
    assert!(e.contains("--record <n>"), "{e}");
    let e = command(&env, "participant-verify", &[id, "--against", "EmaraTax", "--record", "1"]).await.unwrap_err();
    assert!(e.contains("another version than 1"), "{e}");
    assert_eq!(env.get(&key, &format!("/v1/participants/{id}")).await.1["status"], "unverified");
    let traces = "SELECT (SELECT count(*) FROM jobs) + (SELECT count(*) FROM end_user_history WHERE event = 'check')";
    assert_eq!(env.count(traces).await, 0, "a refusal leaves nothing");

    let against = [id, "--record", "2", "--by", "Jane Doe", "--against", "EmaraTax, TIN certificate"];
    command(&env, "participant-verify", &against).await.unwrap();
    let (_, p) = env.get(&key, &format!("/v1/participants/{id}")).await;
    assert_eq!(p["status"], "pending", "{p}");
    let (checked, due) = (time(&p["end_user_status"]["checked_at"]), time(&p["end_user_status"]["check_due"]));
    assert!((365..=366).contains(&(due - checked).whole_days()), "{checked} {due}");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'smp_register'").await, 1);
    // Who did it is in the audit log; what the record says is not.
    let entries: Vec<(String, String)> =
        sqlx::query_as("SELECT actor, action FROM audit_log ORDER BY id").fetch_all(&env.st.db).await.unwrap();
    let key_id = format!("key:{}", &key[5..17]);
    let entries: Vec<(&str, &str)> = entries.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let by = "operator:Jane Doe";
    assert_eq!(
        entries,
        [
            (key_id.as_str(), "participant.submit"),
            (key_id.as_str(), "end_user.change"),
            (key_id.as_str(), "end_user.change"),
            (by, "end_user.check"),
            (by, "participant.verify")
        ]
    );
}

/// The SML was down for longer than the attempts last: the operator has checked the company the day before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_registration_is_repeated_as_long_as_its_check_stands() {
    let env = need_db!(production("eu_failed").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await.to_string();
    let fails = async || {
        sqlx::query("UPDATE participants SET status = 'failed'").execute(&env.st.db).await.unwrap();
    };
    change(&env, &key, &id, complete()).await;
    fails().await;
    // A day that the operator has set is no check.
    said(&env, "end-users-deadline", &[&day(200)]).await.unwrap();
    assert!(command(&env, "participant-verify", &[&id]).await.unwrap_err().contains("--against"));
    said(&env, "participant-checked", &[&id, "--against", "EmaraTax", "--record", "1"]).await.unwrap();
    command(&env, "participant-verify", &[&id]).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM end_user_history WHERE event = 'check'").await, 1);
    // The company has moved since: that is to be checked first.
    fails().await;
    change(&env, &key, &id, json!({ "address": { "country": "ae", "territory": " Sharjah " } })).await;
    assert!(command(&env, "participant-verify", &[&id]).await.unwrap_err().contains("--against"));
    let record = version(&env, &id).await;
    command(&env, "participant-verify", &[&id, "--against", "EmaraTax", "--record", &record]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_test_stage_and_the_sandbox_wait_for_nothing() {
    let env = need_db!(setup("eu_test_stage").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let claim = json!({ "identifier": SELLER, "name": "Falcon" });
    let (_, p) = env.call(&key, M::POST, "/v1/participants", Some(claim)).await;
    let id = p["id"].as_str().unwrap();
    assert_eq!(p["end_user_status"]["missing"], json!(EVERY_ITEM.split(", ").collect::<Vec<_>>()));
    command(&env, "participant-verify", &[id]).await.unwrap();
    env.until("registered", async || {
        env.get(&key, &format!("/v1/participants/{id}")).await.1["status"] == "registered"
    })
    .await;
    assert_eq!(gauges(&env).await, (0, 0), "no alert in the test stage");
    // A sandbox company tries the calls out; nobody ever checks it.
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, sandbox) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let (_, list) = env.get(&sandbox, "/v1/participants").await;
    let mine = list["items"][0]["id"].as_str().unwrap();
    let mut record = complete();
    record["intermediaries"] =
        json!([{ "legal_id": { "type": "VAT number", "value": "1" }, "legal_name": "Desert ERP", "country": "AE" }]);
    let (code, p) = change(&env, &sandbox, mine, record).await;
    assert_eq!((code, &p["status"], &p["end_user_status"]["missing"]), (200, &json!("registered"), &json!([])), "{p}");
    let refused = said(&env, "participant-checked", &[mine, "--against", "EmaraTax"]).await.unwrap_err();
    assert!(refused.contains("no participant with this id was taken on"), "{refused}");
    assert!(!said(&env, "end-users-due", &[]).await.unwrap().contains(mine));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn those_from_before_stay_on_the_network_and_are_on_the_operators_list_until_they_are_checked() {
    // A database of the release before, with a registered participant and a claim, gets the register.
    let old = need_db!(empty_db("eu_upgrade").await);
    migrate("eu_upgrade", Some(51)).await;
    let client = Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name) VALUES ($1, 'Falcon Trading')")
        .bind(client)
        .execute(&old)
        .await
        .unwrap();
    for (value, status) in [(SELLER, "registered"), (BUYER, "unverified")] {
        let claim = "INSERT INTO participants (id, client_id, scheme, value, name, status)
                     VALUES ($1, $2, '0235', $3, 'n', $4)";
        sqlx::query(claim).bind(Uuid::new_v4()).bind(client).bind(value).bind(status).execute(&old).await.unwrap();
    }
    migrate("eu_upgrade", None).await;
    let kept: Vec<(String, Vec<String>, bool)> = sqlx::query_as(
        "SELECT status, end_user_items, checked_at IS NULL AND check_due IS NULL FROM participants ORDER BY value",
    )
    .fetch_all(&old)
    .await
    .unwrap();
    assert_eq!(kept, [("registered".into(), vec![], true), ("unverified".into(), vec![], true)]);

    // `Env::registered` writes what a node of that release writes, during the upgrade too.
    let env = need_db!(production("eu_before").await);
    let ((_, key), (b, bkey)) = env.seller_and_buyer().await;
    let (_, list) = env.get(&key, "/v1/participants").await;
    let id = list["items"][0]["id"].as_str().unwrap();
    assert_eq!(gauges(&env).await, (2, 2));
    let due = said(&env, "end-users-due", &[]).await.unwrap();
    let mine = due.lines().find(|l| l.starts_with(id)).unwrap();
    for part in [
        SELLER,
        "(Falcon Trading)",
        "registered",
        "check due now, never checked",
        &format!("record lacks {EVERY_ITEM}"),
    ] {
        assert!(mine.contains(part), "{part}: {mine}");
    }
    let (code, d) = env.submit(&key, &invoice(1), None).await;
    assert_eq!(code, 202, "it sends as before: {d}");

    // The operator gives them time, no more than the regulation does.
    assert!(said(&env, "end-users-deadline", &[&day(400)]).await.unwrap_err().contains("once a year"));
    assert!(said(&env, "end-users-deadline", &["soon"]).await.unwrap_err().contains("YYYY-MM-DD"));
    let deadline = day(60);
    let set = said(&env, "end-users-deadline", &[&deadline, "--by", "Jane Doe"]).await.unwrap();
    assert!(set.starts_with("2 participants") && set.ends_with(&deadline), "{set}");
    assert_eq!(gauges(&env).await, (2, 0));
    let due = said(&env, "end-users-due", &[]).await.unwrap();
    assert_eq!(due.matches(&format!("\tcheck due {deadline}")).count(), 2, "{due}");

    // Completing the record early costs nobody the time that is left; without that no check is recorded.
    let refused = said(&env, "participant-checked", &[id, "--against", "EmaraTax"]).await.unwrap_err();
    assert!(refused.contains(&format!("lacks {EVERY_ITEM}:")), "{refused}");
    let (code, p) = change(&env, &key, id, complete()).await;
    let day_of_the_check = time(&p["end_user_status"]["check_due"]).date().to_string();
    assert_eq!((code, &day_of_the_check), (200, &deadline), "{p}");
    assert_eq!(gauges(&env).await, (1, 0));
    // An authority may ask before that day: nobody has checked it yet, and only the operator's list says so.
    let listed = async || {
        let due = said(&env, "end-users-due", &[]).await.unwrap();
        due.lines().find(|l| l.starts_with(id)).map(str::to_string)
    };
    let unchecked = format!("\tcheck due {deadline}T00:00:00Z, never checked\trecord complete");
    assert!(listed().await.is_some_and(|line| line.ends_with(&unchecked)), "{:?}", listed().await);
    let e = said(&env, "participant-checked", &[id]).await.unwrap_err();
    assert!(e.contains("--against"), "{e}");
    said(&env, "participant-checked", &[id, "--against", "EmaraTax", "--record", "1"]).await.unwrap();
    assert_eq!(listed().await, None);
    // Another deadline moves only those whom nobody has checked; the day has come.
    assert!(said(&env, "end-users-deadline", &[&day(0)]).await.unwrap().starts_with("1 participants"));
    assert_eq!(gauges(&env).await, (1, 1));
    let (_, p) = env.get(&key, &format!("/v1/participants/{id}")).await;
    assert!(time(&p["end_user_status"]["check_due"]) > OffsetDateTime::now_utc() + Duration::days(360), "{p}");
    // Who has left is nobody's to check; who is only about to leave, or cannot, still receives invoices (a national SMP
    // names us for as long as that takes).
    let becomes = async |status: &str| {
        let sql = "UPDATE participants SET status = $2 WHERE client_id = $1";
        sqlx::query(sql).bind(b).bind(status).execute(&env.st.db).await.unwrap();
        (gauges(&env).await, said(&env, "end-users-due", &[]).await.unwrap().lines().count())
    };
    let buyer: String = sqlx::query_scalar("SELECT id::text FROM participants WHERE client_id = $1")
        .bind(b)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    for status in ["deleting", "delete_failed"] {
        assert_eq!(becomes(status).await, ((1, 1), 1), "{status}");
        let mut given = complete();
        given["legal_name"] = json!(status);
        let (code, p) = change(&env, &bkey, &buyer, given).await;
        assert_eq!((code, p["status"].as_str()), (200, Some(status)), "{p}");
        let checked = [buyer.as_str(), "--against", "EmaraTax", "--record", &version(&env, &buyer).await];
        said(&env, "participant-checked", &checked).await.unwrap();
        assert_eq!(becomes(status).await, ((0, 0), 0), "{status}");
        let undo =
            "UPDATE participants SET end_user_items = '{}', checked_at = NULL, check_due = NULL WHERE client_id = $1";
        sqlx::query(undo).bind(b).execute(&env.st.db).await.unwrap();
    }
    assert_eq!(becomes("deleted").await, ((0, 0), 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_and_a_year_make_a_check_due_and_take_nobody_off_the_network() {
    let env = need_db!(production("eu_again").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await.to_string();
    let since = "SELECT extract(epoch FROM updated_at)::bigint FROM participants";
    let registered = env.count(since).await;
    sqlx::query("UPDATE participants SET updated_at = updated_at - interval '1 day'")
        .execute(&env.st.db)
        .await
        .unwrap();
    change(&env, &key, &id, complete()).await;
    said(&env, "participant-checked", &[&id, "--against", "EmaraTax", "--record", "1"]).await.unwrap();
    assert_eq!((gauges(&env).await, said(&env, "end-users-due", &[]).await.unwrap()), ((0, 0), String::new()));

    // The same again (a retry, a nightly export) is no change; another contact is.
    let versions = "SELECT count(*) FROM end_user_history WHERE event = 'record'";
    let (_, same) = change(&env, &key, &id, json!({ "contact": complete()["contact"], "consent": null })).await;
    assert!(time(&same["end_user_status"]["check_due"]) > OffsetDateTime::now_utc() + Duration::days(360), "{same}");
    assert_eq!(env.count(versions).await, 1);
    let (code, p) = change(&env, &key, &id, json!({ "contact": { "name": "Omar Said", "phone": "+971 4 1" } })).await;
    assert_eq!((code, p["status"].as_str()), (200, Some("registered")), "{p}");
    assert!(time(&p["end_user_status"]["check_due"]) <= OffsetDateTime::now_utc(), "{p}");
    assert!(p["end_user_status"]["checked_at"].is_string(), "the last check stays: {p}");
    assert_eq!((env.count(versions).await, gauges(&env).await), (2, (0, 1)));
    assert_eq!(env.count(since).await, registered - 86_400, "the SML's daily check still looks it up");
    assert_eq!(env.submit(&key, &invoice(1), None).await.0, 202);
    // An item takes the place of the stored one whole; the others are as they were.
    let (_, u) = env.get(&key, &format!("/v1/participants/{id}/end-user")).await;
    let mut expected = complete();
    expected["contact"] = json!({ "name": "Omar Said", "phone": "+971 4 1" });
    assert_eq!(u["record"], expected);

    let checked = [id.as_str(), "--against", "EmaraTax", "--record", &version(&env, &id).await];
    let checked = said(&env, "participant-checked", &checked).await.unwrap();
    let version = u["history"][2]["at"].as_str().unwrap();
    assert!(checked.starts_with(&format!("the record of {version} checked against EmaraTax")), "{checked}");
    assert_eq!(gauges(&env).await, (0, 0));
    // Eleven months later it is on the list, a month after that it is due.
    let later = async |days: i32| {
        let sql = "UPDATE participants SET checked_at = checked_at - make_interval(days => $1),
                                           check_due = check_due - make_interval(days => $1)";
        sqlx::query(sql).bind(days).execute(&env.st.db).await.unwrap();
        (gauges(&env).await, said(&env, "end-users-due", &[]).await.unwrap())
    };
    assert_eq!(later(330).await, ((0, 0), String::new()));
    let (counted, list) = later(10).await;
    assert!(counted == (0, 0) && list.starts_with(&id) && list.ends_with("\trecord complete"), "{counted:?} {list}");
    assert_eq!(later(27).await.0, (0, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_record_is_sealed_and_an_authority_gets_all_of_it() {
    let env = need_db!(production("eu_evidence").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await.to_string();
    let branch = env.registered(client, "0235:1002222222").await.to_string();
    change(&env, &key, &id, json!({ "legal_name": "Falcon L.L.C" })).await;
    change(&env, &key, &id, complete()).await;
    // The operator's command says which version it has printed; a check names it.
    assert!(said(&env, "end-user-evidence", &[&id]).await.unwrap().contains("; record 2 complete\n"));
    let checked = [id.as_str(), "--against", "EmaraTax, 27 December", "--record", "2", "--by", "Jane Doe"];
    said(&env, "participant-checked", &checked).await.unwrap();

    // Nothing of it in clear anywhere in the database.
    for table in ["end_user_history", "participants", "audit_log"] {
        let dump = format!("SELECT coalesce(string_agg(t::text, ' '), '') FROM {table} t");
        let dump: String = sqlx::query_scalar(sqlx::AssertSqlSafe(dump)).fetch_one(&env.st.db).await.unwrap();
        for secret in ["Holding", "CN-1234567", "Haddad", "mariam@", "Mansoori", "Sheikh", "27 December"] {
            assert!(!dump.contains(secret), "{secret} in {table}: {dump}");
        }
    }

    let printed = said(&env, "end-user-evidence", &[&id]).await.unwrap();
    for line in [
        &format!("End user of {SELLER} (participant {id}, registered)"),
        "1. Legal identifier: type trade licence, value CN-1234567",
        "2. Legal name: Falcon Holding L.L.C",
        "3. Legal address: country AE, territory Dubai, text Office 512, Sheikh Zayed Road",
        "4. Receives and sends:\n     peppol-doctype-wildcard::urn:oasis",
        "5. Identifiers here, with the name behind each:\n     0235:1001234567  Test company (registered)\n     0235:1002222222",
        "6. Contact: email mariam@falcon.example, name Mariam Haddad, phone +971 4 000 0000",
        "7. Proof of ownership: Confirmed from the address in the commercial register",
        "   Signatory: authority Manager, by the trade licence, name Ahmed Al Mansoori",
        "8. Intermediaries: none",
        "   Consent: given_by Ahmed Al Mansoori, given_on 2026-12-01, text Terms 2026-10, clause 4",
        "   Agreement date: 2026-12-01",
        "; record 2 complete\n",
        "  operator:Jane Doe  check: against EmaraTax, 27 December",
        &format!("  key:{}  record: legal_name Falcon L.L.C\n", &key[5..17]),
    ] {
        assert!(printed.contains(line), "{line:?} is not in\n{printed}");
    }
    // What the service exchanges now, and not what else the participant was registered with.
    let more = "UPDATE participants SET specifications = '{pint-ae,bis-billing-3}'";
    sqlx::query(more).execute(&env.st.db).await.unwrap();
    let item_4 =
        |evidence: &str| evidence.split_once("4. Receives").unwrap().1.split_once("5. Ident").unwrap().0.to_string();
    assert_eq!(item_4(&said(&env, "end-user-evidence", &[&id]).await.unwrap()), item_4(&printed));
    let leaves = "UPDATE participants SET status = $1 WHERE id = $2::uuid";
    let gone = "4. Neither receives nor sends any more, and was set up for:\n";
    for (status, does) in [("deleting", gone), ("deleted", gone), ("registered", "4. Receives and sends:\n")] {
        sqlx::query(leaves).bind(status).bind(&id).execute(&env.st.db).await.unwrap();
        assert!(said(&env, "end-user-evidence", &[&id]).await.unwrap().contains(does), "{status}");
    }

    let nothing = said(&env, "end-user-evidence", &[&branch]).await.unwrap();
    assert!(
        nothing.contains("2. Legal name: MISSING") && nothing.contains("Last check: never; next: due now"),
        "{nothing}"
    );
    assert!(said(&env, "end-user-evidence", &[&Uuid::new_v4().to_string()]).await.is_err());

    // The company reads its own, with who gave and checked it, and not which of the operator's people that was.
    let (code, own) = env.get(&key, &format!("/v1/participants/{id}/end-user")).await;
    assert_eq!((code, &own["record"], &own["missing"]), (200, &complete(), &json!([])), "{own}");
    let history: Vec<(&str, &str)> = own["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["by"].as_str().unwrap(), e["event"].as_str().unwrap()))
        .collect();
    assert_eq!(history, [("client", "record"), ("client", "record"), ("operator", "check")]);
    assert_eq!(own["history"][0]["record"], json!({ "legal_name": "Falcon L.L.C" }));
    assert_eq!(own["history"][2]["against"], "EmaraTax, 27 December");
    assert!(!own.to_string().contains("Jane"), "{own}");

    // A version moved to another participant, or damaged, is no record: neither answer passes it off as an empty one.
    change(&env, &key, &branch, json!({ "legal_name": "Branch" })).await;
    let moved = "UPDATE end_user_history h SET content = o.content FROM end_user_history o
                  WHERE h.participant_id = $1 AND o.participant_id <> $1 AND o.event = 'record'";
    sqlx::query(moved).bind(Uuid::parse_str(&branch).unwrap()).execute(&env.st.db).await.unwrap();
    let e = said(&env, "end-user-evidence", &[&branch]).await.unwrap_err();
    assert!(e.contains("cannot be decrypted"), "{e}");
    assert_eq!(env.get(&key, &format!("/v1/participants/{branch}/end-user")).await.0, 500);
    assert_eq!(change(&env, &key, &branch, json!({ "legal_name": "Again" })).await.0, 500, "nor writes over it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_does_not_fit_is_refused_by_name_and_stores_nothing() {
    let env = need_db!(setup("eu_values").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await.to_string();
    let intermediary =
        json!({ "legal_id": { "type": "VAT number", "value": "1" }, "legal_name": "ERP", "country": "AE" });
    let mut foreign = intermediary.clone();
    foreign["country"] = json!("XX");
    for (body, code, mentions) in [
        (json!({ "legal_name": " " }), 400, "end_user.legal_name is 1 to 1000 bytes"),
        (json!({ "legal_name": "a\u{0}b" }), 400, "end_user.legal_name"),
        (json!({ "proof_of_ownership": "x".repeat(1001) }), 400, "end_user.proof_of_ownership is 1 to 1000 bytes"),
        (json!({ "address": { "country": "Emirates" } }), 400, "end_user.address.country must be an ISO 3166-1"),
        (json!({ "address": { "territory": "Dubai" } }), 422, "country"),
        (json!({ "agreement_date": "01.12.2026" }), 400, "end_user.agreement_date must be a day"),
        (json!({ "agreement_date": day(3) }), 400, "not in the future"),
        (
            json!({ "consent": { "text": "t", "given_on": "2026-02-30", "given_by": "x" } }),
            400,
            "end_user.consent.given_on",
        ),
        (json!({ "consent": { "text": "t", "given_by": "x" } }), 422, "given_on"),
        (json!({ "contact": { "name": "Mariam" } }), 400, "end_user.contact needs an email or a phone"),
        (json!({ "contact": { "name": "Mariam", "email": "at home" } }), 400, "end_user.contact.email"),
        (json!({ "legal_id": "CN-1" }), 422, "legal_id"),
        (json!({ "intermediaries": [intermediary, foreign] }), 400, "end_user.intermediaries[1].country"),
        (json!({ "intermediaries": vec![intermediary.clone(); 11] }), 400, "at most 10"),
        (json!({ "checked_at": "2026-12-01" }), 422, "checked_at"),
        (json!([]), 422, "EndUser"),
    ] {
        let (status, v) = change(&env, &key, &id, body.clone()).await;
        assert!(status == code && v["message"].as_str().unwrap().contains(mentions), "{body}: {status} {v}");
        let claim = json!({ "identifier": "0235:1003333333", "name": "x", "end_user": body });
        assert_eq!(env.call(&key, M::POST, "/v1/participants", Some(claim)).await.0, code, "{body}");
    }
    let stored =
        "SELECT (SELECT count(*) FROM end_user_history) + (SELECT count(*) FROM participants WHERE value LIKE '%333')";
    assert_eq!(env.count(stored).await, 0, "a claim with a bad record is no claim");
    // Texts are trimmed and kept as they are, codes in upper case.
    let odd = "Robert'); DROP TABLE participants;--";
    change(&env, &key, &id, json!({ "legal_name": format!(" {odd} "), "address": { "country": " ae " } })).await;
    let (_, u) = env.get(&key, &format!("/v1/participants/{id}/end-user")).await;
    assert_eq!(u["record"], json!({ "legal_name": odd, "address": { "country": "AE" } }));
    // It is tomorrow already east of here.
    assert_eq!(change(&env, &key, &id, json!({ "agreement_date": day(1) })).await.0, 200);
    // Australia and New Zealand want both ways to reach somebody.
    sqlx::query("UPDATE participants SET country = 'AU'").execute(&env.st.db).await.unwrap();
    let mut contact = json!({ "contact": { "name": "Mia", "email": "mia@falcon.example" } });
    let (code, v) = change(&env, &key, &id, contact.clone()).await;
    assert!(code == 400 && v["message"].as_str().unwrap().contains("in Australia and New Zealand both"), "{v}");
    contact["contact"]["phone"] = json!("+61 2 0000 0000");
    assert_eq!(change(&env, &key, &id, contact).await.0, 200);
    // Whoever has left has no record to change.
    sqlx::query("UPDATE participants SET status = 'deleted'").execute(&env.st.db).await.unwrap();
    assert_eq!(change(&env, &key, &id, json!({ "legal_name": "x" })).await.0, 404);
    assert_eq!(env.get(&key, &format!("/v1/participants/{id}/end-user")).await.0, 200, "it can be read");
}

/// The client changes it at the moment in which the operator says that it was compared: whoever comes second sees the
/// other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_check_is_of_the_version_that_somebody_has_looked_at() {
    let env = need_db!(production("eu_looked_at").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await;
    let one = id.to_string();
    change(&env, &key, &one, complete()).await;
    let path = format!("/v1/participants/{one}/end-user");
    let (_, first) = env.get(&key, &path).await;
    // The next version, for a transaction that has not come to an end yet.
    change(&env, &key, &one, json!({ "legal_name": "Falcon Group" })).await;
    let aside = "CREATE TABLE aside AS SELECT * FROM end_user_history WHERE n = 2;
                 DELETE FROM end_user_history WHERE n = 2;
                 UPDATE participants SET check_due = '2100-06-01 12:00+00', checked_at = '2099-06-01 12:00+00'";
    sqlx::raw_sql(aside).execute(&env.st.db).await.unwrap();
    let blocked = async |tx: &mut sqlx::PgConnection| {
        let waits = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND locktype <> 'virtualxid'
                                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))";
        for _ in 0..500 {
            if sqlx::query_scalar(waits).fetch_one(&mut *tx).await.unwrap() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("nobody waits");
    };
    let changes = async |lock: &'static str| {
        let mut tx = env.st.db.begin().await.unwrap();
        sqlx::raw_sql(lock).execute(&mut *tx).await.unwrap();
        tx
    };
    let ends = async |mut tx: sqlx::Transaction<'static, sqlx::Postgres>| {
        blocked(&mut tx).await;
        let next = "INSERT INTO end_user_history SELECT * FROM aside; UPDATE participants SET check_due = now()";
        sqlx::raw_sql(next).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    };
    // Whoever reads while it comes in sees the version from before with its check, or the next one that is due for one.
    for reader in ["the client", "the operator"] {
        let tx = changes("LOCK TABLE end_user_history IN ACCESS EXCLUSIVE MODE").await;
        let reads = async {
            match reader {
                "the client" => env.get(&key, &path).await.1.to_string(),
                _ => said(&env, "end-user-evidence", &[&one]).await.unwrap(),
            }
        };
        let (read, ()) = tokio::join!(reads, ends(tx));
        assert!(read.contains("2100-06-01") && !read.contains("Falcon Group"), "{reader}: {read}");
        let undo =
            "DELETE FROM end_user_history WHERE n = 2; UPDATE participants SET check_due = '2100-06-01 12:00+00'";
        sqlx::raw_sql(undo).execute(&env.st.db).await.unwrap();
    }
    assert_eq!(env.get(&key, &path).await.1["record"], first["record"]);
    // A check waits for it, and is not made: not of what nobody has seen.
    let checked = [one.as_str(), "--against", "EmaraTax", "--record", "1"];
    let tx = changes("SELECT 1 FROM participants FOR UPDATE").await;
    let (refused, ()) = tokio::join!(said(&env, "participant-checked", &checked), ends(tx));
    assert!(refused.as_ref().is_err_and(|e| e.contains("another version than 1")), "{refused:?}");
    assert_eq!(env.count("SELECT count(*) FROM end_user_history WHERE event = 'check'").await, 0);
    assert!(said(&env, "end-user-evidence", &[&one]).await.unwrap().contains("; record 2 complete\n"));
    said(&env, "participant-checked", &[&one, "--against", "EmaraTax", "--record", "2"]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partner_gives_the_records_of_its_own_clients_and_is_in_them() {
    let env = need_db!(production("eu_partner").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let (_, other) = env.partner("Gulf Ledger", true).await;
    let (_, c) = env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "Falcon", "sandbox": false })).await;
    let path = format!("/v1/partner/clients/{}/participants", c["id"].as_str().unwrap());
    let claim = |record: &Value| json!({ "identifier": SELLER, "name": "Falcon", "end_user": record });
    let (code, v) = env.pcall(&pkey, M::POST, &path, claim(&json!({ "intermediaries": [] }))).await;
    assert!(code == 400 && v["message"].as_str().unwrap().contains("a partner's client has at least one"), "{v}");
    let mut record = complete();
    record["intermediaries"] = json!([{ "legal_id": { "type": "trade licence", "value": "CN-998877" },
                                        "legal_name": "Desert ERP LLC", "country": "AE" }]);
    let consent = record.as_object_mut().unwrap().remove("consent").unwrap();
    let (code, p) = env.pcall(&pkey, M::POST, &path, claim(&record)).await;
    assert_eq!((code, &p["end_user_status"]["missing"]), (201, &json!(["consent"])), "{p}");
    let id = p["id"].as_str().unwrap();
    let one = format!("{path}/{id}/end-user");
    for (key, path) in [(&other, one.clone()), (&pkey, format!("{path}/{}/end-user", Uuid::new_v4()))] {
        assert_eq!(env.pcall(key, M::PATCH, &path, json!({ "consent": consent })).await.0, 404, "{path}");
    }
    let (code, p) = env.pcall(&pkey, M::PATCH, &one, json!({ "consent": consent })).await;
    assert_eq!((code, &p["end_user_status"]["missing"]), (200, &json!([])), "{p}");
    assert_eq!(env.get(&pkey, &path).await.1["items"][0]["end_user_status"]["missing"], json!([]));
    command(&env, "participant-verify", &[id, "--against", "EmaraTax", "--record", "2"]).await.unwrap();
    let printed = said(&env, "end-user-evidence", &[id]).await.unwrap();
    for line in [
        "8. Intermediaries: country AE, legal_id (type trade licence, value CN-998877), legal_name Desert ERP LLC\n",
        ", through Desert ERP\n",
        &format!("  partner_key:{}  record: ", &pkey[13..25]),
    ] {
        assert!(printed.contains(line), "{line:?} is not in\n{printed}");
    }
    let audited = format!("SELECT count(*) FROM audit_log WHERE partner_id = '{partner}' AND action LIKE 'end_user.%'");
    assert_eq!(env.count(&audited).await, 3, "two versions and a check");
    // The company itself reads what its partner gave.
    let key = env.key(Uuid::parse_str(c["id"].as_str().unwrap()).unwrap(), &["participants:read"]).await;
    let (_, own) = env.get(&key, &format!("/v1/participants/{id}/end-user")).await;
    assert_eq!((&own["record"]["consent"], &own["history"][1]["by"]), (&consent, &json!("partner")), "{own}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operator_enters_a_record_from_a_file() {
    let env = need_db!(production("eu_file").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await.to_string();
    let file = std::env::temp_dir().join(format!("asp-record-{}.json", Uuid::new_v4()));
    let path = file.to_str().unwrap();
    let enter = async |body: String, options: &[&str]| {
        std::fs::write(&file, body).unwrap();
        said(&env, "end-user-set", &[&[id.as_str(), path], options].concat()).await
    };
    let mut record = complete();
    let consent = record.as_object_mut().unwrap().remove("consent").unwrap();
    assert_eq!(enter(record.to_string(), &["--by", "Jane Doe"]).await.unwrap(), "record lacks consent");
    assert_eq!(enter(json!({ "consent": consent }).to_string(), &[]).await.unwrap(), "record complete");
    for (body, options, mentions) in [
        (json!({ "adress": {} }).to_string(), &[][..], "unknown field `adress`"),
        (json!({ "agreement_date": "soon" }).to_string(), &[], "end_user.agreement_date must be a day"),
        // It would look as if a check had been recorded.
        ("{}".into(), &["--against", "EmaraTax"], "usage:"),
    ] {
        let e = enter(body, options).await.unwrap_err();
        assert!(e.contains(mentions), "{e}");
    }
    std::fs::remove_file(&file).unwrap();
    assert!(said(&env, "end-user-set", &[&id, path]).await.unwrap_err().contains(path));
    let (_, u) = env.get(&key, &format!("/v1/participants/{id}/end-user")).await;
    assert_eq!((&u["record"], u["history"].as_array().map(Vec::len)), (&complete(), Some(2)), "{u}");
    assert!(said(&env, "end-user-evidence", &[&id]).await.unwrap().contains("  operator:Jane Doe  record: "));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_at_the_same_moment_lose_nothing_and_a_day_has_a_hundred() {
    let env = need_db!(setup("eu_at_once").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await.to_string();
    let record = complete();
    let changes = record.as_object().unwrap().iter().map(|(name, item)| change(&env, &key, &id, json!({ name: item })));
    for (code, v) in futures_util::future::join_all(changes).await {
        assert_eq!(code, 200, "{v}");
    }
    let (_, u) = env.get(&key, &format!("/v1/participants/{id}/end-user")).await;
    assert_eq!((&u["record"], &u["missing"]), (&record, &json!([])), "{u}");

    let more = "INSERT INTO end_user_history (id, participant_id, at, actor, event, content)
                SELECT gen_random_uuid(), $1, now() - interval '1 hour', 'key:x', 'check', ''
                  FROM generate_series(1, 90)";
    sqlx::query(more).bind(Uuid::parse_str(&id).unwrap()).execute(&env.st.db).await.unwrap();
    assert_eq!(change(&env, &key, &id, json!({ "legal_name": "The hundredth" })).await.0, 200);
    let (code, v) = change(&env, &key, &id, json!({ "legal_name": "One too many" })).await;
    assert_eq!((code, v["error"].as_str()), (429, Some("rate_limited")), "{v}");
    // Whatever the client's keys do, the operator can write the record.
    let file = std::env::temp_dir().join(format!("asp-record-{}.json", Uuid::new_v4()));
    std::fs::write(&file, r#"{"legal_name":"The operator's"}"#).unwrap();
    let set = said(&env, "end-user-set", &[&id, file.to_str().unwrap()]).await;
    std::fs::remove_file(&file).unwrap();
    assert_eq!(set.unwrap(), "record complete");
    sqlx::query("UPDATE end_user_history SET at = at - interval '1 day' WHERE content = ''")
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(change(&env, &key, &id, json!({ "legal_name": "The next day" })).await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_version_stored_last_is_the_record_whatever_the_clock_says_and_however_many_checks_follow() {
    let env = need_db!(production("eu_order").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let id = env.registered(client, SELLER).await.to_string();
    change(&env, &key, &id, complete()).await;
    // A failover to a host whose clock is behind.
    sqlx::query("UPDATE end_user_history SET at = at + interval '1 minute'").execute(&env.st.db).await.unwrap();
    assert_eq!(change(&env, &key, &id, json!({ "legal_name": "Falcon Group" })).await.0, 200);
    let mut expected = complete();
    expected["legal_name"] = json!("Falcon Group");
    let own = async || env.get(&key, &format!("/v1/participants/{id}/end-user")).await.1;
    let u = own().await;
    assert_eq!((&u["record"], &u["history"][1]["record"]), (&expected, &expected));
    // Compared every night for months: the client's answer stays small, the authority gets everything.
    for n in 1..=100 {
        let against = format!("register, night {n}");
        let checked = said(&env, "participant-checked", &[&id, "--against", &against, "--record", "2"]).await;
        let version = format!("the record of {} checked against", u["history"][1]["at"].as_str().unwrap());
        assert!(checked.as_ref().unwrap().starts_with(&version), "{checked:?}");
    }
    let u = own().await;
    let history = u["history"].as_array().unwrap();
    assert_eq!((history.len(), &history[0]["against"]), (100, &json!("register, night 1")));
    assert_eq!((&history[99]["against"], &u["record"]), (&json!("register, night 100"), &expected));
    let printed = said(&env, "end-user-evidence", &[&id]).await.unwrap();
    assert_eq!((printed.matches("  record: ").count(), printed.matches("  check: against register").count()), (2, 100));
    assert!(printed.contains("2. Legal name: Falcon Group\n"), "{printed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_known_of_somebody_who_left_goes_when_the_documents_do() {
    let mut env = need_db!(setup("eu_purge").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    // Still here for long; left eight years ago; left a year ago.
    for (value, status, years) in [(SELLER, "registered", 8), (BUYER, "deleted", 8), ("0235:1002222222", "deleted", 1)]
    {
        let id = env.registered(client, value).await;
        assert_eq!(change(&env, &key, &id.to_string(), complete()).await.0, 200);
        let aged =
            "UPDATE participants SET status = $2, evidence = 'x', updated_at = now() - make_interval(years => $3)
                     WHERE id = $1";
        sqlx::query(aged).bind(id).bind(status).bind(years).execute(&env.st.db).await.unwrap();
    }
    let known = async |env: &Env| -> Vec<String> {
        sqlx::query_scalar(
            "SELECT value FROM participants p WHERE evidence IS NOT NULL AND end_user_items <> '{}'
                AND EXISTS (SELECT 1 FROM end_user_history WHERE participant_id = p.id) ORDER BY value",
        )
        .fetch_all(&env.st.db)
        .await
        .unwrap()
    };
    fiscenvo_asp::archive::purge_expired(&env.st).await.unwrap();
    assert_eq!(known(&env).await.len(), 3, "PURGE_EXPIRED is off");
    std::sync::Arc::make_mut(&mut env.st.cfg).purge_expired = true;
    fiscenvo_asp::archive::purge_expired(&env.st).await.unwrap();
    assert_eq!(known(&env).await, [SELLER, "0235:1002222222"]);
    let left = "SELECT count(*) FROM participants p WHERE evidence IS NULL AND end_user_items = '{}'
                   AND NOT EXISTS (SELECT 1 FROM end_user_history WHERE participant_id = p.id)";
    assert_eq!(env.count(left).await, 1, "nothing of the one who left long ago but the identifier");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_sandbox_company_tried_out_goes_when_its_documents_do() {
    let env = need_db!(setup("eu_sandbox").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (client, live) = env.client("Falcon Trading", ALL).await;
    env.registered(client, SELLER).await;
    let (_, idle) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let (_, busy) = env.sandbox_client(&pkey, "Oasis (test)").await;
    let one =
        async |key: &str| env.get(key, "/v1/participants").await.1["items"][0]["id"].as_str().unwrap().to_string();
    for key in [&live, &idle, &busy] {
        assert_eq!(change(&env, key, &one(key).await, json!({ "legal_name": "Falcon" })).await.0, 200);
    }
    // SANDBOX_RETENTION_DAYS is 30.
    sqlx::query("UPDATE end_user_history SET at = at - interval '31 days'").execute(&env.st.db).await.unwrap();
    change(&env, &busy, &one(&busy).await, json!({ "agreement_date": "2026-12-01" })).await;
    op(&env, "sandbox-cleanup", &[]).await;
    let known = async |key: &str| {
        let (_, u) = env.get(key, &format!("/v1/participants/{}/end-user", one(key).await)).await;
        let missing = u["missing"].as_array().unwrap().len();
        (u["record"].clone(), u["history"].as_array().unwrap().len(), missing)
    };
    assert_eq!(known(&live).await, (json!({ "legal_name": "Falcon" }), 1, 8), "nobody's record but a sandbox's");
    assert_eq!(known(&idle).await, (json!({}), 0, 9));
    assert_eq!(known(&busy).await, (json!({ "legal_name": "Falcon", "agreement_date": "2026-12-01" }), 1, 7));
}

/// A scrape has some seconds: a worker still tells what it knows by itself when the database's host has vanished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scrape_waits_once_for_a_database_that_does_not_answer() {
    let (env, f) = need_db!(setup_faulty("eu_scrape", |_| ()).await);
    f.db.set(fault::Fault::Hang);
    let asked = std::time::Instant::now();
    let text = env.http.get(format!("{}/metrics", f.ops)).send().await.unwrap().text().await.unwrap();
    // (3 s: the wait for a connection of `common::pool_through`.)
    let waited = asked.elapsed();
    assert!(waited < std::time::Duration::from_secs(6) && text.contains("asp_service_info"), "{waited:?}");
}
