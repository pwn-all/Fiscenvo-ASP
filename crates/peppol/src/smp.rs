//! Peppol SMP 1.x (SMP specification 1.4.0) and SML/BDXL naming (SML 1.3.0): building the DNS name to look
//! up, choosing a document type registration (exact or PINT wildcard), reading and verifying a
//! SignedServiceMetadata or a redirect, and writing one for our own SMP, with its business cards (Peppol Directory 1.1.1).

use sha2::{Digest, Sha256};

use crate::c14n::{self, Mode};
use crate::cert::{Cert, Credentials};
use crate::dsig::{self, DS, Profile, RefKind};
use crate::sbdh::Id;
use crate::xml::{Document, NodeId, esc, esc_attr};

pub const SMP_NS: &str = "http://busdox.org/serviceMetadata/publishing/1.0/";
pub const IDS_NS: &str = "http://busdox.org/transport/identifiers/1.0/";
pub const WSA_NS: &str = "http://www.w3.org/2005/08/addressing";
/// Version 3 of the business card; the earlier ones are deprecated.
pub const CARD_NS: &str = "http://www.peppol.eu/schema/pd/businesscard/20180621/";
pub const AS4_PROFILE: &str = "peppol-transport-as4-v2_0";
pub const WILDCARD: &str = "peppol-doctype-wildcard";
/// An SMP answer has a few dozen nodes; a big ServiceGroup a few thousand.
pub const MAX_NODES: usize = 50_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("SMP: {0}")]
pub struct SmpError(pub String);

fn err<T>(m: impl Into<String>) -> Result<T, SmpError> {
    Err(SmpError(m.into()))
}

/// The DNS name whose NAPTR record points at a participant's SMP: base32 (no padding) of the SHA-256 of
/// the lower-cased identifier value, then the scheme, then the SML zone.
pub fn bdxl_name(participant: &Id, zone: &str) -> String {
    let hash = Sha256::digest(participant.value.to_lowercase().as_bytes());
    format!("{}.{}.{}", data_encoding::BASE32_NOPAD.encode(&hash), participant.scheme, zone.trim_end_matches('.'))
}

/// The SMP base URL from a U-NAPTR `regexp` like `!^.*$!https://smp.example.com!` (SML 1.3.0: the result must
/// be an https URL without credentials, query or fragment). The production SML writes the same whole-string
/// replacement without anchors (`!.*!https://…!`); nothing else (no groups, no partial matches) is accepted.
pub fn naptr_target(regexp: &str, allow_http: bool) -> Result<String, SmpError> {
    let delim = regexp.chars().next().ok_or_else(|| SmpError("empty NAPTR regexp".into()))?;
    let parts: Vec<&str> = regexp.split(delim).collect();
    if parts.len() != 4 || !matches!(parts[1], "^.*$" | ".*") || !parts[3].is_empty() {
        return err("NAPTR regexp must be of the form !^.*$!<url>! (or !.*!<url>!)");
    }
    let url = parts[2].trim_end_matches('/');
    let ok_scheme = url.starts_with("https://") || (allow_http && url.starts_with("http://"));
    let after = url.split_once("://").map(|(_, r)| r).unwrap_or("");
    if !ok_scheme || after.is_empty() || after.contains('@') || url.contains(['?', '#']) {
        return err(format!("NAPTR points at an unusable SMP URL {url:?}"));
    }
    Ok(url.to_string())
}

