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

use einvoice_xpath_eval::Clock;
use einvoice_xslt_exec::{Executable, ResultObserver, TransformOptions};
use peppol::xml::{Document, NodeId};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::macros::{date, time};
use time::{Date, OffsetDateTime};

use crate::AppState;
use crate::spec::Spec;
use crate::ubl::{Found, Violation, fatal, place};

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

/// A release, ready to run.
struct Ready {
    version: &'static str,
    from: Date,
    stylesheets: Vec<Executable>,
}

/// The most units of work (nodes read, expressions evaluated) that a stylesheet may take on a document: what all those
/// of a specification take together on the largest invoice of ordinary lines that the parser reads (36 000, PINT EU).
/// Some rules compare each element, or each digit of a number, with each other one: this many units are 10 s at most.
const MAX_WORK: u32 = if cfg!(test) { 1_000_000 } else { 500_000_000 };
/// What a stylesheet of the next release may take beside those in force: more than an invoice of a thousand lines does.
const MAX_WORK_AHEAD: u32 = MAX_WORK / 50;

/// The rules a process has loaded: the releases of each specification, billing or self-billing, oldest first.
#[derive(Default)]
pub struct Rules(BTreeMap<(&'static str, bool), Vec<Ready>>);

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
                sheets.push(stylesheet(&xslt).map_err(failed)?);
            }
            rules.add(spec, self_billed, r.version, r.from, sheets);
        }
    }
    Ok(rules)
}

/// One of a release's stylesheets, compiled.
pub fn stylesheet(xslt: &str) -> Result<Executable, String> {
    let sheet = einvoice_xslt::load(&with_offsets(xslt)).map_err(|e| e.to_string())?;
    Executable::new(&sheet).map_err(|e| e.to_string())
}

/// The stylesheet with another location of each finding: where its element begins in the document, which the engine
/// knows (`source-offset()`, third_party/README.md). Its own counts the siblings before the element: a document with
/// one mistake on thousands of lines would take a processor for many minutes.
fn with_offsets(xslt: &str) -> String {
    let (open, close) = ("<xsl:attribute name=\"location\">", "</xsl:attribute>");
    let mut parts = xslt.split(open);
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        out.push_str(open);
        match part.split_once(close) {
            // (With its line ends: an error names the line of the published stylesheet.)
            Some((cut, rest)) => {
                out.push_str("<xsl:value-of select=\"source-offset(.)\"/>");
                out.extend(cut.matches('\n'));
                out.extend([close, rest]);
            }
            None => out.push_str(part),
        }
    }
    out
}

/// One file of an archive.
fn entry(jar: &[u8], name: &str) -> Result<String, String> {
    let files = crate::zip::files(jar).ok_or("cut short")?;
    let file = files.iter().find(|f| f.name == name).ok_or("not in the archive")?;
    String::from_utf8(file.read(MAX_STYLESHEET)?).map_err(|e| e.to_string())
}

/// As many findings as a client can use: they are stored, answered and sent on in the status message.
pub(crate) const MAX_FINDINGS: usize = 100;
/// A finding's text is collected this far (a value of the document can stand in it), and then cut to fit.
const MAX_TEXT: usize = 8 * 1024;

/// The findings of an SVRL report, as they are written: each with the offset of its element ([`with_offsets`]).
#[derive(Default)]
struct Findings {
    errors: Vec<(Option<usize>, Violation)>,
    warnings: Vec<(Option<usize>, Violation)>,
    seen: BTreeSet<(String, String)>,
    depth: usize,
    open: Option<Open>,
}

/// A finding being read.
struct Open {
    depth: usize,
    rule: String,
    refuses: bool,
    at: Option<usize>,
    text: String,
}

