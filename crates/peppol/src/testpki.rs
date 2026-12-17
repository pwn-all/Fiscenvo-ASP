//! Throw-away certificates for tests (feature `testutil`): self-signed access points (what Oxalis-NG's LOCAL
//! mode accepts) and a small CA hierarchy standing in for the Peppol PKI.

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_RSA_SHA256};

use rsa::pkcs8::DecodePrivateKey;

use crate::cert::Credentials;

fn params(cn: &str) -> CertificateParams {
    let mut p = CertificateParams::new(Vec::<String>::new()).expect("params");
    p.distinguished_name.push(DnType::CommonName, cn);
    p.distinguished_name.push(DnType::OrganizationName, "Fiscenvo ASP test");
    p.distinguished_name.push(DnType::CountryName, "AE");
    p
}

/// PEM certificate and PKCS#8 PEM key of a self-signed RSA-2048 certificate for `cn`.
pub fn self_signed(cn: &str) -> (String, String) {
    let key = KeyPair::generate_for(&PKCS_RSA_SHA256).expect("RSA key");
    let cert = params(cn).self_signed(&key).expect("self-signed certificate");
    (cert.pem(), key.serialize_pem())
}

pub fn self_signed_credentials(cn: &str) -> Credentials {
    let (c, k) = self_signed(cn);
    Credentials::from_pem(&c, &k).expect("test credentials")
}

/// A test certificate authority.
pub struct TestCa {
    pub pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl TestCa {
    pub fn new(cn: &str) -> TestCa {
        let key = KeyPair::generate_for(&PKCS_RSA_SHA256).expect("RSA key");
        let mut p = params(cn);
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
        let pem = p.self_signed(&key).expect("CA certificate").pem();
        TestCa { pem, issuer: Issuer::new(p, key) }
    }

    /// An intermediate CA issued by this one.
    pub fn intermediate(&self, cn: &str) -> TestCa {
        let key = KeyPair::generate_for(&PKCS_RSA_SHA256).expect("RSA key");
        let mut p = params(cn);
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
        let pem = p.signed_by(&key, &self.issuer).expect("intermediate certificate").pem();
        TestCa { pem, issuer: Issuer::new(p, key) }
    }

    /// An end-entity certificate (PEM) and key (PKCS#8 PEM) with this serial number.
    pub fn issue(&self, cn: &str, serial: u64) -> (String, String) {
        let key = KeyPair::generate_for(&PKCS_RSA_SHA256).expect("RSA key");
        let mut p = params(cn);
        p.serial_number = Some(serial.into());
        p.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
            KeyUsagePurpose::DataEncipherment,
        ];
        let cert = p.signed_by(&key, &self.issuer).expect("end-entity certificate");
        (cert.pem(), key.serialize_pem())
    }

    /// Like [`TestCa::issue`], with a CRL distribution point and a validity window (Unix seconds).
    pub fn issue_with(
        &self,
        cn: &str,
        serial: u64,
        crl_url: Option<&str>,
        validity: Option<(i64, i64)>,
    ) -> (String, String) {
        self.issue_full(cn, serial, crl_url, validity, None)
    }

    /// Like [`TestCa::issue`], with an OCSP responder URL (Authority Information Access) and a CRL distribution
    /// point.
    pub fn issue_with_ocsp(
        &self,
        cn: &str,
        serial: u64,
        ocsp_url: Option<&str>,
        crl_url: Option<&str>,
    ) -> (String, String) {
        self.issue_full(cn, serial, crl_url, None, ocsp_url)
    }

    fn issue_full(
        &self,
        cn: &str,
        serial: u64,
        crl_url: Option<&str>,
        validity: Option<(i64, i64)>,
        ocsp_url: Option<&str>,
    ) -> (String, String) {
        let key = KeyPair::generate_for(&PKCS_RSA_SHA256).expect("RSA key");
        let mut p = params(cn);
        p.serial_number = Some(serial.into());
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
        p.use_authority_key_identifier_extension = true;
        if let Some(u) = crl_url {
            p.crl_distribution_points = vec![rcgen::CrlDistributionPoint { uris: vec![u.to_string()] }];
        }
        if let Some(u) = ocsp_url {
            use der::Encode;
            use x509_cert::ext::pkix::name::GeneralName;
            use x509_cert::ext::pkix::{AccessDescription, AuthorityInfoAccessSyntax};
            let aia = AuthorityInfoAccessSyntax(vec![AccessDescription {
                access_method: der::asn1::ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1"),
                access_location: GeneralName::UniformResourceIdentifier(der::asn1::Ia5String::new(u).expect("URL")),
            }]);
            p.custom_extensions = vec![rcgen::CustomExtension::from_oid_content(
                &[1, 3, 6, 1, 5, 5, 7, 1, 1],
                aia.to_der().expect("AIA"),
            )];
        }
        if let Some((from, to)) = validity {
            p.not_before = time::OffsetDateTime::from_unix_timestamp(from).unwrap();
            p.not_after = time::OffsetDateTime::from_unix_timestamp(to).unwrap();
        }
        let cert = p.signed_by(&key, &self.issuer).expect("end-entity certificate");
        (cert.pem(), key.serialize_pem())
    }

