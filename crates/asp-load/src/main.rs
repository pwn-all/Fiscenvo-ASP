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
//! Modes:
//!   --mode e2e (default): end-to-end submission, delivery, buyer ack, and FTA TDD confirmation.
//!   --mode inbound: signed, encrypted AS4 messages to AP replicas with cryptographic receipt verification.
//!   --mode verify-evidence: fetches /v1/documents/{id}/evidence and cryptographically verifies XMLDSig,
//!                           eb:RefToMessageId, and NonRepudiationInformation SHA-256 digests.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

struct Template {
    name: String,
    xml: String,
}

struct Args {
    mode: String,
    apis: Vec<String>,
    as4: Vec<String>,
    ap_cert: Option<String>,
    c5_cert: Option<String>,
    peer: Option<(String, String)>,
    metrics: Vec<String>,
    seller_key: String,
    buyer_key: String,
    seller_webhook_secret: Option<String>,
    buyer_webhook_secret: Option<String>,
    templates: Vec<Template>,
    count: usize,
    concurrency: usize,
    listen: String,
    hook_base: String,
    timeout: Duration,
    retry_for: Duration,
    pace_ms: u64,
    duration: Option<Duration>,
    dump_ids: Option<String>,
    events_out: Option<String>,
    ids_path: Option<String>,
    ack_delay_ms: u64,
    no_ack: bool,
    no_webhook_setup: bool,
}

fn load_templates(m: &HashMap<String, String>) -> Result<Vec<Template>, String> {
    let mut paths = Vec::new();
    if let Some(list) = m.get("templates") {
        for p in list.split(',').filter(|s| !s.is_empty()) {
            paths.push(p.to_string());
        }
    } else if let Some(p) = m.get("template") {
        paths.push(p.clone());
    } else {
        return Err("--template or --templates is required".into());
    }
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let name = std::path::Path::new(&p).file_stem().and_then(|s| s.to_str()).unwrap_or(&p).to_string();
        let xml = std::fs::read_to_string(&p).map_err(|e| format!("{p}: {e}"))?;
        out.push(Template { name, xml });
    }
    Ok(out)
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
    let verify_ev = mode == "verify-evidence";
    let duration = m
        .get("duration")
        .map(|d| d.parse::<u64>().map(Duration::from_secs).map_err(|_| "--duration is a number".to_string()))
        .transpose()?;
    let count = match m.get("count") {
        Some(c) => c.parse().map_err(|_| "--count is a number")?,
        None if duration.is_some() || verify_ev => 0,
        None => return Err("--count is required".into()),
    };
    let no_ack = m.get("no-ack").is_some_and(|v| v == "1" || v == "true");
    let no_webhook_setup = m.get("no-webhook-setup").is_some_and(|v| v == "1" || v == "true");
    let seller_webhook_secret = m.get("seller-webhook-secret").cloned();
    let buyer_webhook_secret = m.get("buyer-webhook-secret").cloned();
    if !inbound && !verify_ev && no_webhook_setup {
        if seller_webhook_secret.as_deref().is_none_or(str::is_empty) {
            return Err("--seller-webhook-secret is required when --no-webhook-setup is set".into());
        }
        if !no_ack && buyer_webhook_secret.as_deref().is_none_or(str::is_empty) {
            return Err("--buyer-webhook-secret is required when --no-webhook-setup is set without --no-ack".into());
        }
    }
    if inbound && count == 0 {
        return Err("--count must be > 0 in inbound mode".into());
    }
    Ok(Args {
        apis: list("api"),
        as4: list("as4"),
        ap_cert: m.get("ap-cert").cloned(),
        c5_cert: m.get("c5-cert").cloned(),
        peer: m.get("peer-cert").cloned().zip(m.get("peer-key").cloned()),
        metrics: list("metrics"),
        seller_key: if inbound { String::new() } else { get("seller-key")? },
        buyer_key: if inbound || verify_ev { String::new() } else { get("buyer-key")? },
        seller_webhook_secret,
        buyer_webhook_secret,
        templates: if verify_ev { Vec::new() } else { load_templates(&m)? },
        count,
        concurrency: m.get("concurrency").map(|c| c.parse().unwrap_or(32)).unwrap_or(32),
        listen: m.get("listen").cloned().unwrap_or_else(|| "0.0.0.0:18999".into()),
        hook_base: if inbound || verify_ev { String::new() } else { get("hook-base")? },
        timeout: Duration::from_secs(m.get("timeout").map(|t| t.parse().unwrap_or(900)).unwrap_or(900)),
        retry_for: Duration::from_secs(m.get("retry-for").map(|t| t.parse().unwrap_or(300)).unwrap_or(300)),
        pace_ms: m.get("pace-ms").map(|p| p.parse().unwrap_or(0)).unwrap_or(0),
        duration,
        dump_ids: m.get("dump-ids").cloned(),
        events_out: m.get("events-out").cloned(),
        ids_path: m.get("ids").cloned(),
        ack_delay_ms: m.get("ack-delay-ms").map(|p| p.parse().unwrap_or(0)).unwrap_or(0),
        no_ack,
        no_webhook_setup,
        mode,
    })
}

