//! SML management over mutual TLS. Only loopback HTTPS and DNS. Requires DATABASE_URL_TEST.
mod common;
#[path = "common/dns.rs"]
mod dns;
mod sml;

use common::fault::{Fault, Proxy};
use common::*;
use fiscenvo_asp::{cli, jobs, transport};
use peppol::sbdh::Id;
use reqwest::Method;
use serde_json::json;
use sml::contract::*;
use sml::{Failure, Server};
use std::time::Duration;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

const IP: &str = "192.0.2.1";

async fn command(env: &Env, name: &str, args: &[&str]) -> Result<(), String> {
    cli::command(&env.st, name, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).await
}

async fn register(env: &Env) {
    command(env, "sml-smp-register", &[IP]).await.unwrap();
}

async fn claim(env: &Env) -> (String, String) {
    let (_, key) = env.client("Seller", ALL).await;
    let (code, p) =
        env.call(&key, Method::POST, "/v1/participants", Some(json!({"identifier":SELLER,"name":"Seller"}))).await;
    assert_eq!(code, 201, "{p}");
    (key, p["id"].as_str().unwrap().to_string())
}

async fn pending(env: &Env) -> (String, String) {
    let (key, id) = claim(env).await;
    command(env, "participant-verify", &[&id]).await.unwrap();
    (key, id)
}

async fn status(env: &Env, key: &str, id: &str, expected: &str, detail: &str) {
    let (code, p) = env.get(key, &format!("/v1/participants/{id}")).await;
    assert_eq!(code, 200);
    assert_eq!(p["status"], expected, "{p}");
    if detail.is_empty() {
        assert!(p["status_detail"].is_null(), "{p}");
    } else {
        assert!(p["status_detail"].as_str().is_some_and(|s| s.contains(detail)), "{p}");
    }
}

async fn remove(env: &Env, key: &str, id: &str) {
    assert_eq!(env.call(key, Method::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
    env.run_jobs().await;
}

async fn target(env: &Env) -> Option<String> {
    transport::smp_of(&env.st, &Id::participant(SELLER)).await.unwrap()
}

#[tokio::test]
async fn smp_lifecycle_and_participant_jobs() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_jobs", "old").await);
    register(&env).await;
    assert!(command(&env, "sml-smp-register", &[IP]).await.unwrap_err().contains("BadRequestFault"));
    command(&env, "sml-smp-read", &[IP]).await.unwrap();
    let wrong = format!(
        "<l:ServiceMetadataPublisherService>{}{}</l:ServiceMetadataPublisherService>",
        server.state.lock().unwrap().smps["old"].xml(),
        publisher("new")
    );
    server.state.lock().unwrap().next = Some(Failure::Reply(200, envelope(&wrong)));
    assert!(command(&env, "sml-smp-read", &[IP]).await.unwrap_err().contains("SOAP"));
    command(&env, "sml-address-register", &[]).await.unwrap();
    command(&env, "sml-address-register", &[]).await.unwrap();
    assert_eq!(server.state.lock().unwrap().owners["0242:000001"], "old");
    command(&env, "sml-address-delete", &[]).await.unwrap();
    let (key, id) = pending(&env).await;
    env.run_jobs().await;
    status(&env, &key, &id, "registered", "registered in the SML").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old");
    assert_eq!(target(&env).await.as_deref(), Some("https://old.example"));
    assert!(command(&env, "sml-smp-delete", &[]).await.is_err());

    let mut updated = env.st.cfg.as_ref().clone();
    updated.smp_public_url = Some("https://changed.example".into());
    let st = fiscenvo_asp::AppState::with_pool(updated, env.st.db.clone()).unwrap();
    cli::command(&st, "sml-smp-update", &["192.0.2.2".into()]).await.unwrap();
    assert_eq!(
        server.state.lock().unwrap().smps["old"],
        Endpoint { logical: "https://changed.example".into(), physical: "192.0.2.2".into() }
    );
    let record =
        fiscenvo_asp::sml::smp(&env.st, fiscenvo_asp::sml::Smp::Read(IP.parse().unwrap())).await.unwrap().unwrap();
    assert_eq!(record.logical, "https://changed.example");
    assert_eq!(record.physical.to_string(), "192.0.2.2");
    // A fresh resolver avoids the positive cache of the first query.
    assert_eq!(
        transport::smp_of(&st, &Id::participant(SELLER)).await.unwrap().as_deref(),
        Some("https://changed.example")
    );

    remove(&env, &key, &id).await;
    status(&env, &key, &id, "deleted", "removed from the SML").await;
    assert!(server.state.lock().unwrap().owners.is_empty());
    command(&env, "sml-smp-delete", &[]).await.unwrap();
    assert!(server.state.lock().unwrap().smps.is_empty());
    assert!(command(&env, "sml-smp-read", &[IP]).await.unwrap_err().contains("NotFoundFault"));
}

#[tokio::test]
async fn retries_after_lost_create_and_delete_answers_are_idempotent() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_repeat", "old").await);
    register(&env).await;
    let (key, id) = pending(&env).await;
    let p = Id::participant(SELLER);
    // The SML applied the first call, but the worker died before recording it.
    fiscenvo_asp::sml::manage(&env.st, true, &p).await.unwrap();
    env.run_jobs().await;
    status(&env, &key, &id, "registered", "already registered").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old");
    fiscenvo_asp::sml::manage(&env.st, false, &p).await.unwrap();
    remove(&env, &key, &id).await;
    status(&env, &key, &id, "deleted", "already removed").await;
    assert!(server.state.lock().unwrap().owners.is_empty());
}

