//! Opt-in, over the internet, read only: our SML/SMP discovery client against the production Peppol network.
//! For each participant: the SMP the production SML's BDXL NAPTR record names, the document types its
//! ServiceGroup lists, and for every one of them the AS4 endpoint our client finds (signed metadata verified
//! under PEPPOL SERVICE METADATA PUBLISHER CA - G3, with OCSP on the SMP certificate): URL, transport profile and
//! the access point certificate. One JSON line per participant on stderr, to compare with another directory.
//!
//! `DISCOVERY_LIVE=0208:0417557779,0235:1005466295 cargo test -p fiscenvo-asp --test discovery_live -- --ignored
//! --nocapture` (needs DATABASE_URL_TEST and network). Without DISCOVERY_LIVE a few long-standing participants
//! are used. Results of runs: docs/SECURITY-TESTS.md, "Discovery against the production network".

mod common;

use common::*;
use fiscenvo_asp::config::{Directory, RevocationMethod};
use fiscenvo_asp::transport::{self, SendError};
use peppol::sbdh::Id;
use peppol::smp;
use serde_json::{Value, json};

const PEPPOL_SMP_CA: &str = "http://cacerts.one.nl.digicert.com/PEPPOLSERVICEMETADATAPUBLISHERCA-G3.crt";
const DEFAULT: &str = "0192:991825827,0208:0417557779,0235:1005466295";

async fn smp_ca() -> String {
    use base64::Engine;
    let der = reqwest::get(PEPPOL_SMP_CA).await.unwrap().bytes().await.unwrap();
    let b = base64::engine::general_purpose::STANDARD.encode(&der);
    let lines: Vec<&str> = b.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}

/// The process identifiers a ServiceMetadata names, read before verification only to know what to ask our
/// client for (which then fetches and verifies the metadata itself).
fn processes(xml: &str) -> Vec<Id> {
    let Ok(doc) = peppol::xml::Document::parse_limited(xml, smp::MAX_NODES) else { return vec![] };
    let mut out = Vec::new();
    let mut stack = vec![doc.root];
    while let Some(n) = stack.pop() {
        if doc.is(n, smp::IDS_NS, "ProcessIdentifier") {
            let id = Id::new(doc.attr(n, None, "scheme").unwrap_or(""), doc.text(n).trim());
            if !out.contains(&id) {
                out.push(id);
            }
        }
        stack.extend(doc.children(n));
    }
    out
}

async fn get(st: &fiscenvo_asp::AppState, url: &str) -> Result<(u16, String), String> {
    let res = st.http.client()?.get(url).send().await.map_err(|e| e.to_string())?;
    let code = res.status().as_u16();
    Ok((code, res.text().await.map_err(|e| e.to_string())?))
}

async fn one(st: &fiscenvo_asp::AppState, participant: &str) -> Value {
    let p = Id::participant(participant);
    let smp_url = match transport::smp_of(st, &p).await {
        Ok(Some(u)) => u,
        Ok(None) => return json!({ "participant": participant, "sml": "not registered" }),
        Err(e) => return json!({ "participant": participant, "sml": format!("error: {e}") }),
    };
    let (code, group) = match get(st, &smp::service_group_url(&smp_url, &p)).await {
        Ok(x) => x,
        Err(e) => return json!({ "participant": participant, "smp": smp_url, "service_group": format!("error: {e}") }),
    };
    let doctypes = match smp::service_group_doctypes(&group) {
        Ok(d) => d,
        Err(e) => {
            return json!({ "participant": participant, "smp": smp_url, "service_group": format!("HTTP {code}: {e}") });
        }
    };
    let mut endpoints = Vec::new();
    for d in &doctypes {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let procs = match get(st, &smp::service_metadata_url(&smp_url, &p, d)).await {
            Ok((200, xml)) => processes(&xml),
            Ok((c, _)) => {
                endpoints.push(json!({ "doctype": d.uri(), "error": format!("metadata HTTP {c}") }));
                continue;
            }
            Err(e) => {
                endpoints.push(json!({ "doctype": d.uri(), "error": e }));
                continue;
            }
        };
        for proc_ in procs {
            endpoints.push(match transport::lookup(st, &p, d, &proc_).await {
                Ok(ep) => json!({
                    "doctype": d.uri(), "process": proc_.uri(), "url": ep.url, "transport_profile": smp::AS4_PROFILE,
                    "cert_subject": ep.cert.subject(), "cert_issuer": ep.cert.issuer(),
                    "cert_serial": ep.cert.serial_decimal(), "cert_not_after": ep.cert.validity().1,
                }),
                Err(SendError::Permanent(m) | SendError::Transient(m)) => {
                    json!({ "doctype": d.uri(), "process": proc_.uri(), "error": m })
                }
                Err(e) => json!({ "doctype": d.uri(), "process": proc_.uri(), "error": e.to_string() }),
            });
        }
    }
    json!({ "participant": participant, "smp": smp_url, "doctypes": doctypes.iter().map(Id::uri).collect::<Vec<_>>(), "endpoints": endpoints })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "network: the production Peppol SML and SMPs"]
async fn production_participants_through_our_discovery_client() {
    let smp_ca = smp_ca().await;
    let env = need_db!(
        setup_with("discovery_live", |c| {
            c.trust_any = false;
            c.revocation_check = true;
            c.allow_private_network = false;
            c.smp_trust_roots_pem = Some(smp_ca.clone());
            c.directory = Directory::Sml { zone: "participant.sml.prod.tech.peppol.org".into() };
            c.cluster.revocation_methods = vec![RevocationMethod::Ocsp, RevocationMethod::Crl];
            c.cluster.revocation_soft_fail = false;
        })
        .await
    );
    let list = std::env::var("DISCOVERY_LIVE").unwrap_or_else(|_| DEFAULT.into());
    let mut verified = 0;
    for participant in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let r = one(&env.st, participant).await;
        verified += r["endpoints"].as_array().map_or(0, |e| e.iter().filter(|x| x["url"].is_string()).count());
        eprintln!("{r}");
    }
    assert!(verified > 0, "no endpoint was found and verified");
}
