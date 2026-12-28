//! The partner API (`/v1/partner`, docs/PARTNERS.md) and the operator's partner and account commands: every
//! endpoint and command, the key life cycle, suspension, participant review, usage, the partner webhook and the
//! audit log. Security checks across partners are in owasp_api_top10.rs and mitre_attack.rs.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use common::*;
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

async fn create(env: &Env, pkey: &str, name: &str, sandbox: bool) -> String {
    let (code, c) = env.pcall(pkey, M::POST, "/v1/partner/clients", json!({ "name": name, "sandbox": sandbox })).await;
    assert_eq!(code, 201, "{c}");
    c["id"].as_str().unwrap().to_string()
}

async fn issue(env: &Env, pkey: &str, client: &str, scopes: &[&str]) -> Value {
    let (code, k) = env
        .pcall(
            pkey,
            M::POST,
            &format!("/v1/partner/clients/{client}/keys"),
            json!({ "scopes": scopes, "label": "erp" }),
        )
        .await;
    assert_eq!(code, 201, "{k}");
    k
}

fn hooks(env: &Env, kind: &str, secret: &str) -> Vec<Value> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    env.hooks
        .lock()
        .unwrap()
        .iter()
        .filter(|(sig, body)| fiscenvo_asp::crypto::verify_webhook(secret.as_bytes(), sig, body, now, 300))
        .filter_map(|(_, body)| serde_json::from_slice::<Value>(body).ok())
        .filter(|v| v["type"] == kind)
        .collect()
}

