//! Webhooks: every event is stored sealed and delivered by the job worker with retries. Deliveries are
//! signed (`X-ASP-Signature: t=<unix>,v1=<hex HMAC-SHA256(secret, "<t>.<body>")>`); receivers check the
//! signature and reject timestamps older than five minutes (docs/API.md). Only public https URLs are
//! called, and the resolver refuses private addresses at connection time (no SSRF via DNS rebinding).

use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::crypto;
use crate::jobs::Outcome;
pub use crate::net::is_public;

/// Checks a webhook URL when a client sets it: public https only (http to private hosts in the test stage
/// with ALLOW_PRIVATE_NETWORK=true).
/// Returns the URL as parsed (normalised: what will be called).
pub fn check_url(url: &str, allow_private: bool) -> Result<String, String> {
    let u = crate::net::check_target(url, allow_private).map_err(|e| format!("webhook URL: {e}"))?;
    if !allow_private && u.scheme() != "https" {
        return Err("webhook URLs must use https".into());
    }
    Ok(u.to_string())
}

/// Stores an event and schedules its delivery (only when the client has a webhook), in the caller's
/// transaction.
pub async fn emit_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    client: Uuid,
    event: &str,
    data: Value,
) -> Result<(), sqlx::Error> {
    let has: Option<(Option<String>,)> =
        sqlx::query_as("SELECT webhook_url FROM clients WHERE id = $1").bind(client).fetch_optional(&mut *conn).await?;
    if !matches!(has, Some((Some(_),))) {
        return Ok(());
    }
    insert_in(conn, st, client, None, event, data).await
}

/// Stores an event about `client` for its partner's webhook (docs/PARTNERS.md, "Webhook"), when the client has a
/// partner with a webhook that is not disabled, in the caller's transaction. `data` gets the `client_id`.
pub async fn emit_partner_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    client: Uuid,
    event: &str,
    mut data: Value,
) -> Result<(), sqlx::Error> {
    let partner: Option<(Uuid,)> = sqlx::query_as(
        "SELECT p.id FROM clients c JOIN partners p ON p.id = c.partner_id
          WHERE c.id = $1 AND p.webhook_url IS NOT NULL AND NOT p.disabled",
    )
    .bind(client)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((partner,)) = partner else { return Ok(()) };
    data["client_id"] = json!(client);
    insert_in(conn, st, client, Some(partner), event, data).await
}

async fn insert_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    client: Uuid,
    partner: Option<Uuid>,
    event: &str,
    data: Value,
) -> Result<(), sqlx::Error> {
    let id = Uuid::new_v4();
    let body =
        json!({ "id": id, "type": event, "created_at": crate::rfc3339(time::OffsetDateTime::now_utc()), "data": data });
    sqlx::query("INSERT INTO webhook_events (id, client_id, partner_id, event, payload) VALUES ($1, $2, $3, $4, $5)")
        .bind(id)
        .bind(client)
        .bind(partner)
        .bind(event)
        .bind(st.vault.seal(&format!("webhook:{id}"), body.to_string().as_bytes()))
        .execute(&mut *conn)
        .await?;
    crate::pipeline::enqueue_in(conn, crate::pipeline::JOB_WEBHOOK, id, 0).await
}

/// Stores a `webhook.test` event for the client's webhook (none without one), without a delivery job: the
/// caller delivers it once.
pub async fn store_test(st: &AppState, client: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    let id = Uuid::new_v4();
    let body = json!({ "id": id, "type": "webhook.test", "created_at": crate::rfc3339(time::OffsetDateTime::now_utc()),
                       "data": { "message": "a test delivery; no document changed" } });
    let stored = sqlx::query(
        "INSERT INTO webhook_events (id, client_id, event, payload) SELECT $1, $2, 'webhook.test', $3 FROM clients WHERE id = $2 AND webhook_url IS NOT NULL",
    )
    .bind(id)
    .bind(client)
    .bind(st.vault.seal(&format!("webhook:{id}"), body.to_string().as_bytes()))
    .execute(&st.db)
    .await?;
    Ok((stored.rows_affected() == 1).then_some(id))
}

