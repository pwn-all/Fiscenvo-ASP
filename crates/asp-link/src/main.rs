//! Multi-host test runs (scripts/hosts/): mutual-TLS TCP tunnels between the hosts, so that every byte between
//! two hosts is encrypted and authenticated with a test CA while the services themselves listen on 127.0.0.1
//! only; and the fault injector of the host-loss tests (stop the tunnel: a partition between two hosts; the
//! faults file: a slow or lossy link). A test tool, never part of a production deployment (production uses the
//! database's and object store's own TLS and a TLS terminator, docs/DEPLOYMENT.md).
//!
//!   asp-link --ca ca.pem --cert host.pem --key host.key [--allow IP,IP,...] [--faults FILE]
//!            [--in PUBLIC_ADDR=LOCAL_TARGET]...  TLS 1.3 server: the peer needs a certificate from the CA and a
//!                                                source address on the allow list (required with --in),
//!                                                which the certificate must name; forwards to the target, a
//!                                                loopback IP:port
//!            [--out LOCAL_ADDR=REMOTE_ADDR]...   plain listener on a loopback IP:port; TLS 1.3 client to REMOTE,
//!                                                whose certificate must come from the CA and name REMOTE's IP
//!
//! At most MAX_CONNECTIONS tunnelled connections at once; connects and handshakes time out; TCP keepalives close
//! the connections of a host that vanished.
//!
//! The faults file holds "DELAY_MS DROP_PER_MILLE [JITTER_MS]" and is re-read every second: every chunk
//! crossing an --out tunnel (both directions) waits DELAY_MS + random(0..=JITTER_MS) longer, and breaks its
//! connection with probability DROP_PER_MILLE/1000.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const HANDSHAKE: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 512;
/// Chunks in flight per direction of a faulty link (16 KiB each): bounds memory when the reader is slow.
const IN_FLIGHT: usize = 16;
const MAX_DELAY_MS: u64 = 60_000;

#[derive(Default)]
struct Faults {
    delay_ms: AtomicU64,
    drop_per_mille: AtomicU64,
    jitter_ms: AtomicU64,
}

#[derive(Default)]
struct Stats {
    accepted: AtomicU64,
    refused: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
}

impl Stats {
    fn line(&self) -> String {
        let g = |a: &AtomicU64| a.load(Relaxed);
        format!(
            "accepted {} refused {} failed {} dropped {}",
            g(&self.accepted),
            g(&self.refused),
            g(&self.failed),
            g(&self.dropped)
        )
    }
}

/// Server and client sides of the tunnels: TLS 1.3 only, both ends present a certificate issued by the CA.
fn tls(ca: &[u8], cert: &[u8], key: &[u8]) -> Result<(TlsAcceptor, TlsConnector), String> {
    let e = |what: &str, err: &dyn std::fmt::Display| format!("{what}: {err}");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cert).collect::<Result<_, _>>().map_err(|x| e("certificate", &x))?;
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|x| e("key", &x))?;
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(ca) {
        roots.add(c.map_err(|x| e("CA", &x))?).map_err(|x| e("CA", &x))?;
    }
    let roots = Arc::new(roots);
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
        .build()
        .map_err(|x| e("client verifier", &x))?;
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|x| e("server", &x))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs.clone(), key.clone_key())
        .map_err(|x| e("server", &x))?;
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|x| e("client", &x))?
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .map_err(|x| e("client", &x))?;
    Ok((TlsAcceptor::from(Arc::new(server)), TlsConnector::from(Arc::new(client))))
}

