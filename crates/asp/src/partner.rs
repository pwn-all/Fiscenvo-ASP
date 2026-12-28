//! Partners (docs/PARTNERS.md): ERP and accounting vendors that resell e-invoicing to their customers. A partner
//! owns client companies and manages them through `/v1/partner` with a partner key (`fasp_partner_…`, created by
//! the operator, hashed at rest, own scopes and rate limit): clients (sandbox freely, production when the operator
//! allowed it), their API keys (scopes no wider than the partner may grant), their participants (submitted for the
//! operator's verification; a sandbox account's are usable at once), usage, and a webhook for client events.
//! A partner never sees another partner's clients (every query is scoped by its id; others' ids answer 404) and
//! never reads a client's documents. Every change is in the audit log. The operator's commands for all of this
//! are here too ([`cli`]).

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::api::{NewParticipant, UsageQuery};
use crate::auth::{PARTNER_KEY_PREFIX, SCOPES, refused};
use crate::crypto;
use crate::end_user::EndUser;
use crate::error::{ApiError, ApiResult, JsonBody, Params};

/// What a partner key may do: read its clients (with their keys' metadata, participants and usage), change them
/// (create, rename, suspend, reactivate, submit participants), issue and revoke their keys, set its webhook.
pub const PARTNER_SCOPES: [&str; 4] = ["clients:read", "clients:write", "keys:write", "webhooks:write"];

/// The longest a rotated key keeps working.
pub const MAX_GRACE_SECS: u64 = 7 * 24 * 3600;

/// Partner bodies are small JSON.
const MAX_BODY: usize = 64 * 1024;
/// What one partner may create: each client has its own quotas and each key its own rate limit, so neither may
/// multiply without bound. Clients per partner, and live keys (not revoked, or in a rotation's grace) per client.
pub const MAX_CLIENTS: i64 = 10_000;
pub const MAX_LIVE_KEYS: i64 = 100;
/// Of those clients, sandbox ones: each has its own daily quota (SANDBOX_DAILY_DOCUMENTS), so their number bounds
/// what a partner's tests may store. Production clients are the operator's decision (`production_allowed`).
pub const MAX_SANDBOX_CLIENTS: i64 = 100;

// ---- authentication -----------------------------------------------------------------------------------------

/// An authenticated partner. Partner keys live in their own table with their own prefix: a client key is never a
/// partner key (401 here), and a partner key is never a client key (401 on the client API).
#[derive(Debug, Clone)]
pub struct Partner {
    pub partner_id: Uuid,
    pub key_id: String,
    pub scopes: Vec<String>,
    pub production_allowed: bool,
    pub grantable: Vec<String>,
    pub slot: Option<Arc<crate::limits::Slot>>,
}

impl Partner {
    pub fn require(&self, scope: &str) -> ApiResult<()> {
        if self.scopes.iter().any(|s| s == scope) {
            Ok(())
        } else {
            Err(ApiError::forbidden(format!("this partner key lacks the {scope} scope")))
        }
    }

    /// Who did it, as the audit log names it.
    pub fn actor(&self) -> String {
        format!("partner_key:{}", self.key_id)
    }
}

// Same steps as `auth::Caller` (the rate limit charged only once the secret is proven, a constant-time compare,
// one 401 for every failure, a concurrency slot), on the partner tables and with PARTNER_RATE_LIMIT_PER_MINUTE.
impl FromRequestParts<AppState> for Partner {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let presented = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| refused(None, "no bearer partner key"))?;
        let (key_id, hash) = crypto::parse_key(&st.cfg.api_key_pepper, PARTNER_KEY_PREFIX, presented.trim())
            .ok_or_else(|| refused(None, "malformed partner key"))?;
        // Wrong secrets and unknown ids count against nothing and leave no state (`auth::Caller`).
        let (bucket, per_minute) = (format!("partner:{key_id}"), st.cfg.cluster.partner_rate_limit_per_minute);
        if st.local_limiter.exhausted(&bucket, per_minute, crate::now_secs()) {
            return Err(crate::auth::rate_limited(st));
        }
        let row: Option<(Uuid, Vec<u8>, Vec<String>, bool, bool, Vec<String>)> = sqlx::query_as(
            "SELECT k.partner_id, k.hash, k.scopes, p.disabled, p.production_allowed, p.grantable_scopes
               FROM partner_keys k JOIN partners p ON p.id = k.partner_id WHERE k.id = $1 AND k.revoked_at IS NULL",
        )
        .bind(&key_id)
        .fetch_optional(&st.db)
        .await?;
        let Some((partner_id, stored, scopes, disabled, production_allowed, grantable)) = row else {
            return Err(refused(Some(&key_id), "unknown or revoked partner key"));
        };
        if !crypto::ct_eq(&stored, &hash) {
            return Err(refused(Some(&key_id), "wrong secret"));
        }
        if disabled {
            return Err(refused(Some(&key_id), "partner disabled"));
        }
        if !crate::limits::allow(st, &bucket, per_minute).await? {
            return Err(crate::auth::rate_limited(st));
        }
        let _ = sqlx::query("UPDATE partner_keys SET last_used_at = now() WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')")
            .bind(&key_id)
            .execute(&st.db)
            .await;
        let slot = crate::limits::acquire(
            st,
            &format!("partner:{partner_id}"),
            st.cfg.cluster.client_max_concurrent,
            st.cfg.request_timeout + std::time::Duration::from_secs(5),
        )
        .await?;
        let Some(slot) = slot else {
            crate::metrics::inc(&st.metrics.quota_refused);
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many requests in progress for this partner; retry shortly",
            ));
        };
        let slot = match parts.extensions.get::<crate::limits::SlotHolder>() {
            Some(holder) => {
                holder.keep(slot);
                None
            }
            None => Some(Arc::new(slot)),
        };
        Ok(Partner { partner_id, key_id, scopes, production_allowed, grantable, slot })
    }
}

// ---- routes -------------------------------------------------------------------------------------------------

