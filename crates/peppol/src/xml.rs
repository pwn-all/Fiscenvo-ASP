//! A strict, namespace-aware XML parser into a small arena DOM.
//!
//! quick-xml only tokenises; everything that matters for signatures is done here, on purpose, so it can be
//! reasoned about: line-end and attribute-value normalisation (XML 1.0 §2.11, §3.3.3), the five predefined
//! entities and character references only, prefixes kept as written, namespaces resolved and checked.
//!
//! Refused outright: DOCTYPE (so no external entities and no entity expansion), processing instructions after
//! the XML declaration, any encoding but UTF-8, undeclared prefixes, duplicate attributes, characters outside
//! the XML `Char` production, nesting deeper than [`MAX_DEPTH`] and more than [`MAX_NODES`] nodes.

use std::borrow::Cow;
use std::sync::Arc;

use quick_xml::events::Event;
use quick_xml::reader::Reader;

pub const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
pub const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";
pub const MAX_DEPTH: usize = 128;
const MAX_ATTRS: usize = 256;
/// Namespace declarations per document and the length of a namespace URI: every element keeps a copy of its
/// resolved namespace, and prefix lookups walk the declarations, so both are bounded (real documents use a
/// handful of short URIs).
pub const MAX_NS_DECLS: usize = 256;
pub const MAX_NS_LEN: usize = 512;
/// Nodes (elements, their attributes and text runs) per document. Each costs about 200 bytes against 4 bytes of input
/// (`<a/>`), so the count, not the input size, bounds memory. A million covers an invoice of 10 MB, as the Peppol
/// Testbed sends and hands out one, also when it is indented (the blanks between two elements are a node: up to
/// 870 000 in all); envelopes and SMP answers use far lower limits ([`Document::parse_limited`]).
pub const MAX_NODES: usize = 1_000_000;

/// What is wrong, and on which line of the text (none for a question to a document that was read).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("XML: {0}")]
pub struct XmlError(pub String, pub Option<u32>);

/// Caps a reflected token (prefix, element/attribute/entity name) in parser errors so adversarial input cannot
/// inflate error messages or HTTP responses.
fn brief(s: &str) -> String {
    const MAX: usize = 128;
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(MAX).collect();
    if chars.next().is_some() { format!("{taken}…") } else { taken }
}

/// Caps the full error message (covers external parser errors such as mismatched end tags too).
fn capped(m: impl Into<String>) -> XmlError {
    const MAX: usize = 256;
    let s = m.into();
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(MAX).collect();
    XmlError(if chars.next().is_some() { format!("{taken}…") } else { s }, None)
}

fn err<T>(m: impl Into<String>) -> Result<T, XmlError> {
    Err(capped(m))
}

pub type NodeId = usize;

