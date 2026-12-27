//! API keys (one or more per client company, hashed at rest, with scopes) and per-key rate limits.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use uuid::Uuid;

use crate::AppState;
use crate::crypto;
use crate::error::ApiError;

pub const SCOPES: [&str; 6] =
    ["documents:write", "documents:read", "participants:write", "participants:read", "webhooks:write", "archive:read"];

/// Key kinds, told apart by their prefix: production client keys, sandbox client keys (visibly different, so a
/// test key is never mistaken for a live one) and partner keys (`partner`, `/v1/partner` only).
pub const KEY_PREFIX: &str = "fasp_";
pub const SANDBOX_KEY_PREFIX: &str = "fasp_test_";
pub const PARTNER_KEY_PREFIX: &str = "fasp_partner_";

/// The authenticated caller. It holds one of the client's cluster-wide concurrency slots until the handler is
/// done with it.
#[derive(Debug, Clone)]
pub struct Caller {
    pub client_id: Uuid,
    pub key_id: String,
    pub scopes: Vec<String>,
    /// A sandbox account (`fasp_test_` keys, docs/SANDBOX.md).
    pub sandbox: bool,
    pub slot: Option<Arc<crate::limits::Slot>>,
}

impl Caller {
    pub fn require(&self, scope: &str) -> Result<(), ApiError> {
        if self.scopes.iter().any(|s| s == scope) {
            Ok(())
        } else {
            Err(ApiError::forbidden(format!("this API key lacks the {scope} scope")))
        }
    }

    /// Who did it, as the audit log names it.
    pub fn actor(&self) -> String {
        format!("key:{}", self.key_id)
    }
}

pub(crate) fn rate_limited(st: &AppState) -> ApiError {
    crate::metrics::inc(&st.metrics.rate_limited);
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "too many requests; retry in a minute")
}

/// Every refused authentication is logged (ASVS 7.2.1) with the key id, the public half of a key, and never
/// with what was presented; the caller only learns 401.
pub(crate) fn refused(key_id: Option<&str>, reason: &'static str) -> ApiError {
    tracing::warn!(key_id = key_id.unwrap_or("-"), reason, "authentication failed");
    ApiError::unauthorized()
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let presented = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| refused(None, "no bearer API key"))?;
        let pepper = &st.cfg.api_key_pepper;
        let (sandbox, (key_id, hash)) = match crypto::parse_key(pepper, SANDBOX_KEY_PREFIX, presented.trim()) {
            Some(k) => (true, k),
            None => (
                false,
                crypto::parse_api_key(pepper, presented.trim()).ok_or_else(|| refused(None, "malformed API key"))?,
            ),
        };
        let per_minute =
            if sandbox { st.cfg.cluster.sandbox_rate_limit_per_minute } else { st.cfg.rate_limit_per_minute };
        // Only requests that prove the key's secret count against its limit (the key id is not secret: anyone
        // could otherwise use up somebody else's limit), and unknown ids leave no state anywhere. A key already
        // over its limit on this replica is refused without asking the database; any other attempt costs one
        // indexed read.
        if st.local_limiter.exhausted(&key_id, per_minute, crate::now_secs()) {
            return Err(rate_limited(st));
        }
        // A key revoked with a grace period (a rotation, docs/PARTNERS.md) works until then.
        let row: Option<(Uuid, Vec<u8>, Vec<String>, bool, bool)> = sqlx::query_as(
            "SELECT k.client_id, k.hash, k.scopes, c.disabled OR c.operator_suspended, c.sandbox FROM api_keys k JOIN clients c ON c.id = k.client_id
             WHERE k.id = $1 AND (k.revoked_at IS NULL OR k.revoked_at > now())",
        )
        .bind(&key_id)
        .fetch_optional(&st.db)
        .await?;
        let Some((client_id, stored, scopes, disabled, client_sandbox)) = row else {
            return Err(refused(Some(&key_id), "unknown or revoked key"));
        };
        if !crypto::ct_eq(&stored, &hash) {
            return Err(refused(Some(&key_id), "wrong secret"));
        }
        // A production key edited to look like a test key, or the reverse, is no key.
        if sandbox != client_sandbox {
            return Err(refused(Some(&key_id), "key kind does not match the account"));
        }
        if disabled {
            return Err(refused(Some(&key_id), "client disabled"));
        }
        // Cluster-wide (every replica shares the bucket).
        if !crate::limits::allow(st, &key_id, per_minute).await? {
            return Err(rate_limited(st));
        }
        // Best effort; a failure here must not fail the request.
        let _ = sqlx::query("UPDATE api_keys SET last_used_at = now() WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')")
            .bind(&key_id)
            .execute(&st.db)
            .await;
        let slot = crate::limits::acquire(
            st,
            &format!("client:{client_id}"),
            st.cfg.cluster.client_max_concurrent,
            st.cfg.request_timeout + std::time::Duration::from_secs(5),
        )
        .await?;
        let Some(slot) = slot else {
            crate::metrics::inc(&st.metrics.quota_refused);
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many requests in progress for this account; retry shortly",
            ));
        };
        // Kept by the API's middleware and given back before the answer; elsewhere released when the caller is done.
        let slot = match parts.extensions.get::<crate::limits::SlotHolder>() {
            Some(holder) => {
                holder.keep(slot);
                None
            }
            None => Some(Arc::new(slot)),
        };
        Ok(Caller { client_id, key_id, scopes, sandbox, slot })
    }
}