/// Replaces the first `<cbc:UUID>...</cbc:UUID>` and first `<cbc:ID>...</cbc:ID>` in a UBL Invoice or CreditNote.
fn fresh_ubl(template: &str) -> String {
    let mut out = template.to_string();
    let uid = uuid::Uuid::new_v4().to_string();
    if let (Some(s), Some(e)) = (out.find("<cbc:UUID>"), out.find("</cbc:UUID>")) {
        out.replace_range(s + "<cbc:UUID>".len()..e, &uid);
    }
    let doc_id = format!("LOAD-{}", uuid::Uuid::new_v4().simple());
    if let (Some(s), Some(e)) = (out.find("<cbc:ID>"), out.find("</cbc:ID>")) {
        out.replace_range(s + "<cbc:ID>".len()..e, &doc_id);
    }
    out
}

#[derive(Default)]
struct Doc {
    submitted: Option<Instant>,
    accepted: Option<Instant>,
    delivered: bool,
    fta_accepted: bool,
    done: Option<Instant>,
    template: String,
    retries: u64,
    first_error: Option<String>,
}

#[derive(Default)]
struct ClientErrors {
    http_429: u64,
    http_5xx: u64,
    http_4xx: u64,
    transport: u64,
}

#[derive(Clone)]
struct Shared {
    docs: Arc<Mutex<HashMap<String, Doc>>>,
    secrets: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    http: reqwest::Client,
    apis: Arc<Vec<String>>,
    buyer_key: Arc<String>,
    buyer_received: Arc<Mutex<HashSet<String>>>,
    acks: Arc<Mutex<u64>>,
    ack_failures: Arc<Mutex<u64>>,
    bad_signatures: Arc<Mutex<u64>>,
    ack_delay_ms: u64,
    no_ack: bool,
}

#[derive(Deserialize, Default)]
struct HookBody {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    data: HookData,
}

#[derive(Deserialize, Default)]
struct HookData {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    fta_state: Option<String>,
}

