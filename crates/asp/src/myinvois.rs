//! MyInvois, the invoice platform of Malaysia's tax authority (IRBM). An invoice counts only once IRBM has validated it,
//! and PINT MY (BIS 1.5.3) has the sender's service provider see to that before the Peppol delivery: a `clear` job submits
//! the document as the intermediary of its taxpayer, waits for the validation, writes the reference into the document
//! and only then queues the `send` job.
//!
//! One document is one submission. A lost answer never makes a second one: the signed bytes are stored before they are
//! sent, and a repeat first looks for the document at MyInvois.
//!
//! shortcut: no request budget of our own, MyInvois's 429 and Retry-After pace us; a limiter shared by the workers when
//! one client id submits more than its 100 documents a minute for long.

pub mod document;

use std::sync::Arc;
use std::time::Duration;

use peppol::cert::Credentials;
use reqwest::Method;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::blob::{unless_large, whole};
use crate::cache::Entry;
use crate::failure::{self, Failure};
use crate::jobs::{Job, Outcome, db, fence, fence_done};
use crate::pipeline::{self, Conn, transition_in};
use crate::ubl::{Violation, fatal};
use crate::{AppState, now_secs};

/// The operator's connection: an ERP client id of the MyInvois portal, and the certificate that signs for every client.
#[derive(Clone)]
pub struct Connection {
    /// Base URL of the API.
    pub api: String,
    /// Base URL of the portal, where a validated document can be looked at.
    pub portal: String,
    pub client_id: String,
    /// Only in the services that run jobs.
    pub client_secret: String,
    pub signer: Option<Arc<Credentials>>,
}

/// The value of `tax_id` for a participant whose documents need no clearance here.
pub const EXEMPT: &str = "exempt";

/// `TIN` or `TIN:registration number`, as the `onbehalfof` header takes it, or `exempt`.
pub fn valid_tax_id(v: &str) -> bool {
    let part = |s: &str, max| (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric());
    match v.split_once(':') {
        Some((tin, rob)) => part(tin, 14) && part(rob, 20),
        None => v == EXEMPT || part(v, 14),
    }
}

/// Why a call has no answer to act on.
#[derive(Debug, Clone, thiserror::Error)]
enum Trouble {
    #[error("{0}")]
    Retry(String),
    /// The same, and nothing has arrived there: no connection, or no access token.
    #[error("{0}")]
    Unsent(String),
    #[error("{0}")]
    Fail(String),
    #[error("MyInvois asks to wait {0:?}")]
    Wait(Duration),
    #[error("lease lost")]
    LeaseLost,
}

impl From<Trouble> for Outcome {
    fn from(t: Trouble) -> Outcome {
        match t {
            Trouble::Retry(m) | Trouble::Unsent(m) => Outcome::Retry(m),
            Trouble::Fail(m) => Outcome::Fail(m),
            Trouble::Wait(d) => Outcome::Defer(d),
            Trouble::LeaseLost => Outcome::LeaseLost,
        }
    }
}

impl From<crate::crypto::VaultError> for Trouble {
    fn from(e: crate::crypto::VaultError) -> Trouble {
        match e {
            crate::crypto::VaultError::UnknownKey => Trouble::Retry(e.to_string()),
            crate::crypto::VaultError::Damaged => Trouble::Fail(e.to_string()),
        }
    }
}

impl From<sqlx::Error> for Trouble {
    fn from(e: sqlx::Error) -> Trouble {
        match db(e) {
            Outcome::LeaseLost => Trouble::LeaseLost,
            _ => Trouble::Retry("database unavailable".into()),
        }
    }
}

struct Answer {
    status: u16,
    retry_after: Option<Duration>,
    body: Value,
}

impl Answer {
    /// Any other answer than those the caller knows. With the SDK's error object MyInvois refuses the request as it is,
    /// and what it said is for the operator. Without one a gateway or a firewall answered in its place: asked again.
    fn refused(&self, what: &str) -> Trouble {
        let error = &self.body["error"];
        if !["errorCode", "code"].iter().any(|k| error[*k].is_string()) {
            return Trouble::Retry(format!("{what}: {} without an answer of MyInvois's own", self.status));
        }
        let said = errors(&self.body).into_iter().map(|v| format!("[{}] {}", v.rule, v.message)).collect::<Vec<_>>();
        Trouble::Fail(format!("MyInvois refused {what} ({}): {}", self.status, said.join("; ")))
    }
}