#[derive(Debug, Clone)]
pub struct Attr {
    pub prefix: Option<String>,
    pub local: String,
    /// Shared with the declaration it resolves to (no copy per element).
    pub ns: Option<Arc<str>>,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct Element {
    pub prefix: Option<String>,
    pub local: String,
    pub ns: Option<Arc<str>>,
    /// Declarations written on this element: (prefix, uri); prefix `None` is the default namespace and an
    /// empty uri undeclares it.
    pub ns_decls: Vec<(Option<String>, Arc<str>)>,
    pub attrs: Vec<Attr>,
    pub children: Vec<NodeId>,
    /// Byte range of the element in [`Document::source`], from `<` of the start tag to after `>` of the end tag.
    pub span: (usize, usize),
}

#[derive(Debug, Clone)]
pub enum Kind {
    Element(Element),
    Text(String),
}

#[derive(Debug, Clone)]
pub struct Node {
    pub parent: Option<NodeId>,
    pub kind: Kind,
}

#[derive(Debug, Clone)]
pub struct Document {
    pub nodes: Vec<Node>,
    pub root: NodeId,
    /// The input after line-end normalisation; element spans index into it.
    pub source: String,
}

fn is_xml_char(c: char) -> bool {
    matches!(c, '\u{9}' | '\u{A}' | '\u{D}' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

/// `at`: where `s` is in the source; it moves to a character that is not allowed.
fn check_chars(s: &str, at: &mut usize) -> Result<(), XmlError> {
    match s.char_indices().find(|(_, c)| !is_xml_char(*c)) {
        Some((i, c)) => {
            *at += i;
            err(format!("character U+{:04X} is not allowed", c as u32))
        }
        None => Ok(()),
    }
}

/// Resolves `&name;` and `&#…;` in a raw attribute value or text run; in attribute values literal whitespace
/// becomes a space (character references keep the character they name). `at`: where `raw` is in the source; it moves on
/// with the reading.
fn unescape(raw: &str, attribute: bool, at: &mut usize) -> Result<String, XmlError> {
    let mut out = String::with_capacity(raw.len());
    let (mut rest, begins) = (raw, *at);
    while let Some(i) = rest.find(['&', '\t', '\n', '<']) {
        *at = begins + raw.len() - rest.len() + i;
        out.push_str(&rest[..i]);
        let c = rest.as_bytes()[i];
        match c {
            b'<' => return err("'<' in an attribute value"),
            b'\t' | b'\n' => {
                out.push(if attribute { ' ' } else { c as char });
                rest = &rest[i + 1..];
            }
            _ => {
                let end = rest[i..].find(';').ok_or_else(|| capped("unterminated reference"))? + i;
                out.push(reference(&rest[i + 1..end])?);
                rest = &rest[end + 1..];
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn reference(name: &str) -> Result<char, XmlError> {
    let code = if let Some(hex) = name.strip_prefix("#x") {
        u32::from_str_radix(hex, 16).ok()
    } else if let Some(dec) = name.strip_prefix('#') {
        dec.parse::<u32>().ok()
    } else {
        return match name {
            "lt" => Ok('<'),
            "gt" => Ok('>'),
            "amp" => Ok('&'),
            "apos" => Ok('\''),
            "quot" => Ok('"'),
            _ => err(format!("undefined entity &{};", brief(name))),
        };
    };
    code.and_then(char::from_u32)
        .filter(|c| is_xml_char(*c))
        .ok_or_else(|| capped(format!("bad character reference &{};", brief(name))))
}

/// XML 1.0 (Fifth Edition) §2.3 NameStartChar, without ':' (namespaces split it off).
fn name_start(c: char) -> bool {
    matches!(c, 'A'..='Z' | '_' | 'a'..='z' | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}' | '\u{2070}'..='\u{218F}'
        | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}' | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}'
        | '\u{10000}'..='\u{EFFFF}')
}

/// A non-colonised name (Namespaces in XML 1.0 NCName): what any other parser accepts, so nothing we accept
/// canonicalises into something others read differently (`<a//>` is refused, not read as an element named `a/`).
fn ncname(s: &str) -> bool {
    let mut cs = s.chars();
    cs.next().is_some_and(name_start)
        && cs.all(|c| {
            name_start(c)
                || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
        })
}

fn split_qname(q: &str) -> Result<(Option<String>, String), XmlError> {
    match q.split_once(':') {
        Some((p, l)) if ncname(p) && ncname(l) => Ok((Some(p.to_string()), l.to_string())),
        None if ncname(q) => Ok((None, q.to_string())),
        _ => err(format!("bad name {:?}", brief(q))),
    }
}

/// XML 1.0 §2.11: CRLF and lone CR become LF before anything else.
pub fn line_ends(input: &str) -> Cow<'_, str> {
    if input.contains('\r') { input.replace("\r\n", "\n").replace('\r', "\n").into() } else { input.into() }
}

impl Document {
    pub fn parse(input: &str) -> Result<Document, XmlError> {
        Self::parse_limited(input, MAX_NODES)
    }

    /// [`Document::parse`] with a lower node limit, for inputs whose shape is known to be small.
    pub fn parse_limited(input: &str, max_nodes: usize) -> Result<Document, XmlError> {
        // More start tags than the node budget are refused after one scan of the text, before any node is built
        // (a flood of empty elements would otherwise cost max_nodes allocations first).
        if start_tags(input) > max_nodes {
            return err("too many nodes");
        }
        let source = line_ends(input).into_owned();
        let mut at = 0;
        let (nodes, root) = Self::nodes(&source, max_nodes, &mut at).map_err(|e| {
            let before = &source.as_bytes()[..at.min(source.len())];
            XmlError(e.0, Some(1 + before.iter().filter(|b| **b == b'\n').count() as u32))
        })?;
        Ok(Document { nodes, root, source })
    }

    /// The nodes of `source` and which one is the root. `at` is how far it was read: an error is there.
    fn nodes(source: &str, mut max_nodes: usize, at: &mut usize) -> Result<(Vec<Node>, NodeId), XmlError> {
        let src = source.trim_start_matches('\u{FEFF}');
        let offset = source.len() - src.len();
        let mut reader = Reader::from_str(src);
        let cfg = reader.config_mut();
        cfg.check_end_names = true;
        cfg.check_comments = true;
        cfg.expand_empty_elements = false;
        cfg.allow_dangling_amp = false;

        let mut nodes: Vec<Node> = Vec::new();
        let mut stack: Vec<NodeId> = Vec::new();
        let mut root = None;
        let mut seen_markup = false;
        let mut decls_total = 0usize;
        loop {
            let start = reader.buffer_position() as usize + offset;
            *at = start;
            let ev = reader.read_event().map_err(|e| {
                *at = reader.error_position() as usize + offset;
                capped(format!("{e} at byte {}", reader.error_position()))
            })?;
            match ev {
                Event::Decl(d) => {
                    if seen_markup {
                        return err("XML declaration must come first");
                    }
                    if let Some(enc) = d.encoding() {
                        let enc = enc.map_err(|e| capped(e.to_string()))?;
                        if !enc.eq_ignore_ascii_case("utf-8") {
                            return err("only UTF-8 documents are accepted");
                        }
                    }
                }
                Event::DocType(_) => return err("DOCTYPE is not allowed"),
                Event::PI(_) => return err("processing instructions are not allowed"),
                ev @ (Event::Start(_) | Event::Empty(_)) => {
                    let empty = matches!(ev, Event::Empty(_));
                    let (Event::Start(e) | Event::Empty(e)) = ev else { unreachable!() };
                    if stack.is_empty() && root.is_some() {
                        return err("more than one root element");
                    }
                    if stack.len() >= MAX_DEPTH {
                        return err("document nested too deeply");
                    }
                    let (prefix, local) = split_qname(e.name().as_ref())?;
                    let mut ns_decls: Vec<(Option<String>, Arc<str>)> = Vec::new();
                    let mut raw_attrs = Vec::new();
                    let mut attrs_iter = e.attributes();
                    attrs_iter.with_checks(true);
                    for a in attrs_iter {
                        let a = a.map_err(|e| capped(e.to_string()))?;
                        let key = a.key.as_ref();
                        *at = source.substr_range(&a.value).map_or(start, |r| r.start);
                        check_chars(&a.value, at)?;
                        let value = unescape(&a.value, true, at)?;
                        *at = start;
                        if key == "xmlns" {
                            if value == XML_NS || value == XMLNS_NS {
                                return err("reserved namespace bound as default");
                            }
                            ns_decls.push((None, Arc::from(value)));
                        } else if let Some(p) = key.strip_prefix("xmlns:") {
                            if !ncname(p) {
                                return err(format!("bad namespace prefix {:?}", brief(p)));
                            }
                            if value.is_empty() {
                                return err(format!("prefix {} cannot be undeclared", brief(p)));
                            }
                            if p == "xmlns" || (p == "xml") != (value == XML_NS) || value == XMLNS_NS {
                                return err(format!("reserved prefix or namespace misuse: {}", brief(p)));
                            }
                            ns_decls.push((Some(p.to_string()), Arc::from(value)));
                        } else {
                            raw_attrs.push((split_qname(key)?, value));
                        }
                        if ns_decls.len() + raw_attrs.len() > MAX_ATTRS {
                            return err("too many attributes");
                        }
                        if ns_decls.last().is_some_and(|(_, u)| u.len() > MAX_NS_LEN) {
                            return err("namespace URI too long");
                        }
                    }
                    decls_total += ns_decls.len();
                    if decls_total > MAX_NS_DECLS {
                        return err("too many namespace declarations");
                    }
                    // An attribute costs as much as a node, and takes the room of one.
                    max_nodes = max_nodes.saturating_sub(raw_attrs.len());
                    let id = nodes.len();
                    room(&nodes, max_nodes)?;
                    nodes.push(Node {
                        parent: stack.last().copied(),
                        kind: Kind::Element(Element {
                            prefix: prefix.clone(),
                            local,
                            ns: None,
                            ns_decls,
                            attrs: Vec::new(),
                            children: Vec::new(),
                            span: (start, start),
                        }),
                    });
                    // Resolve names now that this element's declarations are in scope.
                    let ns = resolve_in(&nodes, id, prefix.as_deref())?;
                    let mut attrs: Vec<Attr> = Vec::with_capacity(raw_attrs.len());
                    for ((p, l), value) in raw_attrs {
                        let ans = match &p {
                            None => None,
                            Some(p) => Some(
                                resolve_in(&nodes, id, Some(p))?
                                    .ok_or_else(|| capped(format!("undeclared prefix {}", brief(p))))?,
                            ),
                        };
                        if attrs.iter().any(|a| a.ns == ans && a.local == l) {
                            return err(format!("duplicate attribute {}", brief(&l)));
                        }
                        attrs.push(Attr { prefix: p, local: l, ns: ans, value });
                    }
                    if prefix.is_some() && ns.is_none() {
                        return err(format!("undeclared prefix {}", brief(prefix.as_deref().unwrap_or_default())));
                    }
                    if let Kind::Element(el) = &mut nodes[id].kind {
                        el.ns = ns;
                        el.attrs = attrs;
                    }
                    match stack.last() {
                        Some(&p) => push_child(&mut nodes, p, id),
                        None => root = Some(id),
                    }
                    seen_markup = true;
                    if empty {
                        set_end(&mut nodes, id, reader.buffer_position() as usize + offset);
                    } else {
                        stack.push(id);
                    }
                }
                Event::End(_) => {
                    let id = stack.pop().ok_or_else(|| capped("unexpected end tag"))?;
                    set_end(&mut nodes, id, reader.buffer_position() as usize + offset);
                }
                Event::Text(t) => {
                    check_chars(&t, at)?;
                    if t.contains('&') {
                        return err("stray '&'");
                    }
                    if stack.is_empty() {
                        // (Only blanks may be here: an error is at what is none.)
                        *at += t.find(|c| !blank(c)).unwrap_or(0);
                    }
                    text(&mut nodes, &stack, &t, root.is_some(), max_nodes)?;
                }
                Event::GeneralRef(r) => {
                    let c = reference(&r)?;
                    text(&mut nodes, &stack, c.encode_utf8(&mut [0; 4]), root.is_some(), max_nodes)?;
                }
                Event::CData(t) => {
                    *at += "<![CDATA[".len();
                    check_chars(&t, at)?;
                    if stack.is_empty() {
                        return err("CDATA outside the root element");
                    }
                    text(&mut nodes, &stack, &t, true, max_nodes)?;
                }
                // Checked and dropped: nothing reads comments (canonicalisation leaves them out), so a flood of them
                // builds no nodes, and the text on either side is one run, as canonicalisation writes it.
                Event::Comment(c) => {
                    *at += "<!--".len();
                    check_chars(&c, at)?;
                    seen_markup = true;
                }
                Event::Eof => break,
            }
        }
        if !stack.is_empty() {
            return err("unclosed element");
        }
        Ok((nodes, root.ok_or_else(|| capped("no root element"))?))
    }

    pub fn element(&self, id: NodeId) -> Option<&Element> {
        match &self.nodes.get(id)?.kind {
            Kind::Element(e) => Some(e),
            _ => None,
        }
    }

    /// The element, for ids known to be elements (from [`Document::children`] and friends).
    pub fn el(&self, id: NodeId) -> &Element {
        self.element(id).expect("element id")
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id].parent
    }

    /// Child elements in document order.
    pub fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.element(id).into_iter().flat_map(|e| e.children.iter().copied()).filter(|c| self.element(*c).is_some())
    }

    pub fn is(&self, id: NodeId, ns: &str, local: &str) -> bool {
        self.element(id).is_some_and(|e| e.local == local && e.ns.as_deref() == Some(ns))
    }

    /// Child elements with this name.
    pub fn children_named<'a>(&'a self, id: NodeId, ns: &'a str, local: &'a str) -> impl Iterator<Item = NodeId> + 'a {
        self.children(id).filter(move |c| self.is(*c, ns, local))
    }

