//! The XML-Enc subset of the Peppol AS4 profile: one AES-128-GCM content key per message, transported with
//! RSA-OAEP (SHA-256 digest, MGF1 with SHA-256, no label), encrypting MIME attachment content only
//! (WSS SwA "Attachment-Content-Only"). Ciphertext layout per XML Encryption 1.1 §5.2.4: 96-bit IV, then the
//! ciphertext, then the 128-bit tag.

use aes_gcm::aead::Aead;
use aes_gcm::{Aes128Gcm, KeyInit};
use rsa::oaep::{DecryptingKey, EncryptingKey};
use rsa::traits::{Decryptor, RandomizedEncryptor};
use rsa::{PrivateKey, PublicKey};
use sha2::Sha256;

pub const XENC: &str = "http://www.w3.org/2001/04/xmlenc#";
pub const XENC11: &str = "http://www.w3.org/2009/xmlenc11#";
pub const AES128_GCM: &str = "http://www.w3.org/2009/xmlenc11#aes128-gcm";
pub const RSA_OAEP: &str = "http://www.w3.org/2009/xmlenc11#rsa-oaep";
pub const MGF1_SHA256: &str = "http://www.w3.org/2009/xmlenc11#mgf1sha256";
pub const ATTACHMENT_CONTENT_ONLY: &str =
    "http://docs.oasis-open.org/wss/oasis-wss-SwAProfile-1.1#Attachment-Content-Only";
pub const ATTACHMENT_CIPHERTEXT: &str =
    "http://docs.oasis-open.org/wss/oasis-wss-SwAProfile-1.1#Attachment-Ciphertext-Transform";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum XencError {
    #[error("encryption structure: {0}")]
    Structure(String),
    /// One message for every key or data decryption failure, so failures cannot be told apart (no oracle).
    #[error("decryption failed")]
    Decrypt,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("system random source");
    b
}

/// A fresh content key.
pub fn new_key() -> [u8; 16] {
    random()
}

pub fn encrypt_content(key: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    let iv: [u8; 12] = random();
    let cipher = Aes128Gcm::new(key.into());
    let ct = cipher.encrypt(&iv.into(), plaintext).expect("AES-GCM encryption of a bounded payload");
    let mut out = Vec::with_capacity(12 + ct.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&ct);
    out
}

pub fn decrypt_content(key: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, XencError> {
    if data.len() < 12 + 16 {
        return Err(XencError::Decrypt);
    }
    let (iv, ct) = data.split_at(12);
    let iv: [u8; 12] = iv.try_into().map_err(|_| XencError::Decrypt)?;
    Aes128Gcm::new(key.into()).decrypt(&iv.into(), ct).map_err(|_| XencError::Decrypt)
}

pub fn wrap_key(key: &[u8; 16], recipient: &PublicKey) -> Vec<u8> {
    EncryptingKey::<Sha256, Sha256>::new(recipient.clone())
        .encrypt_with_rng(&mut getrandom::SysRng, key)
        .expect("RSA-OAEP of a 16-byte key")
}

pub fn unwrap_key(wrapped: &[u8], key: &PrivateKey) -> Result<[u8; 16], XencError> {
    let plain = DecryptingKey::<Sha256, Sha256>::new(key.clone()).decrypt(wrapped).map_err(|_| XencError::Decrypt)?;
    plain.as_slice().try_into().map_err(|_| XencError::Decrypt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_round_trip_and_tamper() {
        let key = new_key();
        let ct = encrypt_content(&key, b"hello peppol");
        assert_eq!(decrypt_content(&key, &ct).unwrap(), b"hello peppol");
        let mut bad = ct.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(decrypt_content(&key, &bad), Err(XencError::Decrypt));
        assert_eq!(decrypt_content(&new_key(), &ct), Err(XencError::Decrypt));
        assert_eq!(decrypt_content(&key, &ct[..20]), Err(XencError::Decrypt));
    }
}