/// A company is removed while a worker is registering it. If the SML heard of the removal first, the company would stay
/// in it for ever, and nobody here would know.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_waits_for_the_registration_that_is_on_its_way() {
    let server = Server::start().await;
    let line = Proxy::to(&server.url).await;
    let slow = |c: &mut fiscenvo_asp::config::Config| {
        c.sml_api_url = Some(line.front(&server.url));
        c.http_timeout = Duration::from_secs(20);
    };
    let env = need_db!(server.env_with("sml_overtaken", "old", slow).await);
    register(&env).await;
    let (key, id) = pending(&env).await;
    line.set(Fault::StallAt(vec![23, 3, 3])); // the start of a TLS record with data
    let st = env.st.clone();
    let registering = tokio::spawn(async move { jobs::run_due(&st).await.unwrap() });
    line.stalled().await;
    // The removal is another worker's, whose line is fine.
    let mut cfg = env.st.cfg.as_ref().clone();
    cfg.sml_api_url = Some(server.url.clone());
    let other = fiscenvo_asp::AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    assert_eq!(env.call(&key, Method::DELETE, &format!("/v1/participants/{id}"), None).await.0, 202);
    assert_eq!(jobs::run_due(&other).await.unwrap(), 1);
    let shown = async || env.get(&key, &format!("/v1/participants/{id}")).await.1["status"].clone();
    assert_eq!(shown().await, "deleting", "it waits");
    line.set(Fault::None);
    registering.await.unwrap();
    assert_eq!((shown().await, server.state.lock().unwrap().owners.len()), (json!("deleting"), 1));
    env.until("removed", async || shown().await == "deleted").await;
    assert!(server.state.lock().unwrap().owners.is_empty());
}

#[tokio::test]
async fn another_smps_participant_cannot_be_claimed_or_deleted() {
    let server = Server::start().await;
    let old = need_db!(server.env("sml_owner", "old").await);
    let new = server.env("sml_other", "new").await.unwrap();
    register(&old).await;
    register(&new).await;
    let (k, p) = pending(&old).await;
    old.run_jobs().await;
    let (key, id) = pending(&new).await;
    new.run_jobs().await;
    status(&new, &key, &id, "failed", "another SMP").await;
    remove(&new, &key, &id).await;
    status(&new, &key, &id, "delete_failed", "UnauthorizedFault").await;
    status(&old, &k, &p, "registered", "registered in the SML").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old");
    assert_eq!(target(&new).await.as_deref(), Some("https://old.example"));
}

/// From 17 November to 8 December 2026 the SML confirmed registrations and never published some of them.
#[tokio::test]
async fn a_registration_that_dns_does_not_show_is_found_the_next_day() {
    use fiscenvo_asp::{leader, metrics, periodic};
    let server = Server::start().await;
    let env = need_db!(server.env("sml_check", "old").await);
    let (client, _) = env.client("Seller", ALL).await;
    // The last one is its national SMP's, in no SML.
    let ids = [SELLER, BUYER, "0235:1000000099", "0245:2020317068"];
    for id in ids {
        env.registered(client, id).await;
    }
    let minutes = Duration::from_secs(600);
    let counted = async || metrics::queue(&env.st.db, minutes, minutes).await.unwrap().unpublished;
    let shows = |shown: [&str; 3]| {
        let of = ids.iter().zip(shown).filter(|(_, url)| !url.is_empty());
        *server.zone.lock().unwrap() = of.map(|(id, url)| (dns::bdxl(id), url.to_string())).collect();
    };
    // (A state of its own for each check: the resolver remembers answers.)
    let checked = async || {
        let st = fiscenvo_asp::AppState::with_pool((*env.st.cfg).clone(), env.st.db.clone()).unwrap();
        fiscenvo_asp::sml::check(&st).await.unwrap();
        counted().await
    };
    let ours = "https://old.example";
    shows([ours, "", "https://other.example"]);
    assert_eq!(checked().await, 0, "DNS is given an hour to show a new one");
    sqlx::query("UPDATE participants SET updated_at = now() - interval '1 day'").execute(&env.st.db).await.unwrap();
    // The leader does it once a day.
    let task = periodic::TASKS.iter().find(|t| t.name == "sml_check").unwrap();
    let lease = Duration::from_secs(30);
    let token = leader::acquire(&env.st.db, periodic::LEASE, &env.st.instance, lease).await.unwrap().unwrap();
    assert!(periodic::run_task(&env.st, task, token, fiscenvo_asp::now_secs()).await.unwrap());
    assert_eq!(counted().await, 2, "one that DNS does not know, one at another SMP");
    shows(["servfail"; 3]);
    assert_eq!(checked().await, 2, "a DNS that fails changes nothing");
    shows([ours, ours, "servfail"]);
    assert_eq!(checked().await, 1, "nor about the one that it says nothing about");
    shows([ours; 3]);
    assert_eq!(checked().await, 0);
}

