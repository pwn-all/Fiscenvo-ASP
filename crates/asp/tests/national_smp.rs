//! Participants that their country's SMP publishes (`asp::national_smp`): Oman's, told over a stand-in of its API 1.3, and
//! one that the operator tells itself, found through the SML's DNS as any receiver is.
mod common;

#[path = "common/dns.rs"]
mod dns;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use common::samples::SLOVAK;
use common::*;
use dns::*;
use fiscenvo_asp::config::Directory;
use peppol::cert::Credentials;
use peppol::sbdh::Id;
use peppol::smp;
use peppol::testpki::{TestCa, self_signed};
use peppol::xml::Document;
use reqwest::Method as M;
use serde_json::{Value, json};

const OMANI: &str = "0248:OM1234567890";
const SMP_NS: &str = "http://busdox.org/serviceMetadata/publishing/1.0/";
const IDS: &str = "http://busdox.org/transport/identifiers/1.0/";

#[derive(Default)]
struct Ota {
    connected: bool,
    /// Refuses the document types whose identifier contains this.
    refuses: Option<&'static str>,
    calls: Vec<(String, Vec<String>, String)>,
}

async fn ota(State(ota): State<Arc<Mutex<Ota>>>, req: Request) -> Response {
    let (method, path) = (req.method().to_string(), req.uri().path().to_string());
    let body = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let mut ota = ota.lock().unwrap();
    // What is ours alone needs no taxpayer in the portal.
    let ours = path.contains("0242");
    let of_group = method == "DELETE" && !path.contains("/services/");
    if !ours && (method == "PUT" && !ota.connected || of_group && ota.connected) {
        let wanted = if method == "PUT" { "Connected" } else { "Disconnected" };
        let details = format!("Action rejected: Connection status must be {wanted}.");
        let refused = json!({ "status": 400, "code": "BAD_REQUEST", "message": "Bad request", "details": details });
        return (StatusCode::BAD_REQUEST, axum::Json(refused)).into_response();
    }
    let segments: Vec<String> = path.split('/').skip(1).map(|s| smp::decode(s).unwrap()).collect();
    if method == "PUT" && ota.refuses.is_some_and(|r| segments[2].contains(r)) {
        return (StatusCode::UNPROCESSABLE_ENTITY, axum::Json(json!({ "message": "Unknown type" }))).into_response();
    }
    ota.calls.push((method, segments, body));
    axum::Json(json!({ "message": "done" })).into_response()
}

async fn participant(env: &Env, key: &str, value: &str, body: Value) -> (String, uuid::Uuid) {
    let (code, v) = env.pcall(key, M::POST, "/v1/participants", body).await;
    assert_eq!(code, 201, "{v}");
    assert_eq!(v["identifier"], value);
    let id = v["id"].as_str().unwrap().to_string();
    fiscenvo_asp::cli::verify_participant(&env.st, id.parse().unwrap()).await.unwrap();
    (id.clone(), id.parse().unwrap())
}

