//! AS4 messages as the Peppol AS4 profile 2.0.3 (on CEF eDelivery AS4 1.14) defines them: one-way push, an
//! SBD payload in one gzip-compressed MIME attachment, signed (RSA-SHA256, exclusive C14N; Body, eb:Messaging
//! and the attachment) and encrypted (AES-128-GCM, RSA-OAEP key transport to the receiver's certificate), and
//! a signed non-repudiation receipt in the HTTP response.
//!
//! Inbound processing is deliberately narrow: exactly the profile's structure is accepted, every signed
//! element is located by a unique id *and* checked to be the Body or the eb:Messaging header at its fixed
//! position, every attachment must be signed, and only the verified nodes are read afterwards.
//!
//! The same code speaks the EC eDelivery AS4 1.15/1.16 common profile (four corners, one-way push) with partners the
//! operator configured: what differs is in [`Pmode`], and only a [`Partner`] in it loosens anything.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read, Write};

use crate::cert::{Cert, Credentials};
use crate::dsig::{self, DS, DsigError, Profile, RefKind};
use crate::mime::{self, Part};
use crate::sbdh::Id;
use crate::xenc::{self, XENC, XENC11};
use crate::xml::{Document, NodeId, esc, esc_attr};

pub const S12: &str = "http://www.w3.org/2003/05/soap-envelope";
pub const EB: &str = "http://docs.oasis-open.org/ebxml-msg/ebms/v3.0/ns/core/200704/";
pub const WSSE: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
pub const WSSE11: &str = "http://docs.oasis-open.org/wss/oasis-wss-wssecurity-secext-1.1.xsd";
pub const WSU: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";
pub const EBBP: &str = "http://docs.oasis-open.org/ebxml-bp/ebbp-signals-2.0";
pub const X509V3: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-x509-token-profile-1.0#X509v3";
pub const BASE64_BINARY: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary";
pub const X509_SKI: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-x509-token-profile-1.0#X509SubjectKeyIdentifier";
pub const ENCRYPTED_KEY_TOKEN: &str = "http://docs.oasis-open.org/wss/oasis-wss-soap-message-security-1.1#EncryptedKey";
pub const AGREEMENT: &str = "urn:fdc:peppol.eu:2017:agreements:tia:ap_provider";
pub const PARTY_TYPE: &str = "urn:fdc:peppol.eu:2017:identifiers:ap";
pub const ROLE_INITIATOR: &str = "http://docs.oasis-open.org/ebxml-msg/ebms/v3.0/ns/core/200704/initiator";
pub const ROLE_RESPONDER: &str = "http://docs.oasis-open.org/ebxml-msg/ebms/v3.0/ns/core/200704/responder";
pub const DEFAULT_MPC: &str = "http://docs.oasis-open.org/ebxml-msg/ebms/v3.0/ns/core/200704/defaultMPC";
/// ebMS 3.0 §5.2.2.8: a message to this Service and Action tests the connection; it is receipted, never delivered.
pub const TEST_SERVICE: &str = "http://docs.oasis-open.org/ebxml-msg/ebms/v3.0/ns/core/200704/service";
pub const TEST_ACTION: &str = "http://docs.oasis-open.org/ebxml-msg/ebms/v3.0/ns/core/200704/test";
pub const SOAP_CT: &str = "application/soap+xml; charset=UTF-8";
/// A Peppol SOAP envelope is a few kilobytes (headers only, payloads are attachments).
pub const MAX_ENVELOPE: usize = 1024 * 1024;
/// A Peppol envelope has about a hundred nodes.
pub const MAX_ENVELOPE_NODES: usize = 10_000;

/// What a parsed document takes for each of its bytes: measured 12 to 21 with invoices of many lines, less with a scan.
const PARSED: usize = 20;

/// The processing mode (ebMS 3.0 §4): what two access points agreed on beforehand. The caller binds one to an
/// endpoint and, outside Peppol, to one partner; nothing a message says selects or loosens it.
#[derive(Debug, Clone)]
pub struct Pmode {
    /// `AgreementRef`: its value and `type` ("" = no attribute). None: not sent, and refused when given.
    pub agreement: Option<(Cow<'static, str>, Cow<'static, str>)>,
    pub initiator_role: Cow<'static, str>,
    pub responder_role: Cow<'static, str>,
    /// None: Peppol, where a PartyId is the common name of the certificate, every payload is compressed and
    /// encrypted, and a key is named by its certificate only.
    pub partner: Option<Partner>,
}

/// An access point outside Peppol, as the operator configured it.
#[derive(Debug, Clone)]
pub struct Partner {
    /// Our PartyId: the scheme is the `type` attribute ("" = none).
    pub own: Id,
    pub party: Id,
    /// Pinned: it signs what we accept, and we encrypt to it. As it is known, a message may name it (and ours) by
    /// subject key identifier or by issuer and serial number too.
    pub cert: Cert,
    /// false: payloads are signed only, both ways (an encrypted one is still accepted).
    pub encrypt: bool,
    /// Whether we send payloads compressed; both forms are accepted.
    pub compress: bool,
    /// The Content-ID and the `MimeType` we give the payload: some partners check both against their configuration.
    /// None: a new id for each message, `application/xml`.
    pub payload_id: Option<String>,
    pub payload_type: Option<String>,
}

pub static PEPPOL: Pmode = Pmode {
    agreement: Some((Cow::Borrowed(AGREEMENT), Cow::Borrowed(""))),
    initiator_role: Cow::Borrowed(ROLE_INITIATOR),
    responder_role: Cow::Borrowed(ROLE_RESPONDER),
    partner: None,
};

/// An ebMS error to answer with (ebMS 3.0 §6.7) or that the peer answered with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code} {short}: {detail}")]
pub struct EbmsError {
    pub code: &'static str,
    pub short: &'static str,
    pub detail: String,
}

/// Caps a reflected token or error detail in ebMS error signals so untrusted input cannot inflate responses or logs.
fn truncate(s: &str, max: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() { format!("{taken}…") } else { taken }
}

const MAX_ERROR_DETAIL_CHARS: usize = 256;
const MAX_ERROR_REF_CHARS: usize = 256;

impl EbmsError {
    pub fn new(code: &'static str, short: &'static str, detail: impl Into<String>) -> EbmsError {
        EbmsError { code, short, detail: truncate(&detail.into(), MAX_ERROR_DETAIL_CHARS) }
    }
    pub fn invalid_header(d: impl Into<String>) -> Self {
        Self::new("EBMS:0009", "InvalidHeader", d)
    }
    pub fn value_inconsistent(d: impl Into<String>) -> Self {
        Self::new("EBMS:0003", "ValueInconsistent", d)
    }
    /// ebMS 3.0 §6.7.1: the MIME packaging is broken.
    pub fn mime(d: impl Into<String>) -> Self {
        Self::new("EBMS:0007", "MimeInconsistency", d)
    }
    /// Whether a sender should send the message again later: the receiver had a passing problem (its backend,
    /// its storage, a duplicate it does not answer with a receipt) or could not decrypt (usually our cached
    /// copy of its certificate after it rotated keys). Everything else, and `PEPPOL:NOT_SERVICED`, is final.
    pub fn retriable(code: &str, detail: &str) -> bool {
        match code {
            "EBMS:0004" => !detail.contains("PEPPOL:NOT_SERVICED"),
            "EBMS:0005" | "EBMS:0006" | "EBMS:0102" | "EBMS:0201" | "EBMS:0202" | "EBMS:0301" => true,
            _ => false,
        }
    }
    pub fn other(d: impl Into<String>) -> Self {
        Self::new("EBMS:0004", "Other", d)
    }
    pub fn mismatch(d: impl Into<String>) -> Self {
        Self::new("EBMS:0010", "ProcessingModeMismatch", d)
    }
    pub fn auth(d: impl Into<String>) -> Self {
        Self::new("EBMS:0101", "FailedAuthentication", d)
    }
    pub fn decrypt() -> Self {
        Self::new("EBMS:0102", "FailedDecryption", "the payload could not be decrypted")
    }
    pub fn policy(d: impl Into<String>) -> Self {
        Self::new("EBMS:0103", "PolicyNoncompliance", d)
    }
    pub fn decompress(d: impl Into<String>) -> Self {
        Self::new("EBMS:0303", "DecompressionFailure", d)
    }
    /// Peppol AS4 profile §4.4: the addressed participant is not served here.
    pub fn not_serviced() -> Self {
        Self::new("EBMS:0004", "Other", "PEPPOL:NOT_SERVICED")
    }
}

impl From<DsigError> for EbmsError {
    fn from(e: DsigError) -> Self {
        match e {
            DsigError::Structure(m) => EbmsError::policy(m),
            other => EbmsError::auth(other.to_string()),
        }
    }
}

impl From<crate::xml::XmlError> for EbmsError {
    fn from(e: crate::xml::XmlError) -> Self {
        EbmsError::invalid_header(e.0)
    }
}

/// The ebMS UserMessage header fields Peppol uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMessage {
    pub message_id: String,
    pub timestamp: String,
    pub conversation_id: String,
    pub from_party: String,
    pub to_party: String,
    /// Process identifier value and scheme.
    pub service: String,
    pub service_type: String,
    /// `scheme::value` of the document type.
    pub action: String,
    pub original_sender: Id,
    pub final_recipient: Id,
}

/// Limits for inbound messages.
#[derive(Clone, Copy)]
pub struct Limits<'a> {
    pub max_payload: usize,
    pub max_ratio: usize,
    /// Called once, before a payload is unpacked or read, with the size that it will have: returns once there is room
    /// for it.
    pub room: &'a dyn Fn(usize),
}

impl Default for Limits<'_> {
    fn default() -> Self {
        Limits { max_payload: 100 * 1024 * 1024, max_ratio: 1000, room: &|_| () }
    }
}

pub fn now() -> String {
    timestamp(time::OffsetDateTime::now_utc())
}

/// A UTC time as `MessageInfo/Timestamp` has it.
pub fn timestamp(t: time::OffsetDateTime) -> String {
    let f = time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");
    t.format(&f).expect("formatting a UTC timestamp")
}

/// The time that a `MessageInfo/Timestamp` names: an xsd:dateTime, in UTC (ebMS 3.0 §5.2.2.1) also where it does not say so.
/// None for anything else, or outside the years 0 to 9999: a sender's clock is no reason to refuse its message.
pub fn read_timestamp(s: &str) -> Option<time::OffsetDateTime> {
    let read = |s: &str| time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok();
    let t = read(s.trim()).or_else(|| read(&format!("{}Z", s.trim())))?;
    t.checked_to_offset(time::UtcOffset::UTC).filter(|t| t.year() >= 0)
}

pub fn new_id(domain: &str) -> String {
    format!("{}@{domain}", uuid::Uuid::new_v4())
}