/// Percent-encodes an identifier for an SMP URL path segment (`::` -> `%3A%3A`, `##` -> `%23%23`).
pub fn encode(id: &Id) -> String {
    let mut out = String::new();
    for b in id.uri().bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn decode(seg: &str) -> Option<String> {
    let bytes = seg.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let h = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn service_group_url(smp: &str, participant: &Id) -> String {
    format!("{}/{}", smp.trim_end_matches('/'), encode(participant))
}

pub fn service_metadata_url(smp: &str, participant: &Id, doctype: &Id) -> String {
    format!("{}/services/{}", service_group_url(smp, participant), encode(doctype))
}

/// Document type identifiers a ServiceGroup lists (from the reference hrefs).
pub fn service_group_doctypes(xml: &str) -> Result<Vec<Id>, SmpError> {
    let doc = Document::parse_limited(xml, MAX_NODES).map_err(|e| SmpError(e.0))?;
    if !doc.is(doc.root, SMP_NS, "ServiceGroup") {
        return err("not a ServiceGroup");
    }
    let mut out = Vec::new();
    if let Some(coll) = doc.child(doc.root, SMP_NS, "ServiceMetadataReferenceCollection") {
        for r in doc.children_named(coll, SMP_NS, "ServiceMetadataReference") {
            let href = doc.attr(r, None, "href").unwrap_or("");
            let last = href.rsplit("/services/").next().unwrap_or("");
            if let Some(id) = decode(last).as_deref().and_then(Id::parse) {
                out.push(id);
            }
        }
    }
    Ok(out)
}

/// Splits a UBL document type value `root::Local##customization::version`.
fn doctype_parts(v: &str) -> Option<(&str, &str, &str)> {
    let (head, rest) = v.split_once("##")?;
    let (cust, version) = rest.rsplit_once("::")?;
    Some((head, cust, version))
}

/// The registration to use for `wanted` (Policy for use of Identifiers 4.4.0, 5.1.2): the exact identifier, else
/// the `peppol-doctype-wildcard` registration whose customization pattern (`…*`) matches the most `@`-separated
/// parts (`a@b*` matches `a@b` and `a@b@c`, never `a@bc`).
pub fn best_match(wanted: &Id, registered: &[Id]) -> Option<Id> {
    if let Some(exact) = registered.iter().find(|r| r.scheme == wanted.scheme && r.value == wanted.value) {
        return Some(exact.clone());
    }
    // Patterns belong to the wildcard scheme: any other scheme is matched exactly or not at all.
    if wanted.scheme != WILDCARD {
        return None;
    }
    let (head, cust, version) = doctype_parts(&wanted.value)?;
    registered
        .iter()
        .filter(|r| r.scheme == WILDCARD)
        .filter_map(|r| {
            let (h, pattern, v) = doctype_parts(&r.value)?;
            let prefix = pattern.strip_suffix('*')?;
            let parts = cust
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('@') || prefix.ends_with('@'));
            (h == head && v == version && parts).then_some((prefix.len(), r))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, r)| r.clone())
}

/// One endpoint from a verified SignedServiceMetadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub cert: Cert,
    pub transport_profile: String,
}

fn child_text(doc: &Document, n: NodeId, ns: &str, l: &str) -> Option<String> {
    doc.child(n, ns, l).map(|c| doc.text(c).trim().to_string())
}

/// An `xs:dateTime` or `xs:date` (with or without a zone; none means UTC) as an instant.
fn instant(s: &str) -> Option<time::OffsetDateTime> {
    use time::format_description::well_known::Rfc3339;
    let s = s.trim();
    // Byte positions below: a non-ASCII character there would split a UTF-8 sequence.
    if !s.is_ascii() {
        return None;
    }
    if let Ok(t) = time::OffsetDateTime::parse(s, &Rfc3339) {
        return Some(t);
    }
    if s.len() > 10 && s.as_bytes()[10] == b'T' {
        return time::OffsetDateTime::parse(&format!("{s}Z"), &Rfc3339).ok();
    }
    let (date, zone) = s.split_at(s.len().min(10));
    let zone = if zone.is_empty() { "Z" } else { zone };
    time::OffsetDateTime::parse(&format!("{date}T00:00:00{zone}"), &Rfc3339).ok()
}

/// Whether an endpoint is active at `now`; an unreadable date makes it inactive.
fn active(activation: Option<String>, expiration: Option<String>, now: time::OffsetDateTime) -> bool {
    activation.is_none_or(|d| instant(&d).is_some_and(|t| t <= now))
        && expiration.is_none_or(|d| instant(&d).is_some_and(|t| t > now))
}

