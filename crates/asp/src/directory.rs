//! The Peppol Directory (specification 1.1.1, chapter 6): its indexer is told that one of our participants has a business
//! card to read (`ap::business_card`), a new or a changed one, or has none any more. The identifier is all that goes there,
//! and the indexer works through what it is told in its own time.
//!
//! Its servers (directory.peppol.eu and test-directory.peppol.eu, seen on 2026-12-27) speak TLS 1.2 and ask for our
//! certificate only once they have read the path of the request, by renegotiation. rustls does not renegotiate, so this one
//! call goes through s2n-tls.

use peppol::sbdh::Id;
use peppol::smp;
use s2n_tls::config::Config;
use s2n_tls::enums::ClientAuthType;
use s2n_tls::error::Error;
use s2n_tls::renegotiate::RenegotiateResponse;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::{Position, Url};
use uuid::Uuid;

use crate::pipeline::Conn;
use crate::{AppState, config, net};

/// What the Directory still has to hear of the participant `p`: that it has an `entry` to make, or a `deletion`; NULL:
/// nothing. It follows from what is the case here and what the Directory has confirmed (`in_directory`), so it outlives
/// the job that was to tell it, and a node of the release before that has changed the participant.
macro_rules! untold {
    () => {
        "CASE WHEN p.directory AND p.status = 'registered' THEN CASE WHEN p.in_directory IS NOT TRUE THEN 'entry' END
              WHEN p.in_directory IS NOT FALSE THEN 'deletion' END"
    };
}
pub(crate) use untold;

/// The head of an answer is a few hundred bytes.
const MAX_HEAD: usize = 64 * 1024;

/// Nobody is told without the SML, where the indexer looks for our SMP.
pub fn is_on(cfg: &config::Config) -> bool {
    cfg.directory_api_url.is_some() && cfg.sml_smp_id.is_some()
}

/// Locks every claim on the identifier of `participant`, always in the same order: for the Directory they are one, and
/// one that was removed may still wait for its deletion when the next is there. (Reads the table: a few of these a
/// day.)
pub(crate) async fn lock_in(conn: &mut Conn, participant: Uuid) -> Result<(), sqlx::Error> {
    let claims = "SELECT 1 FROM participants WHERE lower(value) = (SELECT lower(value) FROM participants WHERE id = $1)
                     AND status NOT IN ('unverified', 'sandbox') ORDER BY id FOR UPDATE";
    sqlx::query(claims).bind(participant).execute(conn).await.map(drop)
}

/// It is about to be asked for its first entry of a participant, and may have one from here on, whoever lives to hear
/// its answer. False: that was so already.
pub(crate) async fn asked_in(conn: &mut Conn, participant: Uuid) -> Result<bool, sqlx::Error> {
    let asked = "UPDATE participants SET in_directory = NULL WHERE id = $1 AND NOT in_directory";
    Ok(sqlx::query(asked).bind(participant).execute(conn).await?.rows_affected() == 1)
}

/// It has refused that first entry: it has none.
pub(crate) async fn refused_in(conn: &mut Conn, participant: Uuid) -> Result<(), sqlx::Error> {
    let refused = "UPDATE participants SET in_directory = false WHERE id = $1 AND in_directory IS NULL";
    sqlx::query(refused).bind(participant).execute(conn).await.map(drop)
}

/// Nobody knows any more what it has of a participant.
pub(crate) async fn unsure_in(conn: &mut Conn, participant: Uuid) -> Result<(), sqlx::Error> {
    let unsure = "UPDATE participants SET in_directory = NULL WHERE id = $1";
    sqlx::query(unsure).bind(participant).execute(conn).await.map(drop)
}

/// It has taken what it was told about `value`: an entry, which is that of the claim registered now, or (`listed`
/// false) its deletion.
pub(crate) async fn confirmed_in(conn: &mut Conn, value: &str, listed: bool) -> Result<(), sqlx::Error> {
    let has = "UPDATE participants SET in_directory = $2 AND directory AND status = 'registered'
                WHERE lower(value) = lower($1)
                  AND in_directory IS DISTINCT FROM ($2 AND directory AND status = 'registered')";
    sqlx::query(has).bind(value).bind(listed).execute(conn).await.map(drop)
}