async fn hook(
    State(s): State<Shared>,
    Path(who): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    let secret = s.secrets.lock().unwrap().get(&who).cloned().unwrap_or_default();
    let sig = headers.get("X-ASP-Signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    if !fiscenvo_asp::crypto::verify_webhook(&secret, sig, &body, now, 300) {
        *s.bad_signatures.lock().unwrap() += 1;
        return (StatusCode::UNAUTHORIZED, "bad signature");
    }
    let Ok(Json(payload)) = Json::<HookBody>::from_bytes(&body) else {
        return (StatusCode::OK, "ok");
    };
    let Some(id) = payload.data.id.as_deref().and_then(|i| uuid::Uuid::parse_str(i).ok()).map(|i| i.to_string()) else {
        return (StatusCode::OK, "ok");
    };
    match (who.as_str(), payload.kind.as_deref()) {
        ("buyer", Some("document.received")) => {
            let first = s.buyer_received.lock().unwrap().insert(id.clone());
            if first && !s.no_ack {
                let api = s.apis[id.bytes().map(usize::from).sum::<usize>() % s.apis.len()].clone();
                let (http, key, acks, ack_failures, delay) =
                    (s.http.clone(), s.buyer_key.clone(), s.acks.clone(), s.ack_failures.clone(), s.ack_delay_ms);
                tokio::spawn(async move {
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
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
                    *ack_failures.lock().unwrap() += 1;
                });
            }
        }
        ("seller", Some("document.updated")) => {
            let mut docs = s.docs.lock().unwrap();
            let e = docs.entry(id).or_default();
            e.delivered |= payload.data.state.as_deref() == Some("delivered");
            e.fta_accepted |= payload.data.fta_state.as_deref() == Some("accepted");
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
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(a.concurrency)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    if a.mode == "verify-evidence" {
        let out = verify_evidence(&a, &http).await;
        println!("{out}");
        let total = out["total"].as_u64().unwrap_or(0);
        let verified = out["cryptographically_verified"].as_u64().unwrap_or(0);
        let bad = out["missing_or_invalid"].as_u64().unwrap_or(1);
        let panics = out["task_panics"].as_u64().unwrap_or(0);
        if total == 0 || bad > 0 || verified < total || panics > 0 {
            std::process::exit(1);
        }
        return;
    }
    let before = scrape(&http, &a.metrics).await;
    if a.mode == "inbound" {
        let mut summary = inbound(&a, &http).await;
        let after = scrape(&http, &a.metrics).await;
        summary["stages"] = stages(&before.buckets, &after.buckets);
        summary["counters"] = counter_deltas(&before.counters, &after.counters);
        println!("{summary}");
        let count = summary["count"].as_u64().unwrap_or(0);
        let verified = summary["receipts_verified_cryptographically"].as_u64().unwrap_or(0);
        let failures = summary["failures"].as_u64().unwrap_or(1);
        let panics = summary["task_panics"].as_u64().unwrap_or(0);
        if count == 0 || failures > 0 || verified < count || panics > 0 {
            std::process::exit(1);
        }
        return;
    }
    let s = Shared {
        docs: Default::default(),
        secrets: Default::default(),
        http: http.clone(),
        apis: Arc::new(a.apis.clone()),
        buyer_key: Arc::new(a.buyer_key.clone()),
        buyer_received: Default::default(),
        acks: Default::default(),
        ack_failures: Default::default(),
        bad_signatures: Default::default(),
        ack_delay_ms: a.ack_delay_ms,
        no_ack: a.no_ack,
    };
    let l = tokio::net::TcpListener::bind(&a.listen).await.expect("listen");
    let app = axum::Router::new()
        .route("/hook/{who}", axum::routing::post(hook))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(s.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    if !a.no_webhook_setup {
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
    } else {
        if let Some(secret) = &a.seller_webhook_secret {
            s.secrets.lock().unwrap().insert("seller".into(), secret.as_bytes().to_vec());
        }
        if let Some(secret) = &a.buyer_webhook_secret {
            s.secrets.lock().unwrap().insert("buyer".into(), secret.as_bytes().to_vec());
        }
    }
    let templates = Arc::new(a.templates);
    let sem = Arc::new(tokio::sync::Semaphore::new(a.concurrency));
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let client_errors = Arc::new(Mutex::new(ClientErrors::default()));
    let submit_lat = Arc::new(Mutex::new(Vec::<f64>::new()));
    let submit_retries = Arc::new(Mutex::new(0u64));
    let first_attempt_ok = Arc::new(Mutex::new(0u64));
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
    let mut task_panics = 0u64;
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
        let (http, s, templates, task_errors, ce, lat, fa_ok) = (
            http.clone(),
            s.clone(),
            templates.clone(),
            errors.clone(),
            client_errors.clone(),
            submit_lat.clone(),
            first_attempt_ok.clone(),
        );
        let api = a.apis[i % a.apis.len()].clone();
        let tmpl_idx = i % templates.len();
        i += 1;
        let key = a.seller_key.clone();
        let retries = submit_retries.clone();
        tasks.spawn(async move {
            let tmpl = &templates[tmpl_idx];
            let xml = fresh_ubl(&tmpl.xml);
            let tmpl_name = tmpl.name.clone();
            let idem = uuid::Uuid::new_v4().to_string();
            let started = Instant::now();
            let mut wait = Duration::from_millis(500);
            let mut local_retries = 0u64;
            let mut first_err: Option<String> = None;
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
                        let now = Instant::now();
                        lat.lock().unwrap().push(now.duration_since(started).as_secs_f64());
                        if local_retries == 0 {
                            *fa_ok.lock().unwrap() += 1;
                        }
                        let id = v["id"].as_str().unwrap_or("").to_string();
                        let mut docs = s.docs.lock().unwrap();
                        let e = docs.entry(id).or_default();
                        e.submitted = Some(started);
                        e.accepted = Some(now);
                        e.template = tmpl_name;
                        e.retries = local_retries;
                        e.first_error = first_err;
                        break;
                    }
                    Ok(r) if r.status().as_u16() == 429 => {
                        ce.lock().unwrap().http_429 += 1;
                        let code = r.status();
                        let txt = r.text().await.unwrap_or_default();
                        format!("HTTP {code} {txt}")
                    }
                    Ok(r) if r.status().is_server_error() => {
                        ce.lock().unwrap().http_5xx += 1;
                        let code = r.status();
                        let txt = r.text().await.unwrap_or_default();
                        format!("HTTP {code} {txt}")
                    }
                    Ok(r) => {
                        ce.lock().unwrap().http_4xx += 1;
                        let line = format!("HTTP {} {}", r.status(), r.text().await.unwrap_or_default());
                        task_errors.lock().unwrap().push(line);
                        break;
                    }
                    Err(e) => {
                        ce.lock().unwrap().transport += 1;
                        e.to_string()
                    }
                };
                if first_err.is_none() {
                    first_err = Some(failure.chars().take(80).collect());
                }
                if retry_for.is_zero() || started.elapsed() > retry_for {
                    task_errors.lock().unwrap().push(failure);
                    break;
                }
                local_retries += 1;
                *retries.lock().unwrap() += 1;
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(5));
            }
            drop(permit);
        });
        while let Some(res) = tasks.try_join_next() {
            if res.is_err() {
                task_panics += 1;
                errors.lock().unwrap().push("worker task panicked".into());
            }
        }
    }
    let submitted_total = i;
    while let Some(res) = tasks.join_next().await {
        if res.is_err() {
            task_panics += 1;
            errors.lock().unwrap().push("worker task panicked".into());
        }
    }
    let submit_secs = t0.elapsed().as_secs_f64();
    let accepted = submit_lat.lock().unwrap().len();
    eprintln!("submitted {accepted}/{submitted_total} in {submit_secs:.1} s; waiting for end-to-end completion");
    let deadline = Instant::now() + a.timeout;
    loop {
        let (done, fta_ok) = {
            let docs = s.docs.lock().unwrap();
            let done = docs.values().filter(|d| d.done.is_some() && d.submitted.is_some()).count();
            let fta_ok = docs.values().filter(|d| d.fta_accepted && d.submitted.is_some()).count();
            (done, fta_ok)
        };
        let acks = *s.acks.lock().unwrap() as usize;
        let ack_fails = *s.ack_failures.lock().unwrap() as usize;
        let complete = if a.no_ack {
            fta_ok >= accepted
        } else {
            done >= accepted && fta_ok >= accepted && acks + ack_fails >= accepted
        };
        if complete || Instant::now() > deadline {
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
        let mut ids: Vec<String> = docs.iter().filter(|(_, d)| d.submitted.is_some()).map(|(k, _)| k.clone()).collect();
        ids.sort_unstable();
        let mut out_lines = Vec::with_capacity(ids.len());
        for id in &ids {
            let mut mid: Option<String> = None;
            let mut digests: Value = Value::Null;
            let mut tdd_mid: Option<String> = None;
            let mut tdd_digests: Value = Value::Null;
            if let Ok(r) = http
                .get(format!("{}/v1/documents/{id}/evidence?part=all", a.apis[0]))
                .bearer_auth(&a.seller_key)
                .timeout(Duration::from_secs(15))
                .send()
                .await
                && r.status().is_success()
                && let Ok(v) = r.json::<Value>().await
            {
                mid = v["as4_message_id"].as_str().map(str::to_string);
                digests = v["sent_ref_digests"].clone();
                tdd_mid = v["tdd_as4_message_id"].as_str().map(str::to_string);
                tdd_digests = v["tdd_ref_digests"].clone();
            }
            out_lines.push(
                json!({
                    "id": id,
                    "as4_message_id": mid,
                    "expected_digests": digests,
                    "tdd_as4_message_id": tdd_mid,
                    "tdd_expected_digests": tdd_digests,
                })
                .to_string(),
            );
        }
        std::fs::write(path, out_lines.join("\n") + "\n").expect("dump-ids");
    }
    if let Some(path) = &a.events_out {
        let mut f = std::io::BufWriter::new(std::fs::File::create(path).expect("events-out"));
        for (id, d) in &docs {
            let Some(sub) = d.submitted else { continue };
            let rec = json!({
                "id": id,
                "template": d.template,
                "submitted_s": sub.duration_since(t0).as_secs_f64(),
                "accepted_s": d.accepted.map(|t| t.duration_since(t0).as_secs_f64()),
                "done_s": d.done.map(|t| t.duration_since(t0).as_secs_f64()),
                "submit_s": d.accepted.map(|t| t.duration_since(sub).as_secs_f64()),
                "e2e_s": d.done.map(|t| t.duration_since(sub).as_secs_f64()),
                "retries": d.retries,
                "first_error": d.first_error,
            });
            let _ = writeln!(f, "{rec}");
        }
    }
    let mut e2e: Vec<f64> =
        docs.values().filter_map(|d| Some(d.done?.duration_since(d.submitted?).as_secs_f64())).collect();
    e2e.sort_by(f64::total_cmp);
    let last = docs.values().filter_map(|d| d.done).max().map(|t| t.duration_since(t0).as_secs_f64()).unwrap_or(0.0);
    let mut sl = submit_lat.lock().unwrap().clone();
    sl.sort_by(f64::total_cmp);
    let errs = std::mem::take(&mut *errors.lock().unwrap());
    let (ce_429, ce_5xx, ce_4xx, ce_transport) = {
        let ce = client_errors.lock().unwrap();
        (ce.http_429, ce.http_5xx, ce.http_4xx, ce.transport)
    };

    // Per-template breakdown when multiple templates are used.
    let mut by_tmpl_e2e: HashMap<String, Vec<f64>> = HashMap::new();
    let mut by_tmpl_sub: HashMap<String, Vec<f64>> = HashMap::new();
    for d in docs.values() {
        if let Some(sub) = d.submitted {
            if let Some(acc) = d.accepted {
                by_tmpl_sub.entry(d.template.clone()).or_default().push(acc.duration_since(sub).as_secs_f64());
            }
            if let Some(done) = d.done {
                by_tmpl_e2e.entry(d.template.clone()).or_default().push(done.duration_since(sub).as_secs_f64());
            }
        }
    }
    let mut by_template = serde_json::Map::new();
    for (name, mut ev) in by_tmpl_e2e {
        ev.sort_by(f64::total_cmp);
        let mut sv = by_tmpl_sub.remove(&name).unwrap_or_default();
        sv.sort_by(f64::total_cmp);
        by_template.insert(
            name,
            json!({
                "count": ev.len(),
                "submit_p50": pct(&sv, 0.5), "submit_p95": pct(&sv, 0.95),
                "e2e_p50": pct(&ev, 0.5), "e2e_p95": pct(&ev, 0.95), "e2e_p99": pct(&ev, 0.99), "e2e_max": pct(&ev, 1.0),
            }),
        );
    }

    let delivered_count = docs.values().filter(|d| d.submitted.is_some() && d.delivered).count();
    let fta_accepted_count = docs.values().filter(|d| d.submitted.is_some() && d.fta_accepted).count();
    let buyer_received_count = s.buyer_received.lock().unwrap().len();
    let acks = *s.acks.lock().unwrap();
    let ack_failures = *s.ack_failures.lock().unwrap();
    let bad_sigs = *s.bad_signatures.lock().unwrap();

    let mut summary = json!({
        "count": submitted_total, "concurrency": a.concurrency, "api_replicas": a.apis.len(),
        "accepted": accepted, "distinct_documents": docs.len(),
        "first_attempt_ok": *first_attempt_ok.lock().unwrap(),
        "submit_retries": *submit_retries.lock().unwrap(),
        "client_visible_errors": {
            "http_429": ce_429, "http_5xx": ce_5xx, "http_4xx": ce_4xx, "transport": ce_transport,
        },
        "submit_errors": errs.len(), "first_errors": errs.iter().take(3).collect::<Vec<_>>(),
        "submit_seconds": submit_secs, "submit_per_minute": accepted as f64 / submit_secs * 60.0,
        "submit_latency_p50": pct(&sl, 0.5), "submit_latency_p95": pct(&sl, 0.95),
        "submit_latency_p99": pct(&sl, 0.99), "submit_latency_max": pct(&sl, 1.0),
        "delivered": delivered_count, "fta_accepted": fta_accepted_count,
        "completed_end_to_end": e2e.len(), "end_to_end_seconds": last,
        "documents_per_minute_end_to_end": if last > 0.0 { e2e.len() as f64 / last * 60.0 } else { 0.0 },
        "e2e_latency_p50": pct(&e2e, 0.5), "e2e_latency_p95": pct(&e2e, 0.95),
        "e2e_latency_p99": pct(&e2e, 0.99), "e2e_latency_max": pct(&e2e, 1.0),
        "buyer_received": buyer_received_count,
        "acknowledged_by_buyer": acks, "buyer_ack_failures": ack_failures,
        "bad_webhook_signatures": bad_sigs,
        "task_panics": task_panics,
        "by_template": by_template,
    });
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = scrape(&http, &a.metrics).await;
    summary["stages"] = stages(&before.buckets, &after.buckets);
    summary["counters"] = counter_deltas(&before.counters, &after.counters);
    println!("{summary}");
    if submitted_total == 0
        || accepted == 0
        || accepted < submitted_total
        || !errs.is_empty()
        || task_panics > 0
        || bad_sigs > 0
        || fta_accepted_count < accepted
        || (!a.no_ack
            && (delivered_count < accepted || e2e.len() < accepted || (acks as usize) < accepted || ack_failures > 0))
    {
        std::process::exit(1);
    }
}