/// The ServiceMetadata in an SMP's SignedServiceMetadata, verified (enveloped XML-DSig, signer trusted by `trust_smp`).
/// Order: the signer's trust, the signature over SignedInfo, and only then the digest of the whole document.
fn verified(xml: &str, trust_smp: &dyn Fn(&Cert) -> Result<(), String>) -> Result<(Document, NodeId), SmpError> {
    let doc = Document::parse_limited(xml, MAX_NODES).map_err(|e| SmpError(e.0))?;
    if !doc.is(doc.root, SMP_NS, "SignedServiceMetadata") {
        return err("not a SignedServiceMetadata");
    }
    let kids: Vec<NodeId> = doc.children(doc.root).collect();
    if kids.len() != 2 || !doc.is(kids[0], SMP_NS, "ServiceMetadata") || !doc.is(kids[1], DS, "Signature") {
        return err("SignedServiceMetadata must hold ServiceMetadata and one Signature");
    }
    let (sm, sig_node) = (kids[0], kids[1]);
    let sig = dsig::parse(&doc, sig_node, Profile::Smp).map_err(|e| SmpError(e.to_string()))?;
    let ki = sig.key_info.ok_or_else(|| SmpError("SMP signature without KeyInfo".into()))?;
    let x509 = doc
        .one_child(doc.one_child(ki, DS, "X509Data").map_err(|e| SmpError(e.0))?, DS, "X509Certificate")
        .map_err(|e| SmpError(e.0))?;
    let signer = Cert::from_base64(&doc.text(x509)).map_err(|e| SmpError(e.to_string()))?;
    trust_smp(&signer).map_err(SmpError)?;
    // The single reference is the whole document without the signature.
    let RefKind::Enveloped = sig.references[0].kind else {
        return err("unexpected reference");
    };
    dsig::verify_value(&doc, &sig, &signer.public_key().map_err(|e| SmpError(e.to_string()))?)
        .map_err(|e| SmpError(e.to_string()))?;
    let digest = dsig::sha256(c14n::canonicalize(&doc, doc.root, Mode::Inclusive, Some(sig_node)).as_bytes());
    dsig::check_digest(&sig.references[0].digest, &digest, "SignedServiceMetadata")
        .map_err(|e| SmpError(e.to_string()))?;
    Ok((doc, sm))
}

/// Where an SMP sends its clients for one document type of a participant (SMP 1.4.0, §4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// The address of the same record at the other SMP.
    pub href: String,
    /// The subject of the certificate that the other SMP signs with.
    pub certificate_uid: String,
}

impl Redirect {
    /// Refuses another certificate than the one that the redirect names. The specification says "Subject Unique
    /// Identifier" and no more; what SMPs write, and the lookups of Oxalis and phase4 compare, is the whole subject.
    pub fn names(&self, signer: &Cert) -> Result<(), String> {
        if signer.has_subject(&self.certificate_uid) {
            return Ok(());
        }
        let (named, is) = (&self.certificate_uid, signer.subject());
        Err(format!("the SMP's redirect names the certificate {named:?}, and the other SMP signs with {is:?}"))
    }
}

/// The redirect that an SMP answers with, verified as the metadata itself; None when the answer is no redirect.
pub fn read_redirect(xml: &str, trust_smp: &dyn Fn(&Cert) -> Result<(), String>) -> Result<Option<Redirect>, SmpError> {
    let (doc, sm) = verified(xml, trust_smp)?;
    let Some(r) = doc.child(sm, SMP_NS, "Redirect") else { return Ok(None) };
    let href = doc.attr(r, None, "href").unwrap_or("").trim().to_string();
    let certificate_uid = child_text(&doc, r, SMP_NS, "CertificateUID").unwrap_or_default();
    if href.is_empty() || certificate_uid.is_empty() {
        return err("a redirect without the address or the certificate of the other SMP");
    }
    Ok(Some(Redirect { href, certificate_uid }))
}