    /// The first child element with this name.
    pub fn child(&self, id: NodeId, ns: &str, local: &str) -> Option<NodeId> {
        self.children_named(id, ns, local).next()
    }

    /// Exactly one child element with this name, or an error naming it.
    pub fn one_child(&self, id: NodeId, ns: &str, local: &str) -> Result<NodeId, XmlError> {
        let mut it = self.children_named(id, ns, local);
        match (it.next(), it.next()) {
            (Some(c), None) => Ok(c),
            (None, _) => err(format!("missing {local}")),
            _ => err(format!("more than one {local}")),
        }
    }

    /// An attribute by namespace (`None` for unqualified) and local name.
    pub fn attr(&self, id: NodeId, ns: Option<&str>, local: &str) -> Option<&str> {
        self.element(id)?.attrs.iter().find(|a| a.local == local && a.ns.as_deref() == ns).map(|a| a.value.as_str())
    }

    /// All text below the node, in document order.
    pub fn text(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        match &self.nodes[id].kind {
            Kind::Text(t) => out.push_str(t),
            Kind::Element(e) => e.children.iter().for_each(|c| self.collect_text(*c, out)),
        }
    }

    /// Trimmed text of an element that must have no child elements.
    pub fn leaf_text(&self, id: NodeId) -> Result<String, XmlError> {
        if self.children(id).next().is_some() {
            return err(format!("{} must hold text only", self.el(id).local));
        }
        Ok(self.text(id).trim().to_string())
    }