#[tokio::test]
async fn mutual_tls_and_certificate_mapping_are_required() {
    let server = Server::start().await;
    let old = need_db!(server.env("sml_auth", "old").await);
    register(&old).await;
    let anonymous = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(server.ca.as_bytes()).unwrap())
        .build()
        .unwrap();
    assert!(anonymous.post(format!("{}/manageservicemetadata", server.url)).send().await.is_err());
    let mut stranger = server.env("sml_unknown", "unknown").await.unwrap();
    std::sync::Arc::make_mut(&mut stranger.st.cfg).sml_smp_id = Some("old".into());
    let (key, id) = pending(&stranger).await;
    stranger.run_jobs().await;
    status(&stranger, &key, &id, "failed", "UnauthorizedFault").await;
    let mut other = server.env("sml_impostor", "new").await.unwrap();
    std::sync::Arc::make_mut(&mut other.st.cfg).sml_smp_id = Some("old".into());
    assert!(command(&other, "sml-smp-delete", &[]).await.unwrap_err().contains("UnauthorizedFault"));
    let state = server.state.lock().unwrap();
    assert!(state.owners.is_empty());
    assert_eq!(state.smps.len(), 1);
}

#[tokio::test]
async fn transient_failures_leave_the_job_pending_until_an_acknowledgement() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_retry", "old").await);
    register(&env).await;
    let (key, id) = pending(&env).await;
    for (failure, reason) in [
        (Failure::Internal, "Service unavailable"),
        (
            Failure::Reply(
                200,
                envelope(
                    "<s:Fault><faultcode>s:Server</faultcode><faultstring>temporary</faultstring><detail><l:InternalErrorFault/></detail></s:Fault>",
                ),
            ),
            "InternalErrorFault",
        ),
        (Failure::Reply(500, "proxy error".into()), "HTTP 500"),
        // The page of a proxy in front of the SML is no answer of the SML, whatever its status.
        (Failure::Reply(302, "<html>login</html>".into()), "HTTP 302"),
        (Failure::Reply(403, "<html>blocked</html>".into()), "HTTP 403"),
        (Failure::Reply(404, "<html>not found</html>".into()), "HTTP 404"),
        (Failure::Reply(429, "slow down".into()), "HTTP 429"),
        (Failure::Reply(200, "broken XML".into()), "SOAP"),
        (Failure::Reply(200, envelope("<l:Unexpected/>")), "SOAP"),
        (Failure::Reply(200, "x".repeat(1024 * 1024 + 1)), "too large"),
        (Failure::Slow, "timed out"),
    ] {
        server.state.lock().unwrap().next = Some(failure);
        env.run_jobs().await;
        status(&env, &key, &id, "pending", "verified by the operator").await;
        let error: String =
            sqlx::query_scalar("SELECT last_error FROM jobs WHERE ref_id=$1 AND done_at IS NULL AND run_at > now()")
                .bind(Uuid::parse_str(&id).unwrap())
                .fetch_one(&env.st.db)
                .await
                .unwrap();
        assert!(error.contains(reason), "{error}");
        assert!(server.state.lock().unwrap().owners.is_empty());
    }
    env.run_jobs().await;
    status(&env, &key, &id, "registered", "registered in the SML").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old");
}

/// A weekend's maintenance is longer than the attempts last.
#[tokio::test]
async fn a_registration_that_failed_while_the_sml_was_down_is_queued_again_by_the_operator() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_weekend", "old").await);
    register(&env).await;
    let (key, id) = pending(&env).await;
    sqlx::query("UPDATE jobs SET attempts = max_attempts - 1 WHERE kind = 'smp_register'")
        .execute(&env.st.db)
        .await
        .unwrap();
    server.state.lock().unwrap().next = Some(Failure::Internal);
    env.run_jobs().await;
    status(&env, &key, &id, "failed", "Service unavailable").await;
    command(&env, "participant-verify", &[&id]).await.unwrap();
    env.run_jobs().await;
    status(&env, &key, &id, "registered", "registered in the SML").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old");
    let again = command(&env, "participant-verify", &[&id]).await.unwrap_err();
    assert!(again.contains("no unverified participant with this id"), "{again}");
}

