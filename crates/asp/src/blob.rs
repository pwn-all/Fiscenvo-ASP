//! Where documents and delivery evidence are kept: sealed (XChaCha20-Poly1305 under `ARCHIVE_KEYS`, the name
//! authenticated) and then either stored in the database column itself or uploaded to the object store, with
//! only a pointer in the column. A sealed value starts with its key id's length (1 to 255), a pointer with a
//! zero byte, so both kinds can live side by side (an installation moves to object storage without rewriting
//! old rows).

use std::borrow::Cow;

use uuid::Uuid;

use crate::config::BlobStore;
use crate::crypto::{Vault, VaultError};
use crate::s3::{Bucket, S3Error};

#[derive(Clone)]
pub enum Blobs {
    Db,
    S3(Bucket),
}

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    /// The store could not be reached, does not have the object (a copy may lag behind the database), or this replica does not
    /// have the key yet: try again later.
    #[error("{0}")]
    Unavailable(String),
    /// The data cannot be opened.
    #[error("{0}")]
    Corrupt(String),
}

const POINTER: &[u8] = b"\0s3:";

/// A sealed column of `documents` in a row that is read before there is room for what it holds (`AppState::room`):
/// empty instead of a large value, which only the database store has there. [`whole`] reads that one then.
macro_rules! unless_large {
    ($column:literal) => {
        concat!("CASE WHEN octet_length(", $column, ") > 65536 THEN '' ELSE ", $column, " END AS ", $column)
    };
}
pub(crate) use unless_large;

/// What [`unless_large`] gave for the `field` of a document, or what it left out: of a report the one with the SBDH id
/// `instance`, which was read with it. The document may have another one by now; an attempt at one is never changed. (A
/// report of the sandbox is with its document alone.)
pub async fn whole<'a>(
    db: &sqlx::PgPool,
    id: Uuid,
    field: &str,
    instance: Option<&str>,
    column: &'a [u8],
) -> sqlx::Result<Cow<'a, [u8]>> {
    let read = match field {
        "payload" if column.is_empty() => sqlx::query_scalar("SELECT payload FROM documents WHERE id = $1").bind(id),
        "tdd" | "tdd_withdraw" if column.is_empty() => sqlx::query_scalar(
            "SELECT coalesce((SELECT xml FROM tdd_attempts WHERE document_id = $1 AND instance_id = $2),
                             CASE $2 WHEN tdd_instance_id THEN tdd WHEN tdd_withdraw_instance_id THEN tdd_withdraw END)
               FROM documents WHERE id = $1",
        )
        .bind(id)
        .bind(instance),
        _ => return Ok(column.into()),
    };
    read.fetch_one(db).await.map(Cow::Owned)
}

impl Blobs {
    pub fn new(store: &BlobStore, timeout: std::time::Duration) -> Blobs {
        match store {
            BlobStore::Db => Blobs::Db,
            BlobStore::S3(c) => Blobs::S3(Bucket::new(c.clone(), timeout)),
        }
    }

    /// The object name for a sealing context: `doc:<id>:payload` -> `doc/<id>/payload/<random>`. Every write
    /// gets its own object, so two workers racing on the same document never overwrite each other's (the
    /// database keeps the pointer of the one that won; the loser deletes its own).
    fn object(ctx: &str) -> String {
        format!("{}/{}", ctx.replace(':', "/"), crate::crypto::hex(&crate::crypto::random_bytes::<8>()))
    }

    /// Seals `plain` under `ctx` and stores it; returns what goes in the database column.
    pub async fn put(&self, vault: &Vault, ctx: &str, plain: &[u8]) -> Result<Vec<u8>, BlobError> {
        let sealed = vault.seal(ctx, plain);
        match self {
            Blobs::Db => Ok(sealed),
            Blobs::S3(b) => {
                let key = b.key(&Self::object(ctx));
                b.put(&key, sealed).await.map_err(|e| BlobError::Unavailable(e.to_string()))?;
                Ok([POINTER, key.as_bytes()].concat())
            }
        }
    }

    /// How large the value is that [`Blobs::put`] stored, by its `column` ([`unless_large`]) and the length of that:
    /// the object store is asked where it has it. None: it does not say.
    pub async fn size(&self, column: &[u8], length: usize) -> Option<usize> {
        match (column.strip_prefix(POINTER), self) {
            (None, _) => Some(length),
            (Some(key), Blobs::S3(b)) => b.size(std::str::from_utf8(key).ok()?).await.ok(),
            (Some(_), Blobs::Db) => None,
        }
    }

