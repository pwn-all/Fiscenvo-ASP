//! Access points outside Peppol that the operator set up by hand (EDELIVERY_PARTNERS_PATH): the EC eDelivery AS4
//! 1.15/1.16 common profile, four corners, one-way push (`as4::Pmode`). The documents, their checks and their storage
//! are the same as over Peppol, and so is what a country's tax authority gets about them: a duty goes with the document,
//! not with the way it travels. Peppol's MLS and its own reporting are not part of it.
//!
//! In the database such an access point is `edelivery:<name>`, where a Peppol one is the common name of its certificate.

use std::sync::Arc;

use peppol::as4::{self, Pmode, Refusal};
use peppol::cert::{Cert, Credentials};
use peppol::sbdh::{self, Header, Id};
use serde::Deserialize;

use crate::AppState;
use crate::config::{self, Service, Stage};
use crate::transport::{Endpoint, outside_validity};
use crate::{corner5, ubl};

const PEER: &str = "edelivery:";

/// Whether a stored access point (`documents.peer_ap`) is a partner, not a Peppol access point.
pub fn is_peer(peer: &str) -> bool {
    peer.starts_with(PEER)
}

/// A value with its ebMS `type` attribute.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Typed {
    value: String,
    #[serde(default)]
    r#type: String,
}

/// An entry of the file (docs/CONFIGURATION.md).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    url: String,
    cert_path: String,
    party: Typed,
    own_party: Typed,
    own_cert_path: Option<String>,
    own_key_path: Option<String>,
    agreement: Option<Typed>,
    initiator_role: Option<String>,
    responder_role: Option<String>,
    service: Option<Typed>,
    action: Option<String>,
    #[serde(default)]
    sign_only: bool,
    #[serde(default = "yes")]
    compress: bool,
    #[serde(default)]
    bare: bool,
    payload_id: Option<String>,
    payload_type: Option<String>,
    participants: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug)]
pub struct Partner {
    pub name: String,
    pub url: String,
    pub pmode: Pmode,
    /// Our certificate and key with this partner, when they are not the Peppol ones.
    creds: Option<Arc<Credentials>>,
    /// What stands in Service (the scheme is its `type`) and Action; None: the process and the document type.
    service: Option<Id>,
    action: Option<String>,
    /// We send the document itself, not in an SBDH.
    pub bare: bool,
    /// Who sends and is reached through this partner, in lower case.
    participants: Vec<String>,
}

/// Reads and checks the partner file.
pub fn load(path: &str, stage: Stage, service: Service) -> Result<Vec<Arc<Partner>>, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let entries: Vec<Entry> = serde_json::from_str(&raw).map_err(|e| format!("{path}: {e}"))?;
    let mut out: Vec<Arc<Partner>> = Vec::new();
    for e in entries {
        let name = e.name.clone();
        let p = partner(e, stage, service).map_err(|m| format!("partner {name:?}: {m}"))?;
        for other in &out {
            if other.name == p.name {
                return Err(format!("partner {name:?} is listed twice"));
            }
            if other.ap().party == p.ap().party {
                return Err(format!("partners {:?} and {name:?} have the same party", other.name));
            }
            if let Some(twice) = p.participants.iter().find(|v| other.participants.contains(v)) {
                return Err(format!("{twice} is a participant of both {:?} and {name:?}", other.name));
            }
        }
        if let Some(m) = outside_validity(&p.ap().cert) {
            tracing::warn!(partner = %name, "eDelivery partner's certificate: {m}; nothing is exchanged with it");
        }
        out.push(Arc::new(p));
    }
    Ok(out)
}