/// The findings in an error answer: the detailed ones when there are any. The API and its gateway answer in two forms.
fn errors(body: &Value) -> Vec<Violation> {
    fn walk(e: &Value, out: &mut Vec<Violation>) {
        let inner = ["innerError", "details"].iter().find_map(|k| e[*k].as_array()).filter(|a| !a.is_empty());
        if let Some(inner) = inner {
            return inner.iter().take(100).for_each(|i| walk(i, out));
        }
        let text = |keys: &[&str]| keys.iter().find_map(|k| e[*k].as_str()).unwrap_or_default().to_string();
        let mut message: String = text(&["error", "message"]).chars().take(1000).collect();
        let path = text(&["propertyPath"]);
        if !path.is_empty() {
            message = format!("{message} ({path})");
        }
        let code = match text(&["errorCode", "code"]) {
            c if c.is_empty() => "myinvois".into(),
            c => format!("myinvois-{c}"),
        };
        if !message.is_empty() {
            out.push(Violation { message, ..fatal(&code, "") });
        }
    }
    let mut out = vec![];
    match body.get("error") {
        Some(e) if e.is_object() => walk(e, &mut out),
        _ => walk(body, &mut out),
    }
    if out.is_empty() {
        out.push(fatal("myinvois", "no reason was given"));
    }
    out
}

/// Identifiers of MyInvois go into URLs and into the document that is sent on.
fn identifier(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        (1..=200).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    })
}

fn instant(v: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(v.as_str()?, &time::format_description::well_known::Rfc3339).ok()
}

async fn receive(sent: Result<reqwest::Response, reqwest::Error>) -> Result<Answer, Trouble> {
    let res = sent.map_err(|e| {
        let trouble = if e.is_connect() { Trouble::Unsent } else { Trouble::Retry };
        trouble(format!("MyInvois: {}", crate::net::why(e)))
    })?;
    let status = res.status().as_u16();
    let retry_after = crate::net::retry_after(&res);
    let body = crate::net::capped(res, 4 << 20).await.map_err(|e| Trouble::Retry(format!("MyInvois: {e}")))?;
    match status {
        429 => Err(Trouble::Wait(retry_after.unwrap_or(Duration::from_secs(60)))),
        500.. => Err(Trouble::Retry(format!("MyInvois answered {status}"))),
        _ => Ok(Answer { status, retry_after, body: serde_json::from_slice(&body).unwrap_or(Value::Null) }),
    }
}

/// Calls MyInvois on behalf of a taxpayer.
struct Client<'a> {
    st: &'a AppState,
    connection: &'a Connection,
    tax_id: &'a str,
}