pub fn router(st: AppState) -> Router {
    Router::new()
        .route("/v1/partner/me", get(me))
        .route("/v1/partner/clients", post(create_client).get(list_clients))
        .route("/v1/partner/clients/{id}", get(one_client).patch(update_client))
        .route("/v1/partner/clients/{id}/suspend", post(suspend))
        .route("/v1/partner/clients/{id}/reactivate", post(reactivate))
        .route("/v1/partner/clients/{id}/keys", post(issue_key).get(list_keys))
        .route("/v1/partner/clients/{id}/keys/{key_id}", delete(revoke_key))
        .route("/v1/partner/clients/{id}/keys/{key_id}/rotate", post(rotate_key))
        .route("/v1/partner/clients/{id}/participants", post(add_participant).get(participants))
        .route("/v1/partner/clients/{id}/participants/{participant_id}", delete(remove_participant))
        .route("/v1/partner/clients/{id}/participants/{participant_id}/end-user", patch(change_end_user))
        .route("/v1/partner/clients/{id}/usage", get(client_usage))
        .route("/v1/partner/usage", get(usage))
        .route("/v1/partner/webhook", put(set_webhook).delete(delete_webhook))
        // Partner bodies are small: a larger one is refused after authentication (413). Nothing waits for a body
        // before that: this tree runs inside the request slots (`crate::limit`).
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(st)
}

/// A name or label: 1 to `max` bytes after trimming, no control characters.
pub(crate) fn text(v: &str, what: &str, max: usize) -> ApiResult<String> {
    let t = v.trim();
    if t.is_empty() || t.len() > max || t.chars().any(char::is_control) {
        return Err(ApiError::bad_request(format!("{what} is 1 to {max} bytes, no control characters")));
    }
    Ok(t.to_string())
}

/// Records an action (never a secret) in the caller's transaction.
pub async fn audit(
    conn: &mut sqlx::PgConnection,
    actor: &str,
    partner: Option<Uuid>,
    client: Option<Uuid>,
    action: &str,
    target: &str,
    detail: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (actor, partner_id, client_id, action, target, detail) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(actor)
    .bind(partner)
    .bind(client)
    .bind(action)
    .bind(target)
    .bind(detail)
    .execute(conn)
    .await?;
    Ok(())
}

async fn me(State(st): State<AppState>, p: Partner) -> ApiResult<Json<Value>> {
    let (name, webhook): (String, Option<String>) =
        sqlx::query_as("SELECT name, webhook_url FROM partners WHERE id = $1")
            .bind(p.partner_id)
            .fetch_one(&st.db)
            .await?;
    Ok(Json(json!({ "partner_id": p.partner_id, "name": name, "key_id": p.key_id, "scopes": p.scopes,
                    "production_allowed": p.production_allowed, "grantable_scopes": p.grantable, "webhook_url": webhook })))
}

type ClientRow = (Uuid, String, bool, bool, time::OffsetDateTime);

// Suspended by its partner (`disabled`) or by the operator (`operator_suspended`): either stops its keys.
const CLIENT_COLUMNS: &str = "id, name, sandbox, disabled OR operator_suspended, created_at";

fn client_json(r: &ClientRow) -> Value {
    json!({ "id": r.0, "name": r.1, "sandbox": r.2, "status": if r.3 { "suspended" } else { "active" },
            "created_at": crate::rfc3339(r.4) })
}

/// One of this partner's clients; anything else (another partner's, an operator's, none) is 404.
async fn owned(st: &AppState, p: &Partner, id: &str) -> ApiResult<ClientRow> {
    let id = Uuid::parse_str(id).map_err(|_| ApiError::not_found())?;
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {CLIENT_COLUMNS} FROM clients WHERE id = $1 AND partner_id = $2"
    )))
    .bind(id)
    .bind(p.partner_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or_else(ApiError::not_found)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewClient {
    name: String,
    /// Default true: every integration starts in the sandbox.
    sandbox: Option<bool>,
}

async fn create_client(
    State(st): State<AppState>,
    p: Partner,
    JsonBody(b): JsonBody<NewClient>,
) -> ApiResult<Response> {
    p.require("clients:write")?;
    let name = text(&b.name, "name", 300)?;
    let sandbox = b.sandbox.unwrap_or(true);
    let mut tx = st.db.begin().await?;
    // The partner's row, locked: its creations go one at a time, and the operator's `partner-set` waits. The policy
    // is read from the locked row (the one authentication read may be older), and the clients are counted in a
    // statement of their own, so the count includes what the previous holder of the lock committed.
    let (production_allowed, disabled): (bool, bool) =
        sqlx::query_as("SELECT production_allowed, disabled FROM partners WHERE id = $1 FOR UPDATE")
            .bind(p.partner_id)
            .fetch_one(&mut *tx)
            .await?;
    if disabled {
        return Err(refused(Some(&p.key_id), "partner disabled"));
    }
    if !sandbox && !production_allowed {
        return Err(ApiError::forbidden(
            "this partner may create sandbox clients only; the operator allows production clients (docs/PARTNERS.md, \"Going live\")",
        ));
    }
    let (clients, sandboxes): (i64, i64) =
        sqlx::query_as("SELECT count(*), count(*) FILTER (WHERE sandbox) FROM clients WHERE partner_id = $1")
            .bind(p.partner_id)
            .fetch_one(&mut *tx)
            .await?;
    if clients >= MAX_CLIENTS {
        return Err(ApiError::conflict(format!(
            "this partner already has {MAX_CLIENTS} clients; ask the operator to remove the ones no longer used"
        )));
    }
    if sandbox && sandboxes >= MAX_SANDBOX_CLIENTS {
        return Err(ApiError::conflict(format!(
            "this partner has {MAX_SANDBOX_CLIENTS} sandbox clients, the most it may have; ask the operator to remove some"
        )));
    }
    let id = create_client_in(&mut tx, &name, sandbox, Some(p.partner_id), &p.actor()).await?;
    tx.commit().await?;
    let row = owned(&st, &p, &id.to_string()).await?;
    Ok((StatusCode::CREATED, Json(client_json(&row))).into_response())
}

/// A new client company (the partner API and `fiscenvo-asp client-create`), audited.
pub async fn create_client_in(
    conn: &mut sqlx::PgConnection,
    name: &str,
    sandbox: bool,
    partner: Option<Uuid>,
    actor: &str,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name, sandbox, partner_id) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(name)
        .bind(sandbox)
        .bind(partner)
        .execute(&mut *conn)
        .await?;
    audit(conn, actor, partner, Some(id), "client.create", &id.to_string(), json!({ "sandbox": sandbox })).await?;
    Ok(id)
}

#[derive(Deserialize)]
struct ClientList {
    sandbox: Option<bool>,
    status: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
}

