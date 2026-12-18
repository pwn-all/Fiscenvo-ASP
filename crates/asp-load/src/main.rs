//! Load test for a running Fiscenvo-ASP (docs/DEPLOYMENT.md, "Load test"). Seller A submits N invoices to buyer
//! B through the client API (round-robin over the given API replicas, C at a time). Both clients get signed
//! webhooks here: B acknowledges each invoice as it arrives (so the MLS "AP" goes back at once); an invoice is
//! done end to end when A has heard that it is delivered (sent over AS4, stored by the receiving access point,
//! acknowledged, MLS back) and that corner 5 accepted its Tax Data Document. Prints documents per minute and
//! latencies.
//!
//!   asp-load --api http://127.0.0.1:18080,http://127.0.0.1:18081 --seller-key K --buyer-key K \
//!            --template invoice.xml --count 1000 --concurrency 32 --listen 0.0.0.0:18999 \
//!            --hook-base http://172.18.0.1:18999 [--timeout 900] [--retry-for 300]
//!
//! Each invoice is submitted under its own Idempotency-Key and retried under it (up to --retry-for seconds)
//! when the API does not answer or answers 5xx/429, as a client should; `distinct_documents` = `accepted`
//! shows that no retry created a second document.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

struct Args {
    mode: String,
    apis: Vec<String>,
    /// AS4 endpoints (inbound mode) and the access point certificate messages are encrypted to.
    as4: Vec<String>,
    ap_cert: Option<String>,
    /// The sending access point of the inbound test (a certificate the receiving AP trusts) and its key.
    peer: Option<(String, String)>,
    /// Ops listeners to read latency histograms from (before and after the run).
    metrics: Vec<String>,
    seller_key: String,
    buyer_key: String,
    template: String,
    count: usize,
    concurrency: usize,
    listen: String,
    hook_base: String,
    timeout: Duration,
    /// How long a submission is retried (same Idempotency-Key) while the API is unavailable.
    retry_for: Duration,
    /// Optional minimum interval between starting consecutive submissions (milliseconds).
    pace_ms: u64,
    /// Optional sustained duration (seconds): submit continuously until this duration elapses.
    duration: Option<Duration>,
    /// Optional path to write every accepted document ID (one per line) at the end of the run.
    dump_ids: Option<String>,
}

fn args() -> Result<Args, String> {
    let mut m: HashMap<String, String> = HashMap::new();
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().ok_or_else(|| format!("{k} needs a value"))?;
        m.insert(k.trim_start_matches('-').to_string(), v);
    }
    let get = |k: &str| m.get(k).cloned().ok_or_else(|| format!("--{k} is required"));
    let list = |k: &str| -> Vec<String> {
        m.get(k)
            .map(|v| v.split(',').filter(|s| !s.is_empty()).map(|s| s.trim_end_matches('/').to_string()).collect())
            .unwrap_or_default()
    };
    let mode = m.get("mode").cloned().unwrap_or_else(|| "e2e".into());
    let inbound = mode == "inbound";
    let duration = m
        .get("duration")
        .map(|d| d.parse::<u64>().map(Duration::from_secs).map_err(|_| "--duration is a number".to_string()))
        .transpose()?;
    let count = match m.get("count") {
        Some(c) => c.parse().map_err(|_| "--count is a number")?,
        None if duration.is_some() => 0,
        None => return Err("--count is required".into()),
    };
    Ok(Args {
        apis: list("api"),
        as4: list("as4"),
        ap_cert: m.get("ap-cert").cloned(),
        peer: m.get("peer-cert").cloned().zip(m.get("peer-key").cloned()),
        metrics: list("metrics"),
        seller_key: if inbound { String::new() } else { get("seller-key")? },
        buyer_key: if inbound { String::new() } else { get("buyer-key")? },
        template: std::fs::read_to_string(get("template")?).map_err(|e| e.to_string())?,
        count,
        concurrency: m.get("concurrency").map(|c| c.parse().unwrap_or(32)).unwrap_or(32),
        listen: m.get("listen").cloned().unwrap_or_else(|| "0.0.0.0:18999".into()),
        hook_base: if inbound { String::new() } else { get("hook-base")? },
        timeout: Duration::from_secs(m.get("timeout").map(|t| t.parse().unwrap_or(900)).unwrap_or(900)),
        retry_for: Duration::from_secs(m.get("retry-for").map(|t| t.parse().unwrap_or(300)).unwrap_or(300)),
        pace_ms: m.get("pace-ms").map(|p| p.parse().unwrap_or(0)).unwrap_or(0),
        duration,
        dump_ids: m.get("dump-ids").cloned(),
        mode,
    })
}

