//! Outbound HTTP. Every call to an address someone else chose (SMP and SML answers, receiving access points,
//! CRL distribution points, webhook URLs) goes through one client whose resolver refuses non-public addresses
//! at connection time (so DNS rebinding cannot reach the private network), plus a check of literal-IP URLs
//! (which never reach a resolver). Bodies are read with a size cap. Private addresses are allowed only in the
//! test stage with ALLOW_PRIVATE_NETWORK=true.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

fn public_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || o[0] >= 240)
}

/// Whether an address is on the public internet: not loopback, private, link-local (cloud metadata),
/// carrier-grade NAT, multicast, benchmarking, documentation or reserved, also when an IPv4 address is
/// embedded in an IPv6 one (mapped, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`). IPv6 is an allow-list: global
/// unicast (`2000::/3`) only, without the IETF protocol block `2001::/23` (Teredo, benchmarking, ORCHID) and
/// the documentation prefixes; everything else (IPv4-compatible and -translated forms, local-use NAT64
/// `64:ff9b:1::/48`, unique local, link-local, reserved) is refused.
pub fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let embedded = |hi: u16, lo: u16| Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
            if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
                return public_v4(embedded(s[6], s[7]));
            }
            if s[0] == 0x2002 {
                return public_v4(embedded(s[1], s[2]));
            }
            (s[0] & 0xe000) == 0x2000
                && !(s[0] == 0x2001 && s[1] < 0x0200)
                && !(s[0] == 0x2001 && s[1] == 0x0db8)
                && !(s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}

struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await;
            if let Err(e) = &found {
                tracing::warn!(host = name.as_str(), error = %e, "name lookup");
            }
            let addrs: Vec<SocketAddr> = found.into_iter().flatten().filter(|a| is_public(a.ip())).collect();
            // One answer for both: the error of a webhook must not tell its client which names exist in our network.
            if addrs.is_empty() {
                return Err("unknown host, or one without a public address".into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// The longest wait for a connection (shared by the addresses of the host, so that a dead one leaves time for the next).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A client builder for outbound calls: no redirects, the public-only resolver unless `allow_private`, and no proxy
/// from HTTP_PROXY/HTTPS_PROXY (a proxy resolves the host itself, past the public-only check).
pub fn builder(allow_private: bool, timeout: Duration) -> reqwest::ClientBuilder {
    let b = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .connect_timeout(timeout.min(CONNECT_TIMEOUT))
        .user_agent("Fiscenvo-ASP");
    if allow_private { b } else { b.dns_resolver(Arc::new(PublicOnly)) }
}

pub fn client(allow_private: bool, timeout: Duration) -> reqwest::Client {
    builder(allow_private, timeout).build().expect("outbound HTTP client")
}

/// Why a call failed, with what lies behind it (refused, unknown host, certificate, timeout): reqwest itself says only
/// "error sending request". Without the URL, which may hold a secret.
pub fn why(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut cause = std::error::Error::source(&e);
    while let Some(c) = cause {
        let c_text = c.to_string();
        if !text.contains(&c_text) {
            text += &format!(": {c_text}");
        }
        cause = c.source();
    }
    text
}

/// How long a server that is busy asks to be left alone (RFC 9110 section 10.2.3: seconds, or a date), an hour at most.
pub fn retry_after(r: &reqwest::Response) -> Option<Duration> {
    asked(r.headers().get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim())
}

fn asked(value: &str) -> Option<Duration> {
    let secs = value.parse::<u64>().ok().or_else(|| {
        let at = time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822).ok()?;
        u64::try_from((at - time::OffsetDateTime::now_utc()).whole_seconds()).ok()
    })?;
    Some(Duration::from_secs(secs.clamp(1, 3600)))
}

tokio::task_local! {
    /// Set while the service acts for a sandbox account (its API requests and its jobs).
    static SANDBOX: ();
}

/// Runs `f` on behalf of a sandbox account: inside it the Peppol network is out of reach ([`Peppol::client`], and
/// the transport, the SML client and the corner-5 sender check [`in_sandbox`] themselves).
pub async fn sandboxed<F: std::future::Future>(f: F) -> F::Output {
    SANDBOX.scope((), f).await
}

/// Whether this task acts for a sandbox account.
pub fn in_sandbox() -> bool {
    SANDBOX.try_with(|_| ()).is_ok()
}

/// The outbound client for the Peppol network (access points, SMPs, CRL and OCSP responders): the SSRF-safe
/// [`client`], handed out only outside a sandbox account's work, so that no mistake in routing can send a sandbox
/// document anywhere. (Webhooks use their own client: a sandbox account's webhooks are real.)
#[derive(Clone)]
pub struct Peppol(reqwest::Client);

impl Peppol {
    pub fn new(client: reqwest::Client) -> Peppol {
        Peppol(client)
    }

    pub fn client(&self) -> Result<&reqwest::Client, String> {
        if in_sandbox() {
            tracing::error!("a sandbox account's work tried to reach the Peppol network; refused");
            return Err("a sandbox account never reaches the Peppol network".into());
        }
        Ok(&self.0)
    }
}

/// Checks a URL before calling it: http(s), a host, no credentials, and a public address when the host is a
/// literal IP (hostnames are checked by the resolver at connection time).
pub fn check_target(url: &str, allow_private: bool) -> Result<reqwest::Url, String> {
    let u = reqwest::Url::parse(url).map_err(|_| "not a URL".to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("http(s) URLs only".into());
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("URLs with credentials are not allowed".into());
    }
    let ip = match u.host() {
        None => return Err("URL without host".into()),
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
    };
    if !allow_private && ip.is_some_and(|ip| !is_public(ip)) {
        return Err(format!("{} is not a public address", u.host_str().unwrap_or("")));
    }
    Ok(u)
}

/// Reads a response body up to `max` bytes.
pub async fn capped(mut res: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    if res.content_length().is_some_and(|n| n > max as u64) {
        return Err("response too large".into());
    }
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(why)? {
        if out.len() + chunk.len() > max {
            return Err("response too large".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_server_says_when_to_come_back_in_seconds_or_as_a_date() {
        let secs = |value| asked(value).map(|d| d.as_secs());
        assert_eq!([secs("120"), secs("0"), secs("86400")], [Some(120), Some(1), Some(3600)]);
        let http = time::macros::format_description!(
            "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
        );
        let [past, future] =
            [-30, 30].map(|m| (time::OffsetDateTime::now_utc() + time::Duration::minutes(m)).format(&http).unwrap());
        assert!((1700..=1800).contains(&secs(&future).unwrap()));
        assert_eq!([secs(&past), secs("soon"), secs("")], [None; 3]);
    }

    #[tokio::test]
    async fn the_peppol_client_is_out_of_reach_inside_a_sandbox_scope() {
        let p = Peppol::new(client(false, Duration::from_secs(1)));
        assert!(!in_sandbox() && p.client().is_ok());
        let inside = sandboxed(async { (in_sandbox(), p.client().map(|_| ()).unwrap_err()) }).await;
        assert!(inside.0 && inside.1.contains("sandbox"));
        // The scope ends with the future it wraps.
        assert!(!in_sandbox() && p.client().is_ok());
    }

    #[test]
    fn targets() {
        assert!(check_target("https://ap.example.ae/as4", false).is_ok());
        for bad in [
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "http://169.254.169.254/latest",
            "https://[64:ff9b::a9fe:a9fe]/",
            "https://u:p@ap.example.ae/",
            "ftp://ap.example.ae/",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(check_target(bad, false).is_err(), "{bad}");
        }
        assert!(check_target("http://127.0.0.1:8081/as4", true).is_ok());
    }

    /// The host has two addresses, and the first one drops every packet: the second one answers in time.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_dead_address_leaves_time_for_the_next_one() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let live = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = live.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = live.accept().await {
                let _ = s.read(&mut [0u8; 1024]).await;
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
            }
        });
        // A listener whose queue is full: the kernel drops further packets.
        let dead = SocketAddr::new("127.0.0.2".parse().unwrap(), live_addr.port());
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(dead).unwrap();
        let _full = socket.listen(1).unwrap();
        let mut waiting = vec![];
        while let Ok(s) = tokio::time::timeout(Duration::from_millis(300), tokio::net::TcpStream::connect(dead)).await {
            waiting.push(s.unwrap());
        }
        let http =
            builder(true, Duration::from_secs(4)).resolve_to_addrs("ap.test", &[dead, live_addr]).build().unwrap();
        let answer = http.get(format!("http://ap.test:{}/", live_addr.port())).send().await;
        assert_eq!(answer.expect("the living address").status().as_u16(), 200);
    }

    /// (A refused certificate: tests/sml_emulator.rs.)
    #[tokio::test]
    async fn a_failed_call_says_why_and_never_the_url() {
        let refused = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        for (public_only, url, reason) in [
            (false, format!("http://{refused}/hook?token=s3cret"), "Connection refused"),
            (false, format!("http://127.0.0.1:{silent_port}/s3cret"), "timed out"),
            (true, "http://localhost:1/s3cret".to_string(), "unknown host, or one without a public address"),
        ] {
            let http = client(!public_only, Duration::from_secs(1));
            let text = why(http.get(&url).send().await.unwrap_err());
            assert!(text.contains(reason) && !text.contains("s3cret"), "{url}: {text}");
        }
    }
}
