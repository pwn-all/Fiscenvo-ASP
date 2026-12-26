//! The XML-DSig subset the Peppol AS4 profile and Peppol SMP use, nothing more: RSA-SHA256 over a SignedInfo
//! canonicalised with (exclusive) C14N, SHA-256 digests, and per reference either an exclusive-C14N transform
//! (an element by id), the SwA attachment-content transform (a MIME part), or the enveloped-signature
//! transform (the whole document, SMP). Every other algorithm, transform or element is refused.

use base64::Engine;
use rsa::pkcs1v15::{Signature, SigningKey, VerifyingKey};
use rsa::signature::{SignatureEncoding, Signer, Verifier};
use rsa::{PrivateKey, PublicKey};
use sha2::{Digest, Sha256};

use crate::c14n::{self, C14N, EXC_C14N, Mode};
use crate::xml::{Document, NodeId, XmlError};

pub const DS: &str = "http://www.w3.org/2000/09/xmldsig#";
pub const EC: &str = "http://www.w3.org/2001/10/xml-exc-c14n#";
pub const RSA_SHA256: &str = "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256";
pub const SHA256: &str = "http://www.w3.org/2001/04/xmlenc#sha256";
pub const ENVELOPED: &str = "http://www.w3.org/2000/09/xmldsig#enveloped-signature";
/// Limits that keep work before the signature check small: PrefixList entries and references per signature.
pub const MAX_PREFIXES: usize = 32;
pub const MAX_REFERENCES: usize = 18;

pub const ATTACHMENT_CONTENT_SIGNATURE: &str =
    "http://docs.oasis-open.org/wss/oasis-wss-SwAProfile-1.1#Attachment-Content-Signature-Transform";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DsigError {
    #[error("signature structure: {0}")]
    Structure(String),
    #[error("digest mismatch for {0}")]
    Digest(String),
    #[error("signature value does not verify")]
    Signature,
}

impl From<XmlError> for DsigError {
    fn from(e: XmlError) -> Self {
        DsigError::Structure(e.0)
    }
}

fn bad<T>(m: impl Into<String>) -> Result<T, DsigError> {
    Err(DsigError::Structure(m.into()))
}

pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn unb64(s: &str) -> Result<Vec<u8>, DsigError> {
    let clean: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(clean).map_err(|_| DsigError::Structure("bad base64".into()))
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// What a reference points at, with its one allowed transform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefKind {
    /// `#id`: an element in this document, exclusive C14N (with its InclusiveNamespaces PrefixList).
    Element { id: String, prefixes: Vec<String> },
    /// `cid:…`: a MIME attachment's content octets.
    Attachment { cid: String },
    /// `""`: the whole document minus this signature (SMP).
    Enveloped,
}

#[derive(Debug, Clone)]
pub struct Reference {
    pub node: NodeId,
    pub kind: RefKind,
    pub digest: Vec<u8>,
}

#[derive(Debug)]
pub struct ParsedSignature {
    pub signature: NodeId,
    pub signed_info: NodeId,
    pub c14n: Vec<String>,
    pub inclusive: bool,
    pub references: Vec<Reference>,
    pub value: Vec<u8>,
    pub key_info: Option<NodeId>,
}

/// Which shapes a caller accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// AS4 messages and receipts: exclusive C14N, `#id` and `cid:` references.
    As4,
    /// Peppol SMP: (inclusive) C14N, one `""` reference with only the enveloped-signature transform.
    Smp,
}

fn no_non_ws_text(doc: &Document, id: NodeId) -> Result<(), DsigError> {
    for &c in &doc.el(id).children {
        if let crate::xml::Kind::Text(t) = &doc.nodes[c].kind
            && !t.trim().is_empty()
        {
            return bad(format!("unexpected text in {}", doc.el(id).local));
        }
    }
    Ok(())
}

fn empty_element(doc: &Document, id: NodeId, msg: &str) -> Result<(), DsigError> {
    if doc.children(id).next().is_some() {
        return bad(msg);
    }
    no_non_ws_text(doc, id)
}

fn only_children(doc: &Document, id: NodeId, allowed: &[&str]) -> Result<(), DsigError> {
    no_non_ws_text(doc, id)?;
    for c in doc.children(id) {
        let e = doc.el(c);
        if e.ns.as_deref() != Some(DS) || !allowed.contains(&e.local.as_str()) {
            return bad(format!("unexpected element {} in {}", e.local, doc.el(id).local));
        }
    }
    Ok(())
}