fn envelope(security: &str, messaging: &str, body_id: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><S12:Envelope xmlns:S12=\"{S12}\" xmlns:eb=\"{EB}\" xmlns:wsse=\"{WSSE}\" xmlns:wsse11=\"{WSSE11}\" xmlns:wsu=\"{WSU}\" xmlns:ds=\"{DS}\" xmlns:xenc=\"{XENC}\" xmlns:xenc11=\"{XENC11}\" xmlns:ebbp=\"{EBBP}\"><S12:Header>{security}{messaging}</S12:Header><S12:Body wsu:Id=\"{body_id}\"/></S12:Envelope>"
    )
}

fn bst(id: &str, cert: &Cert) -> String {
    format!(
        "<wsse:BinarySecurityToken EncodingType=\"{BASE64_BINARY}\" ValueType=\"{X509V3}\" wsu:Id=\"{id}\">{}</wsse:BinarySecurityToken>",
        cert.base64()
    )
}

fn str_reference(uri: &str) -> String {
    format!(
        "<wsse:SecurityTokenReference><wsse:Reference URI=\"#{uri}\" ValueType=\"{X509V3}\"/></wsse:SecurityTokenReference>"
    )
}

/// Signs `parts` of an envelope: `security_open` holds the security header content written so far; the
/// signature over Body, Messaging and the attachments is appended. Returns the finished envelope.
fn sign_envelope(
    creds: &Credentials,
    security_inner: &str,
    messaging: &str,
    ids: (&str, &str, &str),
    attachments: &[(&str, [u8; 32])],
) -> String {
    let (body_id, messaging_id, sig_bst) = ids;
    let placeholder = "__SIGNATURE__";
    let unsigned = envelope(
        &format!("<wsse:Security S12:mustUnderstand=\"true\">{security_inner}{placeholder}</wsse:Security>"),
        messaging,
        body_id,
    );
    let doc = Document::parse(&unsigned.replacen(placeholder, "", 1)).expect("our own envelope parses");
    let mut refs = String::new();
    for id in [body_id, messaging_id] {
        let node = doc.by_id(id)[0];
        refs += &dsig::reference_xml(
            &RefKind::Element { id: id.into(), prefixes: vec![] },
            &dsig::element_digest(&doc, node, &[]),
        );
    }
    for (cid, digest) in attachments {
        refs += &dsig::reference_xml(&RefKind::Attachment { cid: (*cid).into() }, digest);
    }
    let signature = format!(
        "<ds:Signature Id=\"SIG-{}\">{}<ds:SignatureValue>AAAA</ds:SignatureValue><ds:KeyInfo>{}</ds:KeyInfo></ds:Signature>",
        uuid::Uuid::new_v4(),
        dsig::signed_info_xml(&refs, false),
        str_reference(sig_bst)
    );
    let with_sig = unsigned.replacen(placeholder, &signature, 1);
    let doc = Document::parse(&with_sig).expect("our own envelope parses");
    let sig_node = (0..doc.nodes.len()).find(|&i| doc.is(i, DS, "Signature")).expect("signature node");
    let parsed = dsig::parse(&doc, sig_node, Profile::As4).expect("our own signature parses");
    let value = dsig::sign(&dsig::signed_info_c14n(&doc, &parsed), &creds.key);
    with_sig.replacen(
        "<ds:SignatureValue>AAAA</ds:SignatureValue>",
        &format!("<ds:SignatureValue>{}</ds:SignatureValue>", dsig::b64(&value)),
        1,
    )
}

/// What the sender keeps to check the receipt: the digest of every reference it signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub message_id: String,
    pub content_type: String,
    pub body: Vec<u8>,
    pub digests: Vec<(String, Vec<u8>)>,
    /// Sent to a [`Partner`]: its answer may name its certificate like its messages do.
    pub to_partner: bool,
}

/// ` type="..."`, or nothing for "".
fn typed(kind: &str) -> String {
    if kind.is_empty() { String::new() } else { format!(" type=\"{}\"", esc_attr(kind)) }
}

/// Builds the signed and encrypted Peppol AS4 UserMessage carrying `sbd` to the AP that holds `receiver_cert`.
pub fn build_user_message(
    creds: &Credentials,
    receiver_cert: &Cert,
    m: &UserMessage,
    sbd: &[u8],
    domain: &str,
) -> Result<Sent, String> {
    build_user_message_in(&PEPPOL, creds, receiver_cert, m, sbd, domain)
}

/// [`build_user_message`] in another processing mode (`receiver_cert` is then the partner's).
pub fn build_user_message_in(
    pmode: &Pmode,
    creds: &Credentials,
    receiver_cert: &Cert,
    m: &UserMessage,
    sbd: &[u8],
    domain: &str,
) -> Result<Sent, String> {
    let (from, to) = match &pmode.partner {
        Some(p) => (p.own.clone(), p.party.clone()),
        None => (
            Id::new(PARTY_TYPE, &creds.cert.common_name().ok_or("our AP certificate has no CN")?),
            Id::new(PARTY_TYPE, &receiver_cert.common_name().ok_or("the receiver's AP certificate has no CN")?),
        ),
    };
    let (encrypt, compress) = pmode.partner.as_ref().map_or((true, true), |p| (p.encrypt, p.compress));
    let mime_type = pmode.partner.as_ref().and_then(|p| p.payload_type.as_deref()).unwrap_or("application/xml");
    let receiver_key = receiver_cert.public_key().map_err(|e| e.to_string())?;
    let (payload, payload_type) = if compress {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(sbd).map_err(|e| e.to_string())?;
        (gz.finish().map_err(|e| e.to_string())?, "application/gzip")
    } else {
        (sbd.to_vec(), mime_type)
    };
    let cid = pmode.partner.as_ref().and_then(|p| p.payload_id.clone()).unwrap_or_else(|| new_id(domain));
    let u = uuid::Uuid::new_v4();
    let (body_id, messaging_id, sig_bst, enc_bst, ek_id, ed_id) = (
        format!("id-body-{u}"),
        format!("id-messaging-{u}"),
        format!("X509-sig-{u}"),
        format!("X509-enc-{u}"),
        format!("EK-{u}"),
        format!("ED-{u}"),
    );

    let agreement = pmode
        .agreement
        .as_ref()
        .map(|(value, kind)| format!("<eb:AgreementRef{}>{}</eb:AgreementRef>", typed(kind), esc(value)))
        .unwrap_or_default();
    let messaging = format!(
        "<eb:Messaging S12:mustUnderstand=\"true\" wsu:Id=\"{messaging_id}\"><eb:UserMessage><eb:MessageInfo><eb:Timestamp>{}</eb:Timestamp><eb:MessageId>{}</eb:MessageId></eb:MessageInfo><eb:PartyInfo><eb:From><eb:PartyId{}>{}</eb:PartyId><eb:Role>{}</eb:Role></eb:From><eb:To><eb:PartyId{}>{}</eb:PartyId><eb:Role>{}</eb:Role></eb:To></eb:PartyInfo><eb:CollaborationInfo>{}<eb:Service{}>{}</eb:Service><eb:Action>{}</eb:Action><eb:ConversationId>{}</eb:ConversationId></eb:CollaborationInfo><eb:MessageProperties><eb:Property name=\"originalSender\"{}>{}</eb:Property><eb:Property name=\"finalRecipient\"{}>{}</eb:Property></eb:MessageProperties><eb:PayloadInfo><eb:PartInfo href=\"cid:{}\"><eb:PartProperties><eb:Property name=\"MimeType\">{}</eb:Property>{}</eb:PartProperties></eb:PartInfo></eb:PayloadInfo></eb:UserMessage></eb:Messaging>",
        esc(&m.timestamp),
        esc(&m.message_id),
        typed(&from.scheme),
        esc(&from.value),
        esc(&pmode.initiator_role),
        typed(&to.scheme),
        esc(&to.value),
        esc(&pmode.responder_role),
        agreement,
        typed(&m.service_type),
        esc(&m.service),
        esc(&m.action),
        esc(&m.conversation_id),
        typed(&m.original_sender.scheme),
        esc(&m.original_sender.value),
        typed(&m.final_recipient.scheme),
        esc(&m.final_recipient.value),
        esc_attr(&cid),
        esc(mime_type),
        if compress { "<eb:Property name=\"CompressionType\">application/gzip</eb:Property>" } else { "" },
    );

    let mut security_inner = bst(&sig_bst, &creds.cert);
    let attachment = if encrypt {
        let key = xenc::new_key();
        security_inner += &encryption(
            (&enc_bst, &ek_id, &ed_id),
            receiver_cert,
            &xenc::wrap_key(&key, &receiver_key),
            &cid,
            payload_type,
        );
        Part {
            content_type: "application/octet-stream".into(),
            content_id: Some(cid.clone()),
            body: xenc::encrypt_content(&key, &payload),
        }
    } else {
        Part { content_type: payload_type.into(), content_id: Some(cid.clone()), body: payload.clone() }
    };
    let signed = if compress { dsig::sha256(&payload) } else { signed_digest(mime_type, &payload)? };
    // Of a large one there are two copies more below.
    drop(payload);
    let soap =
        sign_envelope(creds, &security_inner, &messaging, (&body_id, &messaging_id, &sig_bst), &[(&cid, signed)]);
    let digests = signed_digests(&soap)?;
    let (content_type, body) =
        mime::build(&[Part { content_type: SOAP_CT.into(), content_id: None, body: soap.into_bytes() }, attachment]);
    let to_partner = pmode.partner.is_some();
    Ok(Sent { message_id: m.message_id.clone(), content_type, body, digests, to_partner })
}

/// The security header's part about the one encrypted attachment: the receiver's token, the wrapped key and what it
/// encrypts. `ids`: of the token, the EncryptedKey and the EncryptedData.
fn encryption(ids: (&str, &str, &str), receiver: &Cert, wrapped: &[u8], cid: &str, mime_type: &str) -> String {
    let (enc_bst, ek_id, ed_id) = ids;
    format!(
        "{}<xenc:EncryptedKey Id=\"{ek_id}\"><xenc:EncryptionMethod Algorithm=\"{}\"><ds:DigestMethod Algorithm=\"{}\"/><xenc11:MGF Algorithm=\"{}\"/></xenc:EncryptionMethod><ds:KeyInfo>{}</ds:KeyInfo><xenc:CipherData><xenc:CipherValue>{}</xenc:CipherValue></xenc:CipherData><xenc:ReferenceList><xenc:DataReference URI=\"#{ed_id}\"/></xenc:ReferenceList></xenc:EncryptedKey><xenc:EncryptedData Id=\"{ed_id}\" MimeType=\"{mime_type}\" Type=\"{}\"><xenc:EncryptionMethod Algorithm=\"{}\"/><ds:KeyInfo><wsse:SecurityTokenReference wsse11:TokenType=\"{ENCRYPTED_KEY_TOKEN}\"><wsse:Reference URI=\"#{ek_id}\"/></wsse:SecurityTokenReference></ds:KeyInfo><xenc:CipherData><xenc:CipherReference URI=\"cid:{}\"><xenc:Transforms><ds:Transform Algorithm=\"{}\"/></xenc:Transforms></xenc:CipherReference></xenc:CipherData></xenc:EncryptedData>",
        bst(enc_bst, receiver),
        xenc::RSA_OAEP,
        dsig::SHA256,
        xenc::MGF1_SHA256,
        str_reference(enc_bst),
        dsig::b64(wrapped),
        xenc::ATTACHMENT_CONTENT_ONLY,
        xenc::AES128_GCM,
        esc_attr(cid),
        xenc::ATTACHMENT_CIPHERTEXT,
    )
}