type Buckets = HashMap<(String, String), f64>;
type Counters = HashMap<String, f64>;

struct Scrape {
    buckets: Buckets,
    counters: Counters,
}

const TRACKED_COUNTERS: &[&str] = &[
    "asp_documents_submitted_total",
    "asp_documents_rejected_total",
    "asp_documents_received_total",
    "asp_as4_sent_total",
    "asp_as4_send_failed_total",
    "asp_as4_inbound_refused_total",
    "asp_tdd_reported_total",
    "asp_mls_sent_total",
    "asp_webhooks_delivered_total",
    "asp_webhooks_failed_total",
    "asp_jobs_done_total",
    "asp_jobs_failed_total",
    "asp_jobs_retried_total",
    "asp_jobs_deferred_total",
    "asp_jobs_retried",
    "asp_requests_shed",
    "asp_requests_shed_total",
    "asp_rate_limited",
    "asp_rate_limited_total",
    "asp_quota_refused",
    "asp_quota_refused_total",
    "asp_webhooks_failed",
    "asp_lease_expiries_total",
    "asp_leases_released_total",
    "asp_revocation_ocsp_total",
    "asp_revocation_crl_total",
    "asp_revocation_soft_failed_total",
];

async fn scrape(http: &reqwest::Client, urls: &[String]) -> Scrape {
    let mut buckets = Buckets::new();
    let mut counters = Counters::new();
    for u in urls {
        let Ok(r) = http.get(format!("{u}/metrics")).timeout(Duration::from_secs(5)).send().await else { continue };
        let Ok(text) = r.text().await else { continue };
        for line in text.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if line.contains("_bucket{") {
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
                *buckets.entry((key, le)).or_default() += value.parse::<f64>().unwrap_or(0.0);
            } else if let Some((series, value)) = line.rsplit_once(' ') {
                let name = series.split('{').next().unwrap_or(series);
                if TRACKED_COUNTERS.contains(&name)
                    || name.starts_with("asp_")
                        && !name.contains("_bucket")
                        && !name.ends_with("_sum")
                        && !name.ends_with("_count")
                        && !name.contains("service_info")
                        && !name.contains("certificate_expiry")
                        && !name.contains("jobs_open")
                        && !name.contains("jobs_ready")
                        && !name.contains("jobs_running")
                        && !name.contains("oldest")
                        && !name.contains("partitions")
                        && !name.contains("leader")
                {
                    *counters.entry(series.to_string()).or_default() += value.parse::<f64>().unwrap_or(0.0);
                }
            }
        }
    }
    Scrape { buckets, counters }
}