fn algorithm(doc: &Document, id: NodeId) -> Result<&str, DsigError> {
    doc.attr(id, None, "Algorithm")
        .ok_or_else(|| DsigError::Structure(format!("{} without Algorithm", doc.el(id).local)))
}

/// `ec:InclusiveNamespaces PrefixList` below a c14n method or transform; nothing else is allowed there.
fn prefix_list(doc: &Document, id: NodeId) -> Result<Vec<String>, DsigError> {
    no_non_ws_text(doc, id)?;
    let mut kids = doc.children(id);
    let out = match kids.next() {
        None => Vec::new(),
        Some(c) if doc.is(c, EC, "InclusiveNamespaces") => {
            empty_element(doc, c, "ec:InclusiveNamespaces must be empty")?;
            let mut list: Vec<String> =
                doc.attr(c, None, "PrefixList").unwrap_or("").split_ascii_whitespace().map(str::to_string).collect();
            list.sort();
            list.dedup();
            if list.len() > MAX_PREFIXES {
                return bad("PrefixList too long");
            }
            list
        }
        Some(_) => return bad("only ec:InclusiveNamespaces is allowed in a C14N method"),
    };
    if kids.next().is_some() {
        return bad("only one ec:InclusiveNamespaces is allowed in a C14N method");
    }
    Ok(out)
}

/// Parses `ds:Signature` strictly for `profile`.
pub fn parse(doc: &Document, signature: NodeId, profile: Profile) -> Result<ParsedSignature, DsigError> {
    if !doc.is(signature, DS, "Signature") {
        return bad("not a ds:Signature");
    }
    only_children(doc, signature, &["SignedInfo", "SignatureValue", "KeyInfo"])?;
    let signed_info = doc.one_child(signature, DS, "SignedInfo")?;
    let value_node = doc.one_child(signature, DS, "SignatureValue")?;
    let key_info = doc.child(signature, DS, "KeyInfo");
    if doc.children_named(signature, DS, "KeyInfo").count() > 1 {
        return bad("more than one KeyInfo");
    }
    // SignedInfo, SignatureValue, KeyInfo in this order.
    let order: Vec<NodeId> = doc.children(signature).collect();
    if order[0] != signed_info || order.get(1) != Some(&value_node) {
        return bad("Signature children out of order");
    }
    only_children(doc, signed_info, &["CanonicalizationMethod", "SignatureMethod", "Reference"])?;
    let cm = doc.one_child(signed_info, DS, "CanonicalizationMethod")?;
    let (inclusive, c14n) = match (algorithm(doc, cm)?, profile) {
        (EXC_C14N, _) => (false, prefix_list(doc, cm)?),
        (C14N, Profile::Smp) => {
            empty_element(doc, cm, "inclusive C14N takes no parameters")?;
            (true, Vec::new())
        }
        (a, _) => return bad(format!("canonicalization {a} is not allowed")),
    };
    let sm = doc.one_child(signed_info, DS, "SignatureMethod")?;
    if algorithm(doc, sm)? != RSA_SHA256 {
        return bad("only RSA-SHA256 signatures are accepted");
    }
    empty_element(doc, sm, "only RSA-SHA256 signatures are accepted")?;
    let mut references = Vec::new();
    for r in doc.children_named(signed_info, DS, "Reference") {
        if references.len() == MAX_REFERENCES {
            return bad("too many references");
        }
        references.push(reference(doc, r, profile)?);
    }
    if references.is_empty() {
        return bad("no references");
    }
    if profile == Profile::Smp && references.len() != 1 {
        return bad("an SMP signature has exactly one reference");
    }
    let value = unb64(&doc.leaf_text(value_node)?)?;
    Ok(ParsedSignature { signature, signed_info, c14n, inclusive, references, value, key_info })
}

/// Only the attributes XML-DSig defines for each element may appear in a Reference and below it (the receipt
/// repeats these elements, so they must stay small and plain).
fn plain_attributes(doc: &Document, id: NodeId) -> Result<(), DsigError> {
    let e = doc.el(id);
    let allowed: &[&str] = match (e.ns.as_deref(), e.local.as_str()) {
        (Some(DS), "Reference") => &["URI", "Id", "Type"],
        (Some(DS), "Transform" | "DigestMethod") => &["Algorithm"],
        (Some(EC), "InclusiveNamespaces") => &["PrefixList"],
        (Some(DS), "Transforms" | "DigestValue") => &[],
        _ => return bad(format!("unexpected element {}", e.local)),
    };
    if e.attrs.iter().any(|a| a.ns.is_some() || !allowed.contains(&a.local.as_str())) {
        return bad(format!("unexpected attribute in {}", e.local));
    }
    doc.children(id).try_for_each(|c| plain_attributes(doc, c))
}

