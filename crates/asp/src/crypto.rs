//! Encryption at rest (XChaCha20-Poly1305 with a key ring from the environment), API key hashing
//! (HMAC-SHA256 with a pepper) and webhook signatures (HMAC-SHA256 over "timestamp.body").

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305};
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

#[derive(Clone)]
pub struct Vault {
    keys: Vec<(String, [u8; 32])>,
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum VaultError {
    /// Another replica may have it already, while the keys are rotated.
    #[error("stored data is sealed with a key that ARCHIVE_KEYS does not have here")]
    UnknownKey,
    #[error("stored data cannot be decrypted (tampered or damaged)")]
    Damaged,
}

impl Vault {
    pub fn new(keys: Vec<(String, [u8; 32])>) -> Vault {
        Vault { keys }
    }

    /// `id-len | id | nonce(24) | ciphertext+tag`; `context` (row id and field) is authenticated, so a
    /// ciphertext cannot be moved to another row or column.
    pub fn seal(&self, context: &str, plain: &[u8]) -> Vec<u8> {
        // Only the SMP and the migration run without archive keys (config::Service::seals); they seal nothing.
        let (id, key) = self.keys.first().expect("ARCHIVE_KEYS: this service does not seal documents");
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce).expect("system random source");
        let ct = XChaCha20Poly1305::new(key.into())
            .encrypt(&nonce.into(), Payload { msg: plain, aad: context.as_bytes() })
            .expect("encryption");
        let mut out = Vec::with_capacity(1 + id.len() + 24 + ct.len());
        out.push(id.len() as u8);
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        out
    }

    pub fn open(&self, context: &str, sealed: &[u8]) -> Result<Vec<u8>, VaultError> {
        let n = *sealed.first().ok_or(VaultError::Damaged)? as usize;
        if sealed.len() < 1 + n + 24 + 16 {
            return Err(VaultError::Damaged);
        }
        let id = std::str::from_utf8(&sealed[1..1 + n]).map_err(|_| VaultError::Damaged)?;
        let (_, key) = self.keys.iter().find(|(k, _)| k == id).ok_or(VaultError::UnknownKey)?;
        let nonce: [u8; 24] = sealed[1 + n..1 + n + 24].try_into().map_err(|_| VaultError::Damaged)?;
        XChaCha20Poly1305::new(key.into())
            .decrypt(&nonce.into(), Payload { msg: &sealed[1 + n + 24..], aad: context.as_bytes() })
            .map_err(|_| VaultError::Damaged)
    }

    pub fn open_string(&self, context: &str, sealed: &[u8]) -> Result<String, VaultError> {
        String::from_utf8(self.open(context, sealed)?).map_err(|_| VaultError::Damaged)
    }

    /// The id of the key new data is sealed with.
    pub fn current_key_id(&self) -> &str {
        &self.keys[0].0
    }