impl Client<'_> {
    fn token_key(&self) -> String {
        format!("myinvois:{}:{}", self.connection.client_id, self.tax_id)
    }

    /// The taxpayer's access token, shared by the workers until shortly before it expires (12 logins a minute are allowed).
    async fn token(&self) -> Result<String, Trouble> {
        let (st, key) = (self.st, self.token_key());
        let login = || async {
            let form = [
                ("client_id", self.connection.client_id.as_str()),
                ("client_secret", &self.connection.client_secret),
                ("grant_type", "client_credentials"),
                ("scope", "InvoicingAPI"),
            ];
            let form = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
            let http = st.http.client().map_err(Trouble::Fail)?;
            let sent = http
                .post(format!("{}/connect/token", self.connection.api))
                .header("onbehalfof", self.tax_id)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(form)
                .send();
            let a = receive(sent.await).await?;
            let Some(token) = a.body["access_token"].as_str().filter(|_| a.status == 200) else {
                // The client id, its secret or the taxpayer's appointment of this intermediary: the operator mends it.
                let why = a.body["error"].as_str().or(a.body["message"].as_str()).unwrap_or("no reason given");
                return Err(Trouble::Retry(format!("MyInvois login for {} ({}): {why}", self.tax_id, a.status)));
            };
            let until = now_secs() + a.body["expires_in"].as_u64().unwrap_or(3600).saturating_sub(300);
            Ok(Entry::new(st.vault.seal(&key, token.as_bytes()), until, until))
        };
        let entry = st.cache.get_or_fetch_if(&st.db, &key, |_| false, login).await?;
        st.vault.open_string(&key, &entry.value).map_err(|e| Trouble::Retry(e.to_string()))
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Answer, Trouble> {
        let http = self.st.http.client().map_err(Trouble::Fail)?;
        let token = self.token().await.map_err(|e| match e {
            Trouble::Retry(why) => Trouble::Unsent(why),
            e => e,
        })?;
        let mut req = http
            .request(method, format!("{}/api/v1.0/{path}", self.connection.api))
            .bearer_auth(token)
            .header("Accept", "application/json")
            .header("Accept-Language", "en");
        if let Some(body) = &body {
            req = req.json(body);
        }
        let a = receive(req.send().await).await?;
        if a.status == 401 {
            self.st.cache.forget(&self.st.db, &self.token_key()).await;
            return Err(Trouble::Retry("MyInvois did not accept its own token".into()));
        }
        Ok(a)
    }

    /// The document `id` as MyInvois lists it, submitted since `first`, and whether it lists another system's that ours
    /// repeats. The search takes no number with special characters: numbers are compared here. Whatever else it is
    /// answered, the document may be there: never a failure.
    async fn find(
        &self,
        id: Uuid,
        document: &str,
        first: OffsetDateTime,
        wanted: impl Fn(&Value) -> bool,
    ) -> Result<(Option<Value>, bool), Trouble> {
        let ours: Value = serde_json::from_str(document).map_err(|e| Trouble::Fail(e.to_string()))?;
        let field = |name: &str| ours["Invoice"][0][name][0]["_"].as_str().unwrap_or_default();
        let (number, issued) = (field("ID"), format!("{}T{}", field("IssueDate"), field("IssueTime")));
        // Another system of the taxpayer may have used the same number at the same second. The SDK does not say in which
        // currency the search gives the amount: compared where there is only one.
        let payable = ours["Invoice"][0]["LegalMonetaryTotal"][0]["PayableAmount"][0]["_"].as_f64();
        let payable = payable.filter(|_| field("DocumentCurrencyCode") == "MYR");
        let tin = |role: &str| {
            let id = &ours["Invoice"][0][role][0]["Party"][0]["PartyIdentification"][0]["ID"][0]["_"];
            id.as_str().unwrap_or_default().to_string()
        };
        let issued = instant(&json!(issued)).ok_or_else(|| Trouble::Fail("a document without its time".into()))?;
        // By these and the version MyInvois tells a duplicate.
        let same = |d: &Value| {
            d["internalId"].as_str() == Some(number)
                && instant(&d["dateTimeIssued"]) == Some(issued)
                && d["typeVersionName"].as_str().is_none_or(|v| v == "1.1")
        };
        let parties = [("supplierTIN", tin("AccountingSupplierParty")), ("buyerTIN", tin("AccountingCustomerParty"))];
        let ours = |d: &Value| {
            parties.iter().all(|(name, tin)| d[name].as_str().is_none_or(|v| v.eq_ignore_ascii_case(tin)))
                && (d["totalPayableAmount"].as_f64().zip(payable)).is_none_or(|(a, b)| (a - b).abs() < 0.005)
        };
        let now = OffsetDateTime::now_utc();
        let stamp = |t: OffsetDateTime| {
            t.to_offset(time::UtcOffset::UTC)
                .format(time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z"))
                .unwrap_or_default()
        };
        // At most 31 days are searched; a minute for clocks that differ.
        let from = first.max(now - time::Duration::days(30)) - time::Duration::minutes(1);
        let mut others = false;
        for page in 1..=20 {
            if page > 1 {
                // One search in five seconds is allowed.
                tokio::time::sleep(SEARCH_PACE).await;
            }
            let path = format!(
                "documents/search?submissionDateFrom={}&submissionDateTo={}&issueDateFrom={}&issueDateTo={}&documentType={}&invoiceDirection=Sent&pageSize=100&pageNo={page}",
                stamp(from),
                stamp(now + time::Duration::minutes(10)),
                stamp(issued - time::Duration::seconds(1)),
                stamp(issued + time::Duration::seconds(1)),
                field("InvoiceTypeCode"),
            );
            let a = self.call(Method::GET, &path, None).await?;
            if a.status != 200 {
                return Err(Trouble::Retry(a.refused("the search for a document").to_string()));
            }
            // Without a list it says neither that the document is there nor that it is not.
            let unread = || Trouble::Retry("MyInvois answered a search without its result".into());
            let found = a.body["result"].as_array().ok_or_else(unread)?;
            let pages = a.body["metadata"]["totalPages"].as_u64().ok_or_else(unread)?;
            for d in found {
                if same(d) && wanted(d) {
                    // The one that this corrects, cancelled there, is neither.
                    let corrected: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM clearances WHERE authority_id = $1 AND document_id <> $2)",
                    )
                    .bind(d["uuid"].as_str())
                    .bind(id)
                    .fetch_one(&self.st.db)
                    .await?;
                    if corrected {
                        continue;
                    }
                    let uuid = identifier(&d["uuid"]).unwrap_or_default();
                    if ours(d) && self.same_sale(uuid, document).await?.is_some() {
                        return Ok((Some(d.clone()), others));
                    }
                    others = true;
                }
            }
            if page >= pages {
                return Ok((None, others));
            }
        }
        Err(Trouble::Retry("too many documents of one time to find this one at MyInvois".into()))
    }

    /// MyInvois's document `uuid`, when it is this one: not cancelled, between the same parties, of the same lines and total.
    /// Another system of the taxpayer may have given another sale the same number and time.
    async fn same_sale(&self, uuid: &str, document: &str) -> Result<Option<Value>, Trouble> {
        let a = self.call(Method::GET, &format!("documents/{uuid}/raw"), None).await?;
        let Some(theirs) = a.body["document"].as_str().filter(|_| a.status == 200) else {
            return Err(Trouble::Retry(format!("MyInvois does not show its document {uuid} ({})", a.status)));
        };
        let sale = |document: &str| -> Option<([Value; 3], Option<f64>, Vec<(String, Option<f64>, Option<f64>)>)> {
            let document: Value = serde_json::from_str(document).ok()?;
            let invoice = &document["Invoice"][0];
            let line = |l: &Value| {
                let text = l["Item"][0]["Description"][0]["_"].as_str().unwrap_or_default().trim().to_string();
                (text, l["InvoicedQuantity"][0]["_"].as_f64(), l["LineExtensionAmount"][0]["_"].as_f64())
            };
            let between = ["AccountingSupplierParty", "AccountingCustomerParty", "DocumentCurrencyCode"];
            let payable = invoice["LegalMonetaryTotal"][0]["PayableAmount"][0]["_"].as_f64();
            let lines = invoice["InvoiceLine"].as_array()?.iter().map(line).collect();
            Some((between.map(|name| invoice[name].clone()), payable, lines))
        };
        // (One that is no JSON is another system's.)
        let same = sale(theirs) == sale(document) && a.body["status"] != "Cancelled";
        Ok(same.then_some(a.body))
    }
}

