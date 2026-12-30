//! `fiscenvo-asp testbed-send`: sends what the Peppol Testbed hands out byte for byte, as it asks (the API writes
//! envelopes of its own), and keeps the evidence (docs/TESTBED.md). In the test stage only: a client's document is sent
//! by its job, once, and recorded.

use std::io::Read;
use std::path::{Path, PathBuf};

use peppol::as4::{self, Response, UserMessage};
use peppol::sbdh::{self, Header};
use peppol::xml::Document;
use sha2::{Digest, Sha256};

use crate::config::Stage;
use crate::{AppState, net, transport};

/// A file, all files of an archive together, and a message: as much as the largest document that MAX_DOCUMENT_BYTES can
/// allow.
const MAX: u64 = 100 * 1024 * 1024;

/// Sends `file`, or the files of a ZIP one after the other in the order of their names, each with a folder of evidence
/// in `dir`. `instance`: the instance identifier that the Testbed expects of a report.
pub async fn send(st: &AppState, file: &str, dir: &str, instance: Option<&str>) -> Result<(), String> {
    if st.cfg.stage != Stage::Test {
        return Err("testbed-send is for the Peppol Testbed: PEPPOL_STAGE=test only".into());
    }
    let mut content = vec![];
    let read = crate::cli::input(file).and_then(|f| f.take(MAX + 1).read_to_end(&mut content));
    read.map_err(|e| format!("{file}: {e}"))?;
    within(&content).map_err(|e| format!("{file}: {e}"))?;
    let mut files = match content.starts_with(b"PK") {
        true => crate::zip::unpack(&content, MAX).map_err(|e| format!("{file}: {e}"))?,
        false => vec![(file.to_string(), content)],
    };
    files.sort();
    if files.is_empty() {
        return Err(format!("{file}: no file in it"));
    }
    let mut without = 0;
    for (n, (name, content)) in files.iter().enumerate() {
        let receipt = one(st, n + 1, name, content, Path::new(dir), instance).await.unwrap_or_else(|why| {
            say(&format!("{name}: {why}"));
            false
        });
        without += usize::from(!receipt);
    }
    match without {
        0 => Ok(()),
        n => Err(format!("{n} of {} files without a receipt", files.len())),
    }
}

fn within(content: &[u8]) -> Result<(), String> {
    if content.len() as u64 > MAX { Err(format!("larger than {MAX} bytes")) } else { Ok(()) }
}

/// Whoever has stopped reading finds it in the evidence: that is no reason not to keep it, nor to leave the other files unsent.
fn say(line: &str) {
    let _ = crate::cli::print(line);
}

/// What is known of a message: said as it becomes known, and kept in a folder of its own.
struct Evidence {
    folder: PathBuf,
    summary: String,
}

impl Evidence {
    fn say(&mut self, what: &str, value: &str) {
        // A file's name and the other side's words may hold line breaks, or what a terminal obeys.
        let line = format!("{what:<14} {}", value.replace(char::is_control, " "));
        say(&line);
        self.summary += &(line + "\n");
    }

    fn keep(&self, file: &str, content: &[u8]) -> Result<(), String> {
        let path = self.folder.join(file);
        std::fs::write(&path, content).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// One file: whether its receipt came; Err when there was nothing to send, or nowhere to keep the evidence.
async fn one(
    st: &AppState,
    n: usize,
    name: &str,
    content: &[u8],
    dir: &Path,
    instance: Option<&str>,
) -> Result<bool, String> {
    let (h, sbd) = envelope(st, content, instance)?;
    within(&sbd).map_err(|e| format!("in its envelope {e}"))?;
    let at = time::OffsetDateTime::now_utc();
    let at =
        at.format(time::macros::format_description!("[year][month][day]T[hour][minute][second].[subsecond digits:3]Z"));
    // A name of an archive may hold a path.
    let plain = Path::new(name).file_name().unwrap_or_default().to_string_lossy();
    let plain: String =
        plain.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).take(100).collect();
    let folder = dir.join(format!("{}-{n}-{plain}", at.unwrap_or_default()));
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::create_dir(&folder))
        .map_err(|e| format!("{}: {e}", folder.display()))?;
    let mut kept = Evidence { folder, summary: String::new() };
    // Before it is sent: where nothing can be kept nothing is sent.
    kept.keep("envelope.xml", &sbd)?;
    kept.say("file", name);
    kept.say("sha256", &format!("{} ({} bytes, envelope.xml)", crate::crypto::hex(&Sha256::digest(&sbd)), sbd.len()));
    kept.say("sender", &h.sender.uri());
    kept.say("receiver", &h.receiver.uri());
    kept.say("document type", &h.document_type.uri());
    kept.say("process", &h.process.uri());
    kept.say("instance id", &h.instance_id);
    let result = deliver(st, &h, &sbd, &mut kept).await;
    kept.say("result", result.as_ref().map_or_else(String::as_str, |()| "receipt"));
    kept.keep("summary.txt", kept.summary.as_bytes())?;
    say(&format!("{:<14} {}\n", "evidence", kept.folder.display()));
    Ok(result.is_ok())
}