/// Whether the first certificate names this IP address.
fn names(certs: Option<&[CertificateDer<'_>]>, ip: IpAddr) -> bool {
    let name = ServerName::IpAddress(ip.into());
    certs
        .and_then(|c| c.first())
        .and_then(|c| webpki::EndEntityCert::try_from(c).ok())
        .is_some_and(|c| c.verify_is_valid_for_subject_name(&name).is_ok())
}

/// TCP keepalives: a peer host that vanished (killed, partitioned) frees its connections within about a minute.
fn keepalive(tcp: &TcpStream) {
    let ka = socket2::TcpKeepalive::new().with_time(Duration::from_secs(30)).with_interval(Duration::from_secs(10));
    let _ = socket2::SockRef::from(tcp).set_tcp_keepalive(&ka);
}

/// TLS in from an allowed address with a CA certificate, plain out to the local target.
async fn serve_in(
    l: TcpListener,
    target: SocketAddr,
    tls: TlsAcceptor,
    allow: Arc<Vec<IpAddr>>,
    stats: Arc<Stats>,
    slots: Arc<Semaphore>,
) {
    loop {
        let (tcp, peer) = match l.accept().await {
            Ok(c) => c,
            Err(_) => {
                sleep_until(Instant::now() + Duration::from_millis(100)).await;
                continue;
            }
        };
        // An IPv4 peer on a dual-stack listener shows as ::ffff:a.b.c.d.
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            stats.refused.fetch_add(1, Relaxed);
            continue;
        };
        if !allow.contains(&peer.ip().to_canonical()) {
            stats.refused.fetch_add(1, Relaxed);
            continue;
        }
        keepalive(&tcp);
        let (tls, stats) = (tls.clone(), stats.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let Ok(Ok(tls)) = timeout(HANDSHAKE, tls.accept(tcp)).await else {
                stats.refused.fetch_add(1, Relaxed);
                return;
            };
            // A host's certificate is good for its own address only.
            if !names(tls.get_ref().1.peer_certificates(), peer.ip().to_canonical()) {
                stats.refused.fetch_add(1, Relaxed);
                return;
            }
            let Ok(Ok(up)) = timeout(HANDSHAKE, TcpStream::connect(target)).await else {
                stats.failed.fetch_add(1, Relaxed);
                return;
            };
            let _ = up.set_nodelay(true);
            stats.accepted.fetch_add(1, Relaxed);
            pipe(tls, up, None, &stats).await;
        });
    }
}

/// Plain in on the local address, TLS out to the remote tunnel end (which must present a CA certificate for
/// its IP address), with the faults applied.
async fn serve_out(
    l: TcpListener,
    remote: SocketAddr,
    tls: TlsConnector,
    faults: Arc<Faults>,
    stats: Arc<Stats>,
    slots: Arc<Semaphore>,
) {
    loop {
        let Ok((local, _)) = l.accept().await else {
            sleep_until(Instant::now() + Duration::from_millis(100)).await;
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            stats.refused.fetch_add(1, Relaxed);
            continue;
        };
        let (tls, faults, stats) = (tls.clone(), faults.clone(), stats.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let _ = local.set_nodelay(true);
            let connected = timeout(HANDSHAKE, async {
                let tcp = TcpStream::connect(remote).await?;
                let _ = tcp.set_nodelay(true);
                keepalive(&tcp);
                tls.connect(ServerName::IpAddress(remote.ip().into()), tcp).await
            })
            .await;
            let Ok(Ok(up)) = connected else {
                stats.failed.fetch_add(1, Relaxed);
                return;
            };
            stats.accepted.fetch_add(1, Relaxed);
            pipe(local, up, Some(faults), &stats).await;
        });
    }
}

/// Both directions until both ends have closed; a broken direction (or a fault) closes both.
async fn pipe<A, B>(a: A, b: B, faults: Option<Arc<Faults>>, stats: &Stats)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    if let Err(e) = tokio::try_join!(copy(ar, bw, faults.clone()), copy(br, aw, faults))
        && e.kind() == io::ErrorKind::ConnectionAborted
    {
        stats.dropped.fetch_add(1, Relaxed);
    }
}

