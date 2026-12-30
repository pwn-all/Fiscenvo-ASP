//! A minimal S3 client (PUT, GET, HEAD, DELETE object; HEAD bucket) for any S3-compatible store (AWS S3 in the UAE
//! region `me-central-1`, MinIO, others), signed with AWS Signature Version 4 on RustCrypto HMAC-SHA256. What is
//! stored is already sealed by the archive key ring (`crypto::Vault`): the store never sees a document.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::config::S3Config;
use crate::crypto::hex;

/// Largest object read back (a sealed document is at most MAX_DOCUMENT_BYTES plus a few bytes).
const MAX_OBJECT: usize = 128 * 1024 * 1024;

#[derive(Clone)]
pub struct Bucket {
    cfg: S3Config,
    http: reqwest::Client,
}

#[derive(Debug, thiserror::Error)]
pub enum S3Error {
    #[error("object store: {0}")]
    Unavailable(String),
    #[error("object store: no such object")]
    NotFound,
}

fn hmac(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes any key length");
    m.update(msg);
    m.finalize().into_bytes().into()
}

/// RFC 3986 unreserved characters stay, everything else is percent-encoded; `/` stays in paths.
fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The `Authorization` header of a request (AWS SigV4, service `s3`). `headers` are the lower-case names and
/// values to sign (host, x-amz-date and x-amz-content-sha256 among them); the path is encoded here.
pub fn authorization(
    access_key: &str,
    secret: &str,
    region: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    amz_date: &str,
    payload_sha256: &str,
) -> String {
    let mut h: Vec<(String, String)> =
        headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string())).collect();
    h.sort();
    let canonical_headers: String = h.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed: Vec<&str> = h.iter().map(|(k, _)| k.as_str()).collect();
    let signed = signed.join(";");
    let canonical = format!("{method}\n{}\n\n{canonical_headers}\n{signed}\n{payload_sha256}", uri_encode(path, true));
    let date = &amz_date[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&Sha256::digest(canonical.as_bytes())));
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, b"s3");
    let k = hmac(&k, b"aws4_request");
    let signature = hex(&hmac(&k, to_sign.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={signature}")
}

impl Bucket {
    pub fn new(cfg: S3Config, timeout: std::time::Duration) -> Bucket {
        // The operator's own store, possibly on a private network; no redirects.
        Bucket { cfg, http: crate::net::client(true, timeout) }
    }

    /// The object key for a name: the prefix, then the name.
    pub fn key(&self, name: &str) -> String {
        format!("{}{name}", self.cfg.prefix)
    }

    fn url_and_path(&self, key: &str) -> Result<(reqwest::Url, String, String), S3Error> {
        let bad = |_| S3Error::Unavailable("S3_ENDPOINT is not a URL".into());
        let base = reqwest::Url::parse(&self.cfg.endpoint).map_err(bad)?;
        let host = base.host_str().ok_or_else(|| S3Error::Unavailable("S3_ENDPOINT has no host".into()))?;
        let host = match base.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        };
        let (host, path) = if self.cfg.path_style {
            (host, if key.is_empty() { format!("/{}", self.cfg.bucket) } else { format!("/{}/{key}", self.cfg.bucket) })
        } else {
            (format!("{}.{host}", self.cfg.bucket), format!("/{key}"))
        };
        let encoded = uri_encode(&path, true);
        let url = reqwest::Url::parse(&format!("{}://{host}{encoded}", base.scheme())).map_err(bad)?;
        // What is signed must be what goes on the wire (a `.` or `..` segment would be normalised away).
        if url.path() != encoded {
            return Err(S3Error::Unavailable("the object key changes when sent (dot segments in S3_PREFIX?)".into()));
        }
        Ok((url, host, path))
    }

    async fn call(&self, method: reqwest::Method, key: &str, body: Vec<u8>) -> Result<reqwest::Response, S3Error> {
        let (url, host, path) = self.url_and_path(key)?;
        let amz_date = time::OffsetDateTime::now_utc()
            .format(time::macros::format_description!("[year][month][day]T[hour][minute][second]Z"))
            .unwrap_or_default();
        let sha = hex(&Sha256::digest(&body));
        let mut headers = vec![("host", host.as_str()), ("x-amz-content-sha256", &sha), ("x-amz-date", &amz_date)];
        if let Some(t) = &self.cfg.session_token {
            headers.push(("x-amz-security-token", t));
        }
        let auth = authorization(
            &self.cfg.access_key_id,
            &self.cfg.secret_access_key,
            &self.cfg.region,
            method.as_str(),
            &path,
            &headers,
            &amz_date,
            &sha,
        );
        let mut req = self.http.request(method, url).header("Authorization", auth);
        for (k, v) in headers.iter().filter(|(k, _)| *k != "host") {
            req = req.header(*k, *v);
        }
        req.body(body).send().await.map_err(|e| S3Error::Unavailable(crate::net::why(e)))
    }

    fn status(res: &reqwest::Response, what: &str) -> Result<(), S3Error> {
        match res.status().as_u16() {
            200..=299 => Ok(()),
            404 => Err(S3Error::NotFound),
            s => Err(S3Error::Unavailable(format!("{what} answered HTTP {s}"))),
        }
    }

    pub async fn put(&self, key: &str, body: Vec<u8>) -> Result<(), S3Error> {
        let res = self.call(reqwest::Method::PUT, key, body).await?;
        Self::status(&res, "PUT")
    }

    /// A 404 is `NotFound` only when the store says the object is not there (`NoSuchKey`): a missing bucket, a
    /// wrong region or a proxy's 404 page is an outage of the store, never "the document is gone".
    async fn not_found(res: reqwest::Response, what: &str) -> S3Error {
        let body = crate::net::capped(res, 64 * 1024).await.unwrap_or_default();
        if String::from_utf8_lossy(&body).contains("<Code>NoSuchKey</Code>") {
            S3Error::NotFound
        } else {
            S3Error::Unavailable(format!("{what} answered HTTP 404 without NoSuchKey (bucket or endpoint missing?)"))
        }
    }

    pub async fn get(&self, key: &str) -> Result<Vec<u8>, S3Error> {
        let res = self.call(reqwest::Method::GET, key, vec![]).await?;
        if res.status().as_u16() == 404 {
            return Err(Self::not_found(res, "GET").await);
        }
        Self::status(&res, "GET")?;
        crate::net::capped(res, MAX_OBJECT).await.map_err(S3Error::Unavailable)
    }

    /// How large an object is.
    pub async fn size(&self, key: &str) -> Result<usize, S3Error> {
        let res = self.call(reqwest::Method::HEAD, key, vec![]).await?;
        Self::status(&res, "HEAD")?;
        let length = res.headers().get(reqwest::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse().ok());
        length.ok_or_else(|| S3Error::Unavailable("HEAD answered without a length".into()))
    }

    /// Deleting an object that is not there succeeds (S3 answers 204; a store that answers `NoSuchKey` too), so
    /// a retried purge is harmless. Any other 404 (no such bucket, a proxy's page) is an outage: the purge then
    /// keeps the document's row rather than forget an object that may still be in the real bucket.
    pub async fn delete(&self, key: &str) -> Result<(), S3Error> {
        let res = self.call(reqwest::Method::DELETE, key, vec![]).await?;
        if res.status().as_u16() == 404 {
            return match Self::not_found(res, "DELETE").await {
                S3Error::NotFound => Ok(()),
                e => Err(e),
            };
        }
        Self::status(&res, "DELETE")
    }

    /// Creates the bucket unless it exists (`fiscenvo-asp migrate`); true when it was created. Outside
    /// us-east-1, S3 wants the region in the request.
    pub async fn ensure_bucket(&self) -> Result<bool, S3Error> {
        match self.ready().await {
            Ok(()) => return Ok(false),
            Err(S3Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        let body = if self.cfg.region == "us-east-1" {
            vec![]
        } else {
            format!(
                "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>",
                self.cfg.region
            )
            .into_bytes()
        };
        let res = self.call(reqwest::Method::PUT, "", body).await?;
        if res.status().as_u16() == 409 {
            // Another `migrate` created it a moment ago.
            let body = crate::net::capped(res, 64 * 1024).await.unwrap_or_default();
            if String::from_utf8_lossy(&body).contains("<Code>BucketAlreadyOwnedByYou</Code>") {
                return Ok(false);
            }
            return Err(S3Error::Unavailable("PUT bucket answered HTTP 409".into()));
        }
        Self::status(&res, "PUT bucket")?;
        Ok(true)
    }

    /// Why nothing comes back from the store, or only that it cannot. (One that refuses what it is asked, or does not know the
    /// question, is there.)
    pub async fn unreachable(&self) -> Option<String> {
        match self.call(reqwest::Method::HEAD, "", vec![]).await {
            Ok(res) => {
                Some(res.status()).filter(|s| s.is_server_error() && s.as_u16() != 501).map(|s| format!("HTTP {s}"))
            }
            Err(e) => Some(e.to_string()),
        }
    }

    /// The bucket exists and our credentials work (readiness).
    pub async fn ready(&self) -> Result<(), S3Error> {
        let res = self.call(reqwest::Method::HEAD, "", vec![]).await?;
        Self::status(&res, "HEAD bucket")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AK: &str = "AKIAIOSFODNN7EXAMPLE";
    const SK: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    /// The examples of the Amazon S3 API reference, "Signature Calculations for the Authorization Header".
    #[test]
    fn aws_documentation_examples() {
        let get = authorization(
            AK,
            SK,
            "us-east-1",
            "GET",
            "/test.txt",
            &[
                ("host", "examplebucket.s3.amazonaws.com"),
                ("range", "bytes=0-9"),
                ("x-amz-content-sha256", EMPTY),
                ("x-amz-date", "20130524T000000Z"),
            ],
            "20130524T000000Z",
            EMPTY,
        );
        assert_eq!(
            get,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        let body = hex(&Sha256::digest(b"Welcome to Amazon S3."));
        assert_eq!(body, "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072");
        let put = authorization(
            AK,
            SK,
            "us-east-1",
            "PUT",
            "/test$file.text",
            &[
                ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                ("host", "examplebucket.s3.amazonaws.com"),
                ("x-amz-content-sha256", &body),
                ("x-amz-date", "20130524T000000Z"),
                ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ],
            "20130524T000000Z",
            &body,
        );
        assert!(put.ends_with("Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"), "{put}");
    }

    #[test]
    fn urls_path_and_virtual_host_style() {
        let cfg = S3Config {
            endpoint: "http://minio:9000".into(),
            region: "me-central-1".into(),
            bucket: "asp-archive".into(),
            access_key_id: AK.into(),
            secret_access_key: SK.into(),
            session_token: None,
            path_style: true,
            prefix: "prod/".into(),
        };
        let b = Bucket::new(cfg.clone(), std::time::Duration::from_secs(5));
        let (url, host, path) = b.url_and_path(&b.key("doc/1/payload")).unwrap();
        assert_eq!(url.as_str(), "http://minio:9000/asp-archive/prod/doc/1/payload");
        assert_eq!((host.as_str(), path.as_str()), ("minio:9000", "/asp-archive/prod/doc/1/payload"));
        let v = Bucket::new(
            S3Config { endpoint: "https://s3.me-central-1.amazonaws.com".into(), path_style: false, ..cfg },
            std::time::Duration::from_secs(5),
        );
        let (url, host, _) = v.url_and_path("doc/1/payload").unwrap();
        assert_eq!(url.as_str(), "https://asp-archive.s3.me-central-1.amazonaws.com/doc/1/payload");
        assert_eq!(host, "asp-archive.s3.me-central-1.amazonaws.com");
        assert_eq!(uri_encode("a b$/c", true), "a%20b%24/c");
        assert!(!format!("{:?}", b.cfg).contains(SK), "no secret in logs");
        // A key that a URL would normalise is never signed one way and sent another.
        assert!(b.url_and_path("prod/./doc/1").is_err() && b.url_and_path("prod/../doc/1").is_err());
    }

    /// A store that answers every request with `status` and `body` (S3 error documents).
    async fn store(answers: Vec<(&'static str, u16, &'static str)>) -> Bucket {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = axum::Router::new().fallback(move |m: axum::http::Method| {
            let a = answers.iter().find(|(method, _, _)| *method == m.as_str()).copied().unwrap_or(("", 500, ""));
            async move { (axum::http::StatusCode::from_u16(a.1).unwrap(), a.2) }
        });
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let cfg = S3Config {
            endpoint: format!("http://{addr}"),
            region: "me-central-1".into(),
            bucket: "asp-archive".into(),
            access_key_id: AK.into(),
            secret_access_key: SK.into(),
            session_token: None,
            path_style: true,
            prefix: String::new(),
        };
        Bucket::new(cfg, std::time::Duration::from_secs(5))
    }

    const NO_SUCH_KEY: &str =
        "<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>";
    const NO_SUCH_BUCKET: &str =
        "<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message></Error>";

    #[tokio::test]
    async fn only_the_store_saying_the_object_is_not_there_makes_a_delete_harmless() {
        assert!(store(vec![("DELETE", 204, "")]).await.delete("doc/1").await.is_ok());
        assert!(store(vec![("DELETE", 404, NO_SUCH_KEY)]).await.delete("doc/1").await.is_ok());
        for (what, body) in [("no such bucket", NO_SUCH_BUCKET), ("a proxy's 404 page", "<html>Not Found</html>")] {
            let r = store(vec![("DELETE", 404, body)]).await.delete("doc/1").await;
            assert!(matches!(r, Err(S3Error::Unavailable(_))), "{what}: {r:?}");
        }
        assert!(matches!(store(vec![("GET", 404, NO_SUCH_KEY)]).await.get("doc/1").await, Err(S3Error::NotFound)));
        assert!(matches!(
            store(vec![("GET", 404, NO_SUCH_BUCKET)]).await.get("doc/1").await,
            Err(S3Error::Unavailable(_))
        ));
        // How large an object is, without reading it.
        assert_eq!(store(vec![("HEAD", 200, "12345")]).await.size("doc/1").await.unwrap(), 5);
        assert!(matches!(store(vec![("HEAD", 404, "")]).await.size("doc/1").await, Err(S3Error::NotFound)));
        // For the log of a service that is not ready: what is missing is no object.
        let ready = crate::blob::Blobs::S3(store(vec![("HEAD", 404, "")]).await).ready().await;
        assert_eq!(ready.unwrap_err(), "object store: no such bucket (`fiscenvo-asp migrate` creates it)");
        // A bucket another `migrate` created a moment ago.
        let mine = "<Error><Code>BucketAlreadyOwnedByYou</Code></Error>";
        assert!(!store(vec![("HEAD", 404, ""), ("PUT", 409, mine)]).await.ensure_bucket().await.unwrap());
        assert!(
            store(vec![("HEAD", 404, ""), ("PUT", 409, "<Error><Code>BucketAlreadyExists</Code></Error>")])
                .await
                .ensure_bucket()
                .await
                .is_err()
        );
    }
}
