//! What the UBL 2.1 XSD requires: the content model of every aggregate (order, cardinality, no unknown elements,
//! attributes or text), generated from the OASIS schemas into `model.txt` by scripts/ubl-model.py, and the lexical
//! type and attributes of every leaf. Separate from the versioned assertions (the XSD runs first).
use super::*;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::OnceLock;

const EXT: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonExtensionComponents-2";
const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";
/// No honest code or identifier is longer; the official rules read some of them again for each line or subtotal.
pub(super) const MAX_CODE_BYTES: usize = 4096;

struct Particle {
    ns: &'static str,
    name: &'static str,
    content: Content,
    required: bool,
    many: bool,
}

#[derive(Clone, Copy)]
enum Content {
    /// An aggregate: the index of its type in `Model::types`.
    Aggregate(usize),
    /// Extension content: one element of another namespace, checked as the XSD's lax wildcard does ([`lax`]).
    Any,
    /// A leaf: the index of its lexical type and attributes in `Model::leaves`.
    Leaf(usize),
}

struct Leaf {
    lexical: &'static str,
    /// Attribute names, `!` marking a required one.
    attributes: Vec<&'static str>,
}

/// Resolved to indexes once, so that a document is checked without hashing a name.
struct Model {
    types: Vec<Vec<Particle>>,
    leaves: Vec<Leaf>,
    roots: HashMap<&'static str, usize>,
    /// Every element the model knows, by namespace and name (UBL declares each name once, with one type).
    global: HashMap<(&'static str, &'static str), Content>,
}

fn model() -> &'static Model {
    static MODEL: OnceLock<Model> = OnceLock::new();
    MODEL.get_or_init(|| {
        let lines: Vec<&'static str> = include_str!("model.txt").lines().filter(|l| !l.starts_with('#')).collect();
        let (mut leaves, mut leaf_of) = (Vec::new(), HashMap::new());
        let mut type_of = HashMap::new();
        for line in &lines {
            if let Some(kind) = line.strip_prefix('@') {
                let (head, names) = kind.split_once(" | ").expect("model leaf line");
                let mut words = head.split(' ');
                let lexical = words.next().expect("lexical type");
                leaves.push(Leaf { lexical, attributes: words.collect() });
                for name in names.split(' ') {
                    leaf_of.insert(name, leaves.len() - 1);
                }
            } else {
                let ty = line.split(' ').next().expect("type");
                type_of.insert(ty, type_of.len());
            }
        }
        let mut types = Vec::new();
        for line in lines.iter().filter(|l| !l.starts_with('@')) {
            let parts = line
                .split(' ')
                .skip(1)
                .map(|w| {
                    let (w, child) = w.split_once('=').unwrap_or((w, ""));
                    let (prefix, rest) = w.split_once(':').expect("prefixed particle");
                    let name = rest.trim_end_matches(['?', '*', '+']);
                    let occurs = &rest[name.len()..];
                    let ty = if child.is_empty() { name } else { child };
                    Particle {
                        ns: match prefix {
                            "cbc" => CBC,
                            "cac" => CAC,
                            _ => EXT,
                        },
                        name,
                        content: match (ty, type_of.get(ty)) {
                            ("*", _) => Content::Any,
                            (_, Some(&i)) if prefix != "cbc" => Content::Aggregate(i),
                            _ => Content::Leaf(leaf_of[name]),
                        },
                        required: matches!(occurs, "" | "+"),
                        many: matches!(occurs, "*" | "+"),
                    }
                })
                .collect();
            types.push(parts);
        }
        let roots = ["Invoice", "CreditNote"].into_iter().map(|r| (r, type_of[r])).collect();
        let mut global: HashMap<_, _> =
            types.iter().flatten().map(|p: &Particle| ((p.ns, p.name), p.content)).collect();
        global.insert((INVOICE_NS, "Invoice"), Content::Aggregate(type_of["Invoice"]));
        global.insert((CREDIT_NOTE_NS, "CreditNote"), Content::Aggregate(type_of["CreditNote"]));
        Model { types, leaves, roots, global }
    })
}

pub(crate) fn decimal(s: &str) -> Option<Decimal> {
    let s = s.trim_matches(WS);
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if !digits.bytes().all(|b| b.is_ascii_digit() || b == b'.') || !digits.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    // More digits than we calculate with (Java's DECIMAL128 writes a third with 34) are rounded behind the 28th.
    Decimal::from_str_exact(s).or_else(|_| Decimal::from_str(s)).ok()
}

// XSD time zones have a range of -14:00 to +14:00. The time type
// also admits midnight written as 24:00:00 and arbitrary fractional scale.
// No surrounding white space: libxml2 refuses it in dates and times (the XSD oracle of the differential test).
fn local_part(s: &str, width: usize) -> Option<&str> {
    let at = s.get(width..)?.find(['+', '-', 'Z']).map_or(s.len(), |i| i + width);
    let (value, zone) = s.split_at(at);
    if !matches!(zone, "" | "Z") {
        let offset = time::UtcOffset::parse(
            zone,
            time::macros::format_description!("[offset_hour sign:mandatory]:[offset_minute]"),
        )
        .ok()?;
        if offset.whole_seconds().unsigned_abs() > 14 * 3600 {
            return None;
        }
    }
    Some(value)
}

