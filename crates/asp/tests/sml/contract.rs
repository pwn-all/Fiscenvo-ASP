//! Independent request decoder for the two OpenPeppol WSDLs and peppol-sml-types-v1.xsd (v1.2.0), and for
//! PrepareChangeCertificate of BDMSLService-1.0.wsdl and .xsd (the European Commission's DomiSML, releases 4.3.2 to 5.1).
use peppol::xml::{Document, Kind, NodeId, esc};

pub const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
pub const LOC: &str = "http://busdox.org/serviceMetadata/locator/1.0/";
pub const IDS: &str = "http://busdox.org/transport/identifiers/1.0/";
const BDMSL: &str = "ec:services:wsdl:BDMSL:data:1.0";
const ID: &str = "ServiceMetadataPublisherID";
const PID: &str = "ParticipantIdentifier";

#[derive(Debug, Clone, PartialEq)]
pub struct Endpoint {
    pub logical: String,
    pub physical: String,
}

pub enum Operation {
    Create(Endpoint),
    Read,
    Update(Endpoint),
    Delete,
    Add(Vec<String>),
    Remove(Vec<String>),
    List(usize),
    Prepare(String, String),
    Migrate(String, String),
    /// The next certificate (PEM) and the day of the change.
    Announce(String, Option<String>),
}

