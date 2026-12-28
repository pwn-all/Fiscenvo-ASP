//! The official rules of every specification but PINT AE (whose rules are `pint`), run in this process: the published
//! Schematron, compiled to XSLT, on the XSLT engine of `third_party/`. The structure (the UBL 2.1 XSD) is `ubl::shape`'s.
//!
//! OpenPeppol's terms forbid redistributing its files, so none is in this repository or our image: `migrate` (and
//! `serve`) fetches the archives the enabled specifications need, each pinned by SHA-256, into the database, where
//! every replica finds them; `rules-import` takes them from a file where there is no internet access. The archives are
//! those of phive-rules (Maven Central: immutable, one address per version), compared with the publishers' files by
//! `scripts/compare-rules.py`; `tests/official_rules.rs` compares this engine with Saxon-HE.
//!
//! A specification changes its rules on the date OpenPeppol's table makes a release mandatory ([`Release::from`]). No
//! rules, or a failure of the engine, is no verdict: nothing is accepted or refused on it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use einvoice_xslt_exec::{Executable, ResultObserver, TransformOptions};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{Date, macros::date};

use crate::AppState;
use crate::spec::Spec;
use crate::ubl::Violation;

/// An archive of phive-rules: its module and the SHA-256 of `<module>-5.1.4.jar`.
#[derive(Debug, PartialEq, Eq)]
pub struct Archive {
    module: &'static str,
    sha256: &'static str,
}

impl Archive {
    fn file(&self) -> String {
        format!("{}-{PHIVE}.jar", self.module)
    }

    pub fn url(&self) -> String {
        format!("{MAVEN}/{}/{PHIVE}/{}", self.module, self.file())
    }
}

const PHIVE: &str = "5.1.4";
const MAVEN: &str = "https://repo1.maven.org/maven2/com/helger/phive/rules";
/// Larger than any archive of the list.
const MAX_ARCHIVE: usize = 16 * 1024 * 1024;
/// Larger than any stylesheet of the list.
const MAX_STYLESHEET: u64 = 8 * 1024 * 1024;

static EN16931: Archive = Archive {
    module: "phive-rules-en16931",
    sha256: "1c11721e2318ccbeac914573afc4c66f25ee038761ba25ba28e9b3f3d79b68c6",
};
static PEPPOL: Archive = Archive {
    module: "phive-rules-peppol",
    sha256: "5dab1a97c1dc2cfb0781c45aa7fc7555d49d49deac9b3c617a5b13e8fb8c6ee7",
};
static PINT: Archive = Archive {
    module: "phive-rules-peppol-pint",
    sha256: "788eca4ce42e4fdf6ec33aec7776e3cafcab6d8a5fb9204d5c92a669ac6785ae",
};
static XRECHNUNG: Archive = Archive {
    module: "phive-rules-xrechnung",
    sha256: "714938b8bc23271ff5c83e4a780edb79c1da94099fe98a02d81a687289c1ed93",
};
static NLCIUS: Archive = Archive {
    module: "phive-rules-simplerinvoicing",
    sha256: "0d36b0ebbba6a18d8dbb8614d515d931082621a511b0bf489fd608dd54e3e440",
};
static ARCHIVES: [&Archive; 5] = [&EN16931, &PEPPOL, &PINT, &XRECHNUNG, &NLCIUS];

/// One release of a specification's rules.
#[derive(Debug, PartialEq, Eq)]
pub struct Release {
    pub version: &'static str,
    /// The first day it is the one to use (https://peppol.org/documentation/technical-documentation/post-award-documentation/).
    pub from: Date,
    /// Archives and paths below `external/schematron/`.
    pub stylesheets: &'static [(&'static Archive, &'static str)],
}

/// In force already when this list was made.
const NOW: Date = date!(2026 - 12 - 14);
const Q4_BIS: Date = date!(2027 - 02 - 22);
const Q4_PINT: Date = date!(2027 - 03 - 08);

macro_rules! releases {
    ($($version:literal from $from:ident: $($archive:ident $path:expr),+;)+) => {
        {
            static RELEASES: &[Release] =
                &[$(Release { version: $version, from: $from, stylesheets: &[$((&$archive, $path)),+] }),+];
            RELEASES
        }
    };
}

