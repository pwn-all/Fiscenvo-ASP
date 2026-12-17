//! Our own HTTP/1.1 listener loop, so slow clients are cut off here and not only at a TLS terminator in front:
//!
//! * the request head (and the wait for the next request on a kept-alive connection) must arrive within
//!   `HEADER_READ_TIMEOUT_SECS` (slowloris);
//! * a request body must keep an average of `BODY_MIN_RATE` bytes a second once the first
//!   `HEADER_READ_TIMEOUT_SECS` have passed (slow POST; [`MinRate`]); the whole request still has
//!   `REQUEST_TIMEOUT_SECS` (`crate::limit`);
//! * a peer that takes none of our answer for `HEADER_READ_TIMEOUT_SECS` is cut off ([`WriteStall`]), so a
//!   client that stops reading holds no buffered answer, request slot or export;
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
        let io = WriteStall::new(sock, limits.header_read_timeout, metrics.clone());
        let service = hyper_util::service::TowerToHyperService::new(app.clone());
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

/// A connection whose writes may not stall: once the peer has taken none of what we write for `stall`, the
/// write fails and the connection closes. (A slowly reading peer that still takes something is bounded by the
/// callers: an export enforces a minimum read rate.)
struct WriteStall {
    io: tokio::net::TcpStream,
    stall: Duration,
    timer: Pin<Box<Sleep>>,
    armed: bool,
    metrics: Arc<Metrics>,
}

impl WriteStall {
    fn new(io: tokio::net::TcpStream, stall: Duration, metrics: Arc<Metrics>) -> WriteStall {
        WriteStall { io, stall, timer: Box::pin(tokio::time::sleep(stall)), armed: false, metrics }
    }

    /// Passes a write's outcome on; a write still pending once the peer has stalled for `stall` fails.
    fn watch<T>(&mut self, r: Poll<std::io::Result<T>>, cx: &mut Context<'_>) -> Poll<std::io::Result<T>> {
        if r.is_ready() {
            self.armed = false;
            return r;
        }
        if !self.armed {
            self.timer.as_mut().reset(Instant::now() + self.stall);
            self.armed = true;
        }
        if self.timer.as_mut().poll(cx).is_ready() {
            inc(&self.metrics.slow_clients_cut);
            return Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the peer stopped reading")));
        }
        Poll::Pending
    }
}

impl tokio::io::AsyncRead for WriteStall {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for WriteStall {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write(cx, buf);
        this.watch(r, cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        this.watch(r, cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_flush(cx);
        this.watch(r, cx)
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
}

impl Reserved {
    /// The body found the budget used up (its read failed).
    pub fn exceeded(&self) -> bool {
        self.exceeded.load(std::sync::atomic::Ordering::Relaxed)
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

/// A body that keeps `held` until it has been sent or dropped.
pub fn holding<T: Send + Sync + Unpin + 'static>(body: Body, held: T) -> Body {
    Body::new(Holding { inner: body, _held: held })
}

struct Holding<T> {
    inner: Body,
    _held: T,
}

impl<T: Unpin> HttpBody for Holding<T> {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the request body arrives too slowly")]
pub struct TooSlow;

/// A request body that fails once it falls behind `rate` bytes a second on average after `grace`, also while
/// nothing arrives at all (a timer wakes it).
pub struct MinRate {
    inner: Body,
    start: Instant,
    read: u64,
    rate: u64,
    grace: Duration,
    timer: Pin<Box<Sleep>>,
    metrics: Arc<Metrics>,
}

impl MinRate {
    pub fn new(inner: Body, rate: u64, grace: Duration, metrics: Arc<Metrics>) -> MinRate {
        let start = Instant::now();
        MinRate {
            inner,
            start,
            read: 0,
            rate,
            grace,
            timer: Box::pin(tokio::time::sleep_until(start + grace)),
            metrics,
        }
    }

    /// When what was read so far stops being enough.
    fn due(&self) -> Instant {
        self.start + self.grace + Duration::from_secs_f64(self.read as f64 / self.rate as f64)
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
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(d) = frame.data_ref() {
                    this.read += d.len() as u64;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Pending => {
                let due = this.due();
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
        // 500 bytes at 100 B/s cover 5 s after the 10 s grace: nothing more arrives, so it fails at 15 s.
        let started = tokio::time::Instant::now();
        assert!(s.next().await.unwrap().is_err());
        assert_eq!(started.elapsed().as_secs(), 15);
        drop(tx);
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

    fn tokio_stream_from(
        mut rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>, std::io::Error>>,
    ) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> {
        futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
    }
}
