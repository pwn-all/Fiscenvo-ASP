//! Peppol transport for the service: finding a receiver's access point (SML/BDXL + SMP, or a static table in
//! development), trusting certificates (Peppol PKI chain + CRL, cached), and sending one AS4 message.

use std::collections::HashMap;

use peppol::as4::{self, Response, UserMessage};
use peppol::cert::Cert;
use peppol::sbdh::Id;
use peppol::smp;
use serde::Deserialize;

use crate::config::Directory;
use crate::{AppState, net};

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub url: String,
    pub cert: Cert,
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// Worth retrying later (network, 5xx, DNS).
    #[error("{0}")]
    Transient(String),
    /// Retrying will not help (receiver not on Peppol, refused by the receiving AP).
    #[error("{0}")]
    Permanent(String),
    /// The receiving access point already has PEER_SEND_MAX_CONCURRENT messages from us in flight: later.
    #[error("the receiving access point is busy with our other messages")]
    Busy,
    /// A signed EBMS:4001 DuplicateDetected about this very message (phase4 answers a repeated MessageId so):
    /// the receiver has a message with this id. Whether it kept it depends on what it said before (the caller
    /// knows); the signed answer is the evidence.
    #[error("the receiving access point already has this message (EBMS:4001 DuplicateDetected)")]
    Duplicate(Delivered),
}

#[derive(Deserialize)]
struct StaticEntry {
    url: String,
    cert_pem: Option<String>,
    cert_path: Option<String>,
}

/// Where receivers are found.
pub enum Lookup {
    Sml { zone: String, resolver: hickory_resolver::TokioResolver },
    Static(HashMap<String, Endpoint>),
}

impl Lookup {
    pub fn from_config(d: &Directory, dns: &[std::net::SocketAddr]) -> Result<Lookup, String> {
        match d {
            Directory::Static { path } => {
                let raw = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
                let table: HashMap<String, StaticEntry> =
                    serde_json::from_str(&raw).map_err(|e| format!("{path}: {e}"))?;
                let mut out = HashMap::new();
                for (participant, e) in table {
                    let pem = match (e.cert_pem, e.cert_path) {
                        (Some(p), _) => p,
                        (None, Some(path)) => std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?,
                        _ => {
                            return Err(format!("{participant}: cert_pem or cert_path is required"));
                        }
                    };
                    out.insert(
                        participant.to_lowercase(),
                        Endpoint { url: e.url, cert: Cert::from_pem(&pem).map_err(|e| e.to_string())? },
                    );
                }
                Ok(Lookup::Static(out))
            }
            Directory::Sml { zone } => {
                use hickory_resolver::config::{NameServerConfig, ResolverConfig};
                let builder = if dns.is_empty() {
                    hickory_resolver::Resolver::builder_tokio().map_err(|e| e.to_string())?
                } else {
                    let servers = dns
                        .iter()
                        .map(|a| {
                            let mut ns = NameServerConfig::udp_and_tcp(a.ip());
                            ns.connections.iter_mut().for_each(|c| c.port = a.port());
                            ns
                        })
                        .collect();
                    hickory_resolver::Resolver::builder_with_config(
                        ResolverConfig::from_parts(None, vec![], servers),
                        Default::default(),
                    )
                };
                Ok(Lookup::Sml { zone: zone.clone(), resolver: builder.build().map_err(|e| e.to_string())? })
            }
        }
    }
}