/// PINT: the shared rules, then the jurisdiction's.
macro_rules! pint {
    ($($version:literal from $from:ident $dir:literal;)+) => {
        releases!($($version from $from:
            PINT concat!($dir, "/PINT-UBL-validation-preprocessed.xslt"),
            PINT concat!($dir, "/PINT-jurisdiction-aligned-rules.xslt");)+)
    };
}

/// The releases of a specification's rules, oldest first; none for PINT AE.
pub fn releases(spec: &Spec, self_billed: bool) -> &'static [Release] {
    match (spec.name, self_billed) {
        ("bis-billing-3", false) => releases! {
            "3.0.22" from NOW: PEPPOL "openpeppol/2026.5/xslt/CEN-EN16931-UBL.xslt",
                               PEPPOL "openpeppol/2026.5/xslt/PEPPOL-EN16931-UBL.xslt";
            "3.1.0" from Q4_BIS: PEPPOL "openpeppol/2026.11/xslt/CEN-EN16931-UBL.xslt",
                                 PEPPOL "openpeppol/2026.11/xslt/PEPPOL-EN16931-UBL.xslt";
        },
        ("bis-billing-3", true) => releases! {
            "3.0.22" from NOW: PEPPOL "openpeppol/2026.5/xslt/CEN-EN16931-UBL.xslt",
                               PEPPOL "openpeppol/2026.5/xslt/PEPPOL-EN16931-UBL-SB.xslt";
            "3.1.0" from Q4_BIS: PEPPOL "openpeppol/2026.11/xslt/CEN-EN16931-UBL.xslt",
                                 PEPPOL "openpeppol/2026.11/xslt/PEPPOL-EN16931-UBL-SB.xslt";
        },
        ("xrechnung", _) => releases! {
            "3.0.2" from NOW: EN16931 "1.3.16/ubl/EN16931-UBL-validation.xslt",
                              XRECHNUNG "3.0.2/XRechnung-UBL-validation.xslt";
        },
        // The CEN rules are part of the file.
        ("nlcius", _) => releases! {
            "2.0.3.13" from NOW: NLCIUS "simplerinvoicing/si-ubl-2.0.3.13.xslt";
            "2.0.3.14" from Q4_BIS: NLCIUS "simplerinvoicing/si-ubl-2.0.3.14.xslt";
        },
        ("pint-eu", _) => releases! {
            "1.1.1" from NOW: PINT "pint-eu/1.1.1/xslt/PINT-EN16931-aligned-rules.xslt",
                              PINT "pint-eu/1.1.1/xslt/PINT-UBL-validation-preprocessed.xslt",
                              PINT "pint-eu/1.1.1/xslt/PINT-jurisdiction-aligned-rules.xslt";
            "1.1.2" from Q4_PINT: PINT "pint-eu/1.1.2/xslt/PINT-EN16931-aligned-rules.xslt",
                                  PINT "pint-eu/1.1.2/xslt/PINT-UBL-validation-preprocessed.xslt",
                                  PINT "pint-eu/1.1.2/xslt/PINT-jurisdiction-aligned-rules.xslt";
        },
        ("pint-sg", _) => pint! { "1.4.1" from NOW "pint-sg/1.4.1/xslt"; "1.5.0" from Q4_PINT "pint-sg/1.5.0/xslt"; },
        ("pint-my", false) => {
            pint! { "1.3.1" from NOW "pint-my/1.3.1/xslt/billing"; "1.3.2" from Q4_PINT "pint-my/1.3.2/xslt/billing"; }
        }
        ("pint-my", true) => {
            pint! { "1.3.1" from NOW "pint-my/1.3.1/xslt/selfbilling"; "1.3.2" from Q4_PINT "pint-my/1.3.2/xslt/selfbilling"; }
        }
        ("pint-om", false) => pint! { "1.0.1" from NOW "pint-om/1.0.1/billing"; },
        ("pint-om", true) => pint! { "1.0.1" from NOW "pint-om/1.0.1/selfbilling"; },
        ("pint-aunz", false) => {
            pint! { "1.1.3" from NOW "pint-aunz/1.1.3/xslt/billing"; "1.1.4" from Q4_PINT "pint-aunz/1.1.4/xslt/billing"; }
        }
        ("pint-aunz", true) => {
            pint! { "1.1.3" from NOW "pint-aunz/1.1.3/xslt/selfbilling"; "1.1.4" from Q4_PINT "pint-aunz/1.1.4/xslt/selfbilling"; }
        }
        ("pint-jp", false) => {
            pint! { "1.1.3" from NOW "pint-jp/1.1.3/xslt"; "1.2.0" from Q4_PINT "pint-jp/1.2.0/xslt"; }
        }
        ("pint-jp", true) => {
            pint! { "1.1.3" from NOW "pint-jp-sb/1.1.3/xslt"; "1.2.0" from Q4_PINT "pint-jp-sb/1.2.0/xslt"; }
        }
        ("pint-jp-nontax", _) => {
            pint! { "1.1.3" from NOW "pint-jp-ntr/1.1.3/xslt"; "1.2.0" from Q4_PINT "pint-jp-ntr/1.2.0/xslt"; }
        }
        _ => &[],
    }
}