fn counter_deltas(before: &Counters, after: &Counters) -> Value {
    let mut out = serde_json::Map::new();
    let mut keys: Vec<&String> = after.keys().collect();
    keys.sort();
    for k in keys {
        let d = after[k] - before.get(k).copied().unwrap_or(0.0);
        if d > 0.0
            || k.contains("retried")
            || k.contains("shed")
            || k.contains("rate_limited")
            || k.contains("webhooks_failed")
            || k.contains("quota_refused")
        {
            out.insert(k.clone(), json!(d.round() as i64));
        }
    }
    Value::Object(out)
}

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

struct ManifestEntry {
    id: String,
    as4_message_id: String,
    expected_digests: Vec<(String, Vec<u8>)>,
    tdd_as4_message_id: Option<String>,
    tdd_expected_digests: Option<Vec<(String, Vec<u8>)>>,
}

fn parse_digest_pairs(val: &Value, field: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    use base64::Engine;
    let arr = val.as_array().ok_or_else(|| format!("manifest missing {field} array"))?;
    if arr.is_empty() {
        return Err(format!("manifest {field} must be non-empty"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for pair in arr {
        let Some(p) = pair.as_array() else {
            return Err(format!("manifest {field} entry is not a [uri, digest] pair"));
        };
        if p.len() != 2 {
            return Err(format!("manifest {field} entry must have exactly 2 elements"));
        }
        let uri = p[0].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("invalid URI in {field}"))?;
        let b64 = p[1].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("invalid digest in {field}"))?;
        let raw =
            base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| format!("bad base64 in {field}: {e}"))?;
        if raw.len() != 32 {
            return Err(format!("non-SHA-256 digest length {} in {field}", raw.len()));
        }
        out.push((uri.to_string(), raw));
    }
    Ok(out)
}

