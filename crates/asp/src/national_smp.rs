//! Countries whose participants are published by the country's own SMP and not by ours: Malaysia, Oman, Singapore and
//! Slovakia. Oman's is told over its API ("Oman SMP API Specifications" 1.3 of 2026-11-18). The others publish no
//! interface or one we have not built, so the operator registers a participant there, and the network says when it is done.

use peppol::sbdh::Id;
use peppol::smp;
use peppol::xml::esc;

use crate::spec::{self, Spec};
use crate::transport::{self, Lookup, SendError};
use crate::{AppState, config, net};

/// The identifier schemes of these countries.
pub(crate) const SCHEMES: [&str; 4] = ["0195", "0230", "0245", "0248"];

pub fn publishes(scheme: &str) -> bool {
    SCHEMES.contains(&scheme)
}

/// Whether a participant is published by its country's SMP.
pub fn has(participant: &str) -> bool {
    participant.split_once(':').is_some_and(|(scheme, _)| publishes(scheme))
}

#[derive(Debug)]
pub enum Trouble {
    /// Somebody has to do something first, a person mostly: asked again until then.
    Wait(String),
    Retry(String),
    Fail(String),
}

pub struct Participant<'a> {
    pub value: &'a str,
    pub name: &'a str,
    /// The document types and processes it receives.
    pub types: Vec<(Id, Id)>,
}

/// Publishes a participant or takes it back; Ok says what is the case now.
pub async fn manage(st: &AppState, create: bool, p: &Participant<'_>) -> Result<String, Trouble> {
    if net::in_sandbox() {
        return Err(Trouble::Fail(crate::sandbox::REFUSED.into()));
    }
    let id = Id::participant(p.value);
    if create && p.types.is_empty() {
        return Err(Trouble::Fail("none of its specifications is exchanged here any more".into()));
    }
    if id.value.starts_with("0248:")
        && let Some(api) = &st.cfg.om_smp_api_url
    {
        return if create { oman(st, api, &id, p, true).await } else { oman_remove(st, api, &id, p).await };
    }
    if matches!(st.lookup.as_ref(), Lookup::Static(_)) {
        return Ok("no SML here (PEPPOL_DIRECTORY=static:…): recorded locally only".into());
    }
    let shown = shown(st, &id, &p.types).await?;
    if !create {
        return match shown.here {
            true => Err(Trouble::Wait("remove it at the national SMP; it still names our access point".into())),
            false => Ok("no longer published for our access point".into()),
        };
    }
    own_address(st).await?;
    match shown.incomplete {
        None => Ok("published by the national SMP".into()),
        Some(why) => Err(Trouble::Wait(format!(
            "register it at the national SMP with the endpoint {} and our certificate; the network does not show that yet: {why}",
            st.cfg.ap_public_url
        ))),
    }
}

/// What the network says of a participant's document types.
#[derive(Default)]
struct Shown {
    /// At least one is at our access point.
    here: bool,
    /// At least one is at another.
    elsewhere: bool,
    /// Why it is not all ours: a document type at another access point, or no invoice or credit note at all. Self-billing
    /// may be missing (Slovakia's architecture 1.2.2, §6.1.1).
    incomplete: Option<String>,
}

async fn shown(st: &AppState, id: &Id, types: &[(Id, Id)]) -> Result<Shown, Trouble> {
    let ask = |e: SendError| match e {
        // An answer that cannot be verified says neither that it is here nor that it is not.
        SendError::Permanent(why)
        | SendError::Unregistered(why)
        | SendError::Unsupported(why)
        | SendError::Lapsed(why) => Trouble::Wait(why),
        e => Trouble::Retry(e.to_string()),
    };
    let listed = transport::registered_now(st, id).await.map_err(ask)?;
    let mut out = Shown::default();
    for (doctype, process) in types {
        let why = if smp::best_match(doctype, &listed).is_none() {
            match spec::all().any(|s| s.self_bills_with(process)) {
                true => continue,
                false => format!("{} is not registered for {}", id.value, doctype.value),
            }
        } else {
            let ep = transport::lookup_fresh(st, id, doctype, process).await.map_err(ask)?;
            if ep.url == st.cfg.ap_public_url && ep.cert.base64() == st.ap_cert.base64() {
                out.here = true;
                continue;
            }
            // Our address with an old certificate of ours is no other provider's.
            out.here |= ep.url == st.cfg.ap_public_url;
            out.elsewhere |= ep.url != st.cfg.ap_public_url;
            match ep.url == st.cfg.ap_public_url {
                true => "it names another certificate than ours".into(),
                false => format!("its endpoint for {} is {}", doctype.value, ep.url),
            }
        };
        out.incomplete.get_or_insert(why);
    }
    Ok(out)
}