/// Oldest first; the next page with `after` = `next_after`.
async fn list_clients(State(st): State<AppState>, p: Partner, Params(q): Params<ClientList>) -> ApiResult<Json<Value>> {
    p.require("clients:read")?;
    let disabled = match q.status.as_deref() {
        None => None,
        Some("active") => Some(false),
        Some("suspended") => Some(true),
        Some(_) => return Err(ApiError::bad_request("status is active or suspended")),
    };
    let after = q
        .after
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| ApiError::bad_request("after is a client id"))?;
    let rows: Vec<ClientRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {CLIENT_COLUMNS} FROM clients WHERE partner_id = $1 AND ($2::bool IS NULL OR sandbox = $2)
            AND ($3::bool IS NULL OR (disabled OR operator_suspended) = $3)
            AND ($4::uuid IS NULL OR (created_at, id) > (SELECT created_at, id FROM clients WHERE id = $4 AND partner_id = $1))
          ORDER BY created_at, id LIMIT $5"
    )))
    .bind(p.partner_id)
    .bind(q.sandbox)
    .bind(disabled)
    .bind(after)
    .bind(q.limit.unwrap_or(50).clamp(1, 200))
    .fetch_all(&st.read_db)
    .await?;
    let next = rows.last().map(|r| r.0);
    Ok(Json(json!({ "items": rows.iter().map(client_json).collect::<Vec<_>>(), "next_after": next })))
}

async fn one_client(State(st): State<AppState>, p: Partner, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    p.require("clients:read")?;
    Ok(Json(client_json(&owned(&st, &p, &id).await?)))
}

/// Only the name can change: `sandbox`, the partner, the status and the id are refused as unknown fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientUpdate {
    name: String,
}

async fn update_client(
    State(st): State<AppState>,
    p: Partner,
    Path(id): Path<String>,
    JsonBody(b): JsonBody<ClientUpdate>,
) -> ApiResult<Json<Value>> {
    p.require("clients:write")?;
    let c = owned(&st, &p, &id).await?;
    let name = text(&b.name, "name", 300)?;
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE clients SET name = $2 WHERE id = $1").bind(c.0).bind(&name).execute(&mut *tx).await?;
    audit(
        &mut tx,
        &p.actor(),
        Some(p.partner_id),
        Some(c.0),
        "client.update",
        &c.0.to_string(),
        json!({ "name": name }),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(client_json(&owned(&st, &p, &id).await?)))
}

async fn suspend(State(st): State<AppState>, p: Partner, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    set_suspended_api(st, p, id, true).await
}

async fn reactivate(State(st): State<AppState>, p: Partner, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    set_suspended_api(st, p, id, false).await
}

async fn set_suspended_api(st: AppState, p: Partner, id: String, suspended: bool) -> ApiResult<Json<Value>> {
    p.require("clients:write")?;
    let c = owned(&st, &p, &id).await?;
    let mut tx = st.db.begin().await?;
    let (held,): (bool,) = sqlx::query_as("SELECT operator_suspended FROM clients WHERE id = $1 FOR UPDATE")
        .bind(c.0)
        .fetch_one(&mut *tx)
        .await?;
    if held && !suspended {
        return Err(ApiError::forbidden("the operator suspended this client; only the operator reactivates it"));
    }
    set_suspended_in(&mut tx, &st, c.0, suspended, false, &p.actor()).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok(Json(client_json(&owned(&st, &p, &id).await?)))
}

/// Whether the partner still holds an un-reactivated suspension on `client` (after the caller has locked the
/// client row). A `client.reactivated` event clears a prior partner suspension when it came from a partner key
/// or when it left the client active (including single-flag operator reactivations written before `status`
/// tracking existed).
async fn partner_suspension_stands(conn: &mut sqlx::PgConnection, client: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM audit_log a
             WHERE a.client_id = $1
               AND a.actor LIKE 'partner_key:%'
               AND a.action = 'client.suspended'
               AND a.id > COALESCE(
                   (SELECT max(a2.id) FROM audit_log a2
                     WHERE a2.client_id = $1
                       AND a2.action = 'client.reactivated'
                       AND (a2.actor LIKE 'partner_key:%'
                            OR COALESCE(a2.detail->>'status', 'active') = 'active')),
                   0
               )
        )",
    )
    .bind(client)
    .fetch_one(&mut *conn)
    .await
}

/// Suspends or reactivates a client: its keys stop (or work again) with the next request, since every request
/// checks the account. Documents already accepted are still sent and reported (they are tax records). The
/// partner's suspension and the `operator`'s are kept apart: the keys work only when neither holds, so a partner
/// cannot lift what the operator imposed. Carried-over pre-0020 operator suspensions keep `disabled = true` for
/// rolling-upgrade compatibility with older API replicas; operator reactivation clears that legacy `disabled` bit
/// too unless the partner holds its own un-reactivated suspension.
pub async fn set_suspended_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    client: Uuid,
    suspended: bool,
    operator: bool,
    actor: &str,
) -> Result<bool, sqlx::Error> {
    // Lock the client row in its own statement before reading suspension ownership or updating flags.
    // Under PostgreSQL Read Committed, a single UPDATE with a subquery takes its statement snapshot before
    // waiting on a concurrent row lock and would miss audit rows committed by the lock holder.
    let current: Option<(Option<Uuid>, bool, bool)> =
        sqlx::query_as("SELECT partner_id, disabled, operator_suspended FROM clients WHERE id = $1 FOR NO KEY UPDATE")
            .bind(client)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((partner, disabled, operator_suspended)) = current else { return Ok(false) };
    let (new_disabled, new_op) = match (operator, suspended) {
        (true, true) => {
            if operator_suspended {
                return Ok(false);
            }
            (disabled, true)
        }
        (true, false) => {
            if !operator_suspended && !(disabled && partner.is_none()) {
                return Ok(false);
            }
            let keep_disabled =
                if partner.is_none() || !disabled { false } else { partner_suspension_stands(conn, client).await? };
            (keep_disabled, false)
        }
        (false, true) => {
            let needs_partner_hold =
                !disabled || (operator_suspended && !partner_suspension_stands(conn, client).await?);
            if !needs_partner_hold {
                return Ok(false);
            }
            (true, operator_suspended)
        }
        (false, false) => {
            if !disabled {
                return Ok(false);
            }
            (false, operator_suspended)
        }
    };
    sqlx::query("UPDATE clients SET disabled = $2, operator_suspended = $3 WHERE id = $1")
        .bind(client)
        .bind(new_disabled)
        .bind(new_op)
        .execute(&mut *conn)
        .await?;
    let now_suspended = new_disabled || new_op;
    let action = if suspended { "client.suspended" } else { "client.reactivated" };
    let detail = json!({ "by": if operator { "operator" } else { "partner" },
                         "status": if now_suspended { "suspended" } else { "active" } });
    audit(conn, actor, partner, Some(client), action, &client.to_string(), detail.clone()).await?;
    crate::webhooks::emit_partner_in(conn, st, client, action, detail).await?;
    Ok(true)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewKey {
    scopes: Option<Vec<String>>,
    label: Option<String>,
}

/// Scopes a partner may put on a client key: known client scopes it was allowed to grant (`allowed`), each once.
fn grantable(allowed: &[String], scopes: &[String]) -> ApiResult<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for s in scopes {
        if !SCOPES.contains(&s.as_str()) {
            return Err(ApiError::bad_request(format!("unknown scope; client key scopes are {}", SCOPES.join(", "))));
        }
        if !allowed.contains(s) {
            return Err(ApiError::forbidden(format!("this partner may not grant {s}")));
        }
        if !out.contains(s) {
            out.push(s.clone());
        }
    }
    Ok(out)
}

