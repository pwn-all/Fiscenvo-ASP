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

/// Counts the bytes each thread allocates (reallocations count their new size), and those that it has given back.
struct Counting;

thread_local! {
    static ALLOCATED: Cell<u64> = const { Cell::new(0) };
    static FREED: Cell<u64> = const { Cell::new(0) };
}

fn count(n: usize) {
    let _ = ALLOCATED.try_with(|a| a.set(a.get() + n as u64));
}

fn uncount(n: usize) {
    let _ = FREED.try_with(|a| a.set(a.get() + n as u64));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(l.size());
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        uncount(l.size());
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        count(new);
        uncount(l.size());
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

#[test]
fn a_mime_part_of_nothing_but_header_lines_is_refused_before_it_is_taken_apart() {
    // Read before any signature is looked at: 41 MiB of such lines took a gigabyte of memory.
    let body = format!("--b\r\n{}\nx\r\n--b--\r\n", "a:\n".repeat(1 << 20));
    let (out, bytes) = allocated_by(|| peppol::mime::parse("multipart/related; boundary=b", body.as_bytes(), 4));
    assert!(out.unwrap_err().0.contains("header too large"));
    assert!(bytes < 4096, "{bytes} bytes allocated");
}

#[test]
fn a_document_for_myinvois_is_read_once_not_once_for_each_tax_of_a_line() {
    // The official rules accept both in a second; the mapping looked through all categories for each tax (minutes of a
    // processor at 28 000 of each), and told of every line what it misses (megabytes).
    let build = |xml: &str| {
        let now = time::macros::datetime!(2026-12-15 03:00 UTC);
        fiscenvo_asp::myinvois::document::build(xml, "C2584563222", &Default::default(), now)
    };
    let good = common::fixture("invoice-my.xml");
    let (i, j) =
        (good.find("<cac:ClassifiedTaxCategory>").unwrap(), good.find("</cac:ClassifiedTaxCategory>").unwrap());
    let category = &good[i..j + "</cac:ClassifiedTaxCategory>".len()];
    let tax = "<cac:TaxSubtotal><cbc:TaxableAmount currencyID=\"MYR\">0.01</cbc:TaxableAmount><cbc:TaxAmount currencyID=\"MYR\">0</cbc:TaxAmount><cac:TaxCategory><cbc:ID>E</cbc:ID></cac:TaxCategory></cac:TaxSubtotal>";
    let taxes = format!("<cac:TaxTotal>{}</cac:TaxTotal><cac:Item>", tax.repeat(2000));
    let xml = good.replacen(category, &category.repeat(2000), 1).replacen("<cac:Item>", &taxes, 1);
    let (out, bytes) = allocated_by(|| build(&xml));
    assert!(out.unwrap_err().iter().any(|v| v.rule == "asp-myinvois-size"));
    assert!(bytes < 128 * xml.len() as u64, "{} MiB allocated for {} KiB", bytes >> 20, xml.len() >> 10);

    let (i, j) = (good.find("<cac:InvoiceLine>").unwrap(), good.rfind("</Invoice>").unwrap());
    let line = &good[i..good.find("</cac:InvoiceLine>").unwrap() + "</cac:InvoiceLine>".len()];
    let line = line.replace("listID=\"CG\"", "listID=\"HS\"");
    let lines: String = (0..1000).map(|n| line.replacen("ID>1<", &format!("ID>{n}<"), 1)).collect();
    assert_eq!(build(&format!("{}{lines}{}", &good[..i], &good[j..])).unwrap_err().len(), 100);
}

#[test]
fn a_report_reads_its_document_once() {
    let line = "<cbc:Note>one more of many</cbc:Note>";
    let after = "</cbc:InvoiceTypeCode>";
    let xml = common::invoice(1).replacen(after, &format!("{after}{}", line.repeat(20_000)), 1);
    let (read, once) = allocated_by(|| ubl::parse(&xml).is_ok());
    let (reported, taken) = allocated_by(|| ubl::for_report(&xml).unwrap().0.is_some());
    assert!(read && reported && taken < once + once / 10, "{taken} bytes, where reading it takes {once}");
    // One that is no invoice is reported as it is.
    assert!(matches!(ubl::for_report("<other/>"), Ok((None, doc)) if doc.nodes.len() == 1));
    // `document-retry` looks at it before a refused report goes again.
    let (complete, taken) = allocated_by(|| fiscenvo_asp::tdd::validate_resubmit_payload(&xml));
    assert!(complete.is_ok() && taken < once + once / 10, "{taken} bytes, where reading it takes {once}");
}

#[test]
fn a_search_for_fields_that_has_spent_its_budget_copies_the_document_no_more() {
    // Rules that may each be about one of eight fields, on a document with 5 000 identifiers. (Its unknown field ends
    // the reading of each variant at once: the copies are what is counted.)
    let mut doc: serde_json::Value = serde_json::from_str(&common::fixture("../json/bis-billing-3.json")).unwrap();
    let id = serde_json::json!({ "id": "1" });
    doc["a"] = true.into();
    doc["payee"] = serde_json::json!({ "name": "P", "identifier": id, "legal_registration_id": "1" });
    doc["buyer"]["identifiers"] = vec![id.clone()].into();
    doc["seller"]["identifiers"] = vec![id; 5000].into();
    let body = doc.to_string();
    let search = |rules: &[&str]| {
        let found: Vec<_> = rules.iter().map(|r| ubl::fatal(r, "")).collect();
        let official = Default::default();
        let judge = fiscenvo_asp::json_doc::Judge::today(fiscenvo_asp::pint::CURRENT, &official);
        allocated_by(|| fiscenvo_asp::json_doc::errors(body.as_bytes(), &found, judge)).1
    };
    // 128 variants, where a request has 120; and 32 more.
    let rules = "PEPPOL-COMMON-R040 PEPPOL-COMMON-R041 PEPPOL-COMMON-R042 PEPPOL-COMMON-R043 PEPPOL-COMMON-R044 \
                 PEPPOL-COMMON-R045 PEPPOL-COMMON-R047 PEPPOL-COMMON-R049 PEPPOL-COMMON-R050 PEPPOL-COMMON-R052 \
                 PEPPOL-COMMON-R053 PEPPOL-COMMON-R054 PEPPOL-COMMON-R055 PEPPOL-COMMON-R056-1 PEPPOL-COMMON-R057 \
                 PEPPOL-COMMON-R059 BR-NL-36 BR-NL-37 BR-NL-38-1 BR-NL-39";
    let rules: Vec<&str> = rules.split_whitespace().collect();
    let (first, others) = rules.split_at(16);
    let (spent, alone, all) = (search(first), search(others), search(&rules));
    assert!(alone > spent / 5, "the others copy too while they may: {alone} bytes allocated, and {spent}");
    assert!(all < spent + spent / 20, "{all} bytes allocated, where spending the budget takes {spent}");
}

/// The fixture invoice with `content` as the content of its one extension.
fn with_extension(content: &str) -> String {
    let ext = "urn:oasis:names:specification:ubl:schema:xsd:CommonExtensionComponents-2";
    common::invoice(1).replacen(
        "  <cbc:CustomizationID>",
        &format!(
            "  <ext:UBLExtensions xmlns:ext=\"{ext}\"><ext:UBLExtension><ext:ExtensionContent>{content}</ext:ExtensionContent></ext:UBLExtension></ext:UBLExtensions>\n  <cbc:CustomizationID>"
        ),
        1,
    )
}

/// The structure check, then the rules of every PINT AE version (as a submission runs them).
fn violations(xml: &str) -> Vec<ubl::Violation> {
    match ubl::parse(xml) {
        Ok((u, d)) => fiscenvo_asp::pint::VERSIONS.iter().flat_map(|v| fiscenvo_asp::pint::check(v, &u, &d)).collect(),
        Err(v) => v,
    }
}

#[test]
fn ubl_fields_nested_in_an_extension_are_refused_before_any_rule_copies_their_text() {
    // 60 credit reasons nested in each other inside extension content, around 1 MiB of text: extension content is
    // checked as the XSD's lax wildcard does (a UBL field holds text only), so no rule reads the text once per level.
    let depth = 60;
    let content = format!(
        "{}{}{}",
        "<cac:DiscrepancyResponse><cbc:ResponseCode>".repeat(depth),
        "V".repeat(1 << 20),
        "</cbc:ResponseCode></cac:DiscrepancyResponse>".repeat(depth)
    );
    let xml = with_extension(&content);
    let (out, bytes) = allocated_by(|| violations(&xml));
    assert!(out.iter().any(|v| v.rule == "asp-ubl"), "{out:?}");
    assert!(bytes < 16 * xml.len() as u64, "{} MiB allocated for a {} MiB document", bytes >> 20, xml.len() >> 20);
    // Real extension content passes: an element of another namespace, with UBL fields in it as plain text.
    let seal =
        with_extension("<x:Seal xmlns:x=\"urn:example:seal\"><x:By>ERP</x:By><cbc:Note>sealed</cbc:Note></x:Seal>");
    assert!(ubl::parse(&seal).is_ok(), "{:?}", ubl::parse(&seal).err());
    // Not what the XSD allows: an element of the extension namespace itself or of none, a field holding elements.
    for bad in [
        "<ext:ExtensionURI>urn:x</ext:ExtensionURI>",
        "<plain xmlns=\"\"/>",
        "<x:Seal xmlns:x=\"urn:example:seal\"><cbc:Note><x:By/></cbc:Note></x:Seal>",
    ] {
        assert!(ubl::parse(&with_extension(bad)).is_err(), "{bad}");
    }
}

#[test]
fn a_json_document_with_too_many_values_is_refused_before_any_model_is_built() {
    // 40 000 minimal lines (3.3 MB): eleven times its size as a model, refused after one scan of the text.
    let mut doc = json_example("standard-invoice");
    let line = serde_json::json!({"quantity": 1, "unit_code": "C62", "price": 1, "item": {"name": "a"}, "vat": {"category": "O"}});
    doc["lines"] = serde_json::json!(vec![line; 40_000]);
    let body = serde_json::to_vec(&doc).unwrap();
    let (out, bytes) = allocated_by(|| fiscenvo_asp::json_doc::prepare(&body, 20 << 20));
    match out {
        Err(fiscenvo_asp::json_doc::Refusal::Invalid(p)) => {
            assert!(p[0].rule == "json-schema" && p[0].path.is_empty() && p[0].message.contains("values"), "{p:?}")
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("accepted"),
    }
    assert!(bytes < 64 << 10, "{} KiB allocated", bytes >> 10);
    // A large real invoice is not near the cap: 10 000 lines of the example's own.
    let mut doc = json_example("standard-invoice");
    let first = doc["lines"][0].clone();
    doc["lines"] = serde_json::json!(vec![first; 10_000]);
    doc.as_object_mut().unwrap().remove("totals");
    let body = serde_json::to_vec(&doc).unwrap();
    assert!(fiscenvo_asp::json_doc::prepare(&body, 20 << 20).is_ok());
}

#[test]
fn rules_comparing_repeated_identifiers_read_each_once_not_once_per_pair() {
    // An agent's invoice (flag 6) with 3 000 tax ids for the seller and 3 000 agent ids, all the same, and a payee
    // with 3 000 names like the seller's 3 000: ibr-176-ae and ibr-017 compare sets, not every pair.
    let n = 3000;
    let agent = |id: &str| format!("<cac:PartyIdentification><cbc:ID>{id}</cbc:ID></cac:PartyIdentification>");
    let build = |last_agent: &str| {
        let tax = "<cac:PartyTaxScheme><cbc:CompanyID>1</cbc:CompanyID><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>";
        let names = "<cac:PartyName><cbc:Name>a</cbc:Name></cac:PartyName>".repeat(n);
        let agents = agent("1").repeat(n - 1) + &agent(last_agent);
        common::invoice(1)
            .replace("<cbc:ProfileExecutionID>00000000<", "<cbc:ProfileExecutionID>00000100<")
            .replacen("<cac:PartyName><cbc:Name>Falcon Trading</cbc:Name></cac:PartyName>", &names, 1)
            .replacen(
                "<cac:PartyTaxScheme>\n        <cbc:CompanyID>100123456700003</cbc:CompanyID>\n        <cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme>\n      </cac:PartyTaxScheme>",
                &tax.repeat(n),
                1,
            )
            .replacen(
                "  <cac:PaymentMeans>",
                &format!(
                    "  <cac:PayeeParty>{names}</cac:PayeeParty><cac:SellerSupplierParty><cac:Party>{agents}</cac:Party></cac:SellerSupplierParty>\n  <cac:PaymentMeans>"
                ),
                1,
            )
    };
    let xml = build("1");
    let started = std::time::Instant::now();
    let (out, bytes) = allocated_by(|| violations(&xml));
    let mut took = started.elapsed();
    // The best of a few tries: a busy machine makes any of them slow.
    for _ in 0..5 {
        let started = std::time::Instant::now();
        violations(&xml);
        took = took.min(started.elapsed());
    }
    let rules: Vec<_> = out.iter().map(|v| v.rule.as_str()).collect();
    assert!(rules.contains(&"ibr-176-ae") && rules.contains(&"ibr-017"), "{rules:?}");
    // A tree of small elements costs about 30 times its text; pair by pair it was 300 MiB and 4 s (debug build).
    assert!(bytes < 64 * xml.len() as u64, "{} MiB allocated for a {} KiB document", bytes >> 20, xml.len() >> 10);
    assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    // One agent id that differs is a pair that differs.
    assert!(!violations(&build("2")).iter().any(|v| v.rule == "ibr-176-ae"));
}

/// One of the JSON examples (crates/asp/tests/json) as a value to change.
fn json_example(name: &str) -> serde_json::Value {
    let path = format!("{}/tests/json/{name}.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_json_array_that_writes_large_ubl_stops_at_the_size_limit() {
    // 100 000 one-character credit note reasons in 0.5 MB of JSON, each a 96-byte element of UBL: writing stops
    // once the UBL passes the limit, not at the end of the array.
    let mut doc = json_example("credit-note");
    doc["credit_note_reasons"] = serde_json::json!(vec!["1"; 100_000]);
    let body = serde_json::to_vec(&doc).unwrap();
    let limit = 256 << 10;
    match fiscenvo_asp::json_doc::prepare(&body, limit) {
        Err(fiscenvo_asp::json_doc::Refusal::TooLarge(n)) => assert!(n < limit + 4096, "{n} bytes written"),
        Err(other) => panic!("{other:?}"),
        Ok(p) => panic!("{} bytes of UBL accepted", p.xml.len()),
    }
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
    // (An `Expect` that asks for nothing, as some proxies pass it on.)
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nExpect:\r\nContent-Type: application/xml\r\nContent-Length: {length}\r\n\r\n"
    );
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
async fn checks_that_nobody_waits_for_any_more_take_no_more_threads_than_there_are_processors() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let env = need_db!(common::setup("rb_compute").await);
    let (running, most, ran) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let counts = std::sync::Arc::new((running, most, ran));
    let check = || {
        let counts = counts.clone();
        env.st.compute(move || {
            counts.1.fetch_max(counts.0.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(300));
            counts.0.fetch_sub(1, Ordering::SeqCst);
            counts.2.fetch_add(1, Ordering::SeqCst);
        })
    };
    let processors = std::thread::available_parallelism().unwrap().get();
    let given_up = (0..3 * processors).map(|_| tokio::time::timeout(std::time::Duration::from_millis(50), check()));
    assert!(futures_util::future::join_all(given_up).await.iter().all(Result::is_err));
    check().await.unwrap();
    assert_eq!(counts.1.load(Ordering::SeqCst), processors);
    assert!(counts.2.load(Ordering::SeqCst) <= processors + 1, "those that gave up while they waited never ran");
}

/// A large document takes many times its size while it is read: the access point and the worker read theirs in the same
/// turns as the checks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_access_point_and_the_worker_read_documents_in_turns() {
    let env = need_db!(common::setup("rb_turns").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    assert_eq!(env.submit(&key, &common::invoice(1), None).await.0, 202);
    let reported = "SELECT count(*) FROM documents WHERE tdd IS NOT NULL";
    let processors = std::thread::available_parallelism().unwrap().get() as u32;
    let turns = env.st.processors.acquire_many(processors).await.unwrap();
    // The invoice's jobs, and a message without an envelope, which is refused as soon as it is read.
    let (peer, h) = (env.st.ap_creds().unwrap(), common::invoice_header(common::SELLER, common::BUYER, "none"));
    let (jobs, message) = (env.run_jobs(), env.as4_send_sbd(&peer, &h, b"<none/>", "none@peer.test"));
    tokio::pin!(jobs, message);
    let either = futures_util::future::select(&mut jobs, &mut message);
    assert!(tokio::time::timeout(std::time::Duration::from_secs(1), either).await.is_err(), "answered out of turn");
    assert_eq!(env.count(reported).await, 0, "reported out of turn");
    let gone_out = "SELECT count(*) FROM documents WHERE send_tried_at IS NOT NULL";
    assert_eq!(env.count(gone_out).await, 0, "signed out of turn");
    drop(turns);
    let ((), (code, answer)) = tokio::join!(jobs, message);
    assert_eq!((code, common::ebms_code(&answer).as_deref()), (200, Some("EBMS:0003")), "{answer}");
    assert_eq!(env.count(reported).await, 1);
}

/// What is made of a stored document takes several times its size, and a worker runs 32 jobs at once, a client may read as many:
/// a process has no more of the large ones in hand than it has room for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_process_has_only_so_many_large_documents_in_hand() {
    let env = need_db!(common::setup("rb_room").await);
    let ((_, a), (_, b)) = env.seller_and_buyer().await;
    let after = "</cbc:InvoiceTypeCode>";
    let note = format!("{after}<cbc:Note>{}</cbc:Note>", "x".repeat(100 << 10));
    let submitted = async |xml: &str| {
        let (code, d) = env.submit(&a, xml, None).await;
        assert_eq!(code, 202, "{d}");
        d["id"].as_str().unwrap().to_string()
    };
    let large = submitted(&common::invoice(1).replacen(after, &note, 1)).await;
    let small = submitted(&common::invoice(2)).await;
    // As if others had all of it: the jobs of the large one come back later, with no attempt counted.
    let others = env.st.room(usize::MAX).unwrap();
    env.run_jobs().await;
    assert_eq!(env.doc(&a, &small).await["state"], "sent");
    let waiting = "SELECT kind, attempts, last_error IS NULL AND run_at > now() FROM jobs
                    WHERE ref_id = $1 AND done_at IS NULL ORDER BY kind";
    let waiting: Vec<(String, i32, bool)> =
        sqlx::query_as(waiting).bind(large.parse::<uuid::Uuid>().unwrap()).fetch_all(&env.st.db).await.unwrap();
    assert_eq!(waiting, [("report".to_string(), 0, true), ("send".to_string(), 0, true)]);
    let get = async |path: &str| env.http.get(format!("{}{path}", env.api)).bearer_auth(&a).send().await.unwrap();
    let read = async |id: &str| get(&format!("/v1/documents/{id}/xml")).await;
    let refused = read(&large).await;
    assert_eq!((refused.status().as_u16(), refused.headers()["retry-after"].to_str().unwrap()), (503, "5"));
    assert_eq!(read(&small).await.status(), 200);
    let today = time::OffsetDateTime::now_utc().date();
    let (from, to) = (today.previous_day().unwrap(), today + time::Duration::days(2));
    let export = get(&format!("/v1/archive/export?from={from}&to={to}")).await.text();
    tokio::pin!(export);
    let soon = tokio::time::timeout(std::time::Duration::from_millis(500), &mut export);
    assert!(soon.await.is_err(), "an export waits for its turn");
    drop(others);
    assert_eq!(export.await.unwrap().lines().count(), 2);
    env.until("sent", async || env.doc(&a, &large).await["state"] == "sent").await;
    assert_eq!(read(&large).await.status(), 200);
    // The status message about it needs nothing of it, so it does not wait.
    let _others = env.st.wait_for_room(usize::MAX).await;
    let received = env.get(&b, "/v1/documents?direction=inbound").await.1;
    let received = received["items"].as_array().unwrap().iter().find(|d| d["number"] == "INV-2026-0001").unwrap();
    let path = format!("/v1/documents/{}/acknowledge", received["id"].as_str().unwrap());
    assert_eq!(env.call(&b, reqwest::Method::POST, &path, None).await.0, 200);
    env.run_jobs().await;
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE mls_sent_at IS NOT NULL").await, 1);
}

/// With the documents in the database, the default, their rows hold them: what there is no room for is not read with
/// its row either. Nor what release 2.0.1 has stored, whose rows do not say how much it is. (All on one thread, whose
/// allocations are counted.)
#[tokio::test]
async fn a_document_in_the_database_is_read_only_once_there_is_room_for_it() {
    let env = need_db!(common::setup("rb_inline").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let size = 4 << 20;
    for (n, stored_by) in [(1, "this release"), (2, "2.0.1")] {
        if stored_by == "2.0.1" {
            common::stored_by_2_0_1(&env.st.db).await;
        }
        let (code, d) = env.submit(&key, &common::large_invoice(n, size), None).await;
        assert_eq!(code, 202, "{d}");
        let id = d["id"].as_str().unwrap();
        let xml = async || {
            let get = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&key);
            let res = get.send().await.unwrap();
            (res.status().as_u16(), res.bytes().await.unwrap().len())
        };
        let others = env.st.room(usize::MAX).unwrap();
        let before = ALLOCATED.with(Cell::get);
        env.run_jobs().await;
        assert_eq!(xml().await.0, 503, "{stored_by}");
        let read = ALLOCATED.with(Cell::get) - before;
        assert!(read < size as u64 / 2, "{stored_by}: {read} bytes for a document that has to wait");
        drop(others);
        env.until("sent and reported", async || {
            let d = env.doc(&key, id).await;
            d["state"] == "sent" && d["fta_state"] == "accepted"
        })
        .await;
        let (code, bytes) = xml().await;
        assert!(code == 200 && bytes > size, "{stored_by}: {code}, {bytes} bytes");
    }
}

/// To have a document sent again is a request without a body, and nobody reserves memory for it: neither the document
/// nor its report is read, whatever other clients have in hand. (All on one thread, whose allocations are counted.)
#[tokio::test]
async fn a_document_is_sent_again_without_being_read() {
    let env = need_db!(common::setup("rb_retry").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let size = 4 << 20;
    let (code, d) = env.submit(&key, &common::large_invoice(1, size), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap();
    env.until("sent and reported", async || {
        let d = env.doc(&key, id).await;
        d["state"] == "sent" && d["fta_state"] == "accepted"
    })
    .await;
    // As if its receiver had not answered, and corner 5 had taken its report back.
    let failed = "UPDATE documents SET state = 'failed', receipt = NULL, undelivered = true, mls_rejected = true, fta_state = 'withdrawn',
                         tdd_withdraw = tdd, tdd_withdraw_instance_id = 'w' WHERE direction = 'outbound';
                  DELETE FROM peer_acceptances";
    sqlx::raw_sql(failed).execute(&env.st.db).await.unwrap();
    let large = "SELECT count(*) FROM documents WHERE direction = 'outbound'
                    AND least(octet_length(payload), octet_length(tdd), octet_length(tdd_withdraw)) > 4000000";
    assert_eq!(env.count(large).await, 1);
    let _others = env.st.room(usize::MAX).unwrap();
    let before = ALLOCATED.with(Cell::get);
    let path = format!("/v1/documents/{id}/retry");
    let (code, d) = env.call(&key, reqwest::Method::POST, &path, None).await;
    let read = ALLOCATED.with(Cell::get) - before;
    assert_eq!((code, &d["state"], &d["fta_state"]), (202, &"validated".into(), &"pending".into()), "{d}");
    assert!(read < size as u64 / 2, "{read} bytes to queue a document again");
}

/// A large document that does not fit now comes to its turn, and then its report, however many smaller ones keep coming
/// that do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn smaller_documents_do_not_pass_over_a_large_one_for_ever() {
    let second = std::time::Duration::from_secs(1);
    let env = need_db!(
        common::setup_with("rb_line", |c| {
            c.max_document_bytes = 1 << 20;
            c.cluster.max_body_bytes_in_flight = 3 << 20;
            // A job may take five seconds. Its turn takes longer than that here.
            c.cluster.job_lease = second;
            c.http_timeout = second;
        })
        .await
    );
    let ((_, key), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&key, &common::large_invoice(1, 900 << 10), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap();
    // The smaller ones have all of the room. Now and then one of them is done, and the next one is there at once. Three
    // have to be done for the large one.
    let (st, smaller) = (env.st.clone(), 300 << 10);
    let mut others: std::collections::VecDeque<_> = std::iter::from_fn(|| st.room(smaller)).collect();
    assert_eq!(others.len(), 10);
    let coming = tokio::spawn(async move {
        loop {
            for _ in 0..250 {
                tokio::time::sleep(second / 100).await;
                others.extend(std::iter::from_fn(|| st.room(smaller)));
            }
            others.pop_front();
        }
    });
    // For the first minute it is put back.
    env.run_jobs().await;
    let put_back = "SELECT count(*) FROM jobs
                     WHERE kind IN ('send', 'report') AND done_at IS NULL AND attempts = 0 AND run_at > now()";
    assert_eq!(env.count(put_back).await, 2);
    sqlx::query("UPDATE jobs SET created_at = created_at - interval '61 seconds'").execute(&env.st.db).await.unwrap();
    let gone = env.until("sent and reported", async || {
        let d = env.doc(&key, id).await;
        d["state"] == "sent" && d["fta_state"] == "accepted"
    });
    tokio::time::timeout(second * 90, gone).await.expect("its turn does not come");
    coming.abort();
}

/// A connection of the pool lives for half an hour, and there are ten or more in each process.
#[tokio::test]
async fn an_idle_connection_keeps_nothing_of_a_large_document() {
    let (url, _) = need_db!(common::fresh("rb_buffers").await);
    let pool = common::connect(&url).await;
    let held = || ALLOCATED.with(Cell::get) - FREED.with(Cell::get);
    let before = held();
    let document = vec![7u8; 8 << 20];
    let back: Vec<u8> = sqlx::query_scalar("SELECT $1::bytea").bind(&document).fetch_one(&pool).await.unwrap();
    assert!(back == document);
    drop((back, document));
    while pool.num_idle() < pool.size() as usize {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let kept = held().saturating_sub(before);
    assert!(kept < 1 << 20, "{kept} bytes");
}

/// The documents on their way to a receiver that hangs leave room for the others: here for their own reports, which go
/// to somebody who answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiver_that_hangs_does_not_hold_up_the_large_documents_of_others() {
    let hangs = |c: &mut fiscenvo_asp::config::Config| {
        c.max_document_bytes = 1 << 20;
        c.cluster.max_body_bytes_in_flight = 3 << 20;
        c.http_timeout = std::time::Duration::from_secs(300);
    };
    let (env, f) = need_db!(common::setup_faulty("rb_hangs", hangs).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    // It takes the connection, and never a word is heard from it.
    let (silent, _) = common::bind().await;
    *f.peer.upstreams.lock().unwrap() = vec![silent.local_addr().unwrap()];
    for n in 1..=4 {
        let (code, d) = env.submit(&key, &common::large_invoice(n, 900 << 10), None).await;
        assert_eq!(code, 202, "{d}");
    }
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(fiscenvo_asp::jobs::worker(env.st.clone(), stopped));
    let mut out = (0i64, 0i64);
    for _ in 0..300 {
        // (Without the seconds that a job without room waits.)
        sqlx::query(
            "UPDATE jobs SET run_at = now() WHERE done_at IS NULL AND kind IN ('send', 'report') AND run_at > now()",
        )
        .execute(&f.direct)
        .await
        .unwrap();
        out = sqlx::query_as("SELECT count(send_tried_at), count(tdd_sent_at) FROM documents")
            .fetch_one(&f.direct)
            .await
            .unwrap();
        if out == (4, 4) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(out, (4, 4), "on their way, and reported");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE state = 'validated'").await, 4, "nobody has answered");
    worker.abort();
}

/// A message of one megabyte may unpack to a hundred, and as many as there are request slots may come at once: they wait for
/// those before them, and small ones do not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_access_point_unpacks_large_documents_in_turns() {
    let env = need_db!(common::setup("rb_unpack").await);
    env.seller_and_buyer().await;
    let after = "</cbc:InvoiceTypeCode>";
    let note = format!("{after}<cbc:Note>{}</cbc:Note>", "x".repeat(100 << 10));
    let send = async |xml: String| {
        let h = common::invoice_header(common::SELLER, common::BUYER, &uuid::Uuid::new_v4().to_string());
        let (code, answer) = env.as4_send(&env.c5.creds, &h, &xml, &common::new_message_id()).await;
        assert!(code == 200 && answer.contains("Receipt"), "{answer}");
    };
    let all = env.st.unpacked.available_permits();
    let others = env.st.unpacked.acquire_many(all as u32).await.unwrap();
    let large = send(common::invoice(1).replacen(after, &note, 1));
    tokio::pin!(large);
    assert!(tokio::time::timeout(std::time::Duration::from_secs(1), &mut large).await.is_err(), "out of turn");
    send(common::invoice(2)).await;
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    drop(others);
    large.await;
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 2);
    assert_eq!(env.st.unpacked.available_permits(), all, "its turn is over");
}

/// Finding the fields of a refused JSON document runs the rules on its variants: that waits for its turn as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fields_of_a_refused_json_document_are_found_in_turns() {
    use std::sync::{Arc, Mutex, OnceLock};
    // A validation service that refuses the document and has taken every turn by then.
    let processors = std::thread::available_parallelism().unwrap().get() as u32;
    let (turns, taken) = (Arc::new(OnceLock::<Arc<tokio::sync::Semaphore>>::new()), Arc::new(Mutex::new(None)));
    let (all, kept) = (turns.clone(), taken.clone());
    let refuse = move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
        let (all, kept) = (all.clone(), kept.clone());
        async move {
            let all = all.get().unwrap().clone().acquire_many_owned(processors).await.unwrap();
            *kept.lock().unwrap() = Some(all);
            let errors = serde_json::json!([{ "rule": "BR-CL-23", "message": "m" }]);
            axum::Json(serde_json::json!({ "errors": errors, "customization": q["customization"] }))
        }
    };
    let (l, url) = common::bind().await;
    common::serve(l, axum::Router::new().route("/validate", axum::routing::post(refuse)));
    let env = common::setup_with("rb_fields", |c| {
        c.validator_url = Some(format!("{url}/validate"));
        c.specifications = fiscenvo_asp::spec::parse_list(["bis-billing-3"].into_iter()).unwrap();
        c.country = "BE".into();
    });
    let env = need_db!(env.await);
    turns.set(env.st.processors.clone()).unwrap();
    let (_, key) = env.client("Erp", common::ALL).await;
    let doc = serde_json::from_str(&common::fixture("../json/bis-billing-3.json")).unwrap();
    let answer = env.pcall(&key, reqwest::Method::POST, "/v1/validate", doc);
    tokio::pin!(answer);
    let refused = async {
        while taken.lock().unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    };
    tokio::select! {
        early = &mut answer => panic!("found out of turn: {early:?}"),
        () = refused => drop(taken.lock().unwrap().take()),
    }
    let (code, v) = answer.await;
    assert_eq!((code, v["errors"][0]["path"].as_str()), (200, Some("lines[*].unit_code")), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_bodies_being_drained_hold_no_request_slot_and_are_cut_off() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let env = need_db!(
        common::setup_with("rb_drain", |c| {
            c.max_concurrent_requests = 2;
            c.max_document_bytes = 64 << 10;
            c.cluster.header_read_timeout = std::time::Duration::from_secs(1);
        })
        .await
    );
    let (_, key) = env.client("Busy", common::ALL).await;
    // Two unauthenticated senders declare bodies over the limit and trickle them; two clients do not declare theirs.
    let over = env.st.cfg.max_document_bytes + 1;
    let mut slow = vec![];
    for _ in 0..2 {
        slow.push(partial_post(&env.api, "/v1/documents", over, 1024).await);
        let mut s = tokio::net::TcpStream::connect(env.api.trim_start_matches("http://")).await.unwrap();
        s.write_all(chunked_post(&key, 2 * over).as_bytes()).await.unwrap();
        s.write_all(&vec![b'x'; over]).await.unwrap();
        slow.push(s);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Every request slot is still free for clients.
    for _ in 0..3 {
        assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    }
    // The drain lasts HEADER_READ_TIMEOUT_SECS at most: then 413 and the connection closes.
    let declared = format!("the body is {over} bytes");
    for (s, says) in slow.iter_mut().zip([declared.as_str(), "at most 65536 bytes are accepted"].into_iter().cycle()) {
        let mut answer = vec![];
        tokio::time::timeout(std::time::Duration::from_secs(5), s.read_to_end(&mut answer)).await.unwrap().unwrap();
        let answer = String::from_utf8(answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 413 ") && answer.contains(says), "{answer}");
    }
}

/// The head of a request whose body does not say how long it is, and that of its only chunk.
fn chunked_post(key: &str, size: usize) -> String {
    format!(
        "POST /v1/documents HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nTransfer-Encoding: chunked\r\n\r\n{size:x}\r\n"
    )
}

/// Many HTTP/1.1 clients write all of a body before they read anything, and a proxy that cannot get rid of one says
/// 502.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_of_many_times_the_limit_is_taken_and_its_sender_can_read_the_answer() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let env = need_db!(common::setup_with("rb_drain_all", |c| c.max_document_bytes = 1 << 20).await);
    let length = 12 << 20;
    let declared = partial_post(&env.api, "/v1/documents", length, length).await;
    let (_, key) = env.client("Streams", common::ALL).await;
    let mut chunked = tokio::net::TcpStream::connect(env.api.trim_start_matches("http://")).await.unwrap();
    chunked.write_all(chunked_post(&key, length).as_bytes()).await.unwrap();
    chunked.write_all(&vec![b'x'; length]).await.unwrap();
    chunked.write_all(b"\r\n0\r\n\r\n").await.unwrap();
    let says = format!("the body is {length} bytes; at most 1048576 are accepted");
    for (mut s, says) in
        [(declared, says.as_str()), (chunked, "the body is too large; at most 1048576 bytes are accepted")]
    {
        // The connection is good for the next request too.
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut answers = String::new();
        s.read_to_string(&mut answers).await.unwrap();
        assert!(answers.starts_with("HTTP/1.1 413 ") && answers.contains(says), "{answers}");
        assert!(answers.contains("HTTP/1.1 200 ") && answers.ends_with("\r\n\r\nok"), "{answers}");
    }
    // Who asks before sending it, as curl does, hears it before the first byte.
    let mut asks = tokio::net::TcpStream::connect(env.api.trim_start_matches("http://")).await.unwrap();
    let head =
        format!("POST /v1/documents HTTP/1.1\r\nHost: x\r\nContent-Length: {length}\r\nExpect: 100-Continue\r\n\r\n");
    asks.write_all(head.as_bytes()).await.unwrap();
    let mut answer = String::new();
    let read = asks.read_to_string(&mut answer);
    tokio::time::timeout(std::time::Duration::from_secs(5), read).await.unwrap().unwrap();
    assert!(answer.starts_with("HTTP/1.1 413 ") && answer.contains(&says), "{answer}");
}

/// With the settings that Peppol asks for the largest AS4 message is as large as all that a listener takes at once: one that
/// is larger and does not say so gets the 413 all the same, and not a 503 each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_as4_message_that_is_too_long_for_the_whole_budget_hears_that_it_is_too_long() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (document, message) = (64 << 10, 2 * (64 << 10) + (1 << 20));
    let env = common::setup_with("rb_as4_long", |c| {
        (c.max_document_bytes, c.cluster.max_body_bytes_in_flight) = (document, message);
    });
    let env = need_db!(env.await);
    for (length, says) in [(message, "HTTP/1.1 200 "), (message + 1, "HTTP/1.1 413 ")] {
        let mut s = tokio::net::TcpStream::connect(common::fault::addr_of(&env.as4)).await.unwrap();
        let head = format!(
            "POST /as4 HTTP/1.1\r\nHost: x\r\nContent-Type: application/soap+xml\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n{length:x}\r\n"
        );
        s.write_all(head.as_bytes()).await.unwrap();
        s.write_all(&vec![b'x'; length]).await.unwrap();
        s.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with(says), "{length}: {answer}");
    }
    // Its operator can see that somebody's messages do not get in. (The other one was no AS4 message.)
    let refused = env.st.metrics.as4_inbound_refused.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(refused, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partner_bodies_over_their_limit_hold_no_request_slot_before_authentication() {
    let env = need_db!(
        common::setup_with("rb_partner_drain", |c| {
            c.max_concurrent_requests = 2;
            c.cluster.header_read_timeout = std::time::Duration::from_secs(2);
        })
        .await
    );
    let (_, key) = env.client("Busy", common::ALL).await;
    // Two senders without a key declare 100 000 bytes to the partner tree (over its 64 KiB, under the listener's
    // limit) and send 1 KiB of them.
    let mut slow = vec![];
    for _ in 0..2 {
        slow.push(partial_post(&env.api, "/v1/partner/clients", 100_000, 1024).await);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // They are refused without waiting for their bodies: every request slot is free for clients.
    for _ in 0..3 {
        assert_eq!(env.get(&key, "/v1/me").await.0, 200);
    }
    for s in &mut slow {
        let status = status_within(s, std::time::Duration::from_millis(500)).await;
        assert!(status.as_deref().is_some_and(|l| l.contains("401")), "{status:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partners_clients_and_their_live_keys_are_capped() {
    use fiscenvo_asp::partner::{MAX_CLIENTS, MAX_LIVE_KEYS};
    use reqwest::Method as M;
    let env = need_db!(common::setup_with("rb_partner_caps", |_| {}).await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    // Each key has its own rate limit: a client has at most MAX_LIVE_KEYS live ones (the first came with it).
    let (client, _) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let keys = format!("/v1/partner/clients/{client}/keys");
    let issue = || env.pcall(&pkey, M::POST, &keys, serde_json::json!({ "scopes": ["documents:read"] }));
    let mut last = String::new();
    for _ in 1..MAX_LIVE_KEYS {
        let (code, v) = issue().await;
        assert_eq!(code, 201, "{v}");
        last = v["id"].as_str().unwrap().to_string();
    }
    let (code, v) = issue().await;
    assert_eq!(code, 409, "{v}");
    // A revoked key makes room.
    let (code, v) = env.call(&pkey, M::DELETE, &format!("{keys}/{last}"), None).await;
    assert!(code < 300, "{code} {v}");
    assert_eq!(issue().await.0, 201);
    // Each client has its own quotas: a partner has at most MAX_CLIENTS (production ones here: sandbox clients
    // have a lower bound of their own, partners::a_partner_creates_a_bounded_number_of_sandbox_clients_and_keys).
    sqlx::query(
        "INSERT INTO clients (id, name, sandbox, partner_id)
         SELECT gen_random_uuid(), 'c' || g, false, $1 FROM generate_series(1, $2) g",
    )
    .bind(partner)
    .bind(MAX_CLIENTS - 2)
    .execute(&env.st.db)
    .await
    .unwrap();
    let new_client = || {
        env.pcall(&pkey, M::POST, "/v1/partner/clients", serde_json::json!({ "name": "one more", "sandbox": false }))
    };
    assert_eq!(new_client().await.0, 201);
    let (code, v) = new_client().await;
    assert_eq!(code, 409, "{v}");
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
async fn a_body_that_stops_after_a_burst_gives_its_budget_back_after_the_grace_period() {
    let env = need_db!(common::setup_with("rb_burst", |c| c.cluster.max_body_bytes_in_flight = 1 << 20).await);
    let limits = fiscenvo_asp::server::Limits {
        header_read_timeout: std::time::Duration::from_secs(1),
        max_connections: 64,
        max_connections_per_ip: 64,
        body_min_rate: 1000,
    };
    let (l, as4) = common::bind().await;
    common::serve_with(l, fiscenvo_asp::ap::as4_router(env.st.clone()), limits, env.st.metrics.clone());
    // 800 KiB of a body at once, then nothing: at 1000 B/s on average that would buy 800 s of silence.
    let mut burst = partial_post(&as4, "/as4", 900 << 10, 800 << 10).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut second = partial_post(&as4, "/as4", 800 << 10, 800 << 10).await;
    let status = status_within(&mut second, std::time::Duration::from_secs(1)).await;
    assert!(
        status.as_deref().is_some_and(|l| l.contains("503")),
        "the budget is held while the body is due: {status:?}"
    );
    // It buys the one-second grace: then it is cut off and its bytes come back.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let mut third = partial_post(&as4, "/as4", 800 << 10, 800 << 10).await;
    let status = status_within(&mut third, std::time::Duration::from_secs(5)).await;
    assert!(status.as_deref().is_some_and(|l| !l.contains("503")), "{status:?}");
    let _ = status_within(&mut burst, std::time::Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bodies_that_burst_then_trickle_at_the_minimum_rate_give_their_budget_back() {
    use tokio::io::AsyncWriteExt;
    let env = need_db!(common::setup_with("rb_burst_trickle", |c| c.cluster.max_body_bytes_in_flight = 1 << 20).await);
    let limits = fiscenvo_asp::server::Limits {
        header_read_timeout: std::time::Duration::from_secs(1),
        max_connections: 64,
        max_connections_per_ip: 64,
        body_min_rate: 8192,
    };
    let (l, as4) = common::bind().await;
    common::serve_with(l, fiscenvo_asp::ap::as4_router(env.st.clone()), limits, env.st.metrics.clone());
    // Two unauthenticated /as4 uploads burst 500 KiB each (1 000 KiB of the 1 MiB budget), then keep trickling
    // at 9 000 B/s (above BODY_MIN_RATE = 8 192 B/s).
    let mut tricklers = Vec::new();
    for _ in 0..2 {
        let mut s = partial_post(&as4, "/as4", 900 << 10, 500 << 10).await;
        tricklers.push(tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                if s.write_all(&[b'x'; 900]).await.is_err() {
                    break;
                }
            }
        }));
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut blocked = partial_post(&as4, "/as4", 400 << 10, 400 << 10).await;
    let status = status_within(&mut blocked, std::time::Duration::from_secs(1)).await;
    assert!(status.as_deref().is_some_and(|l| l.contains("503")), "budget held right after burst: {status:?}");
    // Because both must keep up with half their own pace, they are cut near HEADER_READ_TIMEOUT, not REQUEST_TIMEOUT.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let mut third = partial_post(&as4, "/as4", 800 << 10, 800 << 10).await;
    let status = status_within(&mut third, std::time::Duration::from_secs(5)).await;
    assert!(status.as_deref().is_some_and(|l| !l.contains("503")), "budget freed near header_read_timeout: {status:?}");
    for t in tricklers {
        t.abort();
    }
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
async fn answers_waiting_for_their_readers_stay_within_the_answer_budget_and_hold_no_request_slot() {
    use axum::routing::get;
    use tokio::io::AsyncWriteExt;
    let env = need_db!(
        common::setup_with("rb_answers", |c| {
            c.max_concurrent_requests = 1;
            c.cluster.max_body_bytes_in_flight = 20 << 20;
        })
        .await
    );
    let big = || async { vec![b'x'; 16 << 20] };
    static FILE: [u8; 256 << 10] = [b'x'; 256 << 10];
    let file = || async {
        let mut r = axum::response::IntoResponse::into_response(&FILE[..]);
        r.extensions_mut().insert(fiscenvo_asp::Shared);
        r
    };
    let routes = axum::Router::new()
        .route("/big", get(big).post(big))
        .route("/small", get(|| async { "ok" }))
        .route("/file", get(file));
    let app = fiscenvo_asp::limit(routes, &env.st, 1024);
    let limits = fiscenvo_asp::server::Limits {
        header_read_timeout: std::time::Duration::from_secs(1),
        max_connections: 64,
        max_connections_per_ip: 64,
        body_min_rate: 1000,
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    common::serve_with(l, app, limits, env.st.metrics.clone());
    // A reader that asks for 16 MiB and takes none of it.
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    let mut stalled = sock.connect(addr).await.unwrap();
    stalled.write_all(b"GET /big HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Its answer is held against the 20 MiB for answers: a second one does not fit (503, retry), while the only
    // request slot is free for anything else.
    let get = |path: &'static str| reqwest::get(format!("http://{addr}{path}"));
    assert_eq!(get("/big").await.unwrap().status(), 503);
    assert_eq!(get("/small").await.unwrap().status(), 200);
    // A static file holds no memory of its own: it needs no room.
    assert_eq!(get("/file").await.unwrap().status(), 200);
    // An answer to a request that may have changed something is sent all the same (holding its request slot).
    let posted = reqwest::Client::new().post(format!("http://{addr}/big")).send().await.unwrap();
    assert_eq!((posted.status().as_u16(), posted.bytes().await.unwrap().len()), (200, 16 << 20));
    // Cut off after a second without progress, the stalled reader gives its 16 MiB back.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let again = get("/big").await.unwrap();
    assert_eq!((again.status().as_u16(), again.bytes().await.unwrap().len()), (200, 16 << 20));
    drop(stalled);
}

/// Somebody who asks for a document of so many bytes and takes nothing of it: it stays in the memory for answers.
async fn takes_nothing(env: &common::Env, client: uuid::Uuid, key: &str, bytes: usize) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                                request_sha256, payload, sbdh_instance_id, retain_until)
         VALUES ($1, $2, 'outbound', 'rejected', 'not_required', 'invoice', 's', 'r', 'd', 'p',
                 '', $3, $1::text, now())",
    )
    .bind(id)
    .bind(client)
    .bind(env.st.vault.seal(&format!("doc:{id}:payload"), &vec![b'x'; bytes]))
    .execute(&env.st.db)
    .await
    .unwrap();
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    let mut s = sock.connect(env.api.trim_start_matches("http://").parse().unwrap()).await.unwrap();
    let head = format!("GET /v1/documents/{id}/xml HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\n\r\n");
    s.write_all(head.as_bytes()).await.unwrap();
    let begun = status_within(&mut s, std::time::Duration::from_secs(20)).await;
    assert!(begun.as_deref().is_some_and(|l| l.contains("200")), "{begun:?}");
    s
}

/// The evidence of a document with a few large reports is larger than all the memory for answers. It goes out all the
/// same, also while others read theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evidence_larger_than_all_the_memory_for_answers_is_handed_out() {
    let budget = 8 << 20;
    let env = need_db!(common::setup_with("rb_evidence", |c| c.cluster.max_body_bytes_in_flight = budget).await);
    let ((_, a), (buyer, b)) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&a, &common::large_invoice(1, 7 << 19), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap();
    env.until("sent and reported", async || {
        let d = env.doc(&a, id).await;
        d["state"] == "sent" && d["fta_state"] == "accepted"
    })
    .await;
    let _reader = takes_nothing(&env, buyer, &b, 7 << 20).await;
    let get = env.http.get(format!("{}/v1/documents/{id}/evidence?part=all", env.api)).bearer_auth(&a);
    let res = get.send().await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let evidence = res.text().await.unwrap();
    assert!(evidence.len() > budget, "{} bytes", evidence.len());
    // It has the report twice, as the present one and among the attempts.
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert!(evidence["tdd_attempts"][0]["xml_base64"] == evidence["tdd_base64"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_accounts_slow_readers_never_starve_another_accounts_large_answers() {
    use tokio::io::AsyncWriteExt;
    let budget = 20 << 20; // 20 MiB listener answer budget; one account may hold at most 10 MiB.
    let env = need_db!(
        common::setup_with("rb_answer_share", |c| {
            c.cluster.max_body_bytes_in_flight = budget;
        })
        .await
    );
    let ((ca, ka), (cb, kb)) = env.seller_and_buyer().await;
    // A second key of account A: the share is per account, not per key.
    let ka2 = env.key(ca, common::ALL).await;
    let (code, d) = env.submit(&ka, &common::invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let src = uuid::Uuid::parse_str(d["id"].as_str().unwrap()).unwrap();
    let seed = async |client: uuid::Uuid, size: usize| -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        let sealed = env.st.vault.seal(&format!("doc:{id}:payload"), &vec![b'x'; size]);
        sqlx::query(
            "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, number, doc_uuid, issue_date, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, retain_until)
             SELECT $1, $2, direction, 'rejected', fta_state, kind, number, $3, issue_date, sender, receiver, doctype, process, request_sha256, $4, $3, retain_until FROM documents WHERE id = $5",
        )
        .bind(id)
        .bind(client)
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(sealed)
        .bind(src)
        .execute(&env.st.db)
        .await
        .unwrap();
        id
    };
    let doc_size = 7 << 20; // 7 MiB: one fits in A's 10 MiB share, two (14 MiB) do not; three (21 MiB) would fill the 20 MiB pool.
    let doc_a = seed(ca, doc_size).await;
    let doc_b = seed(cb, doc_size).await;
    let (l, api) = common::bind().await;
    // (No reader is cut off as too slow before the test is over, on a busy machine either.)
    let limits = fiscenvo_asp::server::Limits {
        header_read_timeout: std::time::Duration::from_secs(120),
        max_connections: 64,
        max_connections_per_ip: 64,
        body_min_rate: 8192,
    };
    common::serve_with(l, fiscenvo_asp::api_app(env.st.clone()), limits, env.st.metrics.clone());
    let addr: std::net::SocketAddr = api.trim_start_matches("http://").parse().unwrap();
    // Account A opens three stalled readers (using both of its keys): only the first fits in its share.
    let mut stalled = Vec::new();
    for (key, status) in [(&ka, "200"), (&ka2, "503"), (&ka, "503")] {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.set_recv_buffer_size(4096).unwrap();
        let mut s = sock.connect(addr).await.unwrap();
        let head = format!("GET /v1/documents/{doc_a}/xml HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\n\r\n");
        s.write_all(head.as_bytes()).await.unwrap();
        // The others (even on another key of the same account) are refused with 503.
        let got = status_within(&mut s, std::time::Duration::from_secs(20)).await;
        assert!(got.as_deref().is_some_and(|l| l.contains(status)), "account A's share, not {status}: {got:?}");
        stalled.push(s);
    }
    // Account B still gets its 7 MiB answer while A's slow reader holds its share.
    let res = env.http.get(format!("{api}/v1/documents/{doc_b}/xml")).bearer_auth(&kb).send().await.unwrap();
    assert_eq!(res.status().as_u16(), 200, "account B must not be starved by account A");
    assert_eq!(res.bytes().await.unwrap().len(), doc_size);
    // Once A's stalled reader closes, A's share comes back.
    drop(stalled);
    env.until("account A's share back", async || {
        let res = env.http.get(format!("{api}/v1/documents/{doc_a}/xml")).bearer_auth(&ka).send().await.unwrap();
        res.status().as_u16() == 200 && res.bytes().await.unwrap().len() == doc_size
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn schema_is_shared_and_invalid_json_validation_is_repeatable() {
    use tower::ServiceExt;
    let env = need_db!(
        common::setup_with("rb_extensions", |c| {
            // Large enough for the ~50 KiB JSON request body, smaller than the >64 KiB JSON error list (share = 40 KiB).
            c.cluster.max_body_bytes_in_flight = 80 << 10;
        })
        .await
    );
    let (client, key) = env.client("SchemaCheck", common::ALL).await;
    // Direct check on the router: GET /v1/schemas/document carries Shared, and POST /v1/validate's invalid-JSON
    // early return carries Repeatable.
    let app = fiscenvo_asp::api::router(env.st.clone());
    let req = axum::http::Request::builder()
        .uri("/v1/schemas/document")
        .header("authorization", format!("Bearer {key}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.extensions().get::<fiscenvo_asp::Shared>().is_some(), "/v1/schemas/document must carry Shared");

    let mut bad = json_example("standard-invoice");
    bad["attachments"] = serde_json::json!(vec![serde_json::json!({"id": "x"}); 600]);
    let bad_body = serde_json::to_vec(&bad).unwrap();
    assert!(bad_body.len() < 30 << 10, "request fits easily in 80 KiB budget: {}", bad_body.len());

    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/validate")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(bad_body.clone()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(
        res.extensions().get::<fiscenvo_asp::Repeatable>().is_some(),
        "/v1/validate invalid-JSON return must carry Repeatable"
    );
    let answer_len = http_body_util::BodyExt::collect(res.into_body()).await.unwrap().to_bytes().len();
    assert!(answer_len > fiscenvo_asp::server::ANSWER_PIECE, "error list > 64 KiB: {answer_len}");

    // End-to-end through api_app: when the >64 KiB error list does not fit the answer budget, it sheds with 503
    // rather than falling back to holding a request slot.
    let _reader = takes_nothing(&env, client, &key, 16 << 20).await;
    let res = env
        .http
        .post(format!("{}/v1/validate", env.api))
        .bearer_auth(&key)
        .header("content-type", "application/json")
        .body(bad_body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 503, "oversized repeatable error list sheds under answer-budget pressure");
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
    sqlx::query("UPDATE documents SET envelope_bytes = 1 << 20 WHERE id <> $1")
        .bind(src)
        .execute(&env.st.db)
        .await
        .unwrap();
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
    // One of them, of 8 MB, is the only document of its day: its export has nothing more to read once it is on its way.
    let large = env.st.vault.seal("doc:00000000-0000-0000-0000-000000000001:payload", &vec![b'x'; 8 << 20]);
    let alone =
        "UPDATE documents SET id = '00000000-0000-0000-0000-000000000001', payload = $1, envelope_bytes = 8 << 20,
                        created_at = now() - interval '10 days'
                  WHERE id = (SELECT id FROM documents WHERE id <> $2 LIMIT 1)";
    sqlx::query(alone).bind(large).bind(src).execute(&env.st.db).await.unwrap();
    for (from, to) in [(-1, 1), (-11, -8)] {
        let path = format!("/v1/archive/export?from={}&to={}", day(from), day(to));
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
        // Once both have filled what the client side can buffer, they wait for it (for a second here) holding no
        // connection, nor room that others need for their documents.
        let (mut held, mut waited) = ((usize::MAX, usize::MAX), 0);
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let room = st.cfg.documents_in_hand() - st.room.available_permits();
            held = (pool.size() as usize - pool.num_idle(), room);
            waited = if held == (0, 0) { waited + 1 } else { 0 };
            if waited == 4 {
                break;
            }
        }
        assert_eq!((held, waited), ((0, 0), 4), "connections and bytes held while exports wait for their client");
        // A third export of this account waits for one to end; the account and the others keep working.
        let third = env.http.get(format!("{api}{path}")).bearer_auth(&ka).send().await.unwrap();
        assert_eq!(third.status().as_u16(), 429, "from day {from}");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adversarial_xml_prefix_does_not_inflate_rejection_response() {
    let env = need_db!(common::setup("rb_xml_err_size").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let huge = "p".repeat(512 * 1024);
    let xml = format!("<{huge}:Invoice/>");
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("content-type", "application/xml")
        .body(xml)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 422);
    let body = res.bytes().await.unwrap();
    assert!(body.len() < 4096, "rejection response must stay bounded, got {} bytes", body.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn submission_identifiers_are_bounded_and_idempotent_replays_never_hold_request_permits() {
    let env = need_db!(
        common::setup_with("rb_id_and_replay", |c| {
            c.max_concurrent_requests = 2;
            c.cluster.max_body_bytes_in_flight = 256 * 1024;
        })
        .await
    );
    let ((client, ka), _) = env.seller_and_buyer().await;

    // 1. Oversized CustomizationID and ProfileID must be rejected at validation so document_type stays bounded.
    let base = common::invoice(1);
    let pad = "a".repeat(200 * 1024);
    let big_custom = base.replace("urn:peppol:pint:billing-1@ae-1", &format!("urn:peppol:pint:billing-1@ae-1:{pad}"));
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("content-type", "application/xml")
        .body(big_custom)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 422, "oversized CustomizationID must be rejected");
    let body = res.bytes().await.unwrap();
    assert!(body.len() < 4096, "rejection response must stay bounded, got {} bytes", body.len());

    let big_profile = base.replace("urn:peppol:bis:billing", &format!("urn:peppol:bis:billing:{pad}"));
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("content-type", "application/xml")
        .body(big_profile)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 422, "oversized ProfileID must be rejected");
    let body = res.bytes().await.unwrap();
    assert!(body.len() < 4096, "rejection response must stay bounded, got {} bytes", body.len());

    // 2. Idempotent replays (both accepted 200 and rejected 422) are Repeatable: when a stored view exceeds the
    // answer budget, the listener must shed with 503 rather than falling back to holding a global request permit.
    let accepted_xml = common::invoice(2);
    let (code, doc) = env.submit(&ka, &accepted_xml, Some("replay-accepted-key")).await;
    assert_eq!(code, 202, "{doc}");
    let doc_id = uuid::Uuid::parse_str(doc["id"].as_str().unwrap()).unwrap();
    // Simulate a previously stored oversized field exceeding the 256 KiB answer budget.
    sqlx::query("UPDATE documents SET doctype = $2 WHERE id = $1")
        .bind(doc_id)
        .bind("x".repeat(300 * 1024))
        .execute(&env.st.db)
        .await
        .unwrap();
    let reader = takes_nothing(&env, client, &ka, 16 << 20).await;
    let replay = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("content-type", "application/xml")
        .header("idempotency-key", "replay-accepted-key")
        .body(accepted_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(
        replay.status().as_u16(),
        503,
        "idempotent accepted replay over answer budget must shed as Repeatable instead of taking a global permit"
    );

    let rejected_xml = "<Invoice/>";
    let (code, rdoc) = env.submit(&ka, rejected_xml, Some("replay-rejected-key")).await;
    assert_eq!(code, 422, "{rdoc}");
    let rdoc_id = uuid::Uuid::parse_str(rdoc["id"].as_str().unwrap()).unwrap();
    let huge_errors =
        serde_json::json!([{ "rule": "asp-xml", "severity": "fatal", "message": "e".repeat(300 * 1024) }]);
    let sealed = env.st.vault.seal(&format!("doc:{rdoc_id}:errors"), huge_errors.to_string().as_bytes());
    sqlx::query("UPDATE documents SET errors = $2 WHERE id = $1")
        .bind(rdoc_id)
        .bind(&sealed)
        .execute(&env.st.db)
        .await
        .unwrap();
    drop(reader);
    let _reader = takes_nothing(&env, client, &ka, 16 << 20).await;
    let replay_rej = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("content-type", "application/xml")
        .header("idempotency-key", "replay-rejected-key")
        .body(rejected_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(
        replay_rej.status().as_u16(),
        503,
        "idempotent rejected replay over answer budget must shed as Repeatable instead of taking a global permit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn as4_unauthenticated_error_responses_stay_bounded() {
    let env = need_db!(common::setup("rb_as4_error_bounds").await);

    // 1. 1 MiB '&'-filled Content-Transfer-Encoding header in multipart/related must not amplify into a multi-MiB error.
    let huge = "&".repeat(1024 * 1024);
    let body = format!(
        "--b\r\nContent-Type: application/soap+xml\r\nContent-Transfer-Encoding: {huge}\r\n\r\n<e/>\r\n--b--\r\n"
    );
    let res = env
        .http
        .post(&env.as4)
        .header("content-type", "multipart/related; boundary=\"b\"; type=\"application/soap+xml\"")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let bytes = res.bytes().await.unwrap();
    assert!(bytes.len() < 4096, "AS4 MIME error response must stay a few KiB, got {} bytes", bytes.len());
    assert!(std::str::from_utf8(&bytes).unwrap().contains("EBMS:0007"));

    // 2. Oversized MessageId and unexpected security header element in an unauthenticated SOAP envelope.
    let big_id = "&amp;".repeat(20_000);
    let big_tag = "X".repeat(100_000);
    let soap = format!(
        "<S12:Envelope xmlns:S12=\"{}\" xmlns:eb=\"{}\" xmlns:wsse=\"{}\">\
         <S12:Header>\
         <eb:Messaging><eb:UserMessage><eb:MessageInfo><eb:MessageId>{big_id}</eb:MessageId></eb:MessageInfo></eb:UserMessage></eb:Messaging>\
         <wsse:Security><wsse:{big_tag}/></wsse:Security>\
         </S12:Header><S12:Body/></S12:Envelope>",
        peppol::as4::S12,
        peppol::as4::EB,
        peppol::as4::WSSE,
    );
    let res = env.http.post(&env.as4).header("content-type", peppol::as4::SOAP_CT).body(soap).send().await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let bytes = res.bytes().await.unwrap();
    assert!(bytes.len() < 8192, "AS4 envelope error response must stay a few KiB, got {} bytes", bytes.len());
}
