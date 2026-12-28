//! X.509 certificates and RSA keys as the AS4 and SMP code needs them. Parsing is x509-cert/der, keys are the
//! RustCrypto `rsa` crate; nothing here does certificate or RSA arithmetic itself.

use der::{Decode, DecodePem, Encode, EncodePem};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
use rsa::{PrivateKey, PublicKey};
use x509_cert::Certificate;

#[derive(Debug, thiserror::Error)]
#[error("certificate: {0}")]
pub struct CertError(pub String);

fn e(m: impl std::fmt::Display) -> CertError {
    CertError(m.to_string())
}

/// A parsed certificate with the fields the protocols use.
#[derive(Clone)]
pub struct Cert {
    pub der: Vec<u8>,
    pub parsed: Certificate,
}

impl std::fmt::Debug for Cert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cert({})", self.subject())
    }
}

impl Eq for Cert {}

impl PartialEq for Cert {
    fn eq(&self, other: &Self) -> bool {
        self.der == other.der
    }
}

impl Cert {
    pub fn from_der(der: &[u8]) -> Result<Cert, CertError> {
        let parsed = Certificate::from_der(der).map_err(e)?;
        Ok(Cert { der: der.to_vec(), parsed })
    }

    pub fn from_pem(pem: &str) -> Result<Cert, CertError> {
        let parsed = Certificate::from_pem(pem.as_bytes()).map_err(e)?;
        Ok(Cert { der: parsed.to_der().map_err(e)?, parsed })
    }

    /// All certificates in a PEM bundle, in file order.
    pub fn chain_from_pem(pem: &str) -> Result<Vec<Cert>, CertError> {
        Certificate::load_pem_chain(pem.as_bytes())
            .map_err(e)?
            .into_iter()
            .map(|c| Ok(Cert { der: c.to_der().map_err(e)?, parsed: c }))
            .collect()
    }

    /// Base64 DER, with line breaks or PEM armour around it (SMPs publish what operators uploaded).
    pub fn from_base64(b64: &str) -> Result<Cert, CertError> {
        const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
        let body = b64.trim();
        // The END marker is looked for after the BEGIN marker, never inside it.
        let inner = body.find(BEGIN).map(|a| &body[a + BEGIN.len()..]);
        let body = match inner.and_then(|rest| rest.find("-----END CERTIFICATE-----").map(|b| &rest[..b])) {
            Some(armoured) => armoured,
            None => body,
        };
        let clean: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        Cert::from_der(&crate::b64::decode(&clean).map_err(e)?)
    }

    pub fn base64(&self) -> String {
        crate::b64::encode(&self.der)
    }

    pub fn pem(&self) -> Result<String, CertError> {
        self.parsed.to_pem(der::pem::LineEnding::LF).map_err(e)
    }

    pub fn subject(&self) -> String {
        self.parsed.tbs_certificate().subject().to_string()
    }

    /// Whether `name` is the subject, however it is written: the order of its parts, their case, blanks and quoting differ
    /// from one piece of software to the next.
    pub fn has_subject(&self, name: &str) -> bool {
        let parts = |name: &str| {
            let plain = name.replace(['"', '\\'], "").to_lowercase();
            let mut parts: Vec<String> = plain.split([',', '+']).map(|p| p.split_whitespace().collect()).collect();
            parts.sort();
            parts
        };
        parts(name) == parts(&self.subject())
    }

    pub fn issuer(&self) -> String {
        self.parsed.tbs_certificate().issuer().to_string()
    }

    /// The issuer as .NET and Windows write it: the most specific name first, `, ` between the names.
    pub fn issuer_spaced(&self) -> String {
        let names: Vec<String> = self.parsed.tbs_certificate().issuer().iter_rdn().map(|n| n.to_string()).collect();
        names.into_iter().rev().collect::<Vec<_>>().join(", ")
    }