/// A database error: the details stay in our log (the message is shown in the delivery history).
fn db(e: sqlx::Error) -> String {
    tracing::error!(error = %e, "webhook database error");
    "database unavailable".into()
}

/// The delivery job.
pub async fn run(st: &AppState, id: Uuid) -> Outcome {
    match attempt(st, id).await {
        Ok(()) => Outcome::Done,
        Err((e, None)) => Outcome::Retry(e),
        Err((e, Some(after))) => Outcome::RetryAfter(e, after),
    }
}

/// How long an endpoint that is busy asks to be left alone (RFC 9110 section 10.2.3: seconds, or a date), an hour at most.
fn retry_after(status: reqwest::StatusCode, value: Option<&str>) -> Option<Duration> {
    let value = value.filter(|_| matches!(status.as_u16(), 429 | 503))?.trim();
    let secs = value.parse::<u64>().ok().or_else(|| {
        let at = time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822).ok()?;
        u64::try_from((at - time::OffsetDateTime::now_utc()).whole_seconds()).ok()
    })?;
    Some(Duration::from_secs(secs.min(3600)))
}

/// [`attempt`] without the wait that the endpoint asks for.
pub async fn deliver(st: &AppState, id: Uuid) -> Result<(), String> {
    attempt(st, id).await.map_err(|(e, _)| e)
}

