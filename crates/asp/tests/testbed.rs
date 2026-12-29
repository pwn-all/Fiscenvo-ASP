//! `fiscenvo-asp testbed-send` (docs/TESTBED.md) between two services: ours, and one in the place of the Peppol
//! Testbed, which ours finds through the SML's DNS and its SMP. Needs DATABASE_URL_TEST (an asp_test_* database);
//! skipped otherwise.
mod common;
#[path = "common/dns.rs"]
mod dns;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use common::fault::{Proxy, addr_of};
use common::*;
use dns::*;
use fiscenvo_asp::config::{Config, Directory, RevocationMethod, Service, Stage};
use fiscenvo_asp::{AppState, cli, rules, spec};
use peppol::as4::{self, Limits};
use peppol::cert::Credentials;
use peppol::sbdh::{self, Header};
use peppol::testpki::TestCa;
use sha2::Digest;

/// The participant that we enrolled, and that of the Testbed.
const OURS: &str = NO_SELLER;
const TESTBED: &str = AT_BUYER;
/// Another one of the Testbed, whose access point has a revoked certificate.
const REVOKED: &str = "9914:ATU87654321";
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(600);

struct Two {
    here: Env,
    there: Env,
    /// The envelopes that reached the other side, as they were in the messages.
    got: Arc<Mutex<Vec<Vec<u8>>>>,
    /// Its answers come as a MIME message with one part, which AS4 allows as well.
    in_mime: Arc<AtomicBool>,
    /// The way to the SMP of [`TESTBED`], that of [`REVOKED`], and the certificate that this one names.
    smp: Proxy,
    revoked_smp: String,
    revoked: peppol::cert::Cert,
    dir: PathBuf,
}

/// In front of the other access point: keeps the envelope and passes the message on.
#[derive(Clone)]
struct Door {
    creds: Arc<Credentials>,
    to: String,
    got: Arc<Mutex<Vec<Vec<u8>>>>,
    in_mime: Arc<AtomicBool>,
}

async fn door(State(d): State<Door>, headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    let kind = headers["content-type"].to_str().unwrap().to_string();
    let inbound = as4::receive(&kind, &body, &d.creds, &|_| Ok(()), Limits::default()).unwrap();
    d.got.lock().unwrap().push(inbound.sbd);
    let res = reqwest::Client::new().post(&d.to).header("Content-Type", kind).body(body).send().await.unwrap();
    let (status, kind, answer) = (res.status(), res.headers()["content-type"].clone(), res.bytes().await.unwrap());
    if !d.in_mime.load(Ordering::Relaxed) {
        return (status, [("content-type", kind)], answer);
    }
    let head = format!("--part\r\nContent-Type: {}\r\n\r\n", kind.to_str().unwrap());
    let kind = "multipart/related; type=\"application/soap+xml\"; boundary=part".parse().unwrap();
    (status, [("content-type", kind)], [head.as_bytes(), &answer, b"\r\n--part--\r\n"].concat().into())
}