/// Verifies an SMP's SignedServiceMetadata ([`verified`]) and returns the AS4 endpoint for `participant`, `doctype` and
/// `process` that is active at `now` (RFC 3339). A redirect is an error here: [`read_redirect`].
pub fn read_signed_metadata(
    xml: &str,
    participant: &Id,
    doctype: &Id,
    process: &Id,
    trust_smp: &dyn Fn(&Cert) -> Result<(), String>,
    now: &str,
) -> Result<Endpoint, SmpError> {
    let now = instant(now).ok_or_else(|| SmpError("bad current time".into()))?;
    let (doc, sm) = verified(xml, trust_smp)?;
    let Some(si) = doc.child(sm, SMP_NS, "ServiceInformation") else {
        return err(match doc.child(sm, SMP_NS, "Redirect") {
            Some(_) => "a redirect to yet another SMP: only the first one is followed",
            None => "no ServiceInformation",
        });
    };
    let id_of = |n: NodeId| Id::new(doc.attr(n, None, "scheme").unwrap_or(""), doc.text(n).trim());
    let p = id_of(doc.one_child(si, IDS_NS, "ParticipantIdentifier").map_err(|e| SmpError(e.0))?);
    if !p.same_participant(participant) {
        return err("the metadata is for another participant");
    }
    let d = id_of(doc.one_child(si, IDS_NS, "DocumentIdentifier").map_err(|e| SmpError(e.0))?);
    if best_match(doctype, std::slice::from_ref(&d)).is_none() {
        return err("the metadata is for another document type");
    }
    let pl = doc.one_child(si, SMP_NS, "ProcessList").map_err(|e| SmpError(e.0))?;
    for proc_ in doc.children_named(pl, SMP_NS, "Process") {
        let pid = id_of(doc.one_child(proc_, IDS_NS, "ProcessIdentifier").map_err(|e| SmpError(e.0))?);
        if pid != *process {
            continue;
        }
        let list = doc.one_child(proc_, SMP_NS, "ServiceEndpointList").map_err(|e| SmpError(e.0))?;
        for ep in doc.children_named(list, SMP_NS, "Endpoint") {
            if doc.attr(ep, None, "transportProfile") != Some(AS4_PROFILE) {
                continue;
            }
            let from = child_text(&doc, ep, SMP_NS, "ServiceActivationDate");
            let until = child_text(&doc, ep, SMP_NS, "ServiceExpirationDate");
            if !active(from, until, now) {
                continue;
            }
            let addr = doc
                .child(ep, WSA_NS, "EndpointReference")
                .and_then(|r| doc.child(r, WSA_NS, "Address"))
                .map(|a| doc.text(a).trim().to_string())
                .ok_or_else(|| SmpError("endpoint without address".into()))?;
            let cert = Cert::from_base64(&child_text(&doc, ep, SMP_NS, "Certificate").unwrap_or_default())
                .map_err(|e| SmpError(e.to_string()))?;
            return Ok(Endpoint { url: addr, cert, transport_profile: AS4_PROFILE.into() });
        }
    }
    err("no active AS4 endpoint for this process")
}