/// `env`'s service with another SMP certificate and key: as after its files were replaced and it was started again.
fn restarted_with(env: &Env, (cert, key): &(String, String)) -> fiscenvo_asp::AppState {
    let mut cfg = env.st.cfg.as_ref().clone();
    (cfg.smp_cert_pem, cfg.smp_key_pem) = (Some(cert.clone()), Some(key.clone()));
    fiscenvo_asp::AppState::with_pool(cfg, env.st.db.clone()).unwrap()
}

/// `n` days from today, by the SML's clock.
fn day(n: i64) -> Date {
    (OffsetDateTime::now_utc().to_offset(time::macros::offset!(+2)) + time::Duration::days(n)).date()
}

async fn announce(st: &fiscenvo_asp::AppState, pem: &str, day: Option<&str>) -> Result<(), String> {
    let file = std::env::temp_dir().join(format!("smp-{}.pem", Uuid::new_v4()));
    std::fs::write(&file, pem).unwrap();
    let args: Vec<String> = [Some(file.to_str().unwrap()), day].into_iter().flatten().map(str::to_string).collect();
    let done = cli::command(st, "sml-smp-certificate", &args).await;
    std::fs::remove_file(&file).unwrap();
    done
}

/// The SML knows an SMP by its certificate, and changes it in the night to the day that the one before has named.
#[tokio::test]
async fn a_new_smp_certificate_goes_on_only_when_the_one_before_has_announced_it() {
    let server = Server::start().await;
    let mut env = need_db!(server.env("sml_certificate", "old").await);
    register(&env).await;
    let new = server.smp_ca.issue("old", 11);
    let renewed = restarted_with(&env, &new);
    let reads = async |st: &fiscenvo_asp::AppState| cli::command(st, "sml-smp-read", &[IP.into()]).await;
    let refused = |r: Result<(), String>| r.is_err_and(|e| e.contains("UnauthorizedFault"));
    let night = |to: Date| server.state.lock().unwrap().night(to);
    let (later, from) = (day(30), day(10));

    // Its files replaced without a word to the SML: refused, and no night changes that.
    night(later);
    assert!(refused(reads(&renewed).await));

    // A repeat moves the day.
    for day in [later, from] {
        announce(&env.st, &new.0, Some(&day.to_string())).await.unwrap();
    }
    night(from.previous_day().unwrap());
    assert!(refused(reads(&renewed).await), "not before that day");
    fiscenvo_asp::sml::manage(&env.st, true, &Id::participant(BUYER)).await.unwrap();
    night(from);
    reads(&renewed).await.unwrap();
    assert!(refused(reads(&env.st).await), "the old one is gone");

    // What a worker has tried since then without a restart is found and repeated as docs/OPERATIONS.md says.
    let (key, id) = pending(&env).await;
    env.run_jobs().await;
    status(&env, &key, &id, "failed", "UnauthorizedFault").await;
    env.st = renewed;
    let refused =
        fiscenvo_asp::ops::cli(&env.st, "participant-list", &["--status".into(), "failed".into()], "operator")
            .await
            .unwrap();
    assert!(refused.contains(&id) && refused.contains("UnauthorizedFault"), "{refused}");
    command(&env, "participant-verify", &[&id]).await.unwrap();
    env.run_jobs().await;
    status(&env, &key, &id, "registered", "registered in the SML").await;
    let owners = server.state.lock().unwrap().owners.clone();
    assert_eq!([&owners[SELLER], &owners[BUYER]], ["old", "old"]);
}

#[tokio::test]
async fn a_certificate_that_would_not_go_on_is_not_announced() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_certificate_bad", "old").await);
    let now = fiscenvo_asp::now_secs() as i64;
    let valid = |serial: u64, from: i64, to: i64| {
        server.smp_ca.issue_with("old", serial, None, Some((now + from * 86_400, now + to * 86_400)))
    };
    // The service with `present` as the certificate that the SML knows.
    let registered = |present: &(String, String)| {
        let der = peppol::cert::Cert::from_pem(&present.0).unwrap().der;
        server.state.lock().unwrap().certificates.insert(der, "old".into());
        restarted_with(&env, present)
    };
    let announced = || server.state.lock().unwrap().announced.values().map(|(_, day)| *day).collect::<Vec<_>>();
    let present = valid(20, -300, 20);
    let st = registered(&present);
    let new = valid(21, -1, 700).0;
    let access_points = peppol::testpki::TestCa::new("Test AP CA").issue("old", 22).0;
    for (pem, day, why) in [
        ("junk", Some(day(10)), "the new certificate"),
        (&present.0, Some(day(10)), "this is the certificate of SMP_CERT_PATH"),
        (&server.smp_ca.issue("new", 23).0, Some(day(10)), "the new certificate is for"),
        (&access_points, Some(day(10)), "PEPPOL_SMP_TRUST_ROOTS_PATH"),
        (&valid(24, -300, -1).0, None, "expired at"),
        (&valid(25, -1, 5).0, Some(day(10)), "not valid any more"),
        // On that day it is, but the SML looks at it today.
        (&valid(26, 12, 700).0, Some(day(15)), "is not valid before"),
        (&new, Some(day(-1)), "will not do"),
        (&new, Some(day(0)), "will not do"),
        // Nobody could sign in from the 20th day to the 25th.
        (&new, Some(day(25)), "will not do"),
    ] {
        let e = announce(&st, pem, day.map(|d| d.to_string()).as_deref()).await.unwrap_err();
        assert!(e.contains(why), "{why}: {e}");
    }
    assert!(announce(&st, &new, Some("15.01.2027")).await.unwrap_err().contains("is not a date"));
    let expired = registered(&valid(27, -300, -1));
    assert!(announce(&expired, &new, None).await.unwrap_err().contains("ask OpenPeppol's service desk"));
    assert!(announced().is_empty(), "the SML heard of none of them");

    // Without a day it is the first that the SML takes: tomorrow.
    let tomorrow = day(1);
    announce(&st, &new, None).await.unwrap();
    assert!([tomorrow, day(1)].contains(&announced()[0]), "{:?}", announced());
    // Too late for a day on which the present one is still valid: the next day is better than none.
    let soon = fiscenvo_asp::now_secs() as i64 + 600;
    let ending = server.smp_ca.issue_with("old", 29, None, Some((now - 86_400, soon)));
    announce(&registered(&ending), &new, None).await.unwrap();
    assert_eq!(announced().len(), 2);
}