    /// HMAC-SHA256 with a key for `purpose` alone, derived from the key `id` of the ring.
    pub fn mac(&self, id: &str, purpose: &str, parts: &[&[u8]]) -> Result<[u8; 32], VaultError> {
        let (_, key) = self.keys.iter().find(|(k, _)| k == id).ok_or(VaultError::UnknownKey)?;
        Ok(hmac(&hmac(key, &[purpose.as_bytes()]), parts))
    }
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("system random source");
    b
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as HmacKeyInit>::new_from_slice(key).expect("HMAC takes any key length");
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

/// A new production client key: `fasp_<id>_<secret>`. Returns (id, full key shown once, hash to store).
pub fn new_api_key(pepper: &[u8]) -> (String, String, Vec<u8>) {
    new_key(pepper, "fasp_")
}

/// A new key of a kind (`auth::KEY_PREFIX`, `SANDBOX_KEY_PREFIX`, `PARTNER_KEY_PREFIX`): `<prefix><id>_<secret>`.
pub fn new_key(pepper: &[u8], prefix: &str) -> (String, String, Vec<u8>) {
    let id = hex(&random_bytes::<6>());
    let secret = hex(&random_bytes::<32>());
    let hash = hmac(pepper, &[secret.as_bytes()]).to_vec();
    (id.clone(), format!("{prefix}{id}_{secret}"), hash)
}

/// Splits a presented production client key into (id, hash of its secret).
pub fn parse_api_key(pepper: &[u8], presented: &str) -> Option<(String, [u8; 32])> {
    parse_key(pepper, "fasp_", presented)
}

/// Splits a presented key of one kind into (id, hash of its secret); a key of another kind does not parse (the
/// prefixes are chosen so that `fasp_test_…` and `fasp_partner_…` are never a well-formed `fasp_…` key).
pub fn parse_key(pepper: &[u8], prefix: &str, presented: &str) -> Option<(String, [u8; 32])> {
    let rest = presented.strip_prefix(prefix)?;
    let (id, secret) = rest.split_once('_')?;
    if id.len() != 12 || secret.len() != 64 || !id.bytes().chain(secret.bytes()).all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((id.to_string(), hmac(pepper, &[secret.as_bytes()])))
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// `t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<body>")>`.
pub fn webhook_signature(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let t = timestamp.to_string();
    format!("t={t},v1={}", hex(&hmac(secret, &[t.as_bytes(), b".", body])))
}

/// What a webhook receiver does: checks the signature and that the timestamp is within `window` seconds. An
/// empty secret verifies nothing (anyone can compute an HMAC with it).
pub fn verify_webhook(secret: &[u8], header: &str, body: &[u8], now: i64, window: i64) -> bool {
    if secret.is_empty() {
        return false;
    }
    let mut t = None;
    let mut sigs = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => t = v.parse::<i64>().ok(),
            Some(("v1", v)) => sigs.push(v.to_string()),
            _ => {}
        }
    }
    let Some(t) = t else { return false };
    if now.abs_diff(t) > window.max(0) as u64 {
        return false;
    }
    let expected = webhook_signature(secret, t, body);
    let expected = expected.split_once("v1=").map(|(_, s)| s).unwrap_or_default();
    sigs.iter().any(|s| ct_eq(s.as_bytes(), expected.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_round_trip_rotation_and_binding() {
        let old = Vault::new(vec![("k1".into(), [1; 32])]);
        let sealed = old.seal("doc:1:payload", b"<Invoice/>");
        assert_eq!(old.open("doc:1:payload", &sealed).unwrap(), b"<Invoice/>");
        assert!(old.open("doc:2:payload", &sealed).is_err(), "bound to its row");
        let rotated = Vault::new(vec![("k2".into(), [2; 32]), ("k1".into(), [1; 32])]);
        assert_eq!(rotated.open("doc:1:payload", &sealed).unwrap(), b"<Invoice/>", "old data still opens");
        assert_eq!(rotated.seal("x", b"y")[1..3], *b"k2");
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(old.open("doc:1:payload", &tampered).is_err());
        let without = Vault::new(vec![("k3".into(), [3; 32])]);
        assert_eq!(without.open("doc:1:payload", &sealed), Err(VaultError::UnknownKey));
    }

    #[test]
    fn api_keys() {
        let pepper = [7u8; 32];
        let (id, key, hash) = new_api_key(&pepper);
        let (pid, phash) = parse_api_key(&pepper, &key).unwrap();
        assert_eq!(pid, id);
        assert!(ct_eq(&phash, &hash));
        assert!(!ct_eq(&parse_api_key(&[8u8; 32], &key).unwrap().1, &hash), "pepper matters");
        for bad in ["", "fasp_", "fasp_zz_zz", &key.replace("fasp_", "fsk_"), &format!("{key}0")] {
            assert!(parse_api_key(&pepper, bad).is_none(), "{bad}");
        }
        // Each kind parses only as itself.
        for (prefix, others) in [
            ("fasp_", ["fasp_test_", "fasp_partner_"]),
            ("fasp_test_", ["fasp_", "fasp_partner_"]),
            ("fasp_partner_", ["fasp_", "fasp_test_"]),
        ] {
            let (id, key, hash) = new_key(&pepper, prefix);
            let (pid, phash) = parse_key(&pepper, prefix, &key).unwrap();
            assert!(pid == id && ct_eq(&phash, &hash), "{prefix}");
            for other in others {
                assert!(parse_key(&pepper, other, &key).is_none(), "{key} as {other}");
            }
        }
    }

    #[test]
    fn webhook_signatures() {
        let secret = b"whsec";
        let header = webhook_signature(secret, 1_000, b"{\"a\":1}");
        assert!(verify_webhook(secret, &header, b"{\"a\":1}", 1_100, 300));
        assert!(!verify_webhook(secret, &header, b"{\"a\":2}", 1_100, 300), "body tampered");
        assert!(!verify_webhook(secret, &header, b"{\"a\":1}", 2_000, 300), "replayed too late");
        assert!(!verify_webhook(b"other", &header, b"{\"a\":1}", 1_100, 300), "wrong secret");
        let forged = webhook_signature(b"", 1_000, b"{\"a\":1}");
        assert!(!verify_webhook(b"", &forged, b"{\"a\":1}", 1_100, 300), "no secret yet: nothing verifies");
        assert!(!verify_webhook(secret, "v1=00", b"{\"a\":1}", 1_100, 300), "no timestamp");
        // Extreme timestamps are just too old, not an arithmetic overflow.
        assert!(!verify_webhook(secret, "t=-9223372036854775808,v1=00", b"", 1_100, 300));
        assert!(!verify_webhook(secret, "t=9223372036854775807,v1=00", b"", -1_100, 300));
    }
}
