//! Loopback SML. The SMP test CA authenticates clients, then the leaf certificate selects the SMP: the one it was registered
//! with, or that this one announced and a night has put in its place since.
//! The same server is the indexer of the Peppol Directory, which knows the SMPs by the same certificates.
pub mod contract;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, Response};
use fiscenvo_asp::config::Directory;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use peppol::cert::Cert;
use peppol::pki::TrustStore;
use peppol::testpki::TestCa;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, pem::PemObject};
use rustls::server::WebPkiClientVerifier;
use time::{Date, OffsetDateTime};
use tokio::io::AsyncWriteExt;
use tokio_rustls::TlsAcceptor;

use crate::{common, dns};
use contract::*;

#[derive(Default)]
pub struct Registry {
    pub smps: HashMap<String, Endpoint>,
    pub owners: BTreeMap<String, String>,
    pub keys: HashMap<String, String>,
    /// The SMP of each certificate (DER).
    pub certificates: HashMap<Vec<u8>, String>,
    /// By the certificate that announced it: the next one, and the day from which it holds.
    pub announced: HashMap<Vec<u8>, (Vec<u8>, Date)>,
    pub next: Option<Failure>,
    /// What the Directory's indexer was told: by which SMP, the method, and the participant.
    pub told: Vec<(String, String, String)>,
    /// The participants that it has now, with the SMP whose they are.
    pub listed: BTreeMap<String, String>,
    /// What it answers instead of doing as it is told.
    pub indexer_says: Option<(u16, &'static str)>,
    /// It does as it is told and ends the connection without an answer.
    pub indexer_unheard: bool,
}

pub enum Failure {
    Internal,
    Reply(u16, String),
    Slow,
}

enum Fault {
    Bad,
    Duplicate,
    Unknown,
    Denied,
    Internal,
}

impl Fault {
    fn xml(&self) -> String {
        let (kind, msg) = match self {
            Self::Bad => ("BadRequestFault", "Invalid request"),
            Self::Duplicate => ("BadRequestFault", "Duplicate identifier"),
            Self::Unknown => ("NotFoundFault", "Unknown identifier"),
            Self::Denied => ("UnauthorizedFault", "Not authorized"),
            Self::Internal => ("InternalErrorFault", "Service unavailable"),
        };
        let code = if matches!(self, Self::Internal) { "Server" } else { "Client" };
        envelope(&format!(
            "<s:Fault><faultcode>s:{code}</faultcode><faultstring>{kind}</faultstring><detail><l:{kind}><l:FaultMessage>{msg}</l:FaultMessage></l:{kind}></detail></s:Fault>"
        ))
    }
}

impl Registry {
    fn owned(&self, id: &str, value: &str) -> Result<(), Fault> {
        match self.owners.get(value) {
            None => Err(Fault::Unknown),
            Some(owner) if owner != id => Err(Fault::Denied),
            _ => Ok(()),
        }
    }

    /// What `ManageCertificateServiceImpl.prepareChangeCertificate` of DomiSML 5.0.1 asks for: a certificate that is valid
    /// now (`X509CertificateBusinessImpl.validateCertificateCRLs`) and on the day, which is to come.
    fn announce(&mut self, caller: &[u8], pem: &str, day: Option<&str>, ca: &TrustStore) -> Result<String, Fault> {
        let new = Cert::from_pem(pem).map_err(|_| Fault::Bad)?;
        ca.issuer_of(&new).ok_or(Fault::Denied)?;
        let format = time::macros::format_description!("[year]-[month]-[day]");
        let day = day.and_then(|d| Date::parse(d, format).ok()).ok_or(Fault::Bad)?;
        let begins = day.midnight().assume_offset(time::macros::offset!(+2));
        let valid = |at: OffsetDateTime| {
            let (from, to) = new.validity();
            (from as i64..to as i64).contains(&at.unix_timestamp())
        };
        let now = OffsetDateTime::now_utc();
        if new.der == caller || !valid(now) || !valid(begins) || begins < now {
            return Err(Fault::Bad);
        }
        self.announced.insert(caller.to_vec(), (new.der, day));
        Ok(String::new())
    }

    /// The SML's job in the night to `day`: what was announced for that day or an earlier one takes the place of the
    /// certificate that announced it.
    pub fn night(&mut self, day: Date) {
        for (old, (new, _)) in self.announced.extract_if(|_, (_, from)| *from <= day) {
            let id = self.certificates.remove(&old).unwrap();
            self.certificates.insert(new, id);
        }
    }