fn signed_digests(soap: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    let doc = Document::parse(soap).map_err(|e| e.to_string())?;
    let sig = (0..doc.nodes.len()).find(|&i| doc.is(i, DS, "Signature")).ok_or("no signature")?;
    let parsed = dsig::parse(&doc, sig, Profile::As4).map_err(|e| e.to_string())?;
    Ok(parsed
        .references
        .iter()
        .map(|r| (doc.attr(r.node, None, "URI").unwrap_or("").to_string(), r.digest.clone()))
        .collect())
}

/// A verified, decrypted inbound UserMessage.
#[derive(Debug)]
pub struct Inbound {
    pub meta: UserMessage,
    pub sbd: Vec<u8>,
    pub sender_cert: Cert,
    /// Canonical copies of the signed `ds:Reference` elements, for the receipt's non-repudiation information.
    pub signed_references: Vec<String>,
}

/// The pieces of a SOAP envelope every inbound message has.
struct Envelope {
    doc: Document,
    body: NodeId,
    /// Absent only in an unsigned answer (an ebMS error from a peer that does not sign errors).
    security: Option<NodeId>,
    messaging: NodeId,
}

impl Envelope {
    fn security(&self) -> Result<NodeId, EbmsError> {
        self.security.ok_or_else(|| EbmsError::policy("no wsse:Security header"))
    }
}

fn envelope_parts(soap: &str) -> Result<Envelope, EbmsError> {
    let doc = Document::parse_limited(soap, MAX_ENVELOPE_NODES)?;
    if !doc.is(doc.root, S12, "Envelope") {
        return Err(EbmsError::invalid_header("not a SOAP 1.2 envelope"));
    }
    let kids: Vec<NodeId> = doc.children(doc.root).collect();
    if kids.len() != 2 || !doc.is(kids[0], S12, "Header") || !doc.is(kids[1], S12, "Body") {
        return Err(EbmsError::invalid_header("the envelope must hold a Header and a Body"));
    }
    let (header, body) = (kids[0], kids[1]);
    let mut security = None;
    let mut messaging = None;
    for h in doc.children(header) {
        if doc.is(h, WSSE, "Security") {
            if security.replace(h).is_some() {
                return Err(EbmsError::policy("more than one wsse:Security header"));
            }
        } else if doc.is(h, EB, "Messaging") {
            if messaging.replace(h).is_some() {
                return Err(EbmsError::invalid_header("more than one eb:Messaging header"));
            }
        } else if matches!(doc.attr(h, Some(S12), "mustUnderstand"), Some("true" | "1")) {
            return Err(EbmsError::invalid_header(format!("header {} is not understood", doc.el(h).local)));
        }
    }
    let messaging = messaging.ok_or_else(|| EbmsError::invalid_header("no eb:Messaging header"))?;
    Ok(Envelope { doc, body, security, messaging })
}

/// The element a `#id` names, which must be unique in the document.
fn by_unique_id(doc: &Document, uri: &str) -> Result<NodeId, EbmsError> {
    let id = uri.strip_prefix('#').ok_or_else(|| EbmsError::policy("local reference expected"))?;
    match doc.by_id(id).as_slice() {
        [one] => Ok(*one),
        [] => Err(EbmsError::policy(format!("reference #{id} not found"))),
        _ => Err(EbmsError::policy(format!("id {id} is not unique"))),
    }
}

/// The certificate a `ds:KeyInfo` points at: a SecurityTokenReference to a BinarySecurityToken inside
/// `security` (the only form the Peppol profile allows).
fn bst_cert(doc: &Document, security: NodeId, key_info: NodeId) -> Result<Cert, EbmsError> {
    let str_ = doc.one_child(key_info, WSSE, "SecurityTokenReference")?;
    let r = doc.one_child(str_, WSSE, "Reference")?;
    let uri = doc.attr(r, None, "URI").ok_or_else(|| EbmsError::policy("token reference without URI"))?;
    let token = by_unique_id(doc, uri)?;
    if !doc.is(token, WSSE, "BinarySecurityToken") || doc.parent(token) != Some(security) {
        return Err(EbmsError::policy("token reference must point at a BinarySecurityToken in this header"));
    }
    if doc.attr(token, None, "ValueType") != Some(X509V3) {
        return Err(EbmsError::policy("BinarySecurityToken must be an X509v3 token"));
    }
    Cert::from_base64(&doc.leaf_text(token)?).map_err(|e| EbmsError::policy(e.to_string()))
}

/// Whether a `ds:KeyInfo` names the certificate `known`: by a BinarySecurityToken that carries it, by its subject key
/// identifier, or by its issuer and serial number (the three forms of the eDelivery common profile).
fn names(doc: &Document, security: NodeId, key_info: NodeId, known: &Cert) -> Result<bool, EbmsError> {
    let str_ = doc.one_child(key_info, WSSE, "SecurityTokenReference")?;
    if let Some(id) = doc.child(str_, WSSE, "KeyIdentifier") {
        if doc.attr(id, None, "ValueType") != Some(X509_SKI) {
            return Err(EbmsError::policy("a KeyIdentifier must be an X.509 subject key identifier"));
        }
        return Ok(dsig::unb64(&doc.leaf_text(id)?)? == known.subject_key_id());
    }
    if let Some(x509) = doc.child(str_, DS, "X509Data") {
        let named = doc.one_child(x509, DS, "X509IssuerSerial")?;
        // The issuer's name is not compared (its text form varies): this only picks a key we already have, and what
        // it signed or encrypted is then checked with that key.
        return Ok(doc.leaf_text(doc.one_child(named, DS, "X509SerialNumber")?)? == known.serial_decimal());
    }
    Ok(bst_cert(doc, security, key_info)? == *known)
}

fn signature_node(doc: &Document, security: NodeId) -> Result<NodeId, EbmsError> {
    let mut sigs = doc.children_named(security, DS, "Signature");
    match (sigs.next(), sigs.next()) {
        (Some(s), None) => Ok(s),
        (None, _) => Err(EbmsError::policy("the message is not signed")),
        _ => Err(EbmsError::policy("more than one signature")),
    }
}

/// Who signed the envelope: the signer's certificate (`partner`, when it is a configured one) must be trusted and
/// its signature over SignedInfo valid. Cheap (SignedInfo is small) and done before anything else is digested or
/// decrypted.
fn authenticate(
    env: &Envelope,
    partner: Option<&Cert>,
    trust: &dyn Fn(&Cert) -> Result<(), String>,
) -> Result<(Cert, dsig::ParsedSignature), EbmsError> {
    let doc = &env.doc;
    let security = env.security()?;
    let sig_node = signature_node(doc, security)?;
    let sig = dsig::parse(doc, sig_node, Profile::As4)?;
    let key_info = sig.key_info.ok_or_else(|| EbmsError::policy("signature without KeyInfo"))?;
    let cert = match partner {
        None => bst_cert(doc, security, key_info)?,
        Some(p) if names(doc, security, key_info, p)? => p.clone(),
        Some(_) => return Err(EbmsError::auth("signed with another certificate than the partner's")),
    };
    trust(&cert).map_err(EbmsError::auth)?;
    dsig::verify_value(doc, &sig, &cert.public_key().map_err(|e| EbmsError::auth(e.to_string()))?)?;
    Ok((cert, sig))
}

/// The signed elements must be exactly the Body and the eb:Messaging header, each once, at their fixed
/// positions, with matching digests.
fn check_signed_elements(env: &Envelope, sig: &dsig::ParsedSignature) -> Result<(), EbmsError> {
    let doc = &env.doc;
    let (mut body_seen, mut messaging_seen) = (false, false);
    for r in &sig.references {
        match &r.kind {
            RefKind::Element { id, prefixes } => {
                let node = by_unique_id(doc, &format!("#{id}"))?;
                // The signed element must be the one we will process, where we will look for it.
                let seen = if node == env.body {
                    &mut body_seen
                } else if node == env.messaging {
                    &mut messaging_seen
                } else {
                    return Err(EbmsError::policy("a signed element is neither the Body nor eb:Messaging"));
                };
                if std::mem::replace(seen, true) {
                    return Err(EbmsError::policy("an element is signed twice"));
                }
                dsig::check_digest(&r.digest, &dsig::element_digest(doc, node, prefixes), id)?;
            }
            RefKind::Attachment { .. } => {}
            RefKind::Enveloped => return Err(EbmsError::policy("unexpected enveloped reference")),
        }
    }
    if !body_seen || !messaging_seen {
        return Err(EbmsError::policy("the signature must cover the Body, eb:Messaging and every attachment"));
    }
    Ok(())
}

/// The digest of what the signature of an uncompressed payload covers: of XML the canonical form (SwA profile 1.1 §5.4.2).
/// shortcut: other text/* as it is, normalise its line ends when a partner sends any.
fn signed_digest(media_type: &str, payload: &[u8]) -> Result<[u8; 32], String> {
    if !is_xml(media_type) {
        return Ok(dsig::sha256(payload));
    }
    let doc = std::str::from_utf8(payload).map_err(|e| e.to_string())?;
    let doc = Document::parse(doc).map_err(|e| e.0)?;
    // An invoice whose namespaces are declared once at its root grows about five times.
    let max = 16 * payload.len() + (1 << 20);
    crate::c14n::digest(&doc, crate::c14n::Mode::Exclusive(&[]), max)
        .ok_or_else(|| "the payload's canonical form is too long".into())
}

fn is_xml(media_type: &str) -> bool {
    let t = mime::media_type(media_type);
    matches!(t.as_str(), "text/xml" | "application/xml") || t.ends_with("+xml")
}

