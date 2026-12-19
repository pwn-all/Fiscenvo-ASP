//! The Peppol Business Message Envelope (SBDH, Peppol Envelope Specification 2.0.2): the
//! StandardBusinessDocument that wraps every business document on the network.

use crate::xml::{self, Document, esc};

pub const SBDH_NS: &str = "http://www.unece.org/cefact/namespaces/StandardBusinessDocumentHeader";
pub const PARTICIPANT_SCHEME: &str = "iso6523-actorid-upis";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("SBDH: {0}")]
pub struct SbdhError(pub String);

impl From<xml::XmlError> for SbdhError {
    fn from(e: xml::XmlError) -> Self {
        SbdhError(e.0)
    }
}

/// A Peppol identifier: scheme and value (e.g. `iso6523-actorid-upis` and `0235:1234567890`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id {
    pub scheme: String,
    pub value: String,
}

impl Id {
    pub fn new(scheme: &str, value: &str) -> Id {
        Id { scheme: scheme.into(), value: value.into() }
    }

    pub fn participant(value: &str) -> Id {
        Id::new(PARTICIPANT_SCHEME, value)
    }

    /// Parses `scheme::value`.
    pub fn parse(s: &str) -> Option<Id> {
        let (scheme, value) = s.split_once("::")?;
        (!scheme.is_empty() && !value.is_empty()).then(|| Id::new(scheme, value))
    }

    /// `scheme::value`, the form ebMS Action, SMP URLs and logs use.
    pub fn uri(&self) -> String {
        format!("{}::{}", self.scheme, self.value)
    }