async fn raw(env: &Env, action: &str, body: &str) -> (u16, String) {
    let resp = env
        .st
        .sml_http
        .as_ref()
        .unwrap()
        .post(format!("{}/manageparticipantidentifier", env.st.cfg.sml_api_url.as_deref().unwrap()))
        .header("Content-Type", "text/xml")
        .header(
            "SOAPAction",
            format!("\"http://busdox.org/serviceMetadata/ManageBusinessIdentifierService/1.0/{action}\""),
        )
        .body(envelope(body))
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.text().await.unwrap())
}

#[tokio::test]
async fn malformed_requests_never_change_the_registry() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_shape", "old").await);
    let (api_key, local_id) = claim(&env).await;
    register(&env).await;
    let p = participant(SELLER);
    let id = publisher("old");
    let wrap = |s: String| format!("<l:CreateParticipantIdentifier>{s}</l:CreateParticipantIdentifier>");
    let valid = wrap(format!("{id}{p}"));
    for (action, body) in [
        (":createIn", valid.clone()),
        ("        :createIn", valid.clone()),
        ("         :deleteIn", valid.clone()),
        ("         :createIn", wrap(format!("{p}{id}"))),
        ("         :createIn", wrap(format!("{id}{p}{p}"))),
        ("         :createIn", valid.replace("i:", "l:")),
        ("         :createIn", valid.replace("scheme=", "l:scheme=")),
        ("         :createIn", valid.replace("scheme=", "extra='x' scheme=")),
        ("         :createIn", valid.replace("l:Create", "l:create")),
        ("         :createIn", valid.clone() + &valid),
    ] {
        let (code, fault) = raw(&env, action, &body).await;
        assert_eq!(code, 500, "{body}");
        assert!(fault.contains("<l:BadRequestFault><l:FaultMessage>"), "{fault}");
    }
    assert!(server.state.lock().unwrap().owners.is_empty());
    assert_eq!(target(&env).await, None);
    status(&env, &api_key, &local_id, "unverified", "").await;
}

#[tokio::test]
async fn bulk_changes_are_atomic_and_list_is_paged() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_page", "old").await);
    let (api_key, local_id) = claim(&env).await;
    register(&env).await;
    let id = publisher("old");
    let entries = [SELLER, BUYER, "0235:1999999999"].map(participant);
    let all = entries.concat();
    let create = format!("<l:CreateList>{all}{id}</l:CreateList>");
    assert_eq!(raw(&env, "         :createListIn", &create).await, (200, envelope("")));
    let next = "<l:NextPageIdentifier>2</l:NextPageIdentifier>";
    for (token, page, more) in [("", entries[..2].concat(), next), (next, entries[2].clone(), "")] {
        let request = format!("<l:PageRequest>{id}{token}</l:PageRequest>");
        let expected =
            envelope(&format!("<l:ParticipantIdentifierPage>{page}{id}{more}</l:ParticipantIdentifierPage>"));
        assert_eq!(raw(&env, "         :listIn", &request).await, (200, expected));
    }
    let delete = format!("<l:DeleteList>{all}{id}</l:DeleteList>");
    let bad = delete.replace(BUYER, "0235:1000000000");
    assert!(raw(&env, "         :deleteListIn", &bad).await.1.contains("<l:NotFoundFault>"));
    assert_eq!(server.state.lock().unwrap().owners.len(), 3);
    assert_eq!(raw(&env, "         :deleteListIn", &delete).await, (200, envelope("")));
    assert!(server.state.lock().unwrap().owners.is_empty());
    assert_eq!(target(&env).await, None);
    status(&env, &api_key, &local_id, "unverified", "").await;
}