    fn apply(&mut self, id: String, op: Operation) -> Result<String, Fault> {
        use Operation::*;
        if !matches!(op, Create(_)) && !self.smps.contains_key(&id) {
            return Err(Fault::Unknown);
        }
        match op {
            Announce(..) => unreachable!("`announce`"),
            Create(ep) => {
                if self.smps.contains_key(&id) {
                    return Err(Fault::Duplicate);
                }
                self.smps.insert(id, ep);
            }
            Read => {
                return Ok(format!(
                    "<l:ServiceMetadataPublisherService>{}{}</l:ServiceMetadataPublisherService>",
                    self.smps[&id].xml(),
                    publisher(&id)
                ));
            }
            Update(ep) => {
                self.smps.insert(id, ep);
            }
            Delete => {
                if self.owners.values().any(|owner| owner == &id) {
                    return Err(Fault::Bad);
                }
                self.smps.remove(&id);
            }
            Add(values) => {
                let mut seen = HashSet::new();
                for v in &values {
                    if self.owners.contains_key(v) || !seen.insert(v) {
                        return Err(Fault::Duplicate);
                    }
                }
                for v in values {
                    self.owners.insert(v, id.clone());
                }
            }
            Remove(values) => {
                for v in &values {
                    self.owned(&id, v)?;
                    if self.keys.contains_key(v) {
                        return Err(Fault::Bad);
                    }
                }
                for v in values {
                    self.owners.remove(&v);
                }
            }
            List(offset) => {
                let mut entries = self.owners.iter().filter(|(_, owner)| **owner == id).skip(offset).peekable();
                if offset > 0 && entries.peek().is_none() {
                    return Err(Fault::Unknown);
                }
                let page: String = entries.by_ref().take(2).map(|(value, _)| participant(value)).collect();
                let mut result = format!("<l:ParticipantIdentifierPage>{page}{}", publisher(&id));
                if entries.next().is_some() {
                    result.push_str(&format!("<l:NextPageIdentifier>{}</l:NextPageIdentifier>", offset + 2));
                }
                return Ok(result + "</l:ParticipantIdentifierPage>");
            }
            Prepare(v, k) => {
                self.owned(&id, &v)?;
                self.keys.insert(v, k);
            }
            Migrate(v, k) => {
                let owner = self.owners.get_mut(&v).ok_or(Fault::Unknown)?;
                if *owner == id || self.keys.get(&v) != Some(&k) {
                    return Err(Fault::Bad);
                }
                *owner = id;
                self.keys.remove(&v);
            }
        }
        Ok(String::new())
    }

    fn publish(&self, zone: &dns::Zone) {
        *zone.lock().unwrap() =
            self.owners.iter().map(|(p, id)| (dns::bdxl(p), self.smps[id].logical.clone())).collect();
    }
}

fn reply(code: u16, xml: String) -> Response<Body> {
    Response::builder().status(code).header("content-type", "text/xml; charset=utf-8").body(Body::from(xml)).unwrap()
}

/// Peppol Directory 1.1.1, §6.2 and §6.4: PUT with the identifier as the body, DELETE with it, encoded, in the path.
fn index(method: &str, path: &str, body: &[u8], caller: Option<&str>, state: &mut Registry) -> Response<Body> {
    let Some(smp) = caller else { return reply(403, String::new()) };
    if let Some((code, page)) = state.indexer_says {
        return reply(code, page.into());
    }
    let id = match (method, path) {
        ("PUT", "") => String::from_utf8(body.to_vec()).ok(),
        ("DELETE", id) if body.is_empty() && !id.contains(':') => peppol::smp::decode(id),
        _ => None,
    };
    let Some(id) = id.filter(|id| id.starts_with("iso6523-actorid-upis::")) else { return reply(400, String::new()) };
    // "One SMP can delete the information of a participant created by a different SMP" (§6.4).
    match method {
        "PUT" => state.listed.insert(id.clone(), smp.into()),
        _ => state.listed.remove(&id),
    };
    state.told.push((smp.into(), method.into(), id));
    Response::builder().status(204).body(Body::empty()).unwrap()
}

async fn handle(
    req: Request<hyper::body::Incoming>,
    leaf: &[u8],
    ca: &TrustStore,
    state: &Mutex<Registry>,
    zone: &dns::Zone,
) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(Body::new(body), 1024 * 1024).await.unwrap_or_default();
    let caller = state.lock().unwrap().certificates.get(leaf).cloned();
    if let Some(path) = parts.uri.path().strip_prefix("/indexer/1.0/") {
        return index(parts.method.as_str(), path, &bytes, caller.as_deref(), &mut state.lock().unwrap());
    }
    let parse = |bytes: &Bytes| {
        let headers = parts.headers;
        if parts.method != "POST"
            || parts.uri.query().is_some()
            || headers.get_all("soapaction").iter().count() != 1
            || headers.get("content-type")?.to_str().ok()?.split(';').next()? != "text/xml"
        {
            return None;
        }
        decode(parts.uri.path(), headers.get("soapaction")?.to_str().ok()?, std::str::from_utf8(bytes).ok()?)
    };
    let Some((named, op)) = parse(&bytes) else { return reply(500, Fault::Bad.xml()) };
    let Some(id) = caller.filter(|id| named.is_none_or(|n| n == *id)) else {
        return reply(500, Fault::Denied.xml());
    };
    let failure = state.lock().unwrap().next.take();
    match failure {
        Some(Failure::Internal) => return reply(500, Fault::Internal.xml()),
        Some(Failure::Reply(code, msg)) => return reply(code, msg),
        Some(Failure::Slow) => {
            tokio::time::sleep(Duration::from_secs(10)).await;
            return reply(500, Fault::Internal.xml());
        }
        None => {}
    }
    let mut state = state.lock().unwrap();
    let done = match op {
        Operation::Announce(pem, day) => state.announce(leaf, &pem, day.as_deref(), ca),
        op => state.apply(id, op),
    };
    match done {
        Ok(xml) => {
            state.publish(zone);
            reply(200, envelope(&xml))
        }
        Err(e) => reply(500, e.xml()),
    }
}

