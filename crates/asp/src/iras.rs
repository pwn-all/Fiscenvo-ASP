//! IRAS, Singapore's tax authority, takes the data of the sales that its GST InvoiceNow Requirement covers from the
//! seller's access point (API 2.0; IMDA's technical playbook 1.4.3, flow 1A): once the receiver's access point has signed for
//! a document, IRAS gets the same envelope over HTTPS and answers at once.
//!
//! A lost answer makes no second submission: IRAS tells one by its sender and transmission id, and says on a repeat that it
//! has it (`DUPLICATE_RECORD`); then its acknowledgement is asked for.

use reqwest::Method;
use serde_json::Value;

use crate::AppState;

/// The operator's connection (`IRAS_REPORTING`).
#[derive(Clone)]
pub struct Connection {
    /// Base URL of the API.
    pub api: String,
    /// The API key of APEX; only in the services that run jobs.
    pub key: String,
}

/// "Verify that your request payload size does not exceed 10MB."
const MAX_BYTES: usize = 10 << 20;

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// With IRAS's acknowledgement id, the evidence.
    Accepted(String),
    Rejected(String),
}

/// Submits an envelope, or asks what became of it; Err when there is no verdict yet.
pub async fn submit(
    st: &AppState,
    to: &Connection,
    sender: &str,
    transmission: &str,
    envelope: String,
) -> Result<Verdict, String> {
    if envelope.len() > MAX_BYTES {
        // Technical playbook, data extraction 2.9: a code, and the way out.
        return Ok(Verdict::Rejected(
            "[asp-iras-size] larger than the 10 MB that IRAS takes: give IRAS its data without the attachments from the accounting system, and do not send it to the buyer again"
                .into(),
        ));
    }
    let (status, body) = call(st, to, Method::POST, "/v1/submit", Some(envelope)).await?;
    let text = |v: &Value| v.as_str().unwrap_or_default().chars().take(1000).collect::<String>();
    match (status, body["errorCode"].as_str()) {
        (200, _) if body["success"] == true && body["acknowledgementId"].is_string() => {
            Ok(Verdict::Accepted(text(&body["acknowledgementId"])))
        }
        (400, Some("DUPLICATE_RECORD")) => {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("senderId", sender)
                .append_pair("transmissionId", transmission)
                .finish();
            let (status, body) = call(st, to, Method::GET, &format!("/v1/status?{query}"), None).await?;
            let document = &body["documents"][0];
            match (document["acknowledgementId"].as_str(), document["status"].as_str()) {
                (Some(_), Some("Aborted")) => Ok(Verdict::Accepted(format!(
                    "{}; IRAS then aborted its processing: ask IRAS's support",
                    text(&document["acknowledgementId"])
                ))),
                (Some(_), _) => Ok(Verdict::Accepted(text(&document["acknowledgementId"]))),
                (None, Some("Rejected")) => Ok(Verdict::Rejected(format!(
                    "[{}] {}",
                    text(&document["errorCode"]),
                    text(&document["errorDetail"])
                ))),
                (None, Some("Aborted")) => Ok(Verdict::Rejected(
                    "[Aborted] IRAS has it and aborted its processing: ask IRAS's support before it is submitted again"
                        .into(),
                )),
                (None, other) => Err(format!("IRAS has it and gives no acknowledgement ({status}, {other:?})")),
            }
        }
        (400, _) => {
            let errors = body["errors"].as_array().map(Vec::as_slice).unwrap_or_default();
            let said: Vec<String> = errors.iter().take(20).map(|e| text(&e["description"])).collect();
            Ok(Verdict::Rejected(if said.is_empty() { text(&body["message"]) } else { said.join("; ") }))
        }
        // The key is the operator's to mend; anything else may pass.
        (401, _) => Err("IRAS did not accept IRAS_API_KEY".into()),
        _ => Err(format!("IRAS answered {status}")),
    }
}

async fn call(
    st: &AppState,
    to: &Connection,
    method: Method,
    path: &str,
    body: Option<String>,
) -> Result<(u16, Value), String> {
    let mut req = st.http.client()?.request(method, format!("{}{path}", to.api)).header("KeyId", &to.key);
    if let Some(body) = body {
        req = req.header("Content-Type", "application/xml;charset=utf-8").body(body);
    }
    let res = req.send().await.map_err(|e| format!("IRAS: {}", crate::net::why(e)))?;
    let status = res.status().as_u16();
    let body = crate::net::capped(res, 1 << 20).await.map_err(|e| format!("IRAS: {e}"))?;
    Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}