/// The documents that an error of MyInvois names. DV302: "Duplicated submitted document with UUID … where the values of
/// configured attributes match with values for the document with UUID: …".
fn named(error: &str) -> Vec<&str> {
    let words: Vec<&str> = error.split_whitespace().collect();
    let after = words.windows(2).filter(|w| w[0].trim_end_matches(':') == "UUID").map(|w| w[1]);
    after.map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric())).filter(|w| !w.is_empty()).collect()
}

const SEARCH_PACE: Duration = Duration::from_secs(5);

#[derive(sqlx::FromRow)]
struct Row {
    state: String,
    tax_id: String,
    document: Vec<u8>,
    signed: bool,
    /// The first attempt, and how many there were.
    attempted_at: Option<OffsetDateTime>,
    attempts: i32,
    submission_id: Option<String>,
    authority_id: Option<String>,
    cancel_reason: Option<Vec<u8>>,
    number: Option<String>,
    document_state: String,
}

fn context(id: Uuid) -> String {
    format!("doc:{id}:clearance")
}

/// Stores the clearance of a new document with its job, in the transaction that stores the document.
pub async fn queue_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    tax_id: &str,
    unsigned: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO clearances (document_id, tax_id, document) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(tax_id)
        .bind(st.vault.seal(&context(id), unsigned.as_bytes()))
        .execute(&mut *conn)
        .await?;
    pipeline::enqueue_in(conn, pipeline::JOB_CLEAR, id, 0).await?;
    transition_in(conn, st, id, None, None, Some("to be validated by MyInvois (IRBM) before it is sent")).await
}

/// The clearance of a document as the API shows it.
pub async fn view(st: &AppState, id: Uuid) -> Result<Option<Value>, sqlx::Error> {
    let row: Option<(String, Option<String>, Option<String>, Option<OffsetDateTime>)> =
        sqlx::query_as("SELECT state, authority_id, link, validated_at FROM clearances WHERE document_id = $1")
            .bind(id)
            .fetch_optional(&st.db)
            .await?;
    Ok(row.map(|(state, uuid, link, at)| {
        json!({ "authority": "MyInvois", "state": state, "uuid": uuid, "link": link, "validated_at": at.map(crate::rfc3339) })
    }))
}

/// The `clear` job: the next step of a document's clearance, whatever that is.
pub async fn run(st: &AppState, job: &Job) -> Outcome {
    step(st, job).await.unwrap_or_else(Outcome::from)
}

