//! XML canonicalisation without comments: Exclusive XML Canonicalization 1.0
//! (<https://www.w3.org/TR/xml-exc-c14n/>) and Canonical XML 1.0 (<https://www.w3.org/TR/xml-c14n/>), over a
//! subtree of a [`Document`] (the only node-sets the Peppol AS4 and SMP profiles produce: an element by id, or
//! the whole document minus an enveloped signature).

use std::collections::BTreeMap;
use std::fmt::{self, Write};

use sha2::{Digest, Sha256};

use crate::xml::{Document, Kind, NodeId, XML_NS};

pub const EXC_C14N: &str = "http://www.w3.org/2001/10/xml-exc-c14n#";
pub const C14N: &str = "http://www.w3.org/TR/2001/REC-xml-c14n-20010315";

#[derive(Debug, Clone, Copy)]
pub enum Mode<'a> {
    /// Exclusive, with the InclusiveNamespaces PrefixList (`#default` names the default namespace).
    Exclusive(&'a [String]),
    Inclusive,
}

/// Canonical form of the subtree rooted at `apex`, leaving out `exclude` and everything below it.
pub fn canonicalize(doc: &Document, apex: NodeId, mode: Mode<'_>, exclude: Option<NodeId>) -> String {
    let mut out = String::new();
    // (Writing to a string does not fail.)
    let _ = write(doc, apex, mode, exclude, &mut out);
    out
}

/// The SHA-256 of a document's canonical form, hashed as it is written: the exclusive form names a namespace again at
/// every element that uses it, so it can be far longer than the document. None when it has more than `max` bytes.
pub fn digest(doc: &Document, mode: Mode<'_>, max: usize) -> Option<[u8; 32]> {
    struct Hash {
        sum: Sha256,
        left: usize,
    }
    impl Write for Hash {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.left = self.left.checked_sub(s.len()).ok_or(fmt::Error)?;
            self.sum.update(s);
            Ok(())
        }
    }
    let mut out = Hash { sum: Sha256::new(), left: max };
    write(doc, doc.root, mode, None, &mut out).ok()?;
    Some(out.sum.finalize().into())
}

fn write(doc: &Document, apex: NodeId, mode: Mode<'_>, exclude: Option<NodeId>, out: &mut impl Write) -> fmt::Result {
    let mut rendered = BTreeMap::new();
    let mut xml_attrs = Vec::new();
    if matches!(mode, Mode::Inclusive) {
        // Canonical XML 1.0 §2.4: xml:* attributes of ancestors are inherited by the apex.
        let mut cur = doc.parent(apex);
        while let Some(p) = cur {
            if let Some(e) = doc.element(p) {
                for a in e.attrs.iter().filter(|a| a.ns.as_deref() == Some(XML_NS)) {
                    if !xml_attrs.iter().any(|(l, _): &(String, String)| *l == a.local) {
                        xml_attrs.push((a.local.clone(), a.value.clone()));
                    }
                }
            }
            cur = doc.parent(p);
        }
    }
    element(doc, apex, mode, exclude, &mut rendered, &xml_attrs, true, out)
}