/// Corners 3 and 5 look our own address up to send us their status messages: without it no participant is complete
/// (Oman's architecture 1.0.5 and Slovakia's 1.2.2, §5.1.1, §6.1.1).
async fn own_address(st: &AppState) -> Result<(), Trouble> {
    let own = Id::participant(&format!("0242:{}", st.spid));
    let mls = [(peppol::mls::document_type(), peppol::mls::process())];
    match shown(st, &own, &mls).await?.incomplete {
        None => Ok(()),
        Some(why) => Err(Trouble::Wait(format!(
            "first our own address {} has to be registered for status messages (docs/OPERATIONS.md): {why}",
            own.value
        ))),
    }
}

async fn oman_remove(st: &AppState, api: &str, id: &Id, p: &Participant<'_>) -> Result<String, Trouble> {
    // The answer to a removal may have been lost, and the participant be another provider's since: the OTA would
    // take that registration too.
    if matches!(st.lookup.as_ref(), Lookup::Sml { .. }) {
        match shown(st, id, &p.types).await? {
            Shown { here: false, elsewhere: true, .. } => return Ok("published for another access point now".into()),
            Shown { elsewhere: true, .. } => {
                return Err(Trouble::Wait(
                    "partly published for another access point: a removal would take that registration too".into(),
                ));
            }
            _ => {}
        }
    }
    call(st, reqwest::Method::DELETE, smp::service_group_url(api, id), None).await?;
    Ok("removed from the OTA's SMP".into())
}

/// `new`: it is not registered yet.
async fn oman(st: &AppState, api: &str, id: &Id, p: &Participant<'_>, new: bool) -> Result<String, Trouble> {
    // Our own address for status messages, unless our own SMP publishes it. A repeat overwrites.
    if st.cfg.sml_smp_id.is_none() {
        let own = Id::participant(&format!("0242:{}", st.spid));
        let mls = (peppol::mls::document_type(), peppol::mls::process());
        put(st, api, &own, &format!("Service provider {}", st.spid), &mls).await?;
    } else if matches!(st.lookup.as_ref(), Lookup::Sml { .. }) {
        own_address(st).await?;
    }
    for (n, service) in p.types.iter().enumerate() {
        let Err(e) = put(st, api, id, p.name, service).await else { continue };
        // Senders would find the ones before it, and be refused here. One by one: the whole participant can only be removed
        // when the taxpayer is not connected to us. What a republish finds there is registered and stays.
        if let (true, Trouble::Fail(why)) = (new, &e) {
            let mut left = vec![];
            for (doctype, _) in &p.types[..n] {
                let undone = call(st, reqwest::Method::DELETE, smp::service_metadata_url(api, id, doctype), None).await;
                left.extend(undone.err().map(|e| format!("{}: {e:?}", doctype.value)));
            }
            if !left.is_empty() {
                return Err(Trouble::Fail(format!("{why}; still published and to be removed: {}", left.join("; "))));
            }
        }
        return Err(e);
    }
    Ok("published by the OTA's SMP".into())
}

async fn put(st: &AppState, api: &str, id: &Id, name: &str, (doctype, process): &(Id, Id)) -> Result<(), Trouble> {
    let (url, contact) = (&st.cfg.ap_public_url, st.cfg.ap_contact());
    let metadata = smp::service_metadata_xml(id, doctype, std::slice::from_ref(process), url, contact, &st.ap_cert);
    // (Its card has no participant identifier: the API takes that from the address.)
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ParticipantDetails>{metadata}<BusinessCard xmlns=\"{}\"><BusinessEntity><Name>{}</Name><CountryCode>OM</CountryCode></BusinessEntity></BusinessCard></ParticipantDetails>",
        smp::CARD_NS,
        esc(name)
    );
    call(st, reqwest::Method::PUT, smp::service_metadata_url(api, id, doctype), Some(body)).await
}

