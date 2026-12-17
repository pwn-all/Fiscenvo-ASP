//! Offline replay and a separate, pinned XSD + Schematron oracle.
mod pint_corpus;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use fiscenvo_asp::{pint, ubl};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Deserialize, Serialize)]
struct Verdict {
    id: String,
    xsd: bool,
    fatal: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aborted: Option<String>,
    #[serde(default)]
    hash: String,
}

type Corpus = BTreeMap<String, String>;

fn hash(xml: &str) -> String {
    Sha256::digest(xml.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Our verdict on every case against the official one, per release (`sets`: release, its corpus and its official
/// rows); each document is parsed once for all releases.
fn check(sets: &[(&str, Corpus, String)]) -> usize {
    let rows: Vec<BTreeMap<String, Verdict>> = sets
        .iter()
        .map(|(_, _, data)| {
            data.lines().map(|row| serde_json::from_str::<Verdict>(row).unwrap()).map(|v| (v.id.clone(), v)).collect()
        })
        .collect();
    // The current release's official fatal rules per case (for the deliberate legacy deviation below).
    let current = sets.iter().position(|(v, _, _)| *v == pint::CURRENT).map(|i| &rows[i]);
    let ids: BTreeSet<&String> = sets.iter().flat_map(|(_, corpus, _)| corpus.keys()).collect();
    let mut stats = vec![(0usize, 0usize, 0usize); sets.len()];
    for id in ids {
        let xml = sets.iter().find_map(|(_, corpus, _)| corpus.get(id)).unwrap();
        let digest = hash(xml);
        let parsed = ubl::parse(xml);
        for (i, (version, corpus, _)) in sets.iter().enumerate() {
            let Some(own) = corpus.get(id) else { continue };
            assert_eq!(own, xml, "{id} differs between releases");
            let Verdict { xsd, fatal, hash: fingerprint, aborted, .. } = rows[i]
                .get(id)
                .unwrap_or_else(|| panic!("{id} has no {version} verdict. Run UPDATE_PINT=1 make pint-diff"));
            assert_eq!(*fingerprint, digest, "{id} changed. Run UPDATE_PINT=1 make pint-diff");
            let (xsd, fatal) = (*xsd, fatal);
            let wrong_structure = parsed.is_ok() != xsd;
            let ours: BTreeSet<_> = match &parsed {
                Ok((u, d)) => pint::check(version, u, d),
                Err(v) => v.clone(),
            }
            .into_iter()
            .map(|v| v.rule)
            .collect();
            let (passed, failures, mismatches) = &mut stats[i];
            let mut expected = fatal.clone();
            // A stylesheet that stopped with a dynamic error (the aligned 1.0.5 rules cast a credit note line's
            // missing net amount; the 1.0.4 rules compare a line document reference's type code as a number) gives
            // no verdict: the official validation fails. We must refuse too, with every rule the completed
            // stylesheet reported.
            if aborted.is_some() {
                if !xsd || ours.is_empty() || !fatal.is_subset(&ours) || wrong_structure {
                    *mismatches += 1;
                    *failures += usize::from(ours.is_empty());
                    eprintln!("{version} {id} aborted={aborted:?} official={fatal:?} ours={ours:?}");
                }
                continue;
            }
            // Stricter than the 1.0.4 artefacts on purpose (pint/money.rs): their credit-note selector misses the
            // TaxTotal, so a VAT breakdown that does not add up passed; ibr-co-14 is applied as the current release
            // applies it to the same case.
            if *version != pint::CURRENT
                && id.contains("/creditnote/")
                && current.and_then(|c| c.get(id)).is_some_and(|v| v.fatal.contains("ibr-co-14"))
            {
                expected.insert("ibr-co-14".to_string());
            }
            // Stricter than both releases on purpose (pint/vat.rs): their aligned-ibrp-s-08 has a second branch that
            // sums the other document kind's lines, so when a standard rated allowance or charge is anywhere, a
            // breakdown that leaves out every line passes. We keep the breakdown equal to the lines and adjustments.
            if ours.difference(fatal).eq(["aligned-ibrp-s-08"].iter().copied())
                && fatal.is_subset(&ours)
                && adjusted_s(xml)
            {
                expected.insert("aligned-ibrp-s-08".to_string());
            }
            let pass = xsd && expected.is_empty();
            *passed += usize::from(pass);
            let wrong = pass != ours.is_empty();
            if wrong || wrong_structure || (xsd && expected != ours) {
                *failures += usize::from(wrong);
                *mismatches += 1;
                eprintln!("{version} {id} xsd={xsd} official={fatal:?} ours={ours:?}");
            }
        }
    }
    let mut total = 0;
    for ((version, corpus, _), (rows, (passed, failures, mismatches))) in sets.iter().zip(rows.iter().zip(stats)) {
        assert_eq!(rows.len(), corpus.len(), "Run UPDATE_PINT=1 make pint-diff");
        eprintln!(
            "{version}: {} cases, {passed} valid, {failures} verdict disagreements, {mismatches} unexpected mismatches",
            corpus.len()
        );
        total += mismatches;
    }
    total
}

/// A standard rated allowance or charge at any level.
fn adjusted_s(xml: &str) -> bool {
    let Ok(doc) = peppol::xml::Document::parse(xml) else { return false };
    (0..doc.nodes.len()).any(|n| {
        doc.is(n, ubl::CAC, "TaxCategory")
            && doc.parent(n).is_some_and(|p| doc.is(p, ubl::CAC, "AllowanceCharge"))
            && doc.child(n, ubl::CBC, "ID").is_some_and(|id| doc.text(id).trim() == "S")
    })
}

fn expectations(version: &str) -> String {
    format!("tests/pint_corpus/expected-{version}.jsonl")
}

#[test]
fn replay_official_verdicts() {
    let sets: Vec<_> = pint::VERSIONS
        .iter()
        .map(|v| (*v, pint_corpus::generate(v), fs::read_to_string(expectations(v)).unwrap()))
        .collect();
    assert_eq!(check(&sets), 0);
}

#[test]
#[ignore = "requires xmllint and Saxon, run make pint-diff"]
fn compare_with_official_releases() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut stale = false;
    let mut sets = Vec::new();
    for version in pint::VERSIONS {
        let corpus = pint_corpus::generate(version);
        let dir = root.join(format!(".cache/pint-diff-{}", std::process::id()));
        fs::create_dir_all(root.join(".cache")).unwrap();
        fs::create_dir(&dir).unwrap();
        for (id, xml) in &corpus {
            let file = dir.join(format!("{id}.xml"));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, xml).unwrap();
        }
        let result = Command::new(root.join("scripts/official-validate.sh"))
            .env("PINT_AE_VERSION", version)
            .arg("--batch")
            .arg(&dir)
            .stderr(std::process::Stdio::inherit())
            .output()
            .unwrap();
        assert!(result.status.success(), "oracle failed for {version} in {}", dir.display());
        let mut coverage: BTreeMap<_, _> =
            fs::read_to_string(dir.join("rules")).unwrap().lines().map(|id| (id.to_owned(), 0usize)).collect();
        let mut rows = String::new();
        for row in String::from_utf8(result.stdout).unwrap().lines() {
            let mut answer: Verdict = serde_json::from_str(row).unwrap();
            answer.hash = hash(&corpus[&answer.id]);
            for id in &answer.fatal {
                *coverage.get_mut(id).unwrap() += 1;
            }
            rows.push_str(&serde_json::to_string(&answer).unwrap());
            rows.push('\n');
        }
        let table: String = coverage.into_iter().map(|(rule, n)| format!("{rule}\t{n}\n")).collect();
        for (path, data) in
            [(expectations(version), rows.clone()), (format!("tests/pint_corpus/coverage-{version}.tsv"), table)]
        {
            if std::env::var("UPDATE_PINT").as_deref() == Ok("1") {
                fs::write(path, data).unwrap();
            } else if fs::read_to_string(&path).ok().as_ref() != Some(&data) {
                eprintln!("{path} is stale. Run UPDATE_PINT=1 make pint-diff");
                stale = true;
            }
        }
        fs::remove_dir_all(dir).unwrap();
        sets.push((*version, corpus, rows));
    }
    let differences = check(&sets);
    assert!(!stale && differences == 0, "{differences} differences");
}