fn element(
    doc: &Document,
    id: NodeId,
    mode: Mode<'_>,
    exclude: Option<NodeId>,
    rendered: &mut BTreeMap<String, String>,
    inherited_xml: &[(String, String)],
    apex: bool,
    out: &mut impl Write,
) -> fmt::Result {
    let e = doc.el(id);
    // Namespace declarations to output: key "" is the default namespace.
    let mut decls: BTreeMap<String, String> = BTreeMap::new();
    let mut want = |prefix: Option<&str>| {
        // The xml prefix is bound by definition and never rendered (Canonical XML 1.0 §4.6; exc-c14n §3).
        if prefix == Some("xml") {
            return;
        }
        let key = prefix.unwrap_or("").to_string();
        let uri = doc.resolve(id, prefix).unwrap_or("").to_string();
        let current = rendered.get(&key).map(String::as_str).unwrap_or("");
        if current != uri {
            decls.insert(key, uri);
        }
    };
    match mode {
        Mode::Exclusive(list) => {
            want(e.prefix.as_deref());
            for a in &e.attrs {
                if let Some(p) = a.prefix.as_deref().filter(|p| *p != "xml") {
                    want(Some(p));
                }
            }
            for p in list {
                let p = if p == "#default" { None } else { Some(p.as_str()) };
                // Only prefixes actually in scope are rendered (exc-c14n §3, "InclusiveNamespaces PrefixList").
                if p.is_none() || doc.resolve(id, p).is_some() {
                    want(p);
                }
            }
        }
        Mode::Inclusive => {
            // Below the apex the parent rendered its whole scope, so only this element's own declarations can
            // differ (walking every in-scope binding per element would be quadratic).
            if apex {
                for (p, _) in doc.in_scope(id) {
                    want(p);
                }
            } else {
                for (p, _) in &e.ns_decls {
                    want(p.as_deref());
                }
            }
            want(None);
        }
    }
    // Children see these declarations; the previous values come back afterwards (no copy of the scope per
    // element).
    let saved: Vec<(String, Option<String>)> =
        decls.iter().map(|(k, v)| (k.clone(), rendered.insert(k.clone(), v.clone()))).collect();

    let name = qname(e.prefix.as_deref(), &e.local);
    out.write_char('<')?;
    out.write_str(&name)?;
    for (k, v) in &decls {
        if k.is_empty() {
            out.write_str(" xmlns=\"")?;
        } else {
            out.write_str(" xmlns:")?;
            out.write_str(k)?;
            out.write_str("=\"")?;
        }
        attr_value(v, out)?;
        out.write_char('"')?;
    }
    let mut attrs: Vec<(&str, &str, String, &str)> = e
        .attrs
        .iter()
        .map(|a| {
            (a.ns.as_deref().unwrap_or(""), a.local.as_str(), qname(a.prefix.as_deref(), &a.local), a.value.as_str())
        })
        .collect();
    for (local, value) in inherited_xml {
        if !attrs.iter().any(|a| a.0 == XML_NS && a.1 == local) {
            attrs.push((XML_NS, local, format!("xml:{local}"), value));
        }
    }
    attrs.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    for (_, _, q, v) in &attrs {
        out.write_char(' ')?;
        out.write_str(q)?;
        out.write_str("=\"")?;
        attr_value(v, out)?;
        out.write_char('"')?;
    }
    out.write_char('>')?;
    for &c in &e.children {
        if Some(c) == exclude {
            continue;
        }
        match &doc.nodes[c].kind {
            Kind::Element(_) => element(doc, c, mode, exclude, rendered, &[], false, out)?,
            Kind::Text(t) => text(t, out)?,
        }
    }
    out.write_str("</")?;
    out.write_str(&name)?;
    out.write_char('>')?;
    for (k, prev) in saved {
        match prev {
            Some(v) => rendered.insert(k, v),
            None => rendered.remove(&k),
        };
    }
    Ok(())
}

fn qname(prefix: Option<&str>, local: &str) -> String {
    match prefix {
        Some(p) => format!("{p}:{local}"),
        None => local.to_string(),
    }
}

fn text(t: &str, out: &mut impl Write) -> fmt::Result {
    for c in t.chars() {
        match c {
            '&' => out.write_str("&amp;")?,
            '<' => out.write_str("&lt;")?,
            '>' => out.write_str("&gt;")?,
            '\r' => out.write_str("&#xD;")?,
            c => out.write_char(c)?,
        }
    }
    Ok(())
}