    /// The namespace bound to `prefix` (None = default) in scope at `id`.
    pub fn resolve(&self, id: NodeId, prefix: Option<&str>) -> Option<&str> {
        if prefix == Some("xml") {
            return Some(XML_NS);
        }
        let mut cur = Some(id);
        while let Some(n) = cur {
            if let Some(e) = self.element(n)
                && let Some((_, uri)) = e.ns_decls.iter().find(|(p, _)| p.as_deref() == prefix)
            {
                return (!uri.is_empty()).then_some(&**uri);
            }
            cur = self.nodes[n].parent;
        }
        None
    }

    /// Every namespace binding in scope at `id` (innermost wins), without the implicit `xml` one; an
    /// undeclared default is left out.
    pub fn in_scope(&self, id: NodeId) -> Vec<(Option<&str>, &str)> {
        let mut out: Vec<(Option<&str>, &str)> = Vec::new();
        let mut seen: Vec<Option<&str>> = Vec::new();
        let mut cur = Some(id);
        while let Some(n) = cur {
            if let Some(e) = self.element(n) {
                for (p, uri) in &e.ns_decls {
                    if !seen.contains(&p.as_deref()) {
                        seen.push(p.as_deref());
                        if !uri.is_empty() {
                            out.push((p.as_deref(), &**uri));
                        }
                    }
                }
            }
            cur = self.nodes[n].parent;
        }
        out
    }

