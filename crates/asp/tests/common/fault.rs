//! A TCP fault proxy, in process (what toxiproxy does): it sits between the service and one dependency
//! (PostgreSQL, the object store, a receiving access point, an SMP, an OCSP responder, corner 5, a webhook
//! receiver) and the test switches faults on and off while traffic flows. With several upstreams it is also
//! a load balancer: each new connection goes to the next upstream that accepts (a node that died is skipped).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug, PartialEq)]
pub enum Fault {
    /// Forward everything.
    None,
    /// The dependency is down: every connection is reset at once (open ones too, see [`Proxy::cut`]).
    Down,
    /// A partition or a hung server: connections are accepted, nothing more arrives in either direction.
    Hang,
    /// Every chunk is delayed this long (a slow network or a slow server).
    Latency(Duration),
    /// The request goes through; only the first n bytes of the answer come back, then the connection closes.
    Truncate(usize),
    /// Every request gets this answer and the connection closes (an error page, an HTTP 5xx).
    Respond(Vec<u8>),
    /// PostgreSQL: on a connection that sent these bytes (a statement's text, sent when a fresh connection first
    /// prepares it), the next `COMMIT` reaches the server and commits, but its answer is lost and the connection
    /// dies (a network cut, a proxy or server restart at that moment). Once, then the fault is `None`.
    LoseCommitAfter(Vec<u8>),
    /// From the first chunk with these bytes on, that connection's requests wait until the fault changes, then go
    /// on (a stalled process, or packets delivered late after a partition heals).
    StallAt(Vec<u8>),
}

pub struct Proxy {
    pub addr: SocketAddr,
    fault: Arc<Mutex<Fault>>,
    conns: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    pub upstreams: Arc<Mutex<Vec<SocketAddr>>>,
    /// Connections accepted so far.
    pub accepted: Arc<AtomicUsize>,
    /// A request waits at the current [`Fault::StallAt`].
    stalled: Arc<AtomicBool>,
}

