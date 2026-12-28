//! The official rules as this service runs them (`asp::rules`) against Saxon-HE, the reference engine, on the same
//! stylesheets: for each specification and each release, one valid document and every one-step damage of it. The same
//! rules must refuse it, the same ones warn, and each at the same element.
//! Needs java and network on first run: `cargo test -p fiscenvo-asp --test official_rules -- --ignored`.
//! That the stylesheets are the publishers' own: scripts/compare-rules.py.
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::samples::{SAMPLES, SLOVAK, Sample};
use common::*;
use fiscenvo_asp::ubl::{self, Kind};
use fiscenvo_asp::{corner5, rules, spec, tdd};
use serde_json::json;
use sha2::Digest as _;

fn cache() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cache/official")
}

fn run(c: &mut Command) -> std::process::Output {
    c.output().unwrap_or_else(|e| panic!("{c:?}: {e}"))
}

/// A file of the cache, fetched when missing; `rules::compile` checks the archives' sums, this Saxon's.
fn cached(name: &str, url: &str) -> Vec<u8> {
    let file = cache().join(name);
    if !file.exists() {
        std::fs::create_dir_all(cache()).unwrap();
        // (A name of its own: several tests may miss the same file at once.)
        let part = cache().join(format!("{name}.{}", uuid::Uuid::new_v4()));
        let out = run(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(&part).arg(url));
        assert!(out.status.success(), "{url}: {}", String::from_utf8_lossy(&out.stderr));
        std::fs::rename(part, &file).unwrap();
    }
    std::fs::read(file).unwrap()
}

/// Every document one step away from `xml`: each leaf removed, blank, of another value; each attribute replaced or
/// removed; each group removed or doubled.
fn damaged(xml: &str) -> Vec<String> {
    let mut out = vec![];
    let mut open: Vec<usize> = vec![];
    let mut at = 0;
    while let Some(start) = xml[at..].find('<').map(|i| at + i) {
        let end = start + xml[start..].find('>').unwrap() + 1;
        let tag = &xml[start..end];
        if !tag.starts_with("</") {
            let body = end + xml[end..].find('<').unwrap();
            if let Some(eq) = tag.find(" schemeID=\"").or(tag.find(" currencyID=\"")).or(tag.find(" unitCode=\"")) {
                let value = start + eq + tag[eq..].find('"').unwrap() + 1;
                for v in ["ZZ", "", "0088"] {
                    out.push(format!("{}{v}{}", &xml[..value], &xml[end - 2..]));
                }
                out.push(format!("{}{}", &xml[..start + eq], &xml[end - 1..]));
            }
            if body > end {
                let text = &xml[end..body];
                for v in [
                    "",
                    "ZZ",
                    "0",
                    "-1",
                    "1.005",
                    "2026-02-30",
                    "E",
                    "AE",
                    "NO",
                    &format!("  {text} "),
                    &format!("{text}1"),
                ] {
                    out.push(format!("{}{v}{}", &xml[..end], &xml[body..]));
                }
            }
            open.push(start);
        } else {
            let from = open.pop().unwrap();
            if !open.is_empty() {
                out.push(format!("{}{}", &xml[..from], &xml[end..]));
                out.push(format!("{}{}", &xml[..end], &xml[from..]));
            }
        }
        at = end;
    }
    out
}

/// The rules that a document breaks, each with whether that refuses it, and the first element in which it does: the
/// name and the number of each step to it.
type Broken = BTreeMap<(String, bool), Vec<(String, usize)>>;

/// The steps of a place as we write it (`/Invoice/cac:Party[2]`) or as the stylesheets do
/// (`/*:Invoice[namespace-uri()='…'][1]/*:Party[namespace-uri()='…'][2]`).
fn steps(place: &str) -> Vec<(String, usize)> {
    let step = |s: &str| {
        let name = s.split('[').next().unwrap().rsplit(':').next().unwrap();
        (name.to_string(), s.rsplit('[').next().unwrap().trim_end_matches(']').parse().unwrap_or(1))
    };
    place.split('/').skip(1).map(step).collect()
}

