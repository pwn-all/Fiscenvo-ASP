//! Our own HTTP/1.1 listener loop, so slow clients are cut off here and not only at a TLS terminator in front:
//!
//! * the request head (and the wait for the next request on a kept-alive connection) must arrive within
//!   `HEADER_READ_TIMEOUT_SECS` (slowloris);
//! * a request body must keep arriving at `BODY_MIN_RATE` bytes a second — and, once it has delivered much of a
//!   large body fast, at least half its own pace so far — never more than `HEADER_READ_TIMEOUT_SECS` behind
//!   (slow POST, or a burst then silence or trickle; [`MinRate`]); the whole request still has
//!   `REQUEST_TIMEOUT_SECS` (`crate::limit`);
//! * a peer that takes none of our answer for `HEADER_READ_TIMEOUT_SECS`, or keeps us waiting longer than what it
//!   has taken at `BODY_MIN_RATE` bytes a second earns back, never more than `HEADER_READ_TIMEOUT_SECS` ahead, is
//!   cut off ([`WriteStall`]), so a client that stops reading, or reads a few bytes now and then (after a fast
//!   start too), holds no answer, request slot or export for long; each request starts its answer afresh;
//! * at most `MAX_CONNECTIONS` open connections per listener and `MAX_CONNECTIONS_PER_IP` from one address
//!   (more are closed at once, before anything is read);
//! * request heads of at most 64 KiB.
//!
//! Request bodies held in memory at once are bounded per listener ([`reserve_body`], `crate::limit`).
//!
//! HTTP/2 is not offered: AS4 and SMP are HTTP/1.1, and a TLS terminator speaks HTTP/1.1 to us.

use std::collections::HashMap;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use tokio::time::{Instant, Sleep};

use crate::metrics::{Metrics, inc};

/// Per-listener connection limits (`config::Cluster`).
#[derive(Clone, Debug)]
pub struct Limits {
    pub header_read_timeout: Duration,
    pub max_connections: usize,
    pub max_connections_per_ip: usize,
    /// Bytes a second a request body must average after the grace period (0: no minimum).
    pub body_min_rate: u64,
}

/// Open connections per peer address; a guard gives its slot back when the connection ends.
#[derive(Default)]
struct PerIp(Mutex<HashMap<IpAddr, usize>>);

struct IpSlot(Arc<PerIp>, IpAddr);