impl ResultObserver for Findings {
    fn start_element(&mut self, name: &einvoice_xpath::QName, attributes: &[(einvoice_xpath::QName, String)]) {
        self.depth += 1;
        if matches!(name.local.as_str(), "failed-assert" | "successful-report") {
            let get = |k: &str| attributes.iter().find(|(n, _)| n.local == k).map(|(_, v)| v.as_str());
            // An unknown severity refuses: nothing else stands behind these rules. PINT OM puts it into the role, and
            // informs about its own version on every document.
            let refuses = match get("flag").or(get("role")) {
                Some("information") => return,
                severity => severity != Some("warning"),
            };
            let (rule, at) = (get("id").unwrap_or("?").to_string(), get("location").and_then(|l| l.parse().ok()));
            self.open = Some(Open { depth: self.depth, rule, refuses, at, text: String::new() });
        }
    }

    fn end_element(&mut self) {
        if let Some(open) = self.open.take_if(|o| o.depth == self.depth) {
            let found = if open.refuses { &mut self.errors } else { &mut self.warnings };
            if found.len() < MAX_FINDINGS {
                let mut v = fatal(&open.rule, open.text.split_whitespace().collect::<Vec<_>>().join(" "));
                if !open.refuses {
                    v.severity = "warning";
                }
                // Once each: an invoice can break one rule on every line. Many texts name a value of the line: of those
                // the first are enough.
                if self.seen.insert((v.rule.clone(), v.message.clone())) {
                    found.push((open.at, v));
                }
            }
        }
        self.depth -= 1;
    }

    fn text(&mut self, text: &str) {
        if let Some(open) = &mut self.open
            && open.text.len() < MAX_TEXT
        {
            open.text.push_str(text);
        }
    }

    fn comment(&mut self, _: &str) {}
}

impl Findings {
    /// The findings with their places. The document is read again for them, once the engine's own reading of it is
    /// gone, and only when there are any.
    fn placed(self, xml: &str) -> Found {
        let any = !(self.errors.is_empty() && self.warnings.is_empty());
        let Some(doc) = any.then(|| Document::parse(xml).ok()).flatten() else {
            let bare = |found: Vec<(_, Violation)>| found.into_iter().map(|(_, v)| v).collect();
            return Found { errors: bare(self.errors), warnings: bare(self.warnings) };
        };
        let elements: Vec<NodeId> = (0..doc.nodes.len()).filter(|n| doc.element(*n).is_some()).collect();
        // (A rule on the document itself, not on an element, looks at 0.)
        let node = |at| elements.binary_search_by_key(&at, |n| doc.el(*n).span.0).map_or(doc.root, |i| elements[i]);
        let placed = |found: Vec<(Option<usize>, Violation)>| {
            place(&doc, found.into_iter().map(|(at, v)| (at.map(node), v)).collect())
        };
        Found { errors: placed(self.errors), warnings: placed(self.warnings) }
    }
}

/// What the rules take for now on a day to come, when a client asks about one (Oman's refuse an invoice from the
/// future): a time that is this day in every country of `country`, from Iceland to New Zealand (where noon in UTC is
/// the next one). None: the clock says it.
fn now_on(day: Date) -> Option<Clock> {
    if day <= OffsetDateTime::now_utc().date() {
        return None;
    }
    let at = day.with_time(time!(6:00)).assume_utc();
    Clock::from_unix_millis(0, at.unix_timestamp() * 1000).ok()
}

impl Ready {
    /// What the release says on `day` of a document within `max_work` for each stylesheet, and whether a limit ended
    /// it; Err when there is no verdict.
    fn run(&self, day: Date, xml: &str, max_work: u32) -> Result<(Found, bool), String> {
        // Offsets as our own reading has them.
        let xml = &*peppol::xml::line_ends(xml);
        let mut findings = Findings::default();
        let mut limited = false;
        let current_date_time = now_on(day).map(|now| now.current_date_time());
        let options = TransformOptions { max_work: Some(max_work), current_date_time, ..TransformOptions::default() };
        for sheet in &self.stylesheets {
            let Err(e) = sheet.transform_compact(xml, None, &options, &mut findings) else {
                continue;
            };
            // Ours, not the document's: another build of the engine may give a verdict.
            if matches!(e.code(), "INTERNAL" | "UNSUPPORTED") {
                return Err(e.to_string());
            }
            // The rules stop on some documents of a valid structure (a line without a price where a price is
            // calculated with), on the reference engine too and on every attempt: the document's doing.
            let why = format!("The official rules cannot be evaluated on this document: {e}");
            findings.errors.push((None, fatal("asp-rules", why)));
            (findings.depth, findings.open) = (0, None);
            limited = e.limit().is_some();
            if limited {
                // It is refused, and the next stylesheet would take as long again.
                break;
            }
        }
        Ok((findings.placed(xml), limited))
    }
}