/// An HTTP answer with this status line and body, as a dependency or a proxy in front of it would send.
pub fn http(status: &str, content_type: &str, body: &str) -> Fault {
    Fault::Respond(
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

impl Proxy {
    pub async fn start(upstreams: Vec<SocketAddr>) -> Proxy {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = Proxy {
            addr: l.local_addr().unwrap(),
            fault: Arc::new(Mutex::new(Fault::None)),
            conns: Default::default(),
            upstreams: Arc::new(Mutex::new(upstreams)),
            accepted: Default::default(),
            stalled: Default::default(),
        };
        let (fault, conns, ups, accepted) = (p.fault.clone(), p.conns.clone(), p.upstreams.clone(), p.accepted.clone());
        let stalled = p.stalled.clone();
        tokio::spawn(async move {
            let next = AtomicUsize::new(0);
            while let Ok((client, _)) = l.accept().await {
                accepted.fetch_add(1, Ordering::Relaxed);
                let _ = client.set_nodelay(true);
                let ups: Vec<SocketAddr> = ups.lock().unwrap().clone();
                let start = next.fetch_add(1, Ordering::Relaxed);
                let (fault, stalled) = (fault.clone(), stalled.clone());
                let task = tokio::spawn(async move { connection(client, ups, start, fault, stalled).await });
                let mut c = conns.lock().unwrap();
                c.retain(|h| !h.is_finished());
                c.push(task.abort_handle());
            }
        });
        p
    }

    /// For one upstream given as a URL (`http://host:port/...`) or `host:port`.
    pub async fn to(url: &str) -> Proxy {
        Proxy::start(vec![addr_of(url)]).await
    }

    pub fn fault(&self) -> Fault {
        current(&self.fault)
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// `url` with its host and port replaced by the proxy's.
    pub fn front(&self, url: &str) -> String {
        let up = addr_of(url).to_string();
        url.replacen(&up, &self.addr.to_string(), 1)
    }

    /// Switches the fault. Faults that change what the dependency answers (down, an error answer, half answers)
    /// also drop the open connections, as a dependency restarting into that state does (pooled keep-alive
    /// connections would otherwise go on working); a hang or latency affects open connections in place.
    pub fn set(&self, f: Fault) {
        let restart = matches!(f, Fault::Down | Fault::Respond(_) | Fault::Truncate(_));
        let mut fault = self.fault.lock().unwrap();
        self.stalled.store(false, Ordering::Relaxed);
        *fault = f;
        drop(fault);
        if restart {
            self.cut();
        }
    }

    /// Waits until a request has reached the [`Fault::StallAt`] that is set, however busy the machine is.
    pub async fn stalled(&self) {
        for _ in 0..1500 {
            if self.stalled.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("nothing reached {:?}", self.fault());
    }

    /// Drops every open connection (a restart: the other side sees the connection die).
    pub fn cut(&self) {
        for h in self.conns.lock().unwrap().drain(..) {
            h.abort();
        }
    }
}

pub fn addr_of(url: &str) -> SocketAddr {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let hostport = rest.split('/').next().unwrap();
    let hostport = if hostport.starts_with("localhost:") {
        hostport.replacen("localhost", "127.0.0.1", 1)
    } else {
        hostport.into()
    };
    hostport.parse().unwrap_or_else(|_| panic!("not host:port: {hostport}"))
}

/// A reset (RST), not an orderly close. Zero linger does not block: the kernel drops the socket at once.
#[allow(deprecated)]
fn reset(s: &TcpStream) {
    let _ = s.set_linger(Some(Duration::ZERO));
}

fn current(f: &Mutex<Fault>) -> Fault {
    f.lock().unwrap().clone()
}

async fn connection(
    mut client: TcpStream,
    ups: Vec<SocketAddr>,
    start: usize,
    fault: Arc<Mutex<Fault>>,
    stalled: Arc<AtomicBool>,
) {
    match current(&fault) {
        Fault::Down => {
            reset(&client);
            return;
        }
        Fault::Respond(answer) => {
            let mut buf = vec![0u8; 64 * 1024];
            let _ = tokio::time::timeout(Duration::from_millis(200), client.read(&mut buf)).await;
            let _ = client.write_all(&answer).await;
            let _ = client.shutdown().await;
            return;
        }
        _ => {}
    }
    let mut upstream = None;
    for i in 0..ups.len() {
        if let Ok(s) = TcpStream::connect(ups[(start + i) % ups.len()]).await {
            upstream = Some(s);
            break;
        }
    }
    let Some(upstream) = upstream else {
        reset(&client);
        return;
    };
    let _ = upstream.set_nodelay(true);
    let truncate = match current(&fault) {
        Fault::Truncate(n) => Some(n),
        _ => None,
    };
    let (cr, cw) = client.into_split();
    let (ur, uw) = upstream.into_split();
    // Set while an answer is being lost: the server-to-client direction drops what it reads.
    let mute = Arc::new(AtomicBool::new(false));
    let up = pump(cr, uw, fault.clone(), None, mute.clone(), Some(stalled));
    let down = pump(ur, cw, fault, truncate, mute, None);
    // Either direction ending ends the connection (as a reset would).
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Switches `armed` off (to `None`) if it is still the fault; true for the one caller that did.
fn take(f: &Mutex<Fault>, armed: &Fault) -> bool {
    let mut g = f.lock().unwrap();
    let mine = *g == *armed;
    if mine {
        *g = Fault::None;
    }
    mine
}

/// One direction of a connection: from the client to the dependency with `up` (set while a request is stalled).
async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    fault: Arc<Mutex<Fault>>,
    mut budget: Option<usize>,
    mute: Arc<AtomicBool>,
    up: Option<Arc<AtomicBool>>,
) {
    let mut buf = vec![0u8; 32 * 1024];
    let mut armed = false;
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if up.is_none() && mute.load(Ordering::Relaxed) {
            continue;
        }
        if let Some(stalled) = &up {
            match current(&fault) {
                Fault::StallAt(p) if contains(&buf[..n], &p) => {
                    stalled.store(true, Ordering::Relaxed);
                    while matches!(current(&fault), Fault::StallAt(_)) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                Fault::LoseCommitAfter(p) => {
                    armed |= contains(&buf[..n], &p);
                    if armed && contains(&buf[..n], b"COMMIT") && take(&fault, &Fault::LoseCommitAfter(p)) {
                        mute.store(true, Ordering::Relaxed);
                        let _ = to.write_all(&buf[..n]).await;
                        // The server commits; its answer is dropped, then the connection goes.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        return;
                    }
                }
                _ => {}
            }
        }
        loop {
            match current(&fault) {
                Fault::Hang => tokio::time::sleep(Duration::from_millis(20)).await,
                Fault::Latency(d) => {
                    tokio::time::sleep(d).await;
                    break;
                }
                Fault::Down => return,
                _ => break,
            }
        }
        let n = match budget {
            Some(0) => return,
            Some(b) => {
                let m = n.min(b);
                budget = Some(b - m);
                m
            }
            None => n,
        };
        if to.write_all(&buf[..n]).await.is_err() {
            break;
        }
        if budget == Some(0) {
            return;
        }
    }
    let _ = to.shutdown().await;
}
