//! Outbound clients ignore HTTP_PROXY/HTTPS_PROXY: a proxy resolves the host itself, so a webhook or SMP host
//! that resolves to a private address would pass the public-only check. Its own binary: it sets the process
//! environment before anything else runs.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A listener that answers every request with 200 and counts them.
fn server() -> (u16, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            h.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        }
    });
    (port, hits)
}

#[tokio::test]
async fn outbound_clients_never_use_a_proxy_from_the_environment() {
    let (proxy, through_proxy) = server();
    let (target, direct) = server();
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        // Safety: the only test of this binary, before any other thread reads the environment.
        unsafe { std::env::set_var(name, format!("http://127.0.0.1:{proxy}")) };
    }
    let client = fiscenvo_asp::net::client(true, std::time::Duration::from_secs(5));
    let res = client.get(format!("http://127.0.0.1:{target}/")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!((direct.load(Ordering::SeqCst), through_proxy.load(Ordering::SeqCst)), (1, 0));
}