/// What Saxon-HE finds in each file of `dir`; None for a file on which a stylesheet stopped.
fn saxon(sheets: &[PathBuf], dir: &Path) -> BTreeMap<String, Option<Broken>> {
    let mut found: BTreeMap<String, Option<Broken>> = std::fs::read_dir(dir)
        .unwrap()
        .map(|f| (f.unwrap().file_name().into_string().unwrap(), Some(Broken::new())))
        .collect();
    let out = dir.with_extension("svrl");
    for sheet in sheets {
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        let ran = run(Command::new("java").args(["-Xmx512m", "-jar"]).arg(cache().join("saxon.jar")).args([
            format!("-s:{}", dir.display()),
            format!("-xsl:{}", sheet.display()),
            format!("-o:{}", out.display()),
        ]));
        let log = String::from_utf8_lossy(&ran.stderr);
        assert!(ran.status.success() || log.contains("While processing "), "{log}");
        let stopped: BTreeSet<&str> = log
            .lines()
            .filter_map(|l| l.strip_prefix("While processing ")?.split(".xml:").next()?.rsplit('/').next())
            .collect();
        for (name, rules) in &mut found {
            if stopped.contains(name.trim_end_matches(".xml")) {
                *rules = None;
            }
            let Some(rules) = rules else { continue };
            let report = std::fs::read_to_string(out.join(name)).unwrap();
            for tag in report.split("<svrl:").filter_map(|hit| hit.split('>').next()) {
                if !(tag.starts_with("failed-assert ") || tag.starts_with("successful-report ")) {
                    continue;
                }
                let get = |k: &str| tag.split(&format!(" {k}=\"")).nth(1).map(|v| v.split('"').next().unwrap());
                let severity = get("flag").or(get("role"));
                if severity != Some("information") {
                    let rule = (get("id").unwrap_or("?").to_string(), severity != Some("warning"));
                    rules.entry(rule).or_insert_with(|| steps(get("location").unwrap()));
                }
            }
        }
    }
    found
}

/// The rules of every specification with a sample.
fn loaded() -> rules::Rules {
    let all = specifications();
    let archives = rules::archives(&all);
    let jars = archives.iter().map(|(sum, a)| (*sum, cached(a.url().rsplit('/').next().unwrap(), &a.url()))).collect();
    let loaded = rules::compile(&jars, &all).unwrap();
    assert!(loaded.has_all(&all));
    loaded
}

fn specifications() -> Vec<&'static spec::Spec> {
    spec::parse_list(SAMPLES.iter().filter(|s| !s.self_billed).map(|s| s.spec)).unwrap()
}

/// Every specification, as its country's companies use it: registered with nothing but their number and country,
/// accepted by the official rules on both sides, delivered; a damaged document is refused by them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "downloads the official rules; run explicitly"]
async fn every_country_exchanges_its_documents() {
    let _ = RULES.set(std::sync::Arc::new(tokio::task::spawn_blocking(loaded).await.unwrap()));
    let env = setup_with("official_countries", |c| {
        c.specifications = specifications();
        c.country = "NO".into();
        c.c5.insert("OM", "0242:000773".into());
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for p in SAMPLES.iter().flat_map(|s| [&s.seller, &s.buyer]) {
            peers[p.endpoint] = peers[BUYER].clone();
        }
        std::fs::write(path, peers.to_string()).unwrap();
    });
    let env = need_db!(env.await);
    let mut sent = 0;
    for (i, s) in SAMPLES.iter().enumerate() {
        // Accounts of one identifier each, as `participants` has it once.
        sqlx::query("UPDATE participants SET status = 'deleted'").execute(&env.st.db).await.unwrap();
        let (_, key) = env.client(s.spec, ALL).await;
        for p in [&s.seller, &s.buyer] {
            let mut body = json!({ "identifier": p.endpoint, "name": "n" });
            if p.country != "NO" {
                body["country"] = p.country.into();
            }
            if matches!(p.country, "MY" | "SG") {
                body["tax_id"] = "exempt".into();
            }
            // The default for an EU country is BIS Billing 3.
            let preset = fiscenvo_asp::country::of(p.country).unwrap().specifications;
            if !preset.contains(&s.spec) {
                body["specifications"] = json!([s.spec]);
            }
            let (code, v) = env.pcall(&key, reqwest::Method::POST, "/v1/participants", body).await;
            assert_eq!(code, 201, "{}: {v}", s.spec);
            assert!(v["specifications"].as_array().unwrap().contains(&json!(s.spec)), "{v}");
            assert_eq!(v["country"], p.country);
        }
        sqlx::query("UPDATE participants SET status = 'registered' WHERE status = 'unverified'")
            .execute(&env.st.db)
            .await
            .unwrap();
        for (k, kind) in [Kind::Invoice, Kind::CreditNote].into_iter().enumerate() {
            let Some(xml) = s.document(kind, (10 * i + k) as u32) else { continue };
            let (code, v) = env.submit(&key, &xml, None).await;
            let fta = if s.spec == "pint-om" { "pending" } else { "not_required" };
            assert_eq!((code, v["fta_state"].as_str()), (202, Some(fta)), "{}: {v}", s.spec);
            sent += 1;
            let unpaid = xml.replace(
                "<cbc:PayableAmount",
                "<cbc:PayableRoundingAmount currencyID=\"XXX\">1</cbc:PayableRoundingAmount><cbc:PayableAmount",
            );
            let (code, v) = env.submit(&key, &unpaid, None).await;
            assert_eq!(code, 422, "{}: {v}", s.spec);
            assert!(!v["errors"][0]["rule"].as_str().unwrap().starts_with("asp-"), "an official rule: {v}");
        }
        env.until("delivered", async || {
            env.count("SELECT count(*) FROM documents WHERE direction = 'inbound' AND state = 'validated'").await
                == sent
        })
        .await;
    }
    let refused = "SELECT count(*) FROM documents WHERE direction = 'inbound' AND state <> 'validated'";
    assert_eq!((sent, env.count(refused).await), (27, 0));
    // Oman's four are reported from both sides.
    env.until("reported", async || {
        env.count("SELECT count(*) FROM documents WHERE fta_state = 'accepted' AND doctype LIKE '%@om-1%'").await == 8
    })
    .await;
}

