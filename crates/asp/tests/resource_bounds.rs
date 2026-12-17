//! What one request may cost, whatever it carries: allocations while reading a document, request bodies held
//! in memory at once, database rows and connections, concurrency slots and connections kept by slow or
//! hostile clients; and outbound calls that never leave through an environment proxy. Each test measures the
//! resource itself (bytes allocated, bytes buffered, rows, pool connections, permits).
//!
//! The service parts need DATABASE_URL_TEST (an asp_test_* database) and are skipped when it is unset.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use fiscenvo_asp::ubl;

/// Counts the bytes each thread allocates (reallocations count their new size).
struct Counting;

thread_local! {
    static ALLOCATED: Cell<u64> = const { Cell::new(0) };
}

fn count(n: usize) {
    let _ = ALLOCATED.try_with(|a| a.set(a.get() + n as u64));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(l.size());
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        count(new);
        unsafe { System.realloc(p, l, new) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// What `f` allocates on this thread, in bytes.
fn allocated_by<T>(f: impl FnOnce() -> T) -> (T, u64) {
    let before = ALLOCATED.with(Cell::get);
    let out = f();
    (out, ALLOCATED.with(Cell::get) - before)
}

#[test]
fn nested_amounts_are_read_once_not_once_per_level() {
    // 120 amounts nested in each other around 1 MiB of digits: the amount check reads leaves only (the
    // structure check refuses the nesting), so the text is not copied once per level.
    let depth = 120;
    let digits = "1".repeat(1024 * 1024);
    let xml = format!(
        "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\" xmlns:cbc=\"urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2\">{}{digits}{}</Invoice>",
        "<cbc:PayableAmount currencyID=\"AED\">".repeat(depth),
        "</cbc:PayableAmount>".repeat(depth)
    );
    let (out, bytes) = allocated_by(|| ubl::parse(&xml));
    assert!(out.is_err());
    assert!(bytes < 16 * xml.len() as u64, "{} MiB allocated for a {} MiB document", bytes >> 20, xml.len() >> 20);
}

#[tokio::test]
async fn outbound_calls_never_go_through_a_proxy_from_the_environment() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    // A "proxy" that only counts who connects, and the real target.
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let proxied = Arc::new(AtomicU32::new(0));
    let seen = proxied.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = proxy.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    let (l, target) = common::bind().await;
    common::serve(l, axum::Router::new().route("/", axum::routing::get(|| async { "direct" })));
    // SAFETY: no other test in this binary reads these variables.
    unsafe {
        for v in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY"] {
            std::env::set_var(v, &proxy_url);
        }
    }
    let clients = [
        fiscenvo_asp::net::client(true, std::time::Duration::from_secs(5)),
        fiscenvo_asp::net::client(false, std::time::Duration::from_secs(5)),
    ];
    unsafe {
        for v in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY"] {
            std::env::remove_var(v);
        }
    }
    let answer = clients[0].get(&target).send().await.unwrap().text().await.unwrap();
    assert_eq!(answer, "direct");
    // The public-only client resolves the name itself (and refuses loopback) rather than handing it to a proxy.
    assert!(clients[1].get(target.replace("127.0.0.1", "localhost")).send().await.is_err());
    assert_eq!(proxied.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_dated_on_the_last_day_of_the_calendar_is_answered_not_dropped() {
    let env = need_db!(common::setup("rb_last_day").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let xml = common::invoice(1).replace("<cbc:IssueDate>2026-12-15<", "<cbc:IssueDate>9999-12-31<");
    let (code, v) = env.submit(&ka, &xml, None).await;
    assert!(code == 202 || code == 422, "{code} {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_secrets_and_unknown_key_ids_neither_lock_a_key_out_nor_leave_state() {
    let env = need_db!(common::setup_with("rb_auth", |c| c.rate_limit_per_minute = 5).await);
    let (_, key) = env.client("Victim", common::ALL).await;
    // The key id is not secret (it is logged and shown by /v1/me): somebody hammers it with wrong secrets.
    let id = key.split('_').nth(1).unwrap();
    let wrong = format!("fasp_{id}_{}", "0".repeat(64));
    for _ in 0..20 {
        assert_eq!(env.get(&wrong, "/v1/me").await.0, 401);
    }
    assert_eq!(env.get(&key, "/v1/me").await.0, 200, "the key's owner is not locked out");
    // Made-up key ids: refused, and nothing is kept for them, in the database or in memory.
    for i in 0..300u32 {
        assert_eq!(env.get(&format!("fasp_{i:012x}_{}", "a".repeat(64)), "/v1/me").await.0, 401);
    }
    assert_eq!(env.count("SELECT count(*) FROM rate_buckets").await, 1, "the owner's bucket only");
    assert!(env.st.local_limiter.len(fiscenvo_asp::now_secs()) <= 1);
    // The key's own limit still holds.
    let mut codes = vec![];
    for _ in 0..8 {
        codes.push(env.get(&key, "/v1/me").await.0);
    }
    assert!(codes.contains(&429) && !codes.contains(&401), "{codes:?}");
}

/// A raw connection that sends a request head declaring `length` bytes of body, then `send` bytes of it.
async fn partial_post(addr: &str, path: &str, length: usize, send: usize) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let host = addr.trim_start_matches("http://").split('/').next().unwrap();
    let mut s = tokio::net::TcpStream::connect(host).await.unwrap();
    let head =
        format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/xml\r\nContent-Length: {length}\r\n\r\n");
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(&vec![b'x'; send]).await.unwrap();
    s
}

/// The status line of what the server answers on `s` within `max` (None: nothing).
async fn status_within(s: &mut tokio::net::TcpStream, max: std::time::Duration) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(max, s.read(&mut buf)).await.ok()?.ok()?;
    String::from_utf8_lossy(&buf[..n]).lines().next().map(str::to_string)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_bodies_being_drained_hold_no_request_slot_and_are_cut_off() {
    let env = need_db!(
        common::setup_with("rb_drain", |c| {
            c.max_concurrent_requests = 2;
            c.cluster.header_read_timeout = std::time::Duration::from_secs(1);
        })
        .await
    );
    let (_, key) = env.client("Busy", common::ALL).await;
    // Two unauthenticated senders declare bodies over the limit (but within four times it) and trickle them.
    let over = env.st.cfg.max_document_bytes + 1;
    let mut slow = vec![];
    for _ in 0..2 {
        slow.push(partial_post(&env.api, "/v1/documents", over, 1024).await);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Every request slot is still free for clients.
    for _ in 0..3 {
        assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    }
    // The drain lasts HEADER_READ_TIMEOUT_SECS at most: then 413 and the connection closes.
    for s in &mut slow {
        let status = status_within(s, std::time::Duration::from_secs(5)).await;
        assert!(status.as_deref().is_some_and(|l| l.contains("413")), "{status:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_bodies_in_memory_at_once_stay_within_the_listener_budget() {
    let budget = 1 << 20;
    let env = need_db!(common::setup_with("rb_budget", |c| c.cluster.max_body_bytes_in_flight = budget).await);
    // One sender has 800 KiB of a body in; a second one's 800 KiB do not fit next to it: 503, retry later.
    let mut first = partial_post(&env.as4, "/as4", 900 << 10, 800 << 10).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut second = partial_post(&env.as4, "/as4", 900 << 10, 800 << 10).await;
    let status = status_within(&mut second, std::time::Duration::from_secs(5)).await;
    assert!(status.as_deref().is_some_and(|l| l.contains("503")), "{status:?}");
    // The first finishes and is answered (refused as garbage, not for want of room); its bytes come back.
    use tokio::io::AsyncWriteExt;
    first.write_all(&vec![b'x'; 100 << 10]).await.unwrap();
    let status = status_within(&mut first, std::time::Duration::from_secs(5)).await;
    assert!(status.as_deref().is_some_and(|l| !l.contains("503")), "{status:?}");
    let (code, _) = env.as4_post("application/xml", vec![b'x'; 900 << 10]).await;
    assert_ne!(code, 503);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_stops_reading_the_answer_is_cut_off_and_frees_its_connection() {
    use axum::routing::get;
    let endless = || async {
        let chunk = axum::body::Bytes::from(vec![b'x'; 64 * 1024]);
        axum::body::Body::from_stream(futures_util::stream::repeat_with(move || Ok::<_, std::io::Error>(chunk.clone())))
    };
    let app = axum::Router::new().route("/endless", get(endless)).route("/small", get(|| async { "ok" }));
    let limits = fiscenvo_asp::server::Limits {
        header_read_timeout: std::time::Duration::from_secs(1),
        max_connections: 64,
        max_connections_per_ip: 1,
        body_min_rate: 1000,
    };
    let metrics = std::sync::Arc::new(fiscenvo_asp::metrics::Metrics::default());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    common::serve_with(l, app, limits, metrics.clone());
    // The only connection this address may have asks for an endless answer and never reads it.
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    let mut stalled = sock.connect(addr).await.unwrap();
    use tokio::io::AsyncWriteExt;
    stalled.write_all(b"GET /endless HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    // Cut off after a second without progress: the address may connect again.
    let r = reqwest::get(format!("http://{addr}/small")).await;
    assert_eq!(r.map(|r| r.status().as_u16()).ok(), Some(200));
    assert!(metrics.slow_clients_cut.load(std::sync::atomic::Ordering::Relaxed) >= 1);
    drop(stalled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_exports_hold_no_database_connection_while_the_client_reads_and_are_capped_per_account() {
    use tokio::io::AsyncWriteExt;
    let env = need_db!(common::setup("rb_export").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &common::invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let src = uuid::Uuid::parse_str(d["id"].as_str().unwrap()).unwrap();
    // Large documents: an export no client buffer can hold.
    for _ in 0..16 {
        let id = uuid::Uuid::new_v4();
        let sealed = env.st.vault.seal(&format!("doc:{id}:payload"), &vec![b'x'; 1 << 20]);
        sqlx::query(
            "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, retain_until)
             SELECT $1, client_id, direction, 'rejected', fta_state, kind, number, $3, issue_date, sender, receiver, doctype, process, request_sha256, $2, $3, retain_until FROM documents WHERE id = $4",
        )
        .bind(id)
        .bind(sealed)
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(src)
        .execute(&env.st.db)
        .await
        .unwrap();
    }
    // An API replica on a pool of four connections.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .connect(&common::url_for("rb_export").unwrap().0)
        .await
        .unwrap();
    let st = fiscenvo_asp::AppState::with_pool((*env.st.cfg).clone(), pool.clone()).unwrap();
    let (l, api) = common::bind().await;
    // A listener patient with silent clients (a minute), so only the export itself can let go of anything.
    let patient =
        fiscenvo_asp::server::Limits { header_read_timeout: std::time::Duration::from_secs(60), ..common::limits() };
    common::serve_with(l, fiscenvo_asp::api_app(st.clone()), patient, st.metrics.clone());
    let day = |d: i64| (time::OffsetDateTime::now_utc() + time::Duration::days(d)).date().to_string();
    let path = format!("/v1/archive/export?from={}&to={}", day(-1), day(1));
    // Two exports whose client never reads.
    let mut stalled = vec![];
    for _ in 0..2 {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.set_recv_buffer_size(4096).unwrap();
        let mut s = sock.connect(api.trim_start_matches("http://").parse().unwrap()).await.unwrap();
        let head = format!("GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ka}\r\n\r\n");
        s.write_all(head.as_bytes()).await.unwrap();
        stalled.push(s);
    }
    // Once both have filled what the client side can buffer, they wait for it holding no connection.
    let mut in_use = usize::MAX;
    for _ in 0..120 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        in_use = pool.size() as usize - pool.num_idle();
        if in_use == 0 {
            break;
        }
    }
    assert_eq!(in_use, 0, "no connection held while exports wait for their client");
    // A third export of this account waits for one to end; the account and the others keep working.
    let third = env.http.get(format!("{api}{path}")).bearer_auth(&ka).send().await.unwrap();
    assert_eq!(third.status().as_u16(), 429);
    for k in [&ka, &kb, &ka, &kb] {
        let code = env.http.get(format!("{api}/v1/me")).bearer_auth(k).send().await.unwrap().status();
        assert_eq!(code.as_u16(), 200);
    }
    // When the readers go away the exports end and give their slots back.
    drop(stalled);
    env.until("export slots given back", async || {
        env.count("SELECT count(*) FROM quota_slots WHERE key LIKE 'export:%' AND expires_at > now()").await == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_that_fails_part_way_never_looks_complete() {
    let env = need_db!(common::setup("rb_export_cut").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &common::invoice(1), None).await;
    let src = uuid::Uuid::parse_str(d["id"].as_str().unwrap()).unwrap();
    // A later document whose stored payload cannot be opened.
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, retain_until, created_at)
         SELECT $1, client_id, direction, 'rejected', fta_state, kind, number, $2, issue_date, sender, receiver, doctype, process, request_sha256, '\\x00'::bytea, $2, retain_until, created_at + interval '1 second' FROM documents WHERE id = $3",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(src)
    .execute(&env.st.db)
    .await
    .unwrap();
    let day = |d: i64| (time::OffsetDateTime::now_utc() + time::Duration::days(d)).date().to_string();
    // Cut before the answer's head was written, or part-way through its body: never a complete answer.
    let res = env
        .http
        .get(format!("{}/v1/archive/export?from={}&to={}", env.api, day(-1), day(2)))
        .bearer_auth(&ka)
        .send()
        .await;
    if let Ok(res) = res {
        assert_eq!(res.status().as_u16(), 200);
        assert!(res.bytes().await.is_err(), "the stream is cut, not ended");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_accounts_pages_are_read_in_index_order_and_its_waiting_claims_are_capped() {
    let env = need_db!(common::setup("rb_pages").await);
    let (client, key) = env.client("Claims", common::ALL).await;
    // Lists without a direction and exports walk (client_id, created_at, id): no sort of the whole history.
    let mut tx = env.st.db.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off").execute(&mut *tx).await.unwrap();
    for sql in [
        "EXPLAIN SELECT id FROM documents WHERE client_id = $1 ORDER BY created_at DESC, id DESC LIMIT 50",
        "EXPLAIN SELECT id FROM documents WHERE client_id = $1 AND created_at >= now() - interval '1 year' AND (created_at, id) > (now() - interval '1 day', gen_random_uuid()) ORDER BY created_at, id LIMIT 1",
    ] {
        let plan: Vec<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(client).fetch_all(&mut *tx).await.unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains("documents_client_created") && !plan.contains("Sort"), "{plan}");
    }
    drop(tx);
    // Unverified claims: rows anyone with participants:write can add, at most 100 per account.
    let mut codes = vec![];
    for i in 0..101u64 {
        let body = serde_json::json!({ "identifier": format!("0235:1{:09}", 100_000_000 + i), "name": "Claimed" });
        codes.push(env.call(&key, reqwest::Method::POST, "/v1/participants", Some(body)).await.0);
    }
    assert!(codes[..100].iter().all(|c| *c == 201) && codes[100] == 409, "{codes:?}");
    assert_eq!(env.count("SELECT count(*) FROM participants").await, 100);
}

#[test]
fn behind_the_kubernetes_ingress_connections_are_limited_per_client_not_per_ingress_pod() {
    let read =
        |p: &str| std::fs::read_to_string(format!("{}/../../deploy/k8s/{p}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    // Every connection to a service comes from an ingress pod: the services' per-address cap must not bind.
    let config = read("config.yaml");
    let per_ip = config.lines().find_map(|l| l.trim().strip_prefix("MAX_CONNECTIONS_PER_IP: ")).unwrap();
    assert_eq!(
        per_ip.trim_matches('"').parse::<usize>().unwrap(),
        fiscenvo_asp::config::Cluster::default().max_connections
    );
    assert!(read("ingress.yaml").contains("nginx.ingress.kubernetes.io/limit-connections:"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_webhook_test_reveals_nothing_about_internal_names_and_is_rate_limited() {
    use reqwest::Method as M;
    let env = need_db!(common::setup_with("rb_hook_test", |c| c.allow_private_network = false).await);
    let (_, key) = env.client("Prober", common::ALL).await;
    let (hooks_only_client, hooks_only) = env.client("Hooks only", &["webhooks:write"]).await;
    let _ = hooks_only_client;
    let mut errors = vec![];
    // A name that resolves to a private address and one that resolves to nothing look the same.
    for url in ["https://localhost:9/hook", "https://no-such-host.invalid/hook"] {
        let (code, w) = env.call(&key, M::PUT, "/v1/webhook", Some(serde_json::json!({ "url": url }))).await;
        assert_eq!(code, 200, "{w}");
        let (code, v) = env.call(&key, M::POST, "/v1/webhook/test", None).await;
        assert_eq!(code, 200, "{v}");
        errors.push(v["error"].clone());
    }
    assert_eq!(errors[0], errors[1]);
    // A plain-http URL that reached the database some other way is never called.
    sqlx::query("UPDATE clients SET webhook_url = 'http://localhost:9/hook' WHERE name = 'Prober'")
        .execute(&env.st.db)
        .await
        .unwrap();
    let (_, v) = env.call(&key, M::POST, "/v1/webhook/test", None).await;
    assert!(v["error"].as_str().unwrap_or("").contains("https"), "{v}");
    // Each test call holds a request slot for up to the receiver's timeout: a few a minute per account.
    let mut codes = vec![];
    for _ in 0..8 {
        codes.push(env.call(&key, M::POST, "/v1/webhook/test", None).await.0);
    }
    assert!(codes.contains(&429), "{codes:?}");
    // Delivery history without documents:read shows no document data.
    let (code, w) =
        env.call(&hooks_only, M::PUT, "/v1/webhook", Some(serde_json::json!({ "url": "https://example.com/h" }))).await;
    assert_eq!(code, 200, "{w}");
    let event = uuid::Uuid::new_v4();
    let client: (uuid::Uuid,) =
        sqlx::query_as("SELECT id FROM clients WHERE name = 'Hooks only'").fetch_one(&env.st.db).await.unwrap();
    let body = serde_json::json!({ "id": event, "type": "document.received", "data": { "id": "x", "sender": "0235:1001234567" } });
    sqlx::query("INSERT INTO webhook_events (id, client_id, event, payload) VALUES ($1, $2, 'document.received', $3)")
        .bind(event)
        .bind(client.0)
        .bind(env.st.vault.seal(&format!("webhook:{event}"), body.to_string().as_bytes()))
        .execute(&env.st.db)
        .await
        .unwrap();
    let (code, v) = env.get(&hooks_only, "/v1/webhook/deliveries").await;
    assert_eq!(code, 200, "{v}");
    assert!(v["items"].as_array().unwrap().iter().all(|i| i["data"].is_null()), "{v}");
}
