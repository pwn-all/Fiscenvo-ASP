//! Differential test: our canonicaliser against libxml2's (`xmllint --c14n` / `--exc-c14n`) on generated
//! documents full of namespace and escaping corner cases. libxml2 is only the oracle here; skipped without
//! xmllint on the PATH.

use std::io::Write;
use std::process::{Command, Stdio};

use peppol::c14n::{Mode, canonicalize};
use peppol::xml::Document;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len() as u64) as usize]
    }
}

const PREFIXES: [&str; 3] = ["a", "b", "c"];
const URIS: [&str; 4] = ["urn:x", "urn:y", "http://example.org/z", "urn:x"];
const TEXTS: [&str; 9] =
    ["plain", " spaced  out ", "&amp;&lt;&gt;", "&#xD;&#10;&#9;", "\"quotes'", "tab\there", "ü€😀", "a\nb", "]]&gt;"];

fn gen_element(r: &mut Rng, depth: u32, scope: &mut Vec<(String, String)>, out: &mut String) {
    let mark = scope.len();
    let mut decls = String::new();
    for p in PREFIXES {
        if r.below(4) == 0 {
            let uri = r.pick(&URIS);
            decls += &format!(" xmlns:{p}=\"{uri}\"");
            scope.push((p.into(), uri.into()));
        }
    }
    if r.below(5) == 0 {
        let uri = if r.below(3) == 0 { "" } else { r.pick(&URIS) };
        decls += &format!(" xmlns=\"{uri}\"");
    }
    let declared: Vec<String> = scope.iter().map(|(p, _)| p.clone()).collect();
    let prefix = if !declared.is_empty() && r.below(2) == 0 {
        Some(declared[r.below(declared.len() as u64) as usize].clone())
    } else {
        None
    };
    let name = match &prefix {
        Some(p) => format!("{p}:e{depth}"),
        None => format!("e{depth}"),
    };
    let mut attrs = String::new();
    let mut used: Vec<(String, String)> = Vec::new();
    for i in 0..r.below(4) {
        let p = if !declared.is_empty() && r.below(2) == 0 {
            Some(declared[r.below(declared.len() as u64) as usize].clone())
        } else {
            None
        };
        let uri = p.as_ref().map(|p| scope.iter().rev().find(|(q, _)| q == p).unwrap().1.clone()).unwrap_or_default();
        let local = format!("t{}", i % 2);
        if used.iter().any(|(u, l)| *u == uri && *l == local) {
            continue;
        }
        used.push((uri, local.clone()));
        let v = r.pick(&TEXTS).replace('"', "&quot;");
        attrs += &match p {
            Some(p) => format!(" {p}:{local}=\"{v}\""),
            None => format!(" {local}=\"{v}\""),
        };
    }
    if r.below(6) == 0 {
        attrs += " xml:lang=\"en\"";
    }
    out.push_str(&format!("<{name}{decls}{attrs}>"));
    for _ in 0..r.below(4) {
        match r.below(5) {
            0 if depth < 5 => gen_element(r, depth + 1, scope, out),
            1 => out.push_str("<!-- note -->"),
            2 => out.push_str("<![CDATA[<raw> & \"x\"]]>"),
            _ => out.push_str(&r.pick(&TEXTS).replace('"', "&quot;").replace('\'', "&apos;")),
        }
    }
    out.push_str(&format!("</{name}>"));
    scope.truncate(mark);
}

fn xmllint(arg: &str, doc: &str) -> Option<String> {
    let mut child = Command::new("xmllint")
        .arg(arg)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(doc.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status.success().then(|| String::from_utf8(out.stdout).unwrap())
}

#[test]
fn matches_libxml2_on_generated_documents() {
    if xmllint("--version", "").is_none() && Command::new("xmllint").arg("--version").output().is_err() {
        eprintln!("xmllint not found, skipping");
        return;
    }
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let mut compared = 0;
    for _ in 0..400 {
        let mut doc = String::new();
        gen_element(&mut r, 0, &mut Vec::new(), &mut doc);
        let parsed = Document::parse(&doc).unwrap_or_else(|e| panic!("{e}: {doc}"));
        // xmllint canonicalises with comments; ours is the without-comments variant the profiles use.
        let oracle_doc = doc.replace("<!-- note -->", "");
        let exc = xmllint("--exc-c14n", &oracle_doc).expect("xmllint --exc-c14n");
        assert_eq!(canonicalize(&parsed, parsed.root, Mode::Exclusive(&[]), None), exc, "exc-c14n of {doc}");
        let inc = xmllint("--c14n", &oracle_doc).expect("xmllint --c14n");
        assert_eq!(canonicalize(&parsed, parsed.root, Mode::Inclusive, None), inc, "c14n of {doc}");
        compared += 1;
    }
    assert_eq!(compared, 400);
}
