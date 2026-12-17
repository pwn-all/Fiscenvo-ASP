//! Peppol PKI checks for certificates met in AS4 messages, receipts and SMP responses: the chain to the
//! configured CA (rustls-webpki path building and signature checks), the validity window, and revocation by
//! CRL. The anchors are the issuing CAs of the relevant kind (the Peppol AP CA for access points, the
//! Peppol SMP CA for SMPs), so an SMP certificate is never accepted as an AP certificate or vice versa.

use rustls_pki_types::{CertificateDer, CertificateRevocationListDer, TrustAnchor, UnixTime};
use webpki::{
    EndEntityCert, ExpirationPolicy, KeyPurposeIdIter, OwnedCertRevocationList, RevocationCheckDepth,
    RevocationOptionsBuilder, UnknownStatusPolicy,
};
use x509_cert::ext::pkix::CrlDistributionPoints;
use x509_cert::ext::pkix::name::{DistributionPointName, GeneralName};

use crate::cert::Cert;

/// Peppol certificates carry no meaningful extended key usage for AS4; any is accepted.
struct AnyEku;

impl webpki::ExtendedKeyUsageValidator for AnyEku {
    fn validate(&self, _: KeyPurposeIdIter<'_, '_>) -> Result<(), webpki::Error> {
        Ok(())
    }
}

/// Signature algorithms accepted in certificate chains: RSA PKCS#1 v1.5 and PSS with SHA-256 or longer
/// (the Peppol G3 CAs sign with RSA-SHA256).
pub(crate) static ALGS: &[&dyn rustls_pki_types::SignatureVerificationAlgorithm] = &[
    webpki::aws_lc_rs::RSA_PKCS1_2048_8192_SHA256,
    webpki::aws_lc_rs::RSA_PKCS1_2048_8192_SHA384,
    webpki::aws_lc_rs::RSA_PKCS1_2048_8192_SHA512,
    webpki::aws_lc_rs::RSA_PSS_2048_8192_SHA256_LEGACY_KEY,
    webpki::aws_lc_rs::RSA_PSS_2048_8192_SHA384_LEGACY_KEY,
    webpki::aws_lc_rs::RSA_PSS_2048_8192_SHA512_LEGACY_KEY,
];

/// Why a certificate is not accepted. `Revoked` comes from a CRL its issuer signed, so that CRL is good.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PkiError {
    #[error("certificate {0} is revoked")]
    Revoked(String),
    #[error("{0}")]
    Other(String),
}

/// The issuing CAs certificates must chain to.
#[derive(Clone, Debug)]
pub struct TrustStore {
    anchors: Vec<Cert>,
}

impl TrustStore {
    pub fn new(anchors: Vec<Cert>) -> TrustStore {
        TrustStore { anchors }
    }

    pub fn from_pem(pem: &str) -> Result<TrustStore, crate::cert::CertError> {
        Ok(TrustStore { anchors: Cert::chain_from_pem(pem)? })
    }

    pub fn is_empty(&self) -> bool {
        self.anchors.is_empty()
    }

    /// The anchor that issued `cert`: its subject is the certificate's issuer and its key verifies the
    /// certificate's signature. Peppol AP and SMP certificates are issued directly by the configured CA, so this
    /// is the issuer an OCSP request names.
    pub fn issuer_of(&self, cert: &Cert) -> Option<&Cert> {
        use der::Encode;
        let tbs = cert.parsed.tbs_certificate();
        let signed = tbs.to_der().ok()?;
        self.anchors.iter().find(|a| {
            a.parsed.tbs_certificate().subject() == tbs.issuer()
                && verify_signature(cert.parsed.signature_algorithm(), a, &signed, cert.parsed.signature().as_bytes())
        })
    }

    /// Checks `cert` chains to an anchor at `now` (Unix seconds). With `crls` (DER), the end-entity
    /// certificate must have a current CRL from its issuer and must not be on it.
    pub fn verify(&self, cert: &Cert, now: u64, crls: Option<&[Vec<u8>]>) -> Result<(), PkiError> {
        self.check(cert, now, crls, AnyEku).map_err(|e| match e {
            Ok(webpki::Error::CertRevoked) => PkiError::Revoked(cert.subject()),
            Ok(e) => PkiError::Other(format!("certificate {} is not trusted: {e:?}", cert.subject())),
            Err(m) => PkiError::Other(m),
        })
    }

