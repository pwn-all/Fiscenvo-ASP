//! Documents and evidence in an S3-compatible object store (MinIO here): stored sealed, opened only under their
//! own name, served as before; an outage stores nothing and is retried; the retention purge removes objects and
//! rows; `migrate` creates the bucket. Needs DATABASE_URL_TEST and S3_TEST_ENDPOINT, S3_TEST_ACCESS_KEY,
//! S3_TEST_SECRET (e.g. `docker run -p 127.0.0.1:19000:9000 -e MINIO_ROOT_USER=… -e MINIO_ROOT_PASSWORD=…
//! cgr.dev/chainguard/minio server /data`); skipped otherwise.

mod common;

use common::*;
use fiscenvo_asp::blob::Blobs;
use fiscenvo_asp::config::{BlobStore, Config, S3Config};
use fiscenvo_asp::s3::{Bucket, S3Error};
use reqwest::Method as M;
use uuid::Uuid;

fn s3(bucket: &str) -> Option<S3Config> {
    Some(S3Config {
        endpoint: std::env::var("S3_TEST_ENDPOINT").ok()?,
        region: "me-central-1".into(),
        bucket: bucket.into(),
        access_key_id: std::env::var("S3_TEST_ACCESS_KEY").ok()?,
        secret_access_key: std::env::var("S3_TEST_SECRET").ok()?,
        session_token: None,
        path_style: true,
        prefix: "test/".into(),
    })
}

/// A test environment whose documents go to a bucket of its own (created as `migrate` would).
async fn env_s3(schema: &str, tweak: impl FnOnce(&mut Config)) -> Option<(Env, Bucket)> {
    let cfg = s3(&format!("asp-{}", schema.replace('_', "-")))?;
    let c2 = cfg.clone();
    let env = setup_with(schema, move |c| {
        c.cluster.blob_store = BlobStore::S3(c2);
        tweak(c);
    })
    .await?;
    env.st.blobs.ensure().await.unwrap();
    Some((env, Bucket::new(cfg, std::time::Duration::from_secs(10))))
}

async fn column(env: &Env, id: &str, field: &str) -> Vec<u8> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {field} FROM documents WHERE id = $1::uuid")))
        .bind(id)
        .fetch_one(&env.st.db)
        .await
        .unwrap()
}

/// Today plus `offset` days, as the export wants it.
fn day(offset: i64) -> String {
    (time::OffsetDateTime::now_utc() + time::Duration::days(offset)).date().to_string()
}

fn key_of(pointer: &[u8]) -> String {
    String::from_utf8(pointer.strip_prefix(b"\0s3:").expect("a pointer to the object store").to_vec()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn documents_and_evidence_live_sealed_in_the_object_store() {
    let Some((env, bucket)) = env_s3("os_flow", |_| {}).await else { return eprintln!("S3_TEST_* not set, skipping") };
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let xml = invoice(1);
    let (code, d) = env.submit(&ka, &xml, None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent and reported", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    for field in ["payload", "tdd", "receipt", "tdd_receipt"] {
        let key = key_of(&column(&env, &id, field).await);
        assert!(key.starts_with(&format!("test/doc/{id}/{field}/")), "{key}");
        // What the store holds is sealed: no invoice text, no identifiers.
        let raw = bucket.get(&key).await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("Invoice") && !text.contains("1001234567") && !text.contains("Envelope"), "{field}");
    }
    // Served exactly as submitted.
    let res = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&ka).send().await.unwrap();
    assert!(res.text().await.unwrap() == xml, "the stored document is the submitted one");
    assert_eq!(env.get(&ka, &format!("/v1/documents/{id}/evidence")).await.0, 200);
    assert_eq!(env.get(&ka, &format!("/v1/documents/{id}/tdd")).await.0, 200);
    let res = env
        .http
        .get(format!("{}/v1/archive/export?from={}&to={}", env.api, day(-1), day(1)))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap();
    let line = res.text().await.unwrap();
    assert!(line.contains("document_base64") && line.contains("tdd_receipt_base64"), "{line}");
    // The buyer's inbound copy is an object of its own.
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let bid = inbox["items"][0]["id"].as_str().unwrap().to_string();
    assert_ne!(key_of(&column(&env, &bid, "payload").await), key_of(&column(&env, &id, "payload").await));
    // Evidence altered in the store is not handed out as evidence.
    let key = key_of(&column(&env, &id, "receipt").await);
    let mut raw = bucket.get(&key).await.unwrap();
    *raw.last_mut().unwrap() ^= 1;
    bucket.put(&key, raw).await.unwrap();
    let (code, v) = env.get(&ka, &format!("/v1/documents/{id}/evidence?part=all")).await;
    assert_eq!((code, v["error"].as_str()), (503, Some("storage_unavailable")), "{v}");
}