async fn step(st: &AppState, job: &Job) -> Result<Outcome, Trouble> {
    let id = job.ref_id;
    let row: Option<Row> = sqlx::query_as(
        "SELECT c.state, c.tax_id, c.document, c.signed, c.attempted_at, c.attempts, c.submission_id, c.authority_id, c.cancel_reason,
                d.number, d.state AS document_state
           FROM clearances c JOIN documents d ON d.id = c.document_id WHERE c.document_id = $1",
    )
    .bind(id)
    .fetch_optional(&st.db)
    .await?;
    let row = row.ok_or_else(|| Trouble::Fail("the document has no clearance".into()))?;
    let connection =
        st.cfg.myinvois.as_ref().ok_or_else(|| Trouble::Retry("this worker has no MyInvois connection".into()))?;
    let client = Client { st, connection, tax_id: &row.tax_id };
    let outcome = match (row.state.as_str(), &row.cancel_reason) {
        ("valid", Some(reason)) => cancel(&client, job, &row, reason).await,
        ("queued", _) if row.document_state == "validated" => submit(&client, job, &row).await,
        ("submitted", _) => poll(&client, job, &row).await,
        _ => return Ok(Outcome::Done),
    };
    // It lets us in for one taxpayer at a time.
    let who = format!("myinvois:{}", row.tax_id);
    if matches!(outcome, Ok(Outcome::Done | Outcome::NotYet(_))) {
        crate::jobs::answers(st, &who).await;
    }
    match outcome {
        Err(Trouble::Retry(why) | Trouble::Unsent(why)) => Ok(Outcome::Unanswered { who, why, after: Duration::ZERO }),
        outcome => outcome,
    }
}

async fn submit(client: &Client<'_>, job: &Job, row: &Row) -> Result<Outcome, Trouble> {
    let (st, id) = (client.st, job.ref_id);
    let number = row.number.as_deref().unwrap_or_default();
    let open = |b: &[u8]| st.vault.open_string(&context(id), b).map_err(Trouble::from);
    let mut document = open(&row.document)?;
    if !row.signed {
        let signer =
            client.connection.signer.as_ref().ok_or_else(|| Trouble::Fail("no MyInvois signing key".into()))?;
        document = document::sign(&document, signer, OffsetDateTime::now_utc());
    }
    // An earlier attempt may have reached MyInvois although its answer never came.
    if let Some(at) = row.attempted_at
        && let (Some(found), _) = client.find(id, &document, at, |d| d["status"] != "Invalid").await?
    {
        return submitted(client, job, &found["submissionUid"], &found["uuid"]).await;
    }
    let mut tx = st.db.begin().await?;
    fence(&mut tx, job).await?;
    sqlx::query("UPDATE clearances SET document = $2, signed = true, attempts = attempts + 1, attempted_at = coalesce(attempted_at, now()) WHERE document_id = $1")
        .bind(id)
        .bind(st.vault.seal(&context(id), document.as_bytes()))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let body = json!({ "documents": [{
        "format": "JSON",
        "document": peppol::dsig::b64(document.as_bytes()),
        "documentHash": crate::crypto::hex(&peppol::dsig::sha256(document.as_bytes())),
        "codeNumber": number,
    }]});
    let a = match client.call(Method::POST, "documentsubmissions/", Some(body)).await {
        Err(e @ (Trouble::Wait(_) | Trouble::Unsent(_))) => {
            // Not taken: the next attempt need not search for it.
            sqlx::query(
                "UPDATE clearances SET attempts = attempts - 1, attempted_at = CASE WHEN attempts > 1 THEN attempted_at END WHERE document_id = $1",
            )
            .bind(id)
            .execute(&st.db)
            .await?;
            return Err(e);
        }
        answer => answer?,
    };
    match a.status {
        // The same bytes within ten minutes: the earlier attempt arrived, and the search does not show it yet.
        422 => Err(Trouble::Wait(a.retry_after.unwrap_or(Duration::from_secs(60)))),
        200..=299 => {
            let refused =
                a.body["rejectedDocuments"].get(0).filter(|d| d["error"].as_object().is_some_and(|e| !e.is_empty()));
            match (a.body["acceptedDocuments"].get(0), refused) {
                (Some(accepted), _) => submitted(client, job, &a.body["submissionUID"], &accepted["uuid"]).await,
                (None, Some(rejected)) => reject(st, job, errors(rejected)).await,
                // It may have been taken: looked for before the next attempt.
                (None, None) => Err(Trouble::Retry("MyInvois answered a submission without its result".into())),
            }
        }
        _ => Err(a.refused("the submission")),
    }
}

async fn submitted(client: &Client<'_>, job: &Job, submission: &Value, uuid: &Value) -> Result<Outcome, Trouble> {
    let (Some(submission), Some(uuid)) = (identifier(submission), identifier(uuid)) else {
        return Err(Trouble::Retry("MyInvois accepted the document without naming it".into()));
    };
    let mut tx = client.st.db.begin().await?;
    fence(&mut tx, job).await?;
    sqlx::query(
        "UPDATE clearances SET state = 'submitted', submission_id = $2, authority_id = $3 WHERE document_id = $1",
    )
    .bind(job.ref_id)
    .bind(submission)
    .bind(uuid)
    .execute(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            Trouble::Fail(format!("MyInvois has another document of this number, type and time: {uuid}"))
        }
        _ => e.into(),
    })?;
    let note = format!("submitted to MyInvois as {uuid}");
    transition_in(&mut tx, client.st, job.ref_id, None, None, Some(&note)).await?;
    // With it, not only by the outcome: it may have been the last attempt, and this worker may end here.
    sqlx::query("UPDATE jobs SET attempts = 0 WHERE id = $1").bind(job.id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Outcome::NotYet(FIRST_LOOK))
}