async fn call(st: &AppState, method: reqwest::Method, url: String, body: Option<String>) -> Result<(), Trouble> {
    let removes = method == reqwest::Method::DELETE;
    // The OTA knows a service provider by its access point certificate. Rare calls: a client for each.
    let key = st.cfg.ap_key_pem.as_deref().ok_or_else(|| Trouble::Fail("PEPPOL_AP_KEY_PATH is required".into()))?;
    let identity = reqwest::Identity::from_pem(format!("{}\n{key}", st.cfg.ap_cert_pem).as_bytes());
    let http =
        identity.and_then(|i| net::builder(st.cfg.allow_private_network, st.cfg.http_timeout).identity(i).build());
    let mut req = http.map_err(|e| Trouble::Fail(format!("the access point certificate: {e}")))?.request(method, url);
    if let Some(body) = body {
        req = req.header("Content-Type", "application/xml").body(body);
    }
    let res = req.send().await.map_err(|e| Trouble::Retry(format!("the OTA's SMP: {}", net::why(e))))?;
    let status = res.status().as_u16();
    let answer = net::capped(res, 1 << 20).await.map_err(|e| Trouble::Retry(format!("the OTA's SMP: {e}")))?;
    let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap_or_default();
    // Only what the API documents (1.3, §1.5.2 and §2.2) is the OTA's word; anything else, whatever its status, comes from
    // something in front of it. A success names the participant, an error has a code. `PartialSuccessResponseType` lists
    // what was not done (the SML, the directory): a repeat does it all again.
    let failures = answer["failures"].as_array().map(Vec::as_slice).unwrap_or_default();
    let error = answer["code"].is_string();
    let gone = removes && status == 404 && answer["code"] == "NOT_FOUND";
    if status == 200 && answer["participantId"].is_string() && failures.is_empty() || gone {
        return Ok(());
    }
    let mut why = format!("the OTA's SMP answered {status}");
    if !error && failures.is_empty() {
        why += " in a form that its API does not have";
    }
    let issues = answer["errors"].as_array().into_iter().flatten().flat_map(|e| [&e["field"], &e["issue"]]);
    let failures = failures.iter().flat_map(|f| [&f["component"], &f["reason"]]);
    let said = [&answer["message"], &answer["details"]].into_iter().chain(issues).chain(failures);
    for part in said.filter_map(|v| v.as_str()) {
        why += ": ";
        why.extend(part.chars().take(300));
    }
    Err(match status {
        // In production the taxpayer connects its account to the provider in the Fawtara portal first, and disconnects
        // it before the removal.
        400 if error && why.contains("onnection status") => Trouble::Wait(why),
        400 | 422 if error => Trouble::Fail(why),
        _ => Trouble::Retry(why),
    })
}

/// After a new access point certificate or address: tells Oman's SMP, participant by participant. Our own SMP publishes
/// the new one by itself, the other national ones hear it from the operator.
pub async fn republish(st: &AppState) -> Result<Vec<String>, String> {
    let api = st.cfg.om_smp_api_url.as_deref().ok_or("OM_SMP_API_URL is not set (or pint-om not exchanged)")?;
    let rows: Vec<(String, String, Vec<String>)> = sqlx::query_as(
        "SELECT value, name, specifications FROM participants WHERE status = 'registered' AND starts_with(value, '0248:') ORDER BY value",
    )
    .fetch_all(&st.db)
    .await
    .map_err(|e| e.to_string())?;
    let mut told = vec![];
    for (value, name, specifications) in rows {
        let p = Participant { value: &value, name: &name, types: types(&st.cfg, &specifications) };
        told.push(match oman(st, api, &Id::participant(&value), &p, false).await {
            Ok(done) => format!("{value}: {done}"),
            Err(Trouble::Wait(why) | Trouble::Retry(why) | Trouble::Fail(why)) => format!("{value}: FAILED, {why}"),
        });
    }
    Ok(told)
}

/// The document types and processes of a participant's specifications, of those this service exchanges.
pub fn types(cfg: &config::Config, specifications: &[String]) -> Vec<(Id, Id)> {
    registrations(cfg.specifications.iter().copied(), specifications)
}

/// Those it may be registered with, whatever this service exchanges by now.
pub fn all_types(specifications: &[String]) -> Vec<(Id, Id)> {
    registrations(spec::all(), specifications)
}

fn registrations(of: impl Iterator<Item = &'static Spec>, names: &[String]) -> Vec<(Id, Id)> {
    of.filter(|s| names.iter().any(|n| n == s.name)).flat_map(|s| s.registrations()).collect()
}
