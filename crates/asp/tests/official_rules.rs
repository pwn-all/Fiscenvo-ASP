//! The official rules as this service runs them (`asp::rules`) against Saxon-HE, the reference engine, on the same
//! stylesheets: for each specification and each release, one valid document and every one-step damage of it. The same
//! rules must refuse it, the same ones warn, and each at the same element.
//! Needs java and network on first run: `cargo test -p fiscenvo-asp --test official_rules -- --ignored`.
//! That the stylesheets are the publishers' own: scripts/compare-rules.py.
mod common;
mod json_gen;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::samples::{SAMPLES, SLOVAK, Sample};
use common::*;
use fiscenvo_asp::ubl::{self, Kind};
use fiscenvo_asp::{corner5, json_doc, rules, spec, tdd};
use json_gen::{Rng, european};
use serde_json::{Value, json};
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
    rules_of(&specifications())
}

fn rules_of(all: &[&'static spec::Spec]) -> rules::Rules {
    let archives = rules::archives(all);
    let jars = archives.iter().map(|(sum, a)| (*sum, cached(a.url().rsplit('/').next().unwrap(), &a.url()))).collect();
    let loaded = rules::compile(&jars, all).unwrap();
    assert!(loaded.has_all(all));
    loaded
}

/// A stylesheet of a release, as published.
fn stylesheet((archive, path): &(&'static rules::Archive, &'static str)) -> Vec<u8> {
    let jar = cache().join(archive.url().rsplit('/').next().unwrap());
    let out = run(Command::new("unzip").arg("-p").arg(jar).arg(format!("external/schematron/{path}")));
    assert!(out.status.success(), "{path}");
    out.stdout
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
        // Who and how much, on both sides; nothing of the refused ones.
        for d in env.get(&key, "/v1/documents").await.1["items"].as_array().unwrap() {
            let known = d["state"] != "rejected";
            let names = if known {
                [json!("AccountingSupplierParty"), json!("AccountingCustomerParty")]
            } else {
                [json!(null), json!(null)]
            };
            assert_eq!([&d["seller_name"], &d["buyer_name"]], [&names[0], &names[1]], "{d}");
            assert_eq!((d["currency"].is_string(), d["amount_due"].is_string()), (known, known), "{d}");
        }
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

/// Oman's rules refuse an invoice from the future: by the day in Muscat, and by the one that a client asks about.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn an_omani_invoice_of_a_day_to_come_is_right_on_that_day() {
    let samples: Vec<&Sample> = SAMPLES.iter().filter(|s| s.spec == "pint-om").collect();
    let loaded = rules_of(&[samples[0].spec()]);
    let today = time::OffsetDateTime::now_utc().date();
    let day = |days| today + time::Duration::days(days);
    for s in samples {
        let xml = s.document(Kind::Invoice, 1).unwrap();
        let xml = xml.replace(">2026-12-15</cbc:IssueDate>", &format!(">{}</cbc:IssueDate>", day(20)));
        for (asked, expected) in [(0, &["IBR-171-OM"][..]), (19, &["IBR-171-OM"]), (20, &[]), (21, &[])] {
            let found = loaded.check(s.spec(), s.self_billed, day(asked), &xml).unwrap().errors;
            assert_eq!(found.iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), expected, "{asked}: {found:?}");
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
        let extracted = |sheet: &(&'static rules::Archive, &'static str)| {
            let to = tmp.join("sheets").join(sheet.1);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::write(&to, stylesheet(sheet)).unwrap();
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

// ==== JSON documents of EN 16931 (docs/JSON-INVOICES.md) ==========================================================

/// The specifications of EN 16931 that a JSON document can name.
fn of_json() -> Vec<&'static spec::Spec> {
    spec::parse_list(json_doc::model::SPECIFICATIONS.into_iter().filter(|name| *name != "pint-ae")).unwrap()
}

fn json_example(name: &str) -> Value {
    serde_json::from_str(&fixture(&format!("../json/{name}.json"))).unwrap()
}

fn prepared(doc: &Value) -> Result<String, Vec<json_doc::Problem>> {
    match json_doc::prepare(doc.to_string().as_bytes(), usize::MAX) {
        Ok(p) => Ok(p.xml),
        Err(json_doc::Refusal::Invalid(problems)) => Err(problems),
        Err(json_doc::Refusal::TooLarge(size)) => panic!("{size}"),
    }
}

/// The UBL 2.1 schemas of OASIS, where scripts/official-validate.sh has them too.
fn ubl_schemas() -> PathBuf {
    let dir = cache().join("ubl");
    if !dir.exists() {
        let zip = cached("ubl.zip", "https://docs.oasis-open.org/ubl/os-UBL-2.1/UBL-2.1.zip");
        let sum: String = sha2::Sha256::digest(&zip).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(sum, "60b80d76394a8a2add90723ecb8e0e2e9d826775de9749df37a72d60703f86ed");
        let part = cache().join(format!("ubl.{}", uuid::Uuid::new_v4()));
        let out = run(Command::new("unzip").arg("-q").arg(cache().join("ubl.zip")).arg("-d").arg(&part));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::rename(&part, &dir);
    }
    dir.join("xsd/maindoc")
}

/// The guide's examples and hundreds of generated documents, of every category, with allowances and charges at both
/// levels, in foreign currencies, exempt, credited, self-billed and rounded at half cents: the schema and every release
/// of their specification's rules accept them.
#[test]
#[ignore = "downloads the official rules and the UBL schemas, runs xmllint; run explicitly"]
fn json_documents_pass_the_schema_and_every_release_of_their_rules() {
    let specs = of_json();
    let loaded = rules_of(&specs);
    let mut documents: Vec<(String, Value)> = Vec::new();
    for f in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/json")).unwrap() {
        let path = f.unwrap().path();
        if path.extension().is_some_and(|e| e == "json") {
            let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if doc.get("specification").is_some() {
                documents.push((path.file_stem().unwrap().to_str().unwrap().into(), doc));
            }
        }
    }
    assert!(documents.len() >= 6);
    for seed in 0..900u64 {
        let spec = specs[seed as usize % specs.len()];
        documents.push((format!("seed-{seed}"), european(&mut Rng::new(seed), spec.name)));
    }
    // The creditor of a direct debit as an identifier of the seller or the payee, named by the mandate too or not.
    let id = "DE98ZZZ09999999999";
    let sepa = json!({ "id": id, "scheme": "SEPA" });
    let payee = json!({ "name": "P", "identifier": sepa });
    for name in ["bis-billing-3", "xrechnung", "nlcius"] {
        for (of, who) in
            [("seller", json!({ "seller": { "identifiers": [sepa] } })), ("payee", json!({ "payee": payee }))]
        {
            for creditor in [json!(null), json!(id)] {
                let mandate = json!({ "id": "M", "payer_account": "AT611904300234573201", "creditor_id": creditor });
                let debit = json!({ "payment_means": [{ "code": "59", "mandate": mandate }] });
                let doc = changed(changed(json_example(name), who.clone()), debit);
                documents.push((format!("creditor-{name}-{of}-{}", creditor.is_null()), doc));
            }
        }
    }
    let tmp = std::env::temp_dir().join(format!("asp-official-json-{}", std::process::id()));
    let kinds = [("invoice", "UBL-Invoice-2.1.xsd"), ("credit_note", "UBL-CreditNote-2.1.xsd")];
    kinds.iter().for_each(|(kind, _)| std::fs::create_dir_all(tmp.join(kind)).unwrap());
    for (name, doc) in &documents {
        let xml = prepared(doc).unwrap_or_else(|p| panic!("{name}: {p:?}\n{doc:#}"));
        std::fs::write(tmp.join(doc["kind"].as_str().unwrap()).join(format!("{name}.xml")), xml).unwrap();
    }
    for (kind, xsd) in kinds {
        let files: Vec<_> = std::fs::read_dir(tmp.join(kind)).unwrap().map(|f| f.unwrap().path()).collect();
        assert!(files.len() > 200, "{kind}: {}", files.len());
        let schema = ubl_schemas().join(xsd);
        let out = run(Command::new("xmllint").args(["--noout", "--nonet", "--schema"]).arg(schema).args(&files));
        let log = String::from_utf8_lossy(&out.stderr);
        let refused: Vec<_> = log.lines().filter(|l| !l.ends_with(" validates")).collect();
        assert!(out.status.success(), "{}", refused.join("\n"));
    }
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = documents
            .chunks(documents.len().div_ceil(4))
            .map(|some| {
                let (loaded, tmp) = (&loaded, &tmp);
                scope.spawn(move || {
                    let mut wrong = Vec::new();
                    for (name, doc) in some {
                        let file = tmp.join(doc["kind"].as_str().unwrap()).join(format!("{name}.xml"));
                        let xml = std::fs::read_to_string(file).unwrap();
                        let spec = spec::parse_list(doc["specification"].as_str().into_iter()).unwrap()[0];
                        let self_billed = doc["self_billing"] == true;
                        for release in rules::releases(spec, self_billed) {
                            let found = loaded.check(spec, self_billed, release.from, &xml).unwrap().errors;
                            if !found.is_empty() {
                                wrong.push(format!("{name}, {} {}: {found:?}", spec.name, release.version));
                            }
                        }
                    }
                    wrong
                })
            })
            .collect();
        running.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert!(wrong.is_empty(), "{} (in {}):\n{}", wrong.len(), tmp.display(), wrong.join("\n"));
    std::fs::remove_dir_all(tmp).unwrap();
}

/// The guide's examples sent as JSON: the rules accept them, their receivers get them, and a wrong one comes back with
/// the field that the rule is about.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "downloads the official rules; run explicitly"]
async fn json_documents_are_exchanged_under_the_official_rules() {
    let _ = RULES.set(std::sync::Arc::new(tokio::task::spawn_blocking(loaded).await.unwrap()));
    let bis = ["bis-billing-3", "bis-credit-note", "bis-self-billing", "bis-intra-community"];
    let examples: Vec<Value> = bis.into_iter().chain(["xrechnung", "nlcius"]).map(json_example).collect();
    let text = |v: &Value| v.as_str().unwrap().to_string();
    let parties: BTreeMap<String, String> = examples
        .iter()
        .flat_map(|d| [&d["seller"], &d["buyer"]])
        .map(|p| (text(&p["endpoint"]), text(&p["address"]["country"])))
        .collect();
    let env = setup_with("official_json", |c| {
        c.specifications = of_json();
        c.country = "BE".into();
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for endpoint in parties.keys() {
            peers[endpoint] = peers[BUYER].clone();
        }
        std::fs::write(path, peers.to_string()).unwrap();
    });
    let env = need_db!(env.await);
    let (client, key) = env.client("Everybody", ALL).await;
    for (value, country) in &parties {
        let id = env.registered(client, value).await;
        sqlx::query("UPDATE participants SET country = $2, specifications = $3 WHERE id = $1")
            .bind(id)
            .bind(country)
            .bind(of_json().iter().map(|s| s.name).collect::<Vec<_>>())
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    for (sent, doc) in examples.iter().enumerate() {
        let (code, v) = env.pcall(&key, reqwest::Method::POST, "/v1/documents", doc.clone()).await;
        assert_eq!((code, v["state"].as_str()), (202, Some("validated")), "{v}");
        env.until("delivered", async || {
            let arrived = "SELECT count(*) FROM documents WHERE direction = 'inbound' AND state = 'validated'";
            env.count(arrived).await == sent as i64 + 1
        })
        .await;
        let totals = json_doc::prepare(doc.to_string().as_bytes(), usize::MAX).unwrap().totals;
        let received = &env.get(&key, "/v1/documents?direction=inbound&limit=1").await.1["items"][0];
        assert_eq!(received["seller_name"], doc["seller"]["name"], "{received}");
        assert_eq!(received["amount_due"], json!(totals)["amount_due"], "{received}");
        assert_eq!(received["due_date"], doc["due_date"], "{received}");
        let mut wrong = doc.clone();
        wrong["number"] = json!("WRONG-1");
        wrong["lines"][0]["unit_code"] = json!("QQQQ");
        for (path, expected) in [("/v1/documents", 422), ("/v1/validate", 200)] {
            let (code, v) = env.pcall(&key, reqwest::Method::POST, path, wrong.clone()).await;
            let error = &v["errors"][0];
            assert_eq!((code, error["rule"].as_str()), (expected, Some("BR-CL-23")), "{v}");
            assert_eq!(error["path"], "lines[0].unit_code", "{v}");
        }
    }
}

type Defect = (&'static str, fn(&mut Value) -> String);

/// The rules that several fields break together, and no one alone: what a Danish credit note asks for in the end, and
/// that nothing of a document has VAT when a part of it is outside its scope (BR-O-12 to BR-O-14 say what has).
const OF_NO_FIELD: [&str; 2] = ["DK-R-016", "BR-O-11"];
/// In place of the path of such a rule.
const NO_FIELD: &str = "-";

/// The field that an error of a JSON document names; `?` where it should name one.
fn path_of(e: &Value) -> String {
    let none = if OF_NO_FIELD.contains(&e["rule"].as_str().unwrap()) { NO_FIELD } else { "?" };
    e["path"].as_str().unwrap_or(none).to_string()
}

/// Defects of a valid document of EN 16931 and the field each must be refused at; no path where one does not apply.
/// Then those that only the rules of one country see.
fn defects() -> (Vec<Defect>, Vec<Defect>) {
    fn last(v: &Value) -> usize {
        v["lines"].as_array().unwrap().len() - 1
    }
    /// The first line in one of `categories`.
    fn line_in(v: &Value, categories: &[&str]) -> Option<usize> {
        v["lines"].as_array()?.iter().position(|l| categories.iter().any(|c| l["vat"]["category"] == *c))
    }
    fn without(v: &mut Value, parent: &str, fields: &[&str]) {
        let parent = v.pointer_mut(parent).unwrap().as_object_mut().unwrap();
        fields.iter().for_each(|f| drop(parent.remove(*f)));
    }
    fn bis(v: &Value) -> bool {
        v["specification"] == "bis-billing-3"
    }
    /// (The rules of self-billing have none of a country.)
    fn seller_in(v: &Value, country: &str) -> bool {
        v["seller"]["address"]["country"] == country && v["self_billing"] != true
    }
    fn at_home(v: &Value, country: &str) -> bool {
        seller_in(v, country) && v["buyer"]["address"]["country"] == country
    }
    let of_all: Vec<Defect> = vec![
        ("type code", |v| {
            v["type_code"] = json!("999");
            "type_code".into()
        }),
        ("type code of what the buyer issues", |v| {
            v["type_code"] = json!("389");
            if v["self_billing"] == true { String::new() } else { "type_code".into() }
        }),
        ("currency", |v| {
            v["currency"] = json!("EUX");
            "currency".into()
        }),
        ("accounting currency", |v| {
            v["vat_accounting"] = json!({ "currency": "EUX", "vat_total": "0.00" });
            "vat_accounting.currency".into()
        }),
        ("accounting currency that is the document's", |v| {
            v["vat_accounting"] = json!({ "currency": v["currency"], "vat_total": "0.00" });
            "vat_accounting.currency".into()
        }),
        ("accounting VAT the other way round", |v| {
            let p = json_doc::prepare(v.to_string().as_bytes(), usize::MAX).unwrap();
            let vat = p.totals.vat_total.unwrap().0;
            if vat.is_zero() {
                return String::new();
            }
            let (own, total) = (v["currency"] == "CHF", if vat.is_sign_negative() { "1.00" } else { "-1.00" });
            v["vat_accounting"] = json!({ "currency": if own { "EUR" } else { "CHF" }, "vat_total": total });
            "vat_accounting.vat_total".into()
        }),
        ("VAT point as a date and a code", |v| {
            v["tax_point_date"] = json!("2026-12-14");
            v["tax_point_date_code"] = json!("35");
            "tax_point_date_code".into()
        }),
        ("VAT point code", |v| {
            without(v, "", &["tax_point_date"]);
            v["tax_point_date_code"] = json!("99");
            "tax_point_date_code".into()
        }),
        ("note subject code", |v| {
            v["note"] = json!("#QQQ#Thank you");
            "note".into()
        }),
        ("billing period that ends before it starts", |v| {
            v["billing_period"] = json!({ "start_date": "2026-11-30", "end_date": "2026-11-01" });
            "billing_period".into()
        }),
        ("neither a buyer reference nor an order", |v| {
            without(v, "", &["buyer_reference", "order_reference", "sales_order_reference"]);
            let known = v["specification"] != "nlcius" || seller_in(v, "NL");
            if known { "buyer_reference".into() } else { String::new() }
        }),
        ("invoiced object scheme", |v| {
            v["invoiced_object"] = json!({ "id": "1", "scheme": "QQQQ" });
            "invoiced_object.scheme".into()
        }),
        ("endpoint scheme", |v| {
            v["seller"]["endpoint"] = json!("9999:1");
            "seller.endpoint".into()
        }),
        ("endpoint check digit", |v| {
            v["buyer"]["endpoint"] = json!("0088:4006381333932");
            if bis(v) { "buyer.endpoint".into() } else { String::new() }
        }),
        ("identifier check digit", |v| {
            v["seller"]["identifiers"] = json!([{ "id": "S-1" }, { "id": "4006381333932", "scheme": "0088" }]);
            if bis(v) { "seller.identifiers[1]".into() } else { String::new() }
        }),
        ("identifier scheme", |v| {
            v["buyer"]["identifiers"] = json!([{ "id": "1", "scheme": "QQQQ" }]);
            "buyer.identifiers[0].scheme".into()
        }),
        ("two identifiers of the buyer", |v| {
            v["buyer"]["identifiers"] = json!([{ "id": "1" }, { "id": "2" }]);
            "buyer.identifiers".into()
        }),
        ("registration of the payee", |v| {
            let (id, scheme) = ("123", "0192");
            v["payee"] = json!({ "name": "P", "legal_registration_id": id, "legal_registration_scheme": scheme });
            if bis(v) { "payee.legal_registration_id".into() } else { String::new() }
        }),
        ("registration scheme", |v| {
            v["buyer"]["legal_registration"] = json!({ "id": "1", "scheme": "QQQQ" });
            "buyer.legal_registration.scheme".into()
        }),
        ("creditor of the mandate that is not the payee's", |v| {
            v["payee"] = json!({ "name": "P", "identifier": { "id": "DE98ZZZ09999999999", "scheme": "SEPA" } });
            let mandate = json!({ "id": "M", "creditor_id": "1", "payer_account": "AT611904300234573201" });
            v["payment_means"] = json!([{ "code": "59", "mandate": mandate }]);
            "payment_means[0].mandate.creditor_id".into()
        }),
        ("two creditors", |v| {
            let sepa = |id: &str| json!({ "id": id, "scheme": "SEPA" });
            v["seller"]["identifiers"] = json!([sepa("DE98ZZZ09999999999"), sepa("BE68ZZZ0123456789")]);
            "seller.identifiers".into()
        }),
        ("the number of a line's place for another line", |v| {
            let mut line = v["lines"][0].clone();
            line["id"] = json!(null);
            v["lines"] = json!([line, line]);
            v["lines"][0]["id"] = json!("2");
            "lines[0].id".into()
        }),
        ("VAT identifier without its country", |v| {
            if v["buyer"].get("vat_id").is_none() {
                return String::new();
            }
            v["buyer"]["vat_id"] = json!("123456789");
            "buyer.vat_id".into()
        }),
        ("VAT identifier of the representative", |v| {
            if v["seller"].get("vat_id").is_none() {
                return String::new();
            }
            v["tax_representative"] = json!({ "name": "R", "vat_id": "123456789", "address": v["buyer"]["address"] });
            "tax_representative.vat_id".into()
        }),
        ("country", |v| {
            v["buyer"]["address"]["country"] = json!("QQ");
            "buyer.address.country".into()
        }),
        ("delivery country", |v| {
            v["delivery"]["address"] = json!({ "city": "City", "postal_code": "1234", "country": "QQ" });
            "delivery.address.country".into()
        }),
        ("payee that is the seller", |v| {
            v["seller"]["trade_name"] = json!("Trade");
            v["payee"] = json!({ "name": "Trade" });
            "payee.name".into()
        }),
        ("VAT without the seller's number", |v| {
            if line_in(v, &["O"]).is_some() {
                return String::new();
            }
            without(v, "", &["tax_representative"]);
            without(v, "/seller", &["vat_id", "tax_registration_id"]);
            "seller.vat_id".into()
        }),
        ("intra-community supply without the buyer's number", |v| {
            let Some(_) = line_in(v, &["K"]) else { return String::new() };
            without(v, "/buyer", &["vat_id"]);
            "buyer.vat_id".into()
        }),
        ("intra-community supply without a date", |v| {
            let Some(_) = line_in(v, &["K"]) else { return String::new() };
            without(v, "", &["billing_period", "tax_point_date_code"]);
            without(v, "/delivery", &["date"]);
            "delivery.date".into()
        }),
        ("intra-community supply with a VAT point code for a date", |v| {
            let Some(_) = line_in(v, &["K"]) else { return String::new() };
            without(v, "", &["billing_period", "tax_point_date"]);
            without(v, "/delivery", &["date"]);
            v["tax_point_date_code"] = json!("3");
            "delivery.date".into()
        }),
        ("intra-community supply without a place", |v| {
            let Some(_) = line_in(v, &["K"]) else { return String::new() };
            v["delivery"] = json!({ "date": "2026-11-20" });
            "delivery.address".into()
        }),
        ("payment code", |v| {
            let Some(means) = v.get_mut("payment_means") else { return String::new() };
            means[0]["code"] = json!("999");
            means.as_array_mut().unwrap().truncate(1);
            "payment_means[0].code".into()
        }),
        ("transfer without an account", |v| {
            v["payment_means"] = json!([{ "code": "58" }]);
            "payment_means[0].account".into()
        }),
        ("direct debit without a mandate", |v| {
            v["payment_means"] = json!([{ "code": "59" }]);
            if v["specification"] == "nlcius" { String::new() } else { "payment_means[0].mandate".into() }
        }),
        ("two payment references", |v| {
            let of = |id: &str| json!({ "code": "58", "payment_id": id, "account": { "id": "NL91ABNA0417164300" } });
            v["payment_means"] = json!([of("1"), of("2")]);
            // (Neither is wrong alone.)
            "payment_means[*].payment_id".into()
        }),
        ("cash discount", |v| {
            v["payment_terms"] = json!("#SKONTO#TAGE=14#PROZENT=2#");
            let german = v["specification"] == "xrechnung" || bis(v) && at_home(v, "DE");
            if german { "payment_terms".into() } else { String::new() }
        }),
        ("allowance without a reason", |v| {
            let vat = v["lines"][0]["vat"].clone();
            v["allowances"] = json!([{ "amount": "1", "reason": "A", "vat": vat }, { "amount": "1", "vat": vat }]);
            "allowances[1].reason".into()
        }),
        ("charge without a reason", |v| {
            v["charges"] = json!([{ "amount": "1", "vat": v["lines"][0]["vat"] }]);
            "charges[0].reason".into()
        }),
        ("allowance reason code", |v| {
            v["allowances"] = json!([{ "amount": "1", "reason_code": "QQQ", "vat": v["lines"][0]["vat"] }]);
            "allowances[0].reason_code".into()
        }),
        ("line allowance without a reason", |v| {
            let i = last(v);
            v["lines"][i]["allowances"] = json!([{ "amount": "1" }]);
            format!("lines[{i}].allowances[0].reason")
        }),
        ("line charge reason code", |v| {
            let i = last(v) / 2;
            v["lines"][i]["charges"] =
                json!([{ "amount": "1", "reason": "A" }, { "amount": "1", "reason_code": "95" }]);
            format!("lines[{i}].charges[1].reason_code")
        }),
        ("a line outside the scope of VAT among others", |v| {
            if last(v) == 0 || line_in(v, &["O"]).is_some() {
                return String::new();
            }
            // (Whose sign could be another one then.)
            without(v, "", &["vat_accounting"]);
            v["lines"][0]["vat"] = json!({ "category": "O" });
            // (Neither is wrong alone.)
            "lines[*].vat.category".into()
        }),
        ("an allowance with VAT where nothing else has any", |v| {
            // (XRechnung asks for the seller's number first.)
            let free = v["lines"].as_array().unwrap().iter().all(|l| l["vat"]["category"] == "O");
            if !free || v["specification"] == "xrechnung" {
                return String::new();
            }
            let vat = json!({ "category": "Z" });
            v["allowances"] = json!([{ "amount": "1", "reason": "A", "vat": vat }]);
            "allowances[0].vat.category".into()
        }),
        ("standard rate of nothing", |v| {
            let Some(i) = line_in(v, &["S"]) else { return String::new() };
            // (Whose sign could be another one then.)
            without(v, "", &["vat_accounting"]);
            v["lines"][i]["vat"]["rate"] = json!("0");
            format!("lines[{i}].vat.rate")
        }),
        ("a rate where there is no VAT", |v| {
            let Some(i) = line_in(v, &["Z", "E", "AE", "K", "G", "O"]) else { return String::new() };
            v["lines"][i]["vat"]["rate"] = json!("5");
            format!("lines[{i}].vat.rate")
        }),
        ("exemption code", |v| {
            if v["seller"].get("vat_id").is_none() {
                return String::new();
            }
            without(v, "", &["allowances", "charges"]);
            v["lines"][0]["vat"] = json!({ "category": "E", "exemption_reason_code": "VATEX-QQ" });
            v["lines"] = json!([v["lines"][0]]);
            "lines[0].vat.exemption_reason_code".into()
        }),
        ("exemption code of another category", |v| {
            without(v, "", &["allowances", "charges"]);
            v["lines"][0]["vat"] = json!({ "category": "E", "exemption_reason_code": "VATEX-EU-G" });
            v["lines"] = json!([v["lines"][0]]);
            "lines[0].vat.exemption_reason_code".into()
        }),
        ("exemption code of what is not exempt but has a reason of its own", |v| {
            let Some(i) = line_in(v, &["AE", "K", "G", "O"]) else { return String::new() };
            v["lines"][i]["vat"]["exemption_reason_code"] = json!("VATEX-EU-132-1I");
            format!("lines[{i}].vat.exemption_reason_code")
        }),
        ("exemption code of an allowance", |v| {
            if v["seller"].get("vat_id").is_none() {
                return String::new();
            }
            without(v, "", &["charges"]);
            v["lines"] = json!([v["lines"][0]]);
            v["lines"][0]["vat"] = json!({ "category": "E" });
            let vat = json!({ "category": "E", "exemption_reason_code": "VATEX-QQ" });
            v["allowances"] = json!([{ "amount": "1", "reason": "A", "vat": vat }]);
            "allowances[0].vat.exemption_reason_code".into()
        }),
        ("no reason for an exemption", |v| {
            without(v, "", &["allowances", "charges"]);
            let i = last(v);
            let mut lines = v["lines"].as_array().unwrap().clone();
            lines.iter_mut().for_each(|l| l["vat"] = json!({ "category": "Z" }));
            lines[i]["vat"] = json!({ "category": "E" });
            v["lines"] = json!(lines);
            format!("lines[{i}].vat.exemption_reason_code")
        }),
        ("unit code", |v| {
            let i = last(v) / 2;
            v["lines"][i]["unit_code"] = json!("QQQQ");
            format!("lines[{i}].unit_code")
        }),
        ("unit code of a line whose reason another one gives", |v| {
            if v["seller"].get("vat_id").is_none() {
                return String::new();
            }
            without(v, "", &["allowances", "charges"]);
            let mut line = v["lines"][0].clone();
            line["vat"] = json!({ "category": "E" });
            line["id"] = json!(null);
            v["lines"] = json!([line, line, line]);
            v["lines"][0]["vat"]["exemption_reason"] = json!("Education");
            v["lines"][2]["unit_code"] = json!("QQQQ");
            "lines[2].unit_code".into()
        }),
        ("line period outside the invoice's", |v| {
            let i = last(v);
            v["billing_period"] = json!({ "start_date": "2026-11-01", "end_date": "2026-11-30" });
            v["lines"][i]["period"] = json!({ "start_date": "2026-10-31", "end_date": "2026-11-30" });
            if v["specification"] == "nlcius" { String::new() } else { format!("lines[{i}].period.start_date") }
        }),
        ("line period that ends before it starts", |v| {
            let i = last(v);
            v["lines"][i]["period"] = json!({ "start_date": "2026-11-20", "end_date": "2026-11-10" });
            format!("lines[{i}].period")
        }),
        ("origin country", |v| {
            let i = last(v);
            v["lines"][i]["item"]["origin_country"] = json!("QQ");
            format!("lines[{i}].item.origin_country")
        }),
        ("classification list", |v| {
            let i = last(v);
            v["lines"][i]["item"]["classifications"] =
                json!([{ "code": "1", "list_id": "STI" }, { "code": "1", "list_id": "QQQ" }]);
            format!("lines[{i}].item.classifications[1].list_id")
        }),
        ("standard identifier without a scheme", |v| {
            let i = last(v);
            v["lines"][i]["item"]["standard_id"] = json!({ "id": "1" });
            format!("lines[{i}].item.standard_id.scheme")
        }),
        ("negative price", |v| {
            let i = last(v);
            v["lines"][i]["price"] = json!("-1");
            format!("lines[{i}].price")
        }),
        ("attachment type", |v| {
            let file = |id: &str, mime: &str| json!({ "id": id, "filename": id, "mime_code": mime, "content": "QQ==" });
            v["attachments"] = json!([file("a", "text/csv"), file("b", "text/plain")]);
            "attachments[1].mime_code".into()
        }),
        ("stated total", |v| {
            v["totals"] = json!({ "amount_due": "0.07" });
            "totals.amount_due".into()
        }),
    ];
    let of_one_country: Vec<Defect> = vec![
        ("German sale without a contact", |v| {
            without(v, "/seller", &["contact"]);
            if at_home(v, "DE") { "seller.contact".into() } else { String::new() }
        }),
        ("Dutch seller without its register", |v| {
            v["seller"]["legal_registration"] = json!({ "id": "1", "scheme": "0002" });
            if seller_in(v, "NL") { "seller.legal_registration".into() } else { String::new() }
        }),
        ("Dutch credit note without its invoice", |v| {
            without(v, "", &["preceding_invoices"]);
            let wanted = bis(v) && seller_in(v, "NL") && v["kind"] == "credit_note";
            if wanted { "preceding_invoices".into() } else { String::new() }
        }),
        ("Dutch order line without its order", |v| {
            without(v, "", &["order_reference", "sales_order_reference"]);
            v["buyer_reference"] = json!("1");
            v["lines"][0]["order_line_reference"] = json!("1");
            if seller_in(v, "NL") { "order_reference".into() } else { String::new() }
        }),
        ("Swedish VAT number", |v| {
            if !seller_in(v, "SE") || v["seller"].get("vat_id").is_none() {
                return String::new();
            }
            v["seller"]["vat_id"] = json!("SE5560360793");
            "seller.vat_id".into()
        }),
        ("Swedish rate", |v| {
            if !seller_in(v, "SE") || v["seller"].get("vat_id").is_none() {
                return String::new();
            }
            // (From release 3.1.0 on a rule of sales at home.)
            v["buyer"]["address"]["country"] = json!("SE");
            v["allowances"] = json!([{ "amount": "1", "reason": "A", "vat": { "category": "S", "rate": "19" } }]);
            "allowances[0].vat.rate".into()
        }),
        ("Danish payment code", |v| {
            v["payment_means"] = json!([{ "code": "30", "account": { "id": "1" } }]);
            let danish = at_home(v, "DK") && v["kind"] == "invoice";
            if danish { "payment_means[0].code".into() } else { String::new() }
        }),
        ("Danish giro account", |v| {
            let account = |id: &str| json!({ "code": "50", "payment_id": "01#1234", "account": { "id": id } });
            v["payment_means"] = json!([account("1234567"), account("123456")]);
            let danish = at_home(v, "DK") && v["kind"] == "invoice";
            if danish { "payment_means[1]".into() } else { String::new() }
        }),
        ("Danish credit note that is paid already", |v| {
            v["paid_amount"] = json!("99999999");
            if at_home(v, "DK") && v["kind"] == "credit_note" { NO_FIELD.into() } else { String::new() }
        }),
        ("Danish tax as a charge", |v| {
            let i = last(v);
            v["charges"] =
                json!([{ "amount": "1", "reason_code": "ZZZ", "reason": "3301", "vat": v["lines"][0]["vat"] }]);
            v["lines"][i]["charges"] = json!([{ "amount": "1", "reason_code": "ZZZ", "reason": "Levy" }]);
            if at_home(v, "DK") { format!("lines[{i}].charges[0].reason") } else { String::new() }
        }),
    ];
    (of_all, of_one_country)
}

/// Each defect is refused at its field: by our own checks, or by the official rules with the field that
/// `json_doc::locate` finds.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn a_defect_of_a_json_document_is_refused_at_its_field() {
    let specs = of_json();
    let loaded = rules_of(&specs);
    let checked = std::sync::Mutex::new(BTreeMap::<&str, usize>::new());
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = (0..4)
            .map(|thread| {
                let (specs, loaded, checked) = (&specs, &loaded, &checked);
                scope.spawn(move || {
                    let mut wrong = Vec::new();
                    for seed in (0..400u64).filter(|seed| seed / 3 % 4 == thread) {
                        let spec = specs[seed as usize % specs.len()];
                        let good = european(&mut Rng::new(seed), spec.name);
                        let (of_all, of_one_country) = defects();
                        // (A third of the first ones with each document; the others seldom apply.)
                        let some = of_all.into_iter().skip(seed as usize / 3 % 3).step_by(3).filter(|_| seed < 120);
                        for (name, spoil) in some.chain(of_one_country) {
                            let mut doc = good.clone();
                            let field = spoil(&mut doc);
                            if field.is_empty() {
                                continue;
                            }
                            *checked.lock().unwrap().entry(name).or_default() += 1;
                            let self_billed = doc["self_billing"] == true;
                            for release in rules::releases(spec, self_billed) {
                                let (paths, found) = match prepared(&doc) {
                                    Err(p) => (p.iter().map(|p| p.path.clone()).collect(), format!("{p:?}")),
                                    Ok(xml) => {
                                        let found = loaded.check(spec, self_billed, release.from, &xml).unwrap().errors;
                                        let judge = json_doc::Judge {
                                            version: fiscenvo_asp::pint::CURRENT,
                                            official: loaded,
                                            day: release.from,
                                        };
                                        let errors = json_doc::errors(doc.to_string().as_bytes(), &found, judge);
                                        let paths = errors.as_array().unwrap().iter().map(path_of).collect::<Vec<_>>();
                                        (paths, format!("{errors}"))
                                    }
                                };
                                if !paths.contains(&field) || paths.contains(&"?".to_string()) {
                                    let version = release.version;
                                    wrong.push(format!(
                                        "{name}, seed {seed}, {} {version}: {field}: {found}",
                                        spec.name
                                    ));
                                }
                            }
                        }
                    }
                    wrong
                })
            })
            .collect();
        running.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    let checked = checked.into_inner().unwrap();
    let (of_all, of_one_country) = defects();
    let all = of_all.iter().chain(&of_one_country).map(|(name, _)| *name);
    let idle: Vec<_> = all.filter(|name| !checked.contains_key(name)).collect();
    assert!(idle.is_empty(), "no document had {idle:?}");
}

/// `change` in `doc`: an object field by field, anything else in place of what is there.
fn changed(mut doc: Value, change: Value) -> Value {
    match change {
        Value::Object(fields) if doc.is_object() => {
            for (name, value) in fields {
                doc[&name] = changed(doc[&name].take(), value);
            }
            doc
        }
        _ => change,
    }
}

/// What the rules only advise is said at its field too: all that they advise on a document, in one release or another.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn a_warning_is_said_at_its_field() {
    let specs = of_json();
    let loaded = rules_of(&specs);
    let said = |doc: &Value| {
        let spec = spec::parse_list(doc["specification"].as_str().into_iter()).unwrap()[0];
        let xml = prepared(doc).unwrap_or_else(|p| panic!("{p:?}"));
        let mut said = BTreeSet::new();
        for release in rules::releases(spec, false) {
            let found = loaded.check(spec, false, release.from, &xml).unwrap().warnings;
            let judge = json_doc::Judge { version: fiscenvo_asp::pint::CURRENT, official: &loaded, day: release.from };
            let warnings = json_doc::errors(doc.to_string().as_bytes(), &found, judge);
            let rule = |w: &Value| w["rule"].as_str().unwrap().to_string();
            said.extend(warnings.as_array().unwrap().iter().map(|w| format!("{} {}", rule(w), path_of(w))));
        }
        said.into_iter().collect::<Vec<_>>()
    };
    let address = |country: &str| json!({ "line": "x", "subdivision": "x", "country": country });
    let of_country = |seller: Value, buyer: Value, more: Value| {
        changed(changed(json_example("bis-billing-3"), json!({ "seller": seller, "buyer": buyer })), more)
    };

    let german = json!({
        "type_code": "71",
        "seller": { "contact": { "telephone": "ab", "email": "abc" } },
        "payment_means": [
            { "code": "58", "account": { "id": "DE75512108001245126199" } },
            { "code": "58", "account": { "id": "DE1" } },
            { "code": "59", "mandate": { "id": "M", "creditor_id": "DE98ZZZ09999999999", "payer_account": "x" } },
            { "code": "48", "card": { "number": "123456789012", "network": "VISA" } },
        ],
    });
    let xrechnung = changed(json_example("xrechnung"), german);
    let expected = [
        "BR-51 payment_means[3].card.number",
        "BR-DE-17 type_code",
        "BR-DE-19 payment_means[1].account.id",
        "BR-DE-20 payment_means[2].mandate.payer_account",
        "BR-DE-27 seller.contact.telephone",
        "BR-DE-28 seller.contact.email",
    ];
    assert_eq!(said(&xrechnung), expected);
    let uri = json!([{ "id": "A", "uri": "https://seller.example/a" }, { "id": "B", "uri": "seller.example/b" }]);
    let bis = json!({ "specification": "bis-billing-3", "attachments": uri });
    let expected = expected.map(|w| w.replace("BR-DE-", "DE-R-0"));
    assert_eq!(said(&changed(xrechnung, bis)), [&expected[..], &["DE-R-T02 attachments[1].uri".into()]].concat());
    let corrected = changed(json_example("xrechnung"), json!({ "type_code": "384" }));
    assert_eq!(said(&corrected), ["BR-DE-26 preceding_invoices"]);
    assert_eq!(said(&changed(corrected, json!({ "specification": "bis-billing-3" }))), ["DE-R-026 preceding_invoices"]);

    let dutch = json!({
        "tax_point_date": "2026-12-14",
        "tax_point_date_code": "35",
        "vat_accounting": { "currency": "SEK", "vat_total": "1.00" },
        "preceding_invoices": [{ "number": "1" }, { "number": "2", "issue_date": "2026-12-01" }],
        "seller": {
            "tax_registration_id": "1",
            "legal_form": "x",
            "identifiers": [{ "id": "1" }, { "id": "1", "scheme": "0217" }],
            "address": address("NL"),
        },
        "buyer": { "vat_id": "NL1", "address": address("NL"), "endpoint": "9944:1" },
        "payee": { "name": "P", "legal_registration_id": "1", "legal_registration_scheme": "0190" },
        "tax_representative": { "name": "R", "vat_id": "NL123456789B01", "address": address("BE") },
        "delivery": { "address": address("BE"), "location": { "id": "1" } },
        "payment_means": [{ "code": "58", "name": "x", "account": { "id": "1", "name": "x", "branch": "x" } }],
        "charges": [{ "amount": "1", "reason": "x", "reason_code": "FC", "vat": { "category": "S", "rate": "21" } }],
    });
    let mut dutch = changed(json_example("nlcius"), dutch);
    dutch["buyer"]["identifiers"] = json!([{ "id": "1", "scheme": "0106" }]);
    dutch["lines"][1]["vat"] = json!({ "category": "E", "exemption_reason_code": "VATEX-EU-132" });
    let expected = [
        "BR-NL-19 vat_accounting.currency",
        "BR-NL-20 tax_point_date",
        "BR-NL-21 tax_point_date_code",
        "BR-NL-24 preceding_invoices[1].issue_date",
        "BR-NL-25 seller.tax_registration_id",
        "BR-NL-26 seller.legal_form",
        "BR-NL-27-1 seller.address.line",
        "BR-NL-27-2 buyer.address.line",
        "BR-NL-27-3 tax_representative.address.line",
        "BR-NL-27-4 delivery.address.line",
        "BR-NL-28-1 seller.address.subdivision",
        "BR-NL-28-2 buyer.address.subdivision",
        "BR-NL-28-3 tax_representative.address.subdivision",
        "BR-NL-28-4 delivery.address.subdivision",
        "BR-NL-29 payment_means[0].name",
        "BR-NL-30 payment_means[0].account.name",
        "BR-NL-31 payment_means[0].account.branch",
        "BR-NL-32-1 charges[0].reason_code",
        "BR-NL-33 vat_accounting.vat_total",
        "BR-NL-35 lines[1].vat.exemption_reason_code",
        "BR-NL-36 buyer.identifiers[0]",
        "BR-NL-37 payee.legal_registration_id",
        "BR-NL-38-1 buyer.endpoint",
        "BR-NL-38-2 buyer.vat_id",
        "BR-NL-39 seller.identifiers[1]",
    ];
    assert_eq!(said(&dutch), expected);

    // (The rules take a country from the VAT identifier first.)
    let bare = |country: &str| {
        let address = json!({ "street": null, "city": null, "postal_code": null, "country": country });
        json!({ "vat_id": null, "address": address })
    };
    let slovak = of_country(bare("SK"), bare("SK"), json!({ "type_code": "384" }));
    let expected = [
        "SK-R-001 preceding_invoices",
        "SK-R-002 seller.address.street",
        "SK-R-003 seller.address.city",
        "SK-R-004 seller.address.postal_code",
        "SK-R-005 buyer.address.street",
        "SK-R-006 buyer.address.city",
        "SK-R-007 buyer.address.postal_code",
    ];
    assert_eq!(said(&slovak), expected);
    let account = |id: &str, branch: &str| json!({ "code": "30", "account": { "id": id, "branch": branch } });
    let means = [
        account("abcdefghi", "SE:PLUSGIRO"),
        account("x", "SE:BANKGIRO"),
        json!({ "code": "50" }),
        json!({ "code": "31" }),
    ];
    let expected = [
        "SE-R-007 payment_means[0].account.id",
        "SE-R-008 payment_means[1].account.id",
        "SE-R-009 payment_means[1].account.id",
        "SE-R-010 payment_means[0].account.id",
        "SE-R-011 payment_means[2].code",
        "SE-R-012 payment_means[3].code",
    ];
    assert_eq!(said(&of_country(bare("SE"), bare("SE"), json!({ "payment_means": means }))), expected);
    assert_eq!(said(&of_country(bare("NO"), json!({}), json!({}))), ["NO-R-002 seller.tax_registration_id"]);
    assert_eq!(said(&of_country(bare("IS"), json!({}), json!({ "type_code": "71" }))), ["IS-R-001 type_code"]);
    let greek = json!({ "vat_id": "EL1", "address": { "country": "GR" } });
    assert_eq!(said(&of_country(greek, json!({}), json!({}))), ["GR-S-008-1 attachments", "GR-S-011 seller.vat_id"]);

    // The forms of identifiers, wherever they are.
    let id = |scheme: &str| json!({ "id": "1", "scheme": scheme });
    let seller = json!({ "vat_id": "LU1", "identifiers": [id("0201")] });
    let buyer = json!({ "vat_id": "BE1", "endpoint": "9907:1", "legal_registration": id("0210") });
    let payee = json!({
        "name": "P",
        "identifier": { "id": "IT00743110158", "scheme": "0211" },
        "legal_registration_id": "1",
        "legal_registration_scheme": "0240",
    });
    let expected = [
        "PEPPOL-COMMON-R044 seller.identifiers[0]",
        "PEPPOL-COMMON-R045 buyer.legal_registration",
        "PEPPOL-COMMON-R046 buyer.endpoint",
        "PEPPOL-COMMON-R047 payee.identifier",
        "PEPPOL-COMMON-R058 seller.vat_id",
        "PEPPOL-COMMON-R059 payee.legal_registration_id",
        "PEPPOL-COMMON-R062 buyer.vat_id",
    ];
    assert_eq!(said(&of_country(seller, buyer, json!({ "payee": payee }))), expected);
}

/// What the next release will refuse is said at its field too: of several that a rule can be about at the wrong one.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn a_warning_of_the_next_release_is_said_at_its_field() {
    let spec = of_json()[0];
    let loaded = rules_of(&[spec]);
    let mut doc = json_example(spec.name);
    let payee = json!({ "name": "P", "legal_registration_id": "1234567", "legal_registration_scheme": "0106" });
    doc["payee"] = payee;
    let day = rules::releases(spec, false)[1].from.previous_day().unwrap();
    let xml = prepared(&doc).unwrap();
    assert_eq!(loaded.check(spec, false, day, &xml).unwrap().errors, []);
    let ahead = loaded.ahead(spec, false, day, &xml);
    let judge = json_doc::Judge { version: fiscenvo_asp::pint::CURRENT, official: &loaded, day };
    let warnings = json_doc::errors(doc.to_string().as_bytes(), &ahead, judge);
    let said = |w: &Value| (w["rule"].as_str().unwrap().to_string(), w["path"].as_str().unwrap_or("?").to_string());
    let said: Vec<_> = warnings.as_array().unwrap().iter().map(said).collect();
    assert_eq!(said, [("PEPPOL-COMMON-R054".to_string(), "payee.legal_registration_id".to_string())], "{warnings}");
}

/// Finding the fields of a large document costs no more than the search's budget and the check that it ends in: those
/// of the document first, then those of its lines as far as the budget goes.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn the_fields_of_a_large_json_document_are_found_within_the_budget() {
    let spec = of_json()[0];
    let loaded = rules_of(&[spec]);
    let mut doc = json_example(spec.name);
    doc["buyer"]["identifiers"] = json!([{ "id": "1", "scheme": "QQQQ" }]);
    doc["buyer"]["endpoint"] = json!("0088:4006381333932");
    let mut line = doc["lines"][0].clone();
    line["item"]["standard_id"] = json!({ "id": "1", "scheme": "QQQQ" });
    let mut lines = vec![line; 1500];
    lines[1]["item"]["origin_country"] = json!("QQ");
    lines[1400]["unit_code"] = json!("QQQQ");
    lines[1401]["item"]["classifications"] = json!([{ "code": "1", "list_id": "QQQ" }]);
    lines[1402]["allowances"] = json!([{ "amount": "0.00", "reason_code": "QQQ" }]);
    lines[1403]["charges"] = json!([{ "amount": "0.00", "reason_code": "QQQ" }]);
    lines[1404]["period"] = json!({ "start_date": "2026-11-20", "end_date": "2026-11-10" });
    doc["lines"] = json!(lines);
    let xml = prepared(&doc).unwrap();
    let judge = json_doc::Judge::today(fiscenvo_asp::pint::CURRENT, &loaded);
    let found = loaded.check(spec, false, judge.day, &xml).unwrap().errors;
    let work = einvoice_xpath_eval::WorkLimit::from_here(0);
    let errors = json_doc::errors(doc.to_string().as_bytes(), &found, judge);
    // (Two stylesheets, each within what was left.)
    assert!((100_000_000..200_000_000).contains(&work.used()), "{} units", work.used());
    let paths: BTreeSet<_> = errors.as_array().unwrap().iter().filter_map(|e| e["path"].as_str()).collect();
    // (One mistake in every line shows in the first.)
    for found in ["buyer.identifiers[0].scheme", "buyer.endpoint", "lines[0].item.standard_id.scheme"] {
        assert!(paths.contains(found), "{found}: {errors}");
    }
    assert!(paths.iter().any(|p| p.starts_with("lines[1")) && paths.iter().any(|p| p.contains("[*]")), "{errors}");
    // (What the search did not come to is not blamed on the document's own allowance.)
    assert!(!paths.iter().any(|p| p.starts_with("allowances") || p.starts_with("charges")), "{errors}");
}