/// The reports of Oman and Slovakia under the authorities' own rules, which must see what is wrong with a damaged one.
#[test]
#[ignore = "downloads the official rules and runs Java (Saxon); run explicitly"]
fn reports_satisfy_the_rules_of_oman_and_slovakia() {
    cached("saxon.jar", "https://repo1.maven.org/maven2/net/sf/saxon/Saxon-HE/10.9/Saxon-HE-10.9.jar");
    let name = "phive-rules-peppol-taxdata-5.1.4.jar";
    let url = "https://repo1.maven.org/maven2/com/helger/phive/rules/phive-rules-peppol-taxdata/5.1.4/";
    let jar = cached(name, &format!("{url}{name}"));
    let sum: String = sha2::Sha256::digest(&jar).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(sum, "b87b3e4d0470b135deb586fcc18e8cdf25adefd428916514889a2396253d926c");
    let tmp = std::env::temp_dir().join(format!("asp-official-reports-{}", std::process::id()));
    let omani: Vec<&Sample> = SAMPLES.iter().filter(|s| s.spec == "pint-om").collect();
    for (country, samples, sheets) in [
        ("OM", omani, vec!["om/1.0.1/peppol-om-tdd.xslt"]),
        (
            "SK",
            vec![&SLOVAK],
            vec![
                "sk/1.1.0/Peppol-Slovak Republic-TDD.xslt",
                "sk/1.1.0/CEN-EN16931-UBL.xslt",
                "sk/1.1.0/PEPPOL-EN16931-UBL.xslt",
            ],
        ),
    ] {
        let extracted = |path: &str| {
            let to = tmp.join("sheets").join(path);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            let entry = format!("external/schematron/tdd/{path}");
            let out = run(Command::new("unzip").arg("-p").arg(cache().join(name)).arg(entry));
            assert!(out.status.success(), "{path}");
            std::fs::write(&to, out.stdout).unwrap();
            to
        };
        let sheets: Vec<PathBuf> = sheets.into_iter().map(extracted).collect();
        let dir = tmp.join(country);
        std::fs::create_dir_all(&dir).unwrap();
        let a = corner5::AUTHORITIES.iter().find(|a| a.country == country).unwrap();
        for (i, s) in samples.iter().enumerate() {
            for (kind, name) in [(Kind::Invoice, "invoice"), (Kind::CreditNote, "creditnote")] {
                let xml = s.document(kind, 1).unwrap();
                let source = peppol::xml::Document::parse(&xml).unwrap();
                let parsed = ubl::parse(&xml).unwrap().0;
                let both = [(tdd::Role::Sender, "S"), (tdd::Role::Sender, "R"), (tdd::Role::Sender, a.withdraw)];
                let receiver = (country == "OM").then_some((tdd::Role::Receiver, "S"));
                for (n, (role, type_code)) in both.into_iter().chain(receiver).enumerate() {
                    let r = tdd::Reporting {
                        role,
                        type_code,
                        scope: "D",
                        reporter: s.seller.endpoint,
                        c5_id: "000773",
                        representative_id: "000001",
                        transport_header_id: None,
                        date: "2027-04-02",
                        time: "10:00:00Z",
                    };
                    let received = ("2027-04-02", "09:59:00Z");
                    let report = a.report(&r, uuid::Uuid::new_v4(), received, Some(&parsed), &source).unwrap();
                    std::fs::write(dir.join(format!("{i}-{name}-{n}.xml")), &report).unwrap();
                    let damaged = report.replace(">OMR<", ">XXX<").replace(">EUR<", ">XXX<");
                    assert_ne!(report, damaged);
                    std::fs::write(dir.join(format!("damaged-{i}-{name}-{n}.xml")), damaged).unwrap();
                }
            }
        }
        for (file, broken) in saxon(&sheets, &dir) {
            let broken = broken.unwrap_or_else(|| panic!("{file}: the rules stopped"));
            let refused = broken.keys().any(|(_, refuses)| *refuses);
            assert_eq!(refused, file.starts_with("damaged"), "{file} of {country}: {broken:?}");
        }
    }
    std::fs::remove_dir_all(tmp).unwrap();
}