fn parse_manifest(ids_text: &str, require_c5: bool) -> (Vec<ManifestEntry>, Vec<Value>) {
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut parse_errors: Vec<Value> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_mids: HashSet<String> = HashSet::new();
    let mut seen_tdd_mids: HashSet<String> = HashSet::new();
    for (idx, line) in ids_text.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let v: Value = match serde_json::from_str::<Value>(l) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                parse_errors.push(json!({"line": line_no, "error": "manifest line must be a JSON object"}));
                continue;
            }
            Err(e) => {
                parse_errors.push(json!({"line": line_no, "error": format!("invalid manifest JSON: {e}")}));
                continue;
            }
        };
        let Some(id) = v["id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string) else {
            parse_errors.push(json!({"line": line_no, "error": "manifest JSON missing non-empty id"}));
            continue;
        };
        if !seen_ids.insert(id.clone()) {
            parse_errors.push(json!({"line": line_no, "id": id, "error": "duplicate document id in manifest"}));
            continue;
        }
        let Some(as4_message_id) =
            v["as4_message_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
        else {
            parse_errors.push(json!({"line": line_no, "id": id, "error": "manifest missing non-empty as4_message_id"}));
            continue;
        };
        if !seen_mids.insert(as4_message_id.clone()) {
            parse_errors.push(json!({"line": line_no, "id": id, "error": "duplicate as4_message_id in manifest"}));
            continue;
        }
        let expected_digests = match parse_digest_pairs(&v["expected_digests"], "expected_digests") {
            Ok(d) => d,
            Err(e) => {
                parse_errors.push(json!({"line": line_no, "id": id, "error": e}));
                continue;
            }
        };
        let (tdd_as4_message_id, tdd_expected_digests) = if require_c5 {
            let Some(tmid) =
                v["tdd_as4_message_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
            else {
                parse_errors.push(json!({"line": line_no, "id": id, "error": "manifest missing non-empty tdd_as4_message_id required by --c5-cert"}));
                continue;
            };
            if !seen_tdd_mids.insert(tmid.clone()) {
                parse_errors
                    .push(json!({"line": line_no, "id": id, "error": "duplicate tdd_as4_message_id in manifest"}));
                continue;
            }
            let tdigests = match parse_digest_pairs(&v["tdd_expected_digests"], "tdd_expected_digests") {
                Ok(d) => d,
                Err(e) => {
                    parse_errors.push(json!({"line": line_no, "id": id, "error": e}));
                    continue;
                }
            };
            (Some(tmid), Some(tdigests))
        } else {
            (None, None)
        };
        entries.push(ManifestEntry { id, as4_message_id, expected_digests, tdd_as4_message_id, tdd_expected_digests });
    }
    (entries, parse_errors)
}