/// The releases of the enabled specifications, with what each is for.
fn wanted(enabled: &[&'static Spec]) -> impl Iterator<Item = (&'static Spec, bool, &'static [Release])> {
    enabled
        .iter()
        .flat_map(|s| [false, true].map(|sb| (*s, sb)))
        .filter(|(s, sb)| !s.is_uae() && s.has(*sb))
        .map(|(s, sb)| (s, sb, releases(s, sb)))
}

/// The archives the enabled specifications need.
pub fn archives(enabled: &[&'static Spec]) -> BTreeMap<&'static str, &'static Archive> {
    wanted(enabled).flat_map(|(_, _, r)| r).flat_map(|r| r.stylesheets).map(|(a, _)| (a.sha256, *a)).collect()
}

/// A specification's releases, ready to run: the first day of each and its stylesheets.
type Ready = Vec<(Date, Vec<Executable>)>;

/// The most units of work (nodes read, expressions evaluated) that a stylesheet may take on a document: twice what all those
/// of a specification take together on the largest invoice of ordinary lines that the parser reads (18 000 of them, PINT EU).
/// Some rules compare each element, or each digit of a number, with each other one: this many units are 10 s at most.
const MAX_WORK: u32 = if cfg!(test) { 1_000_000 } else { 500_000_000 };

/// The rules a process has loaded.
#[derive(Default)]
pub struct Rules(BTreeMap<(&'static str, bool), Ready>);

fn hex_sum(b: &[u8]) -> String {
    crate::crypto::hex(&Sha256::digest(b))
}

/// Puts the archives of the enabled specifications that the database does not hold yet into it.
pub async fn fetch(db: &PgPool, http: &reqwest::Client, enabled: &[&'static Spec]) -> Result<(), String> {
    for a in archives(enabled).values() {
        let stored: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM rule_archives WHERE sha256 = $1)")
            .bind(a.sha256)
            .fetch_one(db)
            .await
            .map_err(|e| format!("validation rules: {e}"))?;
        if stored {
            continue;
        }
        let url = a.url();
        let failed = |e: String| format!("validation rules: {url}: {e} (without internet access: `rules-import`)");
        let res = http.get(&url).send().await.map_err(|e| failed(crate::net::why(e)))?;
        if !res.status().is_success() {
            return Err(failed(format!("HTTP {}", res.status())));
        }
        let jar = crate::net::capped(res, MAX_ARCHIVE).await.map_err(failed)?;
        import(db, &jar).await.map_err(failed)?;
        tracing::info!(archive = a.module, version = PHIVE, "validation rules stored");
    }
    Ok(())
}

/// Stores one archive of the list, known by its sum; its name.
pub async fn import(db: impl sqlx::PgExecutor<'_>, jar: &[u8]) -> Result<String, String> {
    let sum = hex_sum(jar);
    let a = ARCHIVES.iter().find(|a| a.sha256 == sum).ok_or_else(|| {
        let names = ARCHIVES.map(Archive::file).join(", ");
        format!("SHA-256 {sum} is not that of an archive this release uses ({names})")
    })?;
    sqlx::query("INSERT INTO rule_archives (sha256, name, content) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
        .bind(a.sha256)
        .bind(a.file())
        .bind(jar)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
    Ok(a.file())
}

/// Loads and compiles the rules of the enabled specifications from the database.
pub async fn load(db: &PgPool, enabled: &[&'static Spec]) -> Result<Rules, String> {
    let mut jars = BTreeMap::new();
    for a in archives(enabled).values() {
        let jar: Option<Vec<u8>> = sqlx::query_scalar("SELECT content FROM rule_archives WHERE sha256 = $1")
            .bind(a.sha256)
            .fetch_optional(db)
            .await
            .map_err(|e| format!("validation rules: {e}"))?;
        let jar = jar.ok_or_else(|| {
            format!(
                "the validation rules {} are not in the database: run `fiscenvo-asp migrate` with the same COUNTRY and PEPPOL_SPECIFICATIONS, or `rules-import`",
                a.file()
            )
        })?;
        jars.insert(a.sha256, jar);
    }
    let enabled = enabled.to_vec();
    tokio::task::spawn_blocking(move || compile(&jars, &enabled)).await.map_err(|e| format!("validation rules: {e}"))?
}

/// The rules of the enabled specifications, from their archives by SHA-256.
pub fn compile(jars: &BTreeMap<&'static str, Vec<u8>>, enabled: &[&'static Spec]) -> Result<Rules, String> {
    let mut rules = Rules::default();
    for (spec, self_billed, releases) in wanted(enabled) {
        let mut ready = Ready::new();
        for r in releases {
            let mut sheets = Vec::new();
            for (archive, path) in r.stylesheets {
                let failed = |e: String| format!("validation rules of {} {}: {path}: {e}", spec.name, r.version);
                let jar = jars.get(archive.sha256).ok_or_else(|| failed("no archive".into()))?;
                // The database is not this program: what it hands back is the pinned file or nothing.
                if hex_sum(jar) != archive.sha256 {
                    return Err(failed("the stored archive is damaged".into()));
                }
                let xslt = entry(jar, &format!("external/schematron/{path}")).map_err(failed)?;
                let sheet = einvoice_xslt::load(&without_locations(&xslt)).map_err(|e| failed(e.to_string()))?;
                sheets.push(Executable::new(&sheet).map_err(|e| failed(e.to_string()))?);
            }
            ready.push((r.from, sheets));
        }
        rules.0.insert((spec.name, self_billed), ready);
    }
    Ok(rules)
}

/// The stylesheet without the location that it writes to each finding. We do not read it, and it counts the siblings before
/// the element: a document with one mistake on thousands of lines would take a processor for many minutes.
fn without_locations(xslt: &str) -> String {
    let (open, close) = ("<xsl:attribute name=\"location\">", "</xsl:attribute>");
    let mut parts = xslt.split(open);
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        match part.split_once(close) {
            // (With its line ends: an error names the line of the published stylesheet.)
            Some((cut, rest)) => {
                out.extend(cut.matches('\n'));
                out.push_str(rest);
            }
            None => out.extend([open, part]),
        }
    }
    out
}

/// One file of a ZIP archive whose sum was checked (so its form is known: no encryption, no ZIP64).
fn entry(zip: &[u8], name: &str) -> Result<String, String> {
    let at = |o: usize, n: usize| -> Option<usize> {
        let b = zip.get(o..o.checked_add(n)?)?;
        Some(b.iter().rev().fold(0, |v, x| v << 8 | usize::from(*x)))
    };
    let find = || -> Option<(usize, usize, usize)> {
        let end = zip.windows(4).rposition(|w| w == b"PK\x05\x06")?;
        let mut o = at(end + 16, 4)?;
        for _ in 0..at(end + 10, 2)? {
            let (len, extra, comment) = (at(o + 28, 2)?, at(o + 30, 2)?, at(o + 32, 2)?);
            if zip.get(o + 46..o + 46 + len)? == name.as_bytes() {
                let local = at(o + 42, 4)?;
                let data = local + 30 + at(local + 26, 2)? + at(local + 28, 2)?;
                return Some((data, at(o + 20, 4)?, at(o + 10, 2)?));
            }
            o += 46 + len + extra + comment;
        }
        None
    };
    let (data, size, method) = find().ok_or("not in the archive")?;
    let packed = zip.get(data..data + size).ok_or("cut short")?;
    let mut out = String::new();
    match method {
        0 => (&mut &packed[..]).take(MAX_STYLESHEET).read_to_string(&mut out),
        8 => flate2::read::DeflateDecoder::new(packed).take(MAX_STYLESHEET).read_to_string(&mut out),
        m => return Err(format!("compression method {m}")),
    }
    .map_err(|e| e.to_string())?;
    Ok(out)
}

/// As many findings as a client can use: they are stored, answered and sent on in the status message.
pub(crate) const MAX_FINDINGS: usize = 100;
/// A finding's text is collected this far (a value of the document can stand in it), and then cut to fit.
const MAX_TEXT: usize = 8 * 1024;

/// The findings of an SVRL report that refuse a document, as they are written.
#[derive(Default)]
struct Findings {
    found: Vec<Violation>,
    seen: BTreeSet<(String, String)>,
    depth: usize,
    /// A finding being read: its depth, rule, whether it refuses, and its text.
    open: Option<(usize, String, bool, String)>,
}

impl ResultObserver for Findings {
    fn start_element(&mut self, name: &einvoice_xpath::QName, attributes: &[(einvoice_xpath::QName, String)]) {
        self.depth += 1;
        if matches!(name.local.as_str(), "failed-assert" | "successful-report") {
            let get = |k: &str| attributes.iter().find(|(n, _)| n.local == k).map(|(_, v)| v.as_str());
            // An unknown severity refuses: nothing else stands behind these rules. PINT OM puts it into the role.
            let harmless = matches!(get("flag").or(get("role")), Some("warning" | "information"));
            self.open = Some((self.depth, get("id").unwrap_or("?").to_string(), !harmless, String::new()));
        }
    }

    fn end_element(&mut self) {
        if let Some((depth, rule, refuses, text)) = self.open.take() {
            if depth != self.depth {
                self.open = Some((depth, rule, refuses, text));
            } else if refuses {
                let message = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let v = crate::ubl::fatal(&rule, message);
                // Once each: an invoice can break one rule on every line. Many texts name a value of the line: of those
                // the first are enough.
                if self.found.len() < MAX_FINDINGS && self.seen.insert((v.rule.clone(), v.message.clone())) {
                    self.found.push(v);
                }
            }
        }
        self.depth -= 1;
    }

    fn text(&mut self, text: &str) {
        if let Some((.., t)) = &mut self.open
            && t.len() < MAX_TEXT
        {
            t.push_str(text);
        }
    }

    fn comment(&mut self, _: &str) {}
}

impl Rules {
    /// The official verdict on a document under the release in force on `day`; Err when there is none. CPU work.
    pub fn check(&self, spec: &Spec, self_billed: bool, day: Date, xml: &str) -> Result<Vec<Violation>, String> {
        let releases = self.0.get(&(spec.name, self_billed));
        let sheets = releases.and_then(|r| r.iter().rev().find(|(from, _)| *from <= day).or(r.first()));
        let (_, sheets) = sheets.ok_or_else(|| format!("the official rules of {} are not loaded", spec.name))?;
        let mut findings = Findings::default();
        let options = TransformOptions { max_work: Some(MAX_WORK), ..TransformOptions::default() };
        for sheet in sheets {
            let Err(e) = sheet.transform_compact(xml, None, &options, &mut findings) else {
                continue;
            };
            // Ours, not the document's: another build of the engine may give a verdict.
            if matches!(e.code(), "INTERNAL" | "UNSUPPORTED") {
                return Err(format!("the official rules of {} did not run: {e}", spec.name));
            }
            // The rules stop on some documents of a valid structure (a line without a price where a price is
            // calculated with), on the reference engine too and on every attempt: the document's doing.
            let why = format!("The official rules cannot be evaluated on this document: {e}");
            findings.found.push(crate::ubl::fatal("asp-rules", why));
            (findings.depth, findings.open) = (0, None);
            if e.limit().is_some() {
                // It is refused, and the next stylesheet would take as long again.
                break;
            }
        }
        Ok(findings.found)
    }

    /// Whether the rules of every enabled specification are loaded.
    pub fn has_all(&self, enabled: &[&'static Spec]) -> bool {
        wanted(enabled).all(|(s, sb, _)| self.0.contains_key(&(s.name, sb)))
    }
}

/// [`Rules::check`] today, off the async runtime.
pub async fn check(st: &AppState, spec: &'static Spec, self_billed: bool, xml: &str) -> Result<Vec<Violation>, String> {
    let (rules, xml) = (st.rules.clone(), xml.to_string());
    let day = time::OffsetDateTime::now_utc().date();
    st.compute(move || rules.check(spec, self_billed, day, &xml)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHEET: &str = r#"<xsl:stylesheet version="2.0" xmlns:xsl="http://www.w3.org/1999/XSL/Transform" xmlns:svrl="http://purl.oclc.org/dsdl/svrl" xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xsl:template match="/"><svrl:schematron-output><xsl:apply-templates select="//x"/></svrl:schematron-output></xsl:template>
        <xsl:template match="x"><svrl:failed-assert id="{@id}" flag="{@flag}"><xsl:attribute name="location"><xsl:value-of
            select="xs:decimal('never evaluated')"/></xsl:attribute><svrl:text>is
            <xsl:value-of select="xs:decimal(.)"/></svrl:text></svrl:failed-assert></xsl:template></xsl:stylesheet>"#;

    fn spec(name: &str) -> &'static Spec {
        crate::spec::parse_list([name].into_iter()).unwrap()[0]
    }

    fn rules(sheets: &[(Date, &str)]) -> Rules {
        let sheet = |x: &str| Executable::new(&einvoice_xslt::load(&without_locations(x)).unwrap()).unwrap();
        let ready = sheets.iter().map(|(from, x)| (*from, vec![sheet(x), sheet(SHEET)])).collect();
        Rules(BTreeMap::from([(("pint-sg", false), ready)]))
    }

    #[test]
    fn what_refuses_a_document() {
        let r = rules(&[(NOW, SHEET)]);
        let check = |xml: &str| r.check(spec("pint-sg"), false, NOW, xml);
        let found = |xml: &str| check(xml).unwrap().into_iter().map(|v| (v.rule, v.message)).collect::<Vec<_>>();
        assert_eq!(found("<a/>"), []);
        assert_eq!(found(r#"<a><x id="W" flag="warning">1</x><x id="I" flag="information">1</x></a>"#), []);
        // Once each, though both stylesheets report it, and an unknown severity refuses.
        let one = |id: &str| (id.to_string(), "is 1".to_string());
        assert_eq!(
            found(r#"<a><x id="F" flag="fatal">1</x><x id="F" flag="fatal">1</x><x id="N">1</x></a>"#),
            [one("F"), one("N")]
        );
        // PINT OM reports its own version on every document, with a role and no flag.
        let role = SHEET.replace("flag=", "role=");
        let om = rules(&[(NOW, &role)]).0.remove(&("pint-sg", false)).unwrap().remove(0).1.remove(0);
        let om = Rules(BTreeMap::from([(("pint-om", false), vec![(NOW, vec![om])])]));
        let found_om =
            om.check(spec("pint-om"), false, NOW, r#"<a><x flag="information">1</x><x id="F" flag="fatal">1</x></a>"#);
        assert_eq!(found_om.unwrap().iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), ["F"]);
        // Rules that stop on the document refuse it, and what they found before stands.
        let stopped = found(r#"<a><x id="F" flag="fatal">1</x><x id="W" flag="warning">one</x></a>"#);
        assert_eq!(stopped.iter().map(|(rule, _)| rule.as_str()).collect::<Vec<_>>(), ["F", "asp-rules", "asp-rules"]);
        assert!(stopped[1].1.contains("line 5: FORG0001"), "{stopped:?}");
        let deep = format!("{}{}", "<a>".repeat(100_000), "</a>".repeat(100_000));
        assert_eq!(found(&deep)[0].0, "asp-rules");
        assert!(r.check(spec("pint-sg"), true, NOW, "<a/>").unwrap_err().contains("not loaded"));
        assert!(r.check(spec("pint-my"), false, NOW, "<a/>").unwrap_err().contains("not loaded"));
        assert!(r.has_all(&[spec("pint-ae"), spec("pint-sg")]) && !r.has_all(&[spec("pint-my")]));
    }

    #[test]
    fn as_many_and_as_long_findings_as_a_client_can_use() {
        let r = rules(&[(NOW, &SHEET.replace("xs:decimal(.)", "."))]);
        let long = "é".repeat(20_000);
        let xml: String = (0..200).map(|n| format!(r#"<x id="F" flag="fatal">{n}{long}</x>"#)).collect();
        let found = r.check(spec("pint-sg"), false, NOW, &format!("<a>{xml}</a>")).unwrap();
        // (The second stylesheet stops on the text: that is said too.)
        let (ours, stopped) = found.split_at(100);
        assert!(ours.iter().all(|v| v.rule == "F" && v.message.starts_with("is ") && v.message.ends_with('…')));
        assert_eq!(stopped.iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), ["asp-rules"]);
        assert!(found.iter().all(|v| v.message.chars().count() <= 513));
        // Nor does the engine keep what the observer has read.
        let sheet = without_locations(&SHEET.replace("xs:decimal(.)", "."));
        let sheet = Executable::new(&einvoice_xslt::load(&sheet).unwrap()).unwrap();
        let (options, mut findings) = (TransformOptions::default(), Findings::default());
        let report = sheet.transform_compact(format!("<a>{xml}</a>"), None, &options, &mut findings).unwrap();
        assert!(findings.found.len() == 100 && report.output.len() < 2);
    }

    #[test]
    fn what_the_rules_take_on_a_document_is_bounded() {
        let elements = |n: usize| format!(r#"<a><x id="F" flag="fatal">1</x>{}</a>"#, r#"<y id="F">1</y>"#.repeat(n));
        let digits = |n: usize| format!(r#"<x id="F" flag="fatal">{}</x>"#, "1".repeat(n));
        let codes = "for $i in string-to-codepoints(.) return string-to-codepoints(.)[$i]";
        for (costly, few, many) in [
            ("count(for $y in //y return //y[. = $y])", elements(100), elements(2000)),
            ("count(//y = //y/@id)", elements(100), elements(2000)),
            ("count(1 to 100 * count(//y))", elements(100), elements(20_000)),
            ("count(for $i in 1 to string-length(.) return substring(., $i, 1))", digits(100), digits(10_000)),
            (&format!("count({codes})"), digits(100), digits(10_000)),
        ] {
            let r = rules(&[(NOW, &SHEET.replace("xs:decimal(.)", costly))]);
            let found = |xml: &str| r.check(spec("pint-sg"), false, NOW, xml).unwrap();
            assert!(found(&few).iter().all(|v| v.rule == "F"), "{costly}: {:?}", found(&few));
            let refused = found(&many).pop().unwrap();
            assert!(refused.rule == "asp-rules" && refused.message.contains("units of work"), "{costly}: {refused:?}");
        }
        // Each line asks for a period that the document has not: read from the index, not looked for among all of them.
        let period = SHEET.replace("xs:decimal(.)", "count(for $y in //y return $y/../period/date)");
        let found = rules(&[(NOW, &period)]).check(spec("pint-sg"), false, NOW, &elements(20_000)).unwrap();
        assert!(found.iter().all(|v| v.rule == "F"), "{found:?}");
        // What costs far more than it reads.
        let check = |sheet: &str, xml: &str| rules(&[(NOW, sheet)]).check(spec("pint-sg"), false, NOW, xml).unwrap();
        let number = SHEET.replace("xs:decimal(.)", ". castable as xs:decimal");
        for (n, said) in [(1000, "is true"), (1001, "is false"), (400_000, "is false")] {
            assert_eq!(check(&number, &digits(n))[0].message, said, "{n} digits");
        }
        let itemized = SHEET.replace("xs:decimal(.)", "count(string-to-codepoints(.))");
        assert!(check(&itemized, &digits(1_100_000))[0].message.contains("character by character"));
        let names: String = (0..70_000).map(|n| format!("<n{n}/>")).collect();
        assert!(check(SHEET, &format!("<a>{names}</a>"))[0].message.contains("different names"));
        // A limit that a function meets ends the rules, also where the other operand alone would decide.
        let deep = r#"<xsl:function name="u:deep" xmlns:u="urn:u"><xsl:param name="n"/><xsl:value-of select="u:deep($n)"/></xsl:function></xsl:stylesheet>"#;
        let deep = SHEET.replace("xs:decimal(.)", "u:deep(1) or true()").replace("</xsl:stylesheet>", deep);
        let deep = deep.replacen("xmlns:xs=", "xmlns:u=\"urn:u\" xmlns:xs=", 1);
        assert!(check(&deep, &digits(1))[0].message.contains("LIMIT"));
    }

    #[test]
    fn a_release_applies_from_its_day() {
        let next = SHEET.replace("{@id}", "next");
        let r = rules(&[(NOW, SHEET), (Q4_PINT, &next)]);
        for (day, expected) in [
            (date!(2020 - 01 - 01), "F"),
            (date!(2027 - 03 - 07), "F"),
            (date!(2027 - 03 - 08), "next"),
            (date!(2030 - 01 - 01), "next"),
        ] {
            let found = r.check(spec("pint-sg"), false, day, r#"<x id="F" flag="fatal">1</x>"#).unwrap();
            assert_eq!(found[0].rule, expected, "{day}");
        }
    }

    /// What PINT OM needs of the engine: the day in another time zone.
    #[test]
    fn dates_move_to_another_time_zone() {
        let sheet = r#"<xsl:stylesheet version="2.0" xmlns:xsl="http://www.w3.org/1999/XSL/Transform" xmlns:svrl="http://purl.oclc.org/dsdl/svrl" xmlns:xs="http://www.w3.org/2001/XMLSchema">
            <xsl:template match="/"><svrl:schematron-output><xsl:for-each select="//x"><svrl:failed-assert id="x" flag="fatal"><svrl:text>
            <xsl:value-of select="adjust-date-to-timezone(xs:date(@d), ())"/><xsl:text> </xsl:text>
            <xsl:value-of select="adjust-date-to-timezone(xs:date(@d), xs:dayTimeDuration('PT4H'))"/><xsl:text> </xsl:text>
            <xsl:value-of select="adjust-date-to-timezone(xs:date(@d), xs:dayTimeDuration('-PT3H30M'))"/>
            </svrl:text></svrl:failed-assert></xsl:for-each></svrl:schematron-output></xsl:template></xsl:stylesheet>"#;
        let r = rules(&[(NOW, sheet)]);
        for (date, expected) in [
            ("2027-01-01", "2027-01-01 2027-01-01+04:00 2027-01-01-03:30"),
            ("2027-01-01Z", "2027-01-01 2027-01-01+04:00 2026-12-31-03:30"),
            ("2028-03-01+14:00", "2028-03-01 2028-02-29+04:00 2028-02-29-03:30"),
            ("2026-12-31-12:00", "2026-12-31 2026-12-31+04:00 2026-12-31-03:30"),
        ] {
            let found = r.check(spec("pint-sg"), false, NOW, &format!("<a><x d=\"{date}\"/></a>")).unwrap();
            assert_eq!(found[0].message, expected, "{date}");
        }
        let odd = sheet.replace("'PT4H'", "'PT15H'");
        assert!(Executable::new(&einvoice_xslt::load(&odd).unwrap()).is_err());
    }

    #[test]
    fn every_specification_has_rules_in_order_of_date() {
        for name in crate::spec::names().filter(|n| *n != "pint-ae") {
            for self_billed in [false, true].into_iter().filter(|sb| spec(name).has(*sb)) {
                let r = releases(spec(name), self_billed);
                assert!(r.first().is_some_and(|r| r.from == NOW), "{name}");
                assert!(r.is_sorted_by(|a, b| a.from < b.from), "{name}");
            }
        }
        assert!(archives(&[spec("pint-ae")]).is_empty(), "the UAE's rules are our own");
        assert_eq!(archives(&[spec("pint-ae"), spec("xrechnung")]).len(), 2);
    }

    #[test]
    fn archives_are_read_only_as_pinned() {
        // Two files, one stored and one deflated, as `zip` writes them.
        let zip = include_bytes!("../tests/fixtures/two-files.zip");
        assert_eq!(entry(zip, "a.txt").unwrap(), "stored");
        assert_eq!(entry(zip, "b.txt").unwrap(), "deflated ".repeat(20));
        assert_eq!(entry(zip, "c.txt").unwrap_err(), "not in the archive");
        assert!(entry(b"PK", "a.txt").is_err() && entry(&zip[..zip.len() - 30], "a.txt").is_err());
        let damaged = compile(&BTreeMap::from([(PINT.sha256, zip.to_vec())]), &[spec("pint-sg")]).err().unwrap();
        assert!(damaged.contains("damaged"), "{damaged}");
        assert!(compile(&BTreeMap::new(), &[spec("pint-sg")]).err().unwrap().contains("no archive"));
    }
}
