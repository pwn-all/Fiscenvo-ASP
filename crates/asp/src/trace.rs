//! Request and trace ids across services, OpenTelemetry-compatible: W3C `traceparent` is read from (or created
//! for) every request, logged with every line of it (`trace_id`, `span_id` in the JSON logs), stored with the
//! jobs a request queues so the worker continues the same trace, and sent on outbound AS4 and webhook calls.
//! With OTEL_EXPORTER_OTLP_ENDPOINT set, request and job spans are exported over OTLP/HTTP (JSON) in batches;
//! without it nothing leaves the process. Span names and attributes never carry document contents or ids of
//! clients' business partners: method, route, status, job kind, service.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::{Value, json};
use tracing::Instrument;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Context {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent: Option<[u8; 8]>,
}

fn hexs(b: &[u8]) -> String {
    crate::crypto::hex(b)
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

impl Context {
    pub fn root() -> Context {
        Context { trace_id: crate::crypto::random_bytes(), span_id: crate::crypto::random_bytes(), parent: None }
    }

    /// A new span in the trace of `traceparent` (version 00), or a new trace when it is absent or malformed.
    pub fn continue_from(traceparent: Option<&str>) -> Context {
        let parsed = traceparent.and_then(|t| {
            let p: Vec<&str> = t.trim().split('-').collect();
            if p.len() < 4 || p[0] != "00" {
                return None;
            }
            let trace: [u8; 16] = unhex(p[1])?;
            let span: [u8; 8] = unhex(p[2])?;
            (trace != [0; 16] && span != [0; 8] && unhex::<1>(p[3]).is_some()).then_some((trace, span))
        });
        match parsed {
            Some((trace_id, parent)) => {
                Context { trace_id, span_id: crate::crypto::random_bytes(), parent: Some(parent) }
            }
            None => Context::root(),
        }
    }

    pub fn traceparent(&self) -> String {
        format!("00-{}-{}-01", hexs(&self.trace_id), hexs(&self.span_id))
    }

    pub fn trace_hex(&self) -> String {
        hexs(&self.trace_id)
    }

    pub fn span_hex(&self) -> String {
        hexs(&self.span_id)
    }
}

tokio::task_local! {
    static CURRENT: Context;
}

/// The trace context of the running request or job, if any.
pub fn current() -> Option<Context> {
    CURRENT.try_with(|c| *c).ok()
}

/// The `traceparent` to send on an outbound call or store with a queued job.
pub fn current_traceparent() -> Option<String> {
    current().map(|c| c.traceparent())
}

/// Runs `fut` as the span `name` of `ctx`: logged with its ids, exported when it ends.
pub async fn in_span<F: std::future::Future>(
    ctx: Context,
    name: String,
    kind: u8,
    attrs: Vec<(&'static str, Value)>,
    fut: F,
) -> F::Output {
    let span = tracing::info_span!("span", trace_id = %ctx.trace_hex(), span_id = %ctx.span_hex(), name = %name);
    let start = now_nanos();
    let out = CURRENT.scope(ctx, fut.instrument(span)).await;
    export(ctx, name, kind, start, now_nanos(), attrs);
    out
}

/// Server middleware: continues or starts a trace for each request, answers with `traceparent` and
/// `X-Request-Id` (the trace id), and records the span with the route and status.
pub async fn middleware(req: Request, next: Next) -> Response {
    let ctx = Context::continue_from(req.headers().get("traceparent").and_then(|v| v.to_str().ok()));
    let route =
        req.extensions().get::<MatchedPath>().map(|m| m.as_str().to_string()).unwrap_or_else(|| "unmatched".into());
    let method = req.method().to_string();
    let span = tracing::info_span!("request", trace_id = %ctx.trace_hex(), span_id = %ctx.span_hex(), %method, %route);
    let start = now_nanos();
    let mut res = CURRENT.scope(ctx, next.run(req).instrument(span)).await;
    let status = res.status().as_u16();
    let attrs = vec![
        ("http.request.method", json!(method)),
        ("http.route", json!(route)),
        ("http.response.status_code", json!(status)),
    ];
    export(ctx, format!("{method} {route}"), SERVER, start, now_nanos(), attrs);
    if let Ok(v) = axum::http::HeaderValue::from_str(&ctx.traceparent()) {
        res.headers_mut().insert("traceparent", v);
    }
    if let Ok(v) = axum::http::HeaderValue::from_str(&ctx.trace_hex()) {
        res.headers_mut().insert("x-request-id", v);
    }
    res
}

pub const INTERNAL: u8 = 1;
pub const SERVER: u8 = 2;
pub const CLIENT: u8 = 3;

fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

struct Exporter {
    tx: tokio::sync::mpsc::Sender<Value>,
}

static EXPORTER: OnceLock<Exporter> = OnceLock::new();

fn export(ctx: Context, name: String, kind: u8, start: u128, end: u128, attrs: Vec<(&'static str, Value)>) {
    let Some(e) = EXPORTER.get() else { return };
    let attributes: Vec<Value> = attrs
        .into_iter()
        .map(|(k, v)| match v {
            Value::Number(n) => json!({ "key": k, "value": { "intValue": n.to_string() } }),
            other => json!({ "key": k, "value": { "stringValue": other.as_str().map(str::to_string).unwrap_or_else(|| other.to_string()) } }),
        })
        .collect();
    let mut span = json!({
        "traceId": ctx.trace_hex(), "spanId": ctx.span_hex(), "name": name, "kind": kind,
        "startTimeUnixNano": start.to_string(), "endTimeUnixNano": end.to_string(), "attributes": attributes,
    });
    if let Some(p) = ctx.parent {
        span["parentSpanId"] = json!(hexs(&p));
    }
    // A full queue drops spans rather than slowing requests down.
    let _ = e.tx.try_send(span);
}

/// Starts the OTLP/HTTP exporter (once per process): spans are sent in batches of up to 512 or every two
/// seconds to `{endpoint}/v1/traces`.
pub fn start_exporter(endpoint: &str, headers: &[(String, String)], service: &str) {
    if EXPORTER.get().is_some() {
        return;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(8192);
    if EXPORTER.set(Exporter { tx }).is_err() {
        return;
    }
    let url = format!("{endpoint}/v1/traces");
    let http = crate::net::client(true, Duration::from_secs(10));
    let headers = headers.to_vec();
    let resource = json!({ "attributes": [
        { "key": "service.name", "value": { "stringValue": service } },
        { "key": "service.namespace", "value": { "stringValue": "fiscenvo-asp" } },
    ]});
    tokio::spawn(async move {
        let mut batch = Vec::new();
        loop {
            let deadline = tokio::time::sleep(Duration::from_secs(2));
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    s = rx.recv() => match s {
                        Some(s) => { batch.push(s); if batch.len() >= 512 { break; } }
                        None => break,
                    },
                    _ = &mut deadline => break,
                }
            }
            if batch.is_empty() {
                continue;
            }
            let body = json!({ "resourceSpans": [{ "resource": resource, "scopeSpans": [{ "scope": { "name": "fiscenvo-asp" }, "spans": std::mem::take(&mut batch) }] }] });
            let mut req = http.post(&url).json(&body);
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            match req.send().await {
                Ok(r) if r.status().is_success() => {}
                Ok(r) => tracing::warn!(status = %r.status(), "OTLP export refused"),
                Err(e) => tracing::warn!(error = %crate::net::why(e), "OTLP export failed"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparent_round_trip_and_garbage() {
        let root = Context::root();
        let child = Context::continue_from(Some(&root.traceparent()));
        assert_eq!(child.trace_id, root.trace_id);
        assert_eq!(child.parent, Some(root.span_id));
        assert_ne!(child.span_id, root.span_id);
        for bad in [
            "",
            "garbage",
            "01-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b71692033-01",
            "00-zzf7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        ] {
            assert_eq!(Context::continue_from(Some(bad)).parent, None, "{bad}");
        }
        let c = Context::continue_from(Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"));
        assert_eq!(c.trace_hex(), "0af7651916cd43dd8448eb211c80319c");
        assert!(
            c.traceparent().starts_with("00-0af7651916cd43dd8448eb211c80319c-") && c.traceparent().ends_with("-01")
        );
        assert!(current().is_none());
    }
}