    /// Elements carrying `value` in any identifier-like attribute (`wsu:Id`, `Id`, `ID`, `id`, `xml:id`).
    /// Signature checks require exactly one, so a second element with the same id cannot be slipped in.
    pub fn by_id(&self, value: &str) -> Vec<NodeId> {
        (0..self.nodes.len())
            .filter(|&i| {
                self.element(i).is_some_and(|e| {
                    e.attrs.iter().any(|a| matches!(a.local.as_str(), "Id" | "ID" | "id") && a.value == value)
                })
            })
            .collect()
    }

    /// The source text of an element, exactly as received (after line-end normalisation).
    pub fn raw(&self, id: NodeId) -> &str {
        let (s, e) = self.el(id).span;
        &self.source[s..e]
    }

    /// The document with `xml` written in front of an element.
    pub fn insert_before(&self, id: NodeId, xml: &str) -> String {
        let (before, after) = self.source.split_at(self.el(id).span.0);
        [before, xml, after].concat()
    }
}

fn resolve_in(nodes: &[Node], id: NodeId, prefix: Option<&str>) -> Result<Option<Arc<str>>, XmlError> {
    if prefix == Some("xml") {
        return Ok(Some(Arc::from(XML_NS)));
    }
    if prefix == Some("xmlns") {
        return err("the xmlns prefix cannot be used for names");
    }
    let mut cur = Some(id);
    while let Some(n) = cur {
        if let Kind::Element(e) = &nodes[n].kind
            && let Some((_, uri)) = e.ns_decls.iter().find(|(p, _)| p.as_deref() == prefix)
        {
            return Ok((!uri.is_empty()).then(|| uri.clone()));
        }
        cur = nodes[n].parent;
    }
    Ok(None)
}

/// The start tags of `s`, at most one per element: a "<" not followed by "/", "!" or "?", outside comments, CDATA
/// sections and processing instructions (whose "<" are no nodes). Never more than the elements the parser builds.
/// The end is looked for after the opening, so `<!-->` opens a comment rather than closing one.
fn start_tags(s: &str) -> usize {
    let mut n = 0;
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        rest = &rest[i + 1..];
        let (body, end) = if let Some(b) = rest.strip_prefix("!--") {
            (b, "-->")
        } else if let Some(b) = rest.strip_prefix("![CDATA[") {
            (b, "]]>")
        } else if let Some(b) = rest.strip_prefix('?') {
            (b, "?>")
        } else {
            n += usize::from(!rest.starts_with(['/', '!']));
            continue;
        };
        match body.find(end) {
            Some(j) => rest = &body[j + end.len()..],
            None => break,
        }
    }
    n
}

