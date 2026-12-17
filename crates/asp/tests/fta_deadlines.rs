//! What the MoF and FTA publications fix, and what they leave to configuration (`asp::deadlines`, docs/
//! OPERATIONS.md "Corner 5 and deadlines"): the 14-Business-Day transmission deadline of MD 197/2026 (a late
//! document is still sent and reported, with a note), corner 5's confirmation by MLS or by its signed receipt
//! (FTA_C5_CONFIRMATION; the format is in the PASR, which is not public), and our own reporting service level
//! (FTA_REPORTING_DEADLINE_HOURS, gauge asp_fta_reports_overdue).

mod common;

use std::time::Duration;

use common::*;
use fiscenvo_asp::config::C5Confirmation;
use fiscenvo_asp::fake_peer::FakePeer;
use peppol::cert::Credentials;
use peppol::testpki::self_signed;

fn uae_today() -> String {
    time::OffsetDateTime::now_utc().to_offset(time::macros::offset!(+4)).date().to_string()
}

fn issued_on(n: u32, date: &str) -> String {
    invoice(n).replace("<cbc:IssueDate>2026-12-15</cbc:IssueDate>", &format!("<cbc:IssueDate>{date}</cbc:IssueDate>"))
}

async fn events(env: &Env, key: &str, id: &str) -> Vec<(String, String)> {
    env.doc(key, id).await["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["event"].as_str().unwrap().to_string(), e["detail"].as_str().unwrap_or_default().to_string()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_transmitted_after_fourteen_business_days_is_sent_and_reported_with_a_note() {
    let env = need_db!(setup_with("fta_late", |c| c.cluster.transmission_deadline_days = 14).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    // Issued six weeks before today: late whatever the holidays. Issued today: on time.
    let six_weeks_ago = (time::OffsetDateTime::now_utc() - time::Duration::days(42)).date().to_string();
    let (code, late) = env.submit(&key, &issued_on(1, &six_weeks_ago), None).await;
    assert_eq!(code, 202, "{late}");
    let (code, on_time) = env.submit(&key, &issued_on(2, &uae_today()), None).await;
    assert_eq!(code, 202, "{on_time}");
    let late_id = late["id"].as_str().unwrap();
    let notes: Vec<_> = events(&env, &key, late_id).await.into_iter().filter(|(e, _)| e == "note").collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].1.contains("transmitted after the deadline") && notes[0].1.contains("MD 197/2026"), "{notes:?}");
    assert!(!events(&env, &key, on_time["id"].as_str().unwrap()).await.iter().any(|(e, _)| e == "note"));
    // Sent and reported all the same: the deadline is the issuer's obligation, not a reason to drop the invoice.
    env.until("both sent and reported", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND state IN ('sent', 'delivered') AND fta_state = 'accepted'").await == 2
    })
    .await;
    assert!(env.st.metrics.render("api", None).contains("asp_documents_late_total 1\n"));
}

/// A corner 5 that receipts Tax Data Documents and never sends an MLS: its URL and certificate.
async fn silent_c5() -> (String, String) {
    let (cert, key) = self_signed("POP000773");
    let peer = FakePeer::new(Credentials::from_pem(&cert, &key).unwrap(), None);
    let (l, url) = bind().await;
    serve(l, peer.router());
    (format!("{url}/as4"), cert)
}

/// Points corner 5 of the configuration's static directory at `c5`.
fn route_c5(cfg: &mut fiscenvo_asp::config::Config, (url, cert): &(String, String)) {
    let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
    let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    dir["0242:000773"] = serde_json::json!({ "url": url, "cert_pem": cert });
    let silent = format!("{path}.silent-c5.json");
    std::fs::write(&silent, dir.to_string()).unwrap();
    cfg.directory = fiscenvo_asp::config::Directory::Static { path: silent };
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corner_5_confirms_by_mls_or_by_its_signed_receipt_as_configured() {
    for (schema, mode, expected) in
        [("fta_c5_mls", C5Confirmation::Mls, "reported"), ("fta_c5_receipt", C5Confirmation::Receipt, "accepted")]
    {
        let c5 = silent_c5().await;
        let env = need_db!(
            setup_with(schema, |c| {
                c.cluster.c5_confirmation = mode;
                route_c5(c, &c5);
            })
            .await
        );
        let ((_, key), _) = env.seller_and_buyer().await;
        let (code, doc) = env.submit(&key, &invoice(1), None).await;
        assert_eq!(code, 202, "{doc}");
        let id = doc["id"].as_str().unwrap().to_string();
        env.until("the seller's report receipted", async || {
            env.count(&format!("SELECT count(*) FROM documents WHERE id = '{id}' AND tdd_receipt IS NOT NULL")).await
                == 1
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let fta: String = sqlx::query_scalar("SELECT fta_state FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
        assert_eq!(fta, expected, "{mode:?}");
        if mode == C5Confirmation::Receipt {
            let ev = events(&env, &key, &id).await;
            assert!(
                ev.iter().any(|(e, d)| e == "fta_accepted" && d.contains("signed receipt is the confirmation")),
                "{ev:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_not_confirmed_within_the_service_level_show_as_overdue() {
    let env = need_db!(setup("fta_overdue").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (_, doc) = env.submit(&key, &invoice(1), None).await;
    let id = doc["id"].as_str().unwrap();
    let day = Duration::from_secs(86_400);
    let q = fiscenvo_asp::metrics::queue(&env.st.db, day).await.unwrap();
    assert_eq!(q.fta_overdue, 0, "a fresh document is not overdue");
    sqlx::query("UPDATE documents SET created_at = now() - interval '25 hours' WHERE id = $1::uuid")
        .bind(id)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(fiscenvo_asp::metrics::queue(&env.st.db, day).await.unwrap().fta_overdue, 1);
    let text = env.st.metrics.render("worker", fiscenvo_asp::metrics::queue(&env.st.db, day).await);
    assert!(text.contains("asp_fta_reports_overdue 1\n"), "{text}");
    sqlx::query("UPDATE documents SET fta_state = 'accepted' WHERE id = $1::uuid")
        .bind(id)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(fiscenvo_asp::metrics::queue(&env.st.db, day).await.unwrap().fta_overdue, 0);
}
