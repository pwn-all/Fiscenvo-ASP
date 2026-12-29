//! The reports of Slovakia and Oman (`asp::corner5`), from the submission to the authority's answer. The UAE's are in
//! tests/pasr_edec.rs; that these reports satisfy the authorities' own rules, in tests/official_rules.rs.
mod common;

#[path = "common/dns.rs"]
mod dns;

use common::fault::{Fault, Proxy, Weather};
use common::samples::{SAMPLES, SLOVAK, Sample};
use common::*;
use fiscenvo_asp::fake_peer::FakePeer;
use fiscenvo_asp::transport::Lookup;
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
    /// The access point of every buyer that is on Peppol.
    c3: FakePeer,
    key: String,
}

fn omani() -> &'static Sample {
    SAMPLES.iter().find(|s| s.spec == "pint-om" && !s.self_billed).unwrap()
}

/// A Slovak and an Omani seller, their buyers at another access point, and a corner 5 that takes both countries' reports
/// at an address below its SPID.
async fn world(schema: &str) -> Option<World> {
    let (cert, key) = self_signed("POP000333");
    let c3 = FakePeer::new(Credentials::from_pem(&cert, &key).unwrap(), None);
    let (l, url) = bind().await;
    serve(l, c3.clone().router());
    let international = international().await;
    let env = setup_with(schema, |c| {
        international(c);
        c.country = "SK".into();
        c.specifications = fiscenvo_asp::spec::parse_list(["pint-om", "bis-billing-3"].into_iter()).unwrap();
        c.c5 = [("SK", "0242:000773-SVK".to_string()), ("OM", "0242:000773-OMN".to_string())].into();
        // The second is a real buyer that no report goes out about: it gets its invoice.
        c.report_only_endpoints = vec!["0248:997770000097".into(), AT_BUYER.into()];
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for spis in c.c5.values() {
            peers[spis] = peers["0242:000773"].clone();
        }
        for buyer in [SLOVAK.buyer.endpoint, omani().buyer.endpoint, AT_BUYER] {
            peers[buyer] = json!({ "url": format!("{url}/as4"), "cert_pem": cert });
        }
        std::fs::write(path, peers.to_string()).unwrap();
    })
    .await?;
    let (client, key) = env.client("Seller", ALL).await;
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

    /// The buyer's access point refuses the document.
    async fn refuse(&self, id: &str) {
        let sbdh: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
            .bind(id)
            .fetch_one(&self.env.st.db)
            .await
            .unwrap();
        let (h, xml) = mls_message("000333", &sbdh, Code::Rejected);
        assert_eq!(self.env.as4_send(&self.c3.creds, &h, &xml, &new_message_id()).await.0, 200);
    }

    async fn cancel(&self, id: &str) -> (u16, Value) {
        let body = Some(json!({ "reason": "wrong buyer" }));
        self.env.call(&self.key, M::POST, &format!("/v1/documents/{id}/cancel"), body).await
    }

    /// The reports corner 5 has: type code, scope, UUID; and that each went out as the architectures say.
    fn reports(&self, country: &str) -> Vec<(String, String, String)> {
        let all = self.env.c5.received.lock().unwrap().clone();
        let of = |xml: &str, tag: &str| {
            let from = xml.find(&format!(":{tag}>")).unwrap() + tag.len() + 2;
            xml[from..from + xml[from..].find('<').unwrap()].to_string()
        };
        let mut out = vec![];
        for sbd in &all {
            let (h, xml) = sbdh::parse(sbd).unwrap();
            if h.country_c1.as_deref() != Some(country) {
                continue;
            }
            assert_eq!((h.mls_type.as_deref(), h.type_version.as_str()), (Some("ALWAYS_SEND"), "1.0"));
            assert!(h.receiver.value.starts_with("0242:000773-"), "{}", h.receiver.value);
            assert!(h.document_type.value.starts_with(&h.standard), "{}", h.document_type.value);
            let type_code = if country == "SK" { "TaxDataTypeCode" } else { "DocumentTypeCode" };
            out.push((of(&xml, type_code), of(&xml, "DocumentScope"), of(&xml, "UUID")));
        }
        out
    }

    /// Of the first letters of `reports`: "SRD" for a report, its replacement and its withdrawal, all of one UUID.
    fn story(&self, country: &str, uuid: &str) -> String {
        self.reports(country).into_iter().filter(|r| r.2 == uuid).map(|r| r.0).collect()
    }

    async fn sql(&self, statement: &'static str, id: &str) {
        sqlx::query(statement).bind(Uuid::parse_str(id).unwrap()).execute(&self.env.st.db).await.unwrap();
    }

    /// Corner 5 answers the report about `id` now, from the address `sender`.
    async fn answered(&self, id: &str, sender: &str) {
        let instance: String = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
            .bind(id)
            .fetch_one(&self.env.st.db)
            .await
            .unwrap();
        let (mut h, mls) = mls_message("000773", &instance, Code::Accepted);
        h.sender.value = sender.into();
        assert_eq!(self.env.as4_send(&self.env.c5.creds, &h, &mls, &new_message_id()).await.0, 200);
    }

    async fn conflict(&self, xml: &str, why: &str) {
        let (code, v) = self.env.submit(&self.key, xml, None).await;
        assert!(code == 409 && v.to_string().contains(why), "{code} {v}");
    }

    fn verdict(&self, code: Option<Code>) {
        *self.env.c5.verdict.lock().unwrap() = code;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_slovak_invoice_is_corrected_or_cancelled() {
    let w = need_db!(world("c5_sk").await);
    let xml = SLOVAK.document(Kind::Invoice, 1).unwrap();
    let first = w.accepted(&xml).await;
    w.reaches(&first, "sent", "accepted").await;
    let s = w.reports("SK");
    assert_eq!((s.len(), s[0].0.as_str()), (1, "S"), "{s:?}");
    // While the buyer has it, the number is taken.
    assert_eq!(w.env.submit(&w.key, &xml, None).await.0, 409);
    assert_eq!(w.cancel(&first).await.0, 409);

    // Its report stands when the buyer's access point refuses it: the correction replaces both.
    w.refuse(&first).await;
    let d = w.reaches(&first, "failed", "accepted").await;
    assert!(d["events"].to_string().contains("under the same number"), "{d}");
    let second = w.accepted(&xml.replace("Street 1", "Street 2")).await;
    w.reaches(&second, "sent", "accepted").await;
    let d = w.env.doc(&w.key, &first).await;
    assert!(d["state"] == "rejected" && d.to_string().contains(&format!("its correction {second}")), "{d}");
    // It was accepted once: who and how much stays with it.
    let amounts = json!([d["seller_name"], d["buyer_name"], d["currency"], d["amount_due"], d["due_date"]]);
    assert_eq!(amounts, json!(["AccountingSupplierParty", "AccountingCustomerParty", "EUR", "184.50", null]));
    let r = w.reports("SK");
    assert_eq!((r.len(), r[1].0.as_str(), &r[1].2), (2, "R", &s[0].2), "{r:?}");

    // Or the client gives it up.
    w.refuse(&second).await;
    w.reaches(&second, "failed", "accepted").await;
    let (code, v) = w.cancel(&second).await;
    assert_eq!(code, 202, "{v}");
    // The answer was lost, and the client asks again.
    let (code, v) = w.cancel(&second).await;
    assert!(code == 409 && v.to_string().contains("nothing is left to cancel"), "{code} {v}");
    w.reaches(&second, "failed", "withdrawn").await;
    let d = w.reports("SK");
    assert_eq!((d.len(), d[2].0.as_str(), &d[2].2), (3, "D", &s[0].2), "{d:?}");
    assert_eq!(w.cancel(&second).await.0, 409);
    let third = w.accepted(&xml).await;
    w.reaches(&third, "sent", "accepted").await;
    let again = w.reports("SK");
    assert_eq!((again.len(), again[3].0.as_str()), (4, "S"));
    assert_ne!(again[3].2, s[0].2, "a report of its own");

    // The authority refuses a report: the operator sends it again.
    w.verdict(Some(Code::Rejected));
    let fourth = w.accepted(&SLOVAK.document(Kind::CreditNote, 2).unwrap()).await;
    w.reaches(&fourth, "sent", "rejected").await;
    w.verdict(Some(Code::Accepted));
    fiscenvo_asp::cli::command(&w.env.st, "document-retry", std::slice::from_ref(&fourth)).await.unwrap();
    w.reaches(&fourth, "sent", "accepted").await;
    let r = w.reports("SK");
    assert_eq!((r.len(), r[5].0.as_str(), &r[5].2), (6, "R", &r[4].2), "{r:?}");
}

/// Its SMP answers 404 during a change, or the SML does not know it for a moment: the authority exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_wait_for_a_corner_5_that_cannot_be_found() {
    let mut w = need_db!(world("c5_unfound").await);
    let known = w.env.st.lookup.clone();
    let Lookup::Static(all) = known.as_ref() else { unreachable!() };
    let without = all.iter().filter(|(id, _)| !id.contains("000773")).map(|(id, ep)| (id.clone(), ep.clone()));
    let unknown = std::sync::Arc::new(Lookup::Static(without.collect()));
    let waits = async |env: &Env, kind: &str| {
        for _ in 0..2 {
            env.run_jobs().await;
        }
        let (open, why): (bool, String) = sqlx::query_as(
            "SELECT done_at IS NULL, coalesce(last_error, '') FROM jobs WHERE kind = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(kind)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
        assert!(open && why.contains("not in the static directory"), "{kind}: {why}");
    };
    w.env.st.lookup = unknown.clone();
    let id = w.accepted(&SLOVAK.document(Kind::Invoice, 1).unwrap()).await;
    waits(&w.env, "report").await;
    w.reaches(&id, "sent", "pending").await;
    w.env.st.lookup = known.clone();
    w.reaches(&id, "sent", "accepted").await;
    // The withdrawal of a report too.
    w.refuse(&id).await;
    w.reaches(&id, "failed", "accepted").await;
    w.env.st.lookup = unknown;
    assert_eq!(w.cancel(&id).await.0, 202);
    waits(&w.env, "report_withdraw").await;
    w.env.st.lookup = known.clone();
    w.reaches(&id, "failed", "withdrawn").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slovakia_gets_domestic_sales_of_vat_payers_and_from_the_sender_only() {
    let w = need_db!(world("c5_sk_scope").await);
    // A buyer who is not on Peppol yet: reported, and the seller learns that nobody got it.
    let nowhere = SLOVAK.document(Kind::Invoice, 1).unwrap().replace(">2020317079<", ">2020317090<");
    let id = w.accepted(&nowhere).await;
    w.reaches(&id, "validated", "accepted").await;
    w.env.until("told", async || w.env.doc(&w.key, &id).await.to_string().contains("only reported")).await;
    assert_eq!((w.reports("SK").len(), w.c3.received.lock().unwrap().len()), (1, 0));
    let abroad = bis_invoice(2, SLOVAK.seller.endpoint, AT_BUYER);
    let no_vat = SLOVAK.document(Kind::Invoice, 3).unwrap().replacen(
        "<cac:PartyTaxScheme><cbc:CompanyID>SK2020317068</cbc:CompanyID><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>",
        "",
        1,
    );
    for (xml, why) in [(abroad, "not a domestic sale"), (no_vat, "no VAT identifier")] {
        let id = w.accepted(&xml).await;
        let d = w.reaches(&id, "sent", "not_required").await;
        assert!(d.to_string().contains(why), "{d}");
    }
    // What a Slovak participant here receives, its sender's access point has reported.
    let xml = SLOVAK.document(Kind::Invoice, 4).unwrap();
    let xml = xml.replace("2020317068", "2020317057").replace("2020317079", "2020317068");
    inbound(&w, &xml, "0245:2020317057", SLOVAK.seller.endpoint).await;
    assert_eq!(states(&w).await, [("validated".to_string(), "not_required".to_string())]);
    assert_eq!(w.reports("SK").len(), 1);
}

/// Only reported is for good: the lookup has to say three times in a row that the buyer is not there, not once in an outage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_moment_without_the_buyer_in_the_dns_makes_no_slovak_invoice_only_reported() {
    let w = need_db!(world("c5_sk_dns").await);
    let buyer = SLOVAK.buyer.endpoint;
    // A worker that asks the SML's DNS.
    let zone: dns::Zone = Default::default();
    let mut servers = hickory_resolver::config::NameServerConfig::udp_and_tcp("127.0.0.1".parse().unwrap());
    let port = dns::dns(zone.clone()).await.port();
    servers.connections.iter_mut().for_each(|c| c.port = port);
    let resolver = hickory_resolver::Resolver::builder_with_config(
        hickory_resolver::config::ResolverConfig::from_parts(None, vec![], vec![servers]),
        Default::default(),
    );
    let mut asks = w.env.st.clone();
    asks.lookup = std::sync::Arc::new(fiscenvo_asp::transport::Lookup::Sml {
        zone: dns::ZONE.into(),
        resolver: resolver.build().unwrap(),
    });
    // The DNS's answers to the attempts one after the other: there is no such name, or a failure.
    let attempts = async |answers: &[bool]| {
        for no_such_name in answers {
            zone.lock().unwrap().clear();
            if !no_such_name {
                zone.lock().unwrap().insert(dns::bdxl(buyer), "servfail".into());
            }
            sqlx::query("UPDATE jobs SET run_at = now() WHERE done_at IS NULL").execute(&w.env.st.db).await.unwrap();
            fiscenvo_asp::jobs::run_due(&asks).await.unwrap();
        }
    };
    let reported = async |n: u32| {
        let id = w.accepted(&SLOVAK.document(Kind::Invoice, n).unwrap()).await;
        w.sql("UPDATE jobs SET kind = 'held' WHERE ref_id = $1 AND kind = 'send'", &id).await;
        // The report does not wait for any of this.
        w.reaches(&id, "validated", "accepted").await;
        w.sql("UPDATE jobs SET kind = 'send' WHERE ref_id = $1 AND kind = 'held'", &id).await;
        id
    };
    let told = async |id: &str| w.env.doc(&w.key, id).await.to_string().contains("only reported");
    let first = reported(1).await;
    attempts(&[true, true, false, true, true]).await;
    assert!(!told(&first).await, "never three times in a row");
    // The buyer is found again.
    w.reaches(&first, "sent", "accepted").await;
    assert_eq!(w.c3.received.lock().unwrap().len(), 1);

    let second = reported(2).await;
    attempts(&[true, true]).await;
    assert!(!told(&second).await);
    // Whoever has it tried now, because the buyer says that he is there, does not bring that about: the looks begin again.
    // (Release 2.0.1 kept the looks, and not what the job waited for.)
    w.sql("UPDATE jobs SET waits_for = NULL WHERE ref_id = $1 AND kind = 'send'", &second).await;
    for _ in 0..3 {
        fiscenvo_asp::cli::command(&w.env.st, "document-retry", std::slice::from_ref(&second)).await.unwrap();
        fiscenvo_asp::jobs::run_due(&asks).await.unwrap();
        assert!(!told(&second).await);
    }
    attempts(&[true]).await;
    assert!(!told(&second).await, "the second look");
    // The next look is not before the name servers on the way have forgotten the last answer, whatever else gets through, and
    // the looks are no failures. Until then its client hears that the buyer is not to be found.
    let waits =
        "SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL AND attempts = 0 AND waits_for = 'registration'
                    AND run_at > now() + interval '15 minutes'";
    assert_eq!(w.env.count(waits).await, 1);
    w.sql("UPDATE jobs SET created_at = created_at - interval '11 minutes' WHERE ref_id = $1", &second).await;
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'delay'").execute(&w.env.st.db).await.unwrap();
    fiscenvo_asp::jobs::run_due(&asks).await.unwrap();
    let delay = w.env.doc(&w.key, &second).await["delay"].to_string();
    assert!(delay.contains("the Peppol directory does not know the receiver"), "{delay}");
    // Many Slovak buyers are not on Peppol: nothing that the operator has to look into.
    let zero = std::time::Duration::ZERO;
    let queue = fiscenvo_asp::metrics::queue(&w.env.st.db, zero, zero).await.unwrap();
    assert_eq!(queue.documents_delayed, 0);
    // Nor does each document that arrives somewhere ask whether this one waited for that.
    assert!(asks.metrics.nobody_waits.load(std::sync::atomic::Ordering::Relaxed));
    attempts(&[true]).await;
    assert!(told(&second).await && w.env.doc(&w.key, &second).await["delay"].is_null());
    assert_eq!((w.reports("SK").len(), w.c3.received.lock().unwrap().len()), (2, 1));
}

/// A bad day between us, the buyers' access point and corner 5, while buyers refuse documents and sellers correct them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_bad_lines_every_slovak_and_omani_report_arrives_once_and_in_order() {
    const N: u32 = 8;
    let mut w = need_db!(world("c5_weather").await);
    let mut cfg = (*w.env.st.cfg).clone();
    cfg.http_timeout = std::time::Duration::from_secs(5);
    let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
    let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    // CHAOS_SEED: another day.
    let day: u64 = std::env::var("CHAOS_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    for (n, of) in [SLOVAK.buyer.endpoint, "0242:000773-SVK"].into_iter().enumerate() {
        let url = peers[of]["url"].as_str().unwrap().to_string();
        let line = Proxy::to(&url).await;
        let (seed, delay) = (day.wrapping_mul(1000) + n as u64, std::time::Duration::from_millis(20));
        line.set(Fault::Weather(Weather { seed, delay, loss: 5, breaks: 35 }));
        for p in peers.as_object_mut().unwrap().values_mut().filter(|p| p["url"] == url) {
            p["url"] = json!(line.front(&url));
        }
    }
    std::fs::write(path, peers.to_string()).unwrap();
    w.env.st = fiscenvo_asp::AppState::with_pool(cfg, w.env.st.db.clone()).unwrap();

    let mut sales = vec![];
    for n in 1..=N {
        for (country, sample) in [("SK", &SLOVAK), ("OM", omani())] {
            let xml = sample.document(Kind::Invoice, n).unwrap();
            sales.push((country, xml.clone(), w.accepted(&xml).await));
        }
    }
    // Every second one of a country is refused, and its correction submitted until its number is free.
    let mut corrections = std::collections::HashMap::new();
    let refused: Vec<_> = sales.iter().enumerate().filter(|(i, _)| i % 4 < 2).map(|(_, s)| s.clone()).collect();
    for (_, _, id) in &refused {
        w.env.until("sent", async || w.env.doc(&w.key, id).await["state"] == "sent").await;
        w.refuse(id).await;
    }
    for (_, xml, id) in &refused {
        for tries in 0.. {
            let (code, v) = w.env.submit(&w.key, &xml.replace("Street 1", "Street 2"), None).await;
            if code == 202 {
                corrections.insert(id.clone(), v["id"].as_str().unwrap().to_string());
                break;
            }
            assert!(code == 409 && tries < 200, "{code} {v}");
            w.env.run_jobs().await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    for (_, _, id) in &sales {
        w.reaches(corrections.get(id).unwrap_or(id), "sent", "accepted").await;
    }
    // The first report about a document has the UUID of the document's record here.
    for (country, _, id) in &sales {
        let (first, second) = match (corrections.get(id), *country) {
            (None, _) => ("S", None),
            (Some(_), "SK") => ("SR", None),
            (Some(by), _) => ("SD", Some(by)),
        };
        assert_eq!(w.story(country, id), first, "{country} {id}");
        if let Some(by) = second {
            assert_eq!(w.story(country, by), "S");
        }
    }
    let half = (N / 2) as usize;
    assert_eq!((w.reports("SK").len(), w.reports("OM").len()), (N as usize + half, N as usize + 2 * half));
    assert_eq!(w.c3.received.lock().unwrap().len(), 2 * N as usize + 2 * half, "a copy each at the buyers");
    let repeated = w.env.st.metrics.jobs_retried.load(std::sync::atomic::Ordering::Relaxed);
    assert!(repeated > 0, "the lines were bad");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_omani_report_is_withdrawn_before_the_correction() {
    let w = need_db!(world("c5_om").await);
    let xml = omani().document(Kind::Invoice, 1).unwrap();
    let given = xml.split("<cbc:UUID>").nth(1).unwrap()[..36].to_string();
    let xml = xml.replacen(&format!("<cbc:UUID>{given}</cbc:UUID>"), "", 1);
    let first = w.accepted(&xml).await;
    let d = w.reaches(&first, "sent", "accepted").await;
    let computed = Uuid::parse_str(d["uuid"].as_str().unwrap()).unwrap();
    assert_eq!(computed.get_version_num(), 5);
    let sent = w.c3.received.lock().unwrap()[0].clone();
    assert!(sent.contains(&format!(">{computed}</cbc:UUID>")), "the buyer gets it with its UUID");
    let s = w.reports("OM");
    assert_eq!((s.len(), s[0].0.as_str(), s[0].1.as_str()), (1, "S", "D"), "{s:?}");

    // The buyer's access point refuses it, and the authority has not confirmed the withdrawal yet.
    w.verdict(None);
    w.refuse(&first).await;
    w.env.until("withdrawal sent", async || w.reports("OM").len() == 2).await;
    let (code, v) = w.env.submit(&w.key, &xml, None).await;
    assert_eq!(code, 409, "{v}");
    assert!(v.to_string().contains("still open"), "{v}");
    let instance: String = sqlx::query_scalar(
        "SELECT tdd_withdraw_instance_id FROM documents WHERE id = $1::uuid AND tdd_withdraw_receipt IS NOT NULL",
    )
    .bind(&first)
    .fetch_one(&w.env.st.db)
    .await
    .unwrap();
    let (h, mls) = mls_message("000773", &instance, Code::Accepted);
    assert_eq!(w.env.as4_send(&w.env.c5.creds, &h, &mls, &new_message_id()).await.0, 200);
    w.reaches(&first, "failed", "withdrawn").await;
    w.verdict(Some(Code::Accepted));
    let second = w.accepted(&xml).await;
    w.reaches(&second, "sent", "accepted").await;
    let r = w.reports("OM");
    assert_eq!(r.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["S", "D", "S"]);
    assert!(r[1].2 == s[0].2 && r[2].2 != s[0].2, "{r:?}");

    // An export has nobody on Peppol to go to.
    let export = omani()
        .document(Kind::Invoice, 2)
        .unwrap()
        .replace(">OM1345678901</cbc:EndpointID>", ">997770000097</cbc:EndpointID>");
    let id = w.accepted(&export).await;
    w.reaches(&id, "validated", "accepted").await;
    assert_eq!(w.reports("OM")[3].1, "INP");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oman_hears_from_the_receiver_too() {
    let w = need_db!(world("c5_om_in").await);
    let (here, there) = (omani().seller.endpoint, omani().buyer.endpoint);
    let swapped = |n: u32| {
        let xml = omani().document(Kind::Invoice, n).unwrap();
        xml.replace("OM1234567890", "#").replace("OM1345678901", "OM1234567890").replace('#', "OM1345678901")
    };
    inbound(&w, &swapped(1), there, here).await;
    w.env.until("reported", async || states(&w).await == [("validated".into(), "accepted".into())]).await;
    assert_eq!((w.reports("OM").len(), w.reports("OM")[0].0.as_str()), (1, "S"));
    // One that was refused, and one from abroad, are not.
    inbound(&w, &swapped(2).replace(">One<", ">REFUSE<"), there, here).await;
    let abroad = swapped(3).replace("schemeID=\"0248\">OM1345678901", "schemeID=\"0192\">991825827");
    inbound(&w, &abroad, NO_SELLER, here).await;
    let all = states(&w).await;
    assert_eq!(all[1..], [("rejected".into(), "not_required".into()), ("validated".into(), "not_required".into())]);
    assert_eq!(w.reports("OM").len(), 1);
}

/// Whatever happens to a correction, no report is left standing at the authority, and none overtakes another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slovak_report_is_never_abandoned() {
    let w = need_db!(world("c5_sk_open").await);
    // The correction is refused and cancelled before its own report went out: the first one is still there.
    for (n, resumed) in [(1, true), (2, false)] {
        let xml = SLOVAK.document(Kind::Invoice, n).unwrap();
        let first = w.accepted(&xml).await;
        w.reaches(&first, "sent", "accepted").await;
        let uuid = w.reports("SK").pop().unwrap().2;
        w.refuse(&first).await;
        let second = w.accepted(&xml).await;
        assert!(fiscenvo_asp::pipeline::retry(&w.env.st, Uuid::parse_str(&first).unwrap()).await.unwrap().is_empty());
        w.sql("UPDATE jobs SET kind = 'held' WHERE ref_id = $1 AND kind = 'report'", &second).await;
        w.reaches(&second, "sent", "pending").await;
        w.refuse(&second).await;
        w.conflict(&xml, "never reached the tax authority").await;
        assert_eq!(w.cancel(&second).await.0, 202);
        // The receiver refuses it once more: nothing stands any longer.
        w.refuse(&second).await;
        let d = w.env.doc(&w.key, &second).await.to_string();
        assert_eq!(d.matches("under the same number").count(), 1, "{d}");
        if resumed {
            w.sql("UPDATE jobs SET kind = 'report' WHERE ref_id = $1 AND kind = 'held'", &second).await;
        } else {
            // It failed for good: the withdrawal says so, and the operator sends both.
            w.sql("UPDATE documents SET fta_state = 'failed' WHERE id = $1", &second).await;
            for _ in 0..3 {
                w.env.run_jobs().await;
            }
            assert_eq!(w.story("SK", &uuid), "S");
            assert!(w.env.doc(&w.key, &second).await.to_string().contains("document-retry sends both"));
            let queued = fiscenvo_asp::pipeline::retry(&w.env.st, Uuid::parse_str(&second).unwrap()).await.unwrap();
            assert_eq!(queued, ["report", "report_withdraw"]);
        }
        w.reaches(&second, "failed", "withdrawn").await;
        assert_eq!(w.story("SK", &uuid), "SRD");
    }

    // A correction that is not reported cannot replace a report.
    let xml = SLOVAK.document(Kind::Invoice, 3).unwrap();
    let abroad = xml.replace("schemeID=\"0245\">2020317079<", "schemeID=\"9915\">test<");
    assert_ne!(xml, abroad);
    let first = w.accepted(&xml).await;
    w.reaches(&first, "sent", "accepted").await;
    w.refuse(&first).await;
    w.conflict(&abroad, "cancel that one first").await;
    assert_eq!(w.cancel(&first).await.0, 202);
    w.reaches(&first, "failed", "withdrawn").await;
    w.accepted(&abroad).await;

    // Corner 5 has not answered yet: neither a replacement nor a withdrawal may arrive before the report is processed.
    w.verdict(None);
    for (n, answered) in [(4, true), (5, false)] {
        let xml = SLOVAK.document(Kind::Invoice, n).unwrap();
        let first = w.accepted(&xml).await;
        w.reaches(&first, "sent", "reported").await;
        if !answered {
            // Its receipt was lost and the attempts ran out: it may be there all the same.
            w.sql(
                "UPDATE documents SET fta_state = 'failed', tdd_receipt = NULL, tdd_sent_at = NULL WHERE id = $1",
                &first,
            )
            .await;
            w.sql("DELETE FROM peer_acceptances WHERE ref_id = $1 AND transmission = 'tdd'", &first).await;
            w.sql("UPDATE tdd_attempts SET receipt = NULL, sent_at = NULL WHERE document_id = $1", &first).await;
        }
        let uuid = w.reports("SK").pop().unwrap().2;
        w.refuse(&first).await;
        w.conflict(&xml, "still open").await;
        assert_eq!(w.cancel(&first).await.0, 202);
        for _ in 0..3 {
            w.env.run_jobs().await;
        }
        assert_eq!(w.story("SK", &uuid), "S");
        match answered {
            true => w.answered(&first, "0242:000773").await,
            false => {
                w.sql(
                    "UPDATE tdd_attempts SET dispatched_at = now() - interval '1 hour' WHERE document_id = $1",
                    &first,
                )
                .await
            }
        }
        w.env.until("withdrawal sent", async || w.story("SK", &uuid) == "SD").await;
    }
    w.verdict(Some(Code::Accepted));

    // The receipt of its delivery is not recorded yet: a replaced document's jobs would never do it.
    let xml = SLOVAK.document(Kind::Invoice, 6).unwrap();
    let first = w.accepted(&xml).await;
    w.reaches(&first, "sent", "accepted").await;
    w.refuse(&first).await;
    w.sql("UPDATE documents SET as4_message_id = encode(receipt, 'hex'), receipt = NULL WHERE id = $1", &first).await;
    w.conflict(&xml, "not recorded yet").await;
    w.sql("UPDATE documents SET receipt = decode(as4_message_id, 'hex') WHERE id = $1", &first).await;
    w.accepted(&xml).await;

    // Corner 5's access point refuses the correction's report for good: the operator still owes it.
    let xml = SLOVAK.document(Kind::Invoice, 8).unwrap();
    let first = w.accepted(&xml).await;
    w.reaches(&first, "sent", "accepted").await;
    let uuid = w.reports("SK").pop().unwrap().2;
    w.refuse(&first).await;
    let refuses = |now| w.env.c5.refuse.store(now, std::sync::atomic::Ordering::Relaxed);
    refuses(true);
    let second = w.accepted(&xml).await;
    w.reaches(&second, "sent", "failed").await;
    w.refuse(&second).await;
    w.conflict(&xml, "never reached the tax authority").await;
    refuses(false);
    let queued = fiscenvo_asp::pipeline::retry(&w.env.st, Uuid::parse_str(&second).unwrap()).await.unwrap();
    assert_eq!(queued, ["report"]);
    w.reaches(&second, "failed", "accepted").await;
    assert_eq!(w.story("SK", &uuid), "SR");

    // It has answered the correction's report; the receipt was lost, and the repeat is refused: the report is there. Also when
    // the issuer has cancelled the correction before the answer comes.
    for (n, answers_first, cancelled) in [(9, true, false), (10, false, false), (11, false, true)] {
        let xml = SLOVAK.document(Kind::Invoice, n).unwrap();
        let first = w.accepted(&xml).await;
        w.reaches(&first, "sent", "accepted").await;
        let uuid = w.reports("SK").pop().unwrap().2;
        w.refuse(&first).await;
        w.verdict(answers_first.then_some(Code::Accepted));
        let second = w.accepted(&xml).await;
        w.reaches(&second, "sent", if answers_first { "accepted" } else { "reported" }).await;
        w.sql("UPDATE documents SET tdd_receipt = NULL, tdd_sent_at = NULL WHERE id = $1", &second).await;
        w.sql("UPDATE tdd_attempts SET receipt = NULL, sent_at = NULL WHERE document_id = $1", &second).await;
        w.sql("DELETE FROM peer_acceptances WHERE ref_id = $1 AND transmission LIKE 'tdd%'", &second).await;
        w.sql("UPDATE jobs SET done_at = NULL, attempts = 0 WHERE ref_id = $1 AND kind = 'report'", &second).await;
        refuses(true);
        w.env
            .until("refused", async || {
                w.env.count("SELECT count(*) FROM jobs WHERE kind = 'report' AND done_at IS NULL").await == 0
            })
            .await;
        refuses(false);
        let unsure =
            "SELECT count(*) FROM documents WHERE tdd_uuid IS NOT NULL AND tdd_receipt IS NULL AND state = 'sent'";
        assert_eq!(w.env.count(unsure).await, 1, "no receipt came");
        if cancelled {
            w.refuse(&second).await;
            assert_eq!(w.cancel(&second).await.0, 202);
            for _ in 0..3 {
                w.env.run_jobs().await;
            }
            assert_eq!(w.story("SK", &uuid), "SR", "it is perhaps there: the withdrawal waits for the answer");
            w.answered(&second, "0242:000773").await;
            w.verdict(Some(Code::Accepted));
            w.reaches(&second, "failed", "withdrawn").await;
            assert_eq!(w.story("SK", &uuid), "SRD");
            continue;
        }
        if !answers_first {
            w.answered(&second, "0242:000773").await;
            w.verdict(Some(Code::Accepted));
        }
        assert_eq!(w.env.doc(&w.key, &second).await["fta_state"], "accepted");
        w.refuse(&second).await;
        let third = w.accepted(&xml).await;
        w.reaches(&third, "sent", "accepted").await;
        assert_eq!(w.story("SK", &uuid), "SRR");
    }
    // Cancelled and answered before the repeat is refused.
    let xml = SLOVAK.document(Kind::Invoice, 12).unwrap();
    let first = w.accepted(&xml).await;
    w.reaches(&first, "sent", "accepted").await;
    let uuid = w.reports("SK").pop().unwrap().2;
    w.refuse(&first).await;
    w.verdict(None);
    let second = w.accepted(&xml).await;
    w.reaches(&second, "sent", "reported").await;
    w.sql("UPDATE documents SET tdd_receipt = NULL, tdd_sent_at = NULL WHERE id = $1", &second).await;
    w.sql("UPDATE tdd_attempts SET receipt = NULL, sent_at = NULL WHERE document_id = $1", &second).await;
    w.sql("DELETE FROM peer_acceptances WHERE ref_id = $1 AND transmission LIKE 'tdd%'", &second).await;
    w.sql("UPDATE jobs SET done_at = NULL, attempts = 0 WHERE ref_id = $1 AND kind = 'report'", &second).await;
    w.refuse(&second).await;
    assert_eq!(w.cancel(&second).await.0, 202);
    w.answered(&second, "0242:000773").await;
    refuses(true);
    let open = "SELECT count(*) FROM jobs WHERE kind = 'report' AND done_at IS NULL";
    w.env.until("refused", async || w.env.count(open).await == 0).await;
    refuses(false);
    w.verdict(Some(Code::Accepted));
    w.reaches(&second, "failed", "withdrawn").await;
    assert_eq!(w.story("SK", &uuid), "SRD");

    // An Omani stand-in for a buyer is nobody in Slovakia.
    let nobody = SLOVAK.document(Kind::Invoice, 7).unwrap();
    let nobody = nobody.replace("schemeID=\"0245\">2020317079<", "schemeID=\"0248\">997770000097<");
    let id = w.accepted(&nobody).await;
    w.reaches(&id, "failed", "not_required").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oman_gets_each_report_once_and_under_the_right_uuid() {
    let w = need_db!(world("c5_om_once").await);
    let xml = omani().document(Kind::Invoice, 1).unwrap();
    let (code, v) = w.env.submit(&w.key, &xml.replace(">S-1<", ">S-2<"), None).await;
    assert!(code == 422 && v.to_string().contains("asp-om-uuid"), "copied with its UUID: {code} {v}");
    let (code, v) = w.env.submit(&w.key, &xml.replace(">S-1<", ">S-2<").replace("@om-1", "&#64;om-1"), None).await;
    assert!(code == 422 && v.to_string().contains("asp-om-uuid"), "however it is written: {code} {v}");

    // Without an answer the operator must not send it again.
    w.verdict(None);
    let id = w.accepted(&xml).await;
    w.reaches(&id, "sent", "reported").await;
    w.sql("UPDATE documents SET tdd_sent_at = now() - interval '1 hour' WHERE id = $1", &id).await;
    let document = Uuid::parse_str(&id).unwrap();
    let retried = fiscenvo_asp::pipeline::retry_with(&w.env.st, document, true, "operator").await.unwrap();
    assert!(retried.queued.is_empty() && !retried.needs_c5_confirmation);
    // Another address below the authority's SPID is not its corner 5.
    w.answered(&id, "0242:000773-OTHER").await;
    assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "reported");
    w.answered(&id, "0242:000773-OMN").await;
    assert_eq!(w.env.doc(&w.key, &id).await["fta_state"], "accepted");
    // Both receipts were lost until the attempts ran out: the answers show that the messages had arrived.
    let id = w.accepted(&omani().document(Kind::Invoice, 6).unwrap()).await;
    w.reaches(&id, "sent", "reported").await;
    w.sql("UPDATE documents SET state = 'failed', fta_state = 'failed' WHERE id = $1", &id).await;
    w.answered(&id, "0242:000773-OMN").await;
    let sbdh: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&w.env.st.db)
        .await
        .unwrap();
    let (h, mls) = mls_message("000333", &sbdh, Code::Accepted);
    assert_eq!(w.env.as4_send(&w.c3.creds, &h, &mls, &new_message_id()).await.0, 200);
    let d = w.env.doc(&w.key, &id).await;
    assert_eq!((d["state"].as_str(), d["fta_state"].as_str()), (Some("delivered"), Some("accepted")), "{d}");
    w.verdict(Some(Code::Accepted));

    // A worker that does not know the authority yet leaves its report to one that does.
    let xml = omani().document(Kind::Invoice, 3).unwrap();
    let id = w.accepted(&xml).await;
    let mut old = w.env.st.clone();
    let mut cfg = (*old.cfg).clone();
    cfg.c5.remove("OM");
    old.cfg = std::sync::Arc::new(cfg);
    fiscenvo_asp::jobs::run_due(&old).await.unwrap();
    w.reaches(&id, "sent", "accepted").await;

    // A report that failed for good and never went out does not stand in the way of the correction.
    for (n, built) in [(4, false), (5, true)] {
        let xml = omani().document(Kind::Invoice, n).unwrap();
        let id = w.accepted(&xml).await;
        w.sql("UPDATE jobs SET done_at = now() WHERE ref_id = $1 AND kind = 'report'", &id).await;
        w.reaches(&id, "sent", "pending").await;
        w.sql("UPDATE documents SET fta_state = 'failed' WHERE id = $1", &id).await;
        if built {
            w.sql("UPDATE documents SET tdd_instance_id = 'built' WHERE id = $1", &id).await;
        }
        w.refuse(&id).await;
        w.reaches(&id, "failed", "not_required").await;
        let again = w.accepted(&xml).await;
        w.reaches(&again, "sent", "accepted").await;
    }
}

/// A participant whose country wants reports is taken on only by a service that sends them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_takes_on_nobody_whose_reports_it_does_not_send() {
    let international = international().await;
    let env = setup_with("c5_participants", |c| {
        international(c);
        c.specifications = fiscenvo_asp::spec::parse_list(["pint-ae", "pint-om", "bis-billing-3"].into_iter()).unwrap();
        c.c5 = [("AE", "0242:000773".to_string()), ("OM", "0242:000773".to_string())].into();
        c.country = "BE".into();
        c.stage = fiscenvo_asp::config::Stage::Production;
    });
    let env = need_db!(env.await);
    let (_, key) = env.client("Everyone", ALL).await;
    for (id, country, specification, answer) in [
        (
            SLOVAK.seller.endpoint,
            "SK",
            "bis-billing-3",
            Err("does not report to the Slovak Financial Administration yet"),
        ),
        (omani().seller.endpoint, "OM", "bis-billing-3", Err("exchanges pint-om only")),
        (omani().seller.endpoint, "OM", "pint-om", Ok(())),
        (NO_SELLER, "NO", "pint-om", Err("exchanges not pint-om")),
    ] {
        let body = json!({ "identifier": id, "name": "n", "country": country, "specifications": [specification] });
        let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
        match answer {
            Ok(()) => assert_eq!(code, 201, "{v}"),
            Err(why) => assert!(code == 400 && v.to_string().contains(why), "{code} {v}"),
        }
    }
    // Nor does it start once the setting is gone.
    let (client, _) = env.client("Slovak", ALL).await;
    env.registered(client, SLOVAK.seller.endpoint).await;
    let mut cfg = (*env.st.cfg).clone();
    cfg.database_url = url_for("c5_participants").unwrap().0;
    cfg.c5.insert("SK", "0242:000773".into());
    let start = async |cfg: &fiscenvo_asp::config::Config| {
        fiscenvo_asp::AppState::connect(cfg.clone(), fiscenvo_asp::config::Service::Worker).await.err()
    };
    assert_eq!(start(&cfg).await, None);
    cfg.c5.remove("SK");
    assert!(start(&cfg).await.unwrap().contains("SK_C5_PARTICIPANT is not set"));
}

async fn inbound(w: &World, xml: &str, sender: &str, receiver: &str) {
    let mut h = invoice_header(sender, receiver, &Uuid::new_v4().to_string());
    let spec = if xml.contains("@om-1<") { omani() } else { &SLOVAK };
    (h.document_type, h.process) = spec.spec().document_type(Kind::Invoice, false).unwrap();
    let (_, answer) = w.env.as4_send(&w.c3.creds, &h, xml, &new_message_id()).await;
    assert!(answer.contains("eb:Receipt"), "{}", answer.split("eb:Error ").nth(1).unwrap_or(&answer));
}

async fn states(w: &World) -> Vec<(String, String)> {
    sqlx::query_as("SELECT state, fta_state FROM documents WHERE direction = 'inbound' ORDER BY created_at")
        .fetch_all(&w.env.st.db)
        .await
        .unwrap()
}

/// Each country has a corner 5 of its own, as a rule at an access point of its own: that one answers says nothing about another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_access_point_that_answers_makes_only_the_reports_that_wait_for_it_due() {
    let w = need_db!(world("c5_wake").await);
    let waiting = [
        w.accepted(&omani().document(Kind::Invoice, 1).unwrap()).await,
        w.accepted(&SLOVAK.document(Kind::Invoice, 1).unwrap()).await,
    ];
    // (Both are at one here: Oman's has waited for another.)
    let wait = "UPDATE jobs SET attempts = 3, waits_for = CASE ref_id WHEN $1::uuid THEN 'ap:POP000774' ELSE 'ap:POP000773' END,
                       wake_from = now(), run_at = now() + interval '1 hour' WHERE kind = 'report'";
    sqlx::query(wait).bind(&waiting[0]).execute(&w.env.st.db).await.unwrap();
    let next = w.accepted(&SLOVAK.document(Kind::Invoice, 2).unwrap()).await;
    fiscenvo_asp::jobs::run_due(&w.env.st).await.unwrap();
    let mut due = vec![];
    for id in waiting.iter().chain([&next]) {
        let sql = "SELECT done_at IS NOT NULL OR run_at <= now() FROM jobs WHERE kind = 'report' AND ref_id = $1::uuid";
        due.push(sqlx::query_scalar::<_, bool>(sql).bind(id).fetch_one(&w.env.st.db).await.unwrap());
    }
    assert_eq!(due, [false, true, true]);
}
