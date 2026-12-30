//! Limits that hold across every replica: per-key rate limits (a token bucket per API key in PostgreSQL, behind
//! a per-replica pre-check) and concurrency quotas (slots with an expiry, per client, per sending and per
//! receiving access point). PostgreSQL is enough at the rates measured in docs/DEPLOYMENT.md; the state is in
//! UNLOGGED tables (no WAL), and a quota slot held by a replica that dies frees itself when it expires.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::AppState;

/// Fixed one-minute windows per key, in this replica only. A replica never lets a key past the cluster-wide
/// limit on its own, so a key hammering one replica is refused here without asking the database. It holds
/// the keys counted in the current minute only (the callers count authenticated keys).
#[derive(Default)]
pub struct LocalLimiter {
    /// The current minute and each key's count in it.
    windows: Mutex<(u64, HashMap<String, u32>)>,
}

impl LocalLimiter {
    fn window(&self, now_secs: u64) -> std::sync::MutexGuard<'_, (u64, HashMap<String, u32>)> {
        let mut w = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        if w.0 != now_secs / 60 {
            *w = (now_secs / 60, HashMap::new());
        }
        w
    }

    /// Counts one request of `key`; false once it is over `per_minute` in this minute.
    pub fn allow(&self, key: &str, per_minute: u32, now_secs: u64) -> bool {
        let mut w = self.window(now_secs);
        let n = w.1.entry(key.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        *n <= per_minute
    }

    /// Whether `key` has used up this minute here, without counting anything.
    pub fn exhausted(&self, key: &str, per_minute: u32, now_secs: u64) -> bool {
        self.window(now_secs).1.get(key).is_some_and(|n| *n >= per_minute)
    }

    /// Keys counted in the current minute.
    pub fn len(&self, now_secs: u64) -> usize {
        self.window(now_secs).1.len()
    }

    pub fn is_empty(&self, now_secs: u64) -> bool {
        self.len(now_secs) == 0
    }
}

/// The cluster-wide decision for one request of `key`: a token bucket holding at most `per_minute` tokens,
/// refilled at `per_minute` per minute, one token per request; updated by one atomic statement.
pub async fn allow(st: &AppState, key: &str, per_minute: u32) -> Result<bool, sqlx::Error> {
    if !st.local_limiter.allow(key, per_minute, crate::now_secs()) {
        return Ok(false);
    }
    let cap = f64::from(per_minute);
    // GREATEST(0, ...): a database clock stepped back must not take tokens away.
    let (allowed,): (bool,) = sqlx::query_as(
        "INSERT INTO rate_buckets AS b (key, tokens, updated_at, allowed) VALUES ($1, $2 - 1, now(), true)
         ON CONFLICT (key) DO UPDATE SET
           tokens = CASE WHEN LEAST($2, b.tokens + GREATEST(0, extract(epoch FROM now() - b.updated_at)) * $2 / 60) >= 1
                         THEN LEAST($2, b.tokens + GREATEST(0, extract(epoch FROM now() - b.updated_at)) * $2 / 60) - 1
                         ELSE LEAST($2, b.tokens + GREATEST(0, extract(epoch FROM now() - b.updated_at)) * $2 / 60) END,
           allowed = LEAST($2, b.tokens + GREATEST(0, extract(epoch FROM now() - b.updated_at)) * $2 / 60) >= 1,
           updated_at = now()
         RETURNING allowed",
    )
    .bind(key)
    .bind(cap)
    .fetch_one(&st.db)
    .await?;
    Ok(allowed)
}

/// A concurrency slot; released when dropped (or, if this replica dies, when it expires).
pub struct Slot {
    st: Option<AppState>,
    key: String,
    slot: i32,
    holder: Uuid,
    since: Instant,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Slot({} #{})", self.key, self.slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(st) = self.st.take() else { return };
        let (key, slot, holder) = (std::mem::take(&mut self.key), self.slot, self.holder);
        st.lines.took(&key, self.since.elapsed());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let release = sqlx::query("DELETE FROM quota_slots WHERE key = $1 AND slot = $2 AND holder = $3")
                    .bind(&key)
                    .bind(slot)
                    .bind(holder)
                    .execute(&st.db);
                let _ = crate::answered(Duration::from_secs(10), release).await;
                crate::jobs::next_in_line(&st, &key).await;
            });
        }
    }
}