fn partner(e: Entry, stage: Stage, service: Service) -> Result<Partner, String> {
    if e.name.is_empty()
        || e.name.len() > 64
        || !e.name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    {
        return Err("name is 1 to 64 letters, digits, '-', '.' or '_'".into());
    }
    config::checked_url("url", &e.url, stage == Stage::Production).map_err(|e| e.0)?;
    let test = (e.service.as_ref().map(|s| s.value.as_str()), e.action.as_deref());
    if test == (Some(as4::TEST_SERVICE), Some(as4::TEST_ACTION)) {
        return Err("service and action are those of ebMS's test messages, which no business application gets".into());
    }
    let texts = [("party", Some(&e.party.value)), ("own_party", Some(&e.own_party.value))];
    let optional = [
        ("agreement", e.agreement.as_ref().map(|a| &a.value)),
        ("service", e.service.as_ref().map(|s| &s.value)),
        ("action", e.action.as_ref()),
        ("initiator_role", e.initiator_role.as_ref()),
        ("responder_role", e.responder_role.as_ref()),
    ];
    for (what, value) in texts.into_iter().chain(optional) {
        if value.is_some_and(|v| v.is_empty() || v.trim() != v) {
            return Err(format!("{what} is empty or has white space around it"));
        }
    }
    // Both stand in MIME headers too.
    for (what, value) in [("payload_id", &e.payload_id), ("payload_type", &e.payload_type)] {
        let token =
            |v: &String| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._+@/".contains(&b));
        if value.as_ref().is_some_and(|v| !token(v)) {
            return Err(format!("{what} is letters, digits and -._+@/ only (payload_id without \"cid:\")"));
        }
    }
    let participants: Vec<String> = e.participants.iter().map(|p| p.to_lowercase()).collect();
    for (i, p) in participants.iter().enumerate() {
        if !ubl::valid_uae_participant(p) && !ubl::valid_foreign_participant(p) {
            return Err(format!("{p:?} is not a participant identifier (0088:7300010000001)"));
        }
        if participants[..i].contains(p) {
            return Err(format!("{p} is listed twice"));
        }
        // The UAE and Oman have their taxable persons exchange over Peppol.
        if stage == Stage::Production
            && let Some(a) = corner5::of(p).filter(|a| a.specification.is_some())
        {
            return Err(format!("{p} is reached over Peppol only: the {} asks for that", a.name));
        }
    }
    let read = |path: &str| std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"));
    let cert = Cert::from_pem(&read(&e.cert_path)?).map_err(|m| format!("{}: {m}", e.cert_path))?;
    cert.public_key().map_err(|m| format!("{}: {m}", e.cert_path))?;
    let creds = match (&e.own_cert_path, &e.own_key_path) {
        (None, None) => None,
        (Some(_), Some(_)) if !service.needs_ap_key() => None,
        (Some(cert), Some(key)) => {
            let key_pem = config::secret_at("own_key_path", key, stage).map_err(|e| e.0)?;
            let creds = Credentials::from_pem(&read(cert)?, &key_pem).map_err(|m| format!("{cert}: {m}"))?;
            Some(Arc::new(creds))
        }
        _ => return Err("own_cert_path and own_key_path go together".into()),
    };
    Ok(Partner {
        name: e.name,
        url: e.url,
        pmode: Pmode {
            agreement: e.agreement.map(|a| (a.value.into(), a.r#type.into())),
            initiator_role: e.initiator_role.map_or(as4::ROLE_INITIATOR.into(), Into::into),
            responder_role: e.responder_role.map_or(as4::ROLE_RESPONDER.into(), Into::into),
            partner: Some(as4::Partner {
                own: Id::new(&e.own_party.r#type, &e.own_party.value),
                party: Id::new(&e.party.r#type, &e.party.value),
                cert,
                encrypt: !e.sign_only,
                compress: e.compress,
                payload_id: e.payload_id,
                payload_type: e.payload_type,
            }),
        },
        creds,
        service: e.service.map(|s| Id::new(&s.r#type, &s.value)),
        action: e.action,
        bare: e.bare,
        participants,
    })
}

/// The partner a document for `receiver` goes to; None: over Peppol.
pub fn of_receiver<'a>(st: &'a AppState, receiver: &str) -> Option<&'a Arc<Partner>> {
    st.cfg.edelivery.iter().find(|p| p.serves(receiver))
}

fn of_peer<'a>(st: &'a AppState, peer: &str) -> Option<&'a Arc<Partner>> {
    st.cfg.edelivery.iter().find(|p| p.peer() == peer)
}

/// Whether the partner of a stored document gets it without an SBDH.
pub fn bare(st: &AppState, peer: &str) -> bool {
    of_peer(st, peer).is_some_and(|p| p.bare)
}

/// The endpoint of the partner a document was stored for (`peer`: its `documents.peer_ap`), or why it has to wait. The
/// route is chosen once, with whether an MLS is expected; a partner of the same name that does not have this receiver is
/// another one.
pub fn endpoint(st: &AppState, peer: &str, receiver: &str) -> Result<Endpoint, String> {
    let p = of_peer(st, peer)
        .filter(|p| p.serves(receiver))
        .ok_or_else(|| format!("{peer} is not configured for {receiver} any more (EDELIVERY_PARTNERS_PATH)"))?;
    let cert = p.ap().cert.clone();
    match outside_validity(&cert) {
        Some(m) => Err(format!("the certificate of {peer}: {m}")),
        None => Ok(Endpoint { url: p.url.clone(), cert, partner: Some(p.clone()) }),
    }
}

/// The partner an inbound message claims to be from: `as4::receive_in` then holds it to what was agreed with it.
pub fn of_message(st: &AppState, content_type: &str, body: &[u8]) -> Result<Arc<Partner>, Refusal> {
    let from = as4::claimed_sender(content_type, body)?;
    st.cfg.edelivery.iter().find(|p| p.ap().party == from).cloned().ok_or_else(|| Refusal {
        ref_to: None,
        error: as4::EbmsError::mismatch("From/PartyId is not a configured partner"),
        authenticated: false,
    })
}

impl Partner {
    fn ap(&self) -> &as4::Partner {
        self.pmode.partner.as_ref().expect("`partner` sets it")
    }

    /// Whether a participant sends and is reached through this partner.
    pub fn serves(&self, participant: &str) -> bool {
        self.participants.iter().any(|v| v.eq_ignore_ascii_case(participant))
    }

    /// The certificates to watch, named as in the metrics.
    pub fn certs(&self) -> impl Iterator<Item = (String, &Cert)> {
        let own = self.creds.as_ref().map(|c| (format!("{}:own", self.peer()), &c.cert));
        std::iter::once((self.peer(), &self.ap().cert)).chain(own)
    }

    /// Its name in the database.
    pub fn peer(&self) -> String {
        format!("{PEER}{}", self.name)
    }

    pub fn creds(&self, st: &AppState) -> Result<Arc<Credentials>, String> {
        self.creds.clone().map_or_else(|| st.ap_creds(), Ok)
    }

    /// Service (the scheme is its `type`) and Action of a document's message, both ways.
    pub fn collaboration(&self, doctype: &Id, process: &Id) -> (Id, String) {
        (self.service.clone().unwrap_or_else(|| process.clone()), self.action.clone().unwrap_or_else(|| doctype.uri()))
    }
}

/// `originalSender` or `finalRecipient`, or an SBDH's `Identifier`, as a participant: the profile recommends the `type` of an ebCore party (1.16, 4.1.2)
/// or leaves it out, and some then write `scheme::value`.
pub fn participant(id: &Id) -> Id {
    if let Some(scheme) = id.scheme.strip_prefix("urn:oasis:names:tc:ebcore:partyid-type:iso6523:") {
        return Id::participant(&format!("{scheme}:{}", id.value));
    }
    if id.scheme.is_empty() { Id::parse(&id.value).unwrap_or_else(|| Id::participant(&id.value)) } else { id.clone() }
}

/// The document of a partner's message with its envelope: the SBDH around it, or without one what the header of the
/// message and the document say (the MessageId then identifies the document).
pub fn unwrap(m: &as4::UserMessage, payload: &str) -> Result<(Header, String), String> {
    let u = match ubl::parse(payload) {
        Ok((u, _)) => u,
        Err(why) => {
            // Not UBL: an SBDH, or nothing we take.
            let (h, document) = sbdh::parse(payload).map_err(|e| {
                let why = why.first().map(|v| v.message.as_str()).unwrap_or_default();
                format!("neither an SBDH ({}) nor a UBL invoice or credit note ({why})", e.0)
            })?;
            return Ok((Header { sender: participant(&h.sender), receiver: participant(&h.receiver), ..h }, document));
        }
    };
    let (sender, receiver) = (participant(&m.original_sender), participant(&m.final_recipient));
    let (from, to) = u.sender_receiver();
    let is = |p: &ubl::Party, id: &Id| p.endpoint.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(&id.value));
    if !is(from, &sender) || !is(to, &receiver) {
        return Err("originalSender/finalRecipient are not the endpoints in the document".into());
    }
    let header = Header {
        sender,
        receiver,
        document_type: u.document_type(),
        process: u.process(),
        instance_id: m.message_id.clone(),
        standard: u.root_ns().into(),
        type_version: "2.1".into(),
        doc_type: u.root_name().into(),
        created: m.timestamp.clone(),
        country_c1: None,
        mls_to: None,
        mls_type: None,
    };
    Ok((header, payload.to_string()))
}