/// The rules that no document we write can break: what the model requires or has once or we check before, codes and
/// identifiers of our own, elements that we do not write, totals and breakdowns that we calculate, and the rules of
/// profiles that we do not write.
const KEPT: &str = "? BR-01..16 BR-18..28 BR-31..32 BR-36..37 BR-41 BR-43 BR-45..50 BR-52..57 BR-62..63 BR-65 \
    BR-AE-01 BR-AE-08..10 BR-AF-01 BR-AF-08..10 BR-AG-01 BR-AG-08..10 BR-B-01..02 BR-CL-17..18 BR-CO-04..08 \
    BR-CO-10..14 BR-CO-16 BR-CO-18..20 BR-DE-14 BR-DE-21 BR-DE-CVD-01..05 BR-DE-CVD-06-a BR-DE-CVD-06-b \
    BR-DEC-01..28 BR-DEX-01..14 BR-E-01 BR-E-08..10 BR-G-01 BR-G-08..10 BR-IC-01 BR-IC-08..11 BR-IG-01 \
    BR-IG-08..10 BR-IP-01 BR-IP-08..10 BR-O-01 BR-O-08..10 BR-S-01 BR-S-08..10 BR-TMP-6 BR-TMP-CVD-01 BR-Z-01 \
    BR-Z-08..10 DE-R-014 \
    PEPPOL-EN16931-F001 PEPPOL-EN16931-P0104..0111 PEPPOL-EN16931-R001..002 PEPPOL-EN16931-R004 \
    PEPPOL-EN16931-R007..010 PEPPOL-EN16931-R020 PEPPOL-EN16931-R040..046 PEPPOL-EN16931-R051..055 \
    PEPPOL-EN16931-R080 PEPPOL-EN16931-R100..101 \
    PEPPOL-EN16931-R120..121 PEPPOL-EN16931-R130 PEPPOL-EN16931-R141..276 SI-UBL-2 UBL-CR-001..682 UBL-DT-01..28 \
    UBL-SR-01..15 UBL-SR-17..18 UBL-SR-22..28 UBL-SR-30..43 UBL-SR-45 UBL-SR-48..53 UBL-SR-56..59";