fn reference(doc: &Document, r: NodeId, profile: Profile) -> Result<Reference, DsigError> {
    only_children(doc, r, &["Transforms", "DigestMethod", "DigestValue"])?;
    let uri = doc.attr(r, None, "URI").ok_or_else(|| DsigError::Structure("Reference without URI".into()))?;
    let dm = doc.one_child(r, DS, "DigestMethod")?;
    if algorithm(doc, dm)? != SHA256 {
        return bad("only SHA-256 digests are accepted");
    }
    empty_element(doc, dm, "only SHA-256 digests are accepted")?;
    let dv_text = doc.leaf_text(doc.one_child(r, DS, "DigestValue")?)?;
    if dv_text.len() > 256 {
        return bad("DigestValue is too long");
    }
    let digest = unb64(&dv_text)?;
    if digest.len() != 32 {
        return bad("SHA-256 digest must be 32 bytes");
    }
    let transforms: Vec<NodeId> = match doc.child(r, DS, "Transforms") {
        Some(t) => {
            only_children(doc, t, &["Transform"])?;
            doc.children(t).collect()
        }
        None => Vec::new(),
    };
    if doc.children_named(r, DS, "Transforms").count() > 1 || transforms.len() != 1 {
        return bad(format!("reference {uri} must have exactly one transform"));
    }
    let t = transforms[0];
    let alg = algorithm(doc, t)?;
    let kind = match (profile, uri, alg) {
        (Profile::As4, u, EXC_C14N) if u.len() > 1 && u.starts_with('#') => {
            RefKind::Element { id: u[1..].to_string(), prefixes: prefix_list(doc, t)? }
        }
        (Profile::As4, u, ATTACHMENT_CONTENT_SIGNATURE) if u.len() > 4 && u.starts_with("cid:") => {
            empty_element(doc, t, "attachment transform takes no parameters")?;
            RefKind::Attachment { cid: u[4..].to_string() }
        }
        (Profile::Smp, "", ENVELOPED) => {
            empty_element(doc, t, "enveloped-signature transform takes no parameters")?;
            RefKind::Enveloped
        }
        _ => {
            return bad(format!("reference {uri:?} with transform {alg} is not allowed"));
        }
    };
    plain_attributes(doc, r)?;
    Ok(Reference { node: r, kind, digest })
}

/// The canonical SignedInfo, as signed.
pub fn signed_info_c14n(doc: &Document, sig: &ParsedSignature) -> String {
    let mode = if sig.inclusive { Mode::Inclusive } else { Mode::Exclusive(&sig.c14n) };
    c14n::canonicalize(doc, sig.signed_info, mode, None)
}

/// Checks the signature value over SignedInfo; digests are the caller's job (it knows what each reference
/// must point at).
pub fn verify_value(doc: &Document, sig: &ParsedSignature, key: &PublicKey) -> Result<(), DsigError> {
    let signature = Signature::try_from(sig.value.as_slice()).map_err(|_| DsigError::Signature)?;
    VerifyingKey::<Sha256>::new(key.clone())
        .verify(signed_info_c14n(doc, sig).as_bytes(), &signature)
        .map_err(|_| DsigError::Signature)
}

/// SHA-256 of an element's exclusive canonical form.
pub fn element_digest(doc: &Document, node: NodeId, prefixes: &[String]) -> [u8; 32] {
    sha256(c14n::canonicalize(doc, node, Mode::Exclusive(prefixes), None).as_bytes())
}

pub fn check_digest(expected: &[u8], actual: &[u8; 32], what: &str) -> Result<(), DsigError> {
    if expected == actual { Ok(()) } else { Err(DsigError::Digest(what.into())) }
}

/// RSA-SHA256 (PKCS#1 v1.5) signature of the canonical SignedInfo.
pub fn sign(canonical_signed_info: &str, key: &PrivateKey) -> Vec<u8> {
    SigningKey::<Sha256>::new(key.clone()).sign(canonical_signed_info.as_bytes()).to_vec()
}

