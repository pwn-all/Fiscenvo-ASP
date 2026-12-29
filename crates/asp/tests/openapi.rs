//! The OpenAPI document (docs/openapi.yaml) against the code: the served JSON is the YAML in one file; every example
//! validates against its schema; the error codes are the code's; every operation documents the answers every
//! operation can get; and real answers of a test server (every operation at least once) and real webhook deliveries
//! match the documented status, media type, headers and schema. That every route has an operation (and the reverse)
//! and that each operation needs the key kind and scope it names: owasp_api_top10.rs, API9 and API5. That generated
//! clients work: scripts/check-client.sh.
//!
//! After editing docs/openapi.yaml or the JSON document's schema: `UPDATE_OPENAPI=1 cargo test -p fiscenvo-asp
//! --test openapi` rewrites the served copy, crates/asp/src/openapi.json.
//!
//! Needs PostgreSQL for the real answers (`DATABASE_URL_TEST`, as tests/e2e.rs); the rest runs without.

mod common;

use std::collections::BTreeSet;
use std::path::Path;

use common::*;
use reqwest::Method as M;
use serde_json::{Value, json};

const BASE: &str = "http://openapi.test/openapi.json";

fn dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn spec() -> Value {
    serde_json::from_str(fiscenvo_asp::api::OPENAPI).unwrap()
}

/// A JSON pointer token.
fn esc(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

/// The document with the JSON document's schema in it: the schema and its `$defs` as the components `JsonDocument`,
/// `JsonDocumentLine`, …. Some client generators read no second file, and openapi-generator mixes up the descriptions
/// of the fields that it finds there.
fn in_one_file(mut doc: Value) -> Value {
    fn component(def: &str) -> String {
        def.split('_').fold("JsonDocument".to_string(), |name, word| name + &word[..1].to_uppercase() + &word[1..])
    }
    fn point(v: &mut Value) {
        match v {
            Value::Object(m) => {
                if let Some(Value::String(r)) = m.get_mut("$ref") {
                    if r == "json-document.schema.json" {
                        *r = "#/components/schemas/JsonDocument".into();
                    } else if let Some((_, def)) = r.split_once("#/$defs/") {
                        *r = format!("#/components/schemas/{}", component(def));
                    }
                }
                m.values_mut().for_each(point);
            }
            Value::Array(a) => a.iter_mut().for_each(point),
            _ => {}
        }
    }
    let mut schema: serde_json::Map<String, Value> = serde_json::from_str(fiscenvo_asp::json_doc::SCHEMA).unwrap();
    let defs = schema["$defs"].take();
    schema.retain(|k, _| !k.starts_with('$'));
    let components = doc["components"]["schemas"].as_object_mut().unwrap();
    components.insert("JsonDocument".into(), schema.into());
    components.extend(defs.as_object().unwrap().iter().map(|(def, s)| (component(def), s.clone())));
    point(&mut doc);
    doc
}

#[test]
fn the_served_json_is_docs_openapi_yaml() {
    let file = dir().join("src/openapi.json");
    let yaml = std::fs::read_to_string(dir().join("../../docs/openapi.yaml")).unwrap();
    let yaml = in_one_file(serde_norway::from_str(&yaml).unwrap());
    let update = std::env::var_os("UPDATE_OPENAPI").is_some();
    if update {
        std::fs::write(&file, serde_json::to_string_pretty(&yaml).unwrap() + "\n").unwrap();
    }
    let served = std::fs::read_to_string(&file).unwrap();
    assert!(
        serde_json::from_str::<Value>(&served).unwrap() == yaml,
        "crates/asp/src/openapi.json is not docs/openapi.yaml: UPDATE_OPENAPI=1 cargo test -p fiscenvo-asp --test openapi"
    );
    assert!(update || served == fiscenvo_asp::api::OPENAPI, "the build serves an older crates/asp/src/openapi.json");
    assert_eq!(yaml["openapi"], "3.1.0");
}

/// YAML 1.1, which many tools still read, takes these words for true or false where they stand alone as a value or key.
#[test]
fn no_word_of_the_yaml_is_a_boolean_to_older_readers() {
    let yaml = std::fs::read_to_string(dir().join("../../docs/openapi.yaml")).unwrap();
    let boolean = |s: &str| ["y", "n", "yes", "no", "on", "off"].contains(&s.trim().to_lowercase().as_str());
    let bare = |line: &&str| {
        let line = line.trim_start_matches([' ', '-', '{', '[']);
        let (key, value) = line.split_once(':').unwrap_or((line, ""));
        // (A key with a space in it is a sentence.)
        boolean(key) || !key.contains(' ') && value.split([',', '[', ']', '{', '}']).any(boolean)
    };
    assert_eq!(yaml.lines().filter(bare).collect::<Vec<_>>(), Vec::<&str>::new(), "quote them");
}

/// JSON Schema validation against the document's schemas, with formats and base64 content checked.
struct Validator {
    compiler: boon::Compiler,
    schemas: boon::Schemas,
}

impl Validator {
    fn new() -> Validator {
        let mut compiler = boon::Compiler::new();
        compiler.set_default_draft(boon::Draft::V2020_12);
        compiler.enable_format_assertions();
        compiler.enable_content_assertions();
        compiler.add_resource(BASE, closed(spec())).unwrap();
        Validator { compiler, schemas: boon::Schemas::new() }
    }

    /// Validates `v` against the schema at `pointer` in the document.
    fn check(&mut self, pointer: &str, v: &Value) -> Result<(), String> {
        let loc = format!("{BASE}#{}", pointer.replace('{', "%7B").replace('}', "%7D"));
        let i = self.compiler.compile(&loc, &mut self.schemas).map_err(|e| format!("{loc}: {e}"))?;
        self.schemas.validate(v, i).map_err(|e| format!("{e:#}"))
    }
}

/// The document with every object schema closed (`additionalProperties: false` where it says nothing): the
/// published schemas let answers gain fields, but here a field the document does not name is a failure.
fn closed(mut v: Value) -> Value {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(m) => {
                if m.get("properties").is_some_and(Value::is_object) && !m.contains_key("additionalProperties") {
                    m.insert("additionalProperties".into(), json!(false));
                }
                m.values_mut().for_each(walk);
            }
            Value::Array(a) => a.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut v);
    v
}

