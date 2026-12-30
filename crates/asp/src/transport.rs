//! Peppol transport for the service: finding a receiver's access point (SML/BDXL + SMP, or a static table in
//! development), trusting certificates (Peppol PKI chain + CRL, cached), and sending one AS4 message.

use std::collections::HashMap;
use std::sync::Arc;

use peppol::as4::{self, Response, UserMessage};
use peppol::cert::Cert;
use peppol::sbdh::Id;
use peppol::smp;
use serde::Deserialize;

use crate::config::Directory;
use crate::edelivery::Partner;
use crate::failure::Reason;
use crate::{AppState, net};

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub url: String,
    pub cert: Cert,
    /// An access point outside Peppol (`edelivery::endpoint`).
    pub partner: Option<Arc<Partner>>,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum SendError {
    /// Worth retrying later (network, 5xx, DNS).
    #[error("{0}")]
    Transient(String),
    /// The same, because `who` does not answer, or answers with an error of their own: an access point, an SMP, the SML's
    /// DNS (as [`crate::jobs::answers`] knows them).
    #[error("{why}")]
    Silent { who: String, why: String },
    /// Retrying will not help (receiver not on Peppol, refused by the receiving AP).
    #[error("{0}")]
    Permanent(String),
    /// The receiver is not on Peppol at all: as final as [`SendError::Permanent`].
    #[error("{0}")]
    Unregistered(String),
    /// It is, and cannot get this document there: as final.
    #[error("{0}")]
    Unsupported(String),
    /// Its access point has refused the message with a signed error, and will do so again: as final.
    #[error("{why}")]
    Refused { why: String, said: Reason },
    /// A certificate on the receiver's side is no good now: it has run out or was revoked, or its CA is no longer
    /// trusted. Its operator's to mend: nothing is sent, and it is asked again later.
    #[error("{0}")]
    Lapsed(String),
    /// The receiving access point already has PEER_SEND_MAX_CONCURRENT messages from us in flight: again after this long.
    #[error("the receiving access point is busy with our other messages")]
    Busy(std::time::Duration),
    /// A signed EBMS:4001 DuplicateDetected about this very message (phase4 answers a repeated MessageId so):
    /// the receiver has a message with this id. Whether it kept it depends on what it said before (the caller
    /// knows); the signed answer is the evidence.
    #[error("the receiving access point already has this message (EBMS:4001 DuplicateDetected)")]
    Duplicate(Box<Delivered>),
}