    /// Participant identifiers compare case-insensitively (Policy for use of Identifiers, POLICY 2/3).
    pub fn same_participant(&self, other: &Id) -> bool {
        self.scheme.eq_ignore_ascii_case(&other.scheme) && self.value.eq_ignore_ascii_case(&other.value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub sender: Id,
    pub receiver: Id,
    pub document_type: Id,
    pub process: Id,
    pub instance_id: String,
    /// Namespace of the business document's root element.
    pub standard: String,
    pub type_version: String,
    /// Local name of the business document's root element.
    pub doc_type: String,
    pub created: String,
    /// ISO 3166-1 alpha-2 country of C1 (Envelope 2.0 COUNTRY_C1).
    pub country_c1: Option<String>,
    /// Where C3 sends the Message Level Status, and when (MLS 1.1).
    pub mls_to: Option<Id>,
    pub mls_type: Option<String>,
}

fn scope(kind: &str, instance: &str, identifier: Option<&str>) -> String {
    let id = identifier.map(|i| format!("<Identifier>{}</Identifier>", esc(i))).unwrap_or_default();
    format!("<Scope><Type>{kind}</Type><InstanceIdentifier>{}</InstanceIdentifier>{id}</Scope>", esc(instance))
}

/// Wraps a business document (its XML declaration is dropped) in an SBD.
pub fn wrap(h: &Header, payload_xml: &str) -> String {
    let payload = strip_decl(payload_xml);
    let mut scopes = scope("DOCUMENTID", &h.document_type.value, Some(&h.document_type.scheme));
    scopes += &scope("PROCESSID", &h.process.value, Some(&h.process.scheme));
    if let Some(c) = &h.country_c1 {
        scopes += &scope("COUNTRY_C1", c, None);
    }
    if let Some(m) = &h.mls_to {
        scopes += &scope("MLS_TO", &m.value, Some(&m.scheme));
    }
    if let Some(t) = &h.mls_type {
        scopes += &scope("MLS_TYPE", t, None);
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<StandardBusinessDocument xmlns=\"{SBDH_NS}\"><StandardBusinessDocumentHeader><HeaderVersion>1.0</HeaderVersion><Sender><Identifier Authority=\"{}\">{}</Identifier></Sender><Receiver><Identifier Authority=\"{}\">{}</Identifier></Receiver><DocumentIdentification><Standard>{}</Standard><TypeVersion>{}</TypeVersion><InstanceIdentifier>{}</InstanceIdentifier><Type>{}</Type><CreationDateAndTime>{}</CreationDateAndTime></DocumentIdentification><BusinessScope>{scopes}</BusinessScope></StandardBusinessDocumentHeader>{payload}</StandardBusinessDocument>\n",
        xml::esc_attr(&h.sender.scheme),
        esc(&h.sender.value),
        xml::esc_attr(&h.receiver.scheme),
        esc(&h.receiver.value),
        esc(&h.standard),
        esc(&h.type_version),
        esc(&h.instance_id),
        esc(&h.doc_type),
        esc(&h.created),
    )
}

fn strip_decl(x: &str) -> &str {
    let t = x.trim_start_matches('\u{FEFF}').trim_start();
    if t.starts_with("<?xml")
        && let Some(i) = t.find("?>")
    {
        return t[i + 2..].trim_start();
    }
    t
}

fn text_of(doc: &Document, parent: usize, local: &str) -> Result<String, SbdhError> {
    let n = doc.one_child(parent, SBDH_NS, local)?;
    Ok(doc.leaf_text(n)?)
}

fn identifier(doc: &Document, parent: usize) -> Result<Id, SbdhError> {
    let id = doc.one_child(parent, SBDH_NS, "Identifier")?;
    let scheme = doc.attr(id, None, "Authority").ok_or_else(|| SbdhError("Identifier without Authority".into()))?;
    Ok(Id::new(scheme, &doc.leaf_text(id)?))
}

/// Parses an SBD and returns its header and the business document as a standalone XML string (namespace
/// declarations inherited from the envelope are copied onto the document's root element).
pub fn parse(sbd: &str) -> Result<(Header, String), SbdhError> {
    let doc = Document::parse(sbd)?;
    if !doc.is(doc.root, SBDH_NS, "StandardBusinessDocument") {
        return Err(SbdhError("not a StandardBusinessDocument".into()));
    }
    let kids: Vec<usize> = doc.children(doc.root).collect();
    if kids.len() != 2 || !doc.is(kids[0], SBDH_NS, "StandardBusinessDocumentHeader") {
        return Err(SbdhError("an SBD holds exactly a header and one business document".into()));
    }
    let (h, payload) = (kids[0], kids[1]);
    if text_of(&doc, h, "HeaderVersion")? != "1.0" {
        return Err(SbdhError("HeaderVersion must be 1.0".into()));
    }
    let sender = identifier(&doc, doc.one_child(h, SBDH_NS, "Sender")?)?;
    let receiver = identifier(&doc, doc.one_child(h, SBDH_NS, "Receiver")?)?;
    let di = doc.one_child(h, SBDH_NS, "DocumentIdentification")?;
    let mut header = Header {
        sender,
        receiver,
        document_type: Id::new("", ""),
        process: Id::new("", ""),
        instance_id: text_of(&doc, di, "InstanceIdentifier")?,
        standard: text_of(&doc, di, "Standard")?,
        type_version: text_of(&doc, di, "TypeVersion")?,
        doc_type: text_of(&doc, di, "Type")?,
        created: text_of(&doc, di, "CreationDateAndTime")?,
        country_c1: None,
        mls_to: None,
        mls_type: None,
    };
    let bs = doc.one_child(h, SBDH_NS, "BusinessScope")?;
    let mut mls_to_seen = false;
    let mut mls_to_invalid = false;
    let mut mls_type_seen = false;
    let mut mls_type_invalid = false;
    for s in doc.children_named(bs, SBDH_NS, "Scope") {
        let kind = text_of(&doc, s, "Type")?;
        let instance = text_of(&doc, s, "InstanceIdentifier")?;
        let ident = doc.child(s, SBDH_NS, "Identifier").map(|i| doc.leaf_text(i)).transpose()?;
        let unique = |set: bool| {
            if set { Err(SbdhError(format!("scope {kind} given twice"))) } else { Ok(()) }
        };
        match kind.as_str() {
            "DOCUMENTID" => {
                unique(!header.document_type.value.is_empty())?;
                header.document_type = Id::new(ident.as_deref().unwrap_or("busdox-docid-qns"), &instance);
            }
            "PROCESSID" => {
                unique(!header.process.value.is_empty())?;
                header.process = Id::new(ident.as_deref().unwrap_or("cenbii-procid-ubl"), &instance);
            }
            "COUNTRY_C1" => {
                unique(header.country_c1.is_some())?;
                header.country_c1 = Some(instance);
            }
            // Per SBDH 2.0.2 §2.6.1 / SPOG on MLS §5.1: MLS_TO requires an explicit <Identifier>
            // (do not synthesize iso6523-actorid-upis), and duplicate MLS_TO scopes are invalid so
            // C3 falls back to the sender's default 0242:<SPID>.
            "MLS_TO" => {
                if mls_to_seen {
                    mls_to_invalid = true;
                    header.mls_to = None;
                } else {
                    mls_to_seen = true;
                    if !mls_to_invalid {
                        header.mls_to = ident.filter(|i| !i.is_empty()).map(|scheme| Id::new(&scheme, &instance));
                    }
                }
            }
            // Per Peppol Network Policy Rule MLS-3: duplicate MLS_TYPE scopes are invalid so the
            // network default (FAILURE_ONLY) applies rather than silently letting the last win.
            "MLS_TYPE" => {
                if mls_type_seen {
                    mls_type_invalid = true;
                    header.mls_type = None;
                } else {
                    mls_type_seen = true;
                    if !mls_type_invalid {
                        header.mls_type = Some(instance);
                    }
                }
            }
            _ => {}
        }
    }
    if header.document_type.value.is_empty() || header.process.value.is_empty() {
        return Err(SbdhError("DOCUMENTID and PROCESSID scopes are required".into()));
    }
    let root = doc.el(payload);
    if root.ns.as_deref() != Some(header.standard.as_str()) || root.local != header.doc_type {
        return Err(SbdhError("Standard/Type do not match the business document".into()));
    }
    // Make the business document standalone.
    let mut raw = doc.raw(payload).to_string();
    let declared: Vec<Option<&str>> = root.ns_decls.iter().map(|(p, _)| p.as_deref()).collect();
    let inherited: String = doc
        .in_scope(payload)
        .into_iter()
        .filter(|(p, _)| !declared.contains(p))
        .map(|(p, uri)| match p {
            Some(p) => format!(" xmlns:{p}=\"{}\"", xml::esc_attr(uri)),
            None => format!(" xmlns=\"{}\"", xml::esc_attr(uri)),
        })
        .collect();
    let name_len = 1 + root.prefix.as_ref().map(|p| p.len() + 1).unwrap_or(0) + root.local.len();
    raw.insert_str(name_len, &inherited);
    Ok((header, raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header {
            sender: Id::participant("0235:1000000001"),
            receiver: Id::participant("0235:1000000002"),
            document_type: Id::new(
                "peppol-doctype-wildcard",
                "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
            ),
            process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
            instance_id: "a1b2".into(),
            standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
            type_version: "2.1".into(),
            doc_type: "Invoice".into(),
            created: "2026-12-16T10:00:00Z".into(),
            country_c1: Some("AE".into()),
            mls_to: Some(Id::new("iso6523-actorid-upis", "0242:000123")),
            mls_type: Some("ALWAYS_SEND".into()),
        }
    }

    #[test]
    fn wrap_and_parse() {
        let inv = "<?xml version=\"1.0\"?>\n<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"><a>&amp;</a></Invoice>";
        let sbd = wrap(&header(), inv);
        let (h, payload) = parse(&sbd).unwrap();
        assert_eq!(h, header());
        assert_eq!(
            payload,
            "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"><a>&amp;</a></Invoice>"
        );
    }

    #[test]
    fn inherited_namespaces_are_copied() {
        let sbd = wrap(&header(), "<x:Invoice xmlns:x=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"/>")
            .replace("<StandardBusinessDocument ", "<StandardBusinessDocument xmlns:cbc=\"urn:cbc\" ")
            .replace("<x:Invoice xmlns:x=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"/>", "<x:Invoice xmlns:x=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"><cbc:ID>1</cbc:ID></x:Invoice>");
        let (_, payload) = parse(&sbd).unwrap();
        let d = Document::parse(&payload).unwrap();
        assert_eq!(d.resolve(d.root, Some("cbc")), Some("urn:cbc"));
        assert_eq!(d.resolve(d.root, None), Some(SBDH_NS));
    }

    #[test]
    fn rejects_mismatch() {
        let sbd = wrap(&header(), "<CreditNote xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:CreditNote-2\"/>");
        assert!(parse(&sbd).is_err());
    }

    #[test]
    fn mls_to_requires_identifier_and_duplicates_are_invalidated() {
        let inv = "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"/>";
        // Missing <Identifier> on MLS_TO is NOT synthesized to iso6523-actorid-upis.
        let sbd_no_id = wrap(&header(), inv).replace("<Identifier>iso6523-actorid-upis</Identifier>", "");
        let (h, _) = parse(&sbd_no_id).unwrap();
        assert_eq!(h.mls_to, None, "MLS_TO without <Identifier> must be ignored");

        // Duplicate MLS_TO is invalidated rather than letting last win.
        let dup_to = wrap(&header(), inv).replace(
            "</BusinessScope>",
            "<Scope><Type>MLS_TO</Type><InstanceIdentifier>0242:000123-MLS</InstanceIdentifier><Identifier>iso6523-actorid-upis</Identifier></Scope></BusinessScope>",
        );
        let (h, _) = parse(&dup_to).unwrap();
        assert_eq!(h.mls_to, None, "duplicate MLS_TO must be invalidated");

        // Duplicate MLS_TYPE is invalidated rather than letting last win.
        let dup_type = wrap(&header(), inv).replace(
            "</BusinessScope>",
            "<Scope><Type>MLS_TYPE</Type><InstanceIdentifier>FAILURE_ONLY</InstanceIdentifier></Scope></BusinessScope>",
        );
        let (h, _) = parse(&dup_type).unwrap();
        assert_eq!(h.mls_type, None, "duplicate MLS_TYPE must be invalidated");
    }
}