    /// The subject's common name: a Peppol AP's or SMP's seat id (e.g. `PAE000123`).
    pub fn common_name(&self) -> Option<String> {
        const CN: der::asn1::ObjectIdentifier = der::asn1::ObjectIdentifier::new_unwrap("2.5.4.3");
        self.parsed
            .tbs_certificate()
            .subject()
            .iter_rdn()
            .flat_map(|rdn| rdn.iter())
            .find(|atv| atv.oid == CN)
            .and_then(|atv| {
                der::asn1::Utf8StringRef::try_from(&atv.value)
                    .map(|s| s.as_str().to_string())
                    .or_else(|_| der::asn1::PrintableStringRef::try_from(&atv.value).map(|s| s.as_str().to_string()))
                    .ok()
            })
    }

    /// The serial number in decimal, as XML-DSig `X509SerialNumber` writes it.
    pub fn serial_decimal(&self) -> String {
        decimal(self.parsed.tbs_certificate().serial_number().as_bytes())
    }

    /// The subject key identifier, or without that extension what RFC 5280 §4.2.1.2 makes it from (as WSS4J does).
    pub fn subject_key_id(&self) -> Vec<u8> {
        use sha1::Digest;
        use x509_cert::ext::pkix::SubjectKeyIdentifier;
        let tbs = self.parsed.tbs_certificate();
        match tbs.get_extension::<SubjectKeyIdentifier>() {
            Ok(Some((_, id))) => id.0.as_bytes().to_vec(),
            _ => sha1::Sha1::digest(tbs.subject_public_key_info().subject_public_key.raw_bytes()).to_vec(),
        }
    }

    pub fn public_key(&self) -> Result<PublicKey, CertError> {
        let spki = self.parsed.tbs_certificate().subject_public_key_info().to_der().map_err(e)?;
        PublicKey::from_public_key_der(&spki).map_err(|_| CertError("not an RSA public key".into()))
    }

    /// Validity window as Unix seconds.
    pub fn validity(&self) -> (u64, u64) {
        let v = self.parsed.tbs_certificate().validity();
        (v.not_before.to_unix_duration().as_secs(), v.not_after.to_unix_duration().as_secs())
    }
}

/// Big-endian unsigned bytes to decimal (repeated division by 10); certificate serials are at most 20 bytes.
fn decimal(bytes: &[u8]) -> String {
    let mut n: Vec<u8> = bytes.iter().copied().skip_while(|b| *b == 0).collect();
    if n.is_empty() {
        return "0".into();
    }
    let mut digits = Vec::new();
    while !n.is_empty() {
        let mut rem = 0u32;
        for b in n.iter_mut() {
            let cur = (rem << 8) | *b as u32;
            *b = (cur / 10) as u8;
            rem = cur % 10;
        }
        digits.push(b'0' + rem as u8);
        while n.first() == Some(&0) {
            n.remove(0);
        }
    }
    digits.reverse();
    String::from_utf8(digits).unwrap()
}

/// A private key with its certificate (and the chain up to, not including, the root).
#[derive(Clone)]
pub struct Credentials {
    pub key: PrivateKey,
    pub cert: Cert,
    pub chain: Vec<Cert>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credentials({:?}, key: [redacted])", self.cert)
    }
}

impl Credentials {
    /// From a PEM bundle (end-entity certificate first, then intermediates) and a PKCS#8 PEM private key.
    pub fn from_pem(cert_chain_pem: &str, key_pem: &str) -> Result<Credentials, CertError> {
        let mut chain = Cert::chain_from_pem(cert_chain_pem)?;
        if chain.is_empty() {
            return Err(CertError("no certificate in the PEM bundle".into()));
        }
        let cert = chain.remove(0);
        let key = PrivateKey::from_pkcs8_pem(key_pem)
            .map_err(|_| CertError("private key must be an unencrypted PKCS#8 RSA key".into()))?;
        if PublicKey::from(&key) != cert.public_key()? {
            return Err(CertError("the private key does not belong to the certificate".into()));
        }
        Ok(Credentials { key, cert, chain })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decimal_serials() {
        assert_eq!(super::decimal(&[0x00]), "0");
        assert_eq!(super::decimal(&[0x01, 0x00]), "256");
        assert_eq!(super::decimal(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]), "18446744073709551615");
    }

