//! Peppol SML 1.3.0 management over mutual TLS. All bindings use SOAP 1.1 document/literal.
//! Without an SMP ID, participant jobs record development registrations locally.

use std::net::IpAddr;
use std::time::Duration;

use peppol::cert::Cert;
use peppol::sbdh::Id;
use peppol::xml::{Document, Kind, NodeId, esc, esc_attr};
use time::{Date, OffsetDateTime};

use crate::transport::{self, Lookup, SendError};
use crate::{AppState, net};

const NS: &str = "http://busdox.org/serviceMetadata/locator/1.0/";
const IDS: &str = "http://busdox.org/transport/identifiers/1.0/";
const SOAP11: &str = "http://schemas.xmlsoap.org/soap/envelope/";
/// All seven participant actions have nine blanks before the colon.
const ACTION_BASE: &str = "http://busdox.org/serviceMetadata/ManageBusinessIdentifierService/1.0/         :";
const MAX_ANSWER: usize = 1024 * 1024;

pub(crate) fn check_base(base: &str, private: bool) -> Result<(), String> {
    let url = net::check_target(base, private).map_err(|e| format!("SML_API_URL: {e}"))?;
    if (!private && url.scheme() != "https") || url.query().is_some() || url.fragment().is_some() {
        return Err("SML_API_URL must be an HTTPS base URL without query or fragment".into());
    }
    Ok(())
}

fn envelope(payload: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><soap:Envelope xmlns:soap="{SOAP11}" xmlns:lrs="{NS}" xmlns:ids="{IDS}"><soap:Body>{payload}</soap:Body></soap:Envelope>"#
    )
}

fn publisher(id: &str) -> String {
    format!("<lrs:ServiceMetadataPublisherID>{}</lrs:ServiceMetadataPublisherID>", esc(id))
}

fn participant(op: &str, id: &str, p: &Id, key: Option<&str>) -> String {
    let key = key.map(|k| format!("<lrs:MigrationKey>{}</lrs:MigrationKey>", esc(k))).unwrap_or_default();
    format!(
        r#"<lrs:{op}>{}<ids:ParticipantIdentifier scheme="{}">{}</ids:ParticipantIdentifier>{key}</lrs:{op}>"#,
        publisher(id),
        esc_attr(&p.scheme),
        esc(&p.value)
    )
}

#[derive(Debug)]
enum Error {
    Fault(String, String),
    /// The SML did not say anything about the request: a retry.
    Other(String),
}

impl Error {
    fn outcome(self) -> (bool, String) {
        match self {
            Self::Other(msg) => (true, msg),
            Self::Fault(kind, msg) => (kind == "InternalErrorFault", format!("SML refused ({kind}): {msg}")),
        }
    }
}

enum Service {
    Participants,
    Publishers,
    /// BDMSLService: what the SML's software (the European Commission's DomiSML) has beside the two of BusDox.
    Certificates,
}

struct Client<'a> {
    base: &'a str,
    id: &'a str,
    http: &'a reqwest::Client,
}

impl<'a> Client<'a> {
    fn new(st: &'a AppState) -> Result<Self, String> {
        // Sandbox participants are never published, however a request for it got here.
        if net::in_sandbox() {
            return Err(crate::sandbox::REFUSED.into());
        }
        let (Some(base), Some(id), Some(http)) = (&st.cfg.sml_api_url, &st.cfg.sml_smp_id, &st.sml_http) else {
            return Err("SML management requires SML_API_URL, SML_SMP_ID, SMP_CERT_PATH and SMP_KEY_PATH".into());
        };
        check_base(base, st.cfg.allow_private_network)?;
        Ok(Self { base: base.trim_end_matches('/'), id, http })
    }

