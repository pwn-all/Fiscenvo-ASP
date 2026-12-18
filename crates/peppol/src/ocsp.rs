//! OCSP (RFC 6960) for Peppol certificates: the request for one certificate, and every check on the answer
//! (responder authorised by the issuer, its signature, our certificate, freshness, nonce). The structures are
//! RustCrypto `x509-ocsp`; signatures are checked with the same aws-lc algorithms as certificate chains.
//! Fetching (over the SSRF-safe client), caching and the CRL fallback are the caller's.

use der::asn1::{Null, ObjectIdentifier, OctetString};
use der::{Decode, Encode};
use sha1::{Digest, Sha1};
use x509_cert::ext::Extension;
use x509_cert::ext::pkix::AuthorityInfoAccessSyntax;
use x509_cert::ext::pkix::name::GeneralName;
use x509_cert::spki::AlgorithmIdentifierOwned;
use x509_ocsp::{
    BasicOcspResponse, CertId, CertStatus, OcspGeneralizedTime, OcspRequest, OcspResponse, OcspResponseStatus,
    ResponderId, TbsRequest, Version,
};

use crate::cert::Cert;
use crate::pki::{self, TrustStore};

/// Largest answer parsed; a real one is a few kilobytes.
pub const MAX_RESPONSE: usize = 64 * 1024;

const ID_AD_OCSP: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1");
const ID_PKIX_OCSP_BASIC: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1.1");
const ID_PKIX_OCSP_NONCE: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1.2");
const ID_SHA1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.14.3.2.26");
/// How long an answer without nextUpdate is reused, from its thisUpdate.
pub const NO_NEXT_UPDATE_SECS: u64 = 300;
/// Delegated responder certificates looked at, at most.
const MAX_RESPONDER_CERTS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OcspError {
    #[error("malformed OCSP response: {0}")]
    Malformed(String),
    /// The responder answered without a status (tryLater, internalError, unauthorized, ...).
    #[error("the OCSP responder answered {0}")]
    ResponderStatus(String),
    #[error("the OCSP response is not signed by the issuer or a responder it authorised: {0}")]
    Unauthorized(String),
    #[error("the OCSP response signature does not verify")]
    BadSignature,
    #[error("stale OCSP response: {0}")]
    Stale(&'static str),
    #[error("the OCSP response nonce does not match the request")]
    NonceMismatch,
    #[error("the OCSP response does not cover this certificate")]
    NoMatchingResponse,
}

impl From<der::Error> for OcspError {
    fn from(e: der::Error) -> Self {
        OcspError::Malformed(e.to_string())
    }
}

/// What the caller requires of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// The answer must echo our nonce (most CA responders send pre-signed answers without one).
    pub require_nonce: bool,
    /// An answer whose thisUpdate is older than this is stale, whatever its nextUpdate says.
    pub max_age_secs: u64,
    /// Clock difference tolerated on thisUpdate and nextUpdate.
    pub skew_secs: u64,
}

impl Default for Policy {
    /// No nonce required, ten days (the longest validity the CA/Browser Forum allows), five minutes of skew.
    fn default() -> Self {
        Policy { require_nonce: false, max_age_secs: 10 * 86_400, skew_secs: 300 }
    }
}

/// An OCSP request (DER, for an HTTP POST as `application/ocsp-request`) and the nonce it carries. Keep the
/// nonce with a cached answer to check it again later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub der: Vec<u8>,
    pub nonce: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Good,
    Revoked { at: u64 },
    Unknown,
}

/// A verified answer; times are Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    pub status: Status,
    pub this_update: u64,
    pub next_update: Option<u64>,
}

impl Answer {
    /// Until when the answer may be reused without asking again: its nextUpdate, at most `max_age` after
    /// thisUpdate. Without a nextUpdate the responder has newer information at any time (RFC 6960 4.2.2.1):
    /// [`NO_NEXT_UPDATE_SECS`] after thisUpdate. An `unknown` is not kept.
    pub fn cache_until(&self, policy: &Policy) -> Option<u64> {
        if self.status == Status::Unknown {
            return None;
        }
        let cap = self.this_update.saturating_add(policy.max_age_secs);
        Some(self.next_update.unwrap_or(self.this_update.saturating_add(NO_NEXT_UPDATE_SECS)).min(cap))
    }
}