impl Rules {
    /// Adds a release of a specification's rules after the earlier ones.
    pub fn add(
        &mut self,
        spec: &Spec,
        self_billed: bool,
        version: &'static str,
        from: Date,
        stylesheets: Vec<Executable>,
    ) {
        self.0.entry((spec.name, self_billed)).or_default().push(Ready { version, from, stylesheets });
    }

    /// The official verdict on a document under the release in force on `day`, which is also today for its rules
    /// ([`now_on`]); Err when there is none. CPU work.
    pub fn check(&self, spec: &Spec, self_billed: bool, day: Date, xml: &str) -> Result<Found, String> {
        self.check_within(spec, self_billed, day, xml, MAX_WORK)
    }

    /// [`Rules::check`] with at most `max_work` units of work for each stylesheet.
    pub fn check_within(
        &self,
        spec: &Spec,
        self_billed: bool,
        day: Date,
        xml: &str,
        max_work: u32,
    ) -> Result<Found, String> {
        let releases = self.0.get(&(spec.name, self_billed));
        let release = releases.and_then(|r| r.iter().rev().find(|r| r.from <= day).or(r.first()));
        let release = release.ok_or_else(|| format!("the official rules of {} are not loaded", spec.name))?;
        let ran = release.run(day, xml, max_work);
        ran.map(|(found, _)| found).map_err(|e| format!("the official rules of {} did not run: {e}", spec.name))
    }

    /// What the release after that one will refuse in a document that satisfies it, as warnings. It is no verdict, so
    /// it may take little work, and a failure of the engine is only logged. CPU work.
    pub fn ahead(&self, spec: &Spec, self_billed: bool, day: Date, xml: &str) -> Vec<Violation> {
        // (The first one is in force on every day before the second.)
        let later = |r: &&Ready| r.from > day;
        let Some(next) = self.0.get(&(spec.name, self_billed)).and_then(|r| r.iter().skip(1).find(later)) else {
            return vec![];
        };
        let (version, from) = (next.version, next.from);
        let (mut found, limited) = match next.run(day, xml, MAX_WORK_AHEAD) {
            Ok((found, limited)) => (found.errors, limited),
            Err(e) => {
                tracing::warn!(specification = spec.name, version, error = %e, "the next release's rules did not run");
                return vec![];
            }
        };
        if limited {
            // Its last finding: this much work was not enough.
            found.pop();
        }
        let mut warnings: Vec<_> = found.into_iter().map(|v| v.of_release(version, from)).collect();
        if limited {
            let why = format!(
                "The document is too large to be checked against release {version} too, which is mandatory from {from}: POST /v1/validate?on={from} does it"
            );
            // (Without the day as a field: nothing says that the release refuses it.)
            warnings.push(Violation { severity: "warning", ..fatal("asp-next-release", why) });
        }
        warnings
    }