/// Tells the indexer about a participant; `listed`: it has a card to read. It would delete an entry whoever has made it
/// (§6.4), so it hears of no deletion once the SML names another SMP for the participant: what it has by then is
/// theirs, however long ours has waited to be deleted. The error: whether it may have done it all the same, and what
/// went wrong.
pub async fn tell(st: &AppState, participant: &Id, listed: bool) -> Result<(), (bool, String)> {
    let not_told = |why: String| (false, why);
    if net::in_sandbox() {
        return Err(not_told(crate::sandbox::REFUSED.into()));
    }
    let Some(indexer) = st.cfg.directory_api_url.as_ref().filter(|_| is_on(&st.cfg)) else {
        return Err(not_told("off here (DIRECTORY_API_URL), or without the SML (SML_SMP_ID)".into()));
    };
    if !listed && crate::sml::at_another_smp(st, participant).await.map_err(|e| not_told(e.to_string()))? {
        tracing::info!(participant = %participant.value, "in the Peppol Directory for another SMP by now");
        return Ok(());
    }
    let (Some(cert), Some(key)) = (&st.cfg.smp_cert_pem, &st.cfg.smp_key_pem) else {
        return Err(not_told("SMP_CERT_PATH and SMP_KEY_PATH are required".into()));
    };
    let (method, path, body) = match listed {
        true => ("PUT", String::new(), participant.uri()),
        false => ("DELETE", smp::encode(participant), String::new()),
    };
    let url = Url::parse(&format!("{indexer}/{path}")).map_err(|e| not_told(format!("DIRECTORY_API_URL: {e}")))?;
    let request = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Fiscenvo-ASP\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        url.path(),
        &url[Position::BeforeHost..Position::AfterPort],
        body.len()
    );
    let tls = tls(cert, key, st.cfg.sml_test_ca_pem.as_deref());
    let tls = tls.map_err(|e| not_told(format!("our SMP certificate: {e}")))?;
    let mut heard = false;
    let answer = tokio::time::timeout(st.cfg.http_timeout, call(&url, tls, &request, &mut heard)).await;
    let why = match answer.unwrap_or_else(|_| Err("no answer in time".into())) {
        // The specification has no other success; a page of something in front of the indexer is none.
        Ok((status, _)) if status == "204" => return Ok(()),
        Ok((status, said)) => {
            // (A refusal: 403 is for our certificate.)
            heard = !status.starts_with('4');
            format!("answered {status}: {said}")
        }
        Err(why) => why,
    };
    Err((heard, why))
}

/// Our certificate is the SMP's, as at the SML; trusted is what the system trusts, and SML_TEST_CA_PATH.
fn tls(cert: &str, key: &str, test_ca: Option<&str>) -> Result<Config, Error> {
    let mut tls = Config::builder();
    tls.set_security_policy(&s2n_tls::security::DEFAULT_TLS13)?;
    tls.load_pem(cert.as_bytes(), key.as_bytes())?;
    tls.set_client_auth_type(ClientAuthType::Optional)?;
    tls.set_renegotiate_callback(RenegotiateResponse::Schedule)?;
    // It would pause for up to 30 s after an error, against who times how a secret is decrypted: none is sent here.
    tls.set_max_blinding_delay(0)?;
    // (Where the library looks by itself, most systems have nothing.)
    if let Some(roots) = openssl_probe::probe().cert_file {
        tls.trust_location(Some(&roots), None)?;
    }
    if let Some(ca) = test_ca {
        tls.trust_pem(ca.as_bytes())?;
    }
    tls.build()
}

/// One request on a connection of its own (they are rare), written whole before the answer is read, as a renegotiation needs
/// it: the answer's status, and what came with its head. `heard`: the server may have acted on it, whatever comes back.
async fn call(url: &Url, tls: Config, request: &str, heard: &mut bool) -> Result<(String, String), String> {
    let host = url.host_str().unwrap_or_default();
    let tcp = tokio::net::TcpStream::connect((host, url.port_or_known_default().unwrap_or(443))).await;
    let tcp = tcp.map_err(|e| format!("no connection: {e}"))?;
    let connected = s2n_tls_tokio::TlsConnector::new(tls).connect(host, tcp).await;
    let mut server = connected.map_err(|e| format!("TLS: {e}"))?;
    *heard = true;
    server.write_all(request.as_bytes()).await.map_err(|e| e.to_string())?;
    server.flush().await.map_err(|e| e.to_string())?;
    let mut answer = Vec::with_capacity(4096);
    loop {
        let read = server.read_buf(&mut answer).await;
        if let Some((head, said)) = String::from_utf8_lossy(&answer).split_once("\r\n\r\n") {
            let status = head.split_whitespace().nth(1).unwrap_or_default().to_string();
            return Ok((status, said.chars().filter(|c| !c.is_control()).take(300).collect()));
        }
        return Err(match (read, server.as_ref().alert()) {
            (Ok(1..), _) if answer.len() < MAX_HEAD => continue,
            // About our certificate, mostly: UnknownCA, CertificateRevoked. Without it nothing is done. (0 only ends
            // the connection.)
            (_, Some(alert @ 1..)) => {
                *heard = false;
                format!("TLS alert {:?}", rustls::AlertDescription::from(alert))
            }
            (Err(e), _) => e.to_string(),
            (Ok(_), _) => "no HTTP answer".into(),
        });
    }
}