/// Every attachment (decrypted) must be signed exactly once, with a matching digest; `xml` is the one signed in its
/// canonical form. Returns the canonical signed `ds:Reference` elements for the receipt.
fn check_signed_attachments(
    env: &Envelope,
    sig: &dsig::ParsedSignature,
    attachments: &HashMap<String, Vec<u8>>,
    xml: Option<&str>,
) -> Result<Vec<String>, EbmsError> {
    let mut cids: Vec<&str> = Vec::new();
    for r in &sig.references {
        if let RefKind::Attachment { cid } = &r.kind {
            let bytes = attachments
                .get(cid.as_str())
                .ok_or_else(|| EbmsError::policy(format!("signed attachment {cid} is missing")))?;
            if cids.contains(&cid.as_str()) {
                return Err(EbmsError::policy("an attachment is signed twice"));
            }
            cids.push(cid);
            let signed = match xml {
                Some(x) if x == cid => signed_digest("application/xml", bytes).map_err(EbmsError::policy)?,
                _ => dsig::sha256(bytes),
            };
            dsig::check_digest(&r.digest, &signed, cid)?;
        }
    }
    if cids.len() != attachments.len() {
        return Err(EbmsError::policy("the signature must cover the Body, eb:Messaging and every attachment"));
    }
    Ok(sig
        .references
        .iter()
        .map(|r| crate::c14n::canonicalize(&env.doc, r.node, crate::c14n::Mode::Exclusive(&[]), None))
        .collect())
}

/// The whole signature check of a signal message (no attachments).
fn verify_envelope(
    env: &Envelope,
    attachments: &HashMap<String, Vec<u8>>,
    partner: Option<&Cert>,
    trust: &dyn Fn(&Cert) -> Result<(), String>,
) -> Result<(Cert, Vec<String>), EbmsError> {
    let (cert, sig) = authenticate(env, partner, trust)?;
    check_signed_elements(env, &sig)?;
    Ok((cert, check_signed_attachments(env, &sig, attachments, None)?))
}

/// Decrypts every attachment the EncryptedKey's ReferenceList names, in place. Returns the MimeType each
/// EncryptedData declared. `from_partner`: our certificate may be named in any of the forms of [`names`].
fn decrypt(
    env: &Envelope,
    creds: &Credentials,
    from_partner: bool,
    attachments: &mut HashMap<String, Vec<u8>>,
) -> Result<HashMap<String, String>, EbmsError> {
    let doc = &env.doc;
    let security = env.security()?;
    let mut keys = doc.children_named(security, XENC, "EncryptedKey");
    let ek = match (keys.next(), keys.next()) {
        (Some(k), None) => k,
        (None, _) => return Err(EbmsError::policy("the payload must be encrypted")),
        _ => return Err(EbmsError::policy("more than one EncryptedKey")),
    };
    let em = doc.one_child(ek, XENC, "EncryptionMethod")?;
    let dm = doc.one_child(em, DS, "DigestMethod")?;
    let mgf = doc.one_child(em, XENC11, "MGF")?;
    if doc.attr(em, None, "Algorithm") != Some(xenc::RSA_OAEP)
        || doc.attr(dm, None, "Algorithm") != Some(dsig::SHA256)
        || doc.attr(mgf, None, "Algorithm") != Some(xenc::MGF1_SHA256)
        || doc.children(em).count() != 2
    {
        return Err(EbmsError::policy("key transport must be RSA-OAEP with SHA-256 and MGF1-SHA-256"));
    }
    // The key must be for us: a token reference to our own certificate.
    let ki = doc.one_child(ek, DS, "KeyInfo")?;
    let ours =
        if from_partner { names(doc, security, ki, &creds.cert)? } else { bst_cert(doc, security, ki)? == creds.cert };
    if !ours {
        return Err(EbmsError::decrypt());
    }
    let wrapped =
        dsig::unb64(&doc.leaf_text(doc.one_child(doc.one_child(ek, XENC, "CipherData")?, XENC, "CipherValue")?)?)?;
    // Every structural check before the private-key operation, so its outcome is the last thing that can fail.
    let list = doc.one_child(ek, XENC, "ReferenceList")?;
    let mut targets = Vec::new();
    let all_data: Vec<NodeId> = doc.children_named(security, XENC, "EncryptedData").collect();
    let refs: Vec<NodeId> = doc.children_named(list, XENC, "DataReference").collect();
    // A Peppol message has exactly one payload, so exactly one encrypted attachment.
    if refs.len() != 1 || all_data.len() != 1 {
        return Err(EbmsError::policy("exactly one EncryptedData, listed by the EncryptedKey, is expected"));
    }
    for dr in refs {
        let ed = by_unique_id(doc, doc.attr(dr, None, "URI").unwrap_or(""))?;
        if !all_data.contains(&ed) {
            return Err(EbmsError::policy("DataReference must point at an EncryptedData in this header"));
        }
        if doc.attr(ed, None, "Type") != Some(xenc::ATTACHMENT_CONTENT_ONLY) {
            return Err(EbmsError::policy("only attachment content encryption is allowed"));
        }
        if doc.attr(doc.one_child(ed, XENC, "EncryptionMethod")?, None, "Algorithm") != Some(xenc::AES128_GCM) {
            return Err(EbmsError::policy("content encryption must be AES-128-GCM"));
        }
        let cr = doc.one_child(doc.one_child(ed, XENC, "CipherData")?, XENC, "CipherReference")?;
        let cid = doc
            .attr(cr, None, "URI")
            .and_then(|u| u.strip_prefix("cid:"))
            .ok_or_else(|| EbmsError::policy("CipherReference must name an attachment"))?;
        let transforms = doc.one_child(cr, XENC, "Transforms")?;
        let t: Vec<NodeId> = doc.children(transforms).collect();
        if t.len() != 1
            || !doc.is(t[0], DS, "Transform")
            || doc.attr(t[0], None, "Algorithm") != Some(xenc::ATTACHMENT_CIPHERTEXT)
        {
            return Err(EbmsError::policy("CipherReference needs exactly the attachment ciphertext transform"));
        }
        if !attachments.contains_key(cid) {
            return Err(EbmsError::policy(format!("encrypted attachment {cid} is missing")));
        }
        targets.push((cid, ed));
    }
    let key = xenc::unwrap_key(&wrapped, &creds.key).map_err(|_| EbmsError::decrypt())?;
    let mut types = HashMap::new();
    for (cid, ed) in targets {
        let data = attachments.get_mut(cid).expect("checked above");
        *data = xenc::decrypt_content(&key, data).map_err(|_| EbmsError::decrypt())?;
        types.insert(cid.to_string(), doc.attr(ed, None, "MimeType").unwrap_or("application/octet-stream").to_string());
    }
    Ok(types)
}

fn eb_text(doc: &Document, parent: NodeId, local: &str) -> Result<String, EbmsError> {
    Ok(doc.leaf_text(doc.one_child(parent, EB, local)?)?)
}

fn party(doc: &Document, party_info: NodeId, side: &str, kind: &str, role: &str) -> Result<String, EbmsError> {
    let p = doc.one_child(party_info, EB, side)?;
    let id = doc.one_child(p, EB, "PartyId")?;
    if doc.attr(id, None, "type").unwrap_or("") != kind {
        return Err(EbmsError::mismatch(format!("{side} PartyId type must be {kind}")));
    }
    if eb_text(doc, p, "Role")? != role {
        return Err(EbmsError::mismatch(format!("{side} Role must be {role}")));
    }
    Ok(doc.leaf_text(id)?)
}

/// Payload parts listed in PayloadInfo: Content-ID and part properties.
type Parts = Vec<(String, HashMap<String, String>)>;

/// Reads the signed eb:UserMessage.
fn user_message(doc: &Document, messaging: NodeId, pmode: &Pmode) -> Result<(UserMessage, Parts), EbmsError> {
    let partner = pmode.partner.as_ref();
    let kids: Vec<NodeId> = doc.children(messaging).collect();
    if kids.len() != 1 || !doc.is(kids[0], EB, "UserMessage") {
        return Err(EbmsError::invalid_header("eb:Messaging must hold exactly one UserMessage"));
    }
    let um = kids[0];
    if let Some(mpc) = doc.attr(um, None, "mpc")
        && mpc != DEFAULT_MPC
    {
        return Err(EbmsError::mismatch("only the default MPC is used"));
    }
    let mi = doc.one_child(um, EB, "MessageInfo")?;
    if doc.child(mi, EB, "RefToMessageId").is_some() {
        return Err(EbmsError::mismatch("RefToMessageId is not used for one-way user messages"));
    }
    let pi = doc.one_child(um, EB, "PartyInfo")?;
    let ci = doc.one_child(um, EB, "CollaborationInfo")?;
    match &pmode.agreement {
        Some((value, kind)) => {
            let agreement = doc.one_child(ci, EB, "AgreementRef")?;
            // Peppol defines no type for its agreement and never looked at one.
            let other_type = partner.is_some() && doc.attr(agreement, None, "type").unwrap_or("") != kind;
            if doc.leaf_text(agreement)? != *value || other_type {
                return Err(EbmsError::mismatch(format!("AgreementRef must be {value}")));
            }
        }
        None if doc.child(ci, EB, "AgreementRef").is_some() => {
            return Err(EbmsError::mismatch("no AgreementRef was agreed on"));
        }
        None => {}
    }
    let service = doc.one_child(ci, EB, "Service")?;
    let mut props = HashMap::new();
    if let Some(mp) = doc.child(um, EB, "MessageProperties") {
        for p in doc.children_named(mp, EB, "Property") {
            let name = doc.attr(p, None, "name").unwrap_or("").to_string();
            let value = Id::new(doc.attr(p, None, "type").unwrap_or(""), &doc.leaf_text(p)?);
            if props.insert(name.clone(), value).is_some() {
                return Err(EbmsError::invalid_header(format!("message property {name} given twice")));
            }
        }
    }
    let prop = |n: &str| {
        props.get(n).cloned().ok_or_else(|| EbmsError::invalid_header(format!("message property {n} is required")))
    };
    if partner.is_none() && props.contains_key("trackingIdentifier") {
        return Err(EbmsError::mismatch("trackingIdentifier must not be used in Peppol"));
    }
    let (from_type, to_type) = partner.map_or((PARTY_TYPE, PARTY_TYPE), |p| (&p.party.scheme, &p.own.scheme));
    let meta = UserMessage {
        message_id: eb_text(doc, mi, "MessageId")?,
        timestamp: eb_text(doc, mi, "Timestamp")?,
        conversation_id: eb_text(doc, ci, "ConversationId")?,
        from_party: party(doc, pi, "From", from_type, &pmode.initiator_role)?,
        to_party: party(doc, pi, "To", to_type, &pmode.responder_role)?,
        service: doc.leaf_text(service)?,
        service_type: doc.attr(service, None, "type").unwrap_or("").to_string(),
        action: eb_text(doc, ci, "Action")?,
        original_sender: prop("originalSender")?,
        final_recipient: prop("finalRecipient")?,
    };
    let mut parts = Vec::new();
    if let Some(pl) = doc.child(um, EB, "PayloadInfo") {
        for p in doc.children_named(pl, EB, "PartInfo") {
            let href = doc.attr(p, None, "href").unwrap_or("");
            let cid = href
                .strip_prefix("cid:")
                .ok_or_else(|| EbmsError::invalid_header("payloads must be MIME attachments (cid:)"))?;
            let mut pp = HashMap::new();
            if let Some(props) = doc.child(p, EB, "PartProperties") {
                for prop in doc.children_named(props, EB, "Property") {
                    pp.insert(doc.attr(prop, None, "name").unwrap_or("").to_string(), doc.leaf_text(prop)?);
                }
            }
            parts.push((cid.to_string(), pp));
        }
    }
    Ok((meta, parts))
}