async fn row(env: &Env, id: uuid::Uuid) -> (String, String) {
    sqlx::query_as("SELECT status, coalesce(status_detail, '') FROM participants WHERE id = $1")
        .bind(id)
        .fetch_one(&env.st.db)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn omani_participants_are_published_by_the_tax_authority() {
    let there = Arc::new(Mutex::new(Ota::default()));
    let (l, api) = bind().await;
    serve(l, Router::new().fallback(ota).with_state(there.clone()));
    let env = need_db!(
        setup_with("smp_om", |c| {
            c.country = "OM".into();
            c.specifications = fiscenvo_asp::spec::parse_list(["pint-om"].into_iter()).unwrap();
            c.c5.insert("OM", "0242:000773".into());
            c.validator_url = Some("http://127.0.0.1:9".into());
            c.om_smp_api_url = Some(api);
        })
        .await
    );
    let (_, key) = env.client("Muscat", ALL).await;
    let (path, id) = participant(&env, &key, OMANI, json!({ "identifier": OMANI, "name": "Dates & Co" })).await;
    // The taxpayer has not chosen this provider in the portal yet: that is no failure, however long it takes.
    for _ in 0..15 {
        env.run_jobs().await;
    }
    let (status, detail) = row(&env, id).await;
    assert!(status == "pending" && detail.contains("must be Connected"), "{status}: {detail}");
    there.lock().unwrap().connected = true;
    env.until("registered", async || row(&env, id).await.0 == "registered").await;

    let calls = std::mem::take(&mut there.lock().unwrap().calls);
    let (own, theirs): (Vec<_>, Vec<_>) = calls.into_iter().partition(|c| c.1[0].contains("::0242:"));
    assert!(!own.is_empty() && own.iter().all(|c| c.1[0] == "iso6523-actorid-upis::0242:000001"), "{own:?}");
    assert_eq!(theirs.len(), 4, "invoice, credit note, and both self-billed");
    for (method, path, body) in theirs.iter().chain(&own) {
        assert_eq!((method.as_str(), path.len(), path[1].as_str()), ("PUT", 3, "services"));
        let d = Document::parse(body).unwrap();
        assert_eq!(d.el(d.root).local, "ParticipantDetails");
        let info = d.child(d.root, SMP_NS, "ServiceMetadata").and_then(|m| d.child(m, SMP_NS, "ServiceInformation"));
        let id_of = |name: &str| {
            let i = d.child(info.unwrap(), IDS, name).unwrap();
            format!("{}::{}", d.attr(i, None, "scheme").unwrap(), d.text(i))
        };
        assert_eq!((id_of("ParticipantIdentifier"), id_of("DocumentIdentifier")), (path[0].clone(), path[2].clone()));
        for said in [env.as4.as_str(), &env.st.ap_cert.base64(), "peppol-transport-as4-v2_0", "<CountryCode>OM<"] {
            assert!(body.contains(said), "{said}: {body}");
        }
    }
    assert!(theirs[0].2.contains("<Name>Dates &amp; Co</Name>"));

    // Another certificate: everything again.
    fiscenvo_asp::cli::command(&env.st, "participants-republish", &[]).await.unwrap();
    assert_eq!(std::mem::take(&mut there.lock().unwrap().calls).len(), 5);
    // The taxpayer leaves the provider in the portal first.
    let (code, _) = env.pcall(&key, M::DELETE, &format!("/v1/participants/{path}"), Value::Null).await;
    assert_eq!(code, 202);
    env.run_jobs().await;
    let (status, detail) = row(&env, id).await;
    assert!(status == "deleting" && detail.contains("must be Disconnected"), "{status}: {detail}");
    there.lock().unwrap().connected = false;
    env.until("deleted", async || row(&env, id).await.0 == "deleted").await;
    let calls = std::mem::take(&mut there.lock().unwrap().calls);
    assert_eq!(
        (calls.len(), calls[0].0.as_str(), calls[0].1.as_slice()),
        (1, "DELETE", &[format!("iso6523-actorid-upis::{OMANI}")][..])
    );

    // The invoice is taken and the credit note not: senders must not find the half of it.
    *there.lock().unwrap() = Ota { connected: true, refuses: Some("CreditNote"), calls: vec![] };
    let second = "0248:OM1234567891";
    let (_, id) = participant(&env, &key, second, json!({ "identifier": second, "name": "n" })).await;
    env.until("failed", async || row(&env, id).await.0 == "failed").await;
    assert!(row(&env, id).await.1.contains("Unknown type"));
    let mut calls = std::mem::take(&mut there.lock().unwrap().calls);
    calls.retain(|c| !c.1[0].contains("::0242:"));
    let told: Vec<_> = calls.iter().map(|c| (c.0.as_str(), c.1.len(), c.1[2].contains("xsd:Invoice"))).collect();
    assert_eq!(told, [("PUT", 3, true), ("DELETE", 3, true)], "{calls:?}");
}

/// Who the national SMP names for a document type, unless [`Named::other`] has another for it; None: nobody.
type Entry = Option<(String, peppol::cert::Cert)>;

#[derive(Clone)]
struct Named(Arc<Mutex<(Entry, Vec<(&'static str, Entry)>)>>);

impl Named {
    /// `except`: what stands for the document types whose identifier contains the text.
    fn set(&self, all: Entry, except: &[(&'static str, Entry)]) {
        *self.0.lock().unwrap() = (all, except.to_vec());
    }

    fn of(&self, doctype: &Id) -> Entry {
        let (all, except) = self.0.lock().unwrap().clone();
        except.into_iter().find(|(part, _)| doctype.value.contains(part)).map_or(all, |(_, e)| e)
    }
}

/// An SMP in the SML's DNS, signed by a CA of its own, for the participants of a specification and our own address.
struct National {
    named: Named,
    url: String,
    zone: Zone,
    dns: std::net::SocketAddr,
    ca: String,
}

async fn national(spec: &'static fiscenvo_asp::spec::Spec) -> National {
    let ca = TestCa::new("Test Peppol SMP CA");
    let (cert, key) = ca.issue_with("PSK000009", 21, None, None);
    let signer = Arc::new(Credentials::from_pem(&cert, &key).unwrap());
    let zone: Zone = Default::default();
    let named = Named(Arc::new(Mutex::new((None, vec![]))));
    let (l, url) = bind().await;
    let answers = {
        let (named, signer, base) = (named.clone(), signer.clone(), url.clone());
        move |req: Request| async move {
            let path: Vec<String> = req.uri().path().split('/').skip(1).map(|s| smp::decode(s).unwrap()).collect();
            let who = Id::parse(&path[0]).unwrap();
            let types: Vec<(Id, Id)> = match who.value.starts_with("0242:") {
                true => vec![(peppol::mls::document_type(), peppol::mls::process())],
                false => spec.registrations().collect(),
            };
            match path.get(2).and_then(|d| Id::parse(d)) {
                None => {
                    let listed: Vec<Id> = types.into_iter().map(|t| t.0).filter(|d| named.of(d).is_some()).collect();
                    smp::service_group_xml(&base, &who, &listed)
                }
                Some(d) => {
                    let process = types.into_iter().find(|t| t.0 == d).unwrap().1;
                    let (url, cert) = named.of(&d).unwrap();
                    smp::signed_metadata_xml(&signer, &who, &d, &[process], &url, &cert)
                }
            }
        }
    };
    serve(l, Router::new().fallback(answers));
    National { named, url, dns: dns(zone.clone()).await, zone, ca: ca.pem.clone() }
}

impl National {
    fn publishes(&self, participant: &str) {
        self.zone.lock().unwrap().insert(bdxl(participant), self.url.clone());
    }

    fn network(&self, c: &mut fiscenvo_asp::config::Config) {
        c.directory = Directory::Sml { zone: ZONE.into() };
        c.dns_servers = vec![self.dns];
        c.smp_trust_roots_pem = Some(self.ca.clone());
    }
}

fn another() -> (String, peppol::cert::Cert) {
    let (cert, key) = self_signed("POP000333");
    ("https://another.example/as4".into(), Credentials::from_pem(&cert, &key).unwrap().cert)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_participant_of_another_national_smp_counts_once_the_network_finds_it_here() {
    let smp = national(SLOVAK.spec()).await;
    let env = need_db!(
        setup_with("smp_sk", |c| {
            c.country = "SK".into();
            c.specifications = fiscenvo_asp::spec::parse_list(["bis-billing-3"].into_iter()).unwrap();
            c.c5.insert("SK", "0242:000773".into());
            c.validator_url = Some("http://127.0.0.1:9".into());
            smp.network(c);
        })
        .await
    );
    let ours = Some((env.as4.clone(), env.st.ap_cert.clone()));
    let theirs = Some(another());

    let (_, key) = env.client("Bratislava", ALL).await;
    let value = SLOVAK.seller.endpoint;
    let (path, id) = participant(&env, &key, value, json!({ "identifier": value, "name": "n" })).await;
    let waits = async |status: &str, why: &str| {
        for _ in 0..12 {
            env.run_jobs().await;
        }
        let (now, detail) = row(&env, id).await;
        assert!(now == status && detail.contains(why), "{now}: {detail} ({why})");
    };
    smp.publishes(value);
    smp.named.set(ours.clone(), &[]);
    waits("pending", "first our own address 0242:000001").await;
    smp.publishes("0242:000001");
    // Its provider until now, then the wrong certificate, then everything but the credit note, or without it; then us.
    // Self-billing need not be there.
    smp.named.set(theirs.clone(), &[("ApplicationResponse", ours.clone())]);
    waits("pending", "is https://another.example/as4").await;
    let wrong = Some((env.as4.clone(), another().1));
    smp.named.set(wrong, &[("ApplicationResponse", ours.clone())]);
    waits("pending", "another certificate").await;
    smp.named.set(ours.clone(), &[("CreditNote", theirs.clone())]);
    waits("pending", "is https://another.example/as4").await;
    smp.named.set(ours.clone(), &[("CreditNote", None)]);
    waits("pending", "is not registered for urn:oasis:names:specification:ubl:schema:xsd:CreditNote-2").await;
    smp.named.set(ours.clone(), &[("selfbilling", None)]);
    env.until("registered", async || row(&env, id).await.0 == "registered").await;

    let (code, _) = env.pcall(&key, M::DELETE, &format!("/v1/participants/{path}"), Value::Null).await;
    assert_eq!(code, 202);
    // The invoice has moved, the credit note has not.
    smp.named.set(ours, &[("xsd:Invoice", theirs.clone())]);
    waits("deleting", "still names our access point").await;
    smp.named.set(theirs, &[]);
    env.until("deleted", async || row(&env, id).await.0 == "deleted").await;
}

/// It takes a person at the national SMP, so weeks; the network fails now and then in that time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passing_errors_do_not_add_up_while_a_participant_waits_for_its_national_smp() {
    let smp = national(SLOVAK.spec()).await;
    let line = common::fault::Proxy::to(&smp.url).await;
    let env = need_db!(
        setup_with("smp_weeks", |c| {
            c.country = "SK".into();
            c.specifications = fiscenvo_asp::spec::parse_list(["bis-billing-3"].into_iter()).unwrap();
            c.c5.insert("SK", "0242:000773".into());
            c.validator_url = Some("http://127.0.0.1:9".into());
            smp.network(c);
        })
        .await
    );
    let ours = Some((env.as4.clone(), env.st.ap_cert.clone()));
    let (_, key) = env.client("Bratislava", ALL).await;
    let value = SLOVAK.seller.endpoint;
    for who in [value, "0242:000001"] {
        smp.zone.lock().unwrap().insert(bdxl(who), line.url());
    }
    smp.named.set(Some(another()), &[("ApplicationResponse", ours.clone())]);
    let (_, id) = participant(&env, &key, value, json!({ "identifier": value, "name": "n" })).await;
    let failures = async || {
        env.count("SELECT coalesce(max(attempts), -1)::int8 FROM jobs WHERE kind = 'smp_register' AND done_at IS NULL")
            .await
    };
    for _ in 0..13 {
        line.set(common::fault::Fault::Down);
        env.run_jobs().await;
        assert_eq!(failures().await, 1);
        line.set(common::fault::Fault::None);
        env.run_jobs().await;
        assert_eq!((row(&env, id).await.0.as_str(), failures().await), ("pending", 0));
    }
    smp.named.set(ours, &[]);
    env.until("registered", async || row(&env, id).await.0 == "registered").await;
}

/// The answer to a removal was lost, and the taxpayer has another provider since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repeated_removal_leaves_the_next_providers_registration_alone() {
    let there = Arc::new(Mutex::new(Ota { connected: true, ..Ota::default() }));
    let (l, api) = bind().await;
    serve(l, Router::new().fallback(ota).with_state(there.clone()));
    let smp = national(fiscenvo_asp::spec::parse_list(["pint-om"].into_iter()).unwrap()[0]).await;
    let env = need_db!(
        setup_with("smp_om_next", |c| {
            c.country = "OM".into();
            c.specifications = fiscenvo_asp::spec::parse_list(["pint-om"].into_iter()).unwrap();
            c.c5.insert("OM", "0242:000773".into());
            c.validator_url = Some("http://127.0.0.1:9".into());
            c.om_smp_api_url = Some(api);
            smp.network(c);
        })
        .await
    );
    let (_, key) = env.client("Muscat", ALL).await;
    let (path, id) = participant(&env, &key, OMANI, json!({ "identifier": OMANI, "name": "n" })).await;
    env.until("registered", async || row(&env, id).await.0 == "registered").await;
    there.lock().unwrap().calls.clear();
    smp.publishes(OMANI);
    // Moved in part: the OTA would remove the moved part too.
    smp.named.set(Some(another()), &[("CreditNote", Some((env.as4.clone(), env.st.ap_cert.clone())))]);
    assert_eq!(env.pcall(&key, M::DELETE, &format!("/v1/participants/{path}"), Value::Null).await.0, 202);
    env.run_jobs().await;
    let (status, detail) = row(&env, id).await;
    assert!(status == "deleting" && detail.contains("partly published for another"), "{status}: {detail}");
    smp.named.set(Some(another()), &[]);
    env.until("deleted", async || row(&env, id).await.0 == "deleted").await;
    assert!(there.lock().unwrap().calls.is_empty());
}