    async fn call(&self, service: Service, action: &str, payload: String) -> Result<Option<Endpoint>, Error> {
        let (path, prefix) = match service {
            Service::Participants => ("manageparticipantidentifier", ACTION_BASE),
            Service::Publishers => {
                ("manageservicemetadata", "http://busdox.org/serviceMetadata/ManageServiceMetadataService/1.0/:")
            }
            Service::Certificates => ("bdmslservice", "ec:services:wsdl:BDMSL:1.0:"),
        };
        let res = self
            .http
            .post(format!("{}/{path}", self.base))
            .header("Content-Type", "text/xml; charset=UTF-8")
            .header("SOAPAction", format!("\"{prefix}{action}\""))
            .body(envelope(&payload))
            .send()
            .await
            .map_err(|e| Error::Other(format!("SML unreachable: {}", net::why(e))))?;
        let status = res.status();
        let body = net::capped(res, MAX_ANSWER).await.map_err(|e| Error::Other(format!("SML answer: {e}")))?;
        let doc = std::str::from_utf8(&body).ok().and_then(|s| Document::parse_limited(s, 2000).ok());
        if let Some(d) = doc
            && let Some(b) = soap_body(&d)
        {
            if let Some(f) = fault(&d, b) {
                return Err(f);
            }
            // WSDL outputs without message parts still have a SOAP envelope and an empty Body.
            if status.is_success() {
                if action == "readIn" {
                    if let Some(record) = read_endpoint(&d, b, self.id) {
                        return Ok(Some(record));
                    }
                } else if d.children(b).next().is_none() {
                    return Ok(None);
                }
            }
        }
        if status.is_success() {
            Err(Error::Other("invalid SML SOAP response".into()))
        } else {
            // A proxy's page, whatever its status.
            Err(Error::Other(format!("SML answered HTTP {status} without a SOAP fault")))
        }
    }
}

fn elements_only(d: &Document, n: NodeId) -> bool {
    d.el(n).children.iter().all(|&c| !matches!(&d.nodes[c].kind,Kind::Text(s) if !s.trim().is_empty()))
}

fn soap_body(d: &Document) -> Option<NodeId> {
    if !d.is(d.root, SOAP11, "Envelope") || !elements_only(d, d.root) {
        return None;
    }
    let body = match d.children(d.root).collect::<Vec<_>>()[..] {
        [b] => b,
        [h, b] if d.is(h, SOAP11, "Header") => b,
        _ => return None,
    };
    (d.is(body, SOAP11, "Body") && elements_only(d, body)).then_some(body)
}

/// Only a single, namespace-qualified WSDL fault detail identifies the error. A server may
/// put the useful explanation in FaultMessage or just in the SOAP faultstring.
fn fault(d: &Document, b: NodeId) -> Option<Error> {
    let [f] = d.children(b).collect::<Vec<_>>()[..] else { return None };
    if !d.is(f, SOAP11, "Fault") {
        return None;
    }
    let named = |n, name| d.el(n).ns.is_none() && d.el(n).local == name;
    let (code, text, detail) = match d.children(f).collect::<Vec<_>>()[..] {
        [c, t, det] => (c, t, det),
        [c, t, a, det] if named(a, "faultactor") => (c, t, det),
        _ => return None,
    };
    if !named(code, "faultcode") || !named(text, "faultstring") || !named(detail, "detail") {
        return None;
    }
    let [k] = d.children(detail).collect::<Vec<_>>()[..] else { return None };
    let kind = &d.el(k).local;
    if d.el(k).ns.as_deref() != Some(NS)
        || !matches!(kind.as_str(), "BadRequestFault" | "NotFoundFault" | "UnauthorizedFault" | "InternalErrorFault")
    {
        return None;
    }
    let msg = match d.children(k).collect::<Vec<_>>()[..] {
        [] => d.leaf_text(text).ok()?,
        [m] if d.is(m, NS, "FaultMessage") || named(m, "FaultMessage") => d.leaf_text(m).ok()?,
        _ => return None,
    };
    Some(Error::Fault(kind.clone(), msg))
}

/// The address of our SMP, as the SML's DNS names it.
fn our_smp(st: &AppState) -> Option<reqwest::Url> {
    st.cfg.smp_public_url.as_deref().and_then(|url| reqwest::Url::parse(url.trim_end_matches('/')).ok())
}

/// Whether the SML's DNS names another SMP than ours for a participant.
pub(crate) async fn at_another_smp(st: &AppState, p: &Id) -> Result<bool, SendError> {
    let named = transport::smp_of(st, p).await?.and_then(|url| reqwest::Url::parse(&url).ok());
    Ok(named.is_some() && our_smp(st).is_some_and(|ours| named != Some(ours)))
}