/// Cryptographically verifies `/v1/documents/{id}/evidence?part=all` for every JSONL entry in `--ids`.
/// Each line must be JSONL `{"id":"...","as4_message_id":"...","expected_digests":[["#uri","<b64>"],...]}`
/// (plus `"tdd_as4_message_id"` and `"tdd_expected_digests"` when `--c5-cert` is supplied). Rejects duplicate
/// document IDs, duplicate AS4 MessageIds, missing expected identities/digests, or server-identity mismatches.
async fn verify_evidence(a: &Args, http: &reqwest::Client) -> Value {
    use base64::Engine;
    let ap_cert = Arc::new(
        peppol::cert::Cert::from_pem(&std::fs::read_to_string(a.ap_cert.as_ref().expect("--ap-cert")).unwrap())
            .expect("ap-cert"),
    );
    let c5_cert = a
        .c5_cert
        .as_ref()
        .map(|p| Arc::new(peppol::cert::Cert::from_pem(&std::fs::read_to_string(p).unwrap()).expect("c5-cert")));
    let ids_text = std::fs::read_to_string(a.ids_path.as_ref().expect("--ids")).expect("--ids");
    let (entries, parse_errors) = parse_manifest(&ids_text, c5_cert.is_some());
    let total = entries.len() + parse_errors.len();
    let sem = Arc::new(tokio::sync::Semaphore::new(a.concurrency));
    let ok = Arc::new(Mutex::new(0usize));
    let refs_verified = Arc::new(Mutex::new(0usize));
    let tdd_verified = Arc::new(Mutex::new(0usize));
    let nri_digests_verified = Arc::new(Mutex::new(0usize));
    let bad = Arc::new(Mutex::new(parse_errors));
    let api = a.apis[0].clone();
    let mut tasks = tokio::task::JoinSet::new();
    for entry in entries {
        let permit = sem.clone().acquire_owned().await.unwrap();
        let (http, key, api, cert, c5, ok, rv, tv, nv, bad) = (
            http.clone(),
            a.seller_key.clone(),
            api.clone(),
            ap_cert.clone(),
            c5_cert.clone(),
            ok.clone(),
            refs_verified.clone(),
            tdd_verified.clone(),
            nri_digests_verified.clone(),
            bad.clone(),
        );
        let id = entry.id.clone();
        tasks.spawn(async move {
            let res = http
                .get(format!("{api}/v1/documents/{}/evidence?part=all", entry.id))
                .bearer_auth(&key)
                .timeout(Duration::from_secs(20))
                .send()
                .await;
            let outcome = match res {
                Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                    Ok(ev) => {
                        let server_mid = ev["as4_message_id"].as_str();
                        if server_mid != Some(entry.as4_message_id.as_str()) {
                            Err(format!(
                                "as4_message_id mismatch: manifest={}, server={server_mid:?}",
                                entry.as4_message_id
                            ))
                        } else if c5.is_some()
                            && ev["tdd_as4_message_id"].as_str() != entry.tdd_as4_message_id.as_deref()
                        {
                            Err(format!(
                                "tdd_as4_message_id mismatch: manifest={:?}, server={:?}",
                                entry.tdd_as4_message_id,
                                ev["tdd_as4_message_id"].as_str()
                            ))
                        } else {
                            let soap = ev["receipt_base64"]
                                .as_str()
                                .ok_or_else(|| "missing receipt_base64".to_string())
                                .and_then(|b| {
                                    base64::engine::general_purpose::STANDARD
                                        .decode(b)
                                        .map_err(|e| format!("bad receipt_base64: {e}"))
                                })
                                .and_then(|bytes| {
                                    String::from_utf8(bytes).map_err(|e| format!("non-UTF-8 receipt: {e}"))
                                });
                            let tdd_soap = ev["tdd_receipt_base64"]
                                .as_str()
                                .map(|b| {
                                    base64::engine::general_purpose::STANDARD
                                        .decode(b)
                                        .map_err(|e| format!("bad tdd_receipt_base64: {e}"))
                                        .and_then(|bytes| {
                                            String::from_utf8(bytes).map_err(|e| format!("non-UTF-8 tdd receipt: {e}"))
                                        })
                                })
                                .transpose();
                            match (soap, tdd_soap) {
                                (Ok(soap), Ok(tdd_soap)) => {
                                    let c = cert.clone();
                                    let c5c = c5.clone();
                                    let mid = entry.as4_message_id;
                                    let ed = entry.expected_digests;
                                    let tdd_mid = entry.tdd_as4_message_id;
                                    let tdd_ed = entry.tdd_expected_digests;
                                    tokio::task::spawn_blocking(move || {
                                        let (ref_to, digests) =
                                            peppol::as4::verify_receipt_soap(&soap, Some(&mid), Some(&ed), &c)?;
                                        let mut tdd_ok = false;
                                        let mut extra_digests = 0usize;
                                        if let Some(c5_cert) = c5c {
                                            let ts = tdd_soap.ok_or_else(|| {
                                                "missing tdd_receipt_base64 while --c5-cert was provided".to_string()
                                            })?;
                                            let tm = tdd_mid
                                                .as_deref()
                                                .ok_or_else(|| "missing expected tdd_as4_message_id".to_string())?;
                                            let td_want = tdd_ed
                                                .as_deref()
                                                .ok_or_else(|| "missing expected tdd_expected_digests".to_string())?;
                                            let (_, td) = peppol::as4::verify_receipt_soap(
                                                &ts,
                                                Some(tm),
                                                Some(td_want),
                                                &c5_cert,
                                            )?;
                                            extra_digests = td.len();
                                            tdd_ok = true;
                                        }
                                        Ok::<_, String>((ref_to, digests.len() + extra_digests, tdd_ok))
                                    })
                                    .await
                                    .unwrap_or_else(|e| Err(e.to_string()))
                                }
                                (Err(e), _) | (_, Err(e)) => Err(e),
                            }
                        }
                    }
                    Err(e) => Err(e.to_string()),
                },
                Ok(r) => Err(format!("HTTP {}", r.status())),
                Err(e) => Err(e.to_string()),
            };
            match outcome {
                Ok((_ref_to, n_digests, tdd_ok)) => {
                    *ok.lock().unwrap() += 1;
                    *rv.lock().unwrap() += 1;
                    if tdd_ok {
                        *tv.lock().unwrap() += 1;
                    }
                    *nv.lock().unwrap() += n_digests;
                }
                Err(e) => {
                    bad.lock().unwrap().push(json!({"id": id, "error": e}));
                }
            }
            drop(permit);
        });
    }
    let mut task_panics = 0u64;
    while let Some(res) = tasks.join_next().await {
        if res.is_err() {
            task_panics += 1;
            bad.lock().unwrap().push(json!({"error": "verification task panicked"}));
        }
    }
    let bad_list = bad.lock().unwrap();
    json!({
        "total": total,
        "cryptographically_verified": *ok.lock().unwrap(),
        "ref_to_message_id_matched": *refs_verified.lock().unwrap(),
        "tdd_receipts_verified": *tdd_verified.lock().unwrap(),
        "nri_sha256_digests_checked": *nri_digests_verified.lock().unwrap(),
        "missing_or_invalid": bad_list.len(),
        "task_panics": task_panics,
        "first_bad": bad_list.iter().take(5).cloned().collect::<Vec<_>>(),
    })
}