/// What the partner may grant now, read under a share lock on its row that the operator's `partner-set` waits for
/// until this transaction ends: a key issued here is either narrowed by a concurrent narrowing (it commits first)
/// or issued under the narrower grant (the narrowing committed first), never left wider.
async fn grants_in(conn: &mut sqlx::PgConnection, p: &Partner) -> ApiResult<Vec<String>> {
    let (allowed, disabled): (Vec<String>, bool) =
        sqlx::query_as("SELECT grantable_scopes, disabled FROM partners WHERE id = $1 FOR SHARE")
            .bind(p.partner_id)
            .fetch_one(conn)
            .await?;
    if disabled {
        return Err(refused(Some(&p.key_id), "partner disabled"));
    }
    Ok(allowed)
}

/// Locks the client's row (its key issues and rotations go one at a time) and counts its live keys (not revoked, or
/// in a rotation's grace) in a statement of its own, so the count includes what the previous holder committed.
async fn live_keys_in(conn: &mut sqlx::PgConnection, client: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query("SELECT 1 FROM clients WHERE id = $1 FOR NO KEY UPDATE").bind(client).execute(&mut *conn).await?;
    sqlx::query_scalar(
        "SELECT count(*) FROM api_keys WHERE client_id = $1 AND (revoked_at IS NULL OR revoked_at > clock_timestamp())",
    )
    .bind(client)
    .fetch_one(conn)
    .await
}

fn too_many_keys() -> ApiError {
    ApiError::conflict(format!(
        "this client already has {MAX_LIVE_KEYS} live keys; revoke the ones no longer used first"
    ))
}

async fn issue_key(
    State(st): State<AppState>,
    p: Partner,
    Path(id): Path<String>,
    JsonBody(b): JsonBody<NewKey>,
) -> ApiResult<Response> {
    p.require("keys:write")?;
    let c = owned(&st, &p, &id).await?;
    let label = b.label.as_deref().map(|l| text(l, "label", 100)).transpose()?;
    let mut tx = st.db.begin().await?;
    let scopes = grantable(&grants_in(&mut tx, &p).await?, &b.scopes.unwrap_or_default())?;
    if live_keys_in(&mut tx, c.0).await? >= MAX_LIVE_KEYS {
        return Err(too_many_keys());
    }
    let (key_id, key) = issue_key_in(&mut tx, &st, c.0, c.2, &scopes, label.as_deref(), &p.actor()).await?;
    tx.commit().await?;
    st.wake.notify_one();
    // The key is shown once; only its hash is stored.
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": key_id, "key": key, "scopes": scopes, "label": label, "sandbox": c.2 })),
    )
        .into_response())
}

/// A new client key (`fasp_test_…` for a sandbox account), audited and told to the partner (`key.created`).
pub async fn issue_key_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    client: Uuid,
    sandbox: bool,
    scopes: &[String],
    label: Option<&str>,
    actor: &str,
) -> Result<(String, String), sqlx::Error> {
    let (key_id, key, hash) = crypto::new_key(&st.cfg.api_key_pepper, key_prefix(sandbox));
    sqlx::query("INSERT INTO api_keys (id, client_id, hash, scopes, label) VALUES ($1, $2, $3, $4, $5)")
        .bind(&key_id)
        .bind(client)
        .bind(hash)
        .bind(scopes)
        .bind(label)
        .execute(&mut *conn)
        .await?;
    let partner = partner_of(conn, client).await?;
    audit(conn, actor, partner, Some(client), "key.create", &key_id, json!({ "scopes": scopes })).await?;
    crate::webhooks::emit_partner_in(conn, st, client, "key.created", json!({ "key_id": key_id, "scopes": scopes }))
        .await?;
    Ok((key_id, key))
}

/// Client keys of a sandbox account are `fasp_test_…`, visibly not live ones.
pub fn key_prefix(sandbox: bool) -> &'static str {
    if sandbox { crate::auth::SANDBOX_KEY_PREFIX } else { crate::auth::KEY_PREFIX }
}

pub(crate) async fn partner_of(conn: &mut sqlx::PgConnection, client: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    let r: Option<(Option<Uuid>,)> =
        sqlx::query_as("SELECT partner_id FROM clients WHERE id = $1").bind(client).fetch_optional(conn).await?;
    Ok(r.and_then(|r| r.0))
}