impl Slot {
    /// The quota key this slot belongs to (`client:<id>`, `partner:<id>`, ...).
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Gives the slot back now, waiting until it is (rather than on drop, in the background).
    pub async fn release(mut self) {
        if let Some(st) = self.st.take() {
            let _ = sqlx::query("DELETE FROM quota_slots WHERE key = $1 AND slot = $2 AND holder = $3")
                .bind(&self.key)
                .bind(self.slot)
                .bind(self.holder)
                .execute(&st.db)
                .await;
        }
    }
}

/// Where a request's concurrency slot is kept, so that it is given back before the answer leaves: a client that
/// sends its next request as soon as it has the answer never finds its own previous request still counted.
#[derive(Clone, Default)]
pub struct SlotHolder(Arc<std::sync::Mutex<Option<Slot>>>);

impl SlotHolder {
    pub fn keep(&self, slot: Slot) {
        *self.0.lock().expect("slot lock") = Some(slot);
    }
}

/// Middleware for the client API: gives the request's slot back before answering, and tags the answer with the
/// account so the listener's answer budget caps each account's share (`crate::limit`).
pub async fn release_after(mut req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let holder = SlotHolder::default();
    req.extensions_mut().insert(holder.clone());
    let mut res = next.run(req).await;
    let slot = holder.0.lock().expect("slot lock").take();
    if let Some(slot) = slot {
        res.extensions_mut().insert(crate::Account(Arc::from(slot.key())));
        slot.release().await;
    }
    res
}

/// Takes one of `limit` slots of `key` for at most `ttl`; None when all are in use. Two replicas racing for the
/// same free slot: one wins, the other tries another (three rounds).
pub async fn acquire(st: &AppState, key: &str, limit: u32, ttl: Duration) -> Result<Option<Slot>, sqlx::Error> {
    let holder = Uuid::new_v4();
    for _ in 0..3 {
        let got: Option<(i32,)> = sqlx::query_as(
            "WITH free AS (
               SELECT s FROM generate_series(0, $3 - 1) s
               WHERE NOT EXISTS (SELECT 1 FROM quota_slots q WHERE q.key = $1 AND q.slot = s AND q.expires_at > now())
               ORDER BY random() LIMIT 1)
             INSERT INTO quota_slots (key, slot, holder, expires_at)
             SELECT $1, s, $2, now() + make_interval(secs => $4) FROM free
             ON CONFLICT (key, slot) DO UPDATE SET holder = EXCLUDED.holder, expires_at = EXCLUDED.expires_at
               WHERE quota_slots.expires_at <= now()
             RETURNING slot",
        )
        .bind(key)
        .bind(holder)
        .bind(limit as i32)
        .bind(ttl.as_secs_f64())
        .fetch_optional(&st.db)
        .await?;
        if let Some((slot,)) = got {
            return Ok(Some(Slot { st: Some(st.clone()), key: key.to_string(), slot, holder, since: Instant::now() }));
        }
        let used: (i64,) = sqlx::query_as("SELECT count(*) FROM quota_slots WHERE key = $1 AND expires_at > now()")
            .bind(key)
            .fetch_one(&st.db)
            .await?;
        if used.0 >= i64::from(limit) {
            return Ok(None);
        }
    }
    Ok(None)
}

/// The jobs that wait for a place among the messages in flight to an access point (PEER_SEND_MAX_CONCURRENT), as far as this process
/// has met them. The one that has waited longest gets the next place that becomes free here ([`crate::jobs::next_in_line`]).
/// For those that become free elsewhere they ask by themselves, one behind the other, for each place some four times while a
/// message there takes its time: a thousand reports for a slow corner 5 kept the worker busy with nothing else when each came
/// back twice a second, and which of them got the place was chance.
#[derive(Default)]
pub struct Lines(Mutex<HashMap<String, Line>>);

struct Line {
    /// The lower its number, the longer a job waits.
    jobs: BTreeSet<i64>,
    /// When the last of them asks by itself.
    last: Instant,
    /// How long the latest message there has held its place.
    took: Duration,
}

/// No job sleeps longer than this in line: the process that would have woken it may be gone.
pub(crate) const LONGEST_TURN: Duration = Duration::from_secs(60);