fn gunzip(data: &[u8], limits: Limits) -> Result<Vec<u8>, EbmsError> {
    let cap = limits.max_payload.min(data.len().saturating_mul(limits.max_ratio)).max(1024);
    // How long it is stands at its end (RFC 1952, ISIZE); the decoder compares that too, once it is through.
    let stated = data.last_chunk().map_or(0, |size| u32::from_le_bytes(*size) as usize);
    let beyond = |what: &str| EbmsError::decompress(format!("the payload expands beyond the {what} size"));
    if stated > cap {
        return Err(beyond("allowed"));
    }
    (limits.room)(stated);
    let mut out = Vec::with_capacity(stated);
    flate2::read::GzDecoder::new(data)
        .take(stated as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| EbmsError::decompress(e.to_string()))?;
    if out.len() > stated {
        return Err(beyond("stated"));
    }
    Ok(out)
}

fn soap_parts(content_type: &str, body: &[u8]) -> Result<(String, HashMap<String, Vec<u8>>), EbmsError> {
    match mime::media_type(content_type).as_str() {
        "multipart/related" => {
            let parts = mime::parse(content_type, body, 16).map_err(|e| EbmsError::mime(e.0))?;
            let mut it = parts.into_iter();
            let root = it.next().expect("parse returns at least one part");
            if mime::media_type(&root.content_type) != "application/soap+xml" {
                return Err(EbmsError::invalid_header("the first MIME part must be the SOAP envelope"));
            }
            if root.body.len() > MAX_ENVELOPE {
                return Err(EbmsError::invalid_header("the SOAP envelope is too large"));
            }
            let soap =
                String::from_utf8(root.body).map_err(|_| EbmsError::invalid_header("the envelope is not UTF-8"))?;
            let mut attachments = HashMap::new();
            for p in it {
                let cid = p.content_id.ok_or_else(|| EbmsError::invalid_header("attachment without Content-ID"))?;
                if attachments.insert(cid, p.body).is_some() {
                    return Err(EbmsError::invalid_header("duplicate Content-ID"));
                }
            }
            Ok((soap, attachments))
        }
        "application/soap+xml" if body.len() > MAX_ENVELOPE => {
            Err(EbmsError::invalid_header("the SOAP envelope is too large"))
        }
        "application/soap+xml" => Ok((
            String::from_utf8(body.to_vec()).map_err(|_| EbmsError::invalid_header("the envelope is not UTF-8"))?,
            HashMap::new(),
        )),
        other => Err(EbmsError::invalid_header(format!("unexpected content type {other}"))),
    }
}

/// The SOAP message in an HTTP body: the body itself, or the first part of a MIME message. What [`read_response`]
/// reads.
pub fn soap(content_type: &str, body: &[u8]) -> Option<String> {
    soap_parts(content_type, body).ok().map(|(soap, _)| soap)
}

/// Why an inbound message was refused. `authenticated` is false while the sender is not known to hold the
/// signing key of a trusted access point: such refusals are answered unsigned (a stranger gets no RSA work).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub ref_to: Option<String>,
    pub error: EbmsError,
    pub authenticated: bool,
}

/// The message id, for addressing an error: read before verification only for that purpose.
fn claimed_id(env: &Envelope) -> Option<String> {
    let doc = &env.doc;
    let um = doc.child(env.messaging, EB, "UserMessage")?;
    let mi = doc.child(um, EB, "MessageInfo")?;
    Some(doc.text(doc.child(mi, EB, "MessageId")?).trim().to_string())
}

/// Whom a message says it is from (`From/PartyId`), nothing verified: only to choose the partner whose certificate
/// and agreement [`receive_in`] then holds it to.
pub fn claimed_sender(content_type: &str, body: &[u8]) -> Result<Id, Refusal> {
    let refuse = |error: EbmsError| Refusal { ref_to: None, error, authenticated: false };
    let (soap, _) = soap_parts(content_type, body).map_err(refuse)?;
    let env = envelope_parts(&soap).map_err(refuse)?;
    let doc = &env.doc;
    let from = || {
        let um = doc.one_child(env.messaging, EB, "UserMessage")?;
        let from = doc.one_child(doc.one_child(um, EB, "PartyInfo")?, EB, "From")?;
        let id = doc.one_child(from, EB, "PartyId")?;
        Ok(Id::new(doc.attr(id, None, "type").unwrap_or(""), &doc.leaf_text(id)?))
    };
    from().map_err(|e: crate::xml::XmlError| Refusal {
        ref_to: claimed_id(&env),
        error: e.into(),
        authenticated: false,
    })
}

/// Whether a message names `cert` as the certificate that it is encrypted to, nothing verified: only to choose which of
/// our keys [`receive_in`] is given while the access point's certificate is being renewed.
pub fn encrypted_to(content_type: &str, body: &[u8], cert: &Cert) -> bool {
    let named = || {
        let env = envelope_parts(&soap_parts(content_type, body).ok()?.0).ok()?;
        let key = env.doc.child(env.security?, XENC, "EncryptedKey")?;
        names(&env.doc, env.security?, env.doc.child(key, DS, "KeyInfo")?, cert).ok()
    };
    named().unwrap_or(false)
}

/// Verifies, decrypts and unpacks an inbound Peppol AS4 UserMessage. Order: the signer's certificate (`trust`: Peppol
/// PKI chain and revocation), its signature over SignedInfo, the signed Body and eb:Messaging and the party ids;
/// only then is anything decrypted, decompressed or digested at length.
pub fn receive(
    content_type: &str,
    body: &[u8],
    creds: &Credentials,
    trust: &dyn Fn(&Cert) -> Result<(), String>,
    limits: Limits,
) -> Result<Inbound, Refusal> {
    receive_in(&PEPPOL, content_type, body, creds, trust, limits)
}

/// [`receive`] in another processing mode: the signer must be the partner's pinned certificate (`trust` may still
/// refuse it, say because it expired).
pub fn receive_in(
    pmode: &Pmode,
    content_type: &str,
    body: &[u8],
    creds: &Credentials,
    trust: &dyn Fn(&Cert) -> Result<(), String>,
    limits: Limits,
) -> Result<Inbound, Refusal> {
    let partner = pmode.partner.as_ref();
    let refuse = |ref_to: Option<String>, authenticated: bool| {
        move |error: EbmsError| Refusal { ref_to: ref_to.clone(), error, authenticated }
    };
    let (soap, mut attachments) = soap_parts(content_type, body).map_err(refuse(None, false))?;
    let env = envelope_parts(&soap).map_err(refuse(None, false))?;
    let security = env.security().map_err(refuse(None, false))?;
    let doc = &env.doc;
    let message_id = claimed_id(&env);
    let fail = refuse(message_id.clone(), false);
    for c in doc.children(security) {
        let e = doc.el(c);
        let ok = matches!(
            (e.ns.as_deref(), e.local.as_str()),
            (Some(WSSE), "BinarySecurityToken")
                | (Some(XENC), "EncryptedKey" | "EncryptedData")
                | (Some(DS), "Signature")
        );
        if !ok {
            return Err(fail(EbmsError::policy(format!("unexpected {} in the security header", e.local))));
        }
    }
    // Who is talking: nothing below runs for a sender without a trusted key that signed this envelope.
    let (sender_cert, sig) = authenticate(&env, partner.map(|p| &p.cert), trust).map_err(&fail)?;
    check_signed_elements(&env, &sig).map_err(&fail)?;
    // A partner's pinned key has signed the header: its operator may read what does not match the agreement.
    let fail = refuse(message_id.clone(), partner.is_some());
    let (meta, parts) = user_message(doc, env.messaging, pmode).map_err(&fail)?;
    let (from, to, whose) = match partner {
        Some(p) => (Some(p.party.value.clone()), Some(p.own.value.clone()), "the partner's"),
        None => (sender_cert.common_name(), creds.cert.common_name(), "the signing certificate's CN"),
    };
    if Some(&meta.from_party) != from.as_ref() {
        return Err(fail(EbmsError::auth(format!("From/PartyId is not {whose}"))));
    }
    let fail = refuse(message_id.clone(), true);
    if Some(&meta.to_party) != to.as_ref() {
        return Err(fail(EbmsError::mismatch("To/PartyId is not this access point")));
    }
    if doc.children(env.body).next().is_some() || !doc.text(env.body).trim().is_empty() {
        return Err(fail(EbmsError::mismatch("the SOAP Body must be empty; payloads travel as attachments")));
    }
    if partner.is_some() && parts.len() != 1 {
        // A receipt is evidence that we have all of the message, and a second payload has no place to go.
        return Err(fail(EbmsError::mismatch(format!(
            "exactly one payload, the business document, is accepted; the message has {}",
            parts.len()
        ))));
    }
    let must_be_encrypted = partner.is_none_or(|p| p.encrypt);
    let mime_types = if must_be_encrypted || doc.child(security, XENC, "EncryptedKey").is_some() {
        decrypt(&env, creds, partner.is_some(), &mut attachments).map_err(&fail)?
    } else {
        HashMap::new()
    };
    // The property is a recommendation; what was encrypted has its type there too.
    let media_type =
        |cid: &str, props: &HashMap<String, String>| props.get("MimeType").or(mime_types.get(cid)).cloned();
    let xml = parts.iter().find(|(cid, props)| {
        partner.is_some()
            && !props.contains_key("CompressionType")
            && media_type(cid, props).is_some_and(|t| is_xml(&t))
    });
    if let Some(data) = xml.and_then(|(cid, _)| attachments.get(cid)) {
        if data.len() > limits.max_payload {
            return Err(fail(EbmsError::policy("payload too large")));
        }
        // It is parsed whole to check its signature.
        (limits.room)(PARSED * data.len());
    }
    let signed_references =
        check_signed_attachments(&env, &sig, &attachments, xml.map(|(cid, _)| cid.as_str())).map_err(&fail)?;
    let [(cid, props)] = parts.as_slice() else {
        return Err(fail(EbmsError::mismatch("a Peppol message carries exactly one payload")));
    };
    if attachments.len() != 1 {
        return Err(fail(EbmsError::mismatch("exactly one attachment is expected")));
    }
    let data =
        attachments.remove(cid).ok_or_else(|| fail(EbmsError::invalid_header(format!("payload {cid} is missing"))))?;
    let sbd = match props.get("CompressionType").map(String::as_str) {
        Some("application/gzip") => gunzip(&data, limits).map_err(&fail)?,
        None if mime_types.get(cid).map(String::as_str) != Some("application/gzip") => {
            if data.len() > limits.max_payload {
                return Err(fail(EbmsError::policy("payload too large")));
            }
            if xml.is_none() {
                (limits.room)(data.len());
            }
            data
        }
        _ => return Err(fail(EbmsError::decompress("unsupported CompressionType"))),
    };
    Ok(Inbound { meta, sbd, sender_cert, signed_references })
}