/// The SDK: every 3 to 5 seconds. Later looks come after a tenth of the time already waited.
const FIRST_LOOK: Duration = Duration::from_secs(4);

async fn poll(client: &Client<'_>, job: &Job, row: &Row) -> Result<Outcome, Trouble> {
    let uuid = row.authority_id.as_deref().unwrap_or_default();
    let submission = row.submission_id.as_deref().unwrap_or_default();
    let a = client.call(Method::GET, &format!("documentsubmissions/{submission}?pageNo=1&pageSize=100"), None).await?;
    if a.status != 200 {
        return Err(Trouble::Retry(a.refused("the status of a submission").to_string()));
    }
    let documents = a.body["documentSummary"].as_array().map(Vec::as_slice).unwrap_or_default();
    let found = documents.iter().find(|d| d["uuid"].as_str() == Some(uuid));
    match found.map(|d| (d, d["status"].as_str().unwrap_or_default())) {
        Some((d, "Valid")) => valid(client, job, d).await,
        Some((_, "Invalid")) => {
            let details = client.call(Method::GET, &format!("documents/{uuid}/details"), None).await?;
            let steps = details.body["validationResults"]["validationSteps"].as_array().cloned().unwrap_or_default();
            let mut found: Vec<Violation> = steps.iter().filter(|s| s["error"].is_object()).flat_map(errors).collect();
            let said = details.status == 200 && details.body["status"].is_string();
            if !said || found.is_empty() {
                if !said || row.attempts > 1 {
                    // It may be a repeat (below), and rejected, the number of the first one would be free.
                    return Err(Trouble::Retry("MyInvois does not say why the document is invalid".into()));
                }
                found = errors(&details.body);
            }
            // Refused as a repeat of a document that an attempt with a lost answer did bring in: that one counts. Also at
            // our first attempt: a database that failed over or was restored may have lost the record of the one before.
            let repeat = found.iter().any(|v| v.rule.ends_with("DV302"));
            if let Some(at) = row.attempted_at.filter(|_| repeat) {
                let document = client.st.vault.open_string(&context(job.ref_id), &row.document);
                let document = document?;
                let first = found.iter().flat_map(|v| named(&v.message)).find(|first| *first != uuid);
                if let Some(first) = first.map(str::to_string) {
                    return match client.same_sale(&first, &document).await? {
                        Some(theirs) => submitted(client, job, &theirs["submissionUid"], &json!(first)).await,
                        // Another document has the number: ours is the repeat.
                        None => reject(client.st, job, found).await,
                    };
                }
                let other = |d: &Value| d["uuid"].as_str() != Some(uuid) && d["status"] != "Invalid";
                // It compares with what came in the two hours before.
                return match client.find(job.ref_id, &document, at - time::Duration::hours(2), other).await? {
                    (Some(first), _) => submitted(client, job, &first["submissionUid"], &first["uuid"]).await,
                    // Rejected, the number would be free while a first one of ours may count.
                    (None, false) => Err(Trouble::Retry(
                        "MyInvois calls it a repeat (DV302) of a document that its search does not show".into(),
                    )),
                    (None, true) => reject(client.st, job, found).await,
                };
            }
            reject(client.st, job, found).await
        }
        Some((_, "Cancelled")) => {
            let (st, id) = (client.st, job.ref_id);
            let mut tx = st.db.begin().await?;
            fence_done(&mut tx, job).await?;
            sqlx::query("UPDATE clearances SET state = 'cancelled' WHERE document_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            let note = "cancelled at MyInvois before it was sent";
            failure::keep_in(&mut tx, st, id, &Failure::cancelled_at_the_authority()).await?;
            transition_in(&mut tx, st, id, Some("failed"), None, Some(note)).await?;
            tx.commit().await?;
            st.wake.notify_one();
            Ok(Outcome::Done)
        }
        Some((_, status)) if status != "Submitted" => {
            Err(Trouble::Retry(format!("MyInvois gives the document a status we do not know: {status:?}")))
        }
        None if !a.body["overallStatus"]
            .as_str()
            .is_some_and(|s| s.replace(' ', "").eq_ignore_ascii_case("inprogress")) =>
        {
            Err(Trouble::Retry("MyInvois does not list the document in its submission".into()))
        }
        _ => {
            let waited =
                row.attempted_at.map(|at| (OffsetDateTime::now_utc() - at).as_seconds_f64()).unwrap_or_default();
            Ok(Outcome::NotYet(Duration::from_secs_f64((waited / 10.0).clamp(FIRST_LOOK.as_secs_f64(), 600.0))))
        }
    }
}

/// Validated: the document gets its reference and goes on its way, or is done when its receiver is not on the network.
async fn valid(client: &Client<'_>, job: &Job, summary: &Value) -> Result<Outcome, Trouble> {
    let (st, id) = (client.st, job.ref_id);
    let known = (identifier(&summary["uuid"]), identifier(&summary["longId"]), instant(&summary["dateTimeValidated"]));
    let (Some(uuid), Some(long), Some(at)) = known else {
        return Err(Trouble::Retry("MyInvois validated the document without its link or time".into()));
    };
    let link = format!("{}/{uuid}/share/{long}", client.connection.portal);
    let (old, bytes, report_only): (Vec<u8>, Option<i32>, bool) = sqlx::query_as(concat!(
        "SELECT ",
        unless_large!("payload"),
        ", envelope_bytes, report_only FROM documents WHERE id = $1"
    ))
    .bind(id)
    .fetch_one(&st.db)
    .await?;
    let _room = match crate::jobs::room(st, job, bytes).await {
        Ok(room) => room,
        Err(later) => return Ok(later),
    };
    let blob = format!("doc:{id}:payload");
    let sealed = whole(&st.db, id, "payload", None, &old).await?;
    let payload = st.blobs.get_string(&st.vault, &blob, &sealed).await.map_err(|e| Trouble::Retry(e.to_string()))?;
    let payload = document::enrich(&payload, uuid, &link, at).map_err(Trouble::Fail)?;
    let new = st.blobs.put(&st.vault, &blob, payload.as_bytes()).await.map_err(|e| Trouble::Retry(e.to_string()))?;
    let mut committing = false;
    let recorded: Result<(), sqlx::Error> = async {
        let mut tx = st.db.begin().await?;
        fence_done(&mut tx, job).await?;
        sqlx::query("UPDATE clearances SET state = 'valid', link = $2, validated_at = $3 WHERE document_id = $1")
            .bind(id)
            .bind(&link)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE documents SET payload = $2 WHERE id = $1").bind(id).bind(&new).execute(&mut *tx).await?;
        let note = format!("validated by MyInvois: {link}");
        transition_in(&mut tx, st, id, None, None, Some(&note)).await?;
        if report_only {
            let note = "report-only receiver: validated by MyInvois, not sent over Peppol";
            transition_in(&mut tx, st, id, Some("delivered"), None, Some(note)).await?;
        } else {
            pipeline::enqueue_in(&mut tx, pipeline::JOB_SEND, id, 0).await?;
        }
        committing = true;
        tx.commit().await
    }
    .await;
    match recorded {
        Ok(()) => {
            let _ = st.blobs.delete(&old).await;
            st.wake.notify_one();
            Ok(Outcome::Done)
        }
        Err(e) => {
            // After an error from COMMIT the new payload may be the recorded one: it stays.
            if !committing {
                let _ = st.blobs.delete(&new).await;
            }
            Err(e.into())
        }
    }
}

/// Refused: the document is rejected with IRBM's reasons, and its number is free for a corrected one.
async fn reject(st: &AppState, job: &Job, found: Vec<Violation>) -> Result<Outcome, Trouble> {
    let mut tx = st.db.begin().await?;
    fence_done(&mut tx, job).await?;
    sqlx::query("UPDATE clearances SET state = 'invalid' WHERE document_id = $1")
        .bind(job.ref_id)
        .execute(&mut *tx)
        .await?;
    pipeline::refuse_in(&mut tx, st, job.ref_id, &found).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok(Outcome::Done)
}

async fn cancel(client: &Client<'_>, job: &Job, row: &Row, reason: &[u8]) -> Result<Outcome, Trouble> {
    let (st, id) = (client.st, job.ref_id);
    let uuid = row.authority_id.as_deref().unwrap_or_default();
    let reason = st.vault.open_string(&context(id), reason)?;
    let body = json!({ "status": "cancelled", "reason": reason });
    let a = client.call(Method::PUT, &format!("documents/state/{uuid}/state"), Some(body)).await?;
    let cancelled = |status: &Value| status.as_str().is_some_and(|s| s.eq_ignore_ascii_case("cancelled"));
    let mut refused = None;
    if a.status != 200 || !cancelled(&a.body["status"]) {
        // Refused as already cancelled when it is our own earlier request that was carried out.
        let details = client.call(Method::GET, &format!("documents/{uuid}/details"), None).await?;
        if details.status != 200 {
            return Err(Trouble::Retry(details.refused("to say whether the document is cancelled").to_string()));
        }
        if !details.body["status"].is_string() {
            return Err(Trouble::Retry("MyInvois gave a document without its status".into()));
        }
        if !cancelled(&details.body["status"]) {
            match a.refused("the cancellation") {
                Trouble::Fail(why) => refused = Some(why),
                unsaid => return Err(unsaid),
            }
        }
    }
    let mut tx = st.db.begin().await?;
    fence_done(&mut tx, job).await?;
    let sql = match refused {
        None => "UPDATE clearances SET state = 'cancelled' WHERE document_id = $1",
        Some(_) => "UPDATE clearances SET cancel_reason = NULL WHERE document_id = $1",
    };
    sqlx::query(sql).bind(id).execute(&mut *tx).await?;
    let note = refused.unwrap_or_else(|| format!("cancelled at MyInvois: {reason}"));
    transition_in(&mut tx, st, id, None, None, Some(&note)).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok(Outcome::Done)
}

/// The client's request to cancel a validated document. Whether it still can (72 hours, no notes against it) is
/// MyInvois's answer, which comes as an event.
pub async fn request_cancel(
    st: &AppState,
    client: Uuid,
    id: Uuid,
    reason: &str,
    actor: &str,
) -> crate::error::ApiResult<()> {
    use crate::error::ApiError;
    let connected = st.cfg.myinvois.is_some();
    let mut tx = st.db.begin().await?;
    let state: Option<(Option<String>, bool, String)> = sqlx::query_as(
        "SELECT c.state, d.mls_rejected AND NOT d.undelivered, d.sender
           FROM documents d LEFT JOIN clearances c ON c.document_id = d.id
          WHERE d.id = $1 AND d.client_id = $2 FOR UPDATE OF d",
    )
    .bind(id)
    .bind(client)
    .fetch_optional(&mut *tx)
    .await?;
    match state.ok_or_else(ApiError::not_found)? {
        (Some(s), ..) if s == "valid" && connected => {}
        // No worker would take it, and with an open job of MyInvois no service would start any more.
        (Some(s), ..) if s == "valid" => {
            return Err(ApiError::conflict(
                "this service is not connected to MyInvois any more: cancel the document in the MyInvois portal, or ask your service provider",
            ));
        }
        // `pipeline::cancel` has done it and its answer was lost, or the receiver's refusal was enough.
        (None, true, sender) if crate::corner5::of(&sender).is_some() => {
            return Err(ApiError::conflict(
                "nothing is left to cancel: it was cancelled or refused before; its events and its fta_state say what became of its report",
            ));
        }
        _ => {
            return Err(ApiError::conflict(
                "only a document that a tax authority validated here, or one with a report that has not reached its receiver, can be cancelled",
            ));
        }
    }
    // Again only once the attempts of the last request ran out (`give_up`).
    let asked = sqlx::query(
        "UPDATE clearances SET cancel_reason = $2 WHERE document_id = $1 AND state = 'valid'
            AND (cancel_reason IS NULL OR NOT EXISTS (SELECT 1 FROM jobs WHERE kind = 'clear' AND ref_id = $1 AND done_at IS NULL))",
    )
    .bind(id)
    .bind(st.vault.seal(&context(id), reason.as_bytes()))
    .execute(&mut *tx)
    .await?;
    if asked.rows_affected() == 0 {
        return Err(ApiError::conflict("the cancellation was already requested"));
    }
    pipeline::enqueue_in(&mut tx, pipeline::JOB_CLEAR, id, 0).await?;
    let detail = serde_json::json!({ "authority": "MyInvois" });
    crate::partner::audit(&mut tx, actor, None, Some(client), "document.cancel", &id.to_string(), detail).await?;
    crate::audit::commit(tx, st).await?;
    st.wake.notify_one();
    Ok(())
}

/// The job's attempts ran out: a cancellation can be asked for again, and until MyInvois has said whether it is cancelled a
/// document that was not sent yet waits (`jobs::record_dispatch`); one that was not validated has failed.
pub async fn give_up(conn: &mut Conn, st: &AppState, id: Uuid, msg: &str, failure: Failure) -> Result<(), sqlx::Error> {
    let cancelling: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM clearances WHERE document_id = $1 AND state = 'valid')")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    if cancelling {
        let note = format!("MyInvois has not said whether it is cancelled ({msg}): request the cancellation again");
        transition_in(conn, st, id, None, None, Some(&note)).await
    } else {
        failure::keep_in(conn, st, id, &failure.of_clearance()).await?;
        transition_in(conn, st, id, Some("failed"), None, Some(msg)).await
    }
}