/// A ready envelope as it is, or a TSR or EUSR in the envelope of the monthly job (`peppol_reporting`).
fn envelope(st: &AppState, content: &[u8], instance: Option<&str>) -> Result<(Header, Vec<u8>), String> {
    let text = std::str::from_utf8(content).map_err(|_| "not UTF-8 XML")?;
    let not_one = match sbdh::parse(text) {
        Ok(_) if instance.is_some() => {
            return Err("an envelope is sent as it is: an instance identifier is for a TSR or EUSR only".into());
        }
        Ok((h, _)) => return Ok((h, content.to_vec())),
        Err(e) => e.to_string(),
    };
    let doc = Document::parse(text).map_err(|e| e.to_string())?;
    let instance = instance.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let h = crate::peppol_reporting::envelope(st, &doc.el(doc.root).local, &st.cfg.peppol_reporting_receiver, instance)
        .ok_or(not_one)?;
    let sbd = sbdh::wrap(&h, text);
    // Its namespace: a report of another version is not what the envelope says.
    sbdh::parse(&sbd).map_err(|e| e.to_string())?;
    Ok((h, sbd.into_bytes()))
}

/// Finds the receiver, checks its access point's certificate, sends and reads the answer, as `transport` does for a
/// document; Err says why there is no receipt.
async fn deliver(st: &AppState, h: &Header, sbd: &[u8], kept: &mut Evidence) -> Result<(), String> {
    // What its SMP says now, not what it said before the last file: one of the Testbed's is for an access point whose
    // certificate is revoked.
    let ep = transport::lookup_fresh(st, &h.receiver, &h.document_type, &h.process)
        .await
        .map_err(|e| format!("not sent: {e}"))?;
    kept.say("access point", &ep.url);
    kept.say("certificate", &format!("{}, serial {}", ep.cert.subject(), ep.cert.serial_decimal()));
    kept.say("issued by", &ep.cert.issuer());
    kept.keep("access-point.cer", &ep.cert.der)?;
    let usable = match transport::outside_validity(&ep.cert) {
        Some(m) => Err(m),
        None => transport::trust(st, st.ap_trust.as_ref(), &ep.cert).await.map_err(|e| e.to_string()),
    };
    usable.map_err(|e| format!("not sent: the access point's certificate: {e}"))?;
    let target = net::check_target(&ep.url, st.cfg.allow_private_network).map_err(|e| format!("not sent: {e}"))?;
    let meta = UserMessage {
        message_id: as4::new_id(&st.cfg.message_domain),
        timestamp: as4::now(),
        conversation_id: uuid::Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    let mut sent = as4::build_user_message(&*st.ap_creds()?, &ep.cert, &meta, sbd, &st.cfg.message_domain)?;
    kept.say("message id", &sent.message_id);
    kept.say("sent at", &meta.timestamp);
    let body = std::mem::take(&mut sent.body);
    let res = st
        .http
        .client()?
        .post(target)
        .header("Content-Type", &sent.content_type)
        .header("MIME-Version", "1.0")
        .timeout(transport::allowed(st, body.len()))
        .body(body)
        .send()
        .await
        .map_err(|e| format!("no answer: {}", net::why(e)))?;
    let status = res.status();
    let kind = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let answer = net::capped(res, transport::MAX_AS4_ANSWER).await.map_err(|e| format!("no answer: {e}"))?;
    let (file, result) = match as4::read_response(&kind, &answer, &sent, &ep.cert) {
        Ok(Response::Receipt { .. }) => ("receipt.xml", Ok(())),
        Ok(Response::Error { code, detail, signed }) => {
            let unsigned = if signed { "" } else { " (unsigned)" };
            ("refusal.xml", Err(format!("refused: {code} {detail}{unsigned}")))
        }
        Err(e) => ("answer.txt", Err(format!("no receipt: HTTP {status}, {e}"))),
    };
    // What came inside a MIME message is kept by itself, and the whole beside it.
    match as4::soap(&kind, &answer).filter(|soap| file != "answer.txt" && soap.as_bytes() != answer) {
        Some(soap) => kept.keep(file, soap.as_bytes()).and_then(|()| kept.keep("answer.txt", &answer))?,
        None => kept.keep(file, &answer)?,
    }
    result
}