fn today() -> String {
    let t = time::OffsetDateTime::now_utc();
    t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

pub use crate::revocation::{TrustError, trust};

/// SMP answers are small; anything bigger is refused.
const MAX_SMP_ANSWER: usize = 1024 * 1024;

async fn get_text(st: &AppState, url: &str) -> Result<(u16, String), SendError> {
    let target =
        net::check_target(url, st.cfg.allow_private_network).map_err(|e| SendError::Permanent(format!("SMP: {e}")))?;
    let http = st.http.client().map_err(SendError::Permanent)?;
    let res = http.get(target).send().await.map_err(|e| SendError::Transient(format!("SMP: {}", e.without_url())))?;
    let code = res.status().as_u16();
    let body = net::capped(res, MAX_SMP_ANSWER).await.map_err(|e| SendError::Transient(format!("SMP: {e}")))?;
    Ok((code, String::from_utf8_lossy(&body).into_owned()))
}

/// The SMP the SML's DNS points `participant` at (BDXL U-NAPTR `Meta:SMP`); None when it is not registered or
/// there is no SML (static directory).
pub async fn smp_of(st: &AppState, participant: &Id) -> Result<Option<String>, SendError> {
    use hickory_resolver::proto::rr::{RData, RecordType};
    if net::in_sandbox() {
        return Err(SendError::Permanent(crate::sandbox::REFUSED.into()));
    }
    let Lookup::Sml { zone, resolver } = st.lookup.as_ref() else { return Ok(None) };
    let name = smp::bdxl_name(participant, zone);
    let answer = match resolver.lookup(name.as_str(), RecordType::NAPTR).await {
        Ok(a) => a,
        Err(e) if e.is_no_records_found() => return Ok(None),
        Err(e) => return Err(SendError::Transient(format!("SML lookup: {e}"))),
    };
    for r in answer.answers() {
        if let RData::NAPTR(n) = &r.data
            && String::from_utf8_lossy(&n.services).eq_ignore_ascii_case("Meta:SMP")
            && String::from_utf8_lossy(&n.flags).eq_ignore_ascii_case("U")
        {
            // Plain http only for development stacks (test stage with ALLOW_PRIVATE_NETWORK=true).
            let allow_http = st.cfg.allow_private_network;
            let url = smp::naptr_target(&String::from_utf8_lossy(&n.regexp), allow_http)
                .map_err(|e| SendError::Permanent(e.0))?;
            return Ok(Some(url));
        }
    }
    Err(SendError::Permanent(format!("{} has no Meta:SMP record", participant.value)))
}

/// The AS4 endpoint serving `receiver` for this document type and process.
pub async fn lookup(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<Endpoint, SendError> {
    if net::in_sandbox() {
        return Err(SendError::Permanent(crate::sandbox::REFUSED.into()));
    }
    match st.lookup.as_ref() {
        Lookup::Static(table) => {
            let ep = table.get(&receiver.value.to_lowercase()).or_else(|| table.get("*")).cloned();
            ep.ok_or_else(|| SendError::Permanent(format!("{} is not in the static directory", receiver.value)))
        }
        Lookup::Sml { .. } => {
            let signed = signed_metadata(st, receiver, doctype, process).await?;
            // Verification is CPU work (off the async runtime); the signer must chain to the SMP CA before the
            // signature, and only then the document, are checked (the CRL fetch blocks this thread, not the
            // runtime).
            let (st2, rt) = (st.clone(), tokio::runtime::Handle::current());
            let (receiver2, doctype2, process2) = (receiver.clone(), doctype.clone(), process.clone());
            let checked = tokio::task::spawn_blocking(move || {
                let unavailable = std::cell::Cell::new(false);
                let r = smp::read_signed_metadata(
                    &signed,
                    &receiver2,
                    &doctype2,
                    &process2,
                    &|c| {
                        rt.block_on(trust(&st2, st2.smp_trust.as_ref(), c)).map_err(|e| {
                            unavailable.set(matches!(e, TrustError::Unavailable(_)));
                            format!("SMP signature: {e}")
                        })
                    },
                    &today(),
                );
                (r, unavailable.get())
            })
            .await
            .map_err(|e| SendError::Transient(format!("SMP verification task: {e}")))?;
            let ep = match checked {
                (Ok(ep), _) => ep,
                (Err(e), true) => return Err(SendError::Transient(e.0)),
                (Err(e), false) => return Err(SendError::Permanent(e.0)),
            };
            if st.cfg.stage == crate::config::Stage::Production && !ep.url.starts_with("https://") {
                return Err(SendError::Permanent(format!(
                    "the receiver's SMP publishes a non-https endpoint {}",
                    ep.url
                )));
            }
            net::check_target(&ep.url, st.cfg.allow_private_network)
                .map_err(|e| SendError::Permanent(format!("the receiver's SMP publishes an unusable endpoint: {e}")))?;
            Ok(Endpoint { url: ep.url, cert: ep.cert })
        }
    }
}

/// The SMP the SML names for `receiver` and the document types its ServiceGroup lists (SML directories only),
/// cached like the signed metadata (SMP_LOOKUP_CACHE_SECS; still used for as long again while the SMP cannot
/// be reached): a lookup through the client API costs no request to somebody's SMP each time.
pub async fn registrations(st: &AppState, receiver: &Id) -> Result<(String, Vec<Id>), SendError> {
    // Before the cache too: a cached answer is the network's as much as a fresh one.
    if net::in_sandbox() {
        return Err(SendError::Permanent(crate::sandbox::REFUSED.into()));
    }
    let ttl = st.cfg.cluster.smp_lookup_cache.as_secs();
    if ttl == 0 {
        return registrations_live(st, receiver).await;
    }
    let e = st
        .cache
        .get_or_fetch(&st.db, &group_key(receiver), || async {
            let now = crate::now_secs();
            let (smp, types) = registrations_live(st, receiver).await?;
            let types: Vec<String> = types.iter().map(Id::uri).collect();
            let value = serde_json::to_vec(&(smp, types)).map_err(|e| SendError::Transient(e.to_string()))?;
            Ok::<_, SendError>(crate::cache::Entry::new(value, now + ttl, now + 2 * ttl))
        })
        .await?;
    let (smp, types): (String, Vec<String>) = serde_json::from_slice(&e.value)
        .map_err(|_| SendError::Transient("unreadable cached SMP service group".into()))?;
    Ok((smp, types.iter().filter_map(|t| Id::parse(t)).collect()))
}

fn group_key(receiver: &Id) -> String {
    format!("smpgroup:{}", receiver.value.to_lowercase())
}

fn metadata_key(receiver: &Id, doctype: &Id, process: &Id) -> String {
    format!("smp:{}|{}|{}", receiver.value.to_lowercase(), doctype.uri(), process.uri())
}

async fn registrations_live(st: &AppState, receiver: &Id) -> Result<(String, Vec<Id>), SendError> {
    let smp_url = smp_of(st, receiver)
        .await?
        .ok_or_else(|| SendError::Permanent(format!("{} is not registered in the Peppol SML", receiver.value)))?;
    let (code, group) = get_text(st, &smp::service_group_url(&smp_url, receiver)).await?;
    if code == 404 {
        return Err(SendError::Permanent(format!("{} is unknown to its SMP", receiver.value)));
    }
    if code != 200 {
        return Err(SendError::Transient(format!("SMP answered HTTP {code}")));
    }
    let registered = smp::service_group_doctypes(&group)
        .map_err(|e| SendError::Transient(format!("unusable SMP answer: {}", e.0)))?;
    Ok((smp_url, registered))
}

/// The receiver's signed SMP metadata for this document type and process: from the caches (shared by every
/// replica, SMP_LOOKUP_CACHE_SECS; still used for as long again while its SMP cannot be reached), else from
/// the SML and SMP. The caller verifies the signature on every use, cached or not.
async fn signed_metadata(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<String, SendError> {
    let ttl = st.cfg.cluster.smp_lookup_cache.as_secs();
    let fetch = async || -> Result<String, SendError> {
        let (smp_url, registered) = registrations(st, receiver).await?;
        let chosen = smp::best_match(doctype, &registered)
            .ok_or_else(|| SendError::Permanent(format!("{} cannot receive {}", receiver.value, doctype.value)))?;
        let (code, signed) = get_text(st, &smp::service_metadata_url(&smp_url, receiver, &chosen)).await?;
        if code != 200 {
            return Err(SendError::Transient(format!("SMP metadata answered HTTP {code}")));
        }
        Ok(signed)
    };
    if ttl == 0 {
        return fetch().await;
    }
    let e = st
        .cache
        .get_or_fetch(&st.db, &metadata_key(receiver, doctype, process), || async {
            let now = crate::now_secs();
            fetch().await.map(|x| crate::cache::Entry::new(x.into_bytes(), now + ttl, now + 2 * ttl))
        })
        .await?;
    String::from_utf8(e.value.to_vec()).map_err(|_| SendError::Transient("unreadable cached SMP answer".into()))
}

/// What a successful transmission leaves behind.
#[derive(Debug, Clone)]
pub struct Delivered {
    pub message_id: String,
    pub receipt: String,
    pub peer: String,
    /// Recorded from a signed duplicate notice (EBMS:4001), not a receipt: the receipt of an earlier attempt
    /// was lost on the way.
    pub duplicate: bool,
}

/// The receiver's access point, its certificate trusted. Before a final refusal, and when the certificate it names
/// has expired, the cached SMP answers are dropped and the SMP asked again once: a receiver that replaced its
/// certificate (revoked, expired, or rotated early) or changed its registrations publishes the new one at once,
/// and a cached answer must neither fail its invoices for good nor hold them until the cache expires.
pub async fn resolve(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<Endpoint, SendError> {
    match resolve_once(st, receiver, doctype, process).await {
        Err((_, true))
            if matches!(st.lookup.as_ref(), Lookup::Sml { .. }) && !st.cfg.cluster.smp_lookup_cache.is_zero() =>
        {
            forget_smp(st, receiver, doctype, process).await;
            resolve_once(st, receiver, doctype, process).await.map_err(|(e, _)| e)
        }
        r => r.map_err(|(e, _)| e),
    }
}

/// Drops the cached SMP answers about this receiver: the next lookup asks its SMP.
async fn forget_smp(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) {
    st.cache.forget(&st.db, &metadata_key(receiver, doctype, process)).await;
    st.cache.forget(&st.db, &group_key(receiver)).await;
}

/// The endpoint, or why not and whether a newer SMP answer could change that.
async fn resolve_once(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<Endpoint, (SendError, bool)> {
    let ep = lookup(st, receiver, doctype, process).await.map_err(|e| {
        let stale = matches!(e, SendError::Permanent(_));
        (e, stale)
    })?;
    // An expired (or not yet valid) certificate is its operator's slip, mended by renewing it and updating the
    // SMP: retried for days, not a final refusal of the invoice.
    if let Some(m) = outside_validity(&ep.cert) {
        return Err((
            SendError::Transient(format!("receiver AP certificate {m}; retrying until its operator renews it")),
            true,
        ));
    }
    trust(st, st.ap_trust.as_ref(), &ep.cert).await.map_err(|e| match e {
        TrustError::Untrusted(m) => (SendError::Permanent(format!("receiver AP certificate: {m}")), true),
        TrustError::Unavailable(m) => (SendError::Transient(format!("receiver AP certificate: {m}")), false),
    })?;
    Ok(ep)
}

/// Sends an SBD to `receiver` over AS4 and checks the signed receipt.
pub async fn send(
    st: &AppState,
    key: (uuid::Uuid, &str),
    sender: &Id,
    receiver: &Id,
    doctype: &Id,
    process: &Id,
    sbd: Vec<u8>,
) -> Result<Delivered, SendError> {
    let ep = resolve(st, receiver, doctype, process).await?;
    post(st, key, &ep, sender, receiver, doctype, process, sbd).await
}

/// Remembers a receiver's signed refusal of the transmission `key` (see migration 0021).
async fn record_refusal(st: &AppState, key: (uuid::Uuid, &str)) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO peer_refusals (ref_id, transmission) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(key.0)
        .bind(key.1)
        .execute(&st.db)
        .await
        .map(|_| ())
}

/// Why `cert` cannot be used now (expired, not yet valid), if so.
fn outside_validity(cert: &Cert) -> Option<String> {
    let (from, to) = cert.validity();
    let now = crate::now_secs();
    let when = |t: u64| {
        time::OffsetDateTime::from_unix_timestamp(t as i64).map(crate::rfc3339).unwrap_or_else(|_| t.to_string())
    };
    if now >= to {
        Some(format!("{} expired at {}", cert.subject(), when(to)))
    } else if now < from {
        Some(format!("{} is not valid before {}", cert.subject(), when(from)))
    } else {
        None
    }
}

/// Largest answer read from a receiving access point (a signal message is a few kilobytes).
const MAX_AS4_ANSWER: usize = as4::MAX_ENVELOPE + 64 * 1024;

/// Sends an SBD to a resolved endpoint over AS4 and checks the signed receipt. `key` names the transmission (a
/// document id and what is sent): retries reuse the same ebMS MessageId, so a receiver that already got the
/// message (and only our receipt was lost) drops the duplicate.
pub async fn post(
    st: &AppState,
    key: (uuid::Uuid, &str),
    ep: &Endpoint,
    sender: &Id,
    receiver: &Id,
    doctype: &Id,
    process: &Id,
    sbd: Vec<u8>,
) -> Result<Delivered, SendError> {
    // Nothing of a sandbox account leaves this service, however it got here.
    crate::sandbox::guard(st, key.0).await?;
    let target = net::check_target(&ep.url, st.cfg.allow_private_network)
        .map_err(|e| SendError::Permanent(format!("AS4 endpoint: {e}")))?;
    let meta = UserMessage {
        message_id: format!("{}@{}", uuid::Uuid::new_v5(&key.0, key.1.as_bytes()), st.cfg.message_domain),
        timestamp: as4::now(),
        conversation_id: uuid::Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: process.value.clone(),
        service_type: process.scheme.clone(),
        action: doctype.uri(),
        original_sender: sender.clone(),
        final_recipient: receiver.clone(),
    };
    let creds = st.ap_creds().map_err(SendError::Transient)?;
    // Signing with an expired certificate only earns refusals (a signed one would fail the document for good):
    // wait for the operator to rotate it (asp_certificate_expiry_seconds alerts before this happens).
    if let Some(m) = outside_validity(&creds.cert) {
        crate::metrics::inc(&st.metrics.as4_send_failed);
        return Err(SendError::Transient(format!("our access point certificate {m}; renew it (docs/OPERATIONS.md)")));
    }
    let peer = ep.cert.common_name().unwrap_or_default();
    // Cluster-wide: at most PEER_SEND_MAX_CONCURRENT messages to one access point at once.
    let _slot = crate::limits::acquire(
        st,
        &format!("send:{peer}"),
        st.cfg.cluster.peer_send_max_concurrent,
        st.cfg.http_timeout + std::time::Duration::from_secs(30),
    )
    .await
    .map_err(|e| SendError::Transient(format!("quota: {e}")))?
    .ok_or(SendError::Busy)?;
    let started = std::time::Instant::now();
    let cert = ep.cert.clone();
    let domain = st.cfg.message_domain.clone();
    let built = std::time::Instant::now();
    let sent = tokio::task::spawn_blocking(move || as4::build_user_message(&creds, &cert, &meta, &sbd, &domain))
        .await
        .map_err(|e| SendError::Transient(e.to_string()))?
        .map_err(SendError::Permanent)?;
    st.metrics.as4_build_latency.observe(built.elapsed().as_secs_f64());
    let http = st.http.client().map_err(SendError::Permanent)?;
    let mut req = http.post(target).header("Content-Type", &sent.content_type).header("MIME-Version", "1.0");
    if let Some(tp) = crate::trace::current_traceparent() {
        req = req.header("traceparent", tp);
    }
    // Every failed attempt counts (asp_as4_send_failed_total), the unreachable and half-answering peers too.
    let failed = |m: String| {
        crate::metrics::inc(&st.metrics.as4_send_failed);
        SendError::Transient(m)
    };
    let res = req
        .body(sent.body.clone())
        .send()
        .await
        .map_err(|e| failed(format!("AS4 POST {}: {}", ep.url, e.without_url())))?;
    let status = res.status();
    let ct = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let body = net::capped(res, MAX_AS4_ANSWER)
        .await
        .map_err(|e| failed(format!("receiving AP answer (HTTP {status}): {e}")))?;
    if status.is_server_error() && !ct.contains("soap") {
        return Err(failed(format!("receiving AP answered HTTP {status}")));
    }
    let receiver_cert = ep.cert.clone();
    let meta_id = sent.message_id.clone();
    let (read, body) =
        tokio::task::spawn_blocking(move || (as4::read_response(&ct, &body, &sent, &receiver_cert), body))
            .await
            .map_err(|e| SendError::Transient(e.to_string()))?;
    // An answer not signed by the certificate the SMP named, or one that could not decrypt our message, usually
    // means the receiver rotated its certificate: the next attempt reads its SMP again, not the cached answer.
    if matches!(&read, Err(_) | Ok(Response::Error { signed: false, .. }))
        || matches!(&read, Ok(Response::Error { code, .. }) if code == "EBMS:0102")
    {
        forget_smp(st, receiver, doctype, process).await;
    }
    match read {
        Ok(Response::Receipt { message_id, soap, .. }) => {
            crate::metrics::inc(&st.metrics.as4_sent);
            st.metrics.send_latency.observe(started.elapsed().as_secs_f64());
            Ok(Delivered { message_id, receipt: soap, peer, duplicate: false })
        }
        Ok(Response::Error { code, signed: true, .. }) if code == "EBMS:4001" => Err(SendError::Duplicate(Delivered {
            message_id: meta_id,
            receipt: String::from_utf8_lossy(&body).into_owned(),
            peer,
            duplicate: true,
        })),
        Ok(Response::Error { code, detail, signed }) => {
            crate::metrics::inc(&st.metrics.as4_send_failed);
            let m = format!("receiving AP refused the message: {code} {detail}");
            // A signed refusal: the receiver registered this MessageId without keeping the message, so a later
            // EBMS:4001 about it means "refused" (`jobs::duplicate`). Recorded now, whatever becomes of the job.
            // shortcut: a database that fails this one statement leaves the refusal unrecorded (logged); a later
            // EBMS:4001 then counts as delivery. Retry the insert if that ever shows in the logs.
            if signed && let Err(e) = record_refusal(st, key).await {
                tracing::error!(error = %e, ref_id = %key.0, transmission = key.1, "a receiver's refusal was not recorded");
                return Err(SendError::Transient("database unavailable".into()));
            }
            // Only a signed refusal of this very message is final, and only when sending again cannot help; an
            // unsigned one could come from anyone on the path.
            Err(if !signed {
                SendError::Transient(format!("{m} (unsigned)"))
            } else if as4::EbmsError::retriable(&code, &detail) {
                SendError::Transient(m)
            } else {
                SendError::Permanent(m)
            })
        }
        Err(e) => {
            crate::metrics::inc(&st.metrics.as4_send_failed);
            Err(SendError::Transient(format!("unusable AS4 answer (HTTP {status}): {e}")))
        }
    }
}
