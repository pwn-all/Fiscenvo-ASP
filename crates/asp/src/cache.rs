//! Caches for slow remote answers (outbound SMP lookups, CRLs, OCSP answers) and for expensive answers of our own
//! (signed SMP metadata): each replica keeps its own copy with a time to live (L1) in front of a table every
//! replica shares (L2), and fetches a missing key once at a time per replica (single flight), so a burst of
//! requests does not become a burst of downloads. Every value is checked by its user each time it is used (a
//! CRL or OCSP answer against the issuer, SMP metadata against the SMP's signature), so correctness never
//! depends on what any cache holds or on replicas agreeing.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use sqlx::PgPool;

/// A cached value: used as is until `refresh_after`, then refreshed; when the refresh fails, still used until
/// `expires_at` (Unix seconds).
#[derive(Debug, Clone)]
pub struct Entry {
    pub value: Arc<Vec<u8>>,
    pub refresh_after: u64,
    pub expires_at: u64,
}

impl Entry {
    pub fn new(value: Vec<u8>, refresh_after: u64, expires_at: u64) -> Entry {
        Entry { value: Arc::new(value), refresh_after: refresh_after.min(expires_at), expires_at }
    }
}

#[derive(Clone)]
pub struct Cache {
    inner: Arc<Inner>,
}

/// The lock of one key's fetches, and how the last one under it failed, and when.
type Flight = tokio::sync::Mutex<Option<(Instant, Box<dyn Any + Send>)>>;

struct Inner {
    capacity: usize,
    local: Mutex<HashMap<String, Entry>>,
    flights: Mutex<HashMap<String, Weak<Flight>>>,
}

impl Cache {
    pub fn new(capacity: usize) -> Cache {
        Cache { inner: Arc::new(Inner { capacity, local: Default::default(), flights: Default::default() }) }
    }

    pub fn local_len(&self) -> usize {
        self.inner.local.lock().expect("cache lock").len()
    }

    fn local_get(&self, key: &str, now: u64) -> Option<Entry> {
        self.inner.local.lock().expect("cache lock").get(key).filter(|e| e.expires_at > now).cloned()
    }

    fn local_put(&self, key: &str, e: Entry, now: u64) {
        let mut m = self.inner.local.lock().expect("cache lock");
        if m.len() >= self.inner.capacity && !m.contains_key(key) {
            m.retain(|_, v| v.expires_at > now);
            // Still full of live entries: drop an arbitrary tenth rather than grow without bound.
            if m.len() >= self.inner.capacity {
                let drop: Vec<String> = m.keys().take((self.inner.capacity / 10).max(1)).cloned().collect();
                for k in drop {
                    m.remove(&k);
                }
            }
        }
        m.insert(key.to_string(), e);
    }

    /// One lock per key, shared by the tasks of this replica that want it at the same time.
    fn flight(&self, key: &str) -> Arc<Flight> {
        let mut f = self.inner.flights.lock().expect("cache lock");
        if let Some(l) = f.get(key).and_then(Weak::upgrade) {
            return l;
        }
        if f.len() > 1024 {
            f.retain(|_, w| w.strong_count() > 0);
        }
        let l = Arc::new(Flight::default());
        f.insert(key.to_string(), Arc::downgrade(&l));
        l
    }

    /// From the shared table; database trouble is a miss (the caller fetches), never an error.
    async fn shared_get(db: &PgPool, key: &str) -> Option<Entry> {
        let row: Result<Option<(Vec<u8>, i64, i64)>, _> = sqlx::query_as(
            "SELECT value, extract(epoch FROM refresh_after)::bigint, extract(epoch FROM expires_at)::bigint
             FROM shared_cache WHERE key = $1 AND expires_at > now()",
        )
        .bind(key)
        .fetch_optional(db)
        .await;
        match row {
            Ok(r) => r.map(|(v, r, e)| Entry::new(v, r.max(0) as u64, e.max(0) as u64)),
            Err(e) => {
                tracing::warn!(error = %e, "shared cache read");
                None
            }
        }
    }

    async fn shared_put(db: &PgPool, key: &str, e: &Entry) {
        let r = sqlx::query(
            "INSERT INTO shared_cache (key, value, refresh_after, expires_at) VALUES ($1, $2, to_timestamp($3), to_timestamp($4))
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, refresh_after = EXCLUDED.refresh_after, expires_at = EXCLUDED.expires_at",
        )
        .bind(key)
        .bind(e.value.as_slice())
        .bind(e.refresh_after as f64)
        .bind(e.expires_at as f64)
        .execute(db)
        .await;
        if let Err(err) = r {
            tracing::warn!(error = %err, "shared cache write");
        }
    }