async fn two(schema: &str) -> Option<Two> {
    let (ap_ca, smp_ca) = (TestCa::new("Test Peppol AP CA"), TestCa::new("Test Peppol SMP CA"));
    let (crl_l, crl) = bind().await;
    let (ap_list, smp_list) = (ap_ca.crl(&[66]), smp_ca.crl(&[]));
    let lists =
        Router::new().route("/ap.crl", get(async move || ap_list)).route("/smp.crl", get(async move || smp_list));
    serve(crl_l, lists);
    let (ap_crl, smp_crl) = (format!("{crl}/ap.crl"), format!("{crl}/smp.crl"));
    let (cert, key) = ap_ca.issue_with("POP000002", 2, Some(&ap_crl), None);
    let (revoked, _) = ap_ca.issue_with("POP000002", 66, Some(&ap_crl), None);
    let (smp_cert, smp_key) = smp_ca.issue_with("POP000002", 3, Some(&smp_crl), None);

    let ((door_l, door_url), (smp_l, smp_url), (bad_l, bad_url)) = (bind().await, bind().await, bind().await);
    let stand_in = international().await;
    let there = setup_with(&format!("{schema}_there"), |c| {
        stand_in(c);
        if RULES.get().is_some() {
            c.validator_url = None;
        }
        (c.ap_cert_pem, c.ap_key_pem) = (cert, Some(key));
        (c.smp_cert_pem, c.smp_key_pem) = (Some(smp_cert), Some(smp_key));
        c.ap_public_url = format!("{door_url}/as4");
        c.smp_public_url = Some(smp_url.clone());
        // As by default, and time for a debug build to run the official rules on 10 MB.
        c.max_document_bytes = 20 << 20;
        c.request_timeout = PATIENCE;
    })
    .await?;
    let (client, _) = there.client("Testbed", ALL).await;
    for p in [TESTBED, REVOKED] {
        there.registered(client, p).await;
    }
    sqlx::query("UPDATE participants SET specifications = '{bis-billing-3}'").execute(&there.st.db).await.unwrap();
    let (got, in_mime): (Arc<Mutex<Vec<Vec<u8>>>>, Arc<AtomicBool>) = Default::default();
    let creds = there.st.ap_creds().unwrap();
    let d = Door { creds, to: there.as4.clone(), got: got.clone(), in_mime: in_mime.clone() };
    serve(door_l, Router::new().route("/as4", post(door)).layer(DefaultBodyLimit::disable()).with_state(d));
    serve(smp_l, fiscenvo_asp::ap::smp_router(there.st.clone()));
    let cfg = Config { ap_cert_pem: revoked.clone(), ap_key_pem: None, ..(*there.st.cfg).clone() };
    let bad = AppState::build(cfg, Service::Smp, there.st.db.clone(), there.st.db.clone()).unwrap();
    serve(bad_l, fiscenvo_asp::ap::smp_router(bad));

    let smp = Proxy::to(&smp_url).await;
    let zone: Zone = Default::default();
    zone.lock().unwrap().extend([(bdxl(TESTBED), smp.url()), (bdxl(REVOKED), bad_url.clone())]);
    let dns_addr = dns(zone).await;
    let here = setup_with(&format!("{schema}_here"), |c| {
        c.directory = Directory::Sml { zone: ZONE.into() };
        c.dns_servers = vec![dns_addr];
        c.ap_trust_roots_pem = Some(ap_ca.pem.clone());
        c.smp_trust_roots_pem = Some(smp_ca.pem.clone());
        c.trust_any = false;
        c.revocation_check = true;
        c.cluster.revocation_methods = vec![RevocationMethod::Crl];
        c.http_timeout = PATIENCE;
    })
    .await?;
    let dir = std::env::temp_dir().join(format!("asp-testbed-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let revoked = peppol::cert::Cert::from_pem(&revoked).unwrap();
    Some(Two { here, there, got, in_mime, smp, revoked_smp: bad_url, revoked, dir })
}

impl Drop for Two {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Two {
    fn file(&self, name: &str, content: &[u8]) -> String {
        let path = self.dir.join(name);
        std::fs::write(&path, content).unwrap();
        path.to_string_lossy().into_owned()
    }

    async fn send(&self, args: &[&str]) -> Result<(), String> {
        cli::command(&self.here.st, "testbed-send", &args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).await
    }

    /// The folders of evidence in the order of sending: the files of each.
    fn evidence(&self) -> Vec<BTreeMap<String, Vec<u8>>> {
        let paths = |dir: &Path| -> Vec<PathBuf> {
            let mut all: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
            all.sort();
            all
        };
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        let files = |dir: &PathBuf| paths(dir).iter().map(|p| (name(p), std::fs::read(p).unwrap())).collect();
        paths(&self.dir.join("evidence")).iter().map(files).collect()
    }

    fn evidence_dir(&self) -> String {
        self.dir.join("evidence").to_string_lossy().into_owned()
    }
}

/// The value of a line of `summary.txt`.
fn said(kept: &BTreeMap<String, Vec<u8>>, what: &str) -> String {
    let summary = String::from_utf8(kept["summary.txt"].clone()).unwrap();
    let line = summary.lines().find_map(|l| l.strip_prefix(what)).unwrap_or_else(|| panic!("{what}: {summary}"));
    line.trim().to_string()
}

fn wrapped(instance: &str, to: &str, xml: &str) -> String {
    let bis = spec::parse_list(["bis-billing-3"].into_iter()).unwrap()[0];
    let (document_type, process) = bis.document_type(fiscenvo_asp::ubl::Kind::Invoice, false).unwrap();
    sbdh::wrap(&Header { document_type, process, ..invoice_header(OURS, to, instance) }, xml)
}

/// An envelope with what nobody who wrote it anew would keep: its line ends, indentation, comment and declaration.
fn envelope(n: u32, to: &str) -> Vec<u8> {
    let sbd = wrapped(&format!("PGD000001-{n}"), to, &bis_invoice(n, OURS, to));
    let sbd = sbd.replacen("\"UTF-8\"?>\n", "\"UTF-8\" standalone=\"no\"?>\r\n<!-- of the Testbed -->\r\n", 1);
    sbd.replace("><", ">\r\n   <").trim_end().into()
}

/// A ZIP as Java writes one: checksum and sizes stand behind each file and in the directory, not before the file.
fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let le = |v: usize, n: usize| v.to_le_bytes()[..n].to_vec();
    let (mut out, mut directory) = (vec![], vec![]);
    for (name, content) in files {
        let mut packed = flate2::write::DeflateEncoder::new(vec![], Default::default());
        packed.write_all(content).unwrap();
        let packed = packed.finish().unwrap();
        let mut crc = flate2::Crc::new();
        crc.update(content);
        let sizes = [le(crc.sum() as usize, 4), le(packed.len(), 4), le(content.len(), 4)].concat();
        // Version 2.0, sizes behind the data, deflated, no date.
        let form = [le(20, 2), le(8, 2), le(8, 2), le(0, 4)].concat();
        let (at, len, name) = (le(out.len(), 4), le(name.len(), 2), name.as_bytes());
        out.extend([b"PK\x03\x04", &form[..], &[0; 12], &len, &[0; 2], name, &packed, b"PK\x07\x08", &sizes].concat());
        directory.extend([b"PK\x01\x02\x14\0", &form[..], &sizes, &len, &[0; 12], &at, name].concat());
    }
    let (n, at) = (le(files.len(), 2), le(out.len(), 4));
    out.extend_from_slice(&directory);
    out.extend([b"PK\x05\x06\0\0\0\0", &n[..], &n, &le(directory.len(), 4), &at, &[0; 2]].concat());
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_testbeds_envelope_arrives_byte_for_byte_and_the_evidence_is_kept() {
    let t = need_db!(two("tb_send").await);
    let sbd = envelope(1, TESTBED);
    t.send(&[&t.file("PGD000001-151.xml", &sbd), &t.evidence_dir()]).await.unwrap();
    assert_eq!(*t.got.lock().unwrap(), std::slice::from_ref(&sbd), "byte for byte");
    let stored = "SELECT count(*) FROM documents WHERE state = 'validated' AND sbdh_instance_id = 'PGD000001-1'";
    assert_eq!(t.there.count(stored).await, 1, "and taken for what it is");

    let [kept] = &t.evidence()[..] else { panic!("one folder") };
    let names: Vec<_> = kept.keys().map(String::as_str).collect();
    assert_eq!(names, ["access-point.cer", "envelope.xml", "receipt.xml", "summary.txt"]);
    assert_eq!((&kept["envelope.xml"], &kept["access-point.cer"]), (&sbd, &t.there.st.ap_cert.der));
    assert!(said(kept, "sha256").starts_with(&fiscenvo_asp::crypto::hex(&sha2::Sha256::digest(&sbd))));
    let receipt = std::str::from_utf8(&kept["receipt.xml"]).unwrap();
    as4::verify_receipt_soap(receipt, Some(&said(kept, "message id")), None, &t.there.st.ap_cert).unwrap();
    assert!(said(kept, "receiver").ends_with(TESTBED) && said(kept, "certificate").contains("POP000002"));
    assert_eq!(
        (said(kept, "access point"), said(kept, "result")),
        (t.there.st.cfg.ap_public_url.clone(), "receipt".into())
    );
}

/// The Testbed's case TC2A.4: three files, "in the same sequence as their naming suggests", the second for an access
/// point with a revoked certificate. (The name of the last one leads out of the evidence directory, and has two lines.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zip_goes_in_the_order_of_its_names_and_nothing_to_a_revoked_certificate() {
    let t = need_db!(two("tb_zip").await);
    let sbd = [envelope(1, TESTBED), envelope(2, REVOKED), envelope(3, TESTBED)];
    let names = ["TestFile_001__BISv3_Invoice.xml", "TestFile_002__BISv3_Invoice.xml", "a/../../../TestFile_003\n.xml"];
    let file = |n: usize| (names[n], &sbd[n][..]);
    let zip = zip(&[file(2), ("folder/", b""), file(0), file(1)]);
    let ended = t.send(&[&t.file("files.zip", &zip), &t.evidence_dir()]).await;
    assert_eq!(ended.unwrap_err(), "1 of 3 files without a receipt");
    assert_eq!(*t.got.lock().unwrap(), [sbd[0].clone(), sbd[2].clone()]);

    let [first, second, third] = &t.evidence()[..] else { panic!("a folder for each") };
    assert!(first.contains_key("receipt.xml") && third.contains_key("receipt.xml"));
    let kept: Vec<_> = second.keys().map(String::as_str).collect();
    assert_eq!(kept, ["access-point.cer", "envelope.xml", "summary.txt"]);
    assert_eq!((&second["envelope.xml"], &second["access-point.cer"]), (&sbd[1], &t.revoked.der));
    let result = said(second, "result");
    assert!(result.starts_with("not sent: the access point's certificate: ") && result.contains("revoked"), "{result}");
    assert_eq!((said(second, "file"), said(third, "file")), (names[1].into(), names[2].replace('\n', " ")));

    // The SMP of the first receiver names that certificate too now: what it said a moment ago does not count.
    sqlx::query("DELETE FROM shared_cache WHERE key LIKE 'smpserve:%'").execute(&t.there.st.db).await.unwrap();
    *t.smp.upstreams.lock().unwrap() = vec![addr_of(&t.revoked_smp)];
    t.smp.cut();
    assert!(t.send(&[&t.file("fourth.xml", &envelope(4, TESTBED)), &t.evidence_dir()]).await.is_err());
    assert_eq!(t.got.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_is_kept_and_what_is_no_envelope_is_not_sent() {
    let t = need_db!(two("tb_refused").await);
    let dir = t.evidence_dir();
    t.send(&[&t.file("first.xml", &envelope(1, TESTBED)), &dir]).await.unwrap();
    // The other side knows this instance identifier, for another document.
    let again = String::from_utf8(envelope(1, TESTBED)).unwrap().replace(">NO-1<", ">NO-2<");
    let ended = t.send(&[&t.file("second.xml", again.as_bytes()), &dir]).await;
    assert_eq!(ended.unwrap_err(), "1 of 1 files without a receipt");
    let refused = &t.evidence()[1];
    assert!(!refused.contains_key("receipt.xml"));
    let answer = std::str::from_utf8(&refused["refusal.xml"]).unwrap();
    assert!(answer.contains("errorCode=\"EBMS:0003\"") && answer.contains("<ds:Signature "), "{answer}");
    let result = said(refused, "result");
    assert!(result.starts_with("refused: EBMS:0003 this SBDH InstanceIdentifier was already used"), "{result}");

    // Not an envelope; an envelope that was to be changed; a damaged archive; nobody of that name.
    let mut damaged = zip(&[("a.xml", &envelope(4, TESTBED))]);
    damaged[60] ^= 1;
    let stranger = envelope(5, "9914:ATU11111111");
    for (name, content, more) in [
        ("invoice.xml", bis_invoice(3, OURS, TESTBED).as_bytes(), &[][..]),
        ("envelope.xml", &envelope(3, TESTBED), &["PGD000001-9"]),
        ("damaged.zip", &damaged, &[]),
        ("empty.zip", &zip(&[]), &[]),
        ("stranger.xml", &stranger, &[]),
    ] {
        let file = t.file(name, content);
        assert!(t.send(&[&[file.as_str(), &dir], more].concat()).await.is_err(), "{name}");
    }
    assert_eq!(t.got.lock().unwrap().len(), 2);
    let kept = t.evidence();
    assert_eq!(kept.len(), 3, "only the stranger's envelope could have been sent");
    assert!(said(&kept[2], "result").contains("not registered in the Peppol SML"));
}

/// An XML parser, or whoever checks the receipt, could do nothing with a MIME message of that name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receipt_and_a_refusal_are_kept_as_xml_whatever_they_came_in() {
    let t = need_db!(two("tb_mime").await);
    t.in_mime.store(true, Ordering::Relaxed);
    t.send(&[&t.file("first.xml", &envelope(1, TESTBED)), &t.evidence_dir()]).await.unwrap();
    let again = String::from_utf8(envelope(1, TESTBED)).unwrap().replace(">NO-1<", ">NO-2<");
    t.send(&[&t.file("second.xml", again.as_bytes()), &t.evidence_dir()]).await.unwrap_err();
    let [taken, refused] = &t.evidence()[..] else { panic!("a folder for each") };
    let text = |kept: &BTreeMap<String, Vec<u8>>, file: &str| String::from_utf8(kept[file].clone()).unwrap();
    as4::verify_receipt_soap(&text(taken, "receipt.xml"), Some(&said(taken, "message id")), None, &t.there.st.ap_cert)
        .unwrap();
    for (kept, file) in [(taken, "receipt.xml"), (refused, "refusal.xml")] {
        let soap = text(kept, file);
        peppol::xml::Document::parse(&soap).unwrap_or_else(|e| panic!("{file}: {e}"));
        let came = text(kept, "answer.txt");
        assert!(came.starts_with("--part\r\n") && came.contains(&soap), "{file} and the answer as it came: {came}");
    }
    assert!(said(refused, "result").starts_with("refused: EBMS:0003"));
}

/// Neither a file nor an archive is read beyond what the command sends, whatever its size is, and a report that its
/// envelope makes too large is not sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_too_large_is_not_read_to_its_end() {
    const MOST: u64 = 100 * 1024 * 1024;
    let env = need_db!(setup_with("tb_bound", |c| c.peppol_reporting_receiver = "0242:000773".into()).await);
    let dir = std::env::temp_dir().join(format!("asp-testbed-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let send =
        async |file: &str| cli::command(&env.st, "testbed-send", &[path(file), path("evidence")]).await.unwrap_err();
    for (name, begins) in [("envelope.xml", "<"), ("files.zip", "PK")] {
        // (Sparse: it takes no room. Nobody could read a terabyte.)
        std::fs::write(path(name), begins).unwrap();
        std::fs::File::options().write(true).open(path(name)).unwrap().set_len(1 << 40).unwrap();
        let refused = send(name).await;
        assert_eq!(refused, format!("{}: larger than {MOST} bytes", path(name)));
    }
    let (_, eusr) = fiscenvo_asp::peppol_reporting::build(&env.st, "2026-11").await.unwrap();
    let mut eusr = eusr.into_bytes();
    eusr.resize(MOST as usize, b'\n');
    std::fs::write(path("eusr.xml"), eusr).unwrap();
    assert_eq!(send("eusr.xml").await, "1 of 1 files without a receipt");
    assert!(env.c5.received.lock().unwrap().is_empty() && !dir.join("evidence").exists(), "it was not built");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_refuses_the_command() {
    let mut t = need_db!(two("tb_production").await);
    t.here.st.cfg = Arc::new(Config { stage: Stage::Production, ..(*t.here.st.cfg).clone() });
    let ended = t.send(&[&t.file("PGD000001-151.xml", &envelope(1, TESTBED)), &t.evidence_dir()]).await;
    assert!(ended.unwrap_err().contains("PEPPOL_STAGE=test only"));
    assert!(t.got.lock().unwrap().is_empty() && !Path::new(&t.evidence_dir()).exists());
}

/// The Testbed's reporting suite names the instance identifier that it waits for; all else is the monthly job's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_goes_in_the_envelope_of_the_monthly_job() {
    // The fake corner 5 keeps the envelopes that it gets.
    let env = need_db!(setup_with("tb_report", |c| c.peppol_reporting_receiver = "0242:000773".into()).await);
    let id = uuid::Uuid::new_v4();
    let period = "INSERT INTO peppol_reports (id, period) VALUES ($1, '2026-11')";
    sqlx::query(period).bind(id).execute(&env.st.db).await.unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, id, 0).await.unwrap();
    env.until("the month's reports", async || env.c5.received.lock().unwrap().len() == 2).await;

    let dir = std::env::temp_dir().join(format!("asp-testbed-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let (tsr, eusr) = fiscenvo_asp::peppol_reporting::build(&env.st, "2026-11").await.unwrap();
    for (name, xml) in [("tsr.xml", &tsr), ("eusr.xml", &eusr)] {
        std::fs::write(path(name), xml).unwrap();
        let args = [path(name), path("evidence"), "PGD000001-211-20230509T111042".into()];
        cli::command(&env.st, "testbed-send", &args).await.unwrap();
    }
    let got = env.c5.received.lock().unwrap().clone();
    for (theirs, ours) in got[..2].iter().zip(&got[2..]) {
        let (job, _) = sbdh::parse(theirs).unwrap();
        let (h, _) = sbdh::parse(ours).unwrap();
        assert_eq!(h.instance_id, "PGD000001-211-20230509T111042");
        assert_eq!(ours.replace(&h.instance_id, &job.instance_id).replace(&h.created, &job.created), *theirs);
    }
    // One of another version is not what our envelope says.
    std::fs::write(path("old.xml"), eusr.replace("statistics-report:1.1\"", "statistics-report:1.0\"")).unwrap();
    assert!(cli::command(&env.st, "testbed-send", &[path("old.xml"), path("evidence")]).await.is_err());
    assert_eq!(env.c5.received.lock().unwrap().len(), 4);
}

/// Indented by two blanks, as most software writes XML.
fn indented(xml: &str) -> String {
    let (mut out, mut depth) = (String::with_capacity(2 * xml.len()), 0);
    for part in xml.split_inclusive('>') {
        let tag = &part[part.rfind('<').unwrap()..];
        depth -= usize::from(tag.starts_with("</"));
        if tag.len() == part.len() && !out.is_empty() {
            out.push('\n');
            out.push_str(&"  ".repeat(depth));
        }
        out.push_str(part);
        depth += usize::from(!tag.starts_with("</"));
    }
    out
}

/// The Testbed's large files (TC2A.5B and TC2A.6): 10 MB, whatever fills them. Lines are what the parser and the rules
/// have most work with, a scanned document what the network has most to carry of.
async fn ten_megabytes_go_through(schema: &str) {
    use base64::Engine;
    const SIZE: usize = 10_000_000;
    let t = need_db!(two(schema).await);
    let one = bis_invoice(1, OURS, TESTBED);
    let (head, line) = one.split_at(one.find("<cac:InvoiceLine>").unwrap());
    let line = line.trim_end_matches("</Invoice>");
    let n = SIZE / (indented(&format!("<a>{line}</a>")).len() - 7);
    let lines: String = (1..=n).map(|i| line.replacen("<cbc:ID>1<", &format!("<cbc:ID>{i}<"), 1)).collect();
    let by_lines = indented(&format!("{}{lines}</Invoice>", head.replace("100.00", &format!("{n}00.00"))));
    let noise: Vec<u8> = (0..SIZE / 4 * 3 / 32).flat_map(|_| fiscenvo_asp::crypto::random_bytes::<32>()).collect();
    let scan = base64::engine::general_purpose::STANDARD.encode(noise);
    let reference = "</cbc:BuyerReference>";
    let by_scan = bis_invoice(2, OURS, TESTBED).replace(
        reference,
        &format!(
            "{reference}<cac:AdditionalDocumentReference><cbc:ID>scan</cbc:ID><cac:Attachment>\
             <cbc:EmbeddedDocumentBinaryObject mimeCode=\"application/pdf\" filename=\"scan.pdf\">{scan}\
             </cbc:EmbeddedDocumentBinaryObject>\
             </cac:Attachment></cac:AdditionalDocumentReference>"
        ),
    );
    for (instance, xml) in [("PGD000001-lines", by_lines), ("PGD000001-scan", by_scan)] {
        assert!(xml.len().abs_diff(SIZE) < SIZE / 50, "{instance}: {} bytes", xml.len());
        let sbd = wrapped(instance, TESTBED, &xml);
        let packed = zip(&[(instance, sbd.as_bytes())]);
        let started = std::time::Instant::now();
        t.send(&[&t.file(&format!("{instance}.zip"), &packed), &t.evidence_dir()]).await.unwrap();
        println!("{instance}: {} bytes, {:?}", sbd.len(), started.elapsed());
        assert!(t.got.lock().unwrap().pop().unwrap() == sbd.as_bytes(), "{instance}: byte for byte");
        let stored =
            format!("SELECT count(*) FROM documents WHERE state = 'validated' AND sbdh_instance_id = '{instance}'");
        assert_eq!(t.there.count(&stored).await, 1, "{instance}: valid");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_file_goes_through() {
    ten_megabytes_go_through("tb_large").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "downloads the official rules; run explicitly"]
async fn a_large_file_goes_through_under_the_official_rules() {
    let db = need_db!(db("tb_rules").await);
    let bis = spec::parse_list(["bis-billing-3"].into_iter()).unwrap();
    rules::fetch(&db, &reqwest::Client::new(), &bis).await.unwrap();
    let _ = RULES.set(Arc::new(rules::load(&db, &bis).await.unwrap()));
    ten_megabytes_go_through("tb_large_official").await;
}