/// The reference of MyInvois's validation goes into the document after these rules have accepted it.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn a_malaysian_document_stays_valid_with_its_validation() {
    let (loaded, spec) = (loaded(), spec::parse_list(["pint-my"].into_iter()).unwrap()[0]);
    let invoice = fixture("invoice-my.xml");
    let credit_note = SAMPLES.iter().find(|s| s.spec == "pint-my").unwrap().document(Kind::CreditNote, 1).unwrap();
    for release in rules::releases(spec, false) {
        for xml in [&invoice, &credit_note] {
            let at = time::OffsetDateTime::now_utc();
            let link = "https://myinvois.hasil.gov.my/F9D425P6DS7D8IU/share/LONG";
            let validated = fiscenvo_asp::myinvois::document::enrich(xml, "F9D425P6DS7D8IU", link, at).unwrap();
            for xml in [xml, &validated] {
                assert!(ubl::parse(xml).is_ok(), "{:?}", ubl::parse(xml).err());
                let found = loaded.check(spec, false, release.from, xml).unwrap();
                assert_eq!(found.errors, [], "{}", release.version);
            }
        }
    }
}

#[test]
#[ignore = "downloads the official rules and runs Java (Saxon); run explicitly"]
fn our_engine_decides_as_saxon_does() {
    cached("saxon.jar", "https://repo1.maven.org/maven2/net/sf/saxon/Saxon-HE/10.9/Saxon-HE-10.9.jar");
    let loaded = loaded();
    let tmp = std::env::temp_dir().join(format!("asp-official-rules-{}", std::process::id()));
    let mut total = Tally::default();
    // Four Java processes at a time.
    for samples in SAMPLES.chunks(4) {
        std::thread::scope(|scope| {
            let running: Vec<_> = samples.iter().map(|s| scope.spawn(|| compare(s, &loaded, &tmp))).collect();
            for t in running {
                let t = t.join().unwrap();
                total.documents += t.documents;
                total.refused += t.refused;
                total.warned += t.warned;
                total.structure += t.structure;
                total.rules.extend(t.rules);
                total.wrong.extend(t.wrong);
            }
        });
    }
    let Tally { documents, refused, warned, structure, rules, wrong } = total;
    eprintln!(
        "{documents} documents ({structure} of a wrong structure), {refused} refused, {warned} warned, {} rules hit",
        rules.len()
    );
    assert!(wrong.is_empty(), "{} of {documents} differ (in {}):\n{}", wrong.len(), tmp.display(), wrong.join("\n"));
    std::fs::remove_dir_all(tmp).unwrap();
    // The comparison is only worth something when both verdicts are common.
    assert!(refused * 3 > documents && refused < documents && warned > 0);
}

#[derive(Default)]
struct Tally {
    documents: usize,
    refused: usize,
    warned: usize,
    structure: usize,
    rules: BTreeSet<String>,
    wrong: Vec<String>,
}