#[tokio::test]
async fn migration_requires_the_old_smps_key_and_switches_dns_once() {
    let server = Server::start().await;
    let old = need_db!(server.env("sml_from", "old").await);
    let new = server.env("sml_to", "new").await.unwrap();
    register(&old).await;
    register(&new).await;
    let (a, from) = pending(&old).await;
    old.run_jobs().await;
    let (b, to) = claim(&new).await;
    let file = std::env::temp_dir().join(format!("sml-{}", Uuid::new_v4()));
    let path = file.to_str().unwrap();
    std::fs::write(&file, "AAaa99##").unwrap();
    assert!(command(&new, "participant-migrate-out", &[&to]).await.is_err());
    command(&old, "participant-migrate-out", &[&from]).await.unwrap();
    let key = server.state.lock().unwrap().keys[SELLER].clone();
    assert_eq!(key.len(), 24);
    status(&old, &a, &from, "registered", "migration prepared").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old");
    let wrong = command(&new, "participant-migrate-in", &[&to, path]).await.unwrap_err();
    assert!(wrong.contains("BadRequestFault") && !wrong.contains("AAaa99##"));
    status(&new, &b, &to, "unverified", "").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old");
    assert_eq!(server.state.lock().unwrap().keys[SELLER], key);
    assert_eq!(target(&old).await.as_deref(), Some("https://old.example"));
    assert!(command(&old, "participant-migrate-finish", &[&from, "https://new.example"]).await.is_err());

    std::fs::write(&file, format!("{key}\n")).unwrap();
    command(&new, "participant-migrate-in", &[&to, path]).await.unwrap();
    std::fs::remove_file(&file).unwrap();
    status(&new, &b, &to, "registered", "migrated in").await;
    assert_eq!(target(&new).await.as_deref(), Some("https://new.example"));
    assert!(server.state.lock().unwrap().keys.is_empty());
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "new");
    // A replay at the former SMP cannot migrate the participant back.
    let replay = format!(
        "<l:CompleteMigrationRecord>{}{}<l:MigrationKey>{key}</l:MigrationKey></l:CompleteMigrationRecord>",
        publisher("old"),
        participant(SELLER)
    );
    assert!(raw(&old, "         :migrateIn", &replay).await.1.contains("BadRequestFault"));
    let fresh = fiscenvo_asp::AppState::with_pool((*old.st.cfg).clone(), old.st.db.clone()).unwrap();
    let own = command(&old, "participant-migrate-finish", &[&from, "https://old.example/"]).await.unwrap_err();
    assert!(own.contains("the new SMP's HTTPS URL"), "{own}");
    cli::command(&fresh, "participant-migrate-finish", &[from.clone(), "https://new.example".into()]).await.unwrap();
    status(&old, &a, &from, "deleted", "migrated out").await;
    assert_eq!(old.count("SELECT count(*) FROM jobs WHERE kind='smp_delete'").await, 0);
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "new");
}

/// Whoever comes from another provider is somebody new here: `participant-migrate-in` is no way around the record and its check.
#[tokio::test]
async fn in_production_a_participant_migrates_in_with_a_complete_and_checked_record_only() {
    let server = Server::start().await;
    let old = need_db!(server.env("sml_from_eu", "old").await);
    let mut new = server.env("sml_to_eu", "new").await.unwrap();
    let live = std::sync::Arc::make_mut(&mut new.st.cfg);
    (live.stage, live.operator) = (fiscenvo_asp::config::Stage::Production, Some("Omar Said".into()));
    register(&old).await;
    register(&new).await;
    let (_, from) = pending(&old).await;
    old.run_jobs().await;
    let (b, to) = claim(&new).await;
    command(&old, "participant-migrate-out", &[&from]).await.unwrap();
    let key = server.state.lock().unwrap().keys[SELLER].clone();
    let file = std::env::temp_dir().join(format!("sml-{}", Uuid::new_v4()));
    let path = file.to_str().unwrap();
    std::fs::write(&file, &key).unwrap();
    let refused = command(&new, "participant-migrate-in", &[&to, path, "--against", "EmaraTax"]).await.unwrap_err();
    assert!(refused.contains("lacks legal_id, legal_name, address"), "{refused}");
    let named = json!({ "type": "trade licence", "value": "CN-1" });
    let record = json!({
        "legal_id": named, "legal_name": "Seller", "address": { "country": "AE" }, "intermediaries": [],
        "contact": { "name": "Mariam", "phone": "+971 4 1" }, "proof_of_ownership": "x",
        "signatory": { "name": "Ahmed", "authority": "x" }, "agreement_date": "2026-12-01",
        "consent": { "text": "x", "given_on": "2026-12-01", "given_by": "Ahmed" }
    });
    let (code, p) = new.call(&b, Method::PATCH, &format!("/v1/participants/{to}/end-user"), Some(record)).await;
    assert_eq!((code, &p["end_user_status"]["missing"]), (200, &json!([])), "{p}");
    let refused = command(&new, "participant-migrate-in", &[&to, path]).await.unwrap_err();
    assert!(refused.contains("--against <register or document>"), "{refused}");
    let refused = command(&new, "participant-migrate-in", &[&to, path, "--against", "EmaraTax"]).await.unwrap_err();
    assert!(refused.contains("--record <n>"), "{refused}");
    status(&new, &b, &to, "unverified", "").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "old", "the SML was not asked");
    // The SML refuses: nobody was taken on, and nothing was recorded.
    std::fs::write(&file, "AAaa99##").unwrap();
    let checked = [&to, path, "--against", "EmaraTax", "--record", "1", "--by", "Jane Doe"];
    assert!(command(&new, "participant-migrate-in", &checked).await.unwrap_err().contains("BadRequestFault"));
    let checks = "SELECT count(*) FROM end_user_history WHERE event = 'check'";
    assert_eq!(new.count(checks).await, 0);
    std::fs::write(&file, &key).unwrap();
    command(&new, "participant-migrate-in", &checked).await.unwrap();
    std::fs::remove_file(&file).unwrap();
    status(&new, &b, &to, "registered", "migrated in").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "new");
    assert_eq!(new.count(checks).await, 1);
    let by_name = "SELECT count(*) FROM audit_log WHERE actor = 'operator:Jane Doe' AND action = 'end_user.check'";
    assert_eq!(new.count(by_name).await, 1);
}