/// Inbound AS4 throughput: N signed, encrypted messages from a test access point to the given AS4 endpoints
/// (built before the clock starts), C at a time; cryptographically verifies every signed receipt via
/// `peppol::as4::read_response` (XMLDSig signature, eb:RefToMessageId, and SHA-256 non-repudiation digests).
async fn inbound(a: &Args, http: &reqwest::Client) -> Value {
    use peppol::as4::{self, Response, UserMessage};
    use peppol::sbdh::{self, Header, Id};
    let ap = Arc::new(
        peppol::cert::Cert::from_pem(&std::fs::read_to_string(a.ap_cert.as_ref().expect("--ap-cert")).unwrap())
            .unwrap(),
    );
    let peer = Arc::new(match &a.peer {
        Some((c, k)) => peppol::cert::Credentials::from_pem(
            &std::fs::read_to_string(c).unwrap(),
            &std::fs::read_to_string(k).unwrap(),
        )
        .expect("--peer-cert / --peer-key"),
        None => peppol::testpki::self_signed_credentials("POP000555"),
    });
    let template = Arc::new(a.templates[0].xml.clone());
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(4);
    let per = a.count.div_ceil(threads);
    let built: Vec<as4::Sent> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads)
            .map(|t| {
                let (ap, peer, template) = (ap.clone(), peer.clone(), template.clone());
                sc.spawn(move || {
                    (t * per..((t + 1) * per).min(a.count))
                        .map(|_| {
                            let xml = fresh_ubl(&template);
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
                            as4::build_user_message(&peer, &ap, &meta, sbd.as_bytes(), "load.test").unwrap()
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
    for (i, sent) in built.into_iter().enumerate() {
        let permit = sem.clone().acquire_owned().await.unwrap();
        let (http, lat, failures, ap) = (http.clone(), lat.clone(), failures.clone(), ap.clone());
        let url = a.as4[i % a.as4.len()].clone();
        tasks.spawn(async move {
            let started = Instant::now();
            let r = http.post(url).header("Content-Type", &sent.content_type).body(sent.body.clone()).send().await;
            let outcome = match r {
                Ok(r) => {
                    let code = r.status().as_u16();
                    let resp_ct = r
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    match r.bytes().await {
                        Ok(b) if code == 200 => {
                            let verified =
                                tokio::task::spawn_blocking(move || as4::read_response(&resp_ct, &b, &sent, &ap))
                                    .await
                                    .unwrap_or_else(|e| Err(e.to_string()));
                            match verified {
                                Ok(Response::Receipt { .. }) => Ok(()),
                                Ok(Response::Error { code, detail, .. }) => Err(format!("ebMS error {code}: {detail}")),
                                Err(e) => Err(format!("receipt verify failed: {e}")),
                            }
                        }
                        Ok(b) => Err(format!(
                            "HTTP {code} {}",
                            String::from_utf8_lossy(&b).chars().take(120).collect::<String>()
                        )),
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
    let mut task_panics = 0u64;
    while let Some(res) = tasks.join_next().await {
        if res.is_err() {
            task_panics += 1;
            failures.lock().unwrap().push("inbound worker task panicked".into());
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    let mut l = lat.lock().unwrap().clone();
    l.sort_by(f64::total_cmp);
    json!({
        "mode": "inbound", "count": a.count, "concurrency": a.concurrency, "ap_replicas": a.as4.len(),
        "receipts_verified_cryptographically": l.len(), "failures": failures.lock().unwrap().len(),
        "task_panics": task_panics,
        "first_failures": failures.lock().unwrap().iter().take(3).cloned().collect::<Vec<_>>(), "seconds": secs,
        "messages_per_minute": l.len() as f64 / secs * 60.0,
        "latency_p50": pct(&l, 0.5), "latency_p95": pct(&l, 0.95), "latency_p99": pct(&l, 0.99), "latency_max": pct(&l, 1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_manifest;
    use base64::Engine;
    use serde_json::json;

    #[test]
    fn manifest_enforces_unique_ids_digests_and_c5_correlation() {
        let d32 = base64::engine::general_purpose::STANDARD.encode([0x42u8; 32]);
        let good = json!({
            "id": "doc-1",
            "as4_message_id": "m1@ap.test",
            "expected_digests": [["#body", d32]],
            "tdd_as4_message_id": "t1@ap.test",
            "tdd_expected_digests": [["#tdd-body", d32]],
        });
        let dup_id = json!({
            "id": "doc-1",
            "as4_message_id": "m2@ap.test",
            "expected_digests": [["#body", d32]],
            "tdd_as4_message_id": "t2@ap.test",
            "tdd_expected_digests": [["#tdd-body", d32]],
        });
        let dup_mid = json!({
            "id": "doc-2",
            "as4_message_id": "m1@ap.test",
            "expected_digests": [["#body", d32]],
            "tdd_as4_message_id": "t3@ap.test",
            "tdd_expected_digests": [["#tdd-body", d32]],
        });
        let missing_c5 = json!({
            "id": "doc-3",
            "as4_message_id": "m3@ap.test",
            "expected_digests": [["#body", d32]],
            "tdd_as4_message_id": null,
            "tdd_expected_digests": null,
        });
        let bad_digest = json!({
            "id": "doc-4",
            "as4_message_id": "m4@ap.test",
            "expected_digests": [["#body", "AAAA"]],
            "tdd_as4_message_id": "t4@ap.test",
            "tdd_expected_digests": [["#tdd-body", d32]],
        });
        let manifest = format!("{good}\n{dup_id}\n{dup_mid}\n{missing_c5}\n{bad_digest}\nplain-id-not-json\n");
        let (ok, errs) = parse_manifest(&manifest, true);
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].id, "doc-1");
        assert_eq!(errs.len(), 5, "{errs:?}");
    }
}