    /// Checks a delegated OCSP responder certificate: issued by an anchor (the CA the answer is about), valid at
    /// `now`, with the id-kp-OCSPSigning extended key usage (RFC 6960 4.2.2.2) and id-pkix-ocsp-nocheck. Its
    /// own revocation cannot be checked by OCSP; the CA says by nocheck that it need not be (RFC 6960
    /// 4.2.2.2.1, required for delegated responders by the CA/Browser Forum). Without it the answer is not
    /// used, and the caller falls back to the CRL.
    pub(crate) fn verify_ocsp_responder(&self, cert: &Cert, now: u64) -> Result<(), String> {
        const OCSP_SIGNING: &[u8] = &[0x2b, 6, 1, 5, 5, 7, 3, 9];
        const NOCHECK: der::asn1::ObjectIdentifier = der::asn1::ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1.5");
        if !cert.parsed.tbs_certificate().extensions().is_some_and(|x| x.iter().any(|e| e.extn_id == NOCHECK)) {
            return Err("a delegated responder certificate without id-pkix-ocsp-nocheck".into());
        }
        self.check(cert, now, None, webpki::KeyUsage::required(OCSP_SIGNING)).map_err(|e| match e {
            Ok(e) => format!("{e:?}"),
            Err(m) => m,
        })
    }

    fn check(
        &self,
        cert: &Cert,
        now: u64,
        crls: Option<&[Vec<u8>]>,
        eku: impl webpki::ExtendedKeyUsageValidator,
    ) -> Result<(), Result<webpki::Error, String>> {
        let anchors_der: Vec<CertificateDer<'_>> =
            self.anchors.iter().map(|c| CertificateDer::from(c.der.as_slice())).collect();
        let anchors: Vec<TrustAnchor<'_>> = anchors_der
            .iter()
            .map(|d| webpki::anchor_from_trusted_cert(d).map_err(|e| Err(format!("bad trust anchor: {e}"))))
            .collect::<Result<_, _>>()?;
        let der = CertificateDer::from(cert.der.as_slice());
        let ee = EndEntityCert::try_from(&der).map_err(|e| Err(format!("unusable certificate: {e}")))?;
        let parsed: Vec<OwnedCertRevocationList>;
        let refs: Vec<webpki::CertRevocationList<'_>>;
        let crl_refs: Vec<&webpki::CertRevocationList<'_>>;
        let revocation = match crls {
            None => None,
            Some(list) => {
                parsed = list
                    .iter()
                    .map(|d| {
                        OwnedCertRevocationList::from_der(CertificateRevocationListDer::from(d.as_slice()).as_ref())
                            .map_err(|e| Err(format!("bad CRL: {e}")))
                    })
                    .collect::<Result<_, _>>()?;
                refs = parsed.iter().cloned().map(webpki::CertRevocationList::from).collect();
                crl_refs = refs.iter().collect();
                Some(
                    RevocationOptionsBuilder::new(&crl_refs)
                        .map_err(|_| Err("revocation checking needs at least one CRL".to_string()))?
                        .with_depth(RevocationCheckDepth::EndEntity)
                        .with_status_policy(UnknownStatusPolicy::Deny)
                        .with_expiration_policy(ExpirationPolicy::Enforce)
                        .build(),
                )
            }
        };
        ee.verify_for_usage(
            ALGS,
            &anchors,
            &[],
            UnixTime::since_unix_epoch(std::time::Duration::from_secs(now)),
            eku,
            revocation,
            None,
        )
        .map(|_| ())
        .map_err(Ok)
    }
}

/// Whether `signer`'s key made `signature` over `message` with `alg`: one of [`ALGS`] (RSA with SHA-256 or longer,
/// PKCS#1 v1.5 or PSS), matched on the whole AlgorithmIdentifier; anything else (SHA-1 included) is refused.
pub(crate) fn verify_signature(
    alg: &x509_cert::spki::AlgorithmIdentifierOwned,
    signer: &Cert,
    message: &[u8],
    signature: Option<&[u8]>,
) -> bool {
    use der::{Decode, Encode};
    let (Some(signature), Ok(alg_der)) = (signature, alg.to_der()) else { return false };
    let Ok(alg_value) = der::asn1::AnyRef::from_der(&alg_der).map(|a| a.value().to_vec()) else {
        return false;
    };
    let key = signer.parsed.tbs_certificate().subject_public_key_info().subject_public_key.raw_bytes();
    ALGS.iter()
        .filter(|a| a.signature_alg_id().as_ref() == alg_value.as_slice())
        .any(|a| a.verify_signature(key, message, signature).is_ok())
}

/// HTTP(S) CRL distribution points named in a certificate.
pub fn crl_urls(cert: &Cert) -> Vec<String> {
    let Ok(Some(dps)) = cert.parsed.tbs_certificate().get_extension::<CrlDistributionPoints>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dp in dps.1.0.iter() {
        if let Some(DistributionPointName::FullName(names)) = &dp.distribution_point {
            for n in names {
                if let GeneralName::UniformResourceIdentifier(uri) = n {
                    let u = uri.as_str();
                    if u.starts_with("http://") || u.starts_with("https://") {
                        out.push(u.to_string());
                    }
                }
            }
        }
    }
    out
}

/// `nextUpdate` of a CRL (Unix seconds), to know how long a cached copy is good for.
pub fn crl_next_update(der: &[u8]) -> Option<u64> {
    use der::Decode;
    let crl = x509_cert::crl::CertificateList::<x509_cert::certificate::Rfc5280>::from_der(der).ok()?;
    crl.tbs_cert_list.next_update.map(|t| t.to_unix_duration().as_secs())
}