#[tokio::test]
async fn a_sandbox_account_holding_the_tin_does_not_block_the_real_companys_migration_in() {
    let server = Server::start().await;
    let old = need_db!(server.env("sml_from_sb", "old").await);
    let new = server.env("sml_to_sb", "new").await.unwrap();
    register(&old).await;
    register(&new).await;
    let (_, from) = pending(&old).await;
    old.run_jobs().await;
    // At the new provider, a sandbox account uses the same TIN (any TIN is allowed there).
    let (_, pkey) = new.partner("Desert ERP", false).await;
    new.sandbox_client(&pkey, "Falcon (test)").await;
    let (b, to) = claim(&new).await;
    command(&old, "participant-migrate-out", &[&from]).await.unwrap();
    let key = server.state.lock().unwrap().keys[SELLER].clone();
    let file = std::env::temp_dir().join(format!("sml-{}", Uuid::new_v4()));
    std::fs::write(&file, format!("{key}\n")).unwrap();
    let migrated = command(&new, "participant-migrate-in", &[&to, file.to_str().unwrap()]).await;
    std::fs::remove_file(&file).unwrap();
    migrated.unwrap();
    status(&new, &b, &to, "registered", "migrated in").await;
    assert_eq!(server.state.lock().unwrap().owners[SELLER], "new");
}

#[tokio::test]
async fn operator_binary_uses_the_smp_identity_and_only_trusts_the_test_server_when_configured() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_binary", "old").await);
    let (api_key, local_id) = claim(&env).await;
    let cfg = &env.st.cfg;
    let dir = std::env::temp_dir().join(format!("sml-cli-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let write = |name: &str, body: &str| {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    };
    let secret = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    // The test database as a service reaches it (through PgBouncer: its own database, migrations direct).
    let (db, direct) = url_for("sml_binary").unwrap();
    let mut cli = std::process::Command::new(env!("CARGO_BIN_EXE_fiscenvo-asp"));
    cli.env_clear();
    if let Some(direct) = direct {
        cli.env("DATABASE_PGBOUNCER", "on").env("DATABASE_DIRECT_URL", direct);
    }
    cli.env("PEPPOL_STAGE", "test")
        .env("DATABASE_URL", db)
        .env("ARCHIVE_KEYS", format!("k1:{secret}"))
        .env("API_KEY_PEPPER", secret)
        .env("AP_PUBLIC_URL", &cfg.ap_public_url)
        .env("PEPPOL_AP_CERT_PATH", write("ap.pem", &cfg.ap_cert_pem))
        .env("PEPPOL_TRUST_ANY", "true")
        .env("ALLOW_PRIVATE_NETWORK", "true")
        .env("SML_API_URL", &server.url)
        .env("SML_SMP_ID", "old")
        .env("SMP_PUBLIC_URL", "https://old.example")
        .env("SMP_CERT_PATH", write("smp.pem", cfg.smp_cert_pem.as_ref().unwrap()))
        .env("SMP_KEY_PATH", write("smp.key", cfg.smp_key_pem.as_ref().unwrap()))
        .args(["sml-smp-register", IP]);
    let ca = write("server.pem", &server.ca);
    // The new certificate as its CA delivers it, with the chain.
    let next = write("next.pem", &(server.smp_ca.issue("old", 11).0 + &server.smp_ca.pem));
    let (denied, ok, updated, announced, deleted) = tokio::task::spawn_blocking(move || {
        let denied = cli.output().unwrap();
        let ok = cli.env("SML_TEST_CA_PATH", ca).output().unwrap();
        let another = |args: &[&str]| {
            let mut another = std::process::Command::new(cli.get_program());
            another.env_clear().envs(cli.get_envs().filter_map(|(name, value)| Some((name, value?))));
            another.args(args).output().unwrap()
        };
        let updated = another(&["sml-smp-update", "192.0.2.2"]);
        let announced = another(&["sml-smp-certificate", next.to_str().unwrap()]);
        (denied, ok, updated, announced, another(&["sml-smp-delete"]))
    })
    .await
    .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    let said = String::from_utf8_lossy(&denied.stderr);
    let why = said.lines().find(|l| l.contains("SML unreachable")).unwrap_or_default();
    assert!(!denied.status.success() && why.contains("invalid peer certificate"), "{denied:?}");
    // Each says that it is done, and of what.
    for (out, done) in [
        (&ok, "old: registered in the SML\n"),
        (&updated, "old: updated in the SML\n"),
        (&deleted, "old: removed from the SML\n"),
    ] {
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout) == done, "{done}: {out:?}");
    }
    assert!(server.state.lock().unwrap().smps.is_empty());
    let said = String::from_utf8_lossy(&announced.stdout);
    assert!(
        announced.status.success() && said.contains("Announced for ") && said.contains("sml-smp-read"),
        "{announced:?}"
    );
    assert_eq!(server.state.lock().unwrap().announced.len(), 1);
    let serials = "SELECT array_agg(DISTINCT detail->>'serial') FROM audit_log WHERE action = 'sml.smp_certificate'";
    let serials: Vec<Option<String>> = sqlx::query_scalar(serials).fetch_one(&env.st.db).await.unwrap();
    assert_eq!(serials, [Some("11".to_string())]);
    status(&env, &api_key, &local_id, "unverified", "").await;
}