/// One partner's requests in progress are bounded in the whole cluster; another partner's are not touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partner_has_its_own_share_of_the_requests_in_progress() {
    let env = need_db!(setup_with("pt_concurrency", |c| c.cluster.client_max_concurrent = 1).await);
    let (partner, pkey) = env.partner("Desert ERP", false).await;
    let (_, other) = env.partner("Oasis ERP", false).await;
    let busy = format!("partner:{partner}");
    let slot = fiscenvo_asp::limits::acquire(&env.st, &busy, 1, std::time::Duration::from_secs(60)).await.unwrap();
    let (code, v) = env.get(&pkey, "/v1/partner/clients?status=active").await;
    assert_eq!((code, v.to_string().contains("too many requests in progress for this partner")), (429, true), "{v}");
    assert_eq!(env.get(&other, "/v1/partner/clients?status=active").await.0, 200);
    drop(slot);
    env.until("the share is free again", async || env.get(&pkey, "/v1/partner/clients?status=active").await.0 == 200)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partner_manages_its_clients() {
    let env = need_db!(setup("pt_clients").await);
    let (partner, pkey) = env.partner("Desert ERP", false).await;
    let (code, me) = env.get(&pkey, "/v1/partner/me").await;
    assert_eq!(code, 200, "{me}");
    assert_eq!(me["partner_id"], partner.to_string());
    assert_eq!((me["production_allowed"].as_bool(), me["scopes"].as_array().unwrap().len()), (Some(false), 4));
    assert_eq!(me["grantable_scopes"].as_array().unwrap().len(), 6);

    // Sandbox by default; production only once the operator allowed it.
    let (code, c) = env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "  Falcon Trading  " })).await;
    assert_eq!(code, 201, "{c}");
    assert_eq!(
        (c["name"].as_str(), c["sandbox"].as_bool(), c["status"].as_str()),
        (Some("Falcon Trading"), Some(true), Some("active"))
    );
    let sandbox = c["id"].as_str().unwrap().to_string();
    let (code, e) = env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "Live", "sandbox": false })).await;
    assert_eq!(code, 403, "{e}");
    assert!(e["message"].as_str().unwrap().contains("sandbox clients only"));
    op(&env, "partner-set", &[&partner.to_string(), "production", "on"]).await;
    let live = create(&env, &pkey, "Falcon Trading", false).await;
    for (body, code) in [
        (json!({ "name": "" }), 400),
        (json!({ "name": "x".repeat(301) }), 400),
        (json!({ "name": "a\u{7}b" }), 400),
        (json!({ "name": "x", "sandbox": "yes" }), 422),
        (json!({}), 422),
    ] {
        assert_eq!(env.pcall(&pkey, M::POST, "/v1/partner/clients", body.clone()).await.0, code, "{body}");
    }

    // List, filters, paging.
    let third = create(&env, &pkey, "Oasis Retail", true).await;
    let (_, all) = env.get(&pkey, "/v1/partner/clients").await;
    let ids: Vec<&str> = all["items"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [sandbox.as_str(), live.as_str(), third.as_str()]);
    let (_, page) = env.get(&pkey, "/v1/partner/clients?limit=2").await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    let (_, next) =
        env.get(&pkey, &format!("/v1/partner/clients?after={}", page["next_after"].as_str().unwrap())).await;
    assert_eq!(next["items"][0]["id"], third.as_str());
    let (_, prod) = env.get(&pkey, "/v1/partner/clients?sandbox=false").await;
    assert_eq!(prod["items"].as_array().unwrap().len(), 1);
    for bad in ["status=gone", "after=x", "limit=many", "sandbox=maybe"] {
        assert_eq!(env.get(&pkey, &format!("/v1/partner/clients?{bad}")).await.0, 400, "{bad}");
    }

    // Get, rename (only the name), suspend and reactivate.
    let (code, one) = env.get(&pkey, &format!("/v1/partner/clients/{live}")).await;
    assert_eq!((code, one["sandbox"].as_bool()), (200, Some(false)));
    let (code, renamed) = env
        .pcall(&pkey, M::PATCH, &format!("/v1/partner/clients/{live}"), json!({ "name": "Falcon Trading L.L.C" }))
        .await;
    assert_eq!((code, renamed["name"].as_str()), (200, Some("Falcon Trading L.L.C")));
    let key = issue(&env, &pkey, &live, ALL).await["key"].as_str().unwrap().to_string();
    assert!(key.starts_with("fasp_") && !key.starts_with("fasp_test_"));
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    let (code, s) = env.call(&pkey, M::POST, &format!("/v1/partner/clients/{live}/suspend"), None).await;
    assert_eq!((code, s["status"].as_str()), (200, Some("suspended")));
    assert_eq!(env.get(&key, "/v1/me").await.0, 401, "suspension stops the keys at once");
    let (_, suspended) = env.get(&pkey, "/v1/partner/clients?status=suspended").await;
    assert_eq!(suspended["items"].as_array().unwrap().len(), 1);
    let (code, r) = env.call(&pkey, M::POST, &format!("/v1/partner/clients/{live}/reactivate"), None).await;
    assert_eq!((code, r["status"].as_str()), (200, Some("active")));
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    for path in [format!("/v1/partner/clients/{}", Uuid::new_v4()), "/v1/partner/clients/not-an-id".into()] {
        assert_eq!(env.get(&pkey, &path).await.0, 404);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_are_issued_listed_rotated_and_revoked() {
    let env = need_db!(setup("pt_keys").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let k = issue(&env, &pkey, &client, &["documents:read", "documents:read", "documents:write"]).await;
    assert_eq!(k["scopes"], json!(["documents:read", "documents:write"]), "each once");
    let (first_id, first) = (k["id"].as_str().unwrap().to_string(), k["key"].as_str().unwrap().to_string());
    let (_, me) = env.get(&first, "/v1/me").await;
    assert_eq!(me["scopes"], json!(["documents:read", "documents:write"]));
    // Unknown scopes and scopes this partner may not grant are refused.
    let keys = format!("/v1/partner/clients/{client}/keys");
    assert_eq!(env.pcall(&pkey, M::POST, &keys, json!({ "scopes": ["admin"] })).await.0, 400);
    op(&env, "partner-set", &[&partner.to_string(), "scopes", "documents:read,documents:write"]).await;
    let (code, e) = env.pcall(&pkey, M::POST, &keys, json!({ "scopes": ["archive:read"] })).await;
    assert_eq!(code, 403, "{e}");
    assert_eq!(env.pcall(&pkey, M::POST, &keys, json!({ "scopes": [], "label": "x".repeat(101) })).await.0, 400);

    // The list shows metadata only, never a secret or a hash.
    let (code, list) = env.get(&pkey, &keys).await;
    assert_eq!(code, 200);
    let item = &list["items"][0];
    assert_eq!(
        (item["id"].as_str(), item["active"].as_bool(), item["label"].as_str()),
        (Some(first_id.as_str()), Some(true), Some("erp"))
    );
    assert!(!list.to_string().contains(&first[18..]), "no secret in {list}");
    assert!(item.get("hash").is_none() && item.get("key").is_none());

    // Rotation with a grace period: both work until it ends; the new key has the old one's scopes.
    let (code, r) =
        env.pcall(&pkey, M::POST, &format!("{keys}/{first_id}/rotate"), json!({ "grace_seconds": 3600 })).await;
    assert_eq!(code, 201, "{r}");
    let second = r["key"].as_str().unwrap().to_string();
    assert_eq!((r["replaces"].as_str(), r["scopes"].clone()), (Some(first_id.as_str()), k["scopes"].clone()));
    assert_eq!(env.get(&first, "/v1/me").await.0, 200, "still in its grace period");
    assert_eq!(env.get(&second, "/v1/me").await.0, 200);
    // The answer says when the old key stops, as recorded (the time the key is refused from).
    let (_, list) = env.get(&pkey, &keys).await;
    let ends =
        list["items"].as_array().unwrap().iter().find(|k| k["id"] == first_id.as_str()).unwrap()["revoked_at"].clone();
    assert_eq!(r["replaced_key_works_until"], ends);
    // A key already being replaced is replaced once: another rotation (a retry, a second deployment) is refused
    // and changes nothing; revoking it now cuts the grace period short.
    for grace in [604_800, 0] {
        let (code, again) =
            env.pcall(&pkey, M::POST, &format!("{keys}/{first_id}/rotate"), json!({ "grace_seconds": grace })).await;
        assert_eq!(code, 409, "{again}");
    }
    let (_, list) = env.get(&pkey, &keys).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 2, "no other replacement: {list}");
    sqlx::query("UPDATE api_keys SET revoked_at = now() - interval '1 second' WHERE id = $1")
        .bind(&first_id)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(env.get(&first, "/v1/me").await.0, 401, "after it");
    // Rotation without a grace period (an empty body); a revoked key cannot be rotated or revoked again.
    let second_id = r["id"].as_str().unwrap().to_string();
    let res = env.http.post(format!("{}{keys}/{second_id}/rotate", env.api)).bearer_auth(&pkey).send().await.unwrap();
    assert_eq!(res.status(), 201);
    let third: Value = res.json().await.unwrap();
    assert_eq!(env.get(&second, "/v1/me").await.0, 401);
    assert_eq!(env.pcall(&pkey, M::POST, &format!("{keys}/{second_id}/rotate"), json!({})).await.0, 404);
    for body in [json!({ "grace_seconds": 604_801 }), json!({ "grace_seconds": -1 }), json!({ "grace": 1 })] {
        let code = env
            .pcall(&pkey, M::POST, &format!("{keys}/{}/rotate", third["id"].as_str().unwrap()), body.clone())
            .await
            .0;
        assert_eq!(code, 400, "{body}");
    }
    // Revocation.
    let third_id = third["id"].as_str().unwrap();
    assert_eq!(env.call(&pkey, M::DELETE, &format!("{keys}/{third_id}"), None).await.0, 204);
    assert_eq!(env.get(third["key"].as_str().unwrap(), "/v1/me").await.0, 401);
    assert_eq!(env.call(&pkey, M::DELETE, &format!("{keys}/{third_id}"), None).await.0, 404, "once");
    let (_, list) = env.get(&pkey, &keys).await;
    assert!(list["items"].as_array().unwrap().iter().all(|k| k["active"] == false));
    // A key with scopes the partner may no longer grant is not renewed by a rotation.
    let wide = env.key(Uuid::parse_str(&client).unwrap(), ALL).await;
    let wide_id = &wide[5..17];
    let (code, e) = env.pcall(&pkey, M::POST, &format!("{keys}/{wide_id}/rotate"), json!({})).await;
    assert_eq!(code, 403, "{e}");
    assert_eq!(env.get(&wide, "/v1/me").await.0, 200, "and the old key is untouched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn participants_wait_for_the_operator_and_the_partner_hears_each_step() {
    let env = need_db!(setup("pt_participants").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let (_, hook) = env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url })).await;
    let secret = hook["secret"].as_str().unwrap().to_string();
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let path = format!("/v1/partner/clients/{client}/participants");
    let evidence =
        json!({ "trade_licence": "1234567", "emaratax_reference": "ER-77", "contact": "finance@falcon.example" });
    let (code, p) = env
        .pcall(&pkey, M::POST, &path, json!({ "identifier": SELLER, "name": "Falcon Trading", "evidence": evidence }))
        .await;
    assert_eq!((code, p["status"].as_str()), (201, Some("unverified")), "{p}");
    let pid = p["id"].as_str().unwrap().to_string();
    for (body, code) in [
        (json!({ "identifier": "0235:12345", "name": "x" }), 400),
        (json!({ "identifier": BUYER, "name": "x", "evidence": "a string" }), 400),
        (json!({ "identifier": BUYER, "name": "x", "evidence": { "blob": "x".repeat(9000) } }), 400),
        (json!({ "identifier": BUYER, "name": "x", "status": "registered" }), 422),
        (json!({ "identifier": SELLER, "name": "x" }), 409),
    ] {
        assert_eq!(env.pcall(&pkey, M::POST, &path, body.clone()).await.0, code, "{body}");
    }
    // The operator sees the claim with the evidence, and verifies it; the partner hears it.
    let pending = op(&env, "participant-pending", &[]).await;
    assert!(pending.contains(&pid) && pending.contains("ER-77") && pending.contains(&partner.to_string()), "{pending}");
    fiscenvo_asp::cli::verify_participant(&env.st, Uuid::parse_str(&pid).unwrap(), &Default::default()).await.unwrap();
    env.until("registered", async || {
        let (_, l) = env.get(&pkey, &path).await;
        l["items"][0]["status"] == "registered"
    })
    .await;
    env.until("partner events", async || hooks(&env, "participant.registered", &secret).len() == 1).await;
    let verified = hooks(&env, "participant.verified", &secret);
    assert_eq!(verified.len(), 1);
    assert_eq!(
        (verified[0]["data"]["identifier"].as_str(), verified[0]["data"]["client_id"].as_str()),
        (Some(SELLER), Some(client.as_str()))
    );
    // A second claim is refused by the operator; the partner sees why.
    let (_, other) = env.pcall(&pkey, M::POST, &path, json!({ "identifier": BUYER, "name": "Oasis" })).await;
    let oid = other["id"].as_str().unwrap().to_string();
    assert!(
        fiscenvo_asp::cli::command(&env.st, "participant-reject", std::slice::from_ref(&oid)).await.is_err(),
        "a reason is required"
    );
    op(&env, "participant-reject", &[&oid, "TRN", "does", "not", "match"]).await;
    assert!(op(&env, "participant-pending", &[]).await.is_empty());
    let (_, l) = env.get(&pkey, &path).await;
    let refused = l["items"].as_array().unwrap().iter().find(|p| p["id"] == oid.as_str()).unwrap().clone();
    assert_eq!(refused["status"], "deleted");
    assert!(refused["status_detail"].as_str().unwrap().contains("TRN does not match"));
    env.until("rejected event", async || hooks(&env, "participant.rejected", &secret).len() == 1).await;
    assert!(fiscenvo_asp::cli::command(&env.st, "participant-reject", &[oid, "again".into()]).await.is_err());
    // A sandbox client's participant is usable at once.
    let sb = create(&env, &pkey, "Falcon (test)", true).await;
    let (code, s) = env
        .pcall(
            &pkey,
            M::POST,
            &format!("/v1/partner/clients/{sb}/participants"),
            json!({ "identifier": SELLER, "name": "x" }),
        )
        .await;
    assert_eq!((code, s["status"].as_str()), (201, Some("registered")), "{s}");
    assert!(s["status_detail"].as_str().unwrap().contains("never published"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usage_per_client_and_in_total() {
    let env = need_db!(setup("pt_usage").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let (a, ka) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let (b, kb) = env.sandbox_client(&pkey, "Oasis (test)").await;
    for (k, n) in [(&ka, 1), (&ka, 2), (&kb, 3)] {
        assert_eq!(env.submit(k, &invoice(n), None).await.0, 202);
    }
    assert_eq!(env.submit(&ka, "<Invoice/>", None).await.0, 422);
    let range = common::around_now();
    let (code, u) = env.get(&pkey, &format!("/v1/partner/usage?{range}")).await;
    assert_eq!(code, 200, "{u}");
    // Test documents are counted apart: `total` is what a bill is made from.
    assert_eq!(
        (u["sandbox_total"]["outbound"].as_i64(), u["sandbox_total"]["outbound_rejected"].as_i64()),
        (Some(3), Some(1))
    );
    assert_eq!((u["total"]["outbound"].as_i64(), u["total"]["outbound_rejected"].as_i64()), (Some(0), Some(0)));
    let per: Vec<(String, i64)> = u["clients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["client_id"].as_str().unwrap().to_string(), c["outbound"].as_i64().unwrap()))
        .collect();
    assert_eq!(per, [(a.clone(), 2), (b, 1)]);
    let (code, one) = env.get(&pkey, &format!("/v1/partner/clients/{a}/usage?{range}&period=day")).await;
    assert_eq!((code, one["total"]["outbound"].as_i64()), (200, Some(2)), "{one}");
    for bad in ["from=2026-01-01", "from=2026-01-02&to=2026-01-01", "from=2026-01-01&to=2027-06-01"] {
        assert_eq!(env.get(&pkey, &format!("/v1/partner/usage?{bad}")).await.0, 400, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_partner_webhook_is_its_own_and_signed_with_its_own_secret() {
    let env = need_db!(setup("pt_webhook").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    for url in ["ftp://x", "not a url", "https://user:pw@erp.example/h"] {
        assert_eq!(env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": url })).await.0, 400, "{url}");
    }
    assert_eq!(
        env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url, "secret": "mine" })).await.0,
        422
    );
    let (code, hook) = env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url })).await;
    assert_eq!(code, 200, "{hook}");
    let secret = hook["secret"].as_str().unwrap().to_string();
    assert!(secret.starts_with("whsec_"));
    assert_eq!(env.get(&pkey, "/v1/partner/me").await.1["webhook_url"], env.hook_url.as_str());
    // The client has a webhook of its own on the same receiver.
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let key = issue(&env, &pkey, &client, ALL).await["key"].as_str().unwrap().to_string();
    let (_, h) = env.call(&key, M::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    let client_secret = h["secret"].as_str().unwrap().to_string();
    assert_eq!(env.call(&pkey, M::POST, &format!("/v1/partner/clients/{client}/suspend"), None).await.0, 200);
    env.until("suspended event", async || hooks(&env, "client.suspended", &secret).len() == 1).await;
    assert_eq!(hooks(&env, "key.created", &secret).len(), 1);
    // Partner events are signed with the partner's secret only, and are not in the client's delivery history.
    assert!(
        hooks(&env, "key.created", &client_secret).is_empty()
            && hooks(&env, "client.suspended", &client_secret).is_empty()
    );
    env.call(&pkey, M::POST, &format!("/v1/partner/clients/{client}/reactivate"), None).await;
    let (_, d) = env.get(&key, "/v1/webhook/deliveries").await;
    assert!(
        d["items"].as_array().unwrap().iter().all(|e| e["type"] != "key.created" && e["type"] != "client.suspended"),
        "{d}"
    );
    // One of its events gets through: the next one that waits for the same endpoint is due, about whichever client; the
    // clients' own endpoints have not answered.
    let other = create(&env, &pkey, "Desert Foods", false).await;
    env.until("all delivered", async || env.count("SELECT count(*) FROM jobs WHERE done_at IS NULL").await == 0).await;
    issue(&env, &pkey, &other, ALL).await;
    let mut conn = env.st.db.acquire().await.unwrap();
    let own =
        fiscenvo_asp::webhooks::emit_in(&mut conn, &env.st, client.parse().unwrap(), "document.updated", json!({}));
    own.await.unwrap();
    drop(conn);
    let wait = "UPDATE jobs SET attempts = 3, wake_from = now(), run_at = now() + interval '1 hour',
                       waits_for = (SELECT coalesce('partner:' || e.partner_id, 'client:' || e.client_id) || ':webhook'
                                      FROM webhook_events e WHERE e.id = ref_id)
                 WHERE done_at IS NULL";
    sqlx::query(wait).execute(&env.st.db).await.unwrap();
    issue(&env, &pkey, &client, &["documents:read"]).await;
    for _ in 0..2 {
        fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    }
    let left = "SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL AND partner_id IS";
    assert_eq!((env.count(&format!("{left} NOT NULL")).await, env.count(&format!("{left} NULL")).await), (0, 1));
    // Without a webhook, nothing is queued for the partner.
    assert_eq!(env.call(&pkey, M::DELETE, "/v1/partner/webhook", None).await.0, 204);
    let before = env.count("SELECT count(*) FROM webhook_events WHERE partner_id IS NOT NULL").await;
    issue(&env, &pkey, &client, &["documents:read"]).await;
    assert_eq!(env.count("SELECT count(*) FROM webhook_events WHERE partner_id IS NOT NULL").await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operator_runs_partners_and_accounts_from_the_cli() {
    let env = need_db!(setup("pt_cli").await);
    let cli = |cmd: &'static str, args: Vec<String>| {
        let st = env.st.clone();
        async move { fiscenvo_asp::partner::cli(&st, cmd, &args, "operator").await }
    };
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let partner = op(&env, "partner-create", &["Desert ERP"]).await;
    assert!(
        op(&env, "partner-list", &[]).await.contains(&format!("{partner}\tDesert ERP\tproduction=off\tdisabled=off"))
    );
    for (what, value) in [("production", "on"), ("scopes", "documents:read,participants:write"), ("disabled", "off")] {
        op(&env, "partner-set", &[&partner, what, value]).await;
    }
    let hook = "UPDATE partners SET webhook_url = 'https://erp.example/hooks/t0ken?key=t0ken'";
    sqlx::query(hook).execute(&env.st.db).await.unwrap();
    let shown = op(&env, "partner-show", &[&partner]).await;
    assert!(shown.contains("production=true") && shown.contains("grants=documents:read,participants:write"), "{shown}");
    assert!(shown.ends_with("webhook=https://erp.example"), "what comes after the host may be a secret: {shown}");
    for bad in [
        s(&[&partner, "production", "maybe"]),
        s(&[&partner, "scopes", "documents:read,admin"]),
        s(&[&partner, "colour", "on"]),
        s(&[&Uuid::new_v4().to_string(), "production", "on"]),
        s(&["not-a-uuid", "production", "on"]),
    ] {
        assert!(cli("partner-set", bad.clone()).await.is_err(), "{bad:?}");
    }
    // Partner keys: scopes, unknown scopes and partners refused, revocation at once.
    let pkey = op(&env, "partner-key-create", &[&partner, "clients:read,clients:write", "integration"]).await;
    assert!(pkey.starts_with("fasp_partner_"));
    let (_, me) = env.get(&pkey, "/v1/partner/me").await;
    assert_eq!(me["scopes"], json!(["clients:read", "clients:write"]));
    assert!(cli("partner-key-create", s(&[&partner, "documents:write"])).await.unwrap_err().contains("unknown scope"));
    assert!(
        cli("partner-key-create", s(&[&Uuid::new_v4().to_string()])).await.unwrap_err().contains("no such partner")
    );
    let spare = op(&env, "partner-key-create", &[&partner]).await;
    op(&env, "partner-key-revoke", &[&spare[13..25]]).await;
    assert_eq!(env.get(&spare, "/v1/partner/me").await.0, 401);
    assert!(cli("partner-key-revoke", s(&[&spare[13..25]])).await.is_err(), "once");
    // A disabled partner's keys stop; its clients keep working.
    let client = op(&env, "client-create", &["Falcon Trading", "sandbox", &partner]).await;
    let key = op(&env, "key-create", &[&client, "documents:read"]).await;
    assert!(key.starts_with("fasp_test_"), "a sandbox account's key");
    op(&env, "partner-set", &[&partner, "disabled", "on"]).await;
    assert_eq!(env.get(&pkey, "/v1/partner/me").await.0, 401);
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    op(&env, "partner-set", &[&partner, "disabled", "off"]).await;
    let (_, list) = env.get(&pkey, "/v1/partner/clients").await;
    assert_eq!(list["items"][0]["id"], client.as_str(), "the operator's client for the partner shows in its list");
    // Accounts: production by default, suspension and reactivation once each.
    let live = op(&env, "client-create", &["Oasis Retail"]).await;
    let live_key = op(&env, "key-create", &[&live]).await;
    assert!(!live_key.starts_with("fasp_test_"));
    assert!(cli("client-create", s(&["x", "staging"])).await.is_err());
    assert!(cli("client-create", s(&["x", "sandbox", "not-a-uuid"])).await.is_err());
    op(&env, "client-suspend", &[&live]).await;
    assert_eq!(env.get(&live_key, "/v1/me").await.0, 401);
    assert!(cli("client-suspend", s(&[&live])).await.is_err(), "already suspended");
    op(&env, "client-reactivate", &[&live]).await;
    assert_eq!(env.get(&live_key, "/v1/me").await.0, 200);
    assert!(cli("key-create", s(&[&Uuid::new_v4().to_string()])).await.unwrap_err().contains("no such client"));
    op(&env, "key-revoke", &[&live_key[5..17]]).await;
    assert_eq!(env.get(&live_key, "/v1/me").await.0, 401);
    // The audit log: the operator's and the partner key's actions, newest first.
    env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "By the partner" })).await;
    let audit = op(&env, "partner-audit", &[&partner, "100"]).await;
    let actions: Vec<&str> = audit.lines().map(|l| l.split('\t').nth(3).unwrap()).collect();
    assert_eq!(actions.first(), Some(&"client.create"));
    for a in ["partner.create", "partner.set.production", "partner_key.create", "partner_key.revoke", "key.create"] {
        assert!(actions.contains(&a), "{a} in {actions:?}");
    }
    assert!(audit.lines().next().unwrap().contains(&format!("partner_key:{}", &pkey[13..25])), "{audit}");
    assert!(!audit.contains(&pkey[26..]) && !audit.contains(&key[23..]), "no secret in the audit log");
    assert!(cli("partner-audit", s(&[&partner, "many"])).await.is_err());
    assert!(cli("frobnicate", vec![]).await.unwrap_err().contains("partner-create"));
    // Through `fiscenvo-asp <command>` too (it prints what partner::cli returns).
    fiscenvo_asp::cli::command(&env.st, "partner-list", &[]).await.unwrap();
    assert!(fiscenvo_asp::cli::command(&env.st, "frobnicate", &[]).await.unwrap_err().contains("partner-key-create"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_operator_lifts_the_operators_suspension() {
    let env = need_db!(setup("pt_hold").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let key = issue(&env, &pkey, &client, &["documents:read"]).await["key"].as_str().unwrap().to_string();
    let path = |what: &str| format!("/v1/partner/clients/{client}/{what}");
    // The operator suspends (abuse, a legal order): the partner cannot undo it, only see it.
    op(&env, "client-suspend", &[&client]).await;
    assert_eq!(env.get(&key, "/v1/me").await.0, 401);
    let (code, e) = env.pcall(&pkey, M::POST, &path("reactivate"), json!({})).await;
    assert_eq!(code, 403, "{e}");
    assert!(e["message"].as_str().unwrap().contains("operator"), "{e}");
    assert_eq!(env.get(&key, "/v1/me").await.0, 401, "still suspended");
    let (_, c) = env.get(&pkey, &format!("/v1/partner/clients/{client}")).await;
    assert_eq!(c["status"], "suspended");
    let (_, list) = env.get(&pkey, "/v1/partner/clients?status=suspended").await;
    assert_eq!(list["items"][0]["id"], client.as_str());
    // The partner's own suspension and the operator's are separate: each lifts only its own.
    assert_eq!(env.pcall(&pkey, M::POST, &path("suspend"), json!({})).await.0, 200);
    op(&env, "client-reactivate", &[&client]).await;
    assert_eq!(env.get(&key, "/v1/me").await.0, 401, "the partner's suspension stands");
    assert_eq!(env.pcall(&pkey, M::POST, &path("reactivate"), json!({})).await.0, 200);
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    let audit: Vec<(String, String)> = sqlx::query_as(
        "SELECT actor, action FROM audit_log WHERE client_id = $1 AND action LIKE 'client.%' ORDER BY id",
    )
    .bind(Uuid::parse_str(&client).unwrap())
    .fetch_all(&env.st.db)
    .await
    .unwrap();
    let actors: Vec<&str> = audit.iter().map(|(a, _)| a.split(':').next().unwrap()).collect();
    assert_eq!(actors, ["partner_key", "operator", "partner_key", "operator", "partner_key"], "{audit:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_rotations_of_one_key_make_one_replacement() {
    let env = need_db!(setup("pt_rotate_race").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let key_id = issue(&env, &pkey, &client, &["documents:read"]).await["id"].as_str().unwrap().to_string();
    let path = format!("/v1/partner/clients/{client}/keys/{key_id}/rotate");
    let tries = (0..8).map(|i| env.pcall(&pkey, M::POST, &path, json!({ "grace_seconds": 60 * (i + 1) })));
    let codes: Vec<u16> = futures_util::future::join_all(tries).await.into_iter().map(|(c, _)| c).collect();
    assert_eq!(codes.iter().filter(|c| **c == 201).count(), 1, "{codes:?}");
    assert!(codes.iter().all(|c| [201, 409].contains(c)), "{codes:?}");
    let (_, list) = env.get(&pkey, &format!("/v1/partner/clients/{client}/keys")).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 2, "{list}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rotation_grace_starts_after_lock_wait_not_transaction_start() {
    let env = need_db!(setup("pt_rotate_grace_clock").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let issued = issue(&env, &pkey, &client, &["documents:read"]).await;
    let key_id = issued["id"].as_str().unwrap().to_string();
    let old_key = issued["key"].as_str().unwrap().to_string();
    let client_uuid = Uuid::parse_str(&client).unwrap();

    // Hold the client lock so the rotation's transaction starts and waits 1.5 s behind the lock.
    let mut blocker = env.st.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM clients WHERE id = $1 FOR NO KEY UPDATE")
        .bind(client_uuid)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let path = format!("/v1/partner/clients/{client}/keys/{key_id}/rotate");
    let http = env.http.clone();
    let api = env.api.clone();
    let pkey_clone = pkey.clone();
    let rotate = tokio::spawn(async move {
        http.post(format!("{api}{path}"))
            .bearer_auth(&pkey_clone)
            .json(&json!({ "grace_seconds": 1 }))
            .send()
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    blocker.commit().await.unwrap();

    let res = rotate.await.unwrap();
    assert_eq!(res.status().as_u16(), 201);
    // Grace must be measured from after the lock was acquired (clock_timestamp()), not transaction start (now()).
    assert_eq!(env.get(&old_key, "/v1/me").await.0, 200, "old key must remain usable during its grace window");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disabled_partner_is_told_nothing_more() {
    let env = need_db!(setup("pt_hook_off").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let (_, hook) = env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url })).await;
    let secret = hook["secret"].as_str().unwrap().to_string();
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    issue(&env, &pkey, &client, &["documents:read"]).await;
    let queued = "SELECT count(*) FROM webhook_events WHERE partner_id IS NOT NULL";
    assert_eq!(env.count(queued).await, 1, "key.created, not delivered yet");
    // The operator disables the partner (a terminated contract, a compromise): what is queued is not delivered,
    // and nothing new is queued for it, whatever happens to its clients.
    op(&env, "partner-set", &[&partner.to_string(), "disabled", "on"]).await;
    op(&env, "client-suspend", &[&client]).await;
    op(&env, "key-create", &[&client, "documents:read"]).await;
    assert_eq!(env.count(queued).await, 1, "nothing queued for a disabled partner");
    env.run_jobs().await;
    env.run_jobs().await;
    assert!(hooks(&env, "key.created", &secret).is_empty(), "nothing delivered to a disabled partner");
    // Enabled again: told again.
    op(&env, "partner-set", &[&partner.to_string(), "disabled", "off"]).await;
    op(&env, "client-reactivate", &[&client]).await;
    env.until("reactivated event", async || hooks(&env, "client.reactivated", &secret).len() == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn narrowing_what_a_partner_may_grant_narrows_its_clients_keys() {
    let env = need_db!(setup("pt_narrow").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let wide =
        issue(&env, &pkey, &client, &["documents:read", "archive:read"]).await["key"].as_str().unwrap().to_string();
    let narrow = issue(&env, &pkey, &client, &["documents:read"]).await["key"].as_str().unwrap().to_string();
    let other = env.partner("Gulf Ledger", true).await;
    let elsewhere = create(&env, &other.1, "Oasis Retail", false).await;
    let untouched = issue(&env, &other.1, &elsewhere, &["archive:read"]).await["key"].as_str().unwrap().to_string();
    op(&env, "partner-set", &[&partner.to_string(), "scopes", "documents:read,documents:write"]).await;
    // Existing keys lose what the partner may no longer grant, at once; other partners' keys keep theirs.
    assert_eq!(env.get(&wide, "/v1/me").await.1["scopes"], json!(["documents:read"]));
    assert_eq!(env.get(&narrow, "/v1/me").await.1["scopes"], json!(["documents:read"]));
    assert_eq!(env.get(&wide, "/v1/archive/export?from=2026-01-01&to=2026-02-01").await.0, 403);
    assert_eq!(env.get(&untouched, "/v1/me").await.1["scopes"], json!(["archive:read"]));
    let audit = op(&env, "partner-audit", &[&partner.to_string()]).await;
    assert!(audit.contains("partner.set.scopes") && audit.contains("\"keys_narrowed\":1"), "{audit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_participant_is_submitted_with_its_audit_line_or_not_at_all() {
    let env = need_db!(setup("pt_part_audit").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let path = format!("/v1/partner/clients/{client}/participants");
    let body = json!({ "identifier": SELLER, "name": "Falcon Trading" });
    // The audit log cannot be written for a moment (here: a failing trigger).
    sqlx::raw_sql(
        "CREATE FUNCTION no_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'simulated outage'; END $$;
         CREATE TRIGGER no_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION no_audit();",
    )
    .execute(&env.st.db)
    .await
    .unwrap();
    let (code, _) = env.pcall(&pkey, M::POST, &path, body.clone()).await;
    assert!(code >= 500, "{code}");
    assert_eq!(env.count("SELECT count(*) FROM participants").await, 0, "no claim without its audit line");
    sqlx::raw_sql("DROP TRIGGER no_audit ON audit_log").execute(&env.st.db).await.unwrap();
    let (code, p) = env.pcall(&pkey, M::POST, &path, body).await;
    assert_eq!(code, 201, "the retry goes through: {p}");
    assert_eq!(env.count("SELECT count(*) FROM audit_log WHERE action = 'participant.submit'").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partner_creates_a_bounded_number_of_sandbox_clients_and_keys() {
    let env = need_db!(setup("pt_caps").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    // Each sandbox client has its own daily quota and each key its own rate bucket: their number is bounded.
    sqlx::query(
        "INSERT INTO clients (id, name, sandbox, partner_id) SELECT gen_random_uuid(), 'test ' || n, true, $1 FROM generate_series(1, $2) n",
    )
    .bind(partner)
    .bind(fiscenvo_asp::partner::MAX_SANDBOX_CLIENTS - 1)
    .execute(&env.st.db)
    .await
    .unwrap();
    create(&env, &pkey, "The last one", true).await;
    let (code, e) = env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "One more" })).await;
    assert_eq!(code, 409, "{e}");
    create(&env, &pkey, "A production client is not counted among them", false).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let id = Uuid::parse_str(&client).unwrap();
    for _ in 1..fiscenvo_asp::partner::MAX_LIVE_KEYS {
        env.key(id, &["documents:read"]).await;
    }
    let last = issue(&env, &pkey, &client, &["documents:read"]).await;
    let keys = format!("/v1/partner/clients/{client}/keys");
    let (code, e) = env.pcall(&pkey, M::POST, &keys, json!({ "scopes": ["documents:read"] })).await;
    assert_eq!(code, 409, "{e}");
    // A rotation with a grace period keeps both keys working: one more live key, refused at the cap (rotating each
    // new key would add one per call otherwise). Without grace it ends the old key: it still works.
    let rotate = format!("{keys}/{}/rotate", last["id"].as_str().unwrap());
    let (code, e) = env.pcall(&pkey, M::POST, &rotate, json!({ "grace_seconds": 3600 })).await;
    assert_eq!(code, 409, "{e}");
    let (code, rotated) = env.pcall(&pkey, M::POST, &rotate, json!({ "grace_seconds": null })).await;
    assert_eq!(code, 201, "{rotated}");
    // A revoked key makes room.
    let revoke = format!("{keys}/{}", rotated["id"].as_str().unwrap());
    assert_eq!(env.call(&pkey, M::DELETE, &revoke, None).await.0, 204);
    let (code, k) = env.pcall(&pkey, M::POST, &keys, json!({ "scopes": null })).await;
    assert_eq!((code, &k["scopes"]), (201, &json!([])), "null is the same as leaving it out: {k}");
}

/// A transaction of the test's own holding `sql` (a row lock), and its server process.
async fn holding(env: &Env, sql: &str, id: Uuid) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut tx = env.st.db.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(id).execute(&mut *tx).await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *tx).await.unwrap();
    (tx, pid)
}

/// Until `n` statements wait for a lock that `pid` holds (the second waiter of a row waits for the first).
async fn blocked_by(env: &Env, pid: i32, n: i64) {
    env.until("requests waiting on the lock", async || {
        let waiting: i64 = sqlx::query_scalar(
            "WITH RECURSIVE w(pid) AS (SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))
               UNION SELECT a.pid FROM pg_stat_activity a JOIN w ON w.pid = ANY(pg_blocking_pids(a.pid)))
             SELECT count(*) FROM w",
        )
        .bind(pid)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
        waiting >= n
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_caps_hold_for_requests_that_waited_on_the_same_lock() {
    let env = need_db!(setup("pt_caps_race").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    sqlx::query(
        "INSERT INTO clients (id, name, sandbox, partner_id) SELECT gen_random_uuid(), 'test ' || n, true, $1 FROM generate_series(1, $2) n",
    )
    .bind(partner)
    .bind(fiscenvo_asp::partner::MAX_SANDBOX_CLIENTS - 1)
    .execute(&env.st.db)
    .await
    .unwrap();
    // Room for one more sandbox client; four requests wait on the partner's row, then go one after another: each
    // counts what the one before it committed.
    let (tx, pid) = holding(&env, "SELECT 1 FROM partners WHERE id = $1 FOR UPDATE", partner).await;
    let creates =
        (0..4).map(|i| env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": format!("Race {i}") })));
    let release = async {
        blocked_by(&env, pid, 4).await;
        tx.commit().await.unwrap();
    };
    let (codes, ()) = tokio::join!(futures_util::future::join_all(creates), release);
    let mut codes: Vec<u16> = codes.into_iter().map(|(c, _)| c).collect();
    codes.sort();
    assert_eq!(codes, [201, 409, 409, 409]);
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM clients WHERE partner_id = '{partner}' AND sandbox")).await,
        fiscenvo_asp::partner::MAX_SANDBOX_CLIENTS
    );
    // The same for a client's keys, waiting on the client's row.
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let id = Uuid::parse_str(&client).unwrap();
    for _ in 1..fiscenvo_asp::partner::MAX_LIVE_KEYS {
        env.key(id, &["documents:read"]).await;
    }
    let keys = format!("/v1/partner/clients/{client}/keys");
    let (tx, pid) = holding(&env, "SELECT 1 FROM clients WHERE id = $1 FOR UPDATE", id).await;
    let issues = (0..4).map(|_| env.pcall(&pkey, M::POST, &keys, json!({ "scopes": ["documents:read"] })));
    let release = async {
        blocked_by(&env, pid, 4).await;
        tx.commit().await.unwrap();
    };
    let (codes, ()) = tokio::join!(futures_util::future::join_all(issues), release);
    let mut codes: Vec<u16> = codes.into_iter().map(|(c, _)| c).collect();
    codes.sort();
    assert_eq!(codes, [201, 409, 409, 409]);
    let live = format!("SELECT count(*) FROM api_keys WHERE client_id = '{client}' AND revoked_at IS NULL");
    assert_eq!(env.count(&live).await, fiscenvo_asp::partner::MAX_LIVE_KEYS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operators_partner_settings_apply_to_requests_already_under_way() {
    let env = need_db!(setup("pt_policy_race").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    // Production clients are no longer allowed while a request that authenticated before is still on its way.
    let (tx, pid) = holding(&env, "UPDATE partners SET production_allowed = false WHERE id = $1", partner).await;
    let late = env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "Late", "sandbox": false }));
    let release = async {
        blocked_by(&env, pid, 1).await;
        tx.commit().await.unwrap();
    };
    let ((code, c), ()) = tokio::join!(late, release);
    assert_eq!(code, 403, "{c}");
    assert_eq!(env.count("SELECT count(*) FROM clients WHERE NOT sandbox").await, 0);
    op(&env, "partner-set", &[&partner.to_string(), "production", "on"]).await;
    // What the partner may grant is narrowed while a key is being issued: the key never keeps what was taken away.
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let id = Uuid::parse_str(&client).unwrap();
    let (tx, pid) = holding(&env, "SELECT 1 FROM clients WHERE id = $1 FOR UPDATE", id).await;
    let keys = format!("/v1/partner/clients/{client}/keys");
    let issued = env.pcall(&pkey, M::POST, &keys, json!({ "scopes": ["documents:read", "archive:read"] }));
    let narrowed = async {
        blocked_by(&env, pid, 1).await;
        op(&env, "partner-set", &[&partner.to_string(), "scopes", "documents:read"]).await
    };
    let release = async {
        blocked_by(&env, pid, 1).await;
        // The narrowing has either committed by now or waits for the issue.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        tx.commit().await.unwrap();
    };
    let ((code, k), _, ()) = tokio::join!(issued, narrowed, release);
    assert!([201, 403].contains(&code), "{k}");
    let wide = format!(
        "SELECT count(*) FROM api_keys WHERE client_id = '{client}' AND 'archive:read' = ANY(scopes)
            AND (revoked_at IS NULL OR revoked_at > now())"
    );
    assert_eq!(env.count(&wide).await, 0, "no working key grants archive:read");
    // A disabled partner's request under way changes nothing.
    let (tx, pid) = holding(&env, "UPDATE partners SET disabled = true WHERE id = $1", partner).await;
    let gone = env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "After the end" }));
    let release = async {
        blocked_by(&env, pid, 1).await;
        tx.commit().await.unwrap();
    };
    let ((code, c), ()) = tokio::join!(gone, release);
    assert_eq!(code, 401, "{c}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_operator_reactivation_preserves_partner_suspension() {
    let env = need_db!(setup("pt_suspend_race").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let id = Uuid::parse_str(&client).unwrap();
    let key = issue(&env, &pkey, &client, &["documents:read"]).await["key"].as_str().unwrap().to_string();
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);

    // The operator suspends the client first.
    op(&env, "client-suspend", &[&client]).await;
    assert_eq!(env.get(&key, "/v1/me").await.0, 401);

    // A partner transaction locks the client, records its own suspension and audit row, and holds the lock
    // while the operator concurrently requests reactivation.
    let mut partner_tx = env.st.db.begin().await.unwrap();
    sqlx::query("SELECT operator_suspended FROM clients WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *partner_tx)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *partner_tx).await.unwrap();
    assert!(
        fiscenvo_asp::partner::set_suspended_in(&mut partner_tx, &env.st, id, true, false, "partner_key:race1")
            .await
            .unwrap()
    );

    let reactivate_args = [client.as_str()];
    let reactivate = op(&env, "client-reactivate", &reactivate_args);
    let release = async {
        blocked_by(&env, pid, 1).await;
        partner_tx.commit().await.unwrap();
    };
    let (_, ()) = tokio::join!(reactivate, release);

    let flags: (bool, bool) = sqlx::query_as("SELECT disabled, operator_suspended FROM clients WHERE id = $1")
        .bind(id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(flags, (true, false), "partner suspension must survive concurrent operator reactivation");
    assert_eq!(env.get(&key, "/v1/me").await.0, 401, "client key must remain rejected while partner hold stands");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn historical_operator_reactivation_clears_prior_partner_suspension_record() {
    let env = need_db!(setup("pt_suspend_hist").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let client = create(&env, &pkey, "Falcon Trading", false).await;
    let id = Uuid::parse_str(&client).unwrap();
    let key = issue(&env, &pkey, &client, &["documents:read"]).await["key"].as_str().unwrap().to_string();

    // Legacy single-flag sequence: partner suspended, operator reactivated (detail={}), operator suspended again,
    // then migration carried over both disabled=true and operator_suspended=true.
    for (actor, action) in [
        ("partner_key:legacy1", "client.suspended"),
        ("operator", "client.reactivated"),
        ("operator", "client.suspended"),
    ] {
        sqlx::query(
            "INSERT INTO audit_log (actor, partner_id, client_id, action, target, detail)
             VALUES ($1, $2, $3, $4, $3::text, '{}'::jsonb)",
        )
        .bind(actor)
        .bind(partner)
        .bind(id)
        .bind(action)
        .execute(&env.st.db)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE clients SET disabled = true, operator_suspended = true WHERE id = $1")
        .bind(id)
        .execute(&env.st.db)
        .await
        .unwrap();

    // Lifting the current operator hold must re-enable the client rather than resurrecting the cleared legacy hold.
    op(&env, "client-reactivate", &[&client]).await;
    let flags: (bool, bool) = sqlx::query_as("SELECT disabled, operator_suspended FROM clients WHERE id = $1")
        .bind(id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(flags, (false, false), "cleared legacy partner suspension must not remain active");
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);

    // By contrast, a standing two-owner partner suspension must still survive repeated operator cycles
    // even when intermediate operator reactivations logged `status: "suspended"`.
    op(&env, "client-suspend", &[&client]).await;
    assert_eq!(env.call(&pkey, M::POST, &format!("/v1/partner/clients/{client}/suspend"), None).await.0, 200);
    op(&env, "client-reactivate", &[&client]).await;
    op(&env, "client-suspend", &[&client]).await;
    op(&env, "client-reactivate", &[&client]).await;
    let flags: (bool, bool) = sqlx::query_as("SELECT disabled, operator_suspended FROM clients WHERE id = $1")
        .bind(id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(flags, (true, false), "standing partner hold must survive repeated operator suspend/reactivate cycles");
    assert_eq!(env.get(&key, "/v1/me").await.0, 401);
}