impl SendError {
    /// Nothing is known: a cached answer may still serve, and the next attempt may get one.
    pub fn is_passing(&self) -> bool {
        matches!(self, SendError::Transient(_) | SendError::Silent { .. })
    }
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
                        Endpoint { url: e.url, cert: Cert::from_pem(&pem).map_err(|e| e.to_string())?, partner: None },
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

/// What an SMP says at `url`; None when it does not know it (404).
async fn get_text(st: &AppState, url: &str) -> Result<Option<String>, SendError> {
    let target =
        net::check_target(url, st.cfg.allow_private_network).map_err(|e| SendError::Permanent(format!("SMP: {e}")))?;
    // Plain http only for development stacks, wherever the address comes from (as in `smp_of`).
    if target.scheme() != "https" && !st.cfg.allow_private_network {
        return Err(SendError::Permanent(format!("SMP: {url} is not https")));
    }
    let silent = |why: String| SendError::Silent { who: smp_at(url), why };
    let http = st.http.client().map_err(SendError::Permanent)?;
    let res = http.get(target).send().await.map_err(|e| silent(format!("SMP: {}", net::why(e))))?;
    // Classify non-200 answers (in particular authoritative 404s) from the response headers before consuming
    // the body: an oversized or interrupted error page must never downgrade a 404 into a transient failure
    // that falls back to stale cached SMP metadata.
    let said = match res.status().as_u16() {
        200 => {
            let body = net::capped(res, MAX_SMP_ANSWER).await.map_err(|e| silent(format!("SMP: {e}")))?;
            Some(String::from_utf8_lossy(&body).into_owned())
        }
        404 => None,
        code => return Err(silent(format!("SMP answered HTTP {code}"))),
    };
    Ok(said)
}

/// The SML's DNS and the SMP at `url`, as [`crate::jobs::answers`] knows them.
const SML: &str = "sml";
fn smp_at(url: &str) -> String {
    format!("smp:{}", reqwest::Url::parse(url).map(|u| u.authority().to_string()).unwrap_or_default())
}

/// What else a message may wait for. Nobody answers by these names; a client is told what they stand for ([`crate::delay`]).
/// Another certificate on the receiver's side:
pub(crate) const CERTIFICATE: &str = "certificate";
/// The receiver in the SML:
pub(crate) const REGISTRATION: &str = "registration";
/// Behind the name of an access point: larger limits there, or in what stands in front of it. Nobody answers by this
/// name either: that smaller messages get through says nothing about this one. (To a node of an older release the whole
/// of it is the name of an access point that does not answer.)
pub(crate) const TOO_LARGE: &str = " (HTTP 413)";

/// Whether `who` is the SML or an SMP, which are asked before the access point.
pub(crate) fn is_lookup(who: &str) -> bool {
    who == SML || who.starts_with("smp:")
}

/// The SMP the SML's DNS points `participant` at (BDXL U-NAPTR `Meta:SMP`); None when it is not registered or
/// there is no SML (static directory).
pub async fn smp_of(st: &AppState, participant: &Id) -> Result<Option<String>, SendError> {
    use hickory_resolver::proto::rr::{RData, RecordType};
    if net::in_sandbox() {
        return Err(SendError::Permanent(crate::sandbox::REFUSED.into()));
    }
    let Lookup::Sml { zone, resolver } = st.lookup.as_ref() else { return Ok(None) };
    // The final dot: a resolver with search domains (every pod's) would else go on to `<name>.svc.cluster.local` when
    // the SML's DNS fails, and its "no such name" would say that nobody is registered.
    let name = format!("{}.", smp::bdxl_name(participant, zone));
    let answer = match resolver.lookup(name.as_str(), RecordType::NAPTR).await {
        Ok(a) => a,
        Err(e) if e.is_no_records_found() => return Ok(None),
        Err(e) => return Err(SendError::Silent { who: SML.into(), why: format!("SML lookup: {e}") }),
    };
    crate::jobs::answers(st, SML).await;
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

/// Refuses the certificate that signed an SMP's answer, unless it is one of an SMP on the network.
type Trusted<'a> = &'a dyn Fn(&Cert) -> Result<(), String>;

/// Has `read` verify an SMP's answer: CPU work, off the async runtime. The signer must chain to the SMP CA before the
/// signature, and only then the document, are checked (the CRL fetch blocks this thread, not the runtime).
async fn verified<T: Send + 'static>(
    st: &AppState,
    read: impl FnOnce(Trusted<'_>) -> Result<T, smp::SmpError> + Send + 'static,
) -> Result<T, SendError> {
    let (st, rt) = (st.clone(), tokio::runtime::Handle::current());
    let checked = tokio::task::spawn_blocking(move || {
        let kind = std::cell::Cell::new(SendError::Permanent as fn(String) -> SendError);
        let r = read(&|c| {
            rt.block_on(trust(&st, st.smp_trust.as_ref(), c)).map_err(|e| {
                // What the CA issued has run out or was revoked; the certificate of a stranger stays one.
                let issued = st.smp_trust.as_ref().is_some_and(|s| s.issuer_of(c).is_some());
                kind.set(match e {
                    TrustError::Unavailable(_) => SendError::Transient,
                    TrustError::Untrusted(_) if issued => SendError::Lapsed,
                    TrustError::Untrusted(_) => SendError::Permanent,
                });
                format!("SMP signature: {e}")
            })
        });
        r.map_err(|e| kind.get()(e.0))
    });
    checked.await.map_err(|e| SendError::Transient(format!("SMP verification task: {e}")))?
}

/// The AS4 endpoint serving `receiver` for this document type and process.
pub async fn lookup(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<Endpoint, SendError> {
    if net::in_sandbox() {
        return Err(SendError::Permanent(crate::sandbox::REFUSED.into()));
    }
    match st.lookup.as_ref() {
        Lookup::Static(table) => {
            let ep = table.get(&receiver.value.to_lowercase()).or_else(|| table.get("*")).cloned();
            ep.ok_or_else(|| SendError::Unregistered(format!("{} is not in the static directory", receiver.value)))
        }
        Lookup::Sml { .. } => {
            let signed = signed_metadata(st, receiver, doctype, process).await?;
            let (receiver2, doctype2, process2) = (receiver.clone(), doctype.clone(), process.clone());
            let ep = verified(st, move |trusted| {
                let read = |xml: &str, by: Trusted<'_>| {
                    smp::read_signed_metadata(xml, &receiver2, &doctype2, &process2, by, &today())
                };
                let Some((redirect, there)) = signed.split_once(REDIRECTED) else { return read(&signed, trusted) };
                let to = smp::read_redirect(redirect, trusted)?
                    .ok_or_else(|| smp::SmpError("not a redirect of the SMP".into()))?;
                read(there, &|signer| trusted(signer).and_then(|()| to.names(signer)))
            })
            .await?;
            if st.cfg.stage == crate::config::Stage::Production && !ep.url.starts_with("https://") {
                return Err(SendError::Permanent(format!(
                    "the receiver's SMP publishes a non-https endpoint {}",
                    ep.url
                )));
            }
            net::check_target(&ep.url, st.cfg.allow_private_network)
                .map_err(|e| SendError::Permanent(format!("the receiver's SMP publishes an unusable endpoint: {e}")))?;
            Ok(Endpoint { url: ep.url, cert: ep.cert, partner: None })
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
        .get_or_fetch_if(&st.db, &group_key(receiver), SendError::is_passing, || async {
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
        .ok_or_else(|| SendError::Unregistered(format!("{} is not registered in the Peppol SML", receiver.value)))?;
    let registered = service_group(st, &smp_url, receiver)
        .await?
        .ok_or_else(|| SendError::Unsupported(format!("{} is unknown to its SMP", receiver.value)))?;
    Ok((smp_url, registered))
}

/// The document types an SMP lists for `receiver`; None when it does not know it.
async fn service_group(st: &AppState, smp_url: &str, receiver: &Id) -> Result<Option<Vec<Id>>, SendError> {
    let url = smp::service_group_url(smp_url, receiver);
    let group = get_text(st, &url).await?.map(|group| smp::service_group_doctypes(&group)).transpose();
    let types =
        group.map_err(|e| SendError::Silent { who: smp_at(&url), why: format!("unusable SMP answer: {}", e.0) })?;
    crate::jobs::answers(st, &smp_at(&url)).await;
    Ok(types)
}

/// The document types the network lists for `receiver` now, past the cache; none when it is not registered.
pub(crate) async fn registered_now(st: &AppState, receiver: &Id) -> Result<Vec<Id>, SendError> {
    let Some(smp_url) = smp_of(st, receiver).await? else { return Ok(vec![]) };
    Ok(service_group(st, &smp_url, receiver).await?.unwrap_or_default())
}

/// Between a redirect and the answer of the SMP it leads to, kept as one: no XML document has this character.
const REDIRECTED: char = '\0';

/// The receiver's signed SMP metadata for this document type and process: from the caches (shared by every
/// replica, SMP_LOOKUP_CACHE_SECS; still used for as long again while its SMP cannot be reached), else from
/// the SML and SMP. The caller verifies the signature on every use, cached or not. A receiver may have another SMP for some of
/// its document types: then this is the redirect, [`REDIRECTED`] and what that SMP says.
async fn signed_metadata(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<String, SendError> {
    let ttl = st.cfg.cluster.smp_lookup_cache.as_secs();
    let ask = async |url: &str| -> Result<String, SendError> {
        let signed = get_text(st, url).await?;
        let signed = signed
            .ok_or_else(|| SendError::Permanent(format!("{} cannot receive {}", receiver.value, doctype.value)))?;
        // A maintenance page that says 200. (Whether it is what it says is seen with every use.)
        if !signed.contains("SignedServiceMetadata") {
            let why = "unusable SMP answer: not a SignedServiceMetadata".into();
            return Err(SendError::Silent { who: smp_at(url), why });
        }
        crate::jobs::answers(st, &smp_at(url)).await;
        Ok(signed)
    };
    let fetch = async || -> Result<String, SendError> {
        let (smp_url, registered) = registrations(st, receiver).await?;
        let chosen = smp::best_match(doctype, &registered)
            .ok_or_else(|| SendError::Unsupported(format!("{} cannot receive {}", receiver.value, doctype.value)))?;
        let signed = ask(&smp::service_metadata_url(&smp_url, receiver, &chosen)).await?;
        if !signed.contains("Redirect") {
            return Ok(signed);
        }
        // Verified before its address is asked: whoever answers in the SMP's place could send us anywhere.
        let answer = signed.clone();
        match verified(st, move |trusted| smp::read_redirect(&answer, trusted)).await? {
            Some(to) => Ok(format!("{signed}{REDIRECTED}{}", ask(&to.href).await?)),
            None => Ok(signed),
        }
    };
    if ttl == 0 {
        return fetch().await;
    }
    let e = st
        .cache
        .get_or_fetch_if(&st.db, &metadata_key(receiver, doctype, process), SendError::is_passing, || async {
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
    /// Durable acceptance timestamp (`peer_acceptances.accepted_at`), so reconciliation after outages
    /// stamps the actual acceptance time rather than `now()`.
    pub accepted_at: Option<time::OffsetDateTime>,
    /// Base64-encoded SHA-256 non-repudiation reference digests (`(uri, base64_sha256)`) signed on the wire.
    pub ref_digests: Vec<(String, String)>,
}

/// A message that is about to go out: to which access point, and the time that its AS4 header names.
pub(crate) struct Dispatch {
    pub peer: String,
    pub timestamp: time::OffsetDateTime,
}

/// There was no connection, so this attempt does not start the time for the answer (`levels`): that counts from "the AS4
/// message received by C3" (Guideline on MLS 1.0.0, 7.2). Nor does it count as one after which the receiver may have the
/// message, as after any other failure (`send_unanswered`, 0058).
async fn reached_nobody(st: &AppState, (id, transmission): (uuid::Uuid, &str), at: time::OffsetDateTime) {
    let not_out = concat!(
        "WITH report AS (UPDATE tdd_attempts SET unanswered = unanswered - 1, as4_timestamp = nullif(as4_timestamp, $3)
                          WHERE document_id = $1 AND transmission_key = $2)
         UPDATE documents d SET send_unanswered = send_unanswered - 1, as4_timestamp = nullif(as4_timestamp, $3)
          WHERE id = $1 AND $2 = ",
        crate::jobs::present_transmission!()
    );
    if let Err(e) = sqlx::query(not_out).bind(id).bind(transmission).bind(at).execute(&st.db).await {
        tracing::warn!(error = %e, ref_id = %id, transmission, "the time for its answer counts from an attempt that reached nobody");
    }
}

/// Outcome of [`post_with_preflight`], distinguishing transport errors from pre-dispatch fencing/abort checks.
pub(crate) enum PostError {
    Send(SendError),
    LeaseLost,
    Aborted,
}

fn encode_digests(digests: &[(String, Vec<u8>)]) -> Vec<(String, String)> {
    use base64::Engine;
    digests.iter().map(|(u, d)| (u.clone(), base64::engine::general_purpose::STANDARD.encode(d))).collect()
}

pub(crate) fn digests_json(ref_digests: &[(String, String)]) -> Option<serde_json::Value> {
    if ref_digests.is_empty() { None } else { serde_json::to_value(ref_digests).ok() }
}

/// The receiver's access point, its certificate trusted. Before a final refusal, and when a certificate has lapsed, the
/// cached SMP answers are dropped and the SMP asked again once: a receiver that replaced its certificate (revoked,
/// expired, or rotated early) or changed its registrations publishes the new one at once, and a cached answer must
/// neither fail its invoices for good nor hold them until the cache expires.
pub async fn resolve(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<Endpoint, SendError> {
    match resolve_once(st, receiver, doctype, process).await {
        Err(
            SendError::Permanent(_) | SendError::Unregistered(_) | SendError::Unsupported(_) | SendError::Lapsed(_),
        ) if matches!(st.lookup.as_ref(), Lookup::Sml { .. }) && !st.cfg.cluster.smp_lookup_cache.is_zero() => {
            forget_smp(st, receiver, doctype, process).await;
            resolve_once(st, receiver, doctype, process).await
        }
        r => r,
    }
}

/// Drops the cached SMP answers about this receiver: the next lookup asks its SMP.
async fn forget_smp(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) {
    st.cache.forget(&st.db, &metadata_key(receiver, doctype, process)).await;
    st.cache.forget(&st.db, &group_key(receiver)).await;
}

/// [`lookup`] with what the SMP says now.
pub(crate) async fn lookup_fresh(
    st: &AppState,
    receiver: &Id,
    doctype: &Id,
    process: &Id,
) -> Result<Endpoint, SendError> {
    forget_smp(st, receiver, doctype, process).await;
    lookup(st, receiver, doctype, process).await
}

/// Marks the cached SMP answers due for a refresh without deleting them: the next lookup asks the SMP again, and
/// still serves the cached answer via stale-if-error if the SMP is down too.
async fn stale_smp(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) {
    st.cache.stale(&st.db, &metadata_key(receiver, doctype, process)).await;
    st.cache.stale(&st.db, &group_key(receiver)).await;
}

async fn resolve_once(st: &AppState, receiver: &Id, doctype: &Id, process: &Id) -> Result<Endpoint, SendError> {
    let ep = lookup(st, receiver, doctype, process).await?;
    // A certificate that is expired, not yet valid, revoked or of a CA no longer trusted (on 1 April 2026 all those of
    // the old Peppol CA) is mended by renewing it and updating the SMP: retried for days, not a final refusal of the
    // invoice.
    if let Some(m) = outside_validity(&ep.cert) {
        return Err(SendError::Lapsed(format!("receiver AP certificate {m}; retrying until its operator renews it")));
    }
    trust(st, st.ap_trust.as_ref(), &ep.cert).await.map_err(|e| match e {
        TrustError::Untrusted(m) => {
            SendError::Lapsed(format!("receiver AP certificate: {m}; retrying until its operator replaces it"))
        }
        TrustError::Unavailable(m) => SendError::Transient(format!("receiver AP certificate: {m}")),
    })?;
    Ok(ep)
}

fn acceptance_ctx(key: (uuid::Uuid, &str)) -> String {
    format!("acceptance:{}:{}", key.0, key.1)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AcceptanceError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Vault(#[from] crate::crypto::VaultError),
}

/// Loads the durably recorded verified signed AS4 Receipt and transmission metadata for `key`, if any.
pub(crate) async fn accepted(st: &AppState, key: (uuid::Uuid, &str)) -> Result<Option<Delivered>, AcceptanceError> {
    let row: Option<(String, String, Vec<u8>, time::OffsetDateTime, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT as4_message_id, peer_ap, receipt, accepted_at, ref_digests
           FROM peer_acceptances WHERE ref_id = $1 AND transmission = $2",
    )
    .bind(key.0)
    .bind(key.1)
    .fetch_optional(&st.db)
    .await?;
    let Some((message_id, peer, sealed, accepted_at, digests)) = row else {
        return Ok(None);
    };
    let receipt = st.vault.open_string(&acceptance_ctx(key), &sealed)?;
    let ref_digests: Vec<(String, String)> = digests.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    Ok(Some(Delivered { message_id, receipt, peer, duplicate: false, accepted_at: Some(accepted_at), ref_digests }))
}

/// Whether a verified signed AS4 Receipt was already durably recorded for `key` (migration 0024).
pub(crate) async fn is_accepted(st: &AppState, key: (uuid::Uuid, &str)) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = $1 AND transmission = $2)")
        .bind(key.0)
        .bind(key.1)
        .fetch_one(&st.db)
        .await
}

/// Remembers a receiver's signed refusal of the transmission `key` (see migrations 0021 and 0024), and that this time
/// it was answered (0048, 0058): once for each `refusal`, however often this is called. Skips inserting when
/// `peer_acceptances` already holds a verified signed Receipt for `key`.
pub(crate) async fn record_refusal(
    st: &AppState,
    key: (uuid::Uuid, &str),
    refusal: uuid::Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "WITH report AS (UPDATE tdd_attempts SET unanswered = unanswered - 1, refusal = $3
                          WHERE document_id = $1 AND transmission_key = $2 AND refusal IS DISTINCT FROM $3),
              document AS (UPDATE documents d SET send_unanswered = send_unanswered - 1, send_refusal = $3
                            WHERE id = $1 AND $2 = ",
        crate::jobs::present_transmission!(),
        " AND send_refusal IS DISTINCT FROM $3)
         INSERT INTO peer_refusals (ref_id, transmission)
         SELECT $1, $2
          WHERE NOT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = $1 AND transmission = $2)
         ON CONFLICT (ref_id, transmission) DO NOTHING"
    ))
    .bind(key.0)
    .bind(key.1)
    .bind(refusal)
    .execute(&st.db)
    .await
    .map(|_| ())
}

/// [`record_refusal`], until the database has taken it: were the message sent again before, the receiver's duplicate
/// notice would count as delivery. In a task of its own, as an outage may outlast the job's attempt.
/// shortcut: after an outage longer than the lease another worker may be faster, and this process may have ended;
/// record before each attempt that one is under way if that ever shows.
async fn keep_refusal(st: &AppState, key: (uuid::Uuid, &str)) {
    use std::time::Duration;
    let (st, id, transmission, refusal) = (st.clone(), key.0, key.1.to_string(), uuid::Uuid::new_v4());
    let kept = tokio::spawn(async move {
        // (A database host that has vanished never answers.)
        let record =
            async || crate::answered(Duration::from_secs(10), record_refusal(&st, (id, &transmission), refusal)).await;
        if let Err(e) = record().await {
            tracing::error!(error = %e, ref_id = %id, transmission, "a receiver's refusal is not recorded yet");
            // Often: another worker may take the job over as soon as the database is back.
            while record().await.is_err() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });
    let _ = kept.await;
}

/// Durably records that a verified signed Receipt (or signed EBMS:4001 without prior refusal) proved the
/// receiver accepted `key`, along with the sealed receipt, reference digests, and transmission metadata
/// (monotonic: inserts into `peer_acceptances` and removes any earlier `peer_refusals` row so neither new nor
/// older workers treat a subsequent duplicate notice as a refusal). Returns the durable `accepted_at` timestamp.
/// Retries briefly on transient database errors so an isolated blip does not force a retry of a delivered
/// message.
pub(crate) async fn record_acceptance(
    st: &AppState,
    key: (uuid::Uuid, &str),
    delivered: &Delivered,
) -> Result<time::OffsetDateTime, sqlx::Error> {
    let sealed = st.vault.seal(&acceptance_ctx(key), delivered.receipt.as_bytes());
    let ref_digests = digests_json(&delivered.ref_digests);
    let job_spec = match key.1 {
        t if t == "document" || t.starts_with("document-") => Some(crate::pipeline::JOB_SEND),
        "tdd" => Some(crate::pipeline::JOB_REPORT),
        t if t.starts_with("tdd-r-") => Some(crate::pipeline::JOB_REPORT),
        "tdd-w" => Some(crate::pipeline::JOB_REPORT_WITHDRAW),
        t if t.starts_with("tdd-w-") => Some(crate::pipeline::JOB_REPORT_WITHDRAW),
        t if t.starts_with("mls-") => Some(crate::pipeline::JOB_MLS),
        _ => None,
    };
    let mut last = None;
    for delay_ms in [0u64, 50, 150] {
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        let attempt = async {
            let mut tx = st.db.begin().await?;
            // Lock the latest job row for this transmission so acceptance persistence serializes with
            // abandoned()/finish()/fence_done(): if the job was already closed as failed before acceptance
            // committed, ensure an open reconciliation job exists in the same transaction.
            let closed_failed: Option<bool> = if let Some((kind, _)) = job_spec {
                sqlx::query_scalar(
                    "SELECT done_at IS NOT NULL AND last_error IS NOT NULL
                       FROM jobs
                      WHERE kind = $1 AND ref_id = $2
                      ORDER BY (done_at IS NULL) DESC, id DESC
                      LIMIT 1
                      FOR UPDATE",
                )
                .bind(kind)
                .bind(key.0)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };
            sqlx::query(
                "WITH accepted AS (
                     INSERT INTO peer_acceptances (ref_id, transmission, as4_message_id, peer_ap, receipt, ref_digests)
                     VALUES ($1, $2, $3, $4, $5, $6)
                     ON CONFLICT (ref_id, transmission) DO NOTHING
                 )
                 DELETE FROM peer_refusals WHERE ref_id = $1 AND transmission = $2",
            )
            .bind(key.0)
            .bind(key.1)
            .bind(&delivered.message_id)
            .bind(&delivered.peer)
            .bind(&sealed)
            .bind(&ref_digests)
            .execute(&mut *tx)
            .await?;
            let accepted_at: time::OffsetDateTime =
                sqlx::query_scalar("SELECT accepted_at FROM peer_acceptances WHERE ref_id = $1 AND transmission = $2")
                    .bind(key.0)
                    .bind(key.1)
                    .fetch_one(&mut *tx)
                    .await?;
            let mut woke = false;
            if let (Some(spec), Some(true)) = (job_spec, closed_failed)
                && crate::jobs::needs_acceptance_reconciliation(&mut tx, spec.0, key.0).await?
            {
                crate::pipeline::enqueue_in(&mut tx, spec, key.0, 0).await?;
                woke = true;
            }
            tx.commit().await?;
            Ok::<(bool, time::OffsetDateTime), sqlx::Error>((woke, accepted_at))
        };
        match attempt.await {
            Ok((woke, accepted_at)) => {
                if woke {
                    st.wake.notify_one();
                }
                return Ok(accepted_at);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("at least one attempt"))
}

/// Why `cert` cannot be used now (expired, not yet valid), if so.
pub(crate) fn outside_validity(cert: &Cert) -> Option<String> {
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

/// The ebMS MessageId of our transmission `key`, the same at every attempt.
pub(crate) fn message_id(st: &AppState, key: (uuid::Uuid, &str)) -> String {
    format!("{}@{}", uuid::Uuid::new_v5(&key.0, key.1.as_bytes()), st.cfg.message_domain)
}

/// How long a message of so many bytes may take: HTTP_TIMEOUT_SECS, and what 100 KB/s need for its size (a line across
/// the world that loses 1 % of its packets). A hung receiver of a big one holds its slot that much longer.
/// With the default settings 20 MiB fit into the time that `jobs::run_one` gives a job.
pub(crate) fn allowed(st: &AppState, bytes: usize) -> std::time::Duration {
    st.cfg.http_timeout + std::time::Duration::from_micros(10 * bytes as u64)
}

/// Largest answer read from a receiving access point (a signal message is a few kilobytes).
pub(crate) const MAX_AS4_ANSWER: usize = as4::MAX_ENVELOPE + 64 * 1024;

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
    match post_with_preflight(st, key, ep, sender, receiver, doctype, process, sbd, |_| async { Ok(()) }).await {
        Ok(d) => Ok(d),
        Err(PostError::Send(e)) => Err(e),
        Err(PostError::LeaseLost | PostError::Aborted) => unreachable!("no-op preflight hook"),
    }
}

/// [`post`] with a `before_post` hook that runs AFTER local preflight, send-quota acquisition, and AS4 message
/// construction — immediately before the HTTP POST goes on the wire. A busy send quota (`SendError::Busy`) or
/// expired AP certificate returns before `before_post` runs, so local deferrals never persist false dispatch
/// markers.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_with_preflight<F, Fut>(
    st: &AppState,
    key: (uuid::Uuid, &str),
    ep: &Endpoint,
    sender: &Id,
    receiver: &Id,
    doctype: &Id,
    process: &Id,
    sbd: Vec<u8>,
    before_post: F,
) -> Result<Delivered, PostError>
where
    F: FnOnce(Dispatch) -> Fut,
    Fut: std::future::Future<Output = Result<(), PostError>>,
{
    // Nothing of a sandbox account leaves this service, however it got here.
    crate::sandbox::guard(st, key.0).await.map_err(PostError::Send)?;
    let target = net::check_target(&ep.url, st.cfg.allow_private_network)
        .map_err(|e| PostError::Send(SendError::Permanent(format!("AS4 endpoint: {e}"))))?;
    let (service, action) = match &ep.partner {
        Some(p) => p.collaboration(doctype, process),
        None => (process.clone(), doctype.uri()),
    };
    // (To the millisecond, as the message has it.)
    let timestamp = time::OffsetDateTime::now_utc().truncate_to_millisecond();
    let meta = UserMessage {
        message_id: message_id(st, key),
        timestamp: as4::timestamp(timestamp),
        conversation_id: uuid::Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: service.value,
        service_type: service.scheme,
        action,
        original_sender: sender.clone(),
        final_recipient: receiver.clone(),
    };
    let creds = match &ep.partner {
        Some(p) => p.creds(st),
        None => st.ap_creds(),
    }
    .map_err(|e| PostError::Send(SendError::Transient(e)))?;
    // Signing with an expired certificate only earns refusals (a signed one would fail the document for good):
    // wait for the operator to rotate it (asp_certificate_expiry_seconds alerts before this happens).
    if let Some(m) = outside_validity(&creds.cert) {
        crate::metrics::inc(&st.metrics.as4_send_failed);
        return Err(PostError::Send(SendError::Transient(format!(
            "our access point certificate {m}; renew it (docs/OPERATIONS.md)"
        ))));
    }
    let peer = match &ep.partner {
        Some(p) => p.peer(),
        None => ep.cert.common_name().unwrap_or_default(),
    };
    // Cluster-wide: at most PEER_SEND_MAX_CONCURRENT messages to one access point at once.
    let (key_of_places, places) = (format!("send:{peer}"), st.cfg.cluster.peer_send_max_concurrent);
    let held = allowed(st, sbd.len()) + std::time::Duration::from_secs(30);
    let _slot = crate::limits::acquire(st, &key_of_places, places, held)
        .await
        .map_err(|e| PostError::Send(SendError::Transient(format!("quota: {e}"))))?
        .ok_or_else(|| PostError::Send(SendError::Busy(st.lines.turn(&key_of_places, places))))?;
    let started = std::time::Instant::now();
    let cert = ep.cert.clone();
    let domain = st.cfg.message_domain.clone();
    let built = std::time::Instant::now();
    let partner = ep.partner.clone();
    // In turns: what a partner gets uncompressed is parsed whole to sign it.
    let build = move || {
        let pmode = partner.as_ref().map_or(&as4::PEPPOL, |p| &p.pmode);
        as4::build_user_message_in(pmode, &creds, &cert, &meta, &sbd, &domain)
    };
    let mut sent = st
        .compute(build)
        .await
        .map_err(|e| PostError::Send(SendError::Transient(e)))?
        .map_err(|e| PostError::Send(SendError::Permanent(e)))?;
    st.metrics.as4_build_latency.observe(built.elapsed().as_secs_f64());
    let ref_digests = encode_digests(&sent.digests);
    let http = st.http.client().map_err(|e| PostError::Send(SendError::Permanent(e)))?;
    // Preflight and quota admission succeeded; commit dispatch intent (with final locked rejection check) right
    // before the HTTP POST goes on the wire.
    before_post(Dispatch { peer: peer.clone(), timestamp }).await?;
    let mut req = http.post(target).header("Content-Type", &sent.content_type).header("MIME-Version", "1.0");
    if let Some(tp) = crate::trace::current_traceparent() {
        req = req.header("traceparent", tp);
    }
    // Every failed attempt counts (asp_as4_send_failed_total), the unreachable and half-answering peers too.
    let who = format!("ap:{peer}");
    let silent = |why: String| SendError::Silent { who: who.clone(), why };
    let failed = |m: String| {
        crate::metrics::inc(&st.metrics.as4_send_failed);
        PostError::Send(silent(m))
    };
    let size = sent.body.len();
    // No refusal of the document: it arrives once they take more.
    let too_large = || {
        crate::metrics::inc(&st.metrics.as4_send_failed);
        let why = format!("the receiving access point takes no message of this size (HTTP 413 for {size} bytes)");
        PostError::Send(SendError::Silent { who: format!("{who}{TOO_LARGE}"), why })
    };
    let res = match req.timeout(allowed(st, size)).body(std::mem::take(&mut sent.body)).send().await {
        Ok(res) => res,
        Err(e) => {
            if e.is_connect() {
                reached_nobody(st, key, timestamp).await;
            }
            return Err(failed(format!("AS4 POST {}: {}", ep.url, net::why(e))));
        }
    };
    let status = res.status();
    let ct = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let body = net::capped(res, MAX_AS4_ANSWER).await.map_err(|e| match status {
        // (Whoever hangs up on a large message may do so before its page is through.)
        reqwest::StatusCode::PAYLOAD_TOO_LARGE => too_large(),
        _ => failed(format!("receiving AP answer (HTTP {status}): {e}")),
    })?;
    if status.is_server_error() && !ct.contains("soap") {
        return Err(failed(format!("receiving AP answered HTTP {status}")));
    }
    let receiver_cert = ep.cert.clone();
    let meta_id = sent.message_id.clone();
    let (read, ct, body) =
        tokio::task::spawn_blocking(move || (as4::read_response(&ct, &body, &sent, &receiver_cert), ct, body))
            .await
            .map_err(|e| PostError::Send(SendError::Transient(e.to_string())))?;
    // A signed refusal: the receiver registered this MessageId without keeping the message, so a later EBMS:4001 about it
    // means "refused" (`jobs::duplicate`). Recorded before anything else, whatever becomes of the job.
    if matches!(&read, Ok(Response::Error { code, signed: true, .. }) if code != "EBMS:4001") {
        keep_refusal(st, key).await;
    }
    // EBMS:0102 proves the receiver cannot decrypt with the cached certificate: drop the cached SMP answer. An
    // unreadable or unsigned answer may mean a rotated certificate or a broken front end during an outage: mark
    // the cache stale so the next attempt asks the SMP again, yet still serves the cached answer if the SMP is
    // down too.
    if matches!(&read, Ok(Response::Error { code, .. }) if code == "EBMS:0102") {
        forget_smp(st, receiver, doctype, process).await;
    } else if matches!(&read, Err(_) | Ok(Response::Error { signed: false, .. })) {
        stale_smp(st, receiver, doctype, process).await;
        if status == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
            return Err(too_large());
        }
    }
    match read {
        Ok(Response::Receipt { message_id, soap, .. }) => {
            let mut delivered =
                Delivered { message_id, receipt: soap, peer, duplicate: false, accepted_at: None, ref_digests };
            match record_acceptance(st, key, &delivered).await {
                Ok(accepted_at) => delivered.accepted_at = Some(accepted_at),
                Err(e) => {
                    tracing::error!(error = %e, ref_id = %key.0, transmission = key.1, "could not persist signed receipt acceptance");
                    return Err(PostError::Send(SendError::Transient("database unavailable".into())));
                }
            }
            crate::metrics::inc(&st.metrics.as4_sent);
            st.metrics.send_latency.observe(started.elapsed().as_secs_f64());
            crate::jobs::answers(st, &who).await;
            Ok(delivered)
        }
        Ok(Response::Error { code, signed: true, .. }) if code == "EBMS:4001" => {
            crate::jobs::answers(st, &who).await;
            Err(PostError::Send(SendError::Duplicate(Box::new(Delivered {
                message_id: meta_id,
                // (Without the MIME message that it may have come in.)
                receipt: as4::soap(&ct, &body).unwrap_or_default(),
                peer,
                duplicate: true,
                accepted_at: None,
                ref_digests,
            }))))
        }
        Ok(Response::Error { code, detail, signed }) => {
            crate::metrics::inc(&st.metrics.as4_send_failed);
            let m = format!("receiving AP refused the message: {code} {detail}");
            let said = Reason::new(Some(&code), &detail);
            // Only a signed refusal of this very message is final, and only when sending again cannot help and
            // we have not already recorded a verified signed Receipt for this transmission.
            Err(PostError::Send(if !signed {
                silent(format!("{m} (unsigned)"))
            } else if as4::EbmsError::retriable(&code, &detail) {
                silent(m)
            } else {
                match is_accepted(st, key).await {
                    Ok(true) => SendError::Transient(format!(
                        "transmission was previously accepted by a verified signed receipt; refusing permanent failure: {m}"
                    )),
                    Ok(false) => SendError::Refused { why: m, said },
                    Err(e) => {
                        tracing::error!(error = %e, ref_id = %key.0, transmission = key.1, "could not verify prior acceptance before permanent failure");
                        SendError::Transient("database unavailable".into())
                    }
                }
            }))
        }
        Err(e) => Err(failed(format!("unusable AS4 answer (HTTP {status}): {e}"))),
    }
}