/// Once a day: does the SML's DNS name our SMP for each participant that we registered there? From 17 November to 8 December
/// 2026 it confirmed registrations and did not publish some of them: their senders were told "not registered", and nobody
/// here heard of it. A DNS that does not answer says nothing about a participant: what the last look found stands.
/// shortcut: 20 a second and half an hour a day, about 36 000 participants (the other periodic tasks wait meanwhile);
/// with more of them go on the next day where this one stopped.
pub async fn check(st: &AppState) -> Result<(), sqlx::Error> {
    const PAGE: usize = 20;
    let (Some(ours), Some(_), Lookup::Sml { .. }) = (our_smp(st), &st.cfg.sml_smp_id, st.lookup.as_ref()) else {
        return Ok(());
    };
    let started = std::time::Instant::now();
    let (mut last, mut silent_in_a_row) = (String::new(), 0);
    loop {
        // (DNS needs some minutes to show a new one.)
        let page: Vec<String> = sqlx::query_scalar(
            "SELECT value FROM participants WHERE status = 'registered' AND updated_at < now() - interval '1 hour' AND value > $1
              ORDER BY value LIMIT $2",
        )
        .bind(&last)
        .bind(PAGE as i64)
        .fetch_all(&st.db)
        .await?;
        let Some(end) = page.last() else { break };
        last = end.clone();
        let mut lookups = tokio::task::JoinSet::new();
        for value in page.iter().filter(|v| !crate::national_smp::has(v)).cloned() {
            let st = st.clone();
            lookups.spawn(async move { (transport::smp_of(&st, &Id::participant(&value)).await, value) });
        }
        let (mut fine, mut missing) = (vec![], vec![]);
        while let Some(looked_up) = lookups.join_next().await {
            let Ok((shown, participant)) = looked_up else { continue };
            if shown.as_ref().is_err_and(SendError::is_passing) {
                silent_in_a_row += 1;
                continue;
            }
            silent_in_a_row = 0;
            let shows = match shown {
                Ok(Some(url)) if reqwest::Url::parse(&url).is_ok_and(|url| url == ours) => {
                    fine.push(participant);
                    continue;
                }
                Ok(shown) => shown.unwrap_or_else(|| "no SMP".into()),
                Err(e) => e.to_string(),
            };
            tracing::error!(participant, shows, "registered here, and the SML's DNS does not name our SMP for it");
            missing.push(participant);
        }
        sqlx::query(
            "UPDATE participants SET unpublished = value = ANY($2) WHERE status = 'registered' AND unpublished <> (value = ANY($2))
                AND (value = ANY($1) OR value = ANY($2))",
        )
        .bind(&fine)
        .bind(&missing)
        .execute(&st.db)
        .await?;
        if silent_in_a_row >= 3 * PAGE {
            tracing::warn!(last, "the SML's DNS does not answer; the rest of our registrations is checked tomorrow");
            break;
        }
        if started.elapsed() > Duration::from_secs(1800) {
            tracing::warn!(last, "not every registration was compared with the SML's DNS today");
            break;
        }
        if page.len() == PAGE {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(())
}

/// Outcome of an SML job: Ok, or (retryable, message).
pub async fn manage(st: &AppState, create: bool, p: &Id) -> Result<&'static str, (bool, String)> {
    if net::in_sandbox() {
        return Err((false, crate::sandbox::REFUSED.into()));
    }
    if st.cfg.sml_smp_id.is_none() {
        if st.cfg.stage == crate::config::Stage::Production {
            return Err((false, format!("{} is for our own SMP, which is not set up (SML_SMP_ID)", p.value)));
        }
        return Ok(
            "SML registration is not configured (SML_SMP_ID, SMP_CERT_PATH, SMP_KEY_PATH); recorded locally only",
        );
    }
    let client = Client::new(st).map_err(|e| (false, e))?;
    let (op, action) =
        if create { ("CreateParticipantIdentifier", "createIn") } else { ("DeleteParticipantIdentifier", "deleteIn") };
    match client.call(Service::Participants, action, participant(op, client.id, p, None)).await {
        Ok(_) => Ok(if create { "registered in the SML" } else { "removed from the SML" }),
        Err(Error::Fault(kind, _)) if !create && kind == "NotFoundFault" => Ok("not in the SML (already removed)"),
        // There is no separate duplicate fault. Reconcile BadRequest with the published record,
        // without depending on the language or wording of either message.
        Err(Error::Fault(kind, text)) if create && kind == "BadRequestFault" => {
            let ours = our_smp(st);
            match transport::smp_of(st, p).await {
                Ok(Some(url)) if ours.is_some() && reqwest::Url::parse(&url).ok() == ours => {
                    Ok("already registered in the SML for this SMP")
                }
                Ok(Some(_)) if ours.is_some() => {
                    Err((false, format!("the SML holds {} for another SMP: {text}", p.value)))
                }
                // It may have taken an earlier request whose answer was lost: DNS shows that later.
                Ok(None) => {
                    Err((true, format!("SML refused ({kind}): {text}; DNS does not show the participant (yet)")))
                }
                Ok(Some(_)) => Err(Error::Fault(kind, text).outcome()),
                Err(e) => Err((true, format!("SML rejected registration; DNS check failed: {e}"))),
            }
        }
        Err(e) => Err(e.outcome()),
    }
}

pub struct Endpoint {
    pub logical: String,
    pub physical: IpAddr,
}

fn read_endpoint(d: &Document, body: NodeId, expected: &str) -> Option<Endpoint> {
    let [record] = d.children(body).collect::<Vec<_>>()[..] else { return None };
    let [ep, id] = d.children(record).collect::<Vec<_>>()[..] else { return None };
    let [logical, physical] = d.children(ep).collect::<Vec<_>>()[..] else { return None };
    if !d.is(record, NS, "ServiceMetadataPublisherService")
        || !elements_only(d, record)
        || !d.is(ep, NS, "PublisherEndpoint")
        || !elements_only(d, ep)
        || !d.is(id, NS, "ServiceMetadataPublisherID")
        || d.leaf_text(id).ok()? != expected
        || !d.is(logical, NS, "LogicalAddress")
        || !d.is(physical, NS, "PhysicalAddress")
    {
        return None;
    }
    let logical = d.leaf_text(logical).ok()?;
    net::check_target(&logical, true).ok()?;
    Some(Endpoint { logical, physical: d.leaf_text(physical).ok()?.parse().ok()? })
}

pub enum Smp {
    Create(IpAddr),
    Read(IpAddr),
    Update(IpAddr),
    Delete,
}

/// ManageServiceMetadataService. The Read input has the same required PublisherEndpoint as
/// Create and Update in peppol-sml-types-v1.xsd. The returned addresses may differ.
pub async fn smp(st: &AppState, op: Smp) -> Result<Option<Endpoint>, (bool, String)> {
    let client = Client::new(st).map_err(|e| (false, e))?;
    let request = |name: &str, ip: IpAddr| {
        let url = st.cfg.smp_public_url.as_deref().ok_or_else(|| (false, "SMP_PUBLIC_URL is required".to_string()))?;
        let u = net::check_target(url, st.cfg.allow_private_network)
            .map_err(|e| (false, format!("SMP_PUBLIC_URL: {e}")))?;
        if u.scheme() != "https" || u.query().is_some() || u.fragment().is_some() {
            return Err((false, "SMP_PUBLIC_URL must be an HTTPS base URL".into()));
        }
        Ok(format!(
            "<lrs:{name}><lrs:PublisherEndpoint><lrs:LogicalAddress>{}</lrs:LogicalAddress><lrs:PhysicalAddress>{ip}</lrs:PhysicalAddress></lrs:PublisherEndpoint>{}</lrs:{name}>",
            esc(url.trim_end_matches('/')),
            publisher(client.id)
        ))
    };
    let (action, payload) = match op {
        Smp::Create(ip) => ("createIn", request("CreateServiceMetadataPublisherService", ip)?),
        Smp::Read(ip) => ("readIn", request("ReadServiceMetadataPublisherService", ip)?),
        Smp::Update(ip) => ("updateIn", request("UpdateServiceMetadataPublisherService", ip)?),
        Smp::Delete => ("deleteIn", publisher(client.id)),
    };
    client.call(Service::Publishers, action, payload).await.map_err(Error::outcome)
}

/// Announces the certificate that our SMP signs in with from `day` on, or from the first possible day on, and returns that
/// day. The SML knows an SMP by its certificate: a new one that it did not hear of from the one before, while that was
/// valid, can only be put in by its administrators (DomiSML's interface description, UC12 and UC17).
/// shortcut: DomiSML 5.1 has ManageChangeCertificate beside this operation, which OpenPeppol still names: change over when
/// its SML drops it.
pub async fn announce(st: &AppState, pem: &str, day: Option<Date>) -> Result<Date, String> {
    let client = Client::new(st)?;
    let present = &st.smp.as_ref().ok_or("SMP_CERT_PATH and SMP_KEY_PATH are required")?.cert;
    if let Some(why) = transport::outside_validity(present) {
        return Err(format!(
            "{why}: the SML hears of a new certificate from a valid one only; ask OpenPeppol's service desk to put it in"
        ));
    }
    let chain = Cert::chain_from_pem(pem).map_err(|e| format!("the new {e}"))?;
    let new = chain.first().ok_or("there is no certificate in the file")?;
    if new == present {
        return Err("this is the certificate of SMP_CERT_PATH: name the file of the new one".into());
    }
    if new.common_name() != present.common_name() {
        return Err(format!("the new certificate is for {}, the present one for {}", new.subject(), present.subject()));
    }
    new.public_key().map_err(|e| format!("the new {e}"))?;
    // Whatever the day: the SML takes none that is not valid yet (`validateClientX509Certificate` of DomiSML 4.3 to 5.1).
    if let Some(why) = transport::outside_validity(new) {
        return Err(format!("the new certificate cannot be announced now: {why}"));
    }
    // The day has to be after today by the SML's clock (CEST, says OpenPeppol's "Dedicated Migration Guideline"). We always
    // name it: the SML refuses a request without (`checkMigrationDate` of DomiSML 4.3 to 5.1), although its description
    // promises to take the certificate's first day then.
    const CEST: u64 = 2 * 3600;
    let date = |secs: u64| {
        OffsetDateTime::from_unix_timestamp((secs + CEST) as i64).map(OffsetDateTime::date).map_err(|e| e.to_string())
    };
    let first = date(crate::now_secs() + 86_400)?;
    // From the end of the present one to a later day nobody could sign in. (On its last day that cannot be helped.)
    let last = date(present.validity().1)?.max(first);
    let day = day.unwrap_or(first);
    if !(first..=last).contains(&day) {
        return Err(format!(
            "{day} will not do: name a day from {first} (after today by the SML's clock, UTC+2) to {last} (while the present one is valid)"
        ));
    }
    let begins = day.midnight().assume_utc().unix_timestamp() as u64 - CEST;
    if begins >= new.validity().1 {
        return Err(format!("the new certificate is not valid any more on {day}"));
    }
    if let Some(trust) = &st.smp_trust {
        trust.verify(new, begins, None).map_err(|e| {
            format!("the new certificate is not an SMP's of this network (PEPPOL_SMP_TRUST_ROOTS_PATH): {e}")
        })?;
    }
    let payload = format!(
        "<PrepareChangeCertificate xmlns=\"ec:services:wsdl:BDMSL:data:1.0\"><newCertificatePublicKey>{}</newCertificatePublicKey><migrationDate>{day}</migrationDate></PrepareChangeCertificate>",
        esc(&new.pem().map_err(|e| e.to_string())?)
    );
    let answer = client.call(Service::Certificates, "prepareChangeCertificateIn", payload).await;
    answer.map(|_| day).map_err(|e| e.outcome().1)
}

/// Peppol SML 1.3.0, section 2, migration key requirements.
fn valid_key(key: &str) -> bool {
    (8..=24).contains(&key.chars().count())
        && !key.contains(char::is_whitespace)
        && !key.contains(char::is_control)
        && key.bytes().filter(u8::is_ascii_lowercase).count() >= 2
        && key.bytes().filter(u8::is_ascii_uppercase).count() >= 2
        && key.bytes().filter(u8::is_ascii_digit).count() >= 2
        && key.chars().filter(|&c| "@#$%()[]{}*^-!~|+=".contains(c)).count() >= 2
}

pub(crate) fn check_key(key: &str) -> Result<(), String> {
    if valid_key(key) { Ok(()) } else { Err("invalid SML migration key (see docs/OPERATIONS.md)".into()) }
}

pub fn migration_key() -> String {
    const ALPHABET: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+-";
    loop {
        let key: String =
            crate::crypto::random_bytes::<24>().iter().map(|b| ALPHABET[(b & 63) as usize] as char).collect();
        if valid_key(&key) {
            return key;
        }
    }
}

pub enum Migration {
    Prepare,
    Complete,
}

pub async fn migrate(st: &AppState, p: &Id, step: Migration, key: &str) -> Result<(), (bool, String)> {
    check_key(key).map_err(|msg| (false, msg))?;
    let client = Client::new(st).map_err(|e| (false, e))?;
    let (op, action) = match step {
        Migration::Prepare => ("PrepareMigrationRecord", "prepareMigrateIn"),
        Migration::Complete => ("CompleteMigrationRecord", "migrateIn"),
    };
    client.call(Service::Participants, action, participant(op, client.id, p, Some(key))).await.map(|_| ()).map_err(
        |e| match e {
            // A fault can echo the request. Never pass a migration key through to logs.
            Error::Fault(kind, _) => Error::Fault(kind, "migration refused".into()).outcome(),
            other => other.outcome(),
        },
    )
}

/// The fault of an SML answer as the client reads it: the detail kind and the message (public for fuzzing).
pub fn answer_fault(body: &str) -> Option<(String, String)> {
    let d = Document::parse_limited(body, 2000).ok()?;
    match fault(&d, soap_body(&d)?)? {
        Error::Fault(kind, msg) => Some((kind, msg)),
        Error::Other(..) => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn migration_keys_follow_the_sml_rules() {
        for _ in 0..32 {
            let k = super::migration_key();
            assert!(super::valid_key(&k) && k.len() == 24);
        }
        assert!(super::valid_key("azAZ12@="));
        for bad in ["azAZ12@", "azAZ12@= ", "azAZ12@?", "azA112@=", "aaAA1@==", "azAZ12@=azAZ12@=azAZ12@=a"] {
            assert!(!super::valid_key(bad));
        }
    }

    /// Only the WSDL's own fault, in its own place, says what the SML decided; anything else decides nothing.
    #[test]
    fn a_fault_is_read_only_where_the_wsdl_puts_it() {
        let ns = super::NS;
        let answer = |body: &str| {
            format!(
                "<s:Envelope xmlns:s=\"{}\" xmlns:n=\"{ns}\"><s:Header/><s:Body>{body}</s:Body></s:Envelope>",
                super::SOAP11
            )
        };
        let fault = "<s:Fault><faultcode>s:Server</faultcode><faultstring>why</faultstring><faultactor/><detail><n:NotFoundFault/></detail></s:Fault>";
        let read = |body: &str| super::answer_fault(&answer(body));
        let not_found = |why: &str| Some(("NotFoundFault".to_string(), why.to_string()));
        assert_eq!(read(fault), not_found("why"), "the faultstring, without a FaultMessage");
        let message = fault
            .replace("<n:NotFoundFault/>", "<n:NotFoundFault><n:FaultMessage>m</n:FaultMessage></n:NotFoundFault>");
        assert_eq!(read(&message), not_found("m"));
        for (from, to) in [
            ("<n:NotFoundFault/>", ""),
            ("<n:NotFoundFault/>", "<n:OtherFault/>"),
            ("<n:NotFoundFault/>", "<NotFoundFault/>"),
            ("<n:NotFoundFault/>", "<n:NotFoundFault><n:Other/></n:NotFoundFault>"),
            ("<faultactor/>", "<other/>"),
            ("<faultactor/>", "<faultactor/><other/>"),
            ("faultcode", "code"),
            ("s:Fault>", "n:Fault>"),
        ] {
            assert_eq!(read(&fault.replace(from, to)), None, "{from} as {to}");
        }
        assert_eq!(read(&fault.repeat(2)), None);
        let good = answer(fault);
        for bad in [
            good.replace("<s:Header/>", "<s:Other/>"),
            good.replace("<s:Header/>", "<s:Header/><s:Header/>"),
            good.replace("<s:Header/>", "text"),
            good.replace("s:Envelope", "n:Envelope"),
            "not XML".into(),
        ] {
            assert_eq!(super::answer_fault(&bad), None, "{bad}");
        }
    }

    #[test]
    fn envelope_shape() {
        let x = super::envelope(&super::participant(
            "CreateParticipantIdentifier",
            "SMP-1",
            &peppol::sbdh::Id::participant("0235:1000000001"),
            None,
        ));
        let d = peppol::xml::Document::parse(&x).unwrap();
        let body = d.children(d.root).next().unwrap();
        let op = d.children(body).next().unwrap();
        assert!(d.is(op, super::NS, "CreateParticipantIdentifier"));
        let fields: Vec<_> = d.children(op).collect();
        assert_eq!(fields.len(), 2);
        assert!(d.is(fields[0], super::NS, "ServiceMetadataPublisherID"));
        assert!(d.is(fields[1], super::IDS, "ParticipantIdentifier"));
    }

    #[test]
    fn soap_action_is_the_one_the_sml_wsdl_names() {
        // ManageBusinessIdentifierService-1.0.wsdl: nine blanks before the colon, as the SML implements it.
        assert_eq!(
            format!("{}createIn", super::ACTION_BASE),
            "http://busdox.org/serviceMetadata/ManageBusinessIdentifierService/1.0/         :createIn"
        );
    }
}