/// HTTP(S) OCSP responder URLs from the certificate's Authority Information Access extension.
pub fn ocsp_urls(cert: &Cert) -> Vec<String> {
    let Ok(Some((_, aia))) = cert.parsed.tbs_certificate().get_extension::<AuthorityInfoAccessSyntax>() else {
        return Vec::new();
    };
    aia.0
        .iter()
        .filter(|d| d.access_method == ID_AD_OCSP)
        .filter_map(|d| match &d.access_location {
            GeneralName::UniformResourceIdentifier(u) => Some(u.as_str()),
            _ => None,
        })
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .map(str::to_string)
        .collect()
}

fn key_hash(c: &Cert) -> Vec<u8> {
    Sha1::digest(c.parsed.tbs_certificate().subject_public_key_info().subject_public_key.raw_bytes()).to_vec()
}

/// The SHA-1 CertID (what most responders support; it identifies, it protects nothing).
fn cert_id(cert: &Cert, issuer: &Cert) -> Result<CertId, OcspError> {
    Ok(CertId {
        hash_algorithm: AlgorithmIdentifierOwned { oid: ID_SHA1, parameters: Some(Null.into()) },
        issuer_name_hash: OctetString::new(Sha1::digest(issuer.parsed.tbs_certificate().subject().to_der()?).to_vec())?,
        issuer_key_hash: OctetString::new(key_hash(issuer))?,
        serial_number: cert.parsed.tbs_certificate().serial_number().clone(),
    })
}

/// An unsigned request for `cert` (issued by `issuer`), with a 32-byte random nonce when asked.
pub fn request(cert: &Cert, issuer: &Cert, with_nonce: bool) -> Result<Request, OcspError> {
    let nonce = with_nonce.then(|| {
        let mut n = vec![0u8; 32];
        getrandom::fill(&mut n).expect("system random source");
        n
    });
    let request_extensions = match &nonce {
        Some(n) => Some(vec![Extension {
            extn_id: ID_PKIX_OCSP_NONCE,
            critical: false,
            extn_value: OctetString::new(OctetString::new(n.clone())?.to_der()?)?,
        }]),
        None => None,
    };
    let req = OcspRequest {
        tbs_request: TbsRequest {
            version: Version::V1,
            requestor_name: None,
            request_list: vec![x509_ocsp::Request {
                req_cert: cert_id(cert, issuer)?,
                single_request_extensions: None,
            }],
            request_extensions,
        },
        optional_signature: None,
    };
    Ok(Request { der: req.to_der()?, nonce })
}

fn secs(t: &OcspGeneralizedTime) -> u64 {
    t.0.to_unix_duration().as_secs()
}

/// The certificate whose key signed the answer (RFC 6960 4.2.2.2): the issuer itself, or a delegated responder
/// certificate in the answer that the issuer issued for OCSP signing. During a responder key rollover the answer
/// may carry an old and a new certificate under one name (or for one key): the authorised one whose key made the
/// signature counts.
fn signer(basic: &BasicOcspResponse, issuer: &Cert, now: u64) -> Result<Cert, OcspError> {
    let tbs = basic.tbs_response_data.to_der()?;
    let signed = |c: &Cert| pki::verify_signature(&basic.signature_algorithm, c, &tbs, basic.signature.as_bytes());
    let named = |c: &Cert| match &basic.tbs_response_data.responder_id {
        ResponderId::ByName(n) => n == c.parsed.tbs_certificate().subject(),
        ResponderId::ByKey(h) => h.as_bytes() == key_hash(c).as_slice(),
    };
    if named(issuer) {
        return if signed(issuer) { Ok(issuer.clone()) } else { Err(OcspError::BadSignature) };
    }
    let mut why = OcspError::Unauthorized("no certificate matches the responder id".into());
    for c in basic.certs.iter().flatten().take(MAX_RESPONDER_CERTS) {
        let c = Cert::from_der(&c.to_der()?).map_err(|e| OcspError::Malformed(e.0))?;
        if named(&c) {
            match TrustStore::new(vec![issuer.clone()]).verify_ocsp_responder(&c, now) {
                Ok(()) if signed(&c) => return Ok(c),
                Ok(()) => why = OcspError::BadSignature,
                Err(e) if why != OcspError::BadSignature => why = OcspError::Unauthorized(e),
                Err(_) => {}
            }
        }
    }
    Err(why)
}