fn room(nodes: &[Node], max_nodes: usize) -> Result<(), XmlError> {
    if nodes.len() >= max_nodes { err("too many nodes") } else { Ok(()) }
}

fn push_child(nodes: &mut [Node], parent: NodeId, child: NodeId) {
    if let Kind::Element(e) = &mut nodes[parent].kind {
        e.children.push(child);
    }
}

fn set_end(nodes: &mut [Node], id: NodeId, end: usize) {
    if let Kind::Element(e) = &mut nodes[id].kind {
        e.span.1 = end;
    }
}

/// White space, after `line_ends`.
fn blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

fn text(nodes: &mut Vec<Node>, stack: &[NodeId], t: &str, after_root: bool, max_nodes: usize) -> Result<(), XmlError> {
    let Some(&p) = stack.last() else {
        if !t.chars().all(blank) {
            return err(if after_root { "text after the root element" } else { "text before the root element" });
        }
        return Ok(());
    };
    // Merge with a preceding text node so `a&amp;b` is one node, as in the XPath data model.
    if let Some(&last) = nodes_last_child(nodes, p)
        && let Kind::Text(s) = &mut nodes[last].kind
    {
        s.push_str(t);
        return Ok(());
    }
    let id = nodes.len();
    room(nodes, max_nodes)?;
    nodes.push(Node { parent: Some(p), kind: Kind::Text(t.to_string()) });
    push_child(nodes, p, id);
    Ok(())
}

fn nodes_last_child(nodes: &[Node], p: NodeId) -> Option<&NodeId> {
    match &nodes[p].kind {
        Kind::Element(e) => e.children.last(),
        _ => None,
    }
}

/// Escapes text for element content. Characters XML cannot carry at all (control characters, which can come
/// from a peer's input into an error message) become U+FFFD, so whatever we write parses.
pub fn esc(s: &str) -> String {
    escape(s, false)
}

/// Escapes text for a double-quoted attribute value.
pub fn esc_attr(s: &str) -> String {
    escape(s, true)
}