/// Every object in `v` with its JSON pointer.
fn objects<'a>(v: &'a Value, ptr: String, out: &mut Vec<(String, &'a serde_json::Map<String, Value>)>) {
    match v {
        Value::Object(m) => {
            out.push((ptr.clone(), m));
            for (k, x) in m {
                objects(x, format!("{ptr}/{}", esc(k)), out);
            }
        }
        Value::Array(a) => a.iter().enumerate().for_each(|(i, x)| objects(x, format!("{ptr}/{i}"), out)),
        _ => {}
    }
}

#[test]
fn every_example_validates_against_its_schema() {
    let spec = spec();
    let mut v = Validator::new();
    let (mut checked, mut failures) = (0, vec![]);
    let mut all = vec![];
    objects(&spec, String::new(), &mut all);
    // Media types, parameters and headers: a `schema` with an `example` or named `examples`.
    for (ptr, m) in all.iter().filter(|(_, m)| m.contains_key("schema")) {
        let mut values: Vec<(String, &Value)> =
            m.get("example").map(|e| ("example".to_string(), e)).into_iter().collect();
        if let Some(Value::Object(named)) = m.get("examples") {
            values.extend(named.iter().map(|(name, e)| (name.clone(), &e["value"])));
        }
        for (name, value) in values {
            checked += 1;
            if let Err(e) = v.check(&format!("{ptr}/schema"), value) {
                failures.push(format!("{ptr} ({name}): {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    assert!(checked >= 50, "only {checked} examples found");
    // The checks bite: a wrong type, a field the document does not name, a JSON document the schema refuses.
    let mut document =
        spec["paths"]["/v1/documents"]["post"]["responses"]["202"]["content"]["application/json"]["example"].clone();
    assert!(v.check("/components/schemas/Document", &document).is_ok());
    document["extra"] = json!(1);
    assert!(v.check("/components/schemas/Document", &document).is_err());
    assert!(v.check("/components/schemas/Document", &json!({ "id": "not an id" })).is_err());
    let json_body = "/components/requestBodies/Document/content/application~1json/schema";
    assert!(v.check(json_body, &json!({ "kind": "invoice", "unknown": true })).is_err());
    // A delivery that release 2.1 has queued goes out as it is, also after the upgrade.
    let data = json!({ "id": "0d8c5e7a-1b2c-4d3e-8f9a-0b1c2d3e4f5a", "sender": SELLER, "receiver": BUYER });
    let mut event = json!({ "id": "9a0b1c2d-3e4f-4a5b-8c6d-7e8f9a0b1c2d", "type": "document.received",
                            "created_at": "2026-12-16T10:00:04.512345Z", "data": data });
    assert_eq!(v.check("/components/schemas/DocumentReceivedEvent", &event), Ok(()));
    event["data"]["amount_due"] = json!(1050);
    assert!(v.check("/components/schemas/DocumentReceivedEvent", &event).is_err(), "what is there has its type");
    event["type"] = json!("document.updated");
    event["data"] = json!({ "id": "0d8c5e7a-1b2c-4d3e-8f9a-0b1c2d3e4f5a", "event": "sent", "state": "sent",
                            "fta_state": "pending", "status": "accepted", "detail": null });
    assert_eq!(v.check("/components/schemas/DocumentUpdatedEvent", &event), Ok(()));
    event["data"]["failure"] = json!("refused");
    assert!(v.check("/components/schemas/DocumentUpdatedEvent", &event).is_err(), "what is there has its type");
    // Partner schemas accept explicit `null` for optional fields that handlers treat as omitted.
    assert!(v.check("/components/schemas/NewKey", &json!({ "scopes": null, "label": null })).is_ok());
    assert!(v.check("/components/schemas/Rotation", &json!({ "grace_seconds": null })).is_ok());
    for schema in ["NewParticipant", "PartnerParticipant"] {
        let claim = json!({ "identifier": SELLER, "name": "n", "country": null, "specifications": null });
        assert_eq!(v.check(&format!("/components/schemas/{schema}"), &claim), Ok(()));
    }
    // The JSON document examples are the repository's tested ones.
    let examples = &spec["components"]["requestBodies"]["Document"]["content"]["application/json"]["examples"];
    for (example, file) in [("standard_invoice", "standard-invoice.json"), ("bis_billing_3", "bis-billing-3.json")] {
        let tested = std::fs::read_to_string(dir().join("tests/json").join(file)).unwrap();
        let tested: Value = serde_json::from_str(&tested).unwrap();
        assert_eq!(examples[example]["value"], tested, "the example is crates/asp/tests/json/{file}");
    }
}

/// Error codes the API code can answer with: the code after `StatusCode::…` in `ApiError::new`/`Self::new` and
/// the framework's rejections (`StatusCode::… => "code"`), and `"error": "code"` in JSON written by hand.
fn codes_in_code() -> BTreeSet<String> {
    let files = ["api.rs", "error.rs", "auth.rs", "partner.rs", "sandbox.rs", "archive.rs", "pipeline.rs", "limits.rs"];
    let src: String = files.iter().map(|f| std::fs::read_to_string(dir().join("src").join(f)).unwrap()).collect();
    let literal = |s: &str| -> Option<String> {
        let s = s.trim_start().strip_prefix('"')?;
        let code = &s[..s.find('"')?];
        (!code.is_empty() && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')).then(|| code.to_string())
    };
    let mut out = BTreeSet::new();
    for (i, _) in src.match_indices("StatusCode::") {
        let rest = &src[i + 12..];
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit());
        let built = src[i.saturating_sub(40)..i].contains("new(");
        let code = match (rest.trim_start().strip_prefix(','), rest.trim_start().strip_prefix("=>")) {
            (Some(r), _) if built => literal(r),
            (_, Some(r)) => literal(r),
            _ => None,
        };
        out.extend(code);
    }
    for (i, _) in src.match_indices("\"error\": ") {
        out.extend(literal(&src[i + 9..]));
    }
    out
}

#[test]
fn the_error_codes_are_the_codes_of_the_code() {
    let spec = spec();
    let documented: BTreeSet<String> = spec["components"]["schemas"]["ErrorResponse"]["properties"]["error"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_string())
        .collect();
    let code = codes_in_code();
    assert!(code.len() >= 10, "{code:?}");
    assert_eq!(
        code,
        documented,
        "in the code only: {:?}; documented only: {:?}",
        code.difference(&documented).collect::<Vec<_>>(),
        documented.difference(&code).collect::<Vec<_>>()
    );
}

/// The operations: (path, method, operation).
fn operations(spec: &Value) -> Vec<(String, String, Value)> {
    let mut out = vec![];
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap().iter().filter(|(m, _)| *m != "parameters") {
            out.push((path.clone(), method.clone(), op.clone()));
        }
    }
    out
}

/// `#/components/...` resolved.
fn resolve<'a>(spec: &'a Value, v: &'a Value) -> &'a Value {
    match v["$ref"].as_str() {
        Some(r) => spec.pointer(r.trim_start_matches('#')).unwrap_or_else(|| panic!("{r}")),
        None => v,
    }
}

#[test]
fn every_operation_documents_the_answers_any_request_can_get() {
    let spec = spec();
    let ops = operations(&spec);
    assert!(ops.len() >= 40, "{}", ops.len());
    let mut ids = BTreeSet::new();
    for (path, method, op) in &ops {
        let at = format!("{method} {path}");
        assert!(ids.insert(op["operationId"].as_str().unwrap().to_string()), "{at}: operationId used twice");
        assert!(op["tags"].as_array().is_some_and(|t| !t.is_empty()) && op["summary"].is_string(), "{at}");
        let responses = op["responses"].as_object().unwrap();
        for (status, r) in responses {
            let r = resolve(&spec, r);
            for h in ["X-Request-Id", "traceparent"] {
                assert!(r["headers"].get(h).is_some(), "{at} {status}: no {h} header");
            }
            if ["503", "408"].contains(&status.as_str()) {
                assert!(r["headers"].get("Retry-After").is_some(), "{at} {status}: no Retry-After");
            }
        }
        let has = |s: &str| responses.contains_key(s);
        let security = op["security"].as_array().unwrap();
        let mut want: Vec<&str> = vec![];
        if path != "/healthz" {
            want.extend(["408", "503"]);
        }
        if !security.is_empty() {
            want.extend(["401", "429", "500"]);
        }
        if security.iter().any(|s| s.as_object().unwrap().values().any(|v| !v.as_array().unwrap().is_empty())) {
            want.push("403");
        }
        if op.get("requestBody").is_some() {
            want.push("413");
        }
        if path.contains('{') {
            want.push("404");
        }
        let missing: Vec<_> = want.iter().filter(|s| !has(s)).collect();
        assert!(missing.is_empty(), "{at}: {missing:?} not documented");
        // Scopes are of the key kind they are named for.
        for req in security {
            for (kind, scopes) in req.as_object().unwrap() {
                let known: &[&str] = match kind.as_str() {
                    "partnerKey" => &fiscenvo_asp::partner::PARTNER_SCOPES,
                    "clientKey" | "sandboxKey" => &fiscenvo_asp::auth::SCOPES,
                    other => panic!("{at}: unknown security scheme {other}"),
                };
                for s in scopes.as_array().unwrap() {
                    assert!(known.contains(&s.as_str().unwrap()), "{at}: {s} is not a {kind} scope");
                }
            }
        }
    }
    // The documented scope lists are the code's.
    let names = |s: &str| -> Vec<String> {
        spec["components"]["schemas"][s]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().into())
            .collect()
    };
    assert_eq!(names("ClientScope"), fiscenvo_asp::auth::SCOPES);
    assert_eq!(names("PartnerScope"), fiscenvo_asp::partner::PARTNER_SCOPES);
}

/// Client generators write a file per tag: of a tag that calls and events share, only the events would be left.
#[test]
fn the_events_have_tags_of_their_own() {
    let spec = spec();
    let tags = |section: &str| -> BTreeSet<&str> {
        let items = spec[section].as_object().unwrap().values().flat_map(|item| item.as_object().unwrap().values());
        items.flat_map(|op| op["tags"].as_array().into_iter().flatten()).map(|t| t.as_str().unwrap()).collect()
    };
    let (calls, events) = (tags("paths"), tags("webhooks"));
    assert!(calls.is_disjoint(&events), "both of calls and of events: {:?}", &calls & &events);
    let described: BTreeSet<&str> =
        spec["tags"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(described, &calls | &events, "every tag is described, and used");
}

/// A request body.
enum Body {
    None,
    Json(Value),
    Raw(&'static str, String),
    /// UBL with an `Idempotency-Key`.
    Keyed(&'static str, String),
}

/// Real answers checked against the document; the operations seen.
struct Answers {
    spec: Value,
    v: Validator,
    seen: BTreeSet<String>,
}

impl Answers {
    fn new() -> Answers {
        Answers { spec: spec(), v: Validator::new(), seen: BTreeSet::new() }
    }

    /// The operation of a concrete path: (path template, method's operation).
    fn operation(&self, method: &str, path: &str) -> (String, Value) {
        let path = path.split('?').next().unwrap();
        let want: Vec<&str> = path.split('/').collect();
        for (template, item) in self.spec["paths"].as_object().unwrap() {
            let have: Vec<&str> = template.split('/').collect();
            let fits = have.len() == want.len()
                && have.iter().zip(&want).all(|(h, w)| h == w || h.starts_with('{') && h.ends_with('}'));
            if fits && let Some(op) = item.get(method.to_lowercase()) {
                return (template.clone(), op.clone());
            }
        }
        panic!("{method} {path}: no operation in the document");
    }

    /// Sends a request and checks its answer against the operation's documented one: the status is documented,
    /// the trace headers are there, the media type is documented and the body validates against its schema.
    async fn call(&mut self, env: &Env, method: M, path: &str, key: Option<&str>, body: Body) -> (u16, Value) {
        let mut req = env.http.request(method.clone(), format!("{}{path}", env.api));
        if let Some(k) = key {
            req = req.bearer_auth(k);
        }
        req = match body {
            Body::None => req,
            Body::Json(v) => req.json(&v),
            Body::Raw(ct, b) => req.header("Content-Type", ct).body(b),
            Body::Keyed(k, b) => req.header("Content-Type", "application/xml").header("Idempotency-Key", k).body(b),
        };
        let res = req.send().await.unwrap();
        let (status, headers) = (res.status().as_u16(), res.headers().clone());
        let bytes = res.bytes().await.unwrap();
        let text = String::from_utf8_lossy(&bytes).to_string();
        let at = format!("{method} {path} → {status}");
        let (template, op) = self.operation(method.as_str(), path);
        self.seen.insert(op["operationId"].as_str().unwrap().to_string());
        let mut ptr = format!("/paths/{}/{}/responses/{status}", esc(&template), method.as_str().to_lowercase());
        let answer = self.spec.pointer(&ptr).unwrap_or_else(|| panic!("{at}: status not documented: {text}"));
        if let Some(r) = answer["$ref"].as_str() {
            ptr = r.trim_start_matches('#').to_string();
        }
        for (h, schema) in [("x-request-id", "X-Request-Id"), ("traceparent", "traceparent")] {
            let value = headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or_else(|| panic!("{at}: no {h}"));
            self.v.check(&format!("/components/headers/{schema}/schema"), &json!(value)).unwrap();
        }
        let content = self.spec.pointer(&format!("{ptr}/content")).cloned();
        if bytes.is_empty() {
            assert!(content.is_none(), "{at}: a body is documented, none came");
            return (status, Value::Null);
        }
        let ct = headers["content-type"].to_str().unwrap().split(';').next().unwrap().trim().to_string();
        assert!(content.as_ref().is_some_and(|c| c.get(&ct).is_some()), "{at}: {ct} not documented: {text}");
        let schema = format!("{ptr}/content/{}/schema", esc(&ct));
        let body = if ct == "application/x-ndjson" {
            let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            for line in &lines {
                self.v.check(&schema, line).unwrap_or_else(|e| panic!("{at}: {e}\n{line}"));
            }
            return (status, Value::Array(lines));
        } else if ct.ends_with("json") {
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{at}: {e}: {text}"))
        } else {
            Value::String(text)
        };
        self.v.check(&schema, &body).unwrap_or_else(|e| panic!("{at}: {e}\n{body}"));
        (status, body)
    }
}

/// The fixture invoice from `sender` to `receiver` (10-digit TINs), with a fresh UUID and number.
fn invoice_between(n: u32, sender: &str, receiver: &str) -> String {
    invoice(n)
        .replace(">1001234567<", ">SENDER<")
        .replace(">1007654321<", &format!(">{receiver}<"))
        .replace(">SENDER<", &format!(">{sender}<"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_answers_and_webhooks_match_the_document() {
    let env = need_db!(setup("openapi_answers").await);
    let mut a = Answers::new();
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let hook = json!({ "url": env.hook_url });
    let xml = |s: String| Body::Raw("application/xml", s);

    // Public, and the account.
    a.call(&env, M::GET, "/healthz", None, Body::None).await;
    let res = env.http.get(format!("{}/v1/openapi.json", env.api)).send().await.unwrap();
    assert_eq!(res.headers()["cache-control"], "public, max-age=3600");
    assert_eq!(res.text().await.unwrap(), fiscenvo_asp::api::OPENAPI);
    // The public documents take no input: a query, a bad key or a body change nothing, other methods are refused.
    let odd = format!("{}/v1/openapi.json?path=../../etc/passwd&q=%27%20OR%201=1--", env.api);
    let res = env.http.get(&odd).header("Authorization", "Bearer fasp_x").body("{}").send().await.unwrap();
    assert_eq!((res.status().as_u16(), res.text().await.unwrap()), (200, fiscenvo_asp::api::OPENAPI.to_string()));
    let res = env.http.post(format!("{}/v1/json-document.schema.json", env.api)).body("{}").send().await.unwrap();
    assert_eq!(res.status(), 405);
    a.call(&env, M::GET, "/v1/openapi.json", None, Body::None).await;
    let (_, schema) = a.call(&env, M::GET, "/v1/json-document.schema.json", None, Body::None).await;
    assert_eq!(schema, serde_json::from_str::<Value>(fiscenvo_asp::json_doc::SCHEMA).unwrap());
    assert_eq!(a.call(&env, M::GET, "/v1/me", Some(&ka), Body::None).await.0, 200);
    assert_eq!(a.call(&env, M::GET, "/v1/me", None, Body::None).await.0, 401);
    assert_eq!(a.call(&env, M::GET, "/v1/schemas/document", Some(&ka), Body::None).await.0, 200);

    // Participants.
    let claim = json!({ "identifier": "0235:1005555555", "name": "Falcon Trading Branch" });
    let (code, p) = a.call(&env, M::POST, "/v1/participants", Some(&ka), Body::Json(claim.clone())).await;
    assert_eq!(code, 201);
    assert_eq!(a.call(&env, M::POST, "/v1/participants", Some(&ka), Body::Json(claim.clone())).await.0, 409);
    assert_eq!(a.call(&env, M::POST, "/v1/participants", Some(&ka), Body::Json(json!({}))).await.0, 422);
    assert_eq!(a.call(&env, M::POST, "/v1/participants", Some(&ka), Body::Raw("text/plain", "x".into())).await.0, 415);
    let big = Body::Json(json!({ "identifier": "0235:1005555555", "name": "x".repeat(70_000) }));
    assert_eq!(a.call(&env, M::POST, "/v1/participants", Some(&ka), big).await.0, 413);
    assert_eq!(a.call(&env, M::GET, "/v1/participants", Some(&ka), Body::None).await.0, 200);
    let one = format!("/v1/participants/{}", p["id"].as_str().unwrap());
    assert_eq!(a.call(&env, M::GET, &one, Some(&ka), Body::None).await.0, 200);
    assert_eq!(a.call(&env, M::GET, "/v1/participants/not-an-id", Some(&ka), Body::None).await.0, 404);
    // Its end user's record: as in the document's example, sent with the claim, completed, and read back.
    let example = a.spec["components"]["requestBodies"]["EndUser"]["content"]["application/json"]["example"].clone();
    let record = format!("{one}/end-user");
    let (code, p) = a.call(&env, M::PATCH, &record, Some(&ka), Body::Json(example.clone())).await;
    assert_eq!((code, &p["end_user_status"]["missing"]), (200, &json!([])), "the example is complete: {p}");
    let wrong = Body::Json(json!({ "address": { "country": "Emirates" } }));
    assert_eq!(a.call(&env, M::PATCH, &record, Some(&ka), wrong).await.0, 400);
    let unknown = Body::Json(json!({ "checked_at": "2026-12-27" }));
    assert_eq!(a.call(&env, M::PATCH, &record, Some(&ka), unknown).await.0, 422);
    let (code, u) = a.call(&env, M::GET, &record, Some(&ka), Body::None).await;
    assert_eq!((code, &u["record"], u["history"].as_array().map(Vec::len)), (200, &example, Some(1)), "{u}");
    assert_eq!(a.call(&env, M::DELETE, &one, Some(&ka), Body::None).await.0, 204);
    let mut claim = claim;
    claim["end_user"] = example;
    assert_eq!(a.call(&env, M::POST, "/v1/participants", Some(&ka), Body::Json(claim)).await.0, 201);

    // Webhooks for both companies; a test delivery.
    for k in [&ka, &kb] {
        assert_eq!(a.call(&env, M::PUT, "/v1/webhook", Some(k), Body::Json(hook.clone())).await.0, 200);
    }
    let (code, t) = a.call(&env, M::POST, "/v1/webhook/test", Some(&ka), Body::None).await;
    assert_eq!((code, &t["delivered"]), (200, &json!(true)), "{t}");

    // Submissions: accepted, repeated, refused by PINT AE, refused as JSON; checks without submitting.
    let keyed = |b: String| Body::Keyed("openapi-1", b);
    let first = invoice(1);
    let (code, d) = a.call(&env, M::POST, "/v1/documents", Some(&ka), keyed(first.clone())).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    assert_eq!(a.call(&env, M::POST, "/v1/documents", Some(&ka), keyed(first)).await.0, 200);
    assert_eq!(a.call(&env, M::POST, "/v1/documents", Some(&ka), keyed(invoice(2))).await.0, 409);
    let bad = invoice(4).replace(
        "<cbc:TaxInclusiveAmount currencyID=\"AED\">1050.00",
        "<cbc:TaxInclusiveAmount currencyID=\"AED\">1051.00",
    );
    let (code, v) = a.call(&env, M::POST, "/v1/documents", Some(&ka), xml(bad)).await;
    assert_eq!((code, v["status"].as_str()), (422, Some("rejected")), "{v}");
    let mut json_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(dir().join("tests/json/standard-invoice.json")).unwrap())
            .unwrap();
    json_doc["totals"]["amount_due"] = json!("1050.01");
    let (code, v) = a.call(&env, M::POST, "/v1/documents", Some(&ka), Body::Json(json_doc.clone())).await;
    assert_eq!((code, v["error"].as_str()), (422, Some("invalid_document")), "{v}");
    let (code, v) = a.call(&env, M::POST, "/v1/validate", Some(&ka), Body::Json(json_doc.clone())).await;
    assert_eq!((code, &v["valid"]), (200, &json!(false)));
    json_doc["totals"]["amount_due"] = json!("1050.00");
    let (code, v) = a.call(&env, M::POST, "/v1/validate", Some(&ka), Body::Json(json_doc)).await;
    assert_eq!((code, &v["valid"], v["ubl"].is_string()), (200, &json!(true), true), "{v}");
    let on = format!("/v1/validate?on={}", time::OffsetDateTime::now_utc().date() + time::Duration::days(60));
    let (code, v) = a.call(&env, M::POST, &on, Some(&ka), xml(invoice(5))).await;
    assert_eq!((code, &v["valid"]), (200, &json!(true)), "{v}");
    assert_eq!(a.call(&env, M::POST, "/v1/validate?on=soon", Some(&ka), xml(invoice(5))).await.0, 400);
    let legacy = xml(fixture("credit-note-legacy-only-1.0.4.xml"));
    let (code, v) = a.call(&env, M::POST, "/v1/validate", Some(&ka), legacy).await;
    assert_eq!((code, v["warnings"][0]["mandatory_from"].is_string()), (200, true), "{v}");
    assert_eq!(a.call(&env, M::POST, "/v1/documents", Some(&ka), Body::Raw("text/plain", "x".into())).await.0, 415);
    let read_only = env.key(env.client("Read Only", &["documents:read"]).await.0, &["documents:read"]).await;
    assert_eq!(a.call(&env, M::POST, "/v1/documents", Some(&read_only), xml(invoice(6))).await.0, 403);
    assert_eq!(a.call(&env, M::GET, "/v1/documents?limit=many", Some(&ka), Body::None).await.0, 400);

    // Delivery: the buyer receives and acknowledges; the document is delivered and the FTA accepts it.
    let state = async |k: &str, id: &str| {
        let d = env.doc(k, id).await;
        (d["state"].as_str().unwrap_or("").to_string(), d["fta_state"].as_str().unwrap_or("").to_string())
    };
    env.until("sent", async || state(&ka, &id).await.0 == "sent").await;
    let inbox = "/v1/documents?direction=inbound&acknowledged=false&kind=invoice&issued_from=2026-01-01";
    env.until("received", async || env.get(&kb, inbox).await.1["items"].as_array().is_some_and(|i| !i.is_empty()))
        .await;
    let (code, inbound) = a.call(&env, M::GET, inbox, Some(&kb), Body::None).await;
    assert_eq!(code, 200);
    let received = inbound["items"][0]["id"].as_str().unwrap().to_string();
    let ack = format!("/v1/documents/{received}/acknowledge");
    assert_eq!(a.call(&env, M::POST, &ack, Some(&kb), Body::None).await.0, 200);
    assert_eq!(a.call(&env, M::POST, &format!("/v1/documents/{id}/acknowledge"), Some(&ka), Body::None).await.0, 404);
    env.until("delivered and accepted", async || state(&ka, &id).await == ("delivered".into(), "accepted".into()))
        .await;
    let (code, d) = a.call(&env, M::GET, &format!("/v1/documents/{id}"), Some(&ka), Body::None).await;
    assert_eq!((code, d["events"].as_array().map(Vec::len).unwrap_or(0) >= 4), (200, true), "{d}");
    for part in ["xml", "tdd", "evidence"] {
        assert_eq!(a.call(&env, M::GET, &format!("/v1/documents/{id}/{part}"), Some(&ka), Body::None).await.0, 200);
    }
    let cancel = Body::Json(json!({"reason": "Wrong buyer"}));
    assert_eq!(a.call(&env, M::POST, &format!("/v1/documents/{id}/cancel"), Some(&ka), cancel).await.0, 409);
    let range = "from=2026-01-01&to=2026-12-31";
    let today = time::OffsetDateTime::now_utc().date();
    let around = format!("from={}&to={}", today - time::Duration::days(1), today + time::Duration::days(1));
    assert_eq!(a.call(&env, M::GET, &format!("/v1/usage?{around}&period=day"), Some(&ka), Body::None).await.0, 200);
    let (code, lines) = a.call(&env, M::GET, &format!("/v1/archive/export?{around}"), Some(&ka), Body::None).await;
    assert_eq!((code, lines.as_array().map(Vec::len).unwrap_or(0) >= 2), (200, true), "{lines}");
    assert_eq!(a.call(&env, M::GET, &format!("/v1/usage?{range}&period=year"), Some(&ka), Body::None).await.0, 400);

    // Lookups and the delivery history.
    let (code, l) = a.call(&env, M::GET, &format!("/v1/lookup?participant={BUYER}"), Some(&ka), Body::None).await;
    assert_eq!((code, &l["reachable"]), (200, &json!(true)), "{l}");
    a.call(&env, M::GET, "/v1/lookup?participant=0235:1999999998&document=credit_note", Some(&ka), Body::None).await;
    let (code, h) = a.call(&env, M::GET, "/v1/webhook/deliveries?limit=200", Some(&ka), Body::None).await;
    assert_eq!((code, h["items"].as_array().map(Vec::len).unwrap_or(0) >= 2), (200, true), "{h}");

    // The partner API: clients, keys, participants with the operator's decisions, usage.
    let (_, pk) = env.partner("Desert ERP", true).await;
    assert_eq!(a.call(&env, M::GET, "/v1/partner/me", Some(&pk), Body::None).await.0, 200);
    assert_eq!(a.call(&env, M::GET, "/v1/partner/me", Some(&ka), Body::None).await.0, 401);
    assert_eq!(a.call(&env, M::PUT, "/v1/partner/webhook", Some(&pk), Body::Json(hook.clone())).await.0, 200);
    let new = |name: &str, sandbox: bool| Body::Json(json!({ "name": name, "sandbox": sandbox }));
    let (code, sc) = a.call(&env, M::POST, "/v1/partner/clients", Some(&pk), new("Oasis (sandbox)", true)).await;
    assert_eq!(code, 201);
    let (code, pc) = a.call(&env, M::POST, "/v1/partner/clients", Some(&pk), new("Oasis Retail LLC", false)).await;
    assert_eq!(code, 201);
    let (sc, pc) = (sc["id"].as_str().unwrap().to_string(), pc["id"].as_str().unwrap().to_string());
    let client = format!("/v1/partner/clients/{sc}");
    assert_eq!(a.call(&env, M::GET, "/v1/partner/clients?sandbox=true&limit=10", Some(&pk), Body::None).await.0, 200);
    assert_eq!(a.call(&env, M::GET, &client, Some(&pk), Body::None).await.0, 200);
    let rename = Body::Json(json!({ "name": "Oasis Retail (sandbox)" }));
    assert_eq!(a.call(&env, M::PATCH, &client, Some(&pk), rename).await.0, 200);
    let widen = Body::Json(json!({ "name": "Oasis", "sandbox": false }));
    assert_eq!(a.call(&env, M::PATCH, &client, Some(&pk), widen).await.0, 422);
    let keys = format!("{client}/keys");
    let (code, sk) = a.call(&env, M::POST, &keys, Some(&pk), Body::Json(json!({ "scopes": ALL }))).await;
    assert_eq!(code, 201);
    let sk = sk["key"].as_str().unwrap().to_string();
    let reporting = Body::Json(json!({ "scopes": ["documents:read"], "label": "reporting" }));
    let (_, k2) = a.call(&env, M::POST, &keys, Some(&pk), reporting).await;
    let rotate = format!("{keys}/{}/rotate", k2["id"].as_str().unwrap());
    let (code, k3) = a.call(&env, M::POST, &rotate, Some(&pk), Body::Json(json!({ "grace_seconds": 60 }))).await;
    assert_eq!(code, 201);
    assert_eq!(a.call(&env, M::POST, &rotate, Some(&pk), Body::Raw("application/json", "{".into())).await.0, 400);
    let revoke = format!("{keys}/{}", k3["id"].as_str().unwrap());
    assert_eq!(a.call(&env, M::DELETE, &revoke, Some(&pk), Body::None).await.0, 204);
    assert_eq!(a.call(&env, M::GET, &keys, Some(&pk), Body::None).await.0, 200);
    for action in ["suspend", "reactivate"] {
        assert_eq!(a.call(&env, M::POST, &format!("{client}/{action}"), Some(&pk), Body::None).await.0, 200);
    }
    let production = format!("/v1/partner/clients/{pc}/participants");
    let submitted = |tin: &str| {
        Body::Json(json!({ "identifier": format!("0235:{tin}"), "name": "Oasis Retail LLC",
                           "evidence": { "trade_licence": "CN-998877" } }))
    };
    let (code, verified) = a.call(&env, M::POST, &production, Some(&pk), submitted("1004444444")).await;
    assert_eq!((code, verified["status"].as_str()), (201, Some("unverified")));
    let (_, refused) = a.call(&env, M::POST, &production, Some(&pk), submitted("1003333333")).await;
    let record = format!("{production}/{}/end-user", verified["id"].as_str().unwrap());
    let completed = Body::Json(json!({ "legal_name": "Oasis Retail LLC", "agreement_date": "2026-12-01" }));
    let (code, p) = a.call(&env, M::PATCH, &record, Some(&pk), completed).await;
    assert_eq!((code, p["end_user_status"]["missing"].as_array().map(Vec::len)), (200, Some(7)), "{p}");
    let verify = uuid::Uuid::parse_str(verified["id"].as_str().unwrap()).unwrap();
    fiscenvo_asp::cli::verify_participant(&env.st, verify, &Default::default()).await.unwrap();
    op(&env, "participant-reject", &[refused["id"].as_str().unwrap(), "not", "the", "owner"]).await;
    assert_eq!(a.call(&env, M::GET, &production, Some(&pk), Body::None).await.0, 200);
    let remove = format!("{production}/{verify}");
    for code in [202, 404] {
        assert_eq!(a.call(&env, M::DELETE, &remove, Some(&pk), Body::None).await.0, code);
    }
    let usage = format!("/v1/partner/clients/{pc}/usage?{range}&period=week");
    assert_eq!(a.call(&env, M::GET, &usage, Some(&pk), Body::None).await.0, 200);
    assert_eq!(a.call(&env, M::GET, &format!("/v1/partner/usage?{range}"), Some(&pk), Body::None).await.0, 200);
    assert_eq!(a.call(&env, M::GET, "/v1/partner/clients/not-an-id", Some(&pk), Body::None).await.0, 404);

    // The sandbox: a simulated inbound document and lookup.
    let sandbox_claim = Body::Json(json!({ "identifier": SELLER, "name": "Falcon Trading (sandbox)" }));
    let (code, sp) = a.call(&env, M::POST, "/v1/participants", Some(&sk), sandbox_claim).await;
    assert_eq!((code, sp["status"].as_str()), (201, Some("registered")));
    let inbound_xml = invoice_between(7, "1007654321", "1001234567");
    assert_eq!(a.call(&env, M::POST, "/v1/sandbox/inbound", Some(&sk), xml(inbound_xml.clone())).await.0, 202);
    assert_eq!(a.call(&env, M::POST, "/v1/sandbox/inbound", Some(&ka), xml(inbound_xml)).await.0, 403);
    let (code, l) = a.call(&env, M::GET, &format!("/v1/lookup?participant={BUYER}"), Some(&sk), Body::None).await;
    assert_eq!((code, &l["sandbox"]), (200, &json!(true)));
    // A document that is delayed says so, and so does an event.
    assert_eq!(a.call(&env, M::PUT, "/v1/webhook", Some(&sk), Body::Json(hook.clone())).await.0, 200);
    let late = invoice_between(8, "1001234567", "1999999904");
    let (code, d) = a.call(&env, M::POST, "/v1/documents", Some(&sk), xml(late)).await;
    assert_eq!(code, 202, "{d}");
    let late = format!("/v1/documents/{}", d["id"].as_str().unwrap());
    for _ in 0..400 {
        fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
        if env.get(&sk, &late).await.1["delay"].is_object() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (code, d) = a.call(&env, M::GET, &late, Some(&sk), Body::None).await;
    assert_eq!((code, d["delay"]["next_attempt_at"].is_string()), (200, true), "{d}");
    // One that has failed says why, its event too, and is sent again.
    let refused = invoice_between(9, "1001234567", "1999999905");
    let (code, d) = a.call(&env, M::POST, "/v1/documents", Some(&sk), xml(refused)).await;
    assert_eq!((code, &d["failure"]), (202, &json!(null)), "{d}");
    let refused = format!("/v1/documents/{}", d["id"].as_str().unwrap());
    env.until("refused", async || env.get(&sk, &refused).await.1["state"] == "failed").await;
    let (code, d) = a.call(&env, M::GET, &refused, Some(&sk), Body::None).await;
    assert_eq!((code, &d["failure"]["repair"]), (200, &json!("retry")), "{d}");
    assert_eq!(a.call(&env, M::GET, "/v1/documents?state=failed", Some(&sk), Body::None).await.0, 200);
    let retry = format!("{refused}/retry");
    let (code, d) = a.call(&env, M::POST, &retry, Some(&sk), Body::None).await;
    assert_eq!((code, &d["state"], &d["failure"]), (202, &json!("validated"), &json!(null)), "{d}");
    assert_eq!(a.call(&env, M::POST, &retry, Some(&sk), Body::None).await.0, 409);

    // Every webhook delivered, then removed; a registered participant deregistered.
    env.until("webhooks delivered", async || {
        env.count("SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL AND attempts = 0").await == 0
    })
    .await;
    assert_eq!(a.call(&env, M::DELETE, "/v1/webhook", Some(&kb), Body::None).await.0, 204);
    assert_eq!(a.call(&env, M::DELETE, "/v1/partner/webhook", Some(&pk), Body::None).await.0, 204);
    let (_, ps) = env.get(&ka, "/v1/participants").await;
    let registered = ps["items"].as_array().unwrap().iter().find(|p| p["status"] == "registered").unwrap();
    let deregister = format!("/v1/participants/{}", registered["id"].as_str().unwrap());
    assert_eq!(a.call(&env, M::DELETE, &deregister, Some(&ka), Body::None).await.0, 202);

    // Every operation answered at least once.
    let all: BTreeSet<String> =
        operations(&a.spec).iter().map(|(_, _, op)| op["operationId"].as_str().unwrap().to_string()).collect();
    let missed: Vec<_> = all.difference(&a.seen).collect();
    assert!(missed.is_empty(), "operations without a checked answer: {missed:?}");

    // Every delivery: its signature header and its body as the document's `webhooks` describe them.
    let deliveries = env.hooks.lock().unwrap().clone();
    let mut types = BTreeSet::new();
    let event = |body: &[u8]| serde_json::from_slice::<Value>(body).unwrap()["data"]["event"].clone();
    assert!(deliveries.iter().any(|(_, body)| event(body) == "delayed"), "the event of the delayed document");
    assert!(deliveries.iter().any(|(_, body)| event(body) == "failed"), "the event of the one that has failed");
    for (signature, body) in &deliveries {
        let body: Value = serde_json::from_slice(body).unwrap();
        let kind = body["type"].as_str().unwrap().to_string();
        a.v.check("/components/parameters/X-ASP-Signature/schema", &json!(signature)).unwrap();
        let request = a.spec.pointer(&format!("/webhooks/{}/post/requestBody", esc(&kind)));
        let request = request.unwrap_or_else(|| panic!("{kind}: not in the document's webhooks"));
        let ptr = match request["$ref"].as_str() {
            Some(r) => r.trim_start_matches('#').to_string(),
            None => format!("/webhooks/{}/post/requestBody", esc(&kind)),
        };
        a.v.check(&format!("{ptr}/content/application~1json/schema"), &body)
            .unwrap_or_else(|e| panic!("{kind}: {e}\n{body}"));
        types.insert(kind);
    }
    for kind in [
        "document.updated",
        "document.received",
        "webhook.test",
        "key.created",
        "key.revoked",
        "client.suspended",
        "client.reactivated",
        "participant.verified",
        "participant.rejected",
    ] {
        assert!(types.contains(kind), "no {kind} delivery seen: {types:?}");
    }
}

/// A raw HTTP/1.1 request with a chunked body (no Content-Length): the status, the Content-Type and the body.
async fn chunked(env: &Env, path: &str, key: &str, ct: &str, size: usize) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = tokio::net::TcpStream::connect(env.api.trim_start_matches("http://")).await.unwrap();
    let (mut rd, mut wr) = s.into_split();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: {ct}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    );
    let writer = tokio::spawn(async move {
        wr.write_all(head.as_bytes()).await?;
        let chunk = [b'<'; 64 * 1024];
        for _ in 0..size / chunk.len() + 1 {
            wr.write_all(format!("{:x}\r\n", chunk.len()).as_bytes()).await?;
            wr.write_all(&chunk).await?;
            wr.write_all(b"\r\n").await?;
        }
        // (Its end stays open: who hangs up before the answer gets none.)
        wr.write_all(b"0\r\n\r\n").await.map(|()| wr)
    });
    let mut out = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(30), rd.read_to_end(&mut out)).await;
    writer.abort();
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let ct = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-type:").map(|v| v.trim().to_string()))
        .unwrap_or_default();
    (status, ct, body.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_over_its_limit_without_a_length_gets_the_documented_json_error() {
    let env = need_db!(setup("openapi_chunked").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    for path in ["/v1/documents", "/v1/validate"] {
        let (status, ct, body) = chunked(&env, path, &ka, "application/xml", env.st.cfg.max_document_bytes + 1).await;
        assert_eq!(status, 413, "{path}: {body}");
        assert!(ct.starts_with("application/json") && body.contains("payload_too_large"), "{path}: {ct} {body}");
    }
}