    /// Drops this replica's copy (the next use reads the shared one).
    pub fn forget_local(&self, key: &str) {
        self.inner.local.lock().expect("cache lock").remove(key);
    }

    /// Drops both copies: the next use fetches.
    pub async fn forget(&self, db: &PgPool, key: &str) {
        self.forget_local(key);
        if let Err(e) = sqlx::query("DELETE FROM shared_cache WHERE key = $1").bind(key).execute(db).await {
            tracing::warn!(error = %e, "shared cache delete");
        }
    }

    /// Marks both copies due for a refresh without deleting them: the next lookup asks the source again and
    /// replaces them when it answers, or serves the cached value until `expires_at` while the source is down.
    pub async fn stale(&self, db: &PgPool, key: &str) {
        if let Some(e) = self.inner.local.lock().expect("cache lock").get_mut(key) {
            e.refresh_after = 0;
        }
        if let Err(e) = sqlx::query("UPDATE shared_cache SET refresh_after = to_timestamp(0) WHERE key = $1")
            .bind(key)
            .execute(db)
            .await
        {
            tracing::warn!(error = %e, "shared cache stale");
        }
    }

    /// Stores a value in both levels.
    pub async fn put(&self, db: &PgPool, key: &str, e: Entry) {
        self.local_put(key, e.clone(), crate::now_secs());
        Self::shared_put(db, key, &e).await;
    }

    /// A value that has not expired, from either level.
    pub async fn get(&self, db: &PgPool, key: &str) -> Option<Entry> {
        let now = crate::now_secs();
        if let Some(e) = self.local_get(key, now) {
            return Some(e);
        }
        let e = Self::shared_get(db, key).await?;
        self.local_put(key, e.clone(), now);
        Some(e)
    }

    /// The value for `key`: this replica's copy, else the shared one, else `fetch` (one fetch per key at a time
    /// in this replica). A value past `refresh_after` is fetched again; when that fails, the old value serves
    /// until `expires_at`, and only then the error is returned: also to those that waited for this fetch, else each
    /// of them would wait for a hung source in its turn.
    pub async fn get_or_fetch<E, F, Fut>(&self, db: &PgPool, key: &str, fetch: F) -> Result<Entry, E>
    where
        E: std::fmt::Display + Clone + Send + 'static,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Entry, E>>,
    {
        self.get_or_fetch_if(db, key, |_| true, fetch).await
    }

    /// Like [`get_or_fetch`], but serves a stale cached value on error only when `allow_stale(&err)` returns
    /// `true` (transient failures). When `allow_stale(&err)` is `false` (an authoritative negative answer, such
    /// as an SMP 404 or withdrawn document type), any stale cached copy is dropped and the error is returned.
    pub async fn get_or_fetch_if<E, F, Fut, P>(
        &self,
        db: &PgPool,
        key: &str,
        allow_stale: P,
        fetch: F,
    ) -> Result<Entry, E>
    where
        E: std::fmt::Display + Clone + Send + 'static,
        P: FnOnce(&E) -> bool,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Entry, E>>,
    {
        let now = crate::now_secs();
        if let Some(e) = self.local_get(key, now).filter(|e| e.refresh_after > now) {
            return Ok(e);
        }
        let flight = self.flight(key);
        let asked = Instant::now();
        let mut failed = flight.lock().await;
        let now = crate::now_secs();
        // Another task may have fetched it while this one waited.
        let local = self.local_get(key, now);
        if let Some(e) = local.clone().filter(|e| e.refresh_after > now) {
            return Ok(e);
        }
        if let Some(err) = failed.as_ref().filter(|(at, _)| *at >= asked).and_then(|(_, e)| e.downcast_ref::<E>()) {
            return Err(err.clone());
        }
        let shared = Self::shared_get(db, key).await;
        if let Some(e) = shared.clone().filter(|e| e.refresh_after > now) {
            self.local_put(key, e.clone(), now);
            return Ok(e);
        }
        match fetch().await {
            Ok(e) => {
                self.put(db, key, e.clone()).await;
                Ok(e)
            }
            Err(err) => {
                if !allow_stale(&err) {
                    self.forget(db, key).await;
                    *failed = Some((Instant::now(), Box::new(err.clone())));
                    return Err(err);
                }
                // The fetch may have taken a while: what expired meanwhile is no answer.
                let now = crate::now_secs();
                match [local, shared].into_iter().flatten().filter(|e| e.expires_at > now).max_by_key(|e| e.expires_at)
                {
                    Some(stale) => {
                        tracing::warn!(key, error = %err, "refresh failed; serving the cached value until it expires");
                        // Not asked again for a minute: every request would otherwise wait for the same failing
                        // source in turn.
                        let stale = Entry { refresh_after: (now + 60).min(stale.expires_at), ..stale };
                        self.local_put(key, stale.clone(), now);
                        Ok(stale)
                    }
                    None => {
                        *failed = Some((Instant::now(), Box::new(err.clone())));
                        Err(err)
                    }
                }
            }
        }
    }