/// The production flow of a partner (docs/PARTNERS.md): its request for a participant reaches the SML only after
/// the operator's verification; a sandbox client's participant never does.
#[tokio::test]
async fn a_partners_participant_reaches_the_sml_only_after_the_operators_verification() {
    let server = Server::start().await;
    let env = need_db!(server.env("sml_partner", "old").await);
    register(&env).await;
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let (_, hook) = env.call(&pkey, Method::PUT, "/v1/partner/webhook", Some(json!({ "url": env.hook_url }))).await;
    let secret = hook["secret"].as_str().unwrap().to_string();
    let (_, c) =
        env.call(&pkey, Method::POST, "/v1/partner/clients", Some(json!({ "name": "Falcon", "sandbox": false }))).await;
    let client = c["id"].as_str().unwrap().to_string();
    let path = format!("/v1/partner/clients/{client}/participants");
    let body = json!({ "identifier": SELLER, "name": "Falcon", "evidence": { "emaratax_reference": "ER-1" } });
    let (code, p) = env.call(&pkey, Method::POST, &path, Some(body)).await;
    assert_eq!((code, p["status"].as_str()), (201, Some("unverified")), "{p}");
    let id = p["id"].as_str().unwrap().to_string();
    env.run_jobs().await;
    assert!(server.state.lock().unwrap().owners.is_empty(), "nothing registered before the verification");
    // There is no way for a partner (or its client) to verify a participant.
    for path in [format!("{path}/{id}/verify"), format!("/v1/partner/participants/{id}/verify")] {
        assert_eq!(env.call(&pkey, Method::POST, &path, None).await.0, 404, "{path}");
    }
    // A sandbox client's participant is never registered.
    let (_, sb) = env.call(&pkey, Method::POST, "/v1/partner/clients", Some(json!({ "name": "Falcon (test)" }))).await;
    let sb_path = format!("/v1/partner/clients/{}/participants", sb["id"].as_str().unwrap());
    env.call(&pkey, Method::POST, &sb_path, Some(json!({ "identifier": BUYER, "name": "Oasis" }))).await;
    // The operator verifies: the SML gets it, the partner hears both steps.
    command(&env, "participant-verify", &[&id]).await.unwrap();
    env.run_jobs().await;
    let (_, l) = env.get(&pkey, &path).await;
    assert_eq!(l["items"][0]["status"], "registered", "{l}");
    assert!(l["items"][0]["status_detail"].as_str().unwrap().contains("registered in the SML"));
    let owners = server.state.lock().unwrap().owners.clone();
    assert_eq!(owners.get(SELLER).map(String::as_str), Some("old"));
    assert!(!owners.contains_key(BUYER), "{owners:?}");
    env.until("participant.registered", async || {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        env.hooks.lock().unwrap().iter().any(|(sig, b)| {
            fiscenvo_asp::crypto::verify_webhook(secret.as_bytes(), sig, b, now, 300)
                && String::from_utf8_lossy(b).contains("participant.registered")
        })
    })
    .await;
}