/// The signed receipt answering `inbound` (AS4 profile §3.1, reception awareness with non-repudiation).
pub fn build_receipt(creds: &Credentials, ref_to: &str, signed_references: &[String], domain: &str) -> String {
    let u = uuid::Uuid::new_v4();
    let (body_id, messaging_id, sig_bst) =
        (format!("id-body-{u}"), format!("id-messaging-{u}"), format!("X509-sig-{u}"));
    let nri: String = signed_references
        .iter()
        .map(|r| format!("<ebbp:MessagePartNRInformation>{r}</ebbp:MessagePartNRInformation>"))
        .collect();
    let messaging = format!(
        "<eb:Messaging S12:mustUnderstand=\"true\" wsu:Id=\"{messaging_id}\"><eb:SignalMessage><eb:MessageInfo><eb:Timestamp>{}</eb:Timestamp><eb:MessageId>{}</eb:MessageId><eb:RefToMessageId>{}</eb:RefToMessageId></eb:MessageInfo><eb:Receipt><ebbp:NonRepudiationInformation>{nri}</ebbp:NonRepudiationInformation></eb:Receipt></eb:SignalMessage></eb:Messaging>",
        now(),
        esc(&new_id(domain)),
        esc(ref_to)
    );
    sign_envelope(creds, &bst(&sig_bst, &creds.cert), &messaging, (&body_id, &messaging_id, &sig_bst), &[])
}

/// A signed ebMS error signal.
pub fn build_error(creds: &Credentials, ref_to: Option<&str>, e: &EbmsError, domain: &str) -> String {
    let u = uuid::Uuid::new_v4();
    let (body_id, messaging_id, sig_bst) =
        (format!("id-body-{u}"), format!("id-messaging-{u}"), format!("X509-sig-{u}"));
    let messaging = error_messaging(&messaging_id, ref_to, e, domain);
    sign_envelope(creds, &bst(&sig_bst, &creds.cert), &messaging, (&body_id, &messaging_id, &sig_bst), &[])
}

/// An unsigned ebMS error signal, for senders that have not shown they hold a trusted key (a receiver takes it
/// as a reason to retry, not as a final refusal).
pub fn build_unsigned_error(ref_to: Option<&str>, e: &EbmsError, domain: &str) -> String {
    let u = uuid::Uuid::new_v4();
    envelope("", &error_messaging(&format!("id-messaging-{u}"), ref_to, e, domain), &format!("id-body-{u}"))
}

fn error_messaging(messaging_id: &str, ref_to: Option<&str>, e: &EbmsError, domain: &str) -> String {
    let ref_to = ref_to.map(|r| truncate(r, MAX_ERROR_REF_CHARS));
    let detail = truncate(&e.detail, MAX_ERROR_DETAIL_CHARS);
    let ref_el =
        ref_to.as_deref().map(|r| format!("<eb:RefToMessageId>{}</eb:RefToMessageId>", esc(r))).unwrap_or_default();
    let ref_attr = ref_to.as_deref().map(|r| format!(" refToMessageInError=\"{}\"", esc_attr(r))).unwrap_or_default();
    format!(
        "<eb:Messaging S12:mustUnderstand=\"true\" wsu:Id=\"{messaging_id}\"><eb:SignalMessage><eb:MessageInfo><eb:Timestamp>{}</eb:Timestamp><eb:MessageId>{}</eb:MessageId>{ref_el}</eb:MessageInfo><eb:Error category=\"{}\" errorCode=\"{}\" origin=\"ebMS\" severity=\"failure\" shortDescription=\"{}\"{ref_attr}><eb:Description xml:lang=\"en\">{}</eb:Description><eb:ErrorDetail>{}</eb:ErrorDetail></eb:Error></eb:SignalMessage></eb:Messaging>",
        now(),
        esc(&new_id(domain)),
        // ebMS 3.0 Core 6.7 and AS4 3.2.
        match e.code {
            "EBMS:0005" | "EBMS:0006" | "EBMS:0301" | "EBMS:0302" | "EBMS:0303" => "Communication",
            "EBMS:0007" | "EBMS:0008" | "EBMS:0009" => "Unpackaging",
            "EBMS:0010" | "EBMS:0101" | "EBMS:0102" | "EBMS:0103" => "Processing",
            _ => "Content",
        },
        e.code,
        e.short,
        esc(&detail),
        esc(&detail)
    )
}

/// What the receiving AP answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// A signed receipt whose non-repudiation information matches what we sent: delivery evidence.
    Receipt { message_id: String, signer: Box<Cert>, soap: String },
    /// An ebMS error (code, detail). Unsigned errors are reported too, but are not evidence of anything.
    Error { code: String, detail: String, signed: bool },
}

/// Checks the synchronous answer to a UserMessage we sent.
pub fn read_response(content_type: &str, body: &[u8], sent: &Sent, receiver_cert: &Cert) -> Result<Response, String> {
    let (soap, attachments) = soap_parts(content_type, body).map_err(|e| e.to_string())?;
    if !attachments.is_empty() {
        return Err("a signal message carries no attachments".into());
    }
    let env = envelope_parts(&soap).map_err(|e| e.to_string())?;
    let doc = &env.doc;
    let kids: Vec<NodeId> = doc.children(env.messaging).collect();
    if kids.len() != 1 || !doc.is(kids[0], EB, "SignalMessage") {
        return Err("the answer is not a single signal message".into());
    }
    let signal = kids[0];
    let mi = doc.one_child(signal, EB, "MessageInfo").map_err(|e| e.0)?;
    let ref_to = doc.child(mi, EB, "RefToMessageId").map(|r| doc.text(r).trim().to_string());
    let same_signer = |c: &Cert| {
        if c == receiver_cert { Ok(()) } else { Err("signed by another certificate than the receiver's".to_string()) }
    };
    let partner = sent.to_partner.then_some(receiver_cert);
    let verified = verify_envelope(&env, &HashMap::new(), partner, &same_signer);
    if let Some(err) = doc.child(signal, EB, "Error") {
        let code = doc.attr(err, None, "errorCode").unwrap_or("").to_string();
        // The detail, or the description when the detail is missing or empty (both are optional).
        let detail = ["ErrorDetail", "Description"]
            .iter()
            .filter_map(|name| doc.child(err, EB, name).map(|d| doc.text(d)))
            .find(|t| !t.trim().is_empty())
            .unwrap_or_default();
        // Only an error signed by the receiver *about this message* is final; a captured one replayed is not. The
        // message is named by MessageInfo/RefToMessageId or by refToMessageInError (either may be left out), and
        // every one given must be ours.
        let named = [ref_to.as_deref(), doc.attr(err, None, "refToMessageInError")];
        let about_ours = named.iter().any(Option::is_some) && named.iter().flatten().all(|r| *r == sent.message_id);
        return Ok(Response::Error { code, detail: detail.trim().to_string(), signed: verified.is_ok() && about_ours });
    }
    let receipt = doc.one_child(signal, EB, "Receipt").map_err(|e| e.0)?;
    let (signer, _) = verified.map_err(|e| format!("receipt signature: {e}"))?;
    if ref_to.as_deref() != Some(sent.message_id.as_str()) {
        return Err("the receipt refers to another message".into());
    }
    // Non-repudiation: the receipt must repeat the digests of everything we signed.
    let nri = doc.one_child(receipt, EBBP, "NonRepudiationInformation").map_err(|e| e.0)?;
    let mut got: Vec<(String, Vec<u8>)> = Vec::new();
    for part in doc.children_named(nri, EBBP, "MessagePartNRInformation") {
        let r = doc.one_child(part, DS, "Reference").map_err(|e| e.0)?;
        let uri = doc.attr(r, None, "URI").unwrap_or("").to_string();
        let dv = doc.one_child(r, DS, "DigestValue").map_err(|e| e.0)?;
        got.push((uri, dsig::unb64(&doc.text(dv)).map_err(|e| e.to_string())?));
    }
    let mut want = sent.digests.clone();
    want.sort();
    got.sort();
    if want != got {
        return Err("the receipt's non-repudiation information does not match the message sent".into());
    }
    Ok(Response::Receipt { message_id: sent.message_id.clone(), signer: Box::new(signer), soap })
}