    /// Whether the rules of every enabled specification are loaded.
    pub fn has_all(&self, enabled: &[&'static Spec]) -> bool {
        wanted(enabled).all(|(s, sb, _)| self.0.contains_key(&(s.name, sb)))
    }
}

/// [`Rules::check`] on `day`, off the async runtime; with `ahead`, [`Rules::ahead`] of a document that passes.
pub async fn check(
    st: &AppState,
    spec: &'static Spec,
    self_billed: bool,
    day: Date,
    ahead: bool,
    xml: &str,
) -> Result<Found, String> {
    let (rules, xml) = (st.rules.clone(), xml.to_string());
    let work = move || {
        let mut found = rules.check(spec, self_billed, day, &xml)?;
        if ahead && found.errors.is_empty() {
            let next = rules.ahead(spec, self_billed, day, &xml);
            // What is only advised today and refused then is said once.
            found.warnings.retain(|w| !next.iter().any(|n| (&n.rule, &n.xpath) == (&w.rule, &w.xpath)));
            found.warnings = next.into_iter().chain(found.warnings).take(MAX_FINDINGS).collect();
        }
        Ok(found)
    };
    st.compute(work).await?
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
        let mut rules = Rules::default();
        for (from, x) in sheets {
            rules.add(spec("pint-sg"), false, "1.0", *from, vec![stylesheet(x).unwrap(), stylesheet(SHEET).unwrap()]);
        }
        rules
    }

    #[test]
    fn what_refuses_a_document() {
        let r = rules(&[(NOW, SHEET)]);
        let check = |xml: &str| r.check(spec("pint-sg"), false, NOW, xml);
        let found = |xml: &str| check(xml).unwrap().errors.into_iter().map(|v| (v.rule, v.message)).collect::<Vec<_>>();
        assert_eq!(found("<a/>"), []);
        let harmless =
            r#"<a><x id="W" flag="warning">1</x><x id="W" flag="warning">1</x><x id="I" flag="information">1</x></a>"#;
        assert_eq!(found(harmless), []);
        let warned: Vec<_> =
            check(harmless).unwrap().warnings.into_iter().map(|v| (v.rule, v.severity, v.message)).collect();
        assert_eq!(warned, [("W".to_string(), "warning", "is 1".to_string())]);
        // Once each, though both stylesheets report it, and an unknown severity refuses.
        let one = |id: &str| (id.to_string(), "is 1".to_string());
        assert_eq!(
            found(r#"<a><x id="F" flag="fatal">1</x><x id="F" flag="fatal">1</x><x id="N">1</x></a>"#),
            [one("F"), one("N")]
        );
        // PINT OM reports its own version on every document, with a role and no flag.
        let role = SHEET.replace("flag=", "role=");
        let mut om = Rules::default();
        om.add(spec("pint-om"), false, "1.0", NOW, vec![stylesheet(&role).unwrap()]);
        let found_om =
            om.check(spec("pint-om"), false, NOW, r#"<a><x flag="information">1</x><x id="F" flag="fatal">1</x></a>"#);
        let found_om = found_om.unwrap();
        assert_eq!(found_om.errors.iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), ["F"]);
        assert_eq!(found_om.warnings, []);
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
        let of = |flag: &str| -> String {
            (0..200).map(|n| format!(r#"<x id="F" flag="{flag}">{n}{long}</x>"#)).collect::<String>()
        };
        let xml = format!("<a>{}{}</a>", of("fatal"), of("warning").replace("\"F\"", "\"W\""));
        let Found { errors, warnings } = r.check(spec("pint-sg"), false, NOW, &xml).unwrap();
        // (The second stylesheet stops on the text: that is said too.)
        let (ours, stopped) = errors.split_at(100);
        assert!(ours.iter().all(|v| v.rule == "F" && v.message.starts_with("is ") && v.message.ends_with('…')));
        assert_eq!(stopped.iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), ["asp-rules"]);
        assert!(warnings.len() == 100 && warnings.iter().all(|v| v.rule == "W" && v.message.ends_with('…')));
        assert!(errors.iter().chain(&warnings).all(|v| v.message.chars().count() <= 513));
        // Nor does the engine keep what the observer has read.
        let sheet = stylesheet(&SHEET.replace("xs:decimal(.)", ".")).unwrap();
        let (options, mut findings) = (TransformOptions::default(), Findings::default());
        let report = sheet.transform_compact(xml, None, &options, &mut findings).unwrap();
        assert!(findings.errors.len() == 100 && report.output.len() < 2);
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
            let found = |xml: &str| r.check(spec("pint-sg"), false, NOW, xml).unwrap().errors;
            assert!(found(&few).iter().all(|v| v.rule == "F"), "{costly}: {:?}", found(&few));
            let refused = found(&many).pop().unwrap();
            assert!(refused.rule == "asp-rules" && refused.message.contains("units of work"), "{costly}: {refused:?}");
        }
        // Each line asks for a period that the document has not: read from the index, not looked for among all of them.
        let period = SHEET.replace("xs:decimal(.)", "count(for $y in //y return $y/../period/date)");
        let found = rules(&[(NOW, &period)]).check(spec("pint-sg"), false, NOW, &elements(20_000)).unwrap();
        assert!(found.errors.iter().all(|v| v.rule == "F"), "{found:?}");
        // What costs far more than it reads.
        let check =
            |sheet: &str, xml: &str| rules(&[(NOW, sheet)]).check(spec("pint-sg"), false, NOW, xml).unwrap().errors;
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
            assert_eq!(found.errors[0].rule, expected, "{day}");
        }
    }