    /// How the subject of the same certificate comes in SMPs' redirects: Norway's central SMP starts with the country, Java
    /// writes blanks and quotes, OpenSSL blanks around the equals signs.
    #[test]
    fn a_subject_is_recognised_however_it_is_written() {
        let cert = |cn: &str| super::Cert::from_pem(&crate::testpki::self_signed(cn).0).unwrap();
        let c = cert("Østfold, Inc.");
        for same in [
            c.subject().as_str(),
            "C=AE,O=Fiscenvo ASP test,CN=Østfold\\, Inc.",
            "CN=\"Østfold, Inc.\", O=Fiscenvo ASP test, C=AE",
            "C = AE, O = Fiscenvo ASP test, CN = \"Østfold, Inc.\"",
            "cn=østfold\\, inc.,o=fiscenvo asp test,c=ae",
        ] {
            assert!(c.has_subject(same), "{same}");
        }
        for other in [
            cert("Østfold").subject().as_str(),
            "CN=Østfold\\, Inc.",
            "Østfold, Inc.",
            "C=AE,O=Fiscenvo ASP test,OU=x,CN=Østfold\\, Inc.",
            "",
        ] {
            assert!(!c.has_subject(other), "{other}");
        }
    }

    #[test]
    fn certificates_and_credentials_are_checked_when_loaded() {
        use super::{Cert, Credentials};
        let (pem, key) = crate::testpki::self_signed("POP000001");
        let c = Cert::from_pem(&pem).unwrap();
        assert_eq!(c.common_name().as_deref(), Some("POP000001"));
        assert!(c.subject().contains("POP000001") && c.issuer().contains("POP000001"));
        assert_eq!(Cert::from_base64(&c.base64()).unwrap(), c);
        assert_eq!(Cert::from_der(&c.der).unwrap(), c);
        assert_eq!(c.pem().unwrap(), pem);
        let (from, to) = c.validity();
        assert!(from < to);
        assert!(!c.serial_decimal().is_empty());
        assert!(format!("{c:?}").contains("POP000001"));
        // A bundle reads in order; garbage does not.
        let (other, other_key) = crate::testpki::self_signed("POP000002");
        assert_eq!(Cert::chain_from_pem(&format!("{pem}{other}")).unwrap().len(), 2);
        for bad in ["", "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"] {
            assert!(Cert::from_pem(bad).is_err());
        }
        assert!(Cert::from_base64("not base64!").is_err());
        // Armour that overlaps itself (an END marker inside the BEGIN marker; any SMP can send it): an error.
        for bad in [
            "-----BEGIN CERTIFICATE-----END CERTIFICATE-----",
            "-----BEGIN CERTIFICATE----",
            "-----END CERTIFICATE-----",
        ] {
            assert!(Cert::from_base64(bad).is_err(), "{bad}");
        }
        let armoured = format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", c.base64());
        assert_eq!(Cert::from_base64(&armoured).unwrap(), c);
        assert!(Cert::from_der(b"\x30\x00").is_err());
        // Credentials: the key must be the certificate's, unencrypted PKCS#8; the chain follows the certificate.
        let creds = Credentials::from_pem(&format!("{pem}{other}"), &key).unwrap();
        assert_eq!((creds.cert.common_name().as_deref(), creds.chain.len()), (Some("POP000001"), 1));
        assert!(!format!("{creds:?}").contains("PRIVATE"), "the key is never printed");
        assert!(Credentials::from_pem(&pem, &other_key).unwrap_err().0.contains("does not belong"));
        assert!(Credentials::from_pem(&pem, "junk").unwrap_err().0.contains("PKCS#8"));
        assert!(Credentials::from_pem("", &key).is_err());
    }
}