/// A `ds:Reference` as we write it.
pub fn reference_xml(kind: &RefKind, digest: &[u8; 32]) -> String {
    let (uri, transform) = match kind {
        RefKind::Element { id, .. } => (format!("#{id}"), EXC_C14N),
        RefKind::Attachment { cid } => (format!("cid:{cid}"), ATTACHMENT_CONTENT_SIGNATURE),
        RefKind::Enveloped => (String::new(), ENVELOPED),
    };
    format!(
        "<ds:Reference URI=\"{}\"><ds:Transforms><ds:Transform Algorithm=\"{transform}\"/></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue>{}</ds:DigestValue></ds:Reference>",
        crate::xml::esc_attr(&uri),
        b64(digest)
    )
}

/// `ds:SignedInfo` with exclusive C14N and RSA-SHA256 (C14N 1.0 when `inclusive`, for SMP responses).
pub fn signed_info_xml(references: &str, inclusive: bool) -> String {
    let cm = if inclusive { C14N } else { EXC_C14N };
    format!(
        "<ds:SignedInfo><ds:CanonicalizationMethod Algorithm=\"{cm}\"/><ds:SignatureMethod Algorithm=\"{RSA_SHA256}\"/>{references}</ds:SignedInfo>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig_with_ref(reference: &str) -> String {
        let dv = b64(&[0x42u8; 32]);
        let r = reference.replace("{DV}", &dv);
        format!(
            "<ds:Signature xmlns:ds=\"{DS}\" xmlns:ec=\"{EC}\">\
             <ds:SignedInfo>\
             <ds:CanonicalizationMethod Algorithm=\"{EXC_C14N}\"/>\
             <ds:SignatureMethod Algorithm=\"{RSA_SHA256}\"/>\
             {r}\
             </ds:SignedInfo>\
             <ds:SignatureValue>{dv}</ds:SignatureValue>\
             </ds:Signature>"
        )
    }

    #[test]
    fn reference_rejects_injected_text_elements_and_misplaced_attributes() {
        // Baseline valid AS4 reference with indentation whitespace and InclusiveNamespaces PrefixList.
        let valid = format!(
            "<ds:Reference URI=\"#body\">\n  \
             <ds:Transforms>\n    \
             <ds:Transform Algorithm=\"{EXC_C14N}\">\n      \
             <ec:InclusiveNamespaces PrefixList=\"S12\"/>\n    \
             </ds:Transform>\n  \
             </ds:Transforms>\n  \
             <ds:DigestMethod Algorithm=\"{SHA256}\"/>\n  \
             <ds:DigestValue>{{DV}}</ds:DigestValue>\n\
             </ds:Reference>"
        );
        let doc = Document::parse(&sig_with_ref(&valid)).unwrap();
        assert!(parse(&doc, doc.root, Profile::As4).is_ok());

        let injected = [
            // Non-whitespace text inside ds:Reference
            format!(
                "<ds:Reference URI=\"#body\">injected<ds:Transforms><ds:Transform Algorithm=\"{EXC_C14N}\"/></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue>{{DV}}</ds:DigestValue></ds:Reference>"
            ),
            // Non-whitespace text inside ds:Transforms
            format!(
                "<ds:Reference URI=\"#body\"><ds:Transforms>injected<ds:Transform Algorithm=\"{EXC_C14N}\"/></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue>{{DV}}</ds:DigestValue></ds:Reference>"
            ),
            // Non-whitespace text inside ds:Transform
            format!(
                "<ds:Reference URI=\"#body\"><ds:Transforms><ds:Transform Algorithm=\"{EXC_C14N}\">injected</ds:Transform></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue>{{DV}}</ds:DigestValue></ds:Reference>"
            ),
            // Non-whitespace text inside ds:DigestMethod
            format!(
                "<ds:Reference URI=\"#body\"><ds:Transforms><ds:Transform Algorithm=\"{EXC_C14N}\"/></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\">injected</ds:DigestMethod><ds:DigestValue>{{DV}}</ds:DigestValue></ds:Reference>"
            ),
            // Child element inside ec:InclusiveNamespaces
            format!(
                "<ds:Reference URI=\"#body\"><ds:Transforms><ds:Transform Algorithm=\"{EXC_C14N}\"><ec:InclusiveNamespaces PrefixList=\"S12\"><ec:Evil/></ec:InclusiveNamespaces></ds:Transform></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue>{{DV}}</ds:DigestValue></ds:Reference>"
            ),
            // Non-whitespace text inside ec:InclusiveNamespaces
            format!(
                "<ds:Reference URI=\"#body\"><ds:Transforms><ds:Transform Algorithm=\"{EXC_C14N}\"><ec:InclusiveNamespaces PrefixList=\"S12\">injected</ec:InclusiveNamespaces></ds:Transform></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue>{{DV}}</ds:DigestValue></ds:Reference>"
            ),
            // Non-whitespace text inside attachment Transform
            format!(
                "<ds:Reference URI=\"cid:p1\"><ds:Transforms><ds:Transform Algorithm=\"{ATTACHMENT_CONTENT_SIGNATURE}\">injected</ds:Transform></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue>{{DV}}</ds:DigestValue></ds:Reference>"
            ),
            // Misplaced attribute on DigestValue
            format!(
                "<ds:Reference URI=\"#body\"><ds:Transforms><ds:Transform Algorithm=\"{EXC_C14N}\"/></ds:Transforms><ds:DigestMethod Algorithm=\"{SHA256}\"/><ds:DigestValue URI=\"injected\">{{DV}}</ds:DigestValue></ds:Reference>"
            ),
        ];
        for (i, bad_ref) in injected.iter().enumerate() {
            let doc = Document::parse(&sig_with_ref(bad_ref)).unwrap();
            assert!(parse(&doc, doc.root, Profile::As4).is_err(), "case {i} must be rejected: {bad_ref}");
        }
    }

    #[test]
    fn a_signature_of_another_shape_is_refused_for_its_reason() {
        let digest = b64(&[0x42u8; 32]);
        let one = reference_xml(&RefKind::Element { id: "body".into(), prefixes: vec![] }, &[0x42; 32]);
        let good = sig_with_ref(&one);
        let signed_info = format!("<ds:SignedInfo>{}</ds:SignedInfo>", {
            let from = good.find("<ds:SignedInfo>").unwrap() + "<ds:SignedInfo>".len();
            &good[from..good.find("</ds:SignedInfo>").unwrap()]
        });
        let value = format!("<ds:SignatureValue>{digest}</ds:SignatureValue>");
        let (method, end) =
            (format!("<ds:CanonicalizationMethod Algorithm=\"{EXC_C14N}\""), "</ds:CanonicalizationMethod>");
        let transforms = &one[one.find("<ds:Transforms>").unwrap()..one.find("<ds:DigestMethod").unwrap()];
        let refused = |xml: String, profile: Profile| {
            let doc = Document::parse(&xml).unwrap();
            parse(&doc, doc.root, profile).expect_err(&xml).to_string()
        };
        for (from, to, why) in [
            (&*format!("{method}/>"), format!("{method}><ds:X/>{end}"), "only ec:InclusiveNamespaces is allowed"),
            (
                &*format!("{method}/>"),
                format!("{method}>{}{end}", "<ec:InclusiveNamespaces/>".repeat(2)),
                "only one ec:InclusiveNamespaces",
            ),
            ("</ds:Signature>", "<ds:KeyInfo/><ds:KeyInfo/></ds:Signature>".into(), "more than one KeyInfo"),
            (&*format!("{signed_info}{value}"), format!("{value}{signed_info}"), "out of order"),
            (&*value, String::new(), "missing SignatureValue"),
            (&*one, String::new(), "no references"),
            (&*one, one.repeat(MAX_REFERENCES + 1), "too many references"),
            (&*digest, "A".repeat(260), "DigestValue is too long"),
            (&*digest, b64(&[1; 31]), "must be 32 bytes"),
            (transforms, String::new(), "exactly one transform"),
            (transforms, transforms.repeat(2), "exactly one transform"),
            (" URI=", " Uri=".into(), "Reference without URI"),
        ] {
            assert!(good.contains(from), "{from}");
            let e = refused(good.replacen(from, &to, 1), Profile::As4);
            assert!(e.contains(why), "{why}: {e}");
        }
        let enveloped = reference_xml(&RefKind::Enveloped, &[0x42; 32]);
        assert!(refused(sig_with_ref(&enveloped.repeat(2)), Profile::Smp).contains("exactly one reference"));
        assert!(refused("<x/>".into(), Profile::Smp).contains("not a ds:Signature"));
    }
}