/// Independently verifies a stored signed AS4 receipt SOAP envelope (such as from `/v1/documents/{id}/evidence`):
/// enforces `MAX_ENVELOPE`, checks XMLDSig signature against `signer_cert`, rejects any `eb:Error` signal,
/// verifies `eb:RefToMessageId` (when `expected_ref_to` is given), verifies that every
/// `eb:Receipt/ebbp:NonRepudiationInformation` reference uses SHA-256 (`dsig::SHA256`) with a 32-byte digest,
/// and optionally verifies exact reference/digest parity against `expected_digests`.
pub fn verify_receipt_soap(
    soap: &str,
    expected_ref_to: Option<&str>,
    expected_digests: Option<&[(String, Vec<u8>)]>,
    signer_cert: &Cert,
) -> Result<(String, Vec<(String, Vec<u8>)>), String> {
    if soap.len() > MAX_ENVELOPE {
        return Err(format!("receipt SOAP envelope exceeds MAX_ENVELOPE ({MAX_ENVELOPE} bytes)"));
    }
    let env = envelope_parts(soap).map_err(|e| e.to_string())?;
    let doc = &env.doc;
    let kids: Vec<NodeId> = doc.children(env.messaging).collect();
    if kids.len() != 1 || !doc.is(kids[0], EB, "SignalMessage") {
        return Err("the evidence is not a single signal message".into());
    }
    let signal = kids[0];
    if doc.child(signal, EB, "Error").is_some() {
        return Err("signal message contains eb:Error".into());
    }
    let mi = doc.one_child(signal, EB, "MessageInfo").map_err(|e| e.0)?;
    let ref_to = doc
        .child(mi, EB, "RefToMessageId")
        .map(|r| doc.text(r).trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing eb:RefToMessageId".to_string())?;
    if let Some(want) = expected_ref_to
        && ref_to != want
    {
        return Err(format!("RefToMessageId mismatch: got {ref_to}, expected {want}"));
    }
    let same_signer = |c: &Cert| {
        if c == signer_cert { Ok(()) } else { Err("signed by another certificate than expected".to_string()) }
    };
    verify_envelope(&env, &HashMap::new(), None, &same_signer).map_err(|e| format!("receipt signature: {e}"))?;
    let receipt = doc.one_child(signal, EB, "Receipt").map_err(|e| e.0)?;
    let nri = doc.one_child(receipt, EBBP, "NonRepudiationInformation").map_err(|e| e.0)?;
    let mut got: Vec<(String, Vec<u8>)> = Vec::new();
    for part in doc.children_named(nri, EBBP, "MessagePartNRInformation") {
        let r = doc.one_child(part, DS, "Reference").map_err(|e| e.0)?;
        let uri = doc.attr(r, None, "URI").unwrap_or("").to_string();
        let dm = doc.one_child(r, DS, "DigestMethod").map_err(|e| e.0)?;
        if doc.attr(dm, None, "Algorithm") != Some(dsig::SHA256) {
            return Err(format!("non-SHA-256 DigestMethod for {uri}"));
        }
        let dv = doc.one_child(r, DS, "DigestValue").map_err(|e| e.0)?;
        let digest = dsig::unb64(&doc.text(dv)).map_err(|e| e.to_string())?;
        if digest.len() != 32 {
            return Err(format!("non-SHA-256 digest length {} for {uri}", digest.len()));
        }
        got.push((uri, digest));
    }
    if got.is_empty() {
        return Err("receipt contains no NonRepudiationInformation references".into());
    }
    if let Some(want) = expected_digests {
        let mut want_sorted = want.to_vec();
        let mut got_sorted = got.clone();
        want_sorted.sort();
        got_sorted.sort();
        if want_sorted != got_sorted {
            return Err("receipt NonRepudiationInformation digests do not match expected references".into());
        }
    }
    Ok((ref_to, got))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpki::self_signed_credentials;

    /// A signed error whose ebMS header `edit` changed before signing (what other access points send).
    fn signed_error(creds: &Credentials, ref_to: &str, e: &EbmsError, edit: impl Fn(String) -> String) -> String {
        let u = uuid::Uuid::new_v4();
        let ids = (format!("id-body-{u}"), format!("id-messaging-{u}"), format!("X509-sig-{u}"));
        let messaging = edit(error_messaging(&ids.1, Some(ref_to), e, "b.test"));
        sign_envelope(creds, &bst(&ids.2, &creds.cert), &messaging, (&ids.0, &ids.1, &ids.2), &[])
    }

    /// So that a megabyte of a message does not become a hundred before anybody has looked.
    #[test]
    fn a_payload_is_unpacked_once_there_is_room_and_no_further_than_it_states() {
        let pack = |data: &[u8], states: Option<u32>| {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gz.write_all(data).unwrap();
            let mut gz = gz.finish().unwrap();
            if let Some(size) = states {
                let at = gz.len() - 4;
                gz[at..].copy_from_slice(&size.to_le_bytes());
            }
            gz
        };
        let asked = std::cell::RefCell::new(Vec::new());
        let room = |bytes: usize| asked.borrow_mut().push(bytes);
        let limits = Limits { max_payload: 4096, room: &room, ..Limits::default() };
        let refused = |gz: &[u8]| gunzip(gz, limits).unwrap_err().detail;
        assert_eq!(gunzip(&pack(&[7; 4096], None), limits).unwrap(), [7; 4096]);
        assert_eq!(asked.take(), [4096]);
        assert!(refused(&pack(&[7; 4097], None)).contains("beyond the allowed size"));
        assert!(refused(&pack(b"x", Some(4097))).contains("beyond the allowed size"));
        assert!(asked.take().is_empty(), "what is refused takes no room");
        assert!(refused(&pack(&[7; 4096], Some(2000))).contains("beyond the stated size"));
        assert!(gunzip(&pack(b"x", Some(2000)), limits).is_err(), "nor may it have less");
    }

    #[test]
    fn timestamps_of_other_access_points_are_read_as_utc() {
        let at = time::macros::datetime!(2026-12-16 10:00:00.125 UTC);
        assert_eq!(timestamp(at), "2026-12-16T10:00:00.125Z");
        for same in [
            "2026-12-16T10:00:00.125Z",
            " 2026-12-16T12:00:00.125000000+02:00\n",
            "2026-12-16T04:30:00.125-05:30",
            "2026-12-16T10:00:00.125",
        ] {
            assert_eq!(read_timestamp(same), Some(at), "{same}");
        }
        for none in ["", "yesterday", "2026-12-16", "2026-13-16T10:00:00Z", "+12026-12-16T10:00:00Z"] {
            assert_eq!(read_timestamp(none), None, "{none}");
        }
        for beyond in ["9999-12-31T23:59:59-00:01", "0000-01-01T00:00:00+00:01"] {
            assert_eq!(read_timestamp(beyond), None, "{beyond}");
        }
    }

    #[test]
    fn an_error_is_read_from_its_description_and_matched_by_its_ref_to_message_in_error() {
        let (a, b) = (self_signed_credentials("POP000001"), self_signed_credentials("POP000002"));
        let meta = UserMessage {
            message_id: new_id("a.test"),
            timestamp: now(),
            conversation_id: "c".into(),
            from_party: String::new(),
            to_party: String::new(),
            service: "urn:peppol:bis:billing".into(),
            service_type: "cenbii-procid-ubl".into(),
            action: "x".into(),
            original_sender: Id::participant("0235:1000000001"),
            final_recipient: Id::participant("0235:1000000002"),
        };
        let sent = build_user_message(&a, &b.cert, &meta, b"<x/>", "a.test").unwrap();
        let id = sent.message_id.clone();
        let read = |xml: String| read_response(SOAP_CT, xml.as_bytes(), &sent, &b.cert).unwrap();
        // An empty ErrorDetail: the Description says why (here: final, not a retry).
        let empty = signed_error(&b, &id, &EbmsError::not_serviced(), |m| {
            m.replace("<eb:ErrorDetail>PEPPOL:NOT_SERVICED</eb:ErrorDetail>", "<eb:ErrorDetail/>")
        });
        assert_eq!(
            read(empty),
            Response::Error { code: "EBMS:0004".into(), detail: "PEPPOL:NOT_SERVICED".into(), signed: true }
        );
        // No RefToMessageId in MessageInfo (it is optional for an error): refToMessageInError names the message.
        let without = |m: String| m.replace(&format!("<eb:RefToMessageId>{id}</eb:RefToMessageId>"), "");
        let err = signed_error(&b, &id, &EbmsError::other("refused"), without);
        assert!(!err.contains("<eb:RefToMessageId>"));
        assert!(matches!(read(err), Response::Error { signed: true, .. }));
        // ... and only that message.
        let other =
            |m: String| without(m).replace(&format!("refToMessageInError=\"{id}\""), "refToMessageInError=\"x@y\"");
        assert!(matches!(
            read(signed_error(&b, &id, &EbmsError::other("refused"), other)),
            Response::Error { signed: false, .. }
        ));
        let neither = |m: String| without(m).replace(&format!(" refToMessageInError=\"{id}\""), "");
        assert!(matches!(
            read(signed_error(&b, &id, &EbmsError::other("refused"), neither)),
            Response::Error { signed: false, .. }
        ));
    }

    /// Signs an edited envelope again, as a peer with its own idea of the profile would: every digest and the
    /// signature value fit, only the content is wrong.
    fn sign_again(soap: &str, creds: &Credentials, attachment: &[u8]) -> String {
        let parsed = |soap: &str| {
            let doc = Document::parse(soap).unwrap();
            let sig = (0..doc.nodes.len()).find(|&i| doc.is(i, DS, "Signature")).unwrap();
            let sig = dsig::parse(&doc, sig, Profile::As4).unwrap();
            (doc, sig)
        };
        let (doc, sig) = parsed(soap);
        let mut out = soap.to_string();
        for r in &sig.references {
            let digest = match &r.kind {
                RefKind::Element { id, prefixes } => dsig::element_digest(&doc, doc.by_id(id)[0], prefixes),
                _ => dsig::sha256(attachment),
            };
            out = out.replace(&dsig::b64(&r.digest), &dsig::b64(&digest));
        }
        let (doc, sig) = parsed(&out);
        let value = dsig::b64(&dsig::sign(&dsig::signed_info_c14n(&doc, &sig), &creds.key));
        out.replace(&dsig::b64(&sig.value), &value)
    }

    #[test]
    fn a_trusted_peer_that_breaks_the_profile_is_refused() {
        let (a, b) = (self_signed_credentials("POP000001"), self_signed_credentials("POP000002"));
        let meta = UserMessage {
            message_id: new_id("a.test"),
            timestamp: now(),
            conversation_id: "c".into(),
            from_party: String::new(),
            to_party: String::new(),
            service: "s".into(),
            service_type: "t".into(),
            action: "a".into(),
            original_sender: Id::participant("0235:1"),
            final_recipient: Id::participant("0235:2"),
        };
        let sent = build_user_message(&a, &b.cert, &meta, b"<x/>", "a.test").unwrap();
        let parts = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
        let soap = String::from_utf8(parts[0].body.clone()).unwrap();
        let mut attachments = HashMap::from([("p".to_string(), parts[1].body.clone())]);
        let gz = {
            let renamed = soap.replace(parts[1].content_id.as_deref().unwrap(), "p");
            decrypt(&envelope_parts(&renamed).unwrap(), &b, false, &mut attachments).unwrap();
            attachments.remove("p").unwrap()
        };
        let receive_with = |limits: Limits, soap: String| {
            let mut parts = parts.clone();
            parts[0].body = sign_again(&soap, &a, &gz).into_bytes();
            let (ct, body) = mime::build(&parts);
            receive(&ct, &body, &b, &|_| Ok(()), limits)
        };
        // The element of the envelope that starts with `open`, up to its end tag.
        let element = |open: &str, end: &str| {
            let from = soap.find(open).unwrap_or_else(|| panic!("{open}"));
            let to = from + soap[from..].find(end).unwrap() + end.len();
            soap[from..to].to_string()
        };
        assert_eq!(receive_with(Limits::default(), soap.clone()).unwrap().sbd, b"<x/>", "unchanged");
        let encrypted_key = element("<xenc:EncryptedKey ", "</xenc:EncryptedKey>");
        let encrypted_data = element("<xenc:EncryptedData ", "</xenc:EncryptedData>");
        let last_reference = {
            let refs = element("<ds:Reference ", "</ds:SignedInfo>");
            refs[refs.rfind("<ds:Reference ").unwrap()..].trim_end_matches("</ds:SignedInfo>").to_string()
        };
        let first_reference = element("<ds:Reference ", "</ds:Reference>");
        let twice = |x: &str| x.repeat(2);
        for (from, to, why) in [
            (PARTY_TYPE, "urn:other", "From PartyId type must be"),
            (ROLE_INITIATOR, "urn:other", "From Role must be"),
            (ROLE_RESPONDER, "urn:other", "To Role must be"),
            (">POP000001<", ">POP000009<", "not the signing certificate's CN"),
            (">POP000002<", ">POP000009<", "not this access point"),
            ("<eb:UserMessage>", "<eb:UserMessage mpc=\"urn:other\">", "default MPC"),
            ("</eb:MessageInfo>", "<eb:RefToMessageId>x</eb:RefToMessageId></eb:MessageInfo>", "RefToMessageId is not"),
            (AGREEMENT, "urn:other", "AgreementRef must be"),
            ("name=\"finalRecipient\"", "name=\"originalSender\"", "originalSender given twice"),
            ("name=\"finalRecipient\"", "name=\"other\"", "finalRecipient is required"),
            (
                "</eb:MessageProperties>",
                "<eb:Property name=\"trackingIdentifier\">x</eb:Property></eb:MessageProperties>",
                "trackingIdentifier",
            ),
            ("</eb:UserMessage>", "</eb:UserMessage><eb:SignalMessage/>", "exactly one UserMessage"),
            ("href=\"cid:", "href=\"http:", "must be MIME attachments"),
            ("<eb:PayloadInfo>", "<eb:PayloadInfo><eb:PartInfo href=\"cid:x\"/>", "exactly one payload"),
            ("href=\"cid:", "href=\"cid:x", "is missing"),
            (">application/gzip<", ">application/zip<", "unsupported CompressionType"),
            ("\"/></S12:Envelope>", "\">x</S12:Body></S12:Envelope>", "Body must be empty"),
            (&encrypted_key, "", "must be encrypted"),
            (&encrypted_key, &twice(&encrypted_key), "more than one EncryptedKey"),
            (&encrypted_data, &twice(&encrypted_data), "exactly one EncryptedData"),
            ("DataReference URI=\"#ED-", "DataReference URI=\"#EK-", "must point at an EncryptedData"),
            ("CipherReference URI=\"cid:", "CipherReference URI=\"http:", "must name an attachment"),
            (&last_reference, "", "must cover the Body, eb:Messaging and every attachment"),
            (&last_reference, &twice(&last_reference), "attachment is signed twice"),
            (&first_reference, "", "must cover the Body, eb:Messaging and every attachment"),
            (&first_reference, &twice(&first_reference), "element is signed twice"),
        ] {
            assert!(soap.contains(from), "{from}");
            let refused = receive_with(Limits::default(), soap.replacen(from, to, 1)).expect_err(why).error;
            assert!(refused.detail.contains(why), "{why}: {refused}");
        }
        // A payload sent as it is (the profile allows it) is held to the same size.
        let compression = "<eb:Property name=\"CompressionType\">application/gzip</eb:Property>";
        let plain =
            soap.replace(compression, "").replace("MimeType=\"application/gzip\"", "MimeType=\"application/xml\"");
        assert_eq!(receive_with(Limits::default(), plain.clone()).unwrap().sbd, gz);
        let small = Limits { max_payload: gz.len() - 1, ..Limits::default() };
        assert!(receive_with(small, plain).unwrap_err().error.detail.contains("payload too large"));
        // Not signed, or signed twice over.
        let signature = element("<ds:Signature ", "</ds:Signature>");
        for (to, why) in [(String::new(), "not signed"), (twice(&signature), "more than one signature")] {
            let mut parts = parts.clone();
            parts[0].body = soap.replace(&signature, &to).into_bytes();
            let (ct, body) = mime::build(&parts);
            let refused = receive(&ct, &body, &b, &|_| Ok(()), Limits::default()).unwrap_err();
            assert!(refused.error.detail.contains(why) && !refused.authenticated, "{}", refused.error);
        }
    }

    /// A partner may send several payloads (the profile allows it); we have a place for the business document only. The
    /// signature of one that is not compressed covers its canonical form, for which it is read whole.
    #[test]
    fn a_partner_sends_one_payload_which_is_read_once_there_is_room_for_it() {
        let (a, b) = (self_signed_credentials("a"), self_signed_credentials("b"));
        let pmode = |own: &str, party: &str, cert: &Cert| Pmode {
            agreement: None,
            partner: Some(Partner {
                own: Id::new("", own),
                party: Id::new("", party),
                cert: cert.clone(),
                encrypt: false,
                compress: false,
                payload_id: None,
                payload_type: None,
            }),
            ..PEPPOL.clone()
        };
        let meta = UserMessage {
            message_id: new_id("a.test"),
            timestamp: now(),
            conversation_id: "c".into(),
            from_party: String::new(),
            to_party: String::new(),
            service: "s".into(),
            service_type: String::new(),
            action: "a".into(),
            original_sender: Id::participant("0088:1"),
            final_recipient: Id::participant("0088:2"),
        };
        let sent = build_user_message_in(&pmode("a", "b", &b.cert), &a, &b.cert, &meta, b"<x/>", "a.test").unwrap();
        let mut parts = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
        let soap = String::from_utf8(parts[0].body.clone()).unwrap();
        // The second payload is described, attached and signed like the first.
        let reference = {
            let from = soap.rfind("<ds:Reference ").unwrap();
            soap[from..soap.find("</ds:SignedInfo>").unwrap()].to_string()
        };
        let cid = parts[1].content_id.clone().unwrap();
        let soap = soap
            .replace("</ds:SignedInfo>", &format!("{}</ds:SignedInfo>", reference.replace(&cid, "second")))
            .replace("</eb:PayloadInfo>", "<eb:PartInfo href=\"cid:second\"/></eb:PayloadInfo>");
        parts[0].body = sign_again(&soap, &a, b"<x/>").into_bytes();
        parts.push(Part { content_id: Some("second".into()), ..parts[1].clone() });
        let (ct, body) = mime::build(&parts);
        let r = receive_in(&pmode("b", "a", &a.cert), &ct, &body, &b, &|_| Ok(()), Limits::default()).unwrap_err();
        assert!(r.authenticated && r.error.detail.contains("the message has 2"), "{}", r.error);

        let asked = std::cell::RefCell::new(Vec::new());
        let room = |bytes: usize| asked.borrow_mut().push(bytes);
        let receive = |max_payload: usize, body: &[u8]| {
            let limits = Limits { max_payload, room: &room, ..Limits::default() };
            receive_in(&pmode("b", "a", &a.cert), &sent.content_type, body, &b, &|_| Ok(()), limits)
        };
        assert_eq!(receive(4, &sent.body).unwrap().sbd, b"<x/>");
        assert_eq!(asked.take(), [4 * PARSED], "once, and for more than its bytes");
        assert!(receive(3, &sent.body).unwrap_err().error.detail.contains("payload too large"));
        assert!(asked.take().is_empty(), "what is refused takes no room");
        let broken = String::from_utf8(sent.body.clone()).unwrap().replace("<x/>", "<x>/");
        assert!(receive(4, broken.as_bytes()).unwrap_err().error.detail.contains("unclosed element"));
        assert_eq!(asked.take(), [4 * PARSED], "before it is read");
    }

    #[test]
    fn ebms_error_detail_and_ref_to_are_bounded() {
        let huge = "&".repeat(10_000);
        let err = EbmsError::mime(huge.clone());
        assert!(
            err.detail.chars().count() <= 257,
            "detail must be truncated, got {} chars",
            err.detail.chars().count()
        );
        assert!(err.detail.ends_with('…'));

        // Even a directly constructed EbmsError with huge detail and huge ref_to must stay bounded on the wire.
        let raw = EbmsError { code: "EBMS:0007", short: "MimeInconsistency", detail: huge.clone() };
        let xml = build_unsigned_error(Some(&huge), &raw, "b.test");
        assert!(xml.len() < 8192, "unsigned ebMS error must stay bounded, got {} bytes", xml.len());
    }

    #[test]
    fn verify_receipt_soap_checks_signature_ref_and_digests() {
        let (a, b) = (self_signed_credentials("POP000001"), self_signed_credentials("POP000002"));
        let meta = UserMessage {
            message_id: new_id("a.test"),
            timestamp: now(),
            conversation_id: "c".into(),
            from_party: String::new(),
            to_party: String::new(),
            service: "s".into(),
            service_type: "t".into(),
            action: "a".into(),
            original_sender: Id::participant("0235:1"),
            final_recipient: Id::participant("0235:2"),
        };
        let sent = build_user_message(&a, &b.cert, &meta, b"<StandardBusinessDocument/>", "a.test").unwrap();
        let inbound = receive(&sent.content_type, &sent.body, &b, &|_| Ok(()), Limits::default()).unwrap();
        let soap = build_receipt(&b, &inbound.meta.message_id, &inbound.signed_references, "b.test");
        let (ref_to, digests) =
            verify_receipt_soap(&soap, Some(&sent.message_id), Some(&sent.digests), &b.cert).unwrap();
        assert_eq!(ref_to, sent.message_id);
        assert!(!digests.is_empty());
        assert!(verify_receipt_soap(&soap, Some("wrong-id"), None, &b.cert).is_err());
        assert!(verify_receipt_soap(&soap, Some(&sent.message_id), None, &a.cert).is_err());
        // Mismatched expected digests must fail.
        let bad_digests = vec![("#wrong".to_string(), vec![0u8; 32])];
        assert!(verify_receipt_soap(&soap, Some(&sent.message_id), Some(&bad_digests), &b.cert).is_err());
        // Oversized envelope must fail.
        let huge = format!("{soap}{}", " ".repeat(MAX_ENVELOPE));
        assert!(verify_receipt_soap(&huge, None, None, &b.cert).is_err());
        // A signed eb:Error signal must fail.
        let err_soap = build_error(&b, Some(&sent.message_id), &EbmsError::not_serviced(), "b.test");
        assert!(verify_receipt_soap(&err_soap, Some(&sent.message_id), None, &b.cert).is_err());
        // A non-SHA-256 DigestMethod in NRI (even if validly re-signed) must fail.
        let u = uuid::Uuid::new_v4();
        let ids = (format!("id-body-{u}"), format!("id-messaging-{u}"), format!("X509-sig-{u}"));
        let bad_nri = format!(
            "<eb:Messaging xmlns:eb=\"{EB}\" xmlns:ebbp=\"{EBBP}\" xmlns:ds=\"{DS}\" xmlns:wsu=\"{WSU}\" wsu:Id=\"{}\"><eb:SignalMessage><eb:MessageInfo><eb:Timestamp>{}</eb:Timestamp><eb:MessageId>{}</eb:MessageId><eb:RefToMessageId>{}</eb:RefToMessageId></eb:MessageInfo><eb:Receipt><ebbp:NonRepudiationInformation><ebbp:MessagePartNRInformation><ds:Reference URI=\"#body\"><ds:DigestMethod Algorithm=\"http://www.w3.org/2000/09/xmldsig#sha1\"/><ds:DigestValue>{}</ds:DigestValue></ds:Reference></ebbp:MessagePartNRInformation></ebbp:NonRepudiationInformation></eb:Receipt></eb:SignalMessage></eb:Messaging>",
            ids.1,
            now(),
            new_id("b.test"),
            sent.message_id,
            dsig::b64(&[0u8; 32]),
        );
        let signed_bad_alg = sign_envelope(&b, &bst(&ids.2, &b.cert), &bad_nri, (&ids.0, &ids.1, &ids.2), &[]);
        assert!(verify_receipt_soap(&signed_bad_alg, Some(&sent.message_id), None, &b.cert).is_err());
    }
}