    /// Each finding is in its own element of many with one name, whatever the line ends and whatever stands before; the
    /// location that the stylesheet has for it is not evaluated (`SHEET`'s would stop the rules).
    #[test]
    fn a_finding_says_where_it_is() {
        let r = rules(&[(NOW, SHEET)]);
        let xml = "\u{FEFF}<?xml version=\"1.0\"?>\r\n<!-- <x/> -->\r\n<p:a xmlns:p=\"urn:p\">\r\n<b><x id=\"1\">1</x></b>\r\n<b>\r\n\
                   <!-- c --><x xmlns=\"\" id=\"2\">2</x><p:x/>\r\n<x id=\"3\" flag=\"warning\">3</x></b></p:a>";
        for xml in [xml.to_string(), xml.replace("\r\n", "\n"), xml.replace("\r\n", "\r")] {
            let Found { errors, warnings } = r.check(spec("pint-sg"), false, NOW, &xml).unwrap();
            let at = |v: &Violation| (v.rule.clone(), v.xpath.as_deref().unwrap().to_string(), v.line.unwrap());
            let expected = [("1", "/p:a/b[1]/x", 4), ("2", "/p:a/b[2]/x[1]", 6), ("3", "/p:a/b[2]/x[2]", 7)];
            let expected = expected.map(|(rule, xpath, line)| (rule.to_string(), xpath.to_string(), line));
            assert_eq!(errors.iter().chain(&warnings).map(at).collect::<Vec<_>>(), expected, "{xml:?}");
        }
        // A rule on the document itself.
        let whole =
            SHEET.replace("select=\"//x\"", "select=\"/\" mode=\"m\"").replace("match=\"x\"", "match=\"/\" mode=\"m\"");
        let whole = whole.replace("xs:decimal(.)", "1");
        let found = rules(&[(NOW, &whole)]).check(spec("pint-sg"), false, NOW, "\n<a>\n<b/></a>").unwrap();
        assert_eq!((found.errors[0].xpath.as_deref(), found.errors[0].line), (Some("/a"), Some(2)));
    }