fn compare(s: &Sample, loaded: &rules::Rules, tmp: &Path) -> Tally {
    let mut t = Tally::default();
    for release in rules::releases(s.spec(), s.self_billed) {
        let extracted = |(archive, path): &(&'static rules::Archive, &'static str)| {
            let to = tmp.join("sheets").join(path);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            let jar = cache().join(archive.url().rsplit('/').next().unwrap());
            let out = run(Command::new("unzip").arg("-p").arg(jar).arg(format!("external/schematron/{path}")));
            assert!(out.status.success(), "{path}");
            std::fs::write(&to, out.stdout).unwrap();
            to
        };
        let sheets: Vec<PathBuf> = release.stylesheets.iter().map(extracted).collect();
        for (kind, name) in [(Kind::Invoice, "invoice"), (Kind::CreditNote, "creditnote")] {
            let Some(good) = s.document(kind, 1) else { continue };
            let what = format!("{}{}-{name}-{}", s.spec, if s.self_billed { "-sb" } else { "" }, release.version);
            let check = |xml: &str| loaded.check(s.spec(), s.self_billed, release.from, xml);
            let findings = (ubl::parse(&good).err(), check(&good).unwrap().errors);
            if findings != (None, vec![]) {
                t.wrong.push(format!("{what}: the sample is refused: {findings:?}"));
                continue;
            }
            let dir = tmp.join(&what);
            std::fs::create_dir_all(&dir).unwrap();
            let all: Vec<String> = std::iter::once(good.clone()).chain(damaged(&good)).collect();
            for (i, xml) in all.iter().enumerate() {
                std::fs::write(dir.join(format!("{i:04}.xml")), xml).unwrap();
            }
            for ((file, theirs), xml) in saxon(&sheets, &dir).into_iter().zip(&all) {
                let ours = check(xml).map(|f| {
                    let mut broken = Broken::new();
                    for (v, refuses) in f.errors.iter().map(|v| (v, true)).chain(f.warnings.iter().map(|v| (v, false)))
                    {
                        let place = steps(v.xpath.as_deref().unwrap_or_default());
                        broken.entry((v.rule.clone(), refuses)).or_insert(place);
                    }
                    broken
                });
                let structure = ubl::parse(xml).is_err();
                t.documents += 1;
                t.structure += usize::from(structure);
                let refusing = || theirs.iter().flatten().filter(|((_, refuses), _)| *refuses);
                t.refused += usize::from(refusing().next().is_some());
                t.warned += usize::from(theirs.as_ref().is_some_and(|b| b.keys().any(|(_, refuses)| !refuses)));
                t.rules.extend(refusing().map(|((rule, _), _)| format!("{} {rule}", s.spec)));
                // Where the rules stop with a type error, the document is refused: here, or by its structure before.
                let same = match &theirs {
                    None => structure || ours.as_ref().is_ok_and(|b| b.contains_key(&("asp-rules".to_string(), true))),
                    Some(theirs) => ours.as_ref() == Ok(theirs),
                };
                if !same {
                    t.wrong.push(format!("{what}/{file}: ours {ours:?}, Saxon {theirs:?}"));
                }
            }
        }
    }
    t
}

/// The rules' bound of work (`rules::MAX_WORK`) is for what no invoice has: one of 5 000 lines is as far from it as it should
/// be for the largest that the parser takes, of seven times as many, to stay below too. The lower one of the look ahead
/// is above what an invoice of 1 000 lines takes.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn an_invoice_of_thousands_of_lines_is_read_by_every_rule() {
    let loaded = loaded();
    std::thread::scope(|scope| {
        for s in &SAMPLES {
            let loaded = &loaded;
            scope.spawn(move || {
                let xml = s.document(Kind::Invoice, 1).unwrap();
                let close = "</cac:InvoiceLine>";
                let start = xml.find("<cac:InvoiceLine>").unwrap();
                let line = &xml[start..xml.find(close).unwrap() + close.len()];
                // A period of its own (the rules look for the document's) and an end of line, as an ERP writes them.
                let amount = "</cbc:LineExtensionAmount>";
                let period = "<cac:InvoicePeriod><cbc:StartDate>2026-12-01</cbc:StartDate></cac:InvoicePeriod>";
                let line = line.replacen(amount, &format!("{amount}{period}"), 1) + "\n";
                let numbered = |n| line.replacen("ID>1<", &format!("ID>{n}<"), 1);
                let after = &xml[xml.rfind(close).unwrap() + close.len()..];
                let of = |lines| format!("{}{}{after}", &xml[..start], (1..=lines).map(numbered).collect::<String>());
                let ahead =
                    loaded.ahead(s.spec(), s.self_billed, rules::releases(s.spec(), s.self_billed)[0].from, &of(1000));
                assert!(ahead.iter().all(|v| v.rule != "asp-next-release"), "{}: {ahead:?}", s.spec);
                let xml = of(5000);
                assert!(ubl::parse(&xml).is_ok() && xml.contains("ID>5000<"));
                for release in rules::releases(s.spec(), s.self_billed) {
                    let work = einvoice_xpath_eval::WorkLimit::from_here(0);
                    let found = loaded.check(s.spec(), s.self_billed, release.from, &xml).unwrap().errors;
                    // Its totals are not those of its lines.
                    assert!(!found.is_empty() && found.iter().all(|v| v.rule != "asp-rules"), "{}: {found:?}", s.spec);
                    let units = work.used();
                    assert!(units < 500_000_000 / 7, "{} {}: {units} units of work", s.spec, release.version);
                }
            });
        }
    });
}