    /// A CRL (DER) revoking `serials`, valid for a day.
    pub fn crl(&self, serials: &[u64]) -> Vec<u8> {
        let now = time::OffsetDateTime::now_utc();
        let params = rcgen::CertificateRevocationListParams {
            this_update: now - time::Duration::minutes(5),
            next_update: now + time::Duration::days(1),
            crl_number: 1u64.into(),
            issuing_distribution_point: None,
            revoked_certs: serials
                .iter()
                .map(|s| rcgen::RevokedCertParams {
                    serial_number: (*s).into(),
                    revocation_time: now - time::Duration::minutes(1),
                    reason_code: None,
                    invalidity_date: None,
                })
                .collect(),
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        };
        params.signed_by(&self.issuer).expect("CRL").der().to_vec()
    }

    pub fn issuer(&self) -> &Issuer<'static, KeyPair> {
        &self.issuer
    }

    /// A delegated OCSP responder certificate issued by this CA, with id-kp-OCSPSigning when `with_eku` and
    /// id-pkix-ocsp-nocheck when `nocheck`.
    pub fn ocsp_responder(&self, cn: &str, with_eku: bool, nocheck: bool) -> Credentials {
        let key = KeyPair::generate_for(&PKCS_RSA_SHA256).expect("RSA key");
        let mut p = params(cn);
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        if with_eku {
            p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::OcspSigning];
        }
        if nocheck {
            // id-pkix-ocsp-nocheck, value NULL.
            p.custom_extensions =
                vec![rcgen::CustomExtension::from_oid_content(&[1, 3, 6, 1, 5, 5, 7, 48, 1, 5], vec![0x05, 0x00])];
        }
        let cert = p.signed_by(&key, &self.issuer).expect("responder certificate");
        Credentials::from_pem(&cert.pem(), &key.serialize_pem()).expect("responder credentials")
    }

    /// A delegated responder in a key rollover: its answers carry an older certificate for the same key
    /// (without id-pkix-ocsp-nocheck, so not usable) before the current one.
    pub fn ocsp_responder_rollover(&self, cn: &str) -> Credentials {
        let key = KeyPair::generate_for(&PKCS_RSA_SHA256).expect("RSA key");
        let mut p = params(cn);
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::OcspSigning];
        let old = p.signed_by(&key, &self.issuer).expect("old responder certificate");
        p.custom_extensions =
            vec![rcgen::CustomExtension::from_oid_content(&[1, 3, 6, 1, 5, 5, 7, 48, 1, 5], vec![0x05, 0x00])];
        let new = p.signed_by(&key, &self.issuer).expect("responder certificate");
        Credentials::from_pem(&format!("{}{}", new.pem(), old.pem()), &key.serialize_pem()).expect("credentials")
    }

    /// A delegated responder that changed its key: the current certificate and an older one under the same name
    /// for another key, both authorised; its answers carry the older one first.
    pub fn ocsp_responder_rekeyed(&self, cn: &str) -> Credentials {
        let old = self.ocsp_responder(cn, true, true);
        Credentials { chain: vec![old.cert], ..self.ocsp_responder(cn, true, true) }
    }

    /// A successful OCSP answer to `request_der` (its first CertID), signed as `o` says.
    pub fn ocsp_response(&self, request_der: &[u8], o: &OcspOptions<'_>) -> Vec<u8> {
        use der::{Decode, Encode};
        use rsa::signature::{SignatureEncoding, Signer};
        use x509_ocsp::{
            BasicOcspResponse, CertStatus, OcspGeneralizedTime, OcspRequest, OcspResponse, ResponderId, ResponseData,
            RevokedInfo, SingleResponse, Version,
        };
        let at = |t: u64| {
            OcspGeneralizedTime(
                der::asn1::GeneralizedTime::from_unix_duration(std::time::Duration::from_secs(t)).expect("time"),
            )
        };
        let req = OcspRequest::from_der(request_der).expect("OCSP request");
        let mut cert_id = req.tbs_request.request_list[0].req_cert.clone();
        if let Some(s) = o.serial {
            cert_id.serial_number = s.into();
        }
        let ca = crate::cert::Cert::from_pem(&self.pem).expect("CA certificate");
        let (key, responder_id, certs) = match o.signer {
            None => (
                rsa::PrivateKey::from_pkcs8_der(&self.issuer.key().serialize_der()).expect("CA key"),
                ResponderId::ByName(ca.parsed.tbs_certificate().subject().clone()),
                None,
            ),
            Some(c) => {
                use sha1::Digest;
                let spk = c.cert.parsed.tbs_certificate().subject_public_key_info().subject_public_key.raw_bytes();
                let hash = der::asn1::OctetString::new(sha1::Sha1::digest(spk).to_vec()).expect("key hash");
                // Any further certificates of the signer (a rollover) come first.
                let certs = c.chain.iter().chain([&c.cert]).map(|x| x.parsed.clone()).collect();
                let id = if o.by_name {
                    ResponderId::ByName(c.cert.parsed.tbs_certificate().subject().clone())
                } else {
                    ResponderId::ByKey(hash)
                };
                (c.key.clone(), id, Some(certs))
            }
        };
        let cert_status = match o.status {
            TestStatus::Good => CertStatus::good(),
            TestStatus::Revoked(t) => {
                CertStatus::revoked(RevokedInfo { revocation_time: at(t), revocation_reason: None })
            }
            TestStatus::Unknown => CertStatus::unknown(),
        };
        let nonce = match o.nonce {
            NonceMode::Echo => req.nonce().map(|n| n.0.as_bytes().to_vec()),
            NonceMode::Omit => None,
            NonceMode::Other => Some(vec![7u8; 32]),
        };
        let response_extensions = nonce.map(|n| {
            vec![x509_cert::ext::Extension {
                extn_id: der::asn1::ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1.2"),
                critical: false,
                extn_value: der::asn1::OctetString::new(der::asn1::OctetString::new(n).unwrap().to_der().unwrap())
                    .unwrap(),
            }]
        });
        let tbs = ResponseData {
            version: Version::V1,
            responder_id,
            produced_at: at(now()),
            responses: vec![SingleResponse {
                cert_id,
                cert_status,
                this_update: at(o.this_update),
                next_update: o.next_update.map(at),
                single_extensions: None,
            }],
            response_extensions,
        };
        let mut signature =
            rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(key).sign(&tbs.to_der().expect("tbs")).to_vec();
        if o.corrupt_signature {
            signature[10] ^= 1;
        }
        let basic = BasicOcspResponse {
            tbs_response_data: tbs,
            signature_algorithm: x509_cert::spki::AlgorithmIdentifierOwned {
                oid: der::asn1::ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11"),
                parameters: Some(der::asn1::Null.into()),
            },
            signature: der::asn1::BitString::from_bytes(&signature).expect("signature"),
            certs,
        };
        OcspResponse::successful(basic).expect("response").to_der().expect("DER")
    }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_secs()
}