#[derive(Default)]
struct Doc {
    submitted: Option<Instant>,
    delivered: bool,
    fta_accepted: bool,
    done: Option<Instant>,
}

#[derive(Clone)]
struct Shared {
    docs: Arc<Mutex<HashMap<String, Doc>>>,
    secrets: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    http: reqwest::Client,
    apis: Arc<Vec<String>>,
    buyer_key: Arc<String>,
    acks: Arc<Mutex<u64>>,
    bad_signatures: Arc<Mutex<u64>>,
}

async fn hook(
    State(s): State<Shared>,
    Path(who): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    // No secret yet (the webhook is being set up) or a wrong one: refused, and nothing acted upon.
    let secret = s.secrets.lock().unwrap().get(&who).cloned().unwrap_or_default();
    let sig = headers.get("X-ASP-Signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    if !fiscenvo_asp::crypto::verify_webhook(&secret, sig, &body, now, 300) {
        *s.bad_signatures.lock().unwrap() += 1;
        return (StatusCode::UNAUTHORIZED, "bad signature");
    }
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let d = &v["data"];
    // Only a document id goes into a URL.
    let Some(id) = d["id"].as_str().and_then(|i| uuid::Uuid::parse_str(i).ok()).map(|i| i.to_string()) else {
        return (StatusCode::OK, "ok");
    };
    match (who.as_str(), v["type"].as_str()) {
        ("buyer", Some("document.received")) => {
            // Spread over the API replicas by the document id.
            let api = s.apis[id.bytes().map(usize::from).sum::<usize>() % s.apis.len()].clone();
            let (http, key, acks) = (s.http.clone(), s.buyer_key.clone(), s.acks.clone());
            tokio::spawn(async move {
                // Long enough to outlast an API host that is down (multi-host fault tests).
                let mut wait = Duration::from_millis(500);
                for _ in 0..60 {
                    match http
                        .post(format!("{api}/v1/documents/{id}/acknowledge"))
                        .bearer_auth(key.as_str())
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => {
                            *acks.lock().unwrap() += 1;
                            return;
                        }
                        _ => {
                            tokio::time::sleep(wait).await;
                            wait = (wait * 2).min(Duration::from_secs(5));
                        }
                    }
                }
            });
        }
        ("seller", Some("document.updated")) => {
            let mut docs = s.docs.lock().unwrap();
            let e = docs.entry(id).or_default();
            e.delivered |= d["state"] == "delivered";
            e.fta_accepted |= d["fta_state"] == "accepted";
            if e.delivered && e.fta_accepted && e.done.is_none() {
                e.done = Some(Instant::now());
            }
        }
        _ => {}
    }
    (StatusCode::OK, "ok")
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