pub struct Server {
    pub state: Arc<Mutex<Registry>>,
    pub url: String,
    pub ca: String,
    pub smp_ca: TestCa,
    /// What the SML's DNS says: rewritten at each change of the registry.
    pub zone: dns::Zone,
    dns: SocketAddr,
    credentials: HashMap<&'static str, (String, String)>,
}

impl Server {
    pub async fn start() -> Self {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let smp_ca = TestCa::new("Test SMP CA");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(smp_ca.pem.as_bytes()).unwrap()).unwrap();
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build().unwrap();
        let mut credentials = HashMap::new();
        let mut certificates = HashMap::new();
        for (i, id) in ["old", "new", "unknown"].into_iter().enumerate() {
            let pair = smp_ca.issue(id, i as u64 + 1);
            if id != "unknown" {
                certificates.insert(Cert::from_pem(&pair.0).unwrap().der, id.to_string());
            }
            credentials.insert(id, pair);
        }
        let server = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let ca = server.cert.pem();
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![server.cert.der().clone()],
                PrivatePkcs8KeyDer::from(server.signing_key.serialize_der()).into(),
            )
            .unwrap();
        let accept = TlsAcceptor::from(Arc::new(tls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/edelivery-sml", listener.local_addr().unwrap());
        let zone = dns::Zone::default();
        let dns = dns::dns(zone.clone()).await;
        let state = Arc::new(Mutex::new(Registry { certificates, ..Default::default() }));
        let registry = state.clone();
        let issuer = Arc::new(TrustStore::from_pem(&smp_ca.pem).unwrap());
        let published = zone.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (accept, registry, zone, issuer) = (accept.clone(), registry.clone(), zone.clone(), issuer.clone());
                tokio::spawn(async move {
                    let Ok(tls) = accept.accept(stream).await else { return };
                    let leaf = tls.get_ref().1.peer_certificates().unwrap()[0].to_vec();
                    let service = service_fn(|req| async {
                        let indexer = req.uri().path().starts_with("/indexer/");
                        let answer = handle(req, &leaf, &issuer, &registry, &zone).await;
                        if indexer && registry.lock().unwrap().indexer_unheard { Err("unheard") } else { Ok(answer) }
                    });
                    let mut serving = http1::Builder::new().serve_connection(TokioIo::new(tls), service);
                    if (&mut serving).await.is_err() {
                        let _ = serving.into_parts().io.into_inner().shutdown().await;
                    }
                });
            }
        });
        Self { state, url, ca, smp_ca, zone: published, dns, credentials }
    }

    pub async fn env(&self, schema: &str, id: &str) -> Option<common::Env> {
        self.env_with(schema, id, |_| {}).await
    }

    pub async fn env_with(
        &self,
        schema: &str,
        id: &str,
        tweak: impl FnOnce(&mut fiscenvo_asp::config::Config),
    ) -> Option<common::Env> {
        common::setup_with(schema, |c| {
            let (cert, key) = &self.credentials[id];
            c.smp_cert_pem = Some(cert.clone());
            c.smp_key_pem = Some(key.clone());
            c.smp_public_url = Some(format!("https://{id}.example"));
            c.sml_smp_id = Some(id.into());
            c.sml_api_url = Some(self.url.clone());
            c.sml_test_ca_pem = Some(self.ca.clone());
            c.smp_trust_roots_pem = Some(self.smp_ca.pem.clone());
            c.directory_api_url = Some(self.url.replace("/edelivery-sml", "/indexer/1.0"));
            c.dns_servers = vec![self.dns];
            c.directory = Directory::Sml { zone: dns::ZONE.into() };
            c.http_timeout = Duration::from_secs(2);
            tweak(c);
        })
        .await
    }
}