fn escape(s: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            // A raw CR is read back as LF (XML 1.0 §2.11), and tab or line breaks in an attribute as blanks
            // (§3.3.3): as character references they survive, so what is written reads back the same.
            '\r' => out.push_str("&#13;"),
            '\t' if attribute => out.push_str("&#9;"),
            '\n' if attribute => out.push_str("&#10;"),
            c if is_xml_char(c) => out.push(c),
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_namespaces_and_spans() {
        let src = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<a:r xmlns:a=\"urn:a\" xmlns=\"urn:d\" x=\"1&#x9;2\t3\"><b a:y=\"&lt;\">t&amp;u<![CDATA[<c>]]></b><!-- c --><e/></a:r>";
        let d = Document::parse(src).unwrap();
        let r = d.el(d.root);
        assert_eq!((r.prefix.as_deref(), r.local.as_str(), r.ns.as_deref()), (Some("a"), "r", Some("urn:a")));
        assert_eq!(d.attr(d.root, None, "x"), Some("1\t2 3"));
        let b = d.child(d.root, "urn:d", "b").unwrap();
        assert_eq!(d.text(b), "t&u<c>");
        assert_eq!(d.attr(b, Some("urn:a"), "y"), Some("<"));
        let e = d.child(d.root, "urn:d", "e").unwrap();
        assert_eq!(d.raw(e), "<e/>");
        assert_eq!(d.raw(b), "<b a:y=\"&lt;\">t&amp;u<![CDATA[<c>]]></b>");
        assert!(!d.source.contains('\r'));
        assert_eq!(d.one_child(d.root, "urn:d", "x").unwrap_err().0, "missing x");
        assert_eq!(d.leaf_text(d.root).unwrap_err().0, "r must hold text only");
        let twice = Document::parse("<r xmlns=\"urn:d\"><b/><b/></r>").unwrap();
        assert_eq!(twice.one_child(twice.root, "urn:d", "b").unwrap_err().0, "more than one b");
    }

    #[test]
    fn refuses_dangerous_or_broken_input() {
        for bad in [
            "<!DOCTYPE r [<!ENTITY x SYSTEM \"file:///etc/passwd\">]><r>&x;</r>",
            "<r>&x;</r>",
            "<?xml version=\"1.0\"?><?pi x?><r/>",
            "<p:r/>",
            "<r a=\"1\" a=\"2\"/>",
            "<r xmlns:p=\"urn:x\" xmlns:q=\"urn:x\" p:a=\"1\" q:a=\"2\"/>",
            "<r xmlns:p=\"\"/>",
            "<r/><s/>",
            "<r>\u{1}</r>",
            "<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><r/>",
            "<r></s>",
            "<r>",
            "text<r/>",
            "<r xmlns:xml=\"urn:not-xml\"/>",
            "<r/><?xml version=\"1.0\"?>",
            "<r xmlns=\"http://www.w3.org/2000/xmlns/\"/>",
            "<r xmlns=\"http://www.w3.org/XML/1998/namespace\"/>",
            "<xmlns:r/>",
            "<r>a & b</r>",
            "<![CDATA[x]]><r/>",
            "<r/></r>",
        ] {
            assert!(Document::parse(bad).is_err(), "{bad}");
        }
        let deep = "<a>".repeat(MAX_DEPTH + 1) + &"</a>".repeat(MAX_DEPTH + 1);
        assert!(Document::parse(&deep).is_err());
    }

    /// An error in a value or a text is on its own line, however many lines the tag or the text has; one of the tag
    /// itself on the first of it.
    #[test]
    fn an_error_names_its_line() {
        for (xml, line) in [
            ("<r\n a='1'\n b='x\n&y;'/>", 4),
            ("<r\n a='1'\n b='x\n&#1;\n&#2;'/>", 4),
            ("<r\n a='1'\n b='x\n\u{1}'/>", 4),
            ("<r\n a='1'\n b='\n<'/>", 4),
            ("\u{FEFF}\r\n<r>\r\n<s>a\r\nb\r\nc\u{1}</s></r>", 5),
            ("<r>\n<![CDATA[\na\n\u{1}]]></r>", 4),
            ("<r>\n<!--\na\n\u{1}--></r>", 4),
            ("<r>\na\nb &x;\n</r>", 3),
            ("<r>\n<s\n a='1\n2'\n a='2'/></r>", 2),
            ("<r>\n<s\n a='1\n2'\n p:b='2'/></r>", 2),
            ("<r/>\n\n \ttext\nmore", 3),
            ("<r/>\n<!-- c -->\n\ntext", 4),
            ("\u{FEFF}\r\n\r\ntext\r\n<r/>", 3),
            ("<r/>\n\n&amp;", 3),
        ] {
            assert_eq!(Document::parse(xml).unwrap_err().1, Some(line), "{xml:?}");
        }
    }

    #[test]
    fn escaped_values_read_back_the_same() {
        for v in ["a\rb", "a\r\nb", "a\tb\nc", " x ", "&<>\"'"] {
            let d = Document::parse(&format!("<r a=\"{}\">{}</r>", esc_attr(v), esc(v))).unwrap();
            assert_eq!(d.text(d.root), v, "text {v:?}");
            assert_eq!(d.attr(d.root, None, "a"), Some(v), "attribute {v:?}");
        }
    }

    #[test]
    fn names_are_xml_names() {
        for bad in [
            "<a//>",
            "<SS92//>",
            "<1a/>",
            "<a b/c=\"1\"/>",
            "<-a/>",
            "<a:/>",
            "<:a/>",
            "<a:b:c/>",
            // Declared prefixes are names too: an empty one would canonicalise as the default namespace.
            "<a xmlns:=\"urn:x\"/>",
            "<a xmlns:a/b=\"urn:x\"/>",
            "<a xmlns:1p=\"urn:x\"/>",
        ] {
            assert!(Document::parse(bad).is_err(), "{bad}");
        }
        for good in ["<a/>", "<a.b-c_1/>", "<_x/>", "<p:a xmlns:p=\"urn:p\"/>", "<\u{e9}t\u{e9}/>", "<a b-c.d=\"1\"/>"]
        {
            assert!(Document::parse(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn escaped_text_always_parses_back() {
        // Characters XML cannot carry become U+FFFD instead of breaking the document we write.
        let t = format!("<r a=\"{}\">{}</r>", esc_attr("a\u{1}\"b"), esc("x\u{0}\u{1b}<y"));
        let d = Document::parse(&t).expect("escaped text parses");
        assert_eq!(d.text(d.root), "x\u{FFFD}\u{FFFD}<y");
        assert_eq!(d.attr(d.root, None, "a"), Some("a\u{FFFD}\"b"));
    }

    #[test]
    fn node_count_is_capped() {
        // 4 MB of empty elements would cost more than 200 MB as a tree.
        let err = Document::parse(&format!("<r>{}</r>", "<a/>".repeat(MAX_NODES))).unwrap_err();
        assert!(err.0.contains("too many nodes"), "{err}");
        // An indented invoice of 10 MB has as many as this.
        assert!(Document::parse(&format!("<r>{}</r>", "<a> </a>".repeat(405_000))).is_ok());
        // Refused by the scan before any node is built; end tags are no nodes and do not count.
        assert!(Document::parse_limited("<r><a></a><a></a></r>", 3).is_ok());
        assert!(Document::parse_limited("<r><a/><a/><a/></r>", 3).is_err());
        // An attribute costs as much as a node: three elements and three attributes are six.
        let six = "<r><a b='1' c='2'/><a b='1'/></r>";
        assert!(Document::parse_limited(six, 6).is_ok());
        assert!(Document::parse_limited(six, 5).unwrap_err().0.contains("too many nodes"));
    }

    #[test]
    fn markup_inside_cdata_comments_and_the_declaration_is_no_node() {
        // Within the budget however many "<" a CDATA section, a comment or the XML declaration holds.
        for (xml, nodes) in [
            ("<r><![CDATA[<<<<<a<b>]]></r>", 2),
            ("<!-- a < b < c <d/> --><r/>", 1),
            ("<?xml version=\"1.0\" encoding=\"UTF-8\"?><r><a/><b/></r>", 3),
            ("<r><!--<x/><y/>--><a/></r>", 2),
            // A comment may begin with ">": it ends at the "-->" after its opening, not at "<!-->".
            ("<r><!--><x/><y/>--><a/></r>", 2),
        ] {
            let d = Document::parse_limited(xml, nodes).unwrap_or_else(|e| panic!("{xml}: {e}"));
            assert_eq!(d.nodes.len(), nodes, "{xml}");
        }
        // Elements are still counted after a CDATA section or a comment.
        assert!(Document::parse_limited("<r><![CDATA[x]]><a/><a/><a/></r>", 3).is_err());
        assert!(Document::parse_limited("<r><!--x--><a/><a/></r>", 2).is_err());
    }

    #[test]
    fn comments_build_no_nodes_and_the_text_around_one_is_one_run() {
        // A flood of empty comments costs one scan, not a node each (it was refused only after building
        // MAX_NODES of them).
        let flood = format!("<r>{}</r>", "<!---->".repeat(MAX_NODES + 1));
        assert_eq!(Document::parse(&flood).expect("comments only").nodes.len(), 1);
        let d = Document::parse("<r>a<!-- x -->b<s/></r>").unwrap();
        assert_eq!(d.nodes.len(), 3, "r, the text \"ab\", s");
        assert_eq!(d.text(d.root), "ab");
    }

    #[test]
    fn ids_and_scope() {
        let d =
            Document::parse("<r xmlns:p=\"urn:p\"><x Id=\"a\"/><y xmlns=\"urn:y\" id=\"a\"><z xmlns=\"\"/></y></r>")
                .unwrap();
        assert_eq!(d.by_id("a").len(), 2);
        let y = d.children(d.root).nth(1).unwrap();
        let z = d.children(y).next().unwrap();
        assert_eq!(d.el(z).ns, None);
        assert_eq!(d.resolve(z, None), None);
        assert_eq!(d.in_scope(z), vec![(Some("p"), "urn:p")]);
    }

    #[test]
    fn parser_errors_bound_reflected_input() {
        let huge = "a".repeat(256 * 1024);
        for xml in [
            format!("<{huge}:Invoice/>"),
            format!("<r {huge}:a=\"1\"/>"),
            format!("<r xmlns:{huge}=\"\"/>"),
            format!("<r>&{huge};</r>"),
            format!("<{huge}></other>"),
            format!("<{huge}::bad/>"),
        ] {
            let err = Document::parse(&xml).unwrap_err();
            assert!(err.0.len() <= 512, "error reflected unbounded input ({} bytes): {:.120}", err.0.len(), err.0);
        }
    }
}