pub fn envelope(inner: &str) -> String {
    format!(r#"<s:Envelope xmlns:s="{SOAP}" xmlns:l="{LOC}" xmlns:i="{IDS}"><s:Body>{inner}</s:Body></s:Envelope>"#)
}

pub fn publisher(id: &str) -> String {
    format!("<l:{ID}>{}</l:{ID}>", esc(id))
}

pub fn participant(value: &str) -> String {
    format!(r#"<i:{PID} scheme="iso6523-actorid-upis">{}</i:{PID}>"#, esc(value))
}

impl Endpoint {
    pub fn xml(&self) -> String {
        format!(
            "<l:PublisherEndpoint><l:LogicalAddress>{}</l:LogicalAddress><l:PhysicalAddress>{}</l:PhysicalAddress></l:PublisherEndpoint>",
            esc(&self.logical),
            esc(&self.physical)
        )
    }
}

// Reject attributes, mixed content and extra children on complex types. Namespace declarations
// and whitespace between elements are immaterial.
fn elements(d: &Document, n: NodeId) -> Option<Vec<NodeId>> {
    let el = d.el(n);
    if !el.attrs.is_empty()
        || el.children.iter().any(|&i| matches!(&d.nodes[i].kind, Kind::Text(t) if !t.trim().is_empty()))
    {
        return None;
    }
    Some(d.children(n).collect())
}

fn field(d: &Document, n: NodeId, name: &str) -> Option<String> {
    let valid = if name == PID {
        d.is(n, IDS, PID) && d.el(n).attrs.len() == 1 && d.attr(n, None, "scheme") == Some("iso6523-actorid-upis")
    } else {
        d.is(n, LOC, name) && d.el(n).attrs.is_empty()
    };
    let value = d.leaf_text(n).ok()?;
    (valid && !value.is_empty() && value == d.text(n)).then_some(value)
}

fn valid_key(key: &str) -> bool {
    (8..=24).contains(&key.chars().count())
        && !key.contains(char::is_whitespace)
        && key.bytes().filter(u8::is_ascii_lowercase).count() >= 2
        && key.bytes().filter(u8::is_ascii_uppercase).count() >= 2
        && key.bytes().filter(u8::is_ascii_digit).count() >= 2
        && key.chars().filter(|&c| "@#$%()[]{}*^-!~|+=".contains(c)).count() >= 2
}

/// The SMP that the request names (None: an announcement is for the caller's own) and what it asks for.
pub fn decode(path: &str, action: &str, body: &str) -> Option<(Option<String>, Operation)> {
    let d = Document::parse_limited(body, 10000).ok()?;
    let [b] = elements(&d, d.root)?[..] else { return None };
    let [op] = elements(&d, b)?[..] else { return None };
    if !d.is(d.root, SOAP, "Envelope") || !d.is(b, SOAP, "Body") {
        return None;
    }
    if d.is(op, BDMSL, "PrepareChangeCertificate") {
        let known = action == "\"ec:services:wsdl:BDMSL:1.0:prepareChangeCertificateIn\"";
        let text = |n: NodeId, name: &str| d.is(n, BDMSL, name).then(|| d.leaf_text(n).ok()).flatten();
        let (certificate, day) = match elements(&d, op)?[..] {
            [c] => (c, None),
            [c, day] => (c, Some(text(day, "migrationDate")?)),
            _ => return None,
        };
        let op = Operation::Announce(text(certificate, "newCertificatePublicKey")?, day);
        return (path == "/edelivery-sml/bdmslservice" && known).then_some((None, op));
    }
    if d.el(op).ns.as_deref() != Some(LOC) {
        return None;
    }
    let name = d.el(op).local.as_str();
    let (metadata, suffix) = match name {
        "CreateServiceMetadataPublisherService" => (true, "createIn"),
        "ReadServiceMetadataPublisherService" => (true, "readIn"),
        "UpdateServiceMetadataPublisherService" => (true, "updateIn"),
        ID => (true, "deleteIn"),
        "CreateParticipantIdentifier" => (false, "createIn"),
        "DeleteParticipantIdentifier" => (false, "deleteIn"),
        "CreateList" => (false, "createListIn"),
        "DeleteList" => (false, "deleteListIn"),
        "PageRequest" => (false, "listIn"),
        "PrepareMigrationRecord" => (false, "prepareMigrateIn"),
        "CompleteMigrationRecord" => (false, "migrateIn"),
        _ => return None,
    };
    let (endpoint, prefix) = if metadata {
        ("/edelivery-sml/manageservicemetadata", "http://busdox.org/serviceMetadata/ManageServiceMetadataService/1.0/:")
    } else {
        (
            "/edelivery-sml/manageparticipantidentifier",
            "http://busdox.org/serviceMetadata/ManageBusinessIdentifierService/1.0/         :",
        )
    };
    if path != endpoint || action != format!("\"{prefix}{suffix}\"") {
        return None;
    }
    if name == ID {
        return Some((Some(field(&d, op, ID)?), Operation::Delete));
    }
    let fields = elements(&d, op)?;
    let (id, operation) = match (name, fields.as_slice()) {
        (_, &[ep, id]) if metadata && d.is(ep, LOC, "PublisherEndpoint") => {
            let [l, p] = elements(&d, ep)?[..] else { return None };
            let endpoint =
                Endpoint { logical: field(&d, l, "LogicalAddress")?, physical: field(&d, p, "PhysicalAddress")? };
            reqwest::Url::parse(&endpoint.logical).ok()?;
            endpoint.physical.parse::<std::net::IpAddr>().ok()?;
            let op = match name {
                "CreateServiceMetadataPublisherService" => Operation::Create(endpoint),
                "UpdateServiceMetadataPublisherService" => Operation::Update(endpoint),
                _ => Operation::Read,
            };
            (id, op)
        }
        ("CreateParticipantIdentifier", &[id, p]) => (id, Operation::Add(vec![field(&d, p, PID)?])),
        ("DeleteParticipantIdentifier", &[id, p]) => (id, Operation::Remove(vec![field(&d, p, PID)?])),
        ("PrepareMigrationRecord" | "CompleteMigrationRecord", &[id, p, k]) => {
            let key = field(&d, k, "MigrationKey")?;
            if !valid_key(&key) {
                return None;
            }
            let value = field(&d, p, PID)?;
            (
                id,
                if name == "PrepareMigrationRecord" {
                    Operation::Prepare(value, key)
                } else {
                    Operation::Migrate(value, key)
                },
            )
        }
        ("PageRequest", &[id]) => (id, Operation::List(0)),
        ("PageRequest", &[id, page]) => (id, Operation::List(field(&d, page, "NextPageIdentifier")?.parse().ok()?)),
        ("CreateList" | "DeleteList", [entries @ .., id]) if !entries.is_empty() => {
            let values = entries.iter().map(|&n| field(&d, n, PID)).collect::<Option<Vec<_>>>()?;
            (*id, if name == "CreateList" { Operation::Add(values) } else { Operation::Remove(values) })
        }
        _ => return None,
    };
    Some((Some(field(&d, id, ID)?), operation))
}