async fn list_keys(State(st): State<AppState>, p: Partner, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    p.require("clients:read")?;
    let c = owned(&st, &p, &id).await?;
    let rows: Vec<(
        String,
        Vec<String>,
        Option<String>,
        time::OffsetDateTime,
        Option<time::OffsetDateTime>,
        Option<time::OffsetDateTime>,
        bool,
    )> = sqlx::query_as(
        "SELECT id, scopes, label, created_at, last_used_at, revoked_at, revoked_at IS NULL OR revoked_at > now()
               FROM api_keys WHERE client_id = $1 ORDER BY created_at, id",
    )
    .bind(c.0)
    .fetch_all(&st.db)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(id, scopes, label, created, used, revoked, active)| {
            json!({ "id": id, "scopes": scopes, "label": label, "created_at": crate::rfc3339(created),
                    "last_used_at": used.map(crate::rfc3339), "revoked_at": revoked.map(crate::rfc3339), "active": active })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

async fn revoke_key(
    State(st): State<AppState>,
    p: Partner,
    Path((id, key_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    p.require("keys:write")?;
    let c = owned(&st, &p, &id).await?;
    let mut tx = st.db.begin().await?;
    if revoke_key_in(&mut tx, &st, Some(c.0), &key_id, 0, &p.actor()).await?.is_none() {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    st.wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

/// Revokes a client key now or after `grace_secs` (a rotation), only while it works, and never later than it was
/// already due to end; `client` scopes it to one account (None: the operator, by key id). Audited and told to the
/// partner (`key.revoked`). Returns when the key stops working, as recorded; None when there was no such key.
pub async fn revoke_key_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    client: Option<Uuid>,
    key_id: &str,
    grace_secs: u64,
    actor: &str,
) -> Result<Option<time::OffsetDateTime>, sqlx::Error> {
    let row: Option<(Uuid, time::OffsetDateTime)> = sqlx::query_as(
        "UPDATE api_keys SET revoked_at = LEAST(coalesce(revoked_at, 'infinity'), clock_timestamp() + make_interval(secs => $3))
          WHERE id = $1 AND ($2::uuid IS NULL OR client_id = $2) AND (revoked_at IS NULL OR revoked_at > clock_timestamp())
          RETURNING client_id, revoked_at",
    )
    .bind(key_id)
    .bind(client)
    .bind(grace_secs as f64)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((client, at)) = row else { return Ok(None) };
    let partner = partner_of(conn, client).await?;
    let detail = json!({ "key_id": key_id, "revoked_at": crate::rfc3339(at) });
    audit(conn, actor, partner, Some(client), "key.revoke", key_id, detail.clone()).await?;
    crate::webhooks::emit_partner_in(conn, st, client, "key.revoked", detail).await?;
    Ok(Some(at))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Rotation {
    grace_seconds: Option<u64>,
}

/// A new key with the old one's scopes and label; the old one keeps working `grace_seconds` (at most 7 days). A key
/// is replaced once: while it is in its grace period another rotation is refused (409), so retries and concurrent
/// calls never leave several replacements; `DELETE` ends the grace period at once.
async fn rotate_key(
    State(st): State<AppState>,
    p: Partner,
    Path((id, key_id)): Path<(String, String)>,
    crate::error::OptionalJsonBody(r): crate::error::OptionalJsonBody<Rotation>,
) -> ApiResult<Response> {
    p.require("keys:write")?;
    let c = owned(&st, &p, &id).await?;
    let grace = r.grace_seconds.unwrap_or(0);
    if grace > MAX_GRACE_SECS {
        return Err(ApiError::bad_request(format!("grace_seconds is at most {MAX_GRACE_SECS}")));
    }
    let mut tx = st.db.begin().await?;
    let allowed = grants_in(&mut tx, &p).await?;
    // With a grace period both keys work for a while: one more live key, within the client's cap. Without one the
    // old key ends at once, so a client at the cap may still rotate.
    if live_keys_in(&mut tx, c.0).await? >= MAX_LIVE_KEYS && grace > 0 {
        return Err(too_many_keys());
    }
    // Locked: a concurrent rotation of the same key waits here and then finds it being replaced.
    let old: Option<(Vec<String>, Option<String>, bool)> = sqlx::query_as(
        "SELECT scopes, label, revoked_at IS NOT NULL FROM api_keys
          WHERE id = $1 AND client_id = $2 AND (revoked_at IS NULL OR revoked_at > clock_timestamp()) FOR UPDATE",
    )
    .bind(&key_id)
    .bind(c.0)
    .fetch_optional(&mut *tx)
    .await?;
    let (scopes, label, ending) = old.ok_or_else(ApiError::not_found)?;
    if ending {
        return Err(ApiError::conflict(
            "this key is already being replaced (it is in its grace period); revoke it to end that now",
        ));
    }
    // The operator may have narrowed what this partner grants since: a rotation never keeps a wider key alive.
    let scopes = grantable(&allowed, &scopes)?;
    let until =
        revoke_key_in(&mut tx, &st, Some(c.0), &key_id, grace, &p.actor()).await?.ok_or_else(ApiError::not_found)?;
    let (new_id, key) = issue_key_in(&mut tx, &st, c.0, c.2, &scopes, label.as_deref(), &p.actor()).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": new_id, "key": key, "scopes": scopes, "label": label, "sandbox": c.2,
                     "replaces": key_id, "replaced_key_works_until": crate::rfc3339(until) })),
    )
        .into_response())
}

/// A participant for a client: `evidence` (any JSON object up to 8 KiB, kept sealed) is for the operator who
/// verifies it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartnerParticipant {
    identifier: String,
    name: String,
    country: Option<String>,
    specifications: Option<Vec<String>>,
    tax_id: Option<String>,
    directory: Option<bool>,
    evidence: Option<Value>,
    end_user: Option<EndUser>,
}

pub const MAX_EVIDENCE: usize = 8 * 1024;

async fn add_participant(
    State(st): State<AppState>,
    p: Partner,
    Path(id): Path<String>,
    JsonBody(b): JsonBody<PartnerParticipant>,
) -> ApiResult<Response> {
    p.require("clients:write")?;
    let c = owned(&st, &p, &id).await?;
    if let Some(e) = &b.evidence
        && (!e.is_object() || e.to_string().len() > MAX_EVIDENCE)
    {
        return Err(ApiError::bad_request(format!("evidence is a JSON object of at most {MAX_EVIDENCE} bytes")));
    }
    let np = NewParticipant {
        identifier: b.identifier,
        name: b.name,
        country: b.country,
        specifications: b.specifications,
        tax_id: b.tax_id,
        end_user: b.end_user,
        directory: b.directory,
    };
    let evidence = b.evidence.as_ref();
    let v = crate::api::create_participant(&st, c.0, c.2, np, evidence, &p.actor(), Some(p.partner_id)).await?;
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

/// Completes or changes the record of a client's end user, as the client can itself.
async fn change_end_user(
    State(st): State<AppState>,
    p: Partner,
    Path((id, participant)): Path<(String, String)>,
    JsonBody(u): JsonBody<EndUser>,
) -> ApiResult<Json<Value>> {
    p.require("clients:write")?;
    let c = owned(&st, &p, &id).await?;
    let participant = Uuid::parse_str(&participant).map_err(|_| ApiError::not_found())?;
    Ok(Json(crate::api::change_end_user_of(&st, c.0, participant, &u, &p.actor()).await?))
}

/// Takes a client's participant off the network, as the client can itself.
async fn remove_participant(
    State(st): State<AppState>,
    p: Partner,
    Path((id, participant)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    p.require("clients:write")?;
    let c = owned(&st, &p, &id).await?;
    let participant = Uuid::parse_str(&participant).map_err(|_| ApiError::not_found())?;
    let mut tx = st.db.begin().await?;
    let removed = crate::api::remove_participant_in(&mut tx, Some(c.0), participant).await?;
    let (_, value, answer) = removed.ok_or_else(ApiError::not_found)?;
    let (target, detail) = (participant.to_string(), json!({ "identifier": value }));
    audit(&mut tx, &p.actor(), Some(p.partner_id), Some(c.0), "participant.remove", &target, detail).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok(answer)
}

/// Every participant of the client, the removed and refused ones too (`deleted`, with the reason).
async fn participants(State(st): State<AppState>, p: Partner, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    p.require("clients:read")?;
    let c = owned(&st, &p, &id).await?;
    let rows: Vec<crate::api::ParticipantRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM participants WHERE client_id = $1 ORDER BY created_at, id",
        crate::api::PARTICIPANT_COLUMNS
    )))
    .bind(c.0)
    .fetch_all(&st.db)
    .await?;
    Ok(Json(json!({ "items": rows.iter().map(crate::api::participant_json).collect::<Vec<_>>() })))
}