    /// Removes expired shared entries (a periodic task of the leader).
    pub async fn purge_expired(db: &PgPool) -> Result<u64, sqlx::Error> {
        Ok(sqlx::query("DELETE FROM shared_cache WHERE expires_at < now()").execute(db).await?.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_entries_expire_and_the_size_is_bounded() {
        let c = Cache::new(10);
        for i in 0..25 {
            c.local_put(&format!("k{i}"), Entry::new(vec![1], 50, 100), 10);
        }
        assert!(c.local_len() <= 10, "{}", c.local_len());
        c.local_put("old", Entry::new(vec![1], 5, 20), 10);
        assert!(c.local_get("old", 19).is_some());
        assert!(c.local_get("old", 20).is_none(), "expired");
        assert_eq!(Entry::new(vec![], 99, 50).refresh_after, 50, "never refreshed after it expires");
        // One flight per key while somebody holds it; a new one after.
        let a = c.flight("x");
        assert!(Arc::ptr_eq(&a, &c.flight("x")));
        drop(a);
        let _b = c.flight("x");
    }

    #[test]
    fn a_full_cache_drops_expired_entries_before_live_ones() {
        let c = Cache::new(10);
        for i in 0..10 {
            let expires = if i < 5 { 20 } else { 100 };
            c.local_put(&format!("k{i}"), Entry::new(vec![1], expires, expires), 10);
        }
        c.local_put("new", Entry::new(vec![1], 100, 100), 30);
        assert!((5..10).all(|i| c.local_get(&format!("k{i}"), 30).is_some()), "every live entry kept");
        assert_eq!(c.local_len(), 6);
    }

    #[tokio::test]
    async fn a_failed_refresh_is_not_repeated_by_every_request_and_never_serves_an_expired_value() {
        use std::sync::atomic::{AtomicU32, Ordering};
        // No database: the shared level misses, as when it is down.
        let db = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let c = Cache::new(10);
        let now = crate::now_secs();
        c.local_put("k", Entry::new(vec![1], now - 1, now + 3600), now);
        let calls = AtomicU32::new(0);
        let failing = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<Entry, String>("source down".into())
        };
        for _ in 0..3 {
            assert_eq!(c.get_or_fetch(&db, "k", failing).await.unwrap().value[0], 1, "the cached value serves");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "asked once, not by every request");
        // A value that expires while a slow fetch runs is not an answer.
        let now = crate::now_secs();
        c.local_put("e", Entry::new(vec![2], now - 1, now + 1), now);
        let slow = || async {
            tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
            Err::<Entry, String>("source down".into())
        };
        assert!(c.get_or_fetch(&db, "e", slow).await.is_err());
        // A stale entry asks the source again and replaces on success, or serves the cached value on error.
        let now = crate::now_secs();
        c.local_put("s", Entry::new(vec![1], now + 3600, now + 7200), now);
        c.stale(&db, "s").await;
        assert_eq!(c.get_or_fetch(&db, "s", failing).await.unwrap().value.as_slice(), &[1]);
        c.stale(&db, "s").await;
        let fresh =
            c.get_or_fetch(&db, "s", || async { Ok::<_, String>(Entry::new(vec![2], now + 3600, now + 7200)) }).await;
        assert_eq!(fresh.unwrap().value.as_slice(), &[2]);
    }

    /// A source that hangs costs its timeout once, not once for each of those that wait for it.
    #[tokio::test]
    async fn those_that_waited_for_a_fetch_that_failed_get_its_failure() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let db = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let c = Cache::new(10);
        let calls = AtomicU32::new(0);
        let hung = || async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            Err::<Entry, String>(format!("timeout {}", calls.fetch_add(1, Ordering::SeqCst)))
        };
        for allow_stale in [true, false] {
            let round = calls.load(Ordering::SeqCst);
            let four = (0..4).map(|_| c.get_or_fetch_if(&db, "k", |_| allow_stale, hung));
            for answer in futures_util::future::join_all(four).await {
                assert_eq!(answer.unwrap_err(), format!("timeout {round}"));
            }
            // Who comes later asks the source again.
            assert_eq!(c.get_or_fetch(&db, "k", hung).await.unwrap_err(), format!("timeout {}", round + 1));
        }
    }
}
