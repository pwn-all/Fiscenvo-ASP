//! The load driver against a running service (needs DATABASE_URL_TEST): each mode ends well only when every
//! document did, and says so in its summary and exit status.

#[path = "../../asp/tests/common/mod.rs"]
mod common;

use common::{bind, serve, setup_with};
use serde_json::{Value, json};

/// Runs `asp-load` with `args`: exit status, summary, error output.
async fn load(args: &[&str]) -> (i32, Value, String) {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let run = || std::process::Command::new(env!("CARGO_BIN_EXE_asp-load")).args(args).output().unwrap();
    let out = tokio::task::spawn_blocking(run).await.unwrap();
    let summary = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code().unwrap_or(-1), summary, String::from_utf8_lossy(&out.stderr).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_mode_measures_and_verifies_a_running_service() {
    // One job at a time: a webhook that reports an acceptance goes out after the report's receipt is stored, so the
    // manifest written on it is complete.
    let env = need_db!(setup_with("asp_load", |c| c.cluster.worker_concurrency = 1).await);
    let ((_, seller), (_, buyer)) = env.seller_and_buyer().await;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(fiscenvo_asp::jobs::worker(env.st.clone(), stopped));
    let (ops, ops_url) = bind().await;
    serve(ops, fiscenvo_asp::ops_router(env.st.clone()));

    let dir = std::env::temp_dir().join(format!("asp load {}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let (ids, events, ap, c5) = (&file("ids"), &file("events"), &file("ap.pem"), &file("c5.pem"));
    let fiscenvo_asp::config::Directory::Static { path } = &env.st.cfg.directory else { unreachable!() };
    let peers: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    std::fs::write(ap, &env.ap_cert_pem).unwrap();
    std::fs::write(c5, peers["0242:000773"]["cert_pem"].as_str().unwrap()).unwrap();
    let fixture = |name: &str| format!("{}/../asp/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let (invoice, api) = (&fixture("invoice.xml"), &env.api);

    // What the service did before is no work of the driver's.
    assert_eq!(env.submit(&seller, &std::fs::read_to_string(invoice).unwrap(), None).await.0, 202);
    let open = "SELECT count(*) FROM jobs WHERE done_at IS NULL AND kind <> 'mls'";
    env.until("an invoice of before", async || env.count(open).await == 0).await;

    // End to end, with two kinds of invoice. The driver's port is free when we look; if another process takes it
    // before the driver does, look again.
    let templates = &format!("{invoice},{}", fixture("invoice-usd.xml"));
    let mut tries = 0;
    let (code, s, err) = loop {
        let (hook, base) = bind().await;
        drop(hook);
        let e2e = ["--api", api, "--seller-key", &seller, "--buyer-key", &buyer, "--templates", templates];
        let pace = ["--count", "4", "--concurrency", "2", "--pace-ms", "5", "--ack-delay-ms", "5", "--timeout", "60"];
        let out = ["--metrics", &ops_url, "--dump-ids", ids, "--events-out", events];
        let hooks = ["--listen", base.trim_start_matches("http://"), "--hook-base", &base];
        let done = load(&[&e2e[..], &pace, &out, &hooks].concat()).await;
        tries += 1;
        if tries == 3 || !done.2.contains("AddrInUse") {
            break done;
        }
    };
    assert_eq!(code, 0, "{s} {err}");
    for all in ["accepted", "delivered", "fta_accepted", "completed_end_to_end", "acknowledged_by_buyer"] {
        assert_eq!(s[all], 4, "{all}: {s}");
    }
    assert_eq!((s["submit_errors"].as_u64(), s["bad_webhook_signatures"].as_u64()), (Some(0), Some(0)), "{s}");
    assert_eq!(s["by_template"]["invoice-usd"]["count"], 2, "{s}");
    let grew = |counter: &str| s["counters"][counter].as_u64();
    assert_eq!(
        (grew("asp_documents_submitted_total"), grew("asp_documents_received_total")),
        (Some(4), Some(4)),
        "{s}"
    );
    let read = |path: &str| -> Vec<Value> {
        std::fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    };
    let documents = |lines: &[Value]| -> std::collections::BTreeSet<String> {
        lines.iter().map(|l| l["id"].as_str().unwrap().into()).collect()
    };
    let sent = read(events);
    assert_eq!((sent.len(), documents(&sent).len(), documents(&sent)), (4, 4, documents(&read(ids))));
    for d in &sent {
        let (_, xml) = env.get(&seller, &format!("/v1/documents/{}/xml", d["id"].as_str().unwrap())).await;
        let usd = xml.as_str().unwrap().contains("<cbc:DocumentCurrencyCode>USD<");
        assert_eq!(d["template"], if usd { "invoice-usd" } else { "invoice" }, "{d}");
    }

    // The receipts of both access points, and a manifest that names another transmission.
    let verify = ["--mode", "verify-evidence", "--api", api, "--seller-key", &seller, "--ids", ids];
    // Signed by somebody else than expected: the one, then the other.
    for (ap, c5) in [(c5, c5), (ap, ap)] {
        let (code, s, _) = load(&[&verify[..], &["--ap-cert", ap, "--c5-cert", c5]].concat()).await;
        let counted = (&s["cryptographically_verified"], &s["missing_or_invalid"]);
        assert_eq!((code, counted), (1, (&json!(0), &json!(4))), "{s}");
    }
    let verify = [&verify[..], &["--ap-cert", ap, "--c5-cert", c5]].concat();
    let (code, s, err) = load(&verify).await;
    let verified = (&s["cryptographically_verified"], &s["tdd_receipts_verified"]);
    assert_eq!((code, verified), (0, (&json!(4), &json!(4))), "{s} {err}");
    let mut lines = read(ids);
    let manifest = &file("manifest");
    std::fs::copy(ids, manifest).unwrap();
    let write =
        |lines: &[Value]| std::fs::write(ids, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    // Every id and reference right, one digest of corner 5's receipt another's.
    let digests = lines[0]["tdd_expected_digests"].clone();
    lines[0]["tdd_expected_digests"][0][1] = lines[1]["tdd_expected_digests"][0][1].clone();
    assert_ne!(lines[0]["tdd_expected_digests"], digests);
    write(&lines);
    let (code, s, _) = load(&verify).await;
    let counted = (&s["cryptographically_verified"], &s["missing_or_invalid"]);
    assert_eq!((code, counted), (1, (&json!(3), &json!(1))), "{s}");
    lines[0]["tdd_expected_digests"] = digests;
    lines[0]["as4_message_id"] = json!("other@asp.test");
    lines[1]["tdd_as4_message_id"] = json!("other@asp.test");
    lines[2]["expected_digests"][0][1] = lines[3]["expected_digests"][0][1].clone();
    lines[3]["id"] = json!(uuid::Uuid::new_v4());
    write(&lines);
    let (code, s, _) = load(&verify).await;
    let counted = (&s["cryptographically_verified"], &s["missing_or_invalid"]);
    assert_eq!((code, counted), (1, (&json!(0), &json!(4))), "{s}");
    for why in ["\"as4_message_id mismatch", "\"tdd_as4_message_id mismatch"] {
        assert!(s["first_bad"].to_string().contains(why), "{why}: {s}");
    }
    // The service agrees with the manifest on another transmission: what the access point signed does not.
    for (n, id) in [(0, "as4_message_id"), (1, "tdd_as4_message_id")] {
        let mut lines = read(manifest);
        lines[n][id] = json!("other@asp.test");
        write(&lines);
        let change = |to: &Value| {
            format!(
                "UPDATE documents SET {id} = '{}' WHERE id = '{}'",
                to.as_str().unwrap(),
                lines[n]["id"].as_str().unwrap()
            )
        };
        sqlx::query(sqlx::AssertSqlSafe(change(&lines[n][id]))).execute(&env.st.db).await.unwrap();
        let (code, s, _) = load(&verify).await;
        let counted = (&s["cryptographically_verified"], &s["missing_or_invalid"]);
        assert_eq!((code, counted), (1, (&json!(3), &json!(1))), "{id}: {s}");
        assert!(s["first_bad"].to_string().contains("RefToMessageId mismatch"), "{id}: {s}");
        sqlx::query(sqlx::AssertSqlSafe(change(&read(manifest)[n][id]))).execute(&env.st.db).await.unwrap();
    }

    // Inbound AS4, then to an endpoint that is none, and to one whose answer is no receipt, or another message's.
    let inbound = ["--mode", "inbound", "--template", invoice, "--count", "3", "--ap-cert", ap, "--as4"];
    let (code, s, err) = load(&[&inbound[..], &[&env.as4, "--metrics", &ops_url]].concat()).await;
    assert_eq!((code, &s["receipts_verified_cryptographically"]), (0, &json!(3)), "{s} {err}");
    let stored = "SELECT least(count(DISTINCT number), count(DISTINCT doc_uuid)) FROM documents WHERE peer_ap = 'POP000555' AND state = 'validated'";
    assert_eq!(env.count(stored).await, 3, "each its own invoice");
    // As an access point of the caller's choice.
    let (cert, key) = peppol::testpki::self_signed("POP000777");
    let (peer_cert, peer_key) = (&file("peer.pem"), &file("peer.key"));
    std::fs::write(peer_cert, cert).unwrap();
    std::fs::write(peer_key, key).unwrap();
    let (code, s, err) =
        load(&[&inbound[..], &[&env.as4, "--peer-cert", peer_cert, "--peer-key", peer_key]].concat()).await;
    assert_eq!((code, &s["receipts_verified_cryptographically"]), (0, &json!(3)), "{s} {err}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE peer_ap = 'POP000777'").await, 3);
    let (l, down) = bind().await;
    let asked = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let keys = asked.clone();
    let unavailable = move |headers: axum::http::HeaderMap, body: String| async move {
        let key = headers.get("Idempotency-Key").expect("a key on every request").clone();
        let mut asked = keys.lock().unwrap();
        let again = asked.iter().any(|(k, _)| *k == key);
        asked.push((key, body));
        if again { axum::http::StatusCode::UNPROCESSABLE_ENTITY } else { axum::http::StatusCode::SERVICE_UNAVAILABLE }
    };
    let evidence = format!("/v1/documents/{}/evidence", sent[0]["id"].as_str().unwrap());
    let receipt = env.get(&seller, &evidence).await.1.as_str().unwrap().to_string();
    let another = async || ([("Content-Type", "application/soap+xml; charset=UTF-8")], receipt);
    let answers = axum::Router::new().route("/200", axum::routing::post(async || "no receipt"));
    serve(l, answers.route("/another", axum::routing::post(another)).fallback(unavailable));
    for (endpoint, why) in [
        (format!("{}x", env.as4), "HTTP 404"),
        (format!("{down}/200"), "unexpected content type"),
        (format!("{down}/another"), "refers to another message"),
    ] {
        let (code, s, _) = load(&[&inbound[..], &[&endpoint]].concat()).await;
        let counted = (&s["failures"], &s["receipts_verified_cryptographically"]);
        assert_eq!((code, counted), (1, (&json!(3), &json!(0))), "{endpoint}: {s}");
        assert!(s["first_failures"].to_string().contains(why), "{endpoint}: {s}");
    }

    // A key the API does not know: refused, not retried, not measured as a success.
    let hooks = ["--no-webhook-setup", "1", "--seller-webhook-secret", "s", "--buyer-webhook-secret", "b"];
    let nobody = ["--seller-key", "none", "--buyer-key", "none", "--listen", "127.0.0.1:0", "--hook-base", "none"];
    let nobody = [&nobody[..], &hooks, &["--template", invoice, "--timeout", "60", "--api"]].concat();
    let (code, s, _) = load(&[&nobody[..], &[api, "--count", "1"]].concat()).await;
    let counted = (&s["accepted"], &s["client_visible_errors"]["http_4xx"], &s["submit_retries"]);
    assert_eq!((code, counted), (1, (&json!(0), &json!(1), &json!(0))), "{s}");
    // The API is down, then refuses: each document is sent again as it was. For a time instead of a count.
    let timed = [&*down, "--duration", "1", "--concurrency", "2", "--retry-for", "60", "--no-ack", "1"];
    let (code, s, _) = load(&[&nobody[..], &timed].concat()).await;
    let asked = asked.lock().unwrap().clone();
    let documents: std::collections::HashSet<_> = asked.iter().collect();
    let keys: std::collections::HashSet<_> = asked.iter().map(|(key, _)| key).collect();
    let bodies: std::collections::HashSet<_> = asked.iter().map(|(_, body)| body).collect();
    let n = documents.len();
    assert_eq!((n >= 2, keys.len(), bodies.len()), (true, n, n), "an invoice and a key of its own each");
    assert!(documents.iter().all(|d| asked.iter().filter(|a| a == d).count() == 2), "{asked:?}");
    let errors = &s["client_visible_errors"];
    for all in [&s["count"], &s["submit_retries"], &s["submit_errors"], &errors["http_5xx"], &errors["http_4xx"]] {
        assert_eq!(all, n, "{s}");
    }
    assert_eq!((code, &s["accepted"], &s["task_panics"]), (1, &json!(0), &json!(0)), "{s}");
    assert!(s["submit_seconds"].as_f64().unwrap() >= 1.0, "{s}");

    stop.send(true).unwrap();
    worker.await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn arguments_that_measure_nothing_are_refused() {
    let keys = "--count 1 --seller-key s --buyer-key b";
    let secrets = format!("{keys} --hook-base h --template /dev/null --no-webhook-setup 1");
    for (args, why) in [
        ("--count", "--count needs a value"),
        ("--api a", "--count is required"),
        ("--count x", "--count is a number"),
        ("--duration x", "--duration is a number"),
        ("--count 1", "--seller-key is required"),
        (keys, "--template or --templates is required"),
        (&format!("{keys} --template /none"), "/none: "),
        ("--mode inbound --count 0", "--count must be > 0"),
        (&secrets, "--seller-webhook-secret is required"),
        (&format!("{secrets} --seller-webhook-secret s"), "--buyer-webhook-secret is required"),
    ] {
        let (code, _, err) = load(&args.split(' ').collect::<Vec<_>>()).await;
        assert!(code == 2 && err.contains(why), "{args}: {code} {err}");
    }
}