/// Each rule of every release names the JSON field it is about, whether it refuses or advises, or is about no one field
/// (`OF_NO_FIELD`), or is one that a JSON document cannot break: a new release with a new rule says so here.
#[test]
#[ignore = "downloads the official rules; run explicitly"]
fn every_official_rule_has_its_json_field() {
    let kept = |rule: &str| {
        KEPT.split_whitespace().any(|entry| match entry.split_once("..") {
            Some((from, to)) => {
                let end = format!("{}{to}", &from[..from.len() - to.len()]);
                rule.len() == from.len() && (from..=end.as_str()).contains(&rule)
            }
            None => entry == rule,
        })
    };
    let specs = of_json();
    rules_of(&specs); // (fetches the archives and checks their sums)
    let mut rules = BTreeSet::new();
    for spec in &specs {
        for release in [false, true].into_iter().flat_map(|self_billed| rules::releases(spec, self_billed)) {
            for sheet in release.stylesheets {
                let xslt = String::from_utf8(stylesheet(sheet)).unwrap();
                let xslt = peppol::xml::Document::parse(&xslt).unwrap();
                for (i, _) in xslt.nodes.iter().enumerate() {
                    let named = |n: usize, name: &str| xslt.element(n).is_some_and(|e| e.local == name);
                    if !named(i, "failed-assert") && !named(i, "successful-report") {
                        continue;
                    }
                    let says = |what: &str| {
                        let given = xslt.children(i).filter(|c| named(*c, "attribute"));
                        given.into_iter().find(|c| xslt.attr(*c, None, "name") == Some(what)).map(|c| xslt.text(c))
                    };
                    if says("flag").or(says("role")).as_deref() != Some("information") {
                        rules.insert(says("id").unwrap_or("?".into()));
                    }
                }
            }
        }
    }
    assert!(rules.len() > 1200, "{}", rules.len());
    let official = Default::default();
    let judge = json_doc::Judge::today(fiscenvo_asp::pint::CURRENT, &official);
    let mut wrong = Vec::new();
    for rule in rules {
        let found = json_doc::errors(br#"{ "specification": "bis-billing-3" }"#, &[ubl::fatal(&rule, "")], judge);
        if found[0].get("path").is_some() == (kept(&rule) || OF_NO_FIELD.contains(&rule.as_str())) {
            wrong.push(rule);
        }
    }
    assert!(wrong.is_empty(), "in both lists, or in neither: {wrong:?}");
}