/// The unsigned ServiceGroup our SMP serves.
pub fn service_group_xml(smp_base: &str, participant: &Id, doctypes: &[Id]) -> String {
    let refs: String = doctypes
        .iter()
        .map(|d| {
            format!(
                "<smp:ServiceMetadataReference href=\"{}\"/>",
                esc_attr(&service_metadata_url(smp_base, participant, d))
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><smp:ServiceGroup xmlns:smp=\"{SMP_NS}\" xmlns:id=\"{IDS_NS}\"><id:ParticipantIdentifier scheme=\"{}\">{}</id:ParticipantIdentifier><smp:ServiceMetadataReferenceCollection>{refs}</smp:ServiceMetadataReferenceCollection></smp:ServiceGroup>",
        esc_attr(&participant.scheme),
        esc(&participant.value)
    )
}

/// A ServiceMetadata for one participant and document type, pointing at our AS4 endpoint for each process. `contact`: the
/// page or `mailto:` address where other providers reach the people behind it.
pub fn service_metadata_xml(
    participant: &Id,
    doctype: &Id,
    processes: &[Id],
    ap_url: &str,
    contact: &str,
    ap_cert: &Cert,
) -> String {
    let procs: String = processes
        .iter()
        .map(|p| {
            format!(
                "<smp:Process><id:ProcessIdentifier scheme=\"{}\">{}</id:ProcessIdentifier><smp:ServiceEndpointList><smp:Endpoint transportProfile=\"{AS4_PROFILE}\"><wsa:EndpointReference><wsa:Address>{}</wsa:Address></wsa:EndpointReference><smp:RequireBusinessLevelSignature>false</smp:RequireBusinessLevelSignature><smp:Certificate>{}</smp:Certificate><smp:ServiceDescription>Peppol AS4 access point</smp:ServiceDescription><smp:TechnicalContactUrl>{}</smp:TechnicalContactUrl></smp:Endpoint></smp:ServiceEndpointList></smp:Process>",
                esc_attr(&p.scheme),
                esc(&p.value),
                esc(ap_url),
                ap_cert.base64(),
                esc(contact)
            )
        })
        .collect();
    format!(
        "<smp:ServiceMetadata xmlns:smp=\"{SMP_NS}\" xmlns:id=\"{IDS_NS}\" xmlns:wsa=\"{WSA_NS}\"><smp:ServiceInformation><id:ParticipantIdentifier scheme=\"{}\">{}</id:ParticipantIdentifier><id:DocumentIdentifier scheme=\"{}\">{}</id:DocumentIdentifier><smp:ProcessList>{procs}</smp:ProcessList></smp:ServiceInformation></smp:ServiceMetadata>",
        esc_attr(&participant.scheme),
        esc(&participant.value),
        esc_attr(&doctype.scheme),
        esc(&doctype.value)
    )
}

/// The same signed with the SMP's key: a SignedServiceMetadata.
pub fn signed_metadata_xml(
    smp: &Credentials,
    participant: &Id,
    doctype: &Id,
    processes: &[Id],
    ap_url: &str,
    contact: &str,
    ap_cert: &Cert,
) -> String {
    sign(smp, &service_metadata_xml(participant, doctype, processes, ap_url, contact, ap_cert))
}

/// A SignedServiceMetadata of a ServiceMetadata (enveloped, C14N 1.0, RSA-SHA256).
pub fn sign(smp: &Credentials, metadata: &str) -> String {
    let unsigned = format!("<smp:SignedServiceMetadata xmlns:smp=\"{SMP_NS}\">{metadata}</smp:SignedServiceMetadata>");
    let doc = Document::parse(&unsigned).expect("our own metadata parses");
    let digest = dsig::sha256(c14n::canonicalize(&doc, doc.root, Mode::Inclusive, None).as_bytes());
    let signed_info = dsig::signed_info_xml(&dsig::reference_xml(&RefKind::Enveloped, &digest), true);
    let with_sig = unsigned.replace(
        "</smp:SignedServiceMetadata>",
        &format!(
            "<ds:Signature xmlns:ds=\"{DS}\">{signed_info}<ds:SignatureValue>AAAA</ds:SignatureValue><ds:KeyInfo><ds:X509Data><ds:X509Certificate>{}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></ds:Signature></smp:SignedServiceMetadata>",
            smp.cert.base64()
        ),
    );
    let doc = Document::parse(&with_sig).expect("our own metadata parses");
    let sig_node = doc.children(doc.root).nth(1).expect("signature");
    let parsed = dsig::parse(&doc, sig_node, Profile::Smp).expect("our own signature parses");
    let value = dsig::sign(&dsig::signed_info_c14n(&doc, &parsed), &smp.key);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>{}",
        with_sig.replacen(
            "<ds:SignatureValue>AAAA</ds:SignatureValue>",
            &format!("<ds:SignatureValue>{}</ds:SignatureValue>", dsig::b64(&value)),
            1
        )
    )
}

/// The business card our SMP serves for a participant: one entity, its name and country.
pub fn business_card_xml(participant: &Id, name: &str, country: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><BusinessCard xmlns=\"{CARD_NS}\"><ParticipantIdentifier scheme=\"{}\">{}</ParticipantIdentifier><BusinessEntity><Name>{}</Name><CountryCode>{}</CountryCode></BusinessEntity></BusinessCard>",
        esc_attr(&participant.scheme),
        esc(&participant.value),
        esc(name),
        esc(country)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bdxl_name_matches_the_sml_specification_example() {
        // SML 1.3.0: 0010:5798000000001 hashes to XUKHFQABQZIKI3YKVR2FHR4SNFA3PF5VPQ6K4TONV3LMVSY5ARVQ.
        assert_eq!(
            bdxl_name(&Id::participant("0010:5798000000001"), "participant.sml.test.tech.peppol.org."),
            "XUKHFQABQZIKI3YKVR2FHR4SNFA3PF5VPQ6K4TONV3LMVSY5ARVQ.iso6523-actorid-upis.participant.sml.test.tech.peppol.org"
        );
    }

    #[test]
    fn dates_with_non_ascii_text_are_unreadable_not_a_panic() {
        // Byte 10 falls inside the two-byte e-acute.
        assert_eq!(instant("2026-01-0\u{e9}x"), None);
        assert_eq!(instant("2026-01-01\u{e9}"), None);
        assert!(!active(Some("2026-01-0\u{e9}x".into()), None, time::OffsetDateTime::now_utc()));
        assert!(instant("2026-01-01").is_some() && instant("2026-01-01+04:00").is_some());
    }

    /// A correctly signed answer to another question, of another time, or of another kind is no answer.
    #[test]
    fn signed_metadata_answers_only_what_was_asked() {
        let (smp, ap) = (
            crate::testpki::self_signed_credentials("PSM000001"),
            crate::testpki::self_signed_credentials("POP000001"),
        );
        let (p, d) = (Id::participant("0235:1000000001"), Id::new("busdox-docid-qns", "urn:x::X##c::2.1"));
        let process = Id::new("cenbii-procid-ubl", "urn:p");
        let ask = |xml: &str, p: &Id, d: &Id, process: &Id, now: &str| {
            read_signed_metadata(xml, p, d, process, &|_| Ok(()), now).map(|e| e.url).map_err(|e| e.0)
        };
        let xml = signed_metadata_xml(
            &smp,
            &p,
            &d,
            std::slice::from_ref(&process),
            "https://ap.test/as4",
            "https://ap.test/as4",
            &ap.cert,
        );
        let now = "2026-12-16T10:00:00Z";
        assert_eq!(ask(&xml, &p, &d, &process, now).unwrap(), "https://ap.test/as4");
        let other = Id::new("x", "y");
        for (answer, why) in [
            (ask(&xml, &other, &d, &process, now), "another participant"),
            (ask(&xml, &p, &other, &process, now), "another document type"),
            (ask(&xml, &p, &d, &other, now), "no active AS4 endpoint"),
            (ask(&xml, &p, &d, &process, "today"), "bad current time"),
            (ask("<x/>", &p, &d, &process, now), "not a SignedServiceMetadata"),
            (ask(&xml.replace("https://ap.test/as4", "https://evil.test/"), &p, &d, &process, now), "digest mismatch"),
            (
                ask(&format!("<s:SignedServiceMetadata xmlns:s=\"{SMP_NS}\"/>"), &p, &d, &process, now),
                "must hold ServiceMetadata and one Signature",
            ),
            (
                read_signed_metadata(&xml, &p, &d, &process, &|_| Err("stranger".into()), now)
                    .map(|e| e.url)
                    .map_err(|e| e.0),
                "stranger",
            ),
        ] {
            let e = answer.expect_err(why);
            assert!(e.contains(why), "{why}: {e}");
        }
        assert_eq!(service_group_doctypes("<x/>").unwrap_err().0, "not a ServiceGroup");
        // Dates without a zone are UTC; an endpoint is active from the first moment up to, not at, the last.
        let (at, day) = (instant("2026-12-16T10:00:00").unwrap(), |s: &str| Some(s.to_string()));
        assert_eq!(Some(at), instant(now));
        assert!(
            active(day(now), day("2026-12-17"), at)
                && !active(None, day(now), at)
                && !active(day("2026-12-17"), None, at)
        );
    }

    /// A redirect is signed like the metadata itself, and nobody but the SMP it names may answer in its place.
    #[test]
    fn a_redirect_is_verified_and_names_the_certificate_of_the_other_smp() {
        let (smp, other) = (
            crate::testpki::self_signed_credentials("PSM000001"),
            crate::testpki::self_signed_credentials("PSM000002"),
        );
        let there = "https://other.test/iso6523-actorid-upis%3A%3A0235%3A1000000001/services/x";
        let to = |attributes: &str, uid: &str| {
            let to = format!("<smp:Redirect{attributes}><smp:CertificateUID>{uid}</smp:CertificateUID></smp:Redirect>");
            sign(&smp, &format!("<smp:ServiceMetadata xmlns:smp=\"{SMP_NS}\">{to}</smp:ServiceMetadata>"))
        };
        let read = |xml: &str| read_redirect(xml, &|_| Ok(())).map_err(|e| e.0);
        let xml = to(&format!(" href=\"{there}\""), "C=AE,O=Fiscenvo ASP test,CN=PSM000002");
        let redirect = read(&xml).unwrap().unwrap();
        assert_eq!((redirect.href.as_str(), redirect.names(&other.cert)), (there, Ok(())));
        assert!(redirect.names(&smp.cert).unwrap_err().contains("PSM000001"));
        assert!(read_redirect(&xml, &|_| Err("stranger".into())).unwrap_err().0.contains("stranger"));
        assert!(read(&xml.replace("other.test", "evil.test")).unwrap_err().contains("digest mismatch"));
        assert!(read(&xml.replace("PSM000002", "PSM000003")).unwrap_err().contains("digest mismatch"));
        for incomplete in [to("", "CN=PSM000002"), to(&format!(" href=\"{there}\""), " ")] {
            assert!(read(&incomplete).unwrap_err().contains("without the address or the certificate"));
        }
        // Where the metadata is expected it is refused, and the metadata is no redirect.
        let (p, d, process) = (Id::participant("0235:1000000001"), Id::new("a", "b"), Id::new("c", "d"));
        let metadata = |xml: &str| {
            read_signed_metadata(xml, &p, &d, &process, &|_| Ok(()), "2026-12-16T10:00:00Z")
                .map(|e| e.url)
                .map_err(|e| e.0)
        };
        assert!(metadata(&xml).unwrap_err().contains("only the first one is followed"));
        let itself = signed_metadata_xml(
            &smp,
            &p,
            &d,
            std::slice::from_ref(&process),
            "https://ap.test",
            "https://ap.test",
            &other.cert,
        );
        assert_eq!((read(&itself), metadata(&itself).as_deref()), (Ok(None), Ok("https://ap.test")));
        let empty = sign(&smp, &format!("<smp:ServiceMetadata xmlns:smp=\"{SMP_NS}\"/>"));
        assert_eq!((read(&empty), metadata(&empty)), (Ok(None), Err("no ServiceInformation".into())));
    }

    #[test]
    fn a_business_card_is_one_entity_with_its_name_and_country() {
        let card = business_card_xml(&Id::participant("0208:0404616494"), "Dupont & Fils <SA>", "BE");
        let doc = Document::parse(&card).unwrap();
        let names = |n: NodeId| doc.children(n).map(|c| (doc.el(c).local.clone(), doc.text(c))).collect::<Vec<_>>();
        assert!(doc.is(doc.root, CARD_NS, "BusinessCard"));
        let parts: Vec<NodeId> = doc.children(doc.root).collect();
        assert_eq!(names(doc.root)[0], ("ParticipantIdentifier".into(), "0208:0404616494".into()));
        assert_eq!(doc.attr(parts[0], None, "scheme"), Some("iso6523-actorid-upis"));
        assert_eq!((parts.len(), doc.is(parts[1], CARD_NS, "BusinessEntity")), (2, true));
        assert_eq!(
            names(parts[1]),
            [("Name".to_string(), "Dupont & Fils <SA>".to_string()), ("CountryCode".into(), "BE".into())]
        );
    }

    #[test]
    fn naptr_targets() {
        assert_eq!(naptr_target("!^.*$!https://smp.example.ae!", false).unwrap(), "https://smp.example.ae");
        // What the production SML publishes (participant.sml.prod.tech.peppol.org, 16 December 2026): the same
        // whole-string replacement written without anchors.
        assert_eq!(naptr_target("!.*!https://smp.elma-smp.no/!", false).unwrap(), "https://smp.elma-smp.no");
        for bad in [
            "!^.*$!http://smp.example.ae!",
            "!^.*$!https://u:p@smp!",
            "!^.*$!https://smp/?x=1!",
            "!^(.*)$!https://x\\1!",
            "!^.*!https://smp.example.ae!",
            "!.+!https://smp.example.ae!",
            "",
            "!^.*$!https://x!y",
        ] {
            assert!(naptr_target(bad, false).is_err(), "{bad}");
        }
        assert!(naptr_target("!^.*$!http://smp.local:8082!", true).is_ok());
    }

    #[test]
    fn urls_and_wildcards() {
        let p = Id::participant("0235:1000000001");
        let d = Id::new(
            WILDCARD,
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
        );
        let url = service_metadata_url("https://smp.example", &p, &d);
        assert_eq!(
            url,
            "https://smp.example/iso6523-actorid-upis%3A%3A0235%3A1000000001/services/peppol-doctype-wildcard%3A%3Aurn%3Aoasis%3Anames%3Aspecification%3Aubl%3Aschema%3Axsd%3AInvoice-2%3A%3AInvoice%23%23urn%3Apeppol%3Apint%3Abilling-1%40ae-1%3A%3A2.1"
        );
        let generic = Id::new(
            WILDCARD,
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1*::2.1",
        );
        let ae = Id::new(
            WILDCARD,
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1*::2.1",
        );
        let cn = Id::new(
            WILDCARD,
            "urn:oasis:names:specification:ubl:schema:xsd:CreditNote-2::CreditNote##urn:peppol:pint:billing-1@ae-1*::2.1",
        );
        assert_eq!(best_match(&d, &[generic.clone(), ae.clone(), cn.clone()]), Some(ae.clone()));
        assert_eq!(best_match(&d, &[generic.clone(), cn.clone()]), Some(generic.clone()));
        assert_eq!(best_match(&d, &[cn]), None);
        // Whole parts only (BR-PDM): `…@ae-1*` is no registration for a customization `…@ae-10`.
        let ae10 = Id::new(WILDCARD, &d.value.replace("@ae-1::", "@ae-10::"));
        assert_eq!(best_match(&ae10, std::slice::from_ref(&ae)), None);
        assert_eq!(best_match(&ae10, &[ae.clone(), generic.clone()]), Some(generic.clone()));
        // UAE production participants (17 December 2026) register PINT AE both ways under the wildcard scheme:
        // without the `*` (the code list's identifier, matched exactly) and with it (matched as a prefix).
        let starred = Id::new(WILDCARD, &d.value.replace("@ae-1::", "@ae-1*::"));
        assert_eq!(best_match(&d, std::slice::from_ref(&d)), Some(d.clone()));
        assert_eq!(best_match(&d, std::slice::from_ref(&starred)), Some(starred));
        // One of them registers the AE Tax Data Document under the wildcard scheme; code list 9.8 names it under
        // busdox-docid-qns, which is what we look up: another scheme is another identifier.
        let tdd = "urn:peppol:schema:taxdata:1.0::TaxData##urn:peppol:taxdata:ae-1::1.0";
        assert_eq!(best_match(&Id::new("busdox-docid-qns", tdd), &[Id::new(WILDCARD, tdd)]), None);
        // Nor does a pattern of the wildcard scheme answer a lookup under another scheme.
        let pattern = Id::new(WILDCARD, &tdd.replace("ae-1::", "ae-1*::"));
        assert_eq!(best_match(&Id::new("busdox-docid-qns", tdd), std::slice::from_ref(&pattern)), None);
        assert_eq!(best_match(&Id::new(WILDCARD, tdd), std::slice::from_ref(&pattern)), Some(pattern));
        // A pattern ending in `@` stands for any further part.
        let open = Id::new(WILDCARD, &d.value.replace("@ae-1::", "@*::"));
        assert_eq!(best_match(&d, std::slice::from_ref(&open)), Some(open));
        let sg = service_group_xml("https://smp.example", &p, std::slice::from_ref(&d));
        assert_eq!(service_group_doctypes(&sg).unwrap(), vec![d]);
    }
}