    /// The next release's refusals come as warnings with its day, until that day; a document that takes it more work
    /// than a thousand lines do is told so, and is not refused.
    #[test]
    fn what_the_next_release_will_refuse_is_said_before_its_day() {
        let day_before = Q4_PINT.previous_day().unwrap();
        let next = SHEET.replace("//x", "//y").replace("match=\"x\"", "match=\"y\"");
        let r = rules(&[(NOW, SHEET), (Q4_PINT, &next)]);
        let xml = "<a>\n<y id=\"N\" flag=\"fatal\">1</y><y id=\"W\" flag=\"warning\">1</y></a>";
        assert_eq!(r.check(spec("pint-sg"), false, day_before, xml).unwrap(), Found::default());
        let ahead = r.ahead(spec("pint-sg"), false, day_before, xml);
        let said: Vec<_> =
            ahead.iter().map(|v| (&*v.rule, v.severity, &*v.message, v.xpath.as_deref(), v.mandatory_from)).collect();
        let message = "Release 1.0, mandatory from 2027-03-08, refuses this: is 1";
        assert_eq!(said, [("N", "warning", message, Some("/a/y[1]"), Some(Q4_PINT))]);
        assert_eq!(serde_json::json!(ahead[0])["mandatory_from"], "2027-03-08");
        assert_eq!(r.ahead(spec("pint-sg"), false, date!(2020 - 01 - 01), xml), ahead, "the first applies until then");
        assert_eq!(r.ahead(spec("pint-sg"), false, Q4_PINT, xml), []);
        assert_eq!(r.ahead(spec("pint-my"), false, day_before, xml), []);
        let costly = SHEET.replace("xs:decimal(.)", "count(for $y in //y return //y[. = $y])");
        let r = rules(&[(NOW, SHEET), (Q4_PINT, &costly)]);
        let xml = format!("<a><x id=\"F\" flag=\"fatal\">1</x>{}</a>", "<y/>".repeat(200));
        let limited = r.ahead(spec("pint-sg"), false, day_before, &xml);
        assert_eq!(
            limited.iter().map(|v| (&*v.rule, v.severity, v.mandatory_from)).collect::<Vec<_>>(),
            [("asp-next-release", "warning", None)]
        );
        assert!(limited[0].message.ends_with("POST /v1/validate?on=2027-03-08 does it"), "{limited:?}");
        assert_eq!(r.check(spec("pint-sg"), false, Q4_PINT, &xml).unwrap().errors[0].rule, "F");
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
            assert_eq!(found.errors[0].message, expected, "{date}");
        }
        assert!(stylesheet(&sheet.replace("'PT4H'", "'PT15H'")).is_err());
    }

    /// A day to come is today for the rules, from Iceland over Oman to the Chatham Islands of New Zealand; else the
    /// clock says which day it is.
    #[test]
    fn the_day_that_a_client_names_is_today_for_the_rules() {
        let there = |zone| format!("adjust-dateTime-to-timezone(current-dateTime(), xs:dayTimeDuration('{zone}'))");
        let day =
            |now: String| format!("<xsl:value-of select=\"substring(string({now}), 1, 10)\"/><xsl:text> </xsl:text>");
        let days = ["current-dateTime()".to_string(), there("PT4H"), there("PT13H45M")].map(day).concat();
        let sheet = SHEET.replace("<xsl:value-of select=\"xs:decimal(.)\"/>", &days);
        let r = rules(&[(NOW, &sheet), (date!(2100 - 01 - 01), &sheet)]);
        let xml = r#"<x id="F" flag="fatal">1</x>"#;
        let said = |day: Date| r.check(spec("pint-sg"), false, day, xml).unwrap().errors.remove(0).message;
        let today = || OffsetDateTime::now_utc().date();
        let later = today() + time::Duration::days(40);
        assert_eq!(said(later), format!("is {later} {later} {later}"));
        let ahead = r.ahead(spec("pint-sg"), false, later, xml).remove(0).message;
        assert!(ahead.ends_with(&format!("is {later} {later} {later}")), "{ahead}");
        for day in [NOW, today()] {
            // (Midnight may pass meanwhile.)
            let (before, now, after) = (today(), said(day), today());
            assert!([before, after].iter().any(|today| now.starts_with(&format!("is {today} "))), "{now}");
        }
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
        let zip = include_bytes!("../tests/fixtures/two-files.zip");
        assert_eq!(entry(zip, "b.txt").unwrap(), "deflated ".repeat(20));
        assert_eq!(entry(zip, "c.txt").unwrap_err(), "not in the archive");
        assert_eq!(entry(b"PK", "a.txt").unwrap_err(), "cut short");
        let damaged = compile(&BTreeMap::from([(PINT.sha256, zip.to_vec())]), &[spec("pint-sg")]).err().unwrap();
        assert!(damaged.contains("damaged"), "{damaged}");
        assert!(compile(&BTreeMap::new(), &[spec("pint-sg")]).err().unwrap().contains("no archive"));
    }
}