/// So many of a line are remembered (another worker may have sent them long ago); the others ask by themselves meanwhile.
const REMEMBERED: usize = 10_000;

impl Lines {
    fn all(&self) -> std::sync::MutexGuard<'_, HashMap<String, Line>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How long one more sleeps that has found all `places` of `key` taken.
    pub fn turn(&self, key: &str, places: u32) -> Duration {
        let now = Instant::now();
        let mut lines = self.all();
        lines.retain(|_, line| now.saturating_duration_since(line.last) < LONGEST_TURN);
        let new = || Line { jobs: BTreeSet::new(), last: now, took: Duration::from_secs(1) };
        let line = lines.entry(key.into()).or_insert_with(new);
        let next = line.last + line.took / places.saturating_mul(4).max(1);
        line.last = next.clamp(now + Duration::from_millis(250), now + LONGEST_TURN);
        line.last - now
    }

    /// `job` sleeps there now, as its row says.
    pub fn join(&self, key: &str, job: i64) {
        if let Some(line) = self.all().get_mut(key).filter(|line| line.jobs.len() < REMEMBERED) {
            line.jobs.insert(job);
        }
    }

    /// Who has waited longest; not in line any more.
    pub fn next(&self, key: &str) -> Option<i64> {
        self.all().get_mut(key)?.jobs.pop_first()
    }

    fn took(&self, key: &str, time: Duration) {
        if let Some(line) = self.all().get_mut(key) {
            line.took = time;
        }
    }
}

/// Removes expired slots and idle buckets (a periodic task of the leader).
pub async fn purge_expired(st: &AppState) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM quota_slots WHERE expires_at < now()").execute(&st.db).await?;
    sqlx::query("DELETE FROM rate_buckets WHERE updated_at < now() - interval '1 hour'").execute(&st.db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Few who wait come back at once, many one behind the other: the sooner, the quicker the messages are that they wait for.
    #[test]
    fn who_waits_for_a_place_has_a_turn() {
        use std::time::Duration;
        let lines = super::Lines::default();
        let ms = |key, places| lines.turn(key, places).as_millis();
        lines.took("send:C5", Duration::from_millis(1));
        lines.join("send:C5", 1);
        assert!(lines.all().is_empty(), "nobody waits there");
        let turns: Vec<_> = (0..1600).map(|_| ms("send:C5", 16)).collect();
        assert!((249..=250).contains(&turns[0]) && turns.is_sorted(), "{turns:?}");
        assert!((24_000..=25_250).contains(&turns[1599]), "64 a second: {}", turns[1599]);
        // A slow one is asked less often; but nobody sleeps for more than a minute.
        lines.took("send:C5", Duration::from_secs(16));
        let next = ms("send:C5", 16);
        assert!((24_200..=25_500).contains(&next), "four a second: {next}");
        assert_eq!((0..1000).map(|_| ms("send:C5", 16)).max(), Some(60_000));
        assert!((249..=250).contains(&ms("send:OTHER", 16)), "a line of its own");
        lines.took("send:OTHER", Duration::from_millis(64));
        assert!((0..1000).map(|_| ms("send:OTHER", 16)).max().unwrap() <= 1250, "a thousand a second");
        assert!(ms("send:C5", u32::MAX) > 24_000);
        for job in [12, 7, 9, 7] {
            lines.join("send:C5", job);
        }
        let next = || lines.next("send:C5");
        assert_eq!([next(), next(), next(), next()], [Some(7), Some(9), Some(12), None], "the oldest first");
    }

    #[test]
    fn local_windows() {
        let l = super::LocalLimiter::default();
        assert!((0..3).all(|_| l.allow("k", 3, 120)));
        assert!(!l.allow("k", 3, 121));
        assert!(l.allow("other", 3, 121));
        assert!(l.allow("k", 3, 180), "new minute");
        assert_eq!(l.len(180), 1, "only this minute's keys are kept");
        assert!(!l.exhausted("k", 3, 180) && !l.exhausted("unknown", 3, 180));
        assert!(l.allow("k", 3, 181) && l.allow("k", 3, 182));
        assert!(l.exhausted("k", 3, 183));
        assert_eq!(l.len(183), 1, "asking counts nothing");
    }
}