async fn copy<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut r: R,
    mut w: W,
    faults: Option<Arc<Faults>>,
) -> io::Result<()> {
    let Some(f) = faults else {
        tokio::io::copy(&mut r, &mut w).await?;
        return w.shutdown().await;
    };
    // Each chunk is due DELAY_MS after it was read (a link with latency, not a slower reader).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(Instant, Vec<u8>)>(IN_FLIGHT);
    let reader = async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = r.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            if chance(f.drop_per_mille.load(Relaxed)) {
                return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
            }
            let base = f.delay_ms.load(Relaxed);
            let jitter = f.jitter_ms.load(Relaxed);
            let extra = if jitter > 0 { next_rand() % (jitter + 1) } else { 0 };
            let due = Instant::now() + Duration::from_millis(base.saturating_add(extra).min(MAX_DELAY_MS));
            if tx.send((due, buf[..n].to_vec())).await.is_err() {
                return Ok(());
            }
        }
    };
    let writer = async move {
        while let Some((due, chunk)) = rx.recv().await {
            sleep_until(due).await;
            w.write_all(&chunk).await?;
        }
        w.shutdown().await
    };
    tokio::try_join!(reader, writer).map(|_| ())
}

/// Splitmix64 over a shared counter (a test tool needs no better).
fn next_rand() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0x2545_f491_4f6c_dd1d);
    let mut x = STATE.fetch_add(0x9e37_79b9_7f4a_7c15, Relaxed);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// True with probability per_mille/1000.
fn chance(per_mille: u64) -> bool {
    if per_mille == 0 {
        return false;
    }
    next_rand() % 1000 < per_mille
}

fn read_faults(path: &str, f: &Faults) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut it = text.split_whitespace().map(|v| v.parse::<u64>().unwrap_or(0));
    f.delay_ms.store(it.next().unwrap_or(0).min(MAX_DELAY_MS), Relaxed);
    f.drop_per_mille.store(it.next().unwrap_or(0).min(1000), Relaxed);
    f.jitter_ms.store(it.next().unwrap_or(0).min(MAX_DELAY_MS), Relaxed);
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("asp-link: {e}");
        std::process::exit(2);
    }
}

async fn run() -> Result<(), String> {
    run_with(std::env::args().skip(1).collect()).await
}