/// Checks an answer to `req` about `cert` (issued by `issuer`) at `now`, in this order: shape, responder status,
/// the responder's authority and signature, our CertID, freshness, nonce. Only then is the status read.
pub fn verify_response(
    der: &[u8],
    req: &Request,
    cert: &Cert,
    issuer: &Cert,
    now: u64,
    policy: &Policy,
) -> Result<Answer, OcspError> {
    if der.len() > MAX_RESPONSE {
        return Err(OcspError::Malformed("larger than 64 KiB".into()));
    }
    let outer = OcspResponse::from_der(der)?;
    if outer.response_status != OcspResponseStatus::Successful {
        return Err(OcspError::ResponderStatus(format!("{:?}", outer.response_status)));
    }
    let bytes = outer.response_bytes.ok_or_else(|| OcspError::Malformed("no response bytes".into()))?;
    if bytes.response_type != ID_PKIX_OCSP_BASIC {
        return Err(OcspError::Malformed("not a basic OCSP response".into()));
    }
    let raw = bytes.response.as_bytes();
    let basic = BasicOcspResponse::from_der(raw)?;
    // The signature is checked over our encoding of what we read: refuse anything that does not re-encode to
    // the very bytes received.
    if basic.to_der()? != raw {
        return Err(OcspError::Malformed("not DER".into()));
    }
    signer(&basic, issuer, now)?;
    let ours = cert_id(cert, issuer)?;
    let single = basic
        .tbs_response_data
        .responses
        .iter()
        .find(|r| {
            let id = &r.cert_id;
            id.hash_algorithm.oid == ID_SHA1
                && id.issuer_name_hash == ours.issuer_name_hash
                && id.issuer_key_hash == ours.issuer_key_hash
                && id.serial_number == ours.serial_number
        })
        .ok_or(OcspError::NoMatchingResponse)?;
    let (this_update, next_update) = (secs(&single.this_update), single.next_update.as_ref().map(secs));
    if this_update > now.saturating_add(policy.skew_secs) {
        return Err(OcspError::Stale("thisUpdate is in the future"));
    }
    if this_update.saturating_add(policy.max_age_secs) < now {
        return Err(OcspError::Stale("thisUpdate is older than the maximum age"));
    }
    if next_update.is_some_and(|n| n < this_update) {
        return Err(OcspError::Malformed("nextUpdate before thisUpdate".into()));
    }
    // Without nextUpdate the responder may know more at any time (RFC 6960 4.2.2.1): such an answer is current
    // for minutes, so an old one replayed over plain HTTP cannot hide a revocation.
    match next_update {
        Some(n) if n.saturating_add(policy.skew_secs) < now => return Err(OcspError::Stale("nextUpdate has passed")),
        None if this_update.saturating_add(NO_NEXT_UPDATE_SECS.saturating_add(policy.skew_secs)) < now => {
            return Err(OcspError::Stale("no nextUpdate and thisUpdate is more than five minutes old"));
        }
        _ => {}
    }
    let theirs = basic.tbs_response_data.response_extensions.iter().flatten().find(|e| e.extn_id == ID_PKIX_OCSP_NONCE);
    match (&req.nonce, theirs) {
        (Some(ours), Some(e)) => {
            let n = OctetString::from_der(e.extn_value.as_bytes()).map_err(|_| OcspError::NonceMismatch)?;
            if n.as_bytes() != ours.as_slice() {
                return Err(OcspError::NonceMismatch);
            }
        }
        (Some(_), None) | (None, _) if policy.require_nonce => return Err(OcspError::NonceMismatch),
        _ => {}
    }
    let status = match &single.cert_status {
        CertStatus::Good(_) => Status::Good,
        CertStatus::Revoked(info) => Status::Revoked { at: secs(&info.revocation_time) },
        CertStatus::Unknown(_) => Status::Unknown,
    };
    Ok(Answer { status, this_update, next_update })
}