fn attr_value(v: &str, out: &mut impl Write) -> fmt::Result {
    for c in v.chars() {
        match c {
            '&' => out.write_str("&amp;")?,
            '<' => out.write_str("&lt;")?,
            '"' => out.write_str("&quot;")?,
            '\t' => out.write_str("&#x9;")?,
            '\n' => out.write_str("&#xA;")?,
            '\r' => out.write_str("&#xD;")?,
            c => out.write_char(c)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exc(src: &str) -> String {
        let d = Document::parse(src).unwrap();
        canonicalize(&d, d.root, Mode::Exclusive(&[]), None)
    }

    fn inc(src: &str) -> String {
        let d = Document::parse(src).unwrap();
        canonicalize(&d, d.root, Mode::Inclusive, None)
    }

    #[test]
    fn a_canonical_form_far_longer_than_its_document_is_hashed_up_to_a_bound() {
        let names = |f: &dyn Fn(usize) -> String| (0..200).map(f).collect::<String>();
        let declared = names(&|i| format!(" xmlns:n{i}=\"urn:{i}{}\"", "x".repeat(400)));
        let element = format!("<e{}>\r&amp;</e>", names(&|i| format!(" n{i}:a=\"&lt;\"")));
        let src = format!("<r{declared}>{}</r>", element.repeat(100));
        let d = Document::parse(&src).unwrap();
        let whole = exc(&src);
        assert!(whole.len() > 20 * src.len(), "{} of {}", whole.len(), src.len());
        let digest = |max| digest(&d, Mode::Exclusive(&[]), max);
        assert_eq!(digest(whole.len()), Some(crate::dsig::sha256(whole.as_bytes())));
        assert_eq!(digest(whole.len() - 1), None);
    }

    // Canonical XML 1.0, §3.2 "Whitespace in Document Content" (https://www.w3.org/TR/xml-c14n/#Example-WhitespaceInContent).
    #[test]
    fn w3c_c14n_3_2_whitespace_in_content() {
        let input = "<doc>\n   <clean>   </clean>\n   <dirty>   A   B   </dirty>\n   <mixed>\n      A\n      <clean>   </clean>\n      B\n      <dirty>   A   B   </dirty>\n      C\n   </mixed>\n</doc>";
        assert_eq!(inc(input), input);
        assert_eq!(exc(input), input);
    }

    // §3.3 "Start and End Tags", without the DTD-defaulted attributes (we refuse DTDs).
    #[test]
    fn w3c_c14n_3_3_start_and_end_tags() {
        let input = "<doc>\n   <e1   />\n   <e2   ></e2>\n   <e3   name = \"elem3\"   id=\"elem3\"   />\n   <e4   name=\"elem4\"   id=\"elem4\"   ></e4>\n   <e5 a:attr=\"out\" b:attr=\"sorted\" attr2=\"all\" attr=\"I'm\"\n      xmlns:b=\"http://www.ietf.org\"\n      xmlns:a=\"http://www.w3.org\"\n      xmlns=\"http://example.org\"/>\n   <e6 xmlns=\"\" xmlns:a=\"http://www.w3.org\">\n      <e7 xmlns=\"http://www.ietf.org\">\n         <e8 xmlns=\"\" xmlns:a=\"http://www.w3.org\">\n            <e9 xmlns=\"\" xmlns:a=\"http://www.ietf.org\"/>\n         </e8>\n      </e7>\n   </e6>\n</doc>";
        let expected = "<doc>\n   <e1></e1>\n   <e2></e2>\n   <e3 id=\"elem3\" name=\"elem3\"></e3>\n   <e4 id=\"elem4\" name=\"elem4\"></e4>\n   <e5 xmlns=\"http://example.org\" xmlns:a=\"http://www.w3.org\" xmlns:b=\"http://www.ietf.org\" attr=\"I'm\" attr2=\"all\" b:attr=\"sorted\" a:attr=\"out\"></e5>\n   <e6 xmlns:a=\"http://www.w3.org\">\n      <e7 xmlns=\"http://www.ietf.org\">\n         <e8 xmlns=\"\">\n            <e9 xmlns:a=\"http://www.ietf.org\"></e9>\n         </e8>\n      </e7>\n   </e6>\n</doc>";
        assert_eq!(inc(input), expected);
    }

    // §3.4 "Character Modifications and Character References" (no DTD, so attribute types are CDATA).
    #[test]
    fn w3c_c14n_3_4_character_modifications() {
        let input = "<doc>\n   <text>First line&#x0d;&#10;Second line</text>\n   <value>&#x32;</value>\n   <compute><![CDATA[value>\"0\" && value<\"10\" ?\"valid\":\"error\"]]></compute>\n   <compute expr='value>\"0\" &amp;&amp; value&lt;\"10\" ?\"valid\":\"error\"'>valid</compute>\n   <norm attr=' &apos;   &#x20;&#13;&#xa;&#9;   &apos; '/>\n</doc>";
        let expected = "<doc>\n   <text>First line&#xD;\nSecond line</text>\n   <value>2</value>\n   <compute>value&gt;\"0\" &amp;&amp; value&lt;\"10\" ?\"valid\":\"error\"</compute>\n   <compute expr=\"value>&quot;0&quot; &amp;&amp; value&lt;&quot;10&quot; ?&quot;valid&quot;:&quot;error&quot;\">valid</compute>\n   <norm attr=\" '    &#xD;&#xA;&#x9;   ' \"></norm>\n</doc>";
        assert_eq!(inc(input), expected);
        assert_eq!(exc(input), expected);
    }

    // §3.6 "UTF-8 Encoding".
    #[test]
    fn w3c_c14n_3_6_utf8() {
        assert_eq!(inc("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<doc>&#169;</doc>"), "<doc>\u{a9}</doc>");
    }

    // Exclusive XML Canonicalization, §2.2 example: the n1 subtree with and without the ancestor's namespaces
    // (https://www.w3.org/TR/xml-exc-c14n/#sec-Enveloping).
    #[test]
    fn w3c_exc_c14n_2_2_subtree() {
        let src = "<n0:local xmlns:n0=\"foo:bar\" xmlns:n3=\"ftp://example.org\"><n1:elem2 xmlns:n1=\"http://example.net\" xml:lang=\"en\"><n3:stuff xmlns:n3=\"ftp://example.org\"/></n1:elem2></n0:local>";
        let d = Document::parse(src).unwrap();
        let elem2 = d.children(d.root).next().unwrap();
        assert_eq!(
            canonicalize(&d, elem2, Mode::Inclusive, None),
            "<n1:elem2 xmlns:n0=\"foo:bar\" xmlns:n1=\"http://example.net\" xmlns:n3=\"ftp://example.org\" xml:lang=\"en\"><n3:stuff></n3:stuff></n1:elem2>"
        );
        assert_eq!(
            canonicalize(&d, elem2, Mode::Exclusive(&[]), None),
            "<n1:elem2 xmlns:n1=\"http://example.net\" xml:lang=\"en\"><n3:stuff xmlns:n3=\"ftp://example.org\"></n3:stuff></n1:elem2>"
        );
        let list = ["n0".to_string()];
        assert_eq!(
            canonicalize(&d, elem2, Mode::Exclusive(&list), None),
            "<n1:elem2 xmlns:n0=\"foo:bar\" xmlns:n1=\"http://example.net\" xml:lang=\"en\"><n3:stuff xmlns:n3=\"ftp://example.org\"></n3:stuff></n1:elem2>"
        );
    }

    #[test]
    fn exclusive_default_namespace_rules() {
        // The default namespace is utilised only by unprefixed elements; xmlns="" appears only to undo one.
        assert_eq!(
            exc("<a xmlns=\"urn:a\" xmlns:p=\"urn:p\"><p:b><c xmlns=\"\"/></p:b></a>"),
            "<a xmlns=\"urn:a\"><p:b xmlns:p=\"urn:p\"><c xmlns=\"\"></c></p:b></a>"
        );
        assert_eq!(exc("<p:a xmlns:p=\"urn:p\"><b xmlns=\"\"/></p:a>"), "<p:a xmlns:p=\"urn:p\"><b></b></p:a>");
        // Superfluous redeclarations disappear; an attribute's prefix is utilised.
        assert_eq!(
            exc("<p:a xmlns:p=\"urn:p\" xmlns:q=\"urn:q\"><p:b xmlns:p=\"urn:p\" q:x=\"1\"/></p:a>"),
            "<p:a xmlns:p=\"urn:p\"><p:b xmlns:q=\"urn:q\" q:x=\"1\"></p:b></p:a>"
        );
    }

    #[test]
    fn cost_stays_linear_with_many_namespaces_in_scope() {
        // 200 long declarations on the root and 20 000 children: rendering must not copy the in-scope set per
        // element (that would be gigabytes of copying for a 1 MiB SMP answer).
        let decls: String = (0..200).map(|i| format!(" xmlns:p{i}=\"urn:{}{i}\"", "x".repeat(400))).collect();
        let d = Document::parse(&format!("<r{decls}>{}</r>", "<a/>".repeat(20_000))).unwrap();
        for mode in [Mode::Inclusive, Mode::Exclusive(&[])] {
            let t = std::time::Instant::now();
            let out = canonicalize(&d, d.root, mode, None);
            assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
            assert_eq!(out.matches("<a></a>").count(), 20_000);
        }
    }

    #[test]
    fn the_xml_namespace_is_never_rendered_even_when_declared() {
        let src = "<r xmlns:xml=\"http://www.w3.org/XML/1998/namespace\" xml:lang=\"en\"><a/></r>";
        assert_eq!(inc(src), "<r xml:lang=\"en\"><a></a></r>");
        assert_eq!(exc(src), "<r xml:lang=\"en\"><a></a></r>");
        let d = Document::parse(src).unwrap();
        let listed = ["xml".to_string()];
        assert_eq!(canonicalize(&d, d.root, Mode::Exclusive(&listed), None), "<r xml:lang=\"en\"><a></a></r>");
    }

    #[test]
    fn enveloped_exclusion_and_comments() {
        let d = Document::parse("<r><!--x--><a>1</a><s><x/></s></r>").unwrap();
        let s = d.children(d.root).nth(1).unwrap();
        assert_eq!(canonicalize(&d, d.root, Mode::Inclusive, Some(s)), "<r><a>1</a></r>");
    }
}