    /// Opens what [`Blobs::put`] stored under `ctx`, fetching it from the object store when the column holds a
    /// pointer (whatever store is configured now).
    pub async fn get(&self, vault: &Vault, ctx: &str, column: &[u8]) -> Result<Vec<u8>, BlobError> {
        let sealed = match column.strip_prefix(POINTER) {
            None => {
                return vault.open(ctx, column).map_err(|e| match e {
                    VaultError::UnknownKey => BlobError::Unavailable(e.to_string()),
                    VaultError::Damaged => BlobError::Corrupt(e.to_string()),
                });
            }
            Some(key) => {
                let Blobs::S3(b) = self else {
                    return Err(BlobError::Unavailable(
                        "the document is in the object store; BLOB_STORE=s3 is not set".into(),
                    ));
                };
                let key = std::str::from_utf8(key).map_err(|_| BlobError::Corrupt("bad object pointer".into()))?;
                b.get(key).await.map_err(|e| match e {
                    S3Error::NotFound => BlobError::Unavailable(format!("object {key} is missing")),
                    e => BlobError::Unavailable(e.to_string()),
                })?
            }
        };
        // The name is authenticated: an object swapped for another document's does not open. Bytes from the
        // object store that do not open are not trusted, and not taken as the document's loss either: a store or
        // a proxy in front of it answering 200 with something else is far likelier, so it is retried.
        vault
            .open(ctx, &sealed)
            .map_err(|e| BlobError::Unavailable(format!("the object store returned an object that does not open: {e}")))
    }

    pub async fn get_string(&self, vault: &Vault, ctx: &str, column: &[u8]) -> Result<String, BlobError> {
        String::from_utf8(self.get(vault, ctx, column).await?).map_err(|_| BlobError::Corrupt("not UTF-8".into()))
    }

    /// Deletes the object a column points to (nothing to do for data kept in the column).
    pub async fn delete(&self, column: &[u8]) -> Result<(), BlobError> {
        match (column.strip_prefix(POINTER), self) {
            (None, _) => Ok(()),
            (Some(key), Blobs::S3(b)) => {
                let key = std::str::from_utf8(key).map_err(|_| BlobError::Corrupt("bad object pointer".into()))?;
                b.delete(key).await.map_err(|e| BlobError::Unavailable(e.to_string()))
            }
            (Some(_), Blobs::Db) => {
                Err(BlobError::Unavailable("the document is in the object store; BLOB_STORE=s3 is not set".into()))
            }
        }
    }

    /// Creates the object store's bucket when missing (part of `fiscenvo-asp migrate`).
    pub async fn ensure(&self) -> Result<(), String> {
        match self {
            Blobs::Db => Ok(()),
            Blobs::S3(b) => match b.ensure_bucket().await {
                Ok(true) => {
                    tracing::info!("object store bucket created");
                    Ok(())
                }
                Ok(false) => Ok(()),
                Err(e) => Err(format!("object store: {e}")),
            },
        }
    }

    /// Why this process does not reach the object store, if it has one and does not.
    pub async fn unreachable(&self) -> Option<String> {
        match self {
            Blobs::Db => None,
            Blobs::S3(b) => b.unreachable().await,
        }
    }

    /// For readiness: the object store answers (always true for the database store).
    pub async fn ready(&self) -> Result<(), String> {
        match self {
            Blobs::Db => Ok(()),
            Blobs::S3(b) => b.ready().await.map_err(|e| match e {
                S3Error::NotFound => "object store: no such bucket (`fiscenvo-asp migrate` creates it)".into(),
                e => e.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_database_store_keeps_sealed_values_and_refuses_pointers_it_cannot_follow() {
        let vault = Vault::new(vec![("k1".into(), [3u8; 32])]);
        let col = Blobs::Db.put(&vault, "doc:1:payload", b"<Invoice/>").await.unwrap();
        assert_ne!(col[0], 0, "a sealed value, not a pointer");
        assert_eq!(Blobs::Db.get(&vault, "doc:1:payload", &col).await.unwrap(), b"<Invoice/>");
        assert!(matches!(Blobs::Db.get(&vault, "doc:2:payload", &col).await, Err(BlobError::Corrupt(_))));
        Blobs::Db.delete(&col).await.unwrap();
        let pointer = [POINTER, b"doc/1/payload"].concat();
        assert!(matches!(Blobs::Db.get(&vault, "doc:1:payload", &pointer).await, Err(BlobError::Unavailable(_))));
        assert!(Blobs::Db.delete(&pointer).await.is_err());
        assert_eq!((Blobs::Db.size(&col, 60).await, Blobs::Db.size(&pointer, 60).await), (Some(60), None));
        assert!(Blobs::object("doc:1:payload").starts_with("doc/1/payload/"));
        assert_ne!(Blobs::object("doc:1:payload"), Blobs::object("doc:1:payload"));
        assert!(Blobs::Db.ready().await.is_ok());
    }
}
