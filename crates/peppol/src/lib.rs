//! Peppol transport building blocks: strict XML, canonicalisation, the XML-DSig and XML-Enc subsets of the
//! Peppol AS4 profile, certificates.
pub mod as4;
pub mod c14n;
pub mod cert;
pub mod dsig;
pub mod mime;
pub mod mls;
pub mod ocsp;
pub mod pki;
pub mod reporting;
pub mod sbdh;
pub mod smp;
#[cfg(feature = "testutil")]
pub mod testpki;
pub mod xenc;
pub mod xml;

pub(crate) mod b64 {
    use base64::Engine;
    pub fn encode(b: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(b)
    }
    pub fn decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
        base64::engine::general_purpose::STANDARD.decode(s)
    }
}
