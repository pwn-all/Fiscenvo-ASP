//! Slow-client protection in our own listener (`asp::server`), on the client API (/v1), the AS4 endpoint and the
//! SMP: slowloris request heads, idle kept-alive connections, slow POST bodies (which also give their request
//! slot back), connection limits per listener and per peer address, and a slow but steady upload that is
//! legitimate. Deliberately slow raw TCP clients; each runs against the real routers.

mod common;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::Router;
use common::*;
use fiscenvo_asp::server::Limits;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

const TIGHT: Limits = Limits {
    header_read_timeout: Duration::from_secs(1),
    max_connections: 64,
    max_connections_per_ip: 64,
    body_min_rate: 1000,
};

async fn start(env: &Env, app: Router, limits: Limits) -> SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    serve_with(l, app, limits, env.st.metrics.clone());
    a
}

/// How long until the server closes the connection (EOF or reset), reading and discarding what it sends; None
/// when still open after `max`.
async fn closed_within(s: &mut TcpStream, max: Duration) -> Option<Duration> {
    let t = Instant::now();
    let mut buf = [0u8; 4096];
    loop {
        match tokio::time::timeout(max.saturating_sub(t.elapsed()), s.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return Some(t.elapsed()),
            Ok(Ok(_)) => continue,
            Err(_) => return None,
        }
    }
}