// A year before the common era is written with a minus sign; there is no year 0000.
fn date(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    local_part(s, 10).is_some_and(|date| {
        date.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && !date.starts_with("0000")
            && time::Date::parse(date, time::macros::format_description!("[year]-[month]-[day]")).is_ok()
    })
}

fn clock_time(s: &str) -> bool {
    let Some(value) = local_part(s, 8) else { return false };
    let (main, fraction) = value.split_once('.').map_or((value, None), |(a, b)| (a, Some(b)));
    if fraction.is_some_and(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    if main == "24:00:00" {
        return fraction.is_none_or(|s| s.bytes().all(|b| b == b'0'));
    }
    time::Time::parse(main, time::macros::format_description!("[hour]:[minute]:[second]")).is_ok()
}

// base64Binary as libxml2 reads it: characters outside the alphabet are skipped, nothing follows the padding,
// and the last character before it carries no stray bits.
fn base64(s: &str) -> bool {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    // Counted, not collected: an attachment of many megabytes is checked without a copy.
    let (mut len, mut last) = (0usize, 0u8);
    for v in s.bytes().take_while(|&c| c != b'=').filter_map(value) {
        (len, last) = (len + 1, v);
    }
    let tail = s.find('=').map_or("", |i| &s[i..]);
    let pad = tail.bytes().filter(|&c| c == b'=').count();
    !tail.bytes().any(|c| value(c).is_some())
        && match pad {
            0 => len.is_multiple_of(4),
            1 => len % 4 == 3 && last & !0x3c == 0,
            2 => len % 4 == 2 && last & !0x30 == 0,
            _ => false,
        }
}

// xsd:language
fn language(s: &str) -> bool {
    s.split('-').enumerate().all(|(i, part)| {
        (1..=8).contains(&part.len())
            && part.bytes().all(|b| if i == 0 { b.is_ascii_alphabetic() } else { b.is_ascii_alphanumeric() })
    })
}

/// What is wrong, and in which element.
type Wrong = (NodeId, Violation);

fn leaf(doc: &Document, n: NodeId, leaf: &Leaf) -> Result<(), Wrong> {
    let el = doc.el(n);
    let name = el.local.as_str();
    let wrong = |what: String| Err((n, fatal(if name == "IssueDate" { "asp-ibt-002" } else { "asp-ubl" }, what)));
    if doc.children(n).next().is_some() {
        return Err((n, fatal("asp-ubl", format!("{name} must be simple content"))));
    }
    for a in &el.attrs {
        let known = a.ns.is_none() && leaf.attributes.iter().any(|k| k.trim_end_matches('!') == a.local);
        if !(known || a.ns.as_deref() == Some(XSI) && a.local == "schemaLocation") {
            return wrong(format!("Unexpected attribute {} on {name}", a.local));
        }
        if a.local == "languageID" && !language(&a.value) {
            return wrong(format!("Invalid languageID on {name}"));
        }
    }
    if let Some(missing) =
        leaf.attributes.iter().filter_map(|k| k.strip_suffix('!')).find(|k| doc.attr(n, None, k).is_none())
    {
        return wrong(format!("{name} requires the attribute {missing}"));
    }
    let text = doc.text(n);
    let wanted = match leaf.lexical {
        "date" if !date(&text) => "a date like 2026-12-31, without spaces",
        "time" if !clock_time(&text) => "a time like 10:30:00, without spaces",
        "boolean" if !matches!(text.trim_matches(WS), "true" | "false" | "1" | "0") => "true or false",
        "decimal" if decimal(&text).is_none() => "a number like 1050.00",
        "base64Binary" if !base64(&text) => "a file in base64",
        // Codes and identifiers; free text is a "string".
        "normalizedString" if text.len() > MAX_CODE_BYTES => {
            return wrong(format!("{name} is longer than {MAX_CODE_BYTES} bytes"));
        }
        _ => return Ok(()),
    };
    wrong(format!("{name} must be {wanted}"))
}

/// Element-only content: no attributes, no text (white space aside).
fn plain(doc: &Document, n: NodeId) -> Result<(), Wrong> {
    let el = doc.el(n);
    if el.attrs.iter().any(|a| !(a.ns.as_deref() == Some(XSI) && a.local == "schemaLocation")) {
        return Err((n, fatal("asp-ubl", format!("{} has no attributes", el.local))));
    }
    let text = el
        .children
        .iter()
        .any(|&c| matches!(&doc.nodes[c].kind, peppol::xml::Kind::Text(t) if !t.trim_matches(WS).is_empty()));
    if text {
        return Err((n, fatal("asp-ubl", format!("{} must not hold text", el.local))));
    }
    Ok(())
}

fn aggregate(doc: &Document, n: NodeId, ty: usize) -> Result<(), Wrong> {
    plain(doc, n)?;
    let model = model();
    let name = doc.el(n).local.as_str();
    let parts = &model.types[ty];
    let (mut i, mut seen) = (0, 0);
    for c in doc.children(n) {
        let e = doc.el(c);
        let p = loop {
            let Some(p) = parts.get(i) else {
                return Err((c, fatal("asp-ubl", format!("Unexpected position for {} in {name}", e.local))));
            };
            if p.name == e.local && e.ns.as_deref() == Some(p.ns) {
                if seen > 0 && !p.many {
                    return Err((c, fatal("asp-singleton", format!("Duplicate {}", e.local))));
                }
                seen += 1;
                break p;
            }
            if seen == 0 && p.required {
                // It is not there at all, or this one is in the wrong place (or no element of UBL).
                let at = if doc.child(n, p.ns, p.name).is_some() { c } else { n };
                return Err((at, fatal("asp-ubl", format!("{name} requires {} before {}", p.name, e.local))));
            }
            (i, seen) = (i + 1, 0);
        };
        match p.content {
            Content::Aggregate(t) => aggregate(doc, c, t)?,
            Content::Leaf(l) => leaf(doc, c, &model.leaves[l])?,
            Content::Any => any(doc, c)?,
        }
    }
    if let Some(p) = parts.iter().skip(i + usize::from(seen > 0)).find(|p| p.required) {
        return Err((n, fatal("asp-ubl", format!("{name} requires {}", p.name))));
    }
    Ok(())
}

/// Extension content (`xsd:any namespace="##other" processContents="lax"`): exactly one element, of a namespace
/// other than the extension components'.
fn any(doc: &Document, n: NodeId) -> Result<(), Wrong> {
    plain(doc, n)?;
    let name = &doc.el(n).local;
    let mut apex = doc.children(n);
    let (Some(apex), None) = (apex.next(), apex.next()) else {
        return Err((n, fatal("asp-ubl", format!("{name} holds one element"))));
    };
    if doc.el(apex).ns.as_deref().is_none_or(|ns| ns == EXT) {
        return Err((n, fatal("asp-ubl", format!("{name} holds an element of another namespace"))));
    }
    lax(doc, apex)
}

/// Lax validation: an element the UBL schemas declare is checked as declared (so a UBL field inside an extension
/// is text only, as everywhere else, and the rules never read one nested in another); any other element only
/// through its children.
fn lax(doc: &Document, n: NodeId) -> Result<(), Wrong> {
    let model = model();
    let e = doc.el(n);
    match e.ns.as_deref().and_then(|ns| model.global.get(&(ns, e.local.as_str()))) {
        Some(&Content::Aggregate(t)) => aggregate(doc, n, t),
        Some(&Content::Leaf(l)) => leaf(doc, n, &model.leaves[l]),
        Some(&Content::Any) => any(doc, n),
        None => doc.children(n).try_for_each(|c| lax(doc, c)),
    }
}

pub(super) fn validate(doc: &Document) -> Result<(), Wrong> {
    let root = doc.el(doc.root).local.as_str();
    aggregate(doc, doc.root, model().roots[root])
}

#[test]
fn xml_schema_midnight_and_timezone_limits() {
    assert!(clock_time("24:00:00.000Z"));
    assert!(clock_time("01:00:00-14:00"));
    assert!(!clock_time("24:00:00.01"));
    assert!(!clock_time("12:00:00+15:01"));
    assert!(!date("2026-03-10-14:01"));
    assert!(!date("2026-03-10ZZ"));
    assert!(!date("+2026-03-10") && !date("-0000-01-01") && date("-2026-03-10"));
    assert!(!date(" 2026-03-10") && !clock_time("10:00:00 "));
}

#[test]
fn base64_and_language_lexical_forms() {
    assert!(base64("YQ==") && base64("YWJj") && base64(" YW Jj\n") && base64("") && base64("!") && base64("YQ = ="));
    assert!(
        !base64("YQ=") && !base64("Y===") && !base64("YQ=a") && !base64("YR==") && !base64("YWJ=") && base64("YWI=")
    );
    assert!(language("en") && language("en-GB") && language("zh-Hant-TW"));
    assert!(!language("") && !language("e1") && !language("en-") && !language("toolonglang"));
}

/// model.txt is what scripts/ubl-model.py writes from the cached OASIS schemas (`make pint-diff` and `make
/// official` download them); skipped when they are not cached.
#[test]
fn the_model_is_generated_from_the_ubl_schemas() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let xsd = root.join(".cache/official/ubl/xsd");
    if !xsd.exists() {
        eprintln!("{} not cached, skipping", xsd.display());
        return;
    }
    let out = std::process::Command::new("python3")
        .arg("-I")
        .arg(root.join("scripts/ubl-model.py"))
        .arg(&xsd)
        .output()
        .expect("python3");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), include_str!("model.txt"));
}