/// Release 2.0.1 does not write down how large a document is, but the store knows: a large one takes its room, and a
/// backlog of small ones does not wait for any.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_of_an_older_release_takes_as_much_room_as_it_has_in_the_store() {
    let Some((env, _)) = env_s3("os_room", |_| {}).await else { return };
    let ((_, key), _) = env.seller_and_buyer().await;
    stored_by_2_0_1(&env.st.db).await;
    let mut ids = vec![];
    for xml in [large_invoice(1, 100 << 10), invoice(2)] {
        ids.push(env.submit(&key, &xml, None).await.1["id"].as_str().unwrap().to_string());
    }
    let [large, small] = &ids[..] else { unreachable!() };
    let others = env.st.room(usize::MAX).unwrap();
    env.run_jobs().await;
    let states = (env.doc(&key, large).await["state"].clone(), env.doc(&key, small).await["state"].clone());
    assert_eq!(states, ("validated".into(), "sent".into()));
    let read = async |id: &str| env.get(&key, &format!("/v1/documents/{id}/xml")).await.0;
    assert_eq!((read(large).await, read(small).await), (503, 200));
    drop(others);
    env.until("sent and reported", async || {
        let d = env.doc(&key, large).await;
        d["state"] == "sent" && d["fta_state"] == "accepted"
    })
    .await;
    assert_eq!(read(large).await, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_moved_or_altered_in_the_store_never_opens() {
    let Some((env, bucket)) = env_s3("os_swap", |c| c.fta_reporting = false).await else { return };
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (other, ko) = env.client("Other LLC", ALL).await;
    env.registered(other, "0235:1009999999").await;
    let a = env.submit(&ka, &invoice(1), None).await.1["id"].as_str().unwrap().to_string();
    let theirs = invoice(2).replace("1001234567", "1009999999");
    let b = env.submit(&ko, &theirs, None).await.1["id"].as_str().unwrap().to_string();
    // Somebody with database access points A's row at B's object: it does not open (its name is sealed in).
    sqlx::query("UPDATE documents SET payload = (SELECT payload FROM documents WHERE id = $2) WHERE id = $1")
        .bind(Uuid::parse_str(&a).unwrap())
        .bind(Uuid::parse_str(&b).unwrap())
        .execute(&env.st.db)
        .await
        .unwrap();
    // Bytes from the store that do not open are never served; the store is treated as misbehaving (a retry),
    // not the document as lost (real_world / security_breadth::api10_…).
    let (code, v) = env.get(&ka, &format!("/v1/documents/{a}/xml")).await;
    assert_eq!(code, 503, "{v}");
    assert!(!v.to_string().contains("1009999999"), "never the other client's document");
    // Somebody with store access alters B's object: it does not open either.
    let key = key_of(&column(&env, &b, "payload").await);
    let mut raw = bucket.get(&key).await.unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 1;
    bucket.put(&key, raw).await.unwrap();
    assert_eq!(env.get(&ko, &format!("/v1/documents/{b}/xml")).await.0, 503);
    // A missing object is an error (the store may be behind), never an empty document.
    bucket.delete(&key).await.unwrap();
    assert!(matches!(bucket.get(&key).await, Err(S3Error::NotFound)));
    assert_eq!(env.get(&ko, &format!("/v1/documents/{b}/xml")).await.0, 503);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_store_outage_stores_nothing_and_inbound_senders_retry() {
    let Some(mut cfg) = s3("asp-unused") else { return };
    cfg.endpoint = "http://127.0.0.1:9".into();
    let env = need_db!(setup_with("os_outage", |c| c.cluster.blob_store = BlobStore::S3(cfg)).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (code, v) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!((code, v["error"].as_str()), (503, Some("storage_unavailable")), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let inbound = async |xml: String| {
        let url = format!("{}/v1/sandbox/inbound", env.api);
        let req = env.http.post(url).bearer_auth(&key).header("Content-Type", "application/xml").body(xml);
        let res = req.send().await.unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    };
    let (code, v) = inbound(invoice(3).replace("1007654321", "1001234567")).await;
    assert!(code == 503 && v.contains("the storage is unavailable; nothing was stored"), "{code} {v}");
    let peer = peppol::testpki::self_signed_credentials("POP000222");
    let (code, _) = env
        .as4_send(&peer, &invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string()), &invoice(2), &new_message_id())
        .await;
    assert_eq!(code, 503, "the sender retries; no receipt without a stored document");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(env.st.clone()));
    let r = reqwest::get(format!("{ops}/readyz")).await.unwrap();
    assert_eq!((r.status().as_u16(), r.text().await.unwrap()), (503, "object store unavailable".to_string()));
    assert!(Blobs::new(&env.st.cfg.cluster.blob_store, std::time::Duration::from_secs(2)).ensure().await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_retention_purge_deletes_the_objects_then_the_rows() {
    let Some((env, bucket)) = env_s3("os_purge", |c| {
        c.purge_expired = true;
        c.fta_reporting = false;
    })
    .await
    else {
        return;
    };
    let ((_, ka), _) = env.seller_and_buyer().await;
    let id = env.submit(&ka, &invoice(1), None).await.1["id"].as_str().unwrap().to_string();
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    let keys = [key_of(&column(&env, &id, "payload").await), key_of(&column(&env, &id, "receipt").await)];
    sqlx::query(
        "UPDATE documents SET created_at = now() - interval '8 years', retain_until = now() - interval '1 day'",
    )
    .execute(&env.st.db)
    .await
    .unwrap();
    assert!(fiscenvo_asp::archive::purge_expired(&env.st).await.unwrap() >= 1);
    for k in &keys {
        assert!(matches!(bucket.get(k).await, Err(S3Error::NotFound)), "{k}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    assert_eq!(env.call(&ka, M::GET, &format!("/v1/documents/{id}"), None).await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn migrate_creates_the_bucket_once() {
    let Some(cfg) = s3(&format!("asp-new-{}", &Uuid::new_v4().simple().to_string()[..8])) else { return };
    let b = Bucket::new(cfg, std::time::Duration::from_secs(10));
    assert!(matches!(b.ready().await, Err(S3Error::NotFound)));
    assert!(b.ensure_bucket().await.unwrap(), "created");
    assert!(!b.ensure_bucket().await.unwrap(), "already there");
    b.ready().await.unwrap();
}