#[tokio::main]
async fn main() {
    let a = match args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let http = reqwest::Client::builder().pool_max_idle_per_host(a.concurrency).build().unwrap();
    let before = scrape(&http, &a.metrics).await;
    if a.mode == "inbound" {
        let mut summary = inbound(&a, &http).await;
        summary["stages"] = stages(&before, &scrape(&http, &a.metrics).await);
        println!("{summary}");
        return;
    }
    let s = Shared {
        docs: Default::default(),
        secrets: Default::default(),
        http: http.clone(),
        apis: Arc::new(a.apis.clone()),
        buyer_key: Arc::new(a.buyer_key.clone()),
        acks: Default::default(),
        bad_signatures: Default::default(),
    };
    let l = tokio::net::TcpListener::bind(&a.listen).await.expect("listen");
    let app = axum::Router::new().route("/hook/{who}", axum::routing::post(hook)).with_state(s.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    for (who, key) in [("seller", &a.seller_key), ("buyer", &a.buyer_key)] {
        let r: Value = http
            .put(format!("{}/v1/webhook", a.apis[0]))
            .bearer_auth(key)
            .json(&json!({ "url": format!("{}/hook/{who}", a.hook_base) }))
            .send()
            .await
            .expect("webhook")
            .json()
            .await
            .expect("webhook answer");
        let secret = r["secret"].as_str().unwrap_or_else(|| panic!("webhook for {who}: {r}"));
        s.secrets.lock().unwrap().insert(who.into(), secret.as_bytes().to_vec());
    }
    let template = Arc::new(a.template.clone());
    let sem = Arc::new(tokio::sync::Semaphore::new(a.concurrency));
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let submit_lat = Arc::new(Mutex::new(Vec::<f64>::new()));
    let submit_retries = Arc::new(Mutex::new(0u64));
    let retry_for = a.retry_for;
    let t0 = Instant::now();
    let stop_at = a.duration.map(|d| t0 + d);
    let progress_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress_handle = if a.duration.is_some() {
        let (s, lat, retries, errors, stop) =
            (s.clone(), submit_lat.clone(), submit_retries.clone(), errors.clone(), progress_stop.clone());
        Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let accepted = lat.lock().unwrap().len();
                let done =
                    s.docs.lock().unwrap().values().filter(|d| d.done.is_some() && d.submitted.is_some()).count();
                let ret = *retries.lock().unwrap();
                let err = errors.lock().unwrap().len();
                eprintln!(
                    "progress t={:.0}s accepted={} done={} in_flight={} retries={} errors={}",
                    t0.elapsed().as_secs_f64(),
                    accepted,
                    done,
                    accepted.saturating_sub(done),
                    ret,
                    err
                );
            }
        }))
    } else {
        None
    };
    let mut tasks = tokio::task::JoinSet::new();
    let mut i = 0usize;
    let pace = Duration::from_millis(a.pace_ms);
    let mut next_tick = t0;
    loop {
        if let Some(end) = stop_at {
            if Instant::now() >= end {
                break;
            }
        } else if i >= a.count {
            break;
        }
        if !pace.is_zero() {
            let now = Instant::now();
            if next_tick > now {
                tokio::time::sleep_until(tokio::time::Instant::from_std(next_tick)).await;
            } else if now.duration_since(next_tick) > Duration::from_secs(5) {
                next_tick = now;
            }
            next_tick += pace;
        }
        let permit = sem.clone().acquire_owned().await.unwrap();
        if let Some(end) = stop_at
            && Instant::now() >= end
        {
            drop(permit);
            break;
        }
        let (http, s, template, errors, lat) =
            (http.clone(), s.clone(), template.clone(), errors.clone(), submit_lat.clone());
        let api = a.apis[i % a.apis.len()].clone();
        i += 1;
        let key = a.seller_key.clone();
        let retries = submit_retries.clone();
        tasks.spawn(async move {
            let xml = template
                .replace("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", &uuid::Uuid::new_v4().to_string())
                .replace("INV-2026-0001", &format!("LOAD-{}", uuid::Uuid::new_v4().simple()));
            // Like a careful client: one Idempotency-Key per invoice, and a lost answer or an unavailable API
            // (a host down) is retried under it, so the invoice is accepted exactly once.
            let idem = uuid::Uuid::new_v4().to_string();
            let started = Instant::now();
            let mut wait = Duration::from_millis(500);
            loop {
                let res = http
                    .post(format!("{api}/v1/documents"))
                    .bearer_auth(&key)
                    .header("Content-Type", "application/xml")
                    .header("Idempotency-Key", &idem)
                    .timeout(Duration::from_secs(60))
                    .body(xml.clone())
                    .send()
                    .await;
                let failure = match res {
                    Ok(r) if matches!(r.status().as_u16(), 200 | 202) => {
                        let v: Value = r.json().await.unwrap_or(Value::Null);
                        lat.lock().unwrap().push(started.elapsed().as_secs_f64());
                        let id = v["id"].as_str().unwrap_or("").to_string();
                        s.docs.lock().unwrap().entry(id).or_default().submitted = Some(started);
                        break;
                    }
                    Ok(r) if r.status().is_server_error() || r.status().as_u16() == 429 => {
                        format!("HTTP {} {}", r.status(), r.text().await.unwrap_or_default())
                    }
                    Ok(r) => {
                        let line = format!("HTTP {} {}", r.status(), r.text().await.unwrap_or_default());
                        errors.lock().unwrap().push(line);
                        break;
                    }
                    Err(e) => e.to_string(),
                };
                if started.elapsed() > retry_for {
                    errors.lock().unwrap().push(failure);
                    break;
                }
                *retries.lock().unwrap() += 1;
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(5));
            }
            drop(permit);
        });
        while tasks.try_join_next().is_some() {}
    }
    let submitted_total = i;
    while tasks.join_next().await.is_some() {}
    let submit_secs = t0.elapsed().as_secs_f64();
    let accepted = submit_lat.lock().unwrap().len();
    eprintln!("submitted {accepted}/{submitted_total} in {submit_secs:.1} s; waiting for end-to-end completion");
    let deadline = Instant::now() + a.timeout;
    loop {
        let done = s.docs.lock().unwrap().values().filter(|d| d.done.is_some() && d.submitted.is_some()).count();
        if done >= accepted || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    progress_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(h) = progress_handle {
        h.abort();
    }
    let docs = std::mem::take(&mut *s.docs.lock().unwrap());
    if let Some(path) = &a.dump_ids {
        let mut ids: Vec<&str> = docs.iter().filter(|(_, d)| d.submitted.is_some()).map(|(k, _)| k.as_str()).collect();
        ids.sort_unstable();
        std::fs::write(path, ids.join("\n") + "\n").expect("dump-ids");
    }
    let mut e2e: Vec<f64> =
        docs.values().filter_map(|d| Some(d.done?.duration_since(d.submitted?).as_secs_f64())).collect();
    e2e.sort_by(f64::total_cmp);
    let last = docs.values().filter_map(|d| d.done).max().map(|t| t.duration_since(t0).as_secs_f64()).unwrap_or(0.0);
    let mut sl = submit_lat.lock().unwrap().clone();
    sl.sort_by(f64::total_cmp);
    let errs = std::mem::take(&mut *errors.lock().unwrap());
    let summary = json!({
        "count": submitted_total, "concurrency": a.concurrency, "api_replicas": a.apis.len(),
        "accepted": accepted, "distinct_documents": docs.len(), "submit_retries": *submit_retries.lock().unwrap(),
        "submit_errors": errs.len(), "first_errors": errs.iter().take(3).collect::<Vec<_>>(),
        "submit_seconds": submit_secs, "submit_per_minute": accepted as f64 / submit_secs * 60.0,
        "submit_latency_p50": pct(&sl, 0.5), "submit_latency_p95": pct(&sl, 0.95),
        "completed_end_to_end": e2e.len(), "end_to_end_seconds": last,
        "documents_per_minute_end_to_end": if last > 0.0 { e2e.len() as f64 / last * 60.0 } else { 0.0 },
        "e2e_latency_p50": pct(&e2e, 0.5), "e2e_latency_p95": pct(&e2e, 0.95), "e2e_latency_max": pct(&e2e, 1.0),
        "acknowledged_by_buyer": *s.acks.lock().unwrap(), "bad_webhook_signatures": *s.bad_signatures.lock().unwrap(),
    });
    let mut summary = summary;
    // Let the last jobs (the receiver's reports, MLS) finish before reading the stage latencies.
    tokio::time::sleep(Duration::from_secs(3)).await;
    summary["stages"] = stages(&before, &scrape(&http, &a.metrics).await);
    println!("{summary}");
    if e2e.len() < accepted {
        std::process::exit(1);
    }
}