async fn client_usage(
    State(st): State<AppState>,
    p: Partner,
    Path(id): Path<String>,
    Params(q): Params<UsageQuery>,
) -> ApiResult<Json<Value>> {
    p.require("clients:read")?;
    let c = owned(&st, &p, &id).await?;
    Ok(Json(crate::api::usage_of(&st, c.0, &q).await?))
}

#[derive(Deserialize)]
struct Range {
    from: String,
    to: String,
}

/// Every client's documents in the range, and the totals: production clients' (`total`, what a bill is made from)
/// and sandbox clients' (`sandbox_total`) apart.
async fn usage(State(st): State<AppState>, p: Partner, Params(q): Params<Range>) -> ApiResult<Json<Value>> {
    p.require("clients:read")?;
    let (from, to) = crate::api::usage_range(&q.from, &q.to)?;
    let rows: Vec<(Uuid, String, bool, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT c.id, c.name, c.sandbox,
                count(d.id) FILTER (WHERE d.direction = 'outbound' AND d.state <> 'rejected'),
                count(d.id) FILTER (WHERE d.direction = 'outbound' AND d.state = 'rejected'),
                count(d.id) FILTER (WHERE d.direction = 'inbound' AND d.state <> 'rejected'),
                count(d.id) FILTER (WHERE d.direction = 'inbound' AND d.state = 'rejected')
           FROM clients c LEFT JOIN documents d ON d.client_id = c.id AND d.created_at >= $2 AND d.created_at < $3
          WHERE c.partner_id = $1 GROUP BY c.id ORDER BY c.created_at, c.id",
    )
    .bind(p.partner_id)
    .bind(from)
    .bind(to)
    .fetch_all(&st.read_db)
    .await?;
    let (mut total, mut sandbox_total) = ([0i64; 4], [0i64; 4]);
    let counts =
        |n: [i64; 4]| json!({ "outbound": n[0], "outbound_rejected": n[1], "inbound": n[2], "inbound_rejected": n[3] });
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, sandbox, o, or, i, ir)| {
            let sum = if sandbox { &mut sandbox_total } else { &mut total };
            for (t, n) in sum.iter_mut().zip([o, or, i, ir]) {
                *t += n;
            }
            let mut v = counts([o, or, i, ir]);
            v["client_id"] = json!(id);
            v["name"] = json!(name);
            v["sandbox"] = json!(sandbox);
            v
        })
        .collect();
    Ok(Json(json!({ "from": q.from, "to": q.to, "clients": items, "total": counts(total),
                    "sandbox_total": counts(sandbox_total) })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartnerWebhook {
    url: String,
}

/// Sets the partner's webhook URL and returns a new signing secret (shown once). Events: docs/PARTNERS.md.
async fn set_webhook(
    State(st): State<AppState>,
    p: Partner,
    JsonBody(w): JsonBody<PartnerWebhook>,
) -> ApiResult<Json<Value>> {
    p.require("webhooks:write")?;
    let url = crate::webhooks::check_url(&w.url, st.cfg.allow_private_network).map_err(ApiError::bad_request)?;
    let secret = format!("whsec_{}", crypto::hex(&crypto::random_bytes::<32>()));
    let sealed = st.vault.seal(&format!("partner:{}:webhook", p.partner_id), secret.as_bytes());
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE partners SET webhook_url = $2, webhook_secret = $3 WHERE id = $1")
        .bind(p.partner_id)
        .bind(&url)
        .bind(sealed)
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &p.actor(), Some(p.partner_id), None, "webhook.set", &url, json!({})).await?;
    tx.commit().await?;
    Ok(Json(json!({ "url": url, "secret": secret })))
}

async fn delete_webhook(State(st): State<AppState>, p: Partner) -> ApiResult<StatusCode> {
    p.require("webhooks:write")?;
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE partners SET webhook_url = NULL, webhook_secret = NULL WHERE id = $1")
        .bind(p.partner_id)
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &p.actor(), Some(p.partner_id), None, "webhook.delete", "", json!({})).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Tells the client's partner what happened to one of its participants (`participant.verified`, `.registered`,
/// `.failed`), in the caller's transaction; audited when a person did it (`actor`).
pub async fn participant_event_in(
    conn: &mut sqlx::PgConnection,
    st: &AppState,
    client: Uuid,
    participant: Uuid,
    identifier: &str,
    event: &str,
    actor: Option<&str>,
) -> Result<(), sqlx::Error> {
    let status: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, status_detail FROM participants WHERE id = $1")
            .bind(participant)
            .fetch_optional(&mut *conn)
            .await?;
    let (status, detail) = status.unwrap_or_default();
    let data =
        json!({ "participant_id": participant, "identifier": identifier, "status": status, "status_detail": detail });
    if let Some(actor) = actor {
        let partner = partner_of(conn, client).await?;
        let action = event.replace("participant.verified", "participant.verify");
        audit(conn, actor, partner, Some(client), &action, &participant.to_string(), data.clone()).await?;
    }
    crate::webhooks::emit_partner_in(conn, st, client, event, data).await
}

// ---- the operator's commands ----------------------------------------------------------------------------------

pub const CLI_USAGE: &str = "
  fiscenvo-asp client-create <name> [sandbox|production] [partner-id]   (default production, no partner)
  fiscenvo-asp client-suspend <client-id>   (every key stops at once; its partner cannot lift it)  |  client-reactivate <client-id>
  fiscenvo-asp key-create <client-id> [scope,scope,...] [label]   (fasp_test_ keys for a sandbox account)
  fiscenvo-asp key-revoke <key-id>
  fiscenvo-asp partner-create <name>   (sandbox clients only until partner-set <id> production on)
  fiscenvo-asp partner-list  |  partner-show <partner-id>
  fiscenvo-asp partner-set <partner-id> production on|off | scopes <scope,...> (its clients' keys narrowed too) | disabled on|off
  fiscenvo-asp partner-key-create <partner-id> [scope,scope,...] [label]
  fiscenvo-asp partner-key-revoke <key-id>
  fiscenvo-asp partner-audit <partner-id> [count]
  fiscenvo-asp participant-pending   (claims awaiting verification, with the partner's evidence and what the end user's record lacks)
  fiscenvo-asp participant-reject <participant-id> <reason>
  fiscenvo-asp sandbox-cleanup   (removes sandbox documents past SANDBOX_RETENTION_DAYS now)";

pub const CLI_COMMANDS: [&str; 15] = [
    "client-create",
    "client-suspend",
    "client-reactivate",
    "key-create",
    "key-revoke",
    "partner-create",
    "partner-list",
    "partner-set",
    "partner-key-create",
    "partner-key-revoke",
    "partner-audit",
    "participant-pending",
    "participant-reject",
    "sandbox-cleanup",
    "partner-show",
];

pub(crate) const OPERATOR: &str = "operator";

fn uuid(s: &str, what: &str) -> Result<Uuid, String> {
    Uuid::parse_str(s).map_err(|_| format!("{what} is a UUID"))
}

pub(crate) fn on_off(s: &str) -> Result<bool, String> {
    match s {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("expected on or off".into()),
    }
}

/// A comma-separated scope list, each from `known`; `default` when absent.
fn scope_list(arg: Option<&String>, known: &[&str]) -> Result<Vec<String>, String> {
    let scopes: Vec<String> = match arg {
        Some(s) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        None => known.iter().map(|s| s.to_string()).collect(),
    };
    if let Some(bad) = scopes.iter().find(|s| !known.contains(&s.as_str())) {
        return Err(format!("unknown scope {bad}; scopes are {}", known.join(",")));
    }
    Ok(scopes)
}

/// Runs one of [`CLI_COMMANDS`]; Ok is what to print (ids, a key shown once, listings).
pub async fn cli(st: &AppState, cmd: &str, args: &[String]) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let mut tx = st.db.begin().await.map_err(e)?;
    let out = match (cmd, args) {
        ("client-create", [name, rest @ ..]) => {
            let sandbox = match rest.first().map(String::as_str) {
                None | Some("production") => false,
                Some("sandbox") => true,
                Some(_) => return Err("the account is sandbox or production".into()),
            };
            let partner = rest.get(1).map(|p| uuid(p, "partner id")).transpose()?;
            create_client_in(&mut tx, name, sandbox, partner, OPERATOR).await.map_err(e)?.to_string()
        }
        ("client-suspend" | "client-reactivate", [id]) => {
            let suspend = cmd == "client-suspend";
            if !set_suspended_in(&mut tx, st, uuid(id, "client id")?, suspend, true, OPERATOR).await.map_err(e)? {
                return Err("no such client, or it is already so".into());
            }
            String::new()
        }
        ("key-create", [client, rest @ ..]) => {
            let client = uuid(client, "client id")?;
            let scopes = scope_list(rest.first(), &SCOPES)?;
            let sandbox: Option<(bool,)> = sqlx::query_as("SELECT sandbox FROM clients WHERE id = $1")
                .bind(client)
                .fetch_optional(&mut *tx)
                .await
                .map_err(e)?;
            let (sandbox,) = sandbox.ok_or("no such client")?;
            // The key is shown once; only its hash is stored.
            issue_key_in(&mut tx, st, client, sandbox, &scopes, rest.get(1).map(String::as_str), OPERATOR)
                .await
                .map_err(e)?
                .1
        }
        ("key-revoke", [key_id]) => {
            if revoke_key_in(&mut tx, st, None, key_id, 0, OPERATOR).await.map_err(e)?.is_none() {
                return Err("no such active key".into());
            }
            String::new()
        }
        ("partner-create", [name]) => {
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO partners (id, name, grantable_scopes) VALUES ($1, $2, $3)")
                .bind(id)
                .bind(name)
                .bind(SCOPES.to_vec())
                .execute(&mut *tx)
                .await
                .map_err(e)?;
            audit(&mut tx, OPERATOR, Some(id), None, "partner.create", &id.to_string(), json!({ "name": name }))
                .await
                .map_err(e)?;
            id.to_string()
        }
        ("partner-list", []) => {
            let rows: Vec<(Uuid, String, bool, bool, Vec<String>, i64, i64)> = sqlx::query_as(
                "SELECT p.id, p.name, p.production_allowed, p.disabled, p.grantable_scopes,
                        count(c.id) FILTER (WHERE c.sandbox), count(c.id) FILTER (WHERE NOT c.sandbox)
                   FROM partners p LEFT JOIN clients c ON c.partner_id = p.id GROUP BY p.id ORDER BY p.created_at, p.id",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(e)?;
            rows.iter()
                .map(|(id, name, prod, disabled, scopes, sb, live)| {
                    format!(
                        "{id}\t{name}\tproduction={}\tdisabled={}\tgrants={}\tclients sandbox={sb} production={live}",
                        if *prod { "on" } else { "off" },
                        if *disabled { "on" } else { "off" },
                        scopes.join(",")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        ("partner-show", [id]) => {
            let row: Option<(String, bool, bool, Vec<String>, Option<String>)> = sqlx::query_as(
                "SELECT name, production_allowed, disabled, grantable_scopes, webhook_url FROM partners WHERE id = $1",
            )
            .bind(uuid(id, "partner id")?)
            .fetch_optional(&mut *tx)
            .await
            .map_err(e)?;
            let (name, prod, disabled, scopes, hook) = row.ok_or("no such partner")?;
            format!(
                "{name}\tproduction={prod}\tdisabled={disabled}\tgrants={}\twebhook={}",
                scopes.join(","),
                hook.unwrap_or_default()
            )
        }
        ("partner-set", [id, what, value]) => {
            let id = uuid(id, "partner id")?;
            let q = match what.as_str() {
                "production" => sqlx::query("UPDATE partners SET production_allowed = $2 WHERE id = $1")
                    .bind(id)
                    .bind(on_off(value)?),
                "disabled" => {
                    sqlx::query("UPDATE partners SET disabled = $2 WHERE id = $1").bind(id).bind(on_off(value)?)
                }
                "scopes" => sqlx::query("UPDATE partners SET grantable_scopes = $2 WHERE id = $1")
                    .bind(id)
                    .bind(scope_list(Some(value), &SCOPES)?),
                _ => {
                    return Err(
                        "partner-set <partner-id> production on|off | scopes <scope,...> | disabled on|off".into()
                    );
                }
            };
            if q.execute(&mut *tx).await.map_err(e)?.rows_affected() == 0 {
                return Err("no such partner".into());
            }
            let mut detail = json!({ "value": value });
            if what == "scopes" {
                // No key outlives a narrowing: the partner's clients' keys lose what it may no longer grant.
                let narrowed = sqlx::query(
                    "UPDATE api_keys k SET scopes = ARRAY(SELECT s FROM unnest(k.scopes) WITH ORDINALITY u(s, i)
                                                          WHERE s = ANY($2) ORDER BY i)
                       FROM clients c WHERE c.id = k.client_id AND c.partner_id = $1
                        AND (k.revoked_at IS NULL OR k.revoked_at > clock_timestamp()) AND NOT (k.scopes <@ $2)",
                )
                .bind(id)
                .bind(scope_list(Some(value), &SCOPES)?)
                .execute(&mut *tx)
                .await
                .map_err(e)?
                .rows_affected();
                detail["keys_narrowed"] = json!(narrowed);
            }
            let action = format!("partner.set.{what}");
            audit(&mut tx, OPERATOR, Some(id), None, &action, &id.to_string(), detail).await.map_err(e)?;
            String::new()
        }
        ("partner-key-create", [partner, rest @ ..]) => {
            let partner = uuid(partner, "partner id")?;
            let scopes = scope_list(rest.first(), &PARTNER_SCOPES)?;
            let (key_id, key, hash) = crypto::new_key(&st.cfg.api_key_pepper, PARTNER_KEY_PREFIX);
            sqlx::query("INSERT INTO partner_keys (id, partner_id, hash, scopes, label) VALUES ($1, $2, $3, $4, $5)")
                .bind(&key_id)
                .bind(partner)
                .bind(hash)
                .bind(&scopes)
                .bind(rest.get(1))
                .execute(&mut *tx)
                .await
                .map_err(|err| match err {
                    sqlx::Error::Database(d) if d.is_foreign_key_violation() => "no such partner".to_string(),
                    err => err.to_string(),
                })?;
            audit(&mut tx, OPERATOR, Some(partner), None, "partner_key.create", &key_id, json!({ "scopes": scopes }))
                .await
                .map_err(e)?;
            key
        }
        ("partner-key-revoke", [key_id]) => {
            let row: Option<(Uuid,)> = sqlx::query_as(
                "UPDATE partner_keys SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL RETURNING partner_id",
            )
            .bind(key_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(e)?;
            let (partner,) = row.ok_or("no such active partner key")?;
            audit(&mut tx, OPERATOR, Some(partner), None, "partner_key.revoke", key_id, json!({})).await.map_err(e)?;
            String::new()
        }
        ("partner-audit", [partner, rest @ ..]) => {
            let n: i64 = rest.first().map(|n| n.parse().map_err(|_| "count is a number")).transpose()?.unwrap_or(50);
            let rows: Vec<(time::OffsetDateTime, String, Option<Uuid>, String, Option<String>, Option<Value>)> =
                sqlx::query_as(
                    "SELECT at, actor, client_id, action, target, detail FROM audit_log WHERE partner_id = $1
                      ORDER BY at DESC, id DESC LIMIT $2",
                )
                .bind(uuid(partner, "partner id")?)
                .bind(n.clamp(1, 10_000))
                .fetch_all(&mut *tx)
                .await
                .map_err(e)?;
            rows.iter()
                .map(|(at, actor, client, action, target, detail)| {
                    let client = client.map(|c| c.to_string()).unwrap_or_else(|| "-".into());
                    let detail = detail.as_ref().map(Value::to_string).unwrap_or_default();
                    format!(
                        "{}\t{actor}\t{client}\t{action}\t{}\t{detail}",
                        crate::rfc3339(*at),
                        target.as_deref().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        ("participant-pending", []) => {
            let rows: Vec<(Uuid, String, String, Uuid, String, Option<Uuid>, Option<Vec<u8>>, time::OffsetDateTime, String, Vec<String>, Option<String>, Vec<String>, bool)> =
                sqlx::query_as(
                    "SELECT p.id, p.value, p.name, c.id, c.name, c.partner_id, p.evidence, p.created_at, p.country, p.specifications, p.tax_id, p.end_user_items, p.directory
                       FROM participants p JOIN clients c ON c.id = p.client_id
                      WHERE p.status = 'unverified' ORDER BY p.created_at, p.id",
                )
                .fetch_all(&mut *tx)
                .await
                .map_err(e)?;
            rows.iter()
                .map(|(id, value, name, client, client_name, partner, evidence, at, country, specifications, tax_id, items, directory)| {
                    let evidence = evidence
                        .as_ref()
                        .and_then(|b| st.vault.open_string(&format!("participant:{id}:evidence"), b).ok())
                        .unwrap_or_default();
                    let partner = partner.map(|p| p.to_string()).unwrap_or_else(|| "-".into());
                    let tax_id = tax_id.as_ref().map(|t| format!("\ttax id {t}")).unwrap_or_default();
                    let directory = if *directory { "\tPeppol Directory" } else { "" };
                    format!(
                        "{id}\t{value}\t{name}\tclient {client} ({client_name})\tpartner {partner}\t{}\tevidence {evidence}\t{country}\t{}{tax_id}{directory}\t{}",
                        crate::rfc3339(*at),
                        specifications.join(","),
                        crate::end_user::lacks(items)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        ("participant-reject", [id, reason @ ..]) if !reason.is_empty() => {
            let reason = reason.join(" ");
            let row: Option<(Uuid, String)> = sqlx::query_as(
                "UPDATE participants SET status = 'deleted', status_detail = $2, updated_at = now()
                  WHERE id = $1 AND status = 'unverified' RETURNING client_id, value",
            )
            .bind(uuid(id, "participant id")?)
            .bind(format!("refused by the operator: {reason}"))
            .fetch_optional(&mut *tx)
            .await
            .map_err(e)?;
            let (client, value) = row.ok_or("no unverified participant with this id")?;
            let partner = partner_of(&mut tx, client).await.map_err(e)?;
            let detail = json!({ "participant_id": id, "identifier": value, "reason": reason });
            audit(&mut tx, OPERATOR, partner, Some(client), "participant.reject", id, detail.clone())
                .await
                .map_err(e)?;
            crate::webhooks::emit_partner_in(&mut tx, st, client, "participant.rejected", detail).await.map_err(e)?;
            String::new()
        }
        ("sandbox-cleanup", []) => {
            drop(tx);
            return crate::sandbox::cleanup(st).await.map(|n| format!("{n} sandbox documents removed")).map_err(e);
        }
        _ => return Err(format!("usage:{CLI_USAGE}")),
    };
    tx.commit().await.map_err(e)?;
    st.wake.notify_one();
    Ok(out)
}
