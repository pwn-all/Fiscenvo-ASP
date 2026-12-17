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
    // A key already ending is never given longer by another rotation.
    let (code, again) =
        env.pcall(&pkey, M::POST, &format!("{keys}/{first_id}/rotate"), json!({ "grace_seconds": 604_800 })).await;
    assert_eq!(code, 201, "{again}");
    let (_, list) = env.get(&pkey, &keys).await;
    let ends =
        list["items"].as_array().unwrap().iter().find(|k| k["id"] == first_id.as_str()).unwrap()["revoked_at"].clone();
    let ends =
        time::OffsetDateTime::parse(ends.as_str().unwrap(), &time::format_description::well_known::Rfc3339).unwrap();
    assert!(ends < time::OffsetDateTime::now_utc() + time::Duration::hours(2), "{ends}");
    env.call(&pkey, M::DELETE, &format!("{keys}/{}", again["id"].as_str().unwrap()), None).await;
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
    fiscenvo_asp::cli::verify_participant(&env.st, Uuid::parse_str(&pid).unwrap()).await.unwrap();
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
        fiscenvo_asp::partner::cli(&env.st, "participant-reject", std::slice::from_ref(&oid)).await.is_err(),
        "a reason is required"
    );
    op(&env, "participant-reject", &[&oid, "TRN", "does", "not", "match"]).await;
    assert!(op(&env, "participant-pending", &[]).await.is_empty());
    let (_, l) = env.get(&pkey, &path).await;
    let refused = l["items"].as_array().unwrap().iter().find(|p| p["id"] == oid.as_str()).unwrap().clone();
    assert_eq!(refused["status"], "deleted");
    assert!(refused["status_detail"].as_str().unwrap().contains("TRN does not match"));
    env.until("rejected event", async || hooks(&env, "participant.rejected", &secret).len() == 1).await;
    assert!(fiscenvo_asp::partner::cli(&env.st, "participant-reject", &[oid, "again".into()]).await.is_err());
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
    let today = time::OffsetDateTime::now_utc().date();
    let range = format!("from={today}&to={}", today.next_day().unwrap());
    let (code, u) = env.get(&pkey, &format!("/v1/partner/usage?{range}")).await;
    assert_eq!(code, 200, "{u}");
    assert_eq!((u["total"]["outbound"].as_i64(), u["total"]["outbound_rejected"].as_i64()), (Some(3), Some(1)));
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
        async move { fiscenvo_asp::partner::cli(&st, cmd, &args).await }
    };
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let partner = op(&env, "partner-create", &["Desert ERP"]).await;
    assert!(
        op(&env, "partner-list", &[]).await.contains(&format!("{partner}\tDesert ERP\tproduction=off\tdisabled=off"))
    );
    for (what, value) in [("production", "on"), ("scopes", "documents:read,participants:write"), ("disabled", "off")] {
        op(&env, "partner-set", &[&partner, what, value]).await;
    }
    let shown = op(&env, "partner-show", &[&partner]).await;
    assert!(shown.contains("production=true") && shown.contains("grants=documents:read,participants:write"), "{shown}");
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