async fn run_with(args: Vec<String>) -> Result<(), String> {
    let (mut ca, mut cert, mut key, mut allow, mut faults_file) = (None, None, None, Vec::new(), None);
    let (mut ins, mut outs) = (Vec::new(), Vec::new());
    let mut it = args.into_iter();
    while let Some(k) = it.next() {
        let v = it.next().ok_or_else(|| format!("{k} needs a value"))?;
        let pair = || v.split_once('=').map(|(a, b)| (a.to_string(), b.to_string())).ok_or(format!("{k} A=B"));
        match k.as_str() {
            "--ca" => ca = Some(v),
            "--cert" => cert = Some(v),
            "--key" => key = Some(v),
            "--allow" => {
                for ip in v.split(',').filter(|s| !s.is_empty()) {
                    allow.push(ip.parse::<IpAddr>().map_err(|_| format!("--allow: {ip} is not an IP address"))?);
                }
            }
            "--faults" => faults_file = Some(v),
            "--in" => ins.push(pair()?),
            "--out" => outs.push(pair()?),
            _ => return Err(format!("unknown option {k}")),
        }
    }
    let read = |p: Option<String>, what: &str| {
        std::fs::read(p.ok_or(format!("--{what} is required"))?).map_err(|e| format!("--{what}: {e}"))
    };
    let (acceptor, connector) = tls(&read(ca, "ca")?, &read(cert, "cert")?, &read(key, "key")?)?;
    // Plain ends stay on this host: a tunnel end is never an open relay to the other side.
    let loopback = |what: &str, a: &str| match a.parse::<SocketAddr>() {
        Ok(a) if a.ip().is_loopback() => Ok(a),
        _ => Err(format!("{what} {a}: a loopback IP:port")),
    };
    if !ins.is_empty() && allow.is_empty() {
        return Err("--in needs --allow: the source addresses of the other hosts".into());
    }
    let allow: Vec<IpAddr> = allow.into_iter().map(|ip| ip.to_canonical()).collect();
    let (allow, faults, stats) = (Arc::new(allow), Arc::new(Faults::default()), Arc::new(Stats::default()));
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    for (listen, target) in ins {
        let target = loopback("--in target", &target)?;
        let l = TcpListener::bind(&listen).await.map_err(|e| format!("--in {listen}: {e}"))?;
        eprintln!("in  {listen} (TLS, CA certificate, allowed addresses {:?}) -> {target}", allow);
        tokio::spawn(serve_in(l, target, acceptor.clone(), allow.clone(), stats.clone(), slots.clone()));
    }
    for (listen, remote) in outs {
        let r: SocketAddr = remote.parse().map_err(|_| format!("--out {remote}: not IP:port"))?;
        let l = TcpListener::bind(loopback("--out", &listen)?).await.map_err(|e| format!("--out {listen}: {e}"))?;
        eprintln!("out {listen} -> {remote} (TLS)");
        tokio::spawn(serve_out(l, r, connector.clone(), faults.clone(), stats.clone(), slots.clone()));
    }
    let (mut last, mut tick) = (String::new(), 0u64);
    loop {
        tick += 1;
        if let Some(p) = &faults_file {
            read_faults(p, &faults);
        }
        if tick % 60 == 1 {
            let line = stats.line();
            if line != last {
                eprintln!("{line}");
                last = line;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, SanType};

    fn ca() -> (String, Issuer<'static, KeyPair>) {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let pem = p.self_signed(&key).unwrap().pem();
        (pem, Issuer::new(p, key))
    }

    fn host(issuer: &Issuer<'static, KeyPair>) -> (String, String) {
        host_at(issuer, "127.0.0.1")
    }

    /// A certificate from the CA naming `ip` (a client certificate for another address still lets the client
    /// verify the 127.0.0.1 server: the server keeps its own).
    fn host_at(issuer: &Issuer<'static, KeyPair>, ip: &str) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.subject_alt_names = vec![SanType::IpAddress(ip.parse().unwrap())];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
        (p.signed_by(&key, issuer).unwrap().pem(), key.serialize_pem())
    }

    async fn echo() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let (mut r, mut w) = s.into_split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        a
    }

    /// A tunnel pair in front of an echo server: the --out address the client connects to.
    async fn tunnel(server: (TlsAcceptor, Vec<IpAddr>), client: TlsConnector, faults: Arc<Faults>) -> SocketAddr {
        let target = echo().await;
        let lin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tin = lin.local_addr().unwrap();
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        tokio::spawn(serve_in(lin, target, server.0, Arc::new(server.1), Default::default(), slots.clone()));
        let lout = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tout = lout.local_addr().unwrap();
        tokio::spawn(serve_out(lout, tin, client, faults, Default::default(), slots));
        tout
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    async fn roundtrip(addr: SocketAddr, msg: &[u8]) -> io::Result<Vec<u8>> {
        let mut s = TcpStream::connect(addr).await?;
        s.write_all(msg).await?;
        s.shutdown().await?;
        let mut out = Vec::new();
        timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await.map_err(|_| io::ErrorKind::TimedOut)??;
        Ok(out)
    }

    #[tokio::test]
    async fn tunnels_with_ca_certificates_and_refuses_strangers() {
        let (ca_pem, issuer) = ca();
        let (c, k) = host(&issuer);
        let (acc, con) = tls(ca_pem.as_bytes(), c.as_bytes(), k.as_bytes()).unwrap();
        let msg: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();

        let local = vec!["127.0.0.1".parse().unwrap()];
        let ok = tunnel((acc.clone(), local.clone()), con.clone(), Default::default()).await;
        assert_eq!(roundtrip(ok, &msg).await.unwrap(), msg, "bytes cross both ways unchanged, half-close kept");

        // Source address not on the allow list: closed before any TLS.
        let not_allowed =
            tunnel((acc.clone(), vec!["10.9.9.9".parse().unwrap()]), con.clone(), Default::default()).await;
        assert!(roundtrip(not_allowed, b"x").await.unwrap_or_default().is_empty());

        // A certificate from the CA for another host's address: refused.
        let (oc, ok_) = host_at(&issuer, "10.9.9.9");
        let (_, elsewhere) = tls(ca_pem.as_bytes(), oc.as_bytes(), ok_.as_bytes()).unwrap();
        let wrong = tunnel((acc.clone(), local.clone()), elsewhere, Default::default()).await;
        assert!(roundtrip(wrong, b"x").await.unwrap_or_default().is_empty());

        // A client that trusts the server but presents a certificate from another CA: refused by the server.
        let (_, other) = ca();
        let (oc, ok_) = host(&other);
        let (_, stranger) = tls(ca_pem.as_bytes(), oc.as_bytes(), ok_.as_bytes()).unwrap();
        let foreign = tunnel((acc, local), stranger, Default::default()).await;
        assert!(roundtrip(foreign, b"x").await.unwrap_or_default().is_empty());
    }

    #[tokio::test]
    async fn faults_delay_and_break_connections() {
        let (ca_pem, issuer) = ca();
        let (c, k) = host(&issuer);
        let (acc, con) = tls(ca_pem.as_bytes(), c.as_bytes(), k.as_bytes()).unwrap();
        let faults = Arc::new(Faults::default());
        let addr = tunnel((acc, vec!["127.0.0.1".parse().unwrap()]), con, faults.clone()).await;
        assert_eq!(roundtrip(addr, b"warm").await.unwrap(), b"warm");

        faults.delay_ms.store(150, Relaxed);
        let t = std::time::Instant::now();
        assert_eq!(roundtrip(addr, b"slow").await.unwrap(), b"slow");
        assert!(t.elapsed() >= Duration::from_millis(300), "150 ms each way: {:?}", t.elapsed());

        faults.delay_ms.store(0, Relaxed);
        faults.drop_per_mille.store(1000, Relaxed);
        assert!(roundtrip(addr, b"lost").await.unwrap_or_default().is_empty(), "every chunk breaks the link");

        let dir = std::env::temp_dir().join(format!("asp-link-faults-{}", std::process::id()));
        std::fs::write(&dir, "25 7 50\n").unwrap();
        read_faults(dir.to_str().unwrap(), &faults);
        std::fs::remove_file(&dir).unwrap();
        assert_eq!(
            (faults.delay_ms.load(Relaxed), faults.drop_per_mille.load(Relaxed), faults.jitter_ms.load(Relaxed)),
            (25, 7, 50)
        );
        read_faults("/nonexistent/asp-link-faults", &faults);
        assert_eq!(
            (faults.delay_ms.load(Relaxed), faults.drop_per_mille.load(Relaxed), faults.jitter_ms.load(Relaxed)),
            (0, 0, 0)
        );
        // A delay that would overflow the clock (Instant + Duration panics) is capped.
        let dir = std::env::temp_dir().join(format!("asp-link-faults-max-{}", std::process::id()));
        std::fs::write(&dir, "18446744073709551615 0\n").unwrap();
        read_faults(dir.to_str().unwrap(), &faults);
        std::fs::remove_file(&dir).unwrap();
        assert_eq!(faults.delay_ms.load(Relaxed), MAX_DELAY_MS);
    }

    #[tokio::test]
    async fn refuses_open_relays_and_a_missing_allow_list() {
        let dir = std::env::temp_dir().join(format!("asp-link-args-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ca_pem, issuer) = ca();
        let (c, k) = host(&issuer);
        for (n, body) in [("ca.pem", &ca_pem), ("c.pem", &c), ("k.pem", &k)] {
            std::fs::write(dir.join(n), body).unwrap();
        }
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let base = ["--ca", &p("ca.pem"), "--cert", &p("c.pem"), "--key", &p("k.pem")].map(String::from).to_vec();
        for (extra, mentions) in [
            (args(&["--in", "127.0.0.1:0=127.0.0.1:5432"]), "--in needs --allow"),
            (args(&["--allow", "10.0.0.2", "--in", "127.0.0.1:0=10.0.0.9:5432"]), "--in target"),
            (args(&["--out", "0.0.0.0:0=10.0.0.9:18443"]), "--out"),
            (args(&["--ca", &p("k.pem")]), "client verifier"),
            (args(&["--key", &p("ca.pem")]), "key"),
            (args(&["--listen", "x"]), "unknown option --listen"),
            (args(&["--out", "x"]), "--out A=B"),
            (args(&["--faults"]), "--faults needs a value"),
        ] {
            let e = run_with([base.clone(), extra].concat()).await.unwrap_err();
            assert!(e.contains(mentions), "{e}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The command line end to end: an --in and an --out end of one process, with a faults file.
    #[tokio::test]
    async fn a_tunnel_from_the_command_line_carries_bytes() {
        let dir = std::env::temp_dir().join(format!("asp-link-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ca_pem, issuer) = ca();
        let (c, k) = host(&issuer);
        for (n, body) in [("ca.pem", &ca_pem), ("c.pem", &c), ("k.pem", &k), ("faults", &"0 0".to_string())] {
            std::fs::write(dir.join(n), body).unwrap();
        }
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let (target, tin, tout) = (echo().await, free(), free());
        let link = tokio::spawn(run_with(args(&[
            "--ca",
            &p("ca.pem"),
            "--cert",
            &p("c.pem"),
            "--key",
            &p("k.pem"),
            "--allow",
            "127.0.0.1",
            "--faults",
            &p("faults"),
            "--in",
            &format!("{tin}={target}"),
            "--out",
            &format!("{tout}={tin}"),
        ])));
        let mut answer = Err(io::ErrorKind::NotConnected.into());
        for _ in 0..50 {
            answer = roundtrip(tout, b"through").await;
            if answer.as_deref().is_ok_and(|a| a == b"through") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        link.abort();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(answer.unwrap(), b"through");
    }

    #[tokio::test]
    async fn an_ipv4_peer_on_a_dual_stack_listener_is_matched_by_its_ipv4_address() {
        let (ca_pem, issuer) = ca();
        let (c, k) = host(&issuer);
        let (acc, con) = tls(ca_pem.as_bytes(), c.as_bytes(), k.as_bytes()).unwrap();
        let target = echo().await;
        let Ok(lin) = TcpListener::bind("[::]:0").await else { return };
        let tin: SocketAddr = format!("127.0.0.1:{}", lin.local_addr().unwrap().port()).parse().unwrap();
        let allow = Arc::new(vec!["127.0.0.1".parse().unwrap()]);
        tokio::spawn(serve_in(lin, target, acc, allow, Default::default(), Arc::new(Semaphore::new(4))));
        let lout = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tout = lout.local_addr().unwrap();
        tokio::spawn(serve_out(lout, tin, con, Default::default(), Default::default(), Arc::new(Semaphore::new(4))));
        assert_eq!(roundtrip(tout, b"mapped").await.unwrap(), b"mapped");
    }

    #[test]
    fn chance_is_roughly_its_rate() {
        assert!(!(0..10_000).any(|_| chance(0)));
        assert!((0..10_000).all(|_| chance(1000)));
        let hits = (0..100_000).filter(|_| chance(50)).count();
        assert!((4_000..6_000).contains(&hits), "{hits}");
    }
}