/// Everything the server answered until it closed (or `max`).
async fn answer(s: &mut TcpStream, max: Duration) -> String {
    let t = Instant::now();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(Ok(n)) = tokio::time::timeout(max.saturating_sub(t.elapsed()), s.read(&mut buf)).await {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.windows(4).any(|w| w == b"\r\n\r\n") && !out.starts_with(b"HTTP/1.1 100") {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn status_of(addr: SocketAddr, path: &str) -> u16 {
    reqwest::get(format!("http://{addr}{path}")).await.map(|r| r.status().as_u16()).unwrap_or(0)
}

/// The three public listeners of one service instance with `limits`, plus an API key with a registered seller.
async fn listeners(
    schema: &str,
    limits: Limits,
    max_requests: usize,
) -> Option<(Env, [(SocketAddr, &'static str); 3], String)> {
    let (smp_cert, smp_key) = peppol::testpki::self_signed("SMP-TEST");
    let env = setup_with(schema, |c| {
        c.smp_cert_pem = Some(smp_cert.clone());
        c.smp_key_pem = Some(smp_key.clone());
        c.smp_public_url = Some("https://smp.example.ae".into());
        c.max_concurrent_requests = max_requests;
    })
    .await?;
    let ((_, key), _) = env.seller_and_buyer().await;
    let api = start(&env, fiscenvo_asp::api_app(env.st.clone()), limits.clone()).await;
    let as4 = start(&env, fiscenvo_asp::ap::as4_router(env.st.clone()), limits.clone()).await;
    let smp = start(&env, fiscenvo_asp::ap::smp_router(env.st.clone()), limits).await;
    Some((env, [(api, "/v1/documents"), (as4, "/as4"), (smp, "/iso6523-actorid-upis::0235:1001234567")], key))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slowloris_heads_are_cut_off_on_every_listener_while_others_are_served() {
    let Some((_env, ls, _)) = listeners("slow_heads", TIGHT, 64).await else { return };
    for (addr, path) in ls {
        let mut conns = Vec::new();
        for _ in 0..5 {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(format!("POST {path} HTTP/1.1\r\nHost: x\r\n").as_bytes()).await.unwrap();
            conns.push(s);
        }
        // One header byte every 200 ms: never a complete head.
        let trickle = tokio::spawn(async move {
            let started = Instant::now();
            let mut cut = Vec::new();
            for mut s in conns {
                let t = Instant::now();
                let mut closed = None;
                while closed.is_none() && t.elapsed() < Duration::from_secs(5) {
                    if s.write_all(b"X").await.is_err() {
                        closed = Some(started.elapsed());
                        break;
                    }
                    closed = closed_within(&mut s, Duration::from_millis(200)).await.map(|_| started.elapsed());
                }
                cut.push(closed);
            }
            cut
        });
        // Meanwhile a normal client is served at once.
        let t = Instant::now();
        assert_ne!(status_of(addr, path).await, 0, "{path}");
        assert!(t.elapsed() < Duration::from_millis(500), "{path}: {:?}", t.elapsed());
        for cut in trickle.await.unwrap() {
            let cut = cut.unwrap_or_else(|| panic!("{path}: a slowloris connection stayed open"));
            assert!(cut < Duration::from_secs(3), "{path}: cut after {cut:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_kept_alive_connection_and_a_silent_one_are_closed() {
    let Some((_env, ls, _)) = listeners("slow_idle", TIGHT, 64).await else { return };
    let (addr, _) = ls[0];
    let mut silent = TcpStream::connect(addr).await.unwrap();
    let mut kept = TcpStream::connect(addr).await.unwrap();
    kept.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    assert!(answer(&mut kept, Duration::from_secs(2)).await.starts_with("HTTP/1.1 200"));
    for s in [&mut silent, &mut kept] {
        let cut = closed_within(s, Duration::from_secs(4)).await.expect("closed");
        assert!(cut < Duration::from_millis(2500), "{cut:?}");
    }
}

/// Starts a POST of `len` declared bytes that sends `chunk` bytes every `every`.
async fn trickle_post(
    addr: SocketAddr,
    path: &str,
    key: &str,
    len: usize,
    chunk: usize,
    every: Duration,
) -> tokio::task::JoinHandle<(Duration, String)> {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nContent-Length: {len}\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    tokio::spawn(async move {
        let t = Instant::now();
        let (mut r, mut w) = s.into_split();
        let writer = tokio::spawn(async move {
            let mut sent = 0;
            while sent < len {
                if w.write_all(&vec![b' '; chunk.min(len - sent)]).await.is_err() {
                    break;
                }
                sent += chunk;
                tokio::time::sleep(every).await;
            }
        });
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(10), r.read(&mut buf)).await {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            if out.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        writer.abort();
        (t.elapsed(), String::from_utf8_lossy(&out).into_owned())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_post_is_cut_off_and_gives_its_request_slot_back() {
    // Two request slots per listener; two slow POSTs take both.
    let Some((env, ls, key)) = listeners("slow_body", TIGHT, 2).await else { return };
    for (addr, path) in &ls[..2] {
        let slow = [
            trickle_post(*addr, path, &key, 200_000, 10, Duration::from_millis(500)).await,
            trickle_post(*addr, path, &key, 200_000, 10, Duration::from_millis(500)).await,
        ];
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Both slots are held by the trickling uploads: a third request is turned away at once…
        assert_eq!(status_of(*addr, path).await, 503, "{path}");
        for h in slow {
            let (took, answer) = h.await.unwrap();
            // …until the uploads fall behind 1000 B/s after the 1 s grace and are cut off.
            assert!(took < Duration::from_secs(4), "{path}: {took:?}");
            assert!(answer.is_empty() || !answer.starts_with("HTTP/1.1 2"), "{path}: {answer}");
        }
        // The slots are free again.
        assert_ne!(status_of(*addr, path).await, 503, "{path}");
    }
    let m = env.st.metrics.render("api", None);
    assert!(!m.contains("asp_slow_clients_cut_total 0\n"), "{m}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_but_steady_upload_is_accepted() {
    let Some((env, ls, key)) = listeners("slow_steady", TIGHT, 64).await else { return };
    let xml = invoice(1);
    let (addr, _) = ls[0];
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/documents HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        xml.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    // About 2 500 bytes a second (2.5 x the minimum), for a few seconds.
    let started = Instant::now();
    for c in xml.as_bytes().chunks(250) {
        s.write_all(c).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(started.elapsed() > Duration::from_secs(1), "slower than the grace period");
    let a = answer(&mut s, Duration::from_secs(10)).await;
    assert!(a.starts_with("HTTP/1.1 202") || a.starts_with("HTTP/1.1 201"), "{a}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
}

/// A line that goes away for a while, long before REQUEST_TIMEOUT_SECS: nothing is wrong with the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_that_stalls_is_told_to_try_again_not_that_it_is_wrong() {
    let Some((env, ls, key)) = listeners("slow_stall", TIGHT, 64).await else { return };
    let xml = invoice(1);
    for (addr, path) in &ls[..2] {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nIdempotency-Key: k\r\nContent-Length: {}\r\n\r\n{}",
            xml.len(),
            &xml[..xml.len() / 2]
        );
        s.write_all(head.as_bytes()).await.unwrap();
        let a = answer(&mut s, Duration::from_secs(10)).await.to_ascii_lowercase();
        assert!(a.starts_with("http/1.1 408 ") && a.contains("\r\nretry-after: "), "{path}: {a}");
    }
    assert_eq!(env.submit(&key, &xml, Some("k")).await.0, 202);
}

async fn connect_from(ip: &str, addr: SocketAddr) -> TcpStream {
    let s = TcpSocket::new_v4().unwrap();
    s.bind(format!("{ip}:0").parse().unwrap()).unwrap();
    s.connect(addr).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_beyond_the_limits_are_closed_at_once() {
    let limits = Limits {
        header_read_timeout: Duration::from_secs(30),
        max_connections: 4,
        max_connections_per_ip: 2,
        body_min_rate: 1000,
    };
    let Some((env, ls, _)) = listeners("slow_conns", limits, 64).await else { return };
    for (addr, _) in ls {
        // Per address: the third connection from 127.0.0.1 is closed at once; another address still gets in.
        let mut a = vec![connect_from("127.0.0.1", addr).await, connect_from("127.0.0.1", addr).await];
        let mut third = connect_from("127.0.0.1", addr).await;
        assert!(closed_within(&mut third, Duration::from_secs(1)).await.is_some(), "per-address limit");
        a.push(connect_from("127.0.0.2", addr).await);
        a.push(connect_from("127.0.0.3", addr).await);
        // Per listener: four are open, the fifth (from yet another address) is closed at once.
        let mut fifth = connect_from("127.0.0.4", addr).await;
        assert!(closed_within(&mut fifth, Duration::from_secs(1)).await.is_some(), "listener limit");
        for s in &mut a {
            assert!(closed_within(s, Duration::from_millis(100)).await.is_none(), "the admitted ones stay open");
        }
        // A connection that ends gives its place back.
        drop(a.pop());
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut again = connect_from("127.0.0.5", addr).await;
        again.write_all(b"GET /nothing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
        assert!(answer(&mut again, Duration::from_secs(2)).await.starts_with("HTTP/1.1 "));
    }
    let m = env.st.metrics.render("api", None);
    assert!(!m.contains("asp_connections_refused_total 0\n"), "{m}");
}

/// One answer read whole from `s` (a `Content-Length` one): its status and body length.
async fn read_answer(s: &mut TcpStream) -> (u16, usize) {
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    let head = loop {
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = s.read(&mut buf).await.unwrap();
        assert!(n > 0, "closed after {} bytes", got.len());
        got.extend_from_slice(&buf[..n]);
    };
    let text = String::from_utf8_lossy(&got[..head]).to_ascii_lowercase();
    let status = text[9..12].parse().unwrap();
    let len: usize = text.split("content-length: ").nth(1).and_then(|r| r.split("\r\n").next()?.parse().ok()).unwrap();
    while got.len() < head + len {
        let n = s.read(&mut buf).await.unwrap();
        assert!(n > 0, "closed after {} of {len} body bytes", got.len() - head);
        got.extend_from_slice(&buf[..n]);
    }
    (status, got.len() - head)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxys_kept_alive_connection_gives_each_answer_its_own_time() {
    // A proxy keeps one connection for answer after answer. Here it starts taking each only after 500 ms (its own
    // client is slow to start), then takes it at once: each wait is within the 1 s, together they are not.
    let limits = Limits {
        header_read_timeout: Duration::from_secs(1),
        max_connections: 64,
        max_connections_per_ip: 64,
        body_min_rate: 1 << 20,
    };
    let Some(env) = setup_with("slow_keepalive", |_| {}).await else { return };
    // Small socket buffers on both ends, so an answer of 200 KB waits on its reader.
    let sock = TcpSocket::new_v4().unwrap();
    sock.set_send_buffer_size(4096).unwrap();
    sock.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let l = sock.listen(64).unwrap();
    let addr = l.local_addr().unwrap();
    serve_with(l, fiscenvo_asp::api_app(env.st.clone()), limits, env.st.metrics.clone());
    let client = TcpSocket::new_v4().unwrap();
    client.set_recv_buffer_size(4096).unwrap();
    let mut s = client.connect(addr).await.unwrap();
    for n in 0..5 {
        s.write_all(b"GET /v1/openapi.json HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(read_answer(&mut s).await, (200, fiscenvo_asp::api::OPENAPI.len()), "answer {n}");
    }
}