/// The certificate status a test responder gives (revocation time in Unix seconds).
#[derive(Debug, Clone, Copy)]
pub enum TestStatus {
    Good,
    Revoked(u64),
    Unknown,
}

/// What a test responder does with the request's nonce.
#[derive(Debug, Clone, Copy)]
pub enum NonceMode {
    Echo,
    Omit,
    Other,
}

/// How [`TestCa::ocsp_response`] answers. Default: good, thisUpdate a minute ago, nextUpdate in a day, the
/// nonce echoed, signed by the CA itself.
pub struct OcspOptions<'a> {
    pub status: TestStatus,
    pub this_update: u64,
    pub next_update: Option<u64>,
    pub nonce: NonceMode,
    /// A delegated responder (identified by key hash, its certificate included); None = the CA (by name).
    pub signer: Option<&'a Credentials>,
    /// The delegated responder identified by name instead.
    pub by_name: bool,
    pub corrupt_signature: bool,
    /// Answer about this serial instead of the requested one.
    pub serial: Option<u64>,
}

impl Default for OcspOptions<'_> {
    fn default() -> Self {
        let t = now();
        OcspOptions {
            status: TestStatus::Good,
            this_update: t - 60,
            next_update: Some(t + 86_400),
            nonce: NonceMode::Echo,
            signer: None,
            by_name: false,
            corrupt_signature: false,
            serial: None,
        }
    }
}

/// An unsuccessful OCSP answer (`tryLater`), as an overloaded responder sends.
pub fn ocsp_try_later() -> Vec<u8> {
    use der::Encode;
    x509_ocsp::OcspResponse::try_later().to_der().expect("DER")
}