/// One delivery attempt; Ok when the receiver answered 2xx. A partner's event goes to the partner's webhook
/// only, never to the client's (and the reverse), and nowhere while the partner is disabled. Two workers may
/// deliver the same event (a lease taken over): once delivered it stays delivered, whatever the other attempt
/// heard.
async fn attempt(st: &AppState, id: Uuid) -> Result<(), (String, Option<Duration>)> {
    let row: Option<(
        String,
        Vec<u8>,
        Uuid,
        Option<Uuid>,
        Option<String>,
        Option<Vec<u8>>,
        Option<time::OffsetDateTime>,
    )> = sqlx::query_as(
        "SELECT e.event, e.payload, e.client_id, e.partner_id,
                    CASE WHEN e.partner_id IS NULL THEN c.webhook_url WHEN NOT p.disabled THEN p.webhook_url END,
                    CASE WHEN e.partner_id IS NULL THEN c.webhook_secret ELSE p.webhook_secret END, e.delivered_at
               FROM webhook_events e JOIN clients c ON c.id = e.client_id LEFT JOIN partners p ON p.id = e.partner_id
              WHERE e.id = $1",
    )
    .bind(id)
    .fetch_optional(&st.db)
    .await
    .map_err(|e| (db(e), None))?;
    let Some((event, payload, client_id, partner_id, Some(url), Some(secret), None)) = row else {
        return Ok(());
    };
    let body = st.vault.open(&format!("webhook:{id}"), &payload).map_err(|e| (e.to_string(), None))?;
    let owner = match partner_id {
        Some(p) => format!("partner:{p}:webhook"),
        None => format!("client:{client_id}:webhook"),
    };
    let secret = st.vault.open(&owner, &secret).map_err(|e| (e.to_string(), None))?;
    let sig = crypto::webhook_signature(&secret, time::OffsetDateTime::now_utc().unix_timestamp(), &body);
    // Checked again as when it was set (public https), whatever put it in the database; a refusal is a failed
    // attempt like any other.
    let mut wait = None;
    let outcome = match check_url(&url, st.cfg.allow_private_network) {
        Err(e) => Err(e),
        Ok(url) => {
            let mut req = st.webhook_http.post(url);
            if let Some(tp) = crate::trace::current_traceparent() {
                req = req.header("traceparent", tp);
            }
            let res = req
                .header("Content-Type", "application/json")
                .header("X-ASP-Event", &event)
                .header("X-ASP-Delivery", id.to_string())
                .header("X-ASP-Signature", sig)
                .body(body)
                .send()
                .await;
            match res {
                Ok(r) if r.status().is_success() => Ok(()),
                Ok(r) => {
                    let asked = r.headers().get("Retry-After").and_then(|v| v.to_str().ok());
                    wait = retry_after(r.status(), asked);
                    Err(format!("HTTP {}", r.status()))
                }
                Err(e) => Err(format!("unreachable: {}", crate::net::why(e))),
            }
        }
    };
    sqlx::query(
        "UPDATE webhook_events SET attempts = attempts + 1, delivered_at = coalesce(delivered_at, CASE WHEN $2 THEN now() END),
                last_error = CASE WHEN delivered_at IS NULL THEN $3 ELSE last_error END
         WHERE id = $1",
    )
    .bind(id)
    .bind(outcome.is_ok())
    .bind(outcome.as_ref().err())
    .execute(&st.db)
    .await
    .map_err(|e| (db(e), None))?;
    match &outcome {
        Ok(()) => crate::metrics::inc(&st.metrics.webhooks_delivered),
        Err(_) => crate::metrics::inc(&st.metrics.webhooks_failed),
    }
    outcome.map_err(|e| (e, wait))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_endpoint_says_when_to_come_back_in_seconds_or_as_a_date() {
        let [busy, limited, broken] = [503, 429, 500].map(|c| reqwest::StatusCode::from_u16(c).unwrap());
        let secs = |status, value| retry_after(status, value).map(|d| d.as_secs());
        assert_eq!(secs(busy, Some("120")), Some(120));
        assert_eq!(secs(limited, Some(" 86400 ")), Some(3600), "an hour at most");
        let http = time::macros::format_description!(
            "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
        );
        let [past, future] =
            [-30, 30].map(|m| (time::OffsetDateTime::now_utc() + time::Duration::minutes(m)).format(&http).unwrap());
        let soon = secs(busy, Some(&future)).unwrap();
        assert!((1700..=1800).contains(&soon), "{soon}");
        for (status, value) in [(busy, None), (busy, Some("soon")), (busy, Some(&past)), (broken, Some("120"))] {
            assert_eq!(secs(status, value), None, "{status} {value:?}");
        }
    }

    #[test]
    fn urls() {
        assert!(check_url("https://erp.example.com/hooks", false).is_ok());
        for bad in [
            "http://erp.example.com/h",
            "https://127.0.0.1/h",
            "https://10.1.2.3/h",
            "https://[::1]/h",
            "https://169.254.169.254/latest",
            "ftp://x",
        ] {
            assert!(check_url(bad, false).is_err(), "{bad}");
        }
        assert!(check_url("http://localhost:9000/h", true).is_ok());
        assert!(!is_public("100.64.0.1".parse().unwrap()));
        assert!(is_public("8.8.8.8".parse().unwrap()));
        // Multicast, benchmarking, IPv6 multicast and IPv4 embedded in NAT64 / 6to4 addresses.
        for ip in [
            "224.0.0.1",
            "239.255.255.250",
            "198.18.0.1",
            "198.19.255.255",
            "ff02::1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2002:a9fe:a9fe::1",
            "fec0::1",
            "::ffff:127.0.0.1",
            // IPv4-compatible and -translated forms, local-use NAT64, Teredo, benchmarking, ORCHID,
            // documentation (both prefixes), reserved and unique local.
            "::127.0.0.1",
            "::169.254.169.254",
            "::ffff:0:127.0.0.1",
            "64:ff9b:1::a9fe:a9fe",
            "2001:0:4136:e378::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:db8::1",
            "3fff::1",
            "4000::1",
            "fd00::1",
            "1::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        assert!(is_public("64:ff9b::808:808".parse().unwrap()));
        assert!(is_public("2a00:1450::1".parse().unwrap()));
        assert!(
            is_public("2606:4700::6810:84e5".parse().unwrap()) && is_public("2001:4860:4860::8888".parse().unwrap())
        );
        // Credentials in a URL end up in logs and proxies.
        assert!(check_url("https://user:secret@erp.example.com/h", false).is_err());
    }
}
