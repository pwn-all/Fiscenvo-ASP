//! Outbound HTTP. Every call to an address someone else chose (SMP and SML answers, receiving access points,
//! CRL distribution points, webhook URLs) goes through one client whose resolver refuses non-public addresses
//! at connection time (so DNS rebinding cannot reach the private network), plus a check of literal-IP URLs
//! (which never reach a resolver). Bodies are read with a size cap. Private addresses are allowed only in the
//! test stage with ALLOW_PRIVATE_NETWORK=true.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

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
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|a| is_public(a.ip())).collect();
            if addrs.is_empty() {
                return Err("the host resolves to no public address".into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// A client builder for outbound calls: no redirects, the public-only resolver unless `allow_private`, and no proxy
/// from HTTP_PROXY/HTTPS_PROXY (a proxy resolves the host itself, past the public-only check).
pub fn builder(allow_private: bool, timeout: std::time::Duration) -> reqwest::ClientBuilder {
    let b = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .user_agent("Fiscenvo-ASP");
    if allow_private { b } else { b.dns_resolver(Arc::new(PublicOnly)) }
}

pub fn client(allow_private: bool, timeout: std::time::Duration) -> reqwest::Client {
    builder(allow_private, timeout).build().expect("outbound HTTP client")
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
    while let Some(chunk) = res.chunk().await.map_err(|e| e.without_url().to_string())? {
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

    #[tokio::test]
    async fn the_peppol_client_is_out_of_reach_inside_a_sandbox_scope() {
        let p = Peppol::new(client(false, std::time::Duration::from_secs(1)));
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
}