impl PerIp {
    fn take(self: &Arc<Self>, ip: IpAddr, max: usize) -> Option<IpSlot> {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(ip).or_default();
        if *n >= max {
            return None;
        }
        *n += 1;
        Some(IpSlot(self.clone(), ip))
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut m = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

/// Serves `app` on `l` until `stop` turns true; then stops accepting and lets open connections finish their
/// requests (the caller bounds how long).
pub async fn serve(
    l: tokio::net::TcpListener,
    app: Router,
    limits: Limits,
    metrics: Arc<Metrics>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new()).header_read_timeout(limits.header_read_timeout).max_buf_size(64 * 1024);
    let builder = Arc::new(builder.http1_only());
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let open = Arc::new(tokio::sync::Semaphore::new(limits.max_connections));
    let per_ip = Arc::new(PerIp::default());
    let app = app.layer(axum::middleware::from_fn_with_state((limits.clone(), metrics.clone()), min_rate));
    loop {
        let (sock, peer) = tokio::select! {
            _ = async { let _ = stop.wait_for(|s| *s).await; } => break,
            r = l.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    // Out of file descriptors and the like: wait instead of spinning.
                    tracing::warn!(error = %e, "accept");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let Ok(slot) = open.clone().try_acquire_owned() else {
            inc(&metrics.connections_refused);
            continue; // dropped: closed before anything is read
        };
        let Some(ip_slot) = per_ip.take(peer.ip(), limits.max_connections_per_ip) else {
            inc(&metrics.connections_refused);
            continue;
        };
        let _ = sock.set_nodelay(true);
        let fresh = Arc::new(AtomicBool::new(false));
        let io =
            WriteStall::new(sock, limits.header_read_timeout, limits.body_min_rate, fresh.clone(), metrics.clone());
        let routes = hyper_util::service::TowerToHyperService::new(app.clone());
        let service = hyper::service::service_fn(move |req| {
            fresh.store(true, Ordering::Relaxed);
            hyper::service::Service::call(&routes, req)
        });
        let conn = builder.serve_connection_with_upgrades(TokioIo::new(io), service).into_owned();
        let conn = graceful.watch(conn);
        let metrics = metrics.clone();
        tokio::spawn(async move {
            if let Err(e) = conn.await
                && e.downcast_ref::<hyper::Error>().is_some_and(hyper::Error::is_timeout)
            {
                inc(&metrics.slow_clients_cut);
            }
            drop((slot, ip_slot));
        });
    }
    drop(l);
    graceful.shutdown().await;
    Ok(())
}

/// Wraps every request body in [`MinRate`].
async fn min_rate(
    axum::extract::State((limits, metrics)): axum::extract::State<(Limits, Arc<Metrics>)>,
    req: Request,
    next: Next,
) -> Response {
    if limits.body_min_rate == 0 {
        return next.run(req).await;
    }
    let (parts, body) = req.into_parts();
    let body = Body::new(MinRate::new(body, limits.body_min_rate, limits.header_read_timeout, metrics));
    next.run(Request::from_parts(parts, body)).await
}

/// A connection whose writes may not stall. Each answer starts with `stall` of credit: every wait on the peer
/// uses it up, every byte the peer takes earns `1 / rate` s back, never more than `stall` in all (a fast start
/// buys no long trickle after it), and a write still waiting when the credit is gone fails (the connection
/// closes). Without a `rate`, a write fails once the peer has taken nothing for `stall`. Only waits count: an idle
/// kept-alive connection owes nothing, and each request on it starts its answer with full credit (a proxy's pooled
/// connection does not carry one answer's waits into the next).
struct WriteStall<T> {
    io: T,
    stall: Duration,
    rate: u64,
    timer: Pin<Box<Sleep>>,
    /// Since when the current write has been waiting on the peer.
    waiting: Option<Instant>,
    /// How much longer the peer may keep us waiting.
    credit: Duration,
    /// Set when a request arrives on the connection ([`serve`]).
    fresh: Arc<AtomicBool>,
    metrics: Arc<Metrics>,
}

impl<T> WriteStall<T> {
    fn new(io: T, stall: Duration, rate: u64, fresh: Arc<AtomicBool>, metrics: Arc<Metrics>) -> WriteStall<T> {
        let timer = Box::pin(tokio::time::sleep(stall));
        WriteStall { io, stall, rate, timer, waiting: None, credit: stall, fresh, metrics }
    }

    /// Passes a write's outcome on (`n`: the bytes it wrote); a write still pending past the deadline fails.
    fn watch<R>(
        &mut self,
        r: Poll<std::io::Result<R>>,
        n: fn(&R) -> usize,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<R>> {
        let now = Instant::now();
        if self.fresh.swap(false, Ordering::Relaxed) {
            self.credit = self.stall;
        }
        if let Poll::Ready(res) = &r {
            if let Some(since) = self.waiting.take() {
                self.credit = self.credit.saturating_sub(now.saturating_duration_since(since));
            }
            self.credit = if self.rate == 0 {
                self.stall
            } else {
                let earned = Duration::from_secs_f64(res.as_ref().map_or(0, n) as f64 / self.rate as f64);
                (self.credit + earned).min(self.stall)
            };
            return r;
        }
        let deadline = *self.waiting.get_or_insert(now) + self.credit;
        self.timer.as_mut().reset(deadline);
        if now >= deadline || self.timer.as_mut().poll(cx).is_ready() {
            inc(&self.metrics.slow_clients_cut);
            return Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the peer reads too slowly")));
        }
        Poll::Pending
    }
}

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WriteStall<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for WriteStall<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write(cx, buf);
        this.watch(r, |n| *n, cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        this.watch(r, |n| *n, cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_flush(cx);
        this.watch(r, |_| 0, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// What a request has reserved of its listener's body budget ([`reserve_body`]); given back when dropped.
#[derive(Default)]
pub struct Reserved {
    held: Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
    exceeded: std::sync::atomic::AtomicBool,
    too_slow: std::sync::atomic::AtomicBool,
}

impl Reserved {
    /// The body found the budget used up (its read failed).
    pub fn exceeded(&self) -> bool {
        self.exceeded.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The body arrived too slowly ([`MinRate`]; its read failed): the line's fault, not the request's.
    pub fn too_slow(&self) -> bool {
        self.too_slow.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Wraps a request body so that every chunk read reserves its size from `budget` (bytes); a chunk that does
/// not fit fails the body. The reservation lasts as long as the returned [`Reserved`].
pub fn reserve_body(req: Request, budget: Arc<tokio::sync::Semaphore>) -> (Request, Arc<Reserved>) {
    let reserved = Arc::new(Reserved::default());
    let (parts, body) = req.into_parts();
    let body = Body::new(Budgeted { inner: body, budget, reserved: reserved.clone() });
    (Request::from_parts(parts, body), reserved)
}

#[derive(Debug, thiserror::Error)]
#[error("too much request data at once")]
pub struct BudgetFull;

struct Budgeted {
    inner: Body,
    budget: Arc<tokio::sync::Semaphore>,
    reserved: Arc<Reserved>,
}

impl HttpBody for Budgeted {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        let frame = match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => frame,
            Poll::Ready(Some(Err(e))) => {
                let mut causes = std::iter::successors(Some(&e as &(dyn std::error::Error + 'static)), |e| e.source());
                if causes.any(|e| e.is::<TooSlow>()) {
                    this.reserved.too_slow.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                return Poll::Ready(Some(Err(e)));
            }
            other => return other,
        };
        let n = frame.data_ref().map_or(0, Bytes::len);
        if n > 0 {
            let got = u32::try_from(n).ok().and_then(|n| this.budget.clone().try_acquire_many_owned(n).ok());
            let Some(got) = got else {
                this.reserved.exceeded.store(true, std::sync::atomic::Ordering::Relaxed);
                return Poll::Ready(Some(Err(axum::Error::new(BudgetFull))));
            };
            let mut held = this.reserved.held.lock().unwrap_or_else(|e| e.into_inner());
            match held.as_mut() {
                Some(all) => all.merge(got),
                None => *held = Some(got),
            }
        }
        Poll::Ready(Some(Ok(frame)))
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// The largest piece of an answer handed to the connection at once.
pub const ANSWER_PIECE: usize = 64 * 1024;

/// Bytes of answers in memory at once: bounded for the whole listener (`total`) and per account (`per_owner`, so
/// one account's slow readers never starve another's). Unowned answers count only against `total`. One that is
/// larger than `total` (the evidence of a document with several large reports) would never fit: it goes out beside
/// the others, one such at a time.
pub struct AnswerBudget {
    total: usize,
    per_owner: usize,
    state: Mutex<AnswerState>,
}

#[derive(Default)]
struct AnswerState {
    used: usize,
    /// One that is larger than all of it is on its way.
    over: bool,
    by_owner: HashMap<Arc<str>, usize>,
}

/// Room reserved from an [`AnswerBudget`]; given back when dropped.
pub struct AnswerRoom {
    budget: Arc<AnswerBudget>,
    owner: Option<Arc<str>>,
    bytes: usize,
}

impl AnswerBudget {
    pub fn new(total: usize, per_owner: usize) -> Arc<AnswerBudget> {
        Arc::new(AnswerBudget { total, per_owner, state: Default::default() })
    }

    pub fn try_take(self: &Arc<Self>, owner: Option<Arc<str>>, bytes: usize) -> Option<AnswerRoom> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let over = bytes > self.total;
        let fits = if over { !s.over } else { s.used + bytes <= self.total };
        if !fits {
            return None;
        }
        if let Some(owner) = &owner {
            let held = s.by_owner.get(owner).copied().unwrap_or(0);
            // An owner holding nothing may take one answer of any size (so a previously stored document or large
            // validation response is never permanently 503'd on an idle listener). Once an owner holds bytes,
            // further answers stay within its per-owner share so one account's slow readers cannot starve others.
            if held > 0 && held.checked_add(bytes).is_none_or(|u| u > self.per_owner) {
                return None;
            }
            *s.by_owner.entry(owner.clone()).or_default() += bytes;
        }
        match over {
            true => s.over = true,
            false => s.used += bytes,
        }
        Some(AnswerRoom { budget: self.clone(), owner, bytes })
    }
}

impl Drop for AnswerRoom {
    fn drop(&mut self) {
        let mut s = self.budget.state.lock().unwrap_or_else(|e| e.into_inner());
        match self.bytes > self.budget.total {
            true => s.over = false,
            false => s.used -= self.bytes,
        }
        if let Some(owner) = &self.owner
            && let Some(held) = s.by_owner.get_mut(owner)
        {
            *held -= self.bytes;
            if *held == 0 {
                s.by_owner.remove(owner);
            }
        }
    }
}

/// A body that keeps `held` until it has been sent or dropped. It is handed over in pieces of at most
/// [`ANSWER_PIECE`] bytes: the connection takes the next piece only once its buffer has room, so `held` lasts
/// until all but the last pieces have reached the peer (a body given whole would be dropped, and `held` with
/// it, as soon as the connection had queued it). The pieces are copies, so once `held` is given back the
/// answer's own memory is gone too; what the connection still holds is at most two pieces.
pub fn holding<T: Send + Sync + Unpin + 'static>(body: Body, held: T) -> Body {
    Body::new(Holding { inner: body, rest: Bytes::new(), _held: held })
}

struct Holding<T> {
    inner: Body,
    /// What is left of the last data frame.
    rest: Bytes,
    _held: T,
}

impl<T: Unpin> HttpBody for Holding<T> {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        if this.rest.is_empty() {
            match Pin::new(&mut this.inner).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => this.rest = data,
                    Err(trailers) => return Poll::Ready(Some(Ok(trailers))),
                },
                other => return other,
            }
        }
        // A copy, not a slice: the connection still holds the last pieces after this body (and `held`) is gone,
        // and a slice would keep the whole answer's memory alive with them.
        let piece = Bytes::copy_from_slice(&this.rest.split_to(this.rest.len().min(ANSWER_PIECE)));
        Poll::Ready(Some(Ok(http_body::Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        let (inner, rest) = (self.inner.size_hint(), self.rest.len() as u64);
        let mut hint = http_body::SizeHint::new();
        hint.set_lower(inner.lower() + rest);
        if let Some(upper) = inner.upper() {
            hint.set_upper(upper + rest);
        }
        hint
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the request body arrives too slowly")]
pub struct TooSlow;

/// A request body that must keep arriving at `rate` bytes a second — and, once it has delivered much of a large
/// body fast, at least half its own average pace so far (over at least `grace`), so a burst followed by a trickle
/// at `BODY_MIN_RATE` cannot sit on the listener's body budget until `REQUEST_TIMEOUT_SECS`. The first bytes must
/// arrive within `grace`, and each chunk buys `bytes / required_rate` seconds more, never more than `grace`
/// beyond now. The clock starts on the first read, so authentication before the handler reads the body never
/// spends its grace. It fails once it is due, also while nothing arrives at all (a timer wakes it).
pub struct MinRate {
    inner: Body,
    started: Option<Instant>,
    due: Option<Instant>,
    received: u64,
    rate: u64,
    grace: Duration,
    timer: Pin<Box<Sleep>>,
    metrics: Arc<Metrics>,
}

impl MinRate {
    pub fn new(inner: Body, rate: u64, grace: Duration, metrics: Arc<Metrics>) -> MinRate {
        MinRate {
            inner,
            started: None,
            due: None,
            received: 0,
            rate,
            grace,
            timer: Box::pin(tokio::time::sleep(Duration::ZERO)),
            metrics,
        }
    }
}

impl HttpBody for MinRate {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        let now = Instant::now();
        let started = *this.started.get_or_insert(now);
        let due = *this.due.get_or_insert(now + this.grace);
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(d) = frame.data_ref() {
                    let now = Instant::now();
                    this.received = this.received.saturating_add(d.len() as u64);
                    let span = now.saturating_duration_since(started).max(this.grace).as_secs_f64();
                    // Cap the adaptive requirement at 32x the base rate (256 KiB/s at default BODY_MIN_RATE):
                    // burst-then-trickle attackers at BODY_MIN_RATE are still cut near `grace`, while fast-starting
                    // legitimate uploads that later hit congestion well above BODY_MIN_RATE finish cleanly.
                    const MAX_ADAPTIVE_MULTIPLIER: f64 = 32.0;
                    let max_adaptive = (this.rate as f64) * MAX_ADAPTIVE_MULTIPLIER;
                    let required = (this.rate as f64).max((this.received as f64 / (2.0 * span)).min(max_adaptive));
                    let bought = Duration::from_secs_f64(d.len() as f64 / required);
                    this.due = Some((due + bought).min(now + this.grace));
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Pending => {
                if Instant::now() >= due {
                    inc(&this.metrics.slow_clients_cut);
                    return Poll::Ready(Some(Err(axum::Error::new(TooSlow))));
                }
                this.timer.as_mut().reset(due);
                if this.timer.as_mut().poll(cx).is_ready() {
                    inc(&this.metrics.slow_clients_cut);
                    return Poll::Ready(Some(Err(axum::Error::new(TooSlow))));
                }
                Poll::Pending
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::Body;
    use futures_util::StreamExt;

    use super::MinRate;

    #[tokio::test(start_paused = true)]
    async fn a_body_that_stalls_fails_once_it_falls_behind() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let inner = Body::from_stream(tokio_stream_from(rx));
        let body = MinRate::new(inner, 100, Duration::from_secs(10), Arc::default());
        let mut s = Body::new(body).into_data_stream();
        tx.send(Ok(vec![0; 500])).await.unwrap();
        assert_eq!(s.next().await.unwrap().unwrap().len(), 500);
        // 500 bytes at 100 B/s would cover 5 s, but nothing buys more than the 10 s grace from now: nothing more
        // arrives, so it fails at 10 s.
        let started = tokio::time::Instant::now();
        assert!(s.next().await.unwrap().is_err());
        assert_eq!(started.elapsed().as_secs(), 10);
        drop(tx);
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_then_a_trickle_fails_a_grace_period_after_the_burst() {
        // 32 KiB at once, then a byte every 9 s (a stall check alone never fires): at 100 B/s the burst would have
        // bought 330 s of silence on average; it buys the 10 s grace, and the trickle far less than it uses.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let body = MinRate::new(Body::from_stream(tokio_stream_from(rx)), 100, Duration::from_secs(10), Arc::default());
        let mut s = Body::new(body).into_data_stream();
        tx.send(Ok(vec![0; 32 * 1024])).await.unwrap();
        assert!(s.next().await.unwrap().is_ok());
        let started = tokio::time::Instant::now();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(9)).await;
                if tx.send(Ok(vec![0])).await.is_err() {
                    break;
                }
            }
        });
        while let Some(chunk) = s.next().await {
            if chunk.is_err() {
                break;
            }
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_then_a_trickle_at_the_minimum_rate_is_still_cut_off() {
        // 32 MiB at once, then 8 192 B/s (right at BODY_MIN_RATE): a fixed floor alone lets the body hold 32 MiB
        // of the listener's budget until REQUEST_TIMEOUT_SECS. Keeping up with half its own pace cuts it about a
        // grace period after the burst.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let body =
            MinRate::new(Body::from_stream(tokio_stream_from(rx)), 8192, Duration::from_secs(10), Arc::default());
        let mut s = Body::new(body).into_data_stream();
        tx.send(Ok(vec![0; 32 << 20])).await.unwrap();
        assert!(s.next().await.unwrap().is_ok());
        let started = tokio::time::Instant::now();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if tx.send(Ok(vec![0; 8192])).await.is_err() {
                    break;
                }
            }
        });
        let mut failed = false;
        while let Some(chunk) = s.next().await {
            if chunk.is_err() {
                failed = true;
                break;
            }
            if started.elapsed() >= Duration::from_secs(60) {
                break;
            }
        }
        assert!(failed && started.elapsed() < Duration::from_secs(20), "failed={failed} after {:?}", started.elapsed());
        // A steady large upload, even one that slows to half its starting speed, still finishes.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let body =
            MinRate::new(Body::from_stream(tokio_stream_from(rx)), 8192, Duration::from_secs(10), Arc::default());
        let mut s = Body::new(body).into_data_stream();
        tokio::spawn(async move {
            // 10 MiB over 10 s (1 MiB/s), then 10 MiB over 20 s (512 KiB/s).
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(Ok(vec![0; 1 << 20])).await.unwrap();
            }
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(Ok(vec![0; 512 << 10])).await.unwrap();
            }
        });
        let mut n = 0;
        while let Some(c) = s.next().await {
            n += c.unwrap().len();
        }
        assert_eq!(n, 20 << 20);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_start_that_slows_to_well_above_minimum_rate_succeeds() {
        // 20 MiB at 2 MiB/s (10 s), then 20 MiB at 350 KiB/s (~58 s, 43x BODY_MIN_RATE): the adaptive floor is
        // capped so legitimate congestion never disconnects a fast-starting upload.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let body =
            MinRate::new(Body::from_stream(tokio_stream_from(rx)), 8192, Duration::from_secs(10), Arc::default());
        let mut s = Body::new(body).into_data_stream();
        tokio::spawn(async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(Ok(vec![0; 2 << 20])).await.unwrap();
            }
            for _ in 0..58 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if tx.send(Ok(vec![0; 350 << 10])).await.is_err() {
                    break;
                }
            }
        });
        let mut n = 0;
        while let Some(c) = s.next().await {
            n += c.expect("fast start slowing to 350 KiB/s must not be cut off").len();
        }
        assert_eq!(n, (20 << 20) + 58 * (350 << 10));
    }

    #[tokio::test(start_paused = true)]
    async fn min_rate_starts_when_the_body_is_first_read() {
        // Authentication runs before a handler reads the body: a slow database check before the first read must
        // not spend the body's grace period.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let body = MinRate::new(Body::from_stream(tokio_stream_from(rx)), 100, Duration::from_secs(10), Arc::default());
        tokio::time::sleep(Duration::from_secs(15)).await;
        let mut s = Body::new(body).into_data_stream();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            tx.send(Ok(vec![0; 500])).await.unwrap();
        });
        assert_eq!(s.next().await.unwrap().unwrap().len(), 500);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_at_the_rate_is_read_to_the_end() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
        let body = MinRate::new(Body::from_stream(tokio_stream_from(rx)), 100, Duration::from_secs(1), Arc::default());
        let mut s = Body::new(body).into_data_stream();
        tokio::spawn(async move {
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_millis(900)).await;
                tx.send(Ok(vec![0; 100])).await.unwrap();
            }
        });
        let mut n = 0;
        while let Some(c) = s.next().await {
            n += c.unwrap().len();
        }
        assert_eq!(n, 3000);
    }

    /// Writes 100 000 bytes through a 1 KiB pipe to a peer that takes 50 bytes every `every`; when the write ended
    /// and whether it failed. The peer must average 100 B/s after a 10 s grace.
    async fn write_to_a_peer_taking_50_bytes(every: Duration) -> (Duration, bool) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (ours, mut peer) = tokio::io::duplex(1024);
        let mut w = super::WriteStall::new(ours, Duration::from_secs(10), 100, Arc::default(), Arc::default());
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 50];
            loop {
                tokio::time::sleep(every).await;
                if peer.read_exact(&mut buf).await.is_err() {
                    break;
                }
            }
        });
        let started = tokio::time::Instant::now();
        let failed = w.write_all(&[0; 100_000]).await.is_err();
        reader.abort();
        (started.elapsed(), failed)
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_taking_the_answer_below_the_rate_is_cut_off_though_it_never_stalls() {
        // 50 B/s, something every second: each second waited costs 1 s of the 10 s credit and earns 0.5 s back
        // (the 1 024 bytes that went into the pipe at once earn nothing beyond the 10 s): cut after about 20 s,
        // not 2 000 s.
        let (after, failed) = write_to_a_peer_taking_50_bytes(Duration::from_secs(1)).await;
        assert!(failed && (15..25).contains(&after.as_secs()), "{after:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_start_buys_a_trickle_no_more_than_the_stall_time() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // The peer takes half of a 100 000-byte answer at once, then a byte every 9 s (so no single wait reaches
        // the 10 s). At 100 B/s the fast half earned 500 s; the credit holds 10 s at most, so the trickle is cut
        // about 10 s after the fast start, not 500 s.
        let (ours, mut peer) = tokio::io::duplex(1024);
        let mut w = super::WriteStall::new(ours, Duration::from_secs(10), 100, Arc::default(), Arc::default());
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 1000];
            let mut taken = 0;
            while taken < 50_000 {
                taken += peer.read(&mut buf).await.unwrap();
            }
            loop {
                tokio::time::sleep(Duration::from_secs(9)).await;
                if peer.read_exact(&mut buf[..1]).await.is_err() {
                    break;
                }
            }
        });
        let started = tokio::time::Instant::now();
        assert!(w.write_all(&[0; 100_000]).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
        reader.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn each_answer_on_a_kept_alive_connection_starts_with_full_credit() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A proxy's pooled connection: three answers, each taken only after 9 s (its own client is slow to start),
        // then at once. Each wait is within the 10 s; together they are not, and must not count together.
        let (ours, mut peer) = tokio::io::duplex(1024);
        let fresh = Arc::new(AtomicBool::new(false));
        let mut w = super::WriteStall::new(ours, Duration::from_secs(10), 8192, fresh.clone(), Arc::default());
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_secs(9)).await;
                peer.read_exact(&mut buf).await.unwrap();
            }
        });
        for n in 0..3 {
            fresh.store(true, Ordering::Relaxed); // the next request arrived (`serve`)
            w.write_all(&[0; 2048]).await.unwrap_or_else(|e| panic!("answer {n}: {e}"));
        }
        reader.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_taking_the_answer_at_the_rate_gets_all_of_it() {
        let (after, failed) = write_to_a_peer_taking_50_bytes(Duration::from_millis(250)).await;
        assert!(!failed && after.as_secs() >= 450, "{after:?}");
    }

    #[tokio::test]
    async fn an_answers_memory_is_freed_before_what_it_holds_is_given_back() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use axum::body::Bytes;
        use http_body_util::BodyExt;
        // An answer whose memory tells when it is freed.
        struct Owned(Vec<u8>, Arc<AtomicBool>);
        impl AsRef<[u8]> for Owned {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        impl Drop for Owned {
            fn drop(&mut self) {
                self.1.store(true, Ordering::SeqCst);
            }
        }
        let freed = Arc::new(AtomicBool::new(false));
        let size = 3 * super::ANSWER_PIECE + 10;
        let budget = Arc::new(tokio::sync::Semaphore::new(size));
        let room = budget.clone().try_acquire_many_owned(size as u32).unwrap();
        let mut body = super::holding(Body::from(Bytes::from_owner(Owned(vec![7; size], freed.clone()))), room);
        // The connection keeps the pieces it has not sent yet, and drops the body once it has the last one.
        let mut queued = Vec::new();
        while let Some(f) = body.frame().await {
            queued.push(f.unwrap().into_data().unwrap());
        }
        drop(body);
        assert_eq!(budget.available_permits(), size);
        assert!(freed.load(Ordering::SeqCst), "a piece still queued keeps the whole answer in memory");
        assert_eq!(queued.concat(), vec![7; size]);
    }

    #[test]
    fn answer_budget_caps_each_account_and_releases_on_drop() {
        let b = super::AnswerBudget::new(100, 50);
        let a: Arc<str> = Arc::from("client:a");
        let c: Arc<str> = Arc::from("client:b");
        let r1 = b.try_take(Some(a.clone()), 40).expect("within A's share");
        assert!(b.try_take(Some(a.clone()), 20).is_none(), "A past its 50-byte share");
        // B still has its own share while A holds 40.
        let r2 = b.try_take(Some(c.clone()), 40).expect("B has its own share");
        // Total is 80/100: unowned takes the last 20, nothing more.
        let r3 = b.try_take(None, 20).expect("unowned uses remaining total");
        assert!(b.try_take(None, 1).is_none(), "total full");
        drop(r1);
        assert!(!b.state.lock().unwrap().by_owner.contains_key(&a), "dropped owner removed");
        let _r4 = b.try_take(Some(a), 40).expect("A freed its room");
        drop((r2, r3));
    }

    #[test]
    fn answer_budget_allows_one_oversized_answer_for_idle_owner_while_bounding_concurrent_ones() {
        let b = super::AnswerBudget::new(100, 25);
        let a: Arc<str> = Arc::from("client:a");
        // An idle account holding 0 bytes may receive one answer up to total (e.g. a stored document larger
        // than per_owner).
        let big = b.try_take(Some(a.clone()), 80).expect("idle owner takes single answer up to total");
        // While holding bytes, the same account cannot take additional answers past its per-owner share.
        assert!(b.try_take(Some(a.clone()), 1).is_none(), "owner holding bytes cannot exceed per-owner share");
        drop(big);
        // Once released, it can take another large answer cleanly.
        let _big2 = b.try_take(Some(a), 80).expect("idle owner after release");
    }

    #[test]
    fn an_answer_larger_than_the_whole_budget_goes_out_beside_the_others_one_at_a_time() {
        let b = super::AnswerBudget::new(100, 25);
        let [a, c, d]: [Arc<str>; 3] = ["client:a", "client:b", "client:c"].map(Arc::from);
        let _others = b.try_take(Some(a.clone()), 90).unwrap();
        let huge = b.try_take(Some(c.clone()), 101).expect("it would never fit");
        assert!(b.try_take(Some(d.clone()), 500).is_none(), "one at a time");
        assert!(b.try_take(Some(c.clone()), 1).is_none(), "its account has more than its share already");
        let _small = b.try_take(Some(d.clone()), 10).expect("it takes nothing from the others");
        assert!(b.try_take(None, 1).is_none(), "full, as before");
        drop(huge);
        assert!(b.try_take(Some(d), 500).is_none(), "nor for an account that has something in hand");
        let _next = b.try_take(Some(c), 500).unwrap();
    }

    fn tokio_stream_from(
        mut rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>, std::io::Error>>,
    ) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> {
        futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
    }
}