/// Histogram buckets summed over every ops listener: (series name with labels but `le`, upper bound) -> count.
type Buckets = HashMap<(String, String), f64>;

async fn scrape(http: &reqwest::Client, urls: &[String]) -> Buckets {
    let mut out = Buckets::new();
    for u in urls {
        let Ok(r) = http.get(format!("{u}/metrics")).timeout(Duration::from_secs(5)).send().await else { continue };
        let Ok(text) = r.text().await else { continue };
        for line in text.lines().filter(|l| l.contains("_bucket{")) {
            let Some((series, value)) = line.rsplit_once(' ') else { continue };
            let Some((name, labels)) = series.split_once('{') else { continue };
            let labels = labels.trim_end_matches('}');
            let (mut le, mut rest) = (String::new(), Vec::new());
            for kv in labels.split(',').filter(|s| !s.is_empty()) {
                match kv.split_once('=') {
                    Some(("le", v)) => le = v.trim_matches('"').to_string(),
                    _ => rest.push(kv),
                }
            }
            let key = format!("{}{{{}}}", name.trim_end_matches("_bucket"), rest.join(","));
            *out.entry((key, le)).or_default() += value.parse::<f64>().unwrap_or(0.0);
        }
    }
    out
}

/// p50/p95/p99 per histogram over the run (after minus before), interpolated inside buckets as Prometheus'
/// histogram_quantile does.
fn stages(before: &Buckets, after: &Buckets) -> Value {
    let mut series: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    for ((name, le), v) in after {
        let d = v - before.get(&(name.clone(), le.clone())).copied().unwrap_or(0.0);
        let bound = if le == "+Inf" { f64::INFINITY } else { le.parse().unwrap_or(f64::INFINITY) };
        series.entry(name.clone()).or_default().push((bound, d));
    }
    let mut out = serde_json::Map::new();
    for (name, mut b) in series {
        b.sort_by(|x, y| x.0.total_cmp(&y.0));
        let total = b.last().map(|x| x.1).unwrap_or(0.0);
        if total <= 0.0 {
            continue;
        }
        let q = |p: f64| {
            let rank = p * total;
            let (mut lo, mut below) = (0.0, 0.0);
            for (bound, cum) in &b {
                if *cum >= rank {
                    if bound.is_infinite() {
                        return lo;
                    }
                    let inside = cum - below;
                    return if inside > 0.0 { lo + (bound - lo) * (rank - below) / inside } else { *bound };
                }
                (lo, below) = (*bound, *cum);
            }
            lo
        };
        out.insert(name, json!({ "count": total, "p50": q(0.5), "p95": q(0.95), "p99": q(0.99) }));
    }
    Value::Object(out)
}

/// Inbound AS4 throughput: N signed, encrypted messages from a test access point to the given AS4 endpoints
/// (built before the clock starts), C at a time; counts signed receipts.
async fn inbound(a: &Args, http: &reqwest::Client) -> Value {
    use peppol::as4::{self, UserMessage};
    use peppol::sbdh::{self, Header, Id};
    let ap = peppol::cert::Cert::from_pem(&std::fs::read_to_string(a.ap_cert.as_ref().expect("--ap-cert")).unwrap())
        .unwrap();
    let peer = Arc::new(match &a.peer {
        Some((c, k)) => peppol::cert::Credentials::from_pem(
            &std::fs::read_to_string(c).unwrap(),
            &std::fs::read_to_string(k).unwrap(),
        )
        .expect("--peer-cert / --peer-key"),
        None => peppol::testpki::self_signed_credentials("POP000555"),
    });
    let (ap, template) = (Arc::new(ap), Arc::new(a.template.clone()));
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(4);
    let per = a.count.div_ceil(threads);
    let built: Vec<(String, Vec<u8>)> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads)
            .map(|t| {
                let (ap, peer, template) = (ap.clone(), peer.clone(), template.clone());
                sc.spawn(move || {
                    (t * per..((t + 1) * per).min(a.count))
                        .map(|_| {
                            let xml = template.replace("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", &uuid::Uuid::new_v4().to_string());
                            let h = Header {
                                sender: Id::participant("0235:1001234567"),
                                receiver: Id::participant("0235:1007654321"),
                                document_type: Id::new(
                                    "peppol-doctype-wildcard",
                                    "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
                                ),
                                process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
                                instance_id: uuid::Uuid::new_v4().to_string(),
                                standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
                                type_version: "2.1".into(),
                                doc_type: "Invoice".into(),
                                created: "2026-12-16T10:00:00Z".into(),
                                country_c1: Some("AE".into()),
                                mls_to: None,
                                mls_type: None,
                            };
                            let meta = UserMessage {
                                message_id: as4::new_id("load.test"),
                                timestamp: as4::now(),
                                conversation_id: uuid::Uuid::new_v4().to_string(),
                                from_party: String::new(),
                                to_party: String::new(),
                                service: h.process.value.clone(),
                                service_type: h.process.scheme.clone(),
                                action: h.document_type.uri(),
                                original_sender: h.sender.clone(),
                                final_recipient: h.receiver.clone(),
                            };
                            let sbd = sbdh::wrap(&h, &xml);
                            let m = as4::build_user_message(&peer, &ap, &meta, sbd.as_bytes(), "load.test").unwrap();
                            (m.content_type, m.body)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let sem = Arc::new(tokio::sync::Semaphore::new(a.concurrency));
    let lat = Arc::new(Mutex::new(Vec::<f64>::new()));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let t0 = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for (i, (ct, body)) in built.into_iter().enumerate() {
        let permit = sem.clone().acquire_owned().await.unwrap();
        let (http, lat, failures) = (http.clone(), lat.clone(), failures.clone());
        let url = a.as4[i % a.as4.len()].clone();
        tasks.spawn(async move {
            let started = Instant::now();
            let r = http.post(url).header("Content-Type", ct).body(body).send().await;
            let outcome = match r {
                Ok(r) => {
                    let code = r.status().as_u16();
                    match r.text().await {
                        Ok(t) if t.contains("eb:Receipt") => Ok(()),
                        Ok(t) => Err(format!("HTTP {code} {}", t.chars().take(120).collect::<String>())),
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(e.to_string()),
            };
            match outcome {
                Ok(()) => lat.lock().unwrap().push(started.elapsed().as_secs_f64()),
                Err(e) => failures.lock().unwrap().push(format!("#{i}: {e}")),
            }
            drop(permit);
        });
    }
    while tasks.join_next().await.is_some() {}
    let secs = t0.elapsed().as_secs_f64();
    let mut l = lat.lock().unwrap().clone();
    l.sort_by(f64::total_cmp);
    json!({
        "mode": "inbound", "count": a.count, "concurrency": a.concurrency, "ap_replicas": a.as4.len(),
        "receipts": l.len(), "failures": failures.lock().unwrap().len(),
        "first_failures": failures.lock().unwrap().iter().take(3).cloned().collect::<Vec<_>>(), "seconds": secs,
        "messages_per_minute": l.len() as f64 / secs * 60.0,
        "latency_p50": pct(&l, 0.5), "latency_p95": pct(&l, 0.95), "latency_p99": pct(&l, 0.99),
    })
}
