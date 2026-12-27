//! MIME `multipart/related` packaging for SOAP with attachments (RFC 2387), as AS4 uses it: the SOAP envelope
//! first, then one part per payload with a `Content-ID`. Bodies are binary; base64 parts are decoded.

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("MIME: {0}")]
pub struct MimeError(pub String);

fn err<T>(m: impl Into<String>) -> Result<T, MimeError> {
    Err(MimeError(m.into()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub content_type: String,
    /// Without the angle brackets.
    pub content_id: Option<String>,
    pub body: Vec<u8>,
}

/// A parameter of a header value like `multipart/related; boundary="x"; type="application/soap+xml"`.
pub fn header_param(value: &str, name: &str) -> Option<String> {
    let mut rest = value;
    while let Some(i) = rest.find(';') {
        rest = rest[i + 1..].trim_start();
        let (k, v) = rest.split_once('=')?;
        let v = v.trim_start();
        let (val, tail) = if let Some(q) = v.strip_prefix('"') {
            let end = q.find('"')?;
            (q[..end].to_string(), &q[end + 1..])
        } else {
            let end = v.find(';').unwrap_or(v.len());
            (v[..end].trim().to_string(), &v[end..])
        };
        if k.trim().eq_ignore_ascii_case(name) {
            return Some(val);
        }
        rest = tail;
    }
    None
}

/// The media type without parameters, lower-cased.
pub fn media_type(value: &str) -> String {
    value.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// Splits a `multipart/related` body into parts.
pub fn parse(content_type: &str, body: &[u8], max_parts: usize) -> Result<Vec<Part>, MimeError> {
    if media_type(content_type) != "multipart/related" {
        return err("not multipart/related");
    }
    let boundary = header_param(content_type, "boundary").ok_or_else(|| MimeError("no boundary".into()))?;
    if boundary.is_empty() || boundary.len() > 70 {
        return err("bad boundary");
    }
    let delim = format!("--{boundary}").into_bytes();
    // Delimiters start a line: at offset 0 or after a line break.
    let mut starts = Vec::new();
    let mut pos = 0;
    while let Some(i) = find(body, &delim, pos) {
        if i == 0 || body[i - 1] == b'\n' {
            starts.push(i);
        }
        pos = i + delim.len();
    }
    let mut parts = Vec::new();
    for w in starts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let after = a + delim.len();
        if body[after..].starts_with(b"--") {
            break;
        }
        let line_end = find(body, b"\n", after).ok_or_else(|| MimeError("unterminated delimiter".into()))? + 1;
        // The line break before the next delimiter belongs to the delimiter.
        let mut end = b - 1;
        if end > line_end && body[end - 1] == b'\r' {
            end -= 1;
        }
        if end < line_end {
            return err("empty part");
        }
        parts.push(part(&body[line_end..end])?);
        if parts.len() > max_parts {
            return err("too many MIME parts");
        }
    }
    let closed = starts.last().is_some_and(|&s| body[s + delim.len()..].starts_with(b"--"));
    if !closed {
        return err("missing closing delimiter");
    }
    if parts.is_empty() {
        return err("no parts");
    }
    Ok(parts)
}

/// A part's header has a few hundred bytes.
const MAX_HEADER: usize = 64 * 1024;

fn part(raw: &[u8]) -> Result<Part, MimeError> {
    let (head_end, body_start) = match find(raw, b"\r\n\r\n", 0) {
        Some(i) => (i, i + 4),
        None => match find(raw, b"\n\n", 0) {
            Some(i) => (i, i + 2),
            None => return err("part without header end"),
        },
    };
    // Before a signature was looked at: each line costs many times its own length.
    if head_end > MAX_HEADER {
        return err("part header too large");
    }
    let head = std::str::from_utf8(&raw[..head_end]).map_err(|_| MimeError("non-UTF-8 part header".into()))?;
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in head.split('\n').map(|l| l.trim_end_matches('\r')) {
        if line.starts_with([' ', '\t']) {
            match headers.last_mut() {
                Some(h) => {
                    h.1.push(' ');
                    h.1.push_str(line.trim());
                }
                None => return err("continuation without header"),
            }
        } else if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        } else if !line.is_empty() {
            return err("bad part header");
        }
    }
    let get = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    let content_type = get("content-type").unwrap_or_else(|| "text/plain".into());
    let content_id = get("content-id").map(|v| v.trim().trim_start_matches('<').trim_end_matches('>').to_string());
    let raw_body = &raw[body_start..];
    let body = match get("content-transfer-encoding").map(|v| v.to_ascii_lowercase()).as_deref() {
        None | Some("binary" | "8bit" | "7bit") => raw_body.to_vec(),
        Some("base64") => {
            let s: String = String::from_utf8_lossy(raw_body).chars().filter(|c| !c.is_ascii_whitespace()).collect();
            crate::b64::decode(&s).map_err(|_| MimeError("bad base64 part".into()))?
        }
        Some(_) => return err("unsupported Content-Transfer-Encoding"),
    };
    Ok(Part { content_type, content_id, body })
}

/// Builds the body and returns `(content_type_header, body)`; the first part is the root.
pub fn build(parts: &[Part]) -> (String, Vec<u8>) {
    let mut rnd = [0u8; 12];
    getrandom::fill(&mut rnd).expect("system random source");
    let boundary = format!("----=_Part_{}", rnd.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let mut body = Vec::new();
    for p in parts {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: {}\r\nContent-Transfer-Encoding: binary\r\n", p.content_type)
                .as_bytes(),
        );
        if let Some(id) = &p.content_id {
            body.extend_from_slice(format!("Content-ID: <{id}>\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&p.body);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let root_type = parts.first().map(|p| media_type(&p.content_type)).unwrap_or_default();
    (format!("multipart/related; boundary=\"{boundary}\"; type=\"{root_type}\"; charset=UTF-8"), body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_binary() {
        let parts = vec![
            Part {
                content_type: "application/soap+xml; charset=UTF-8".into(),
                content_id: None,
                body: b"<e/>".to_vec(),
            },
            Part {
                content_type: "application/octet-stream".into(),
                content_id: Some("a@b".into()),
                body: (0..=255u8).chain(b"\r\n--x".iter().copied()).collect(),
            },
        ];
        let (ct, body) = build(&parts);
        assert_eq!(header_param(&ct, "type").as_deref(), Some("application/soap+xml"));
        let back = parse(&ct, &body, 10).unwrap();
        assert_eq!(back[0].body, parts[0].body);
        assert_eq!(back[1], parts[1]);
    }

    #[test]
    fn parses_foreign_layout() {
        let ct = "Multipart/Related;\r\n\tboundary=uuid:1; type=\"application/soap+xml\"";
        let body = b"preamble\r\n--uuid:1\r\nContent-Type: application/soap+xml\r\n\r\n<e/>\r\n--uuid:1\r\ncontent-id:\r\n <p1>\r\nContent-Transfer-Encoding: base64\r\n\r\naGk=\r\n--uuid:1--";
        let p = parse(ct, body, 10).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[1].content_id.as_deref(), Some("p1"));
        assert_eq!(p[1].body, b"hi");
        assert!(parse(ct, b"--uuid:1\r\n\r\nx\r\n", 10).is_err());
        assert!(parse("text/xml", body, 10).is_err());
    }

    #[test]
    fn unsupported_transfer_encoding_does_not_echo_header_value() {
        let ct = "multipart/related; boundary=\"b\"; type=\"application/soap+xml\"";
        let huge = "&".repeat(1024 * 1024);
        let body = format!(
            "--b\r\nContent-Type: application/soap+xml\r\nContent-Transfer-Encoding: {huge}\r\n\r\n<e/>\r\n--b--\r\n"
        );
        let err = parse(ct, body.as_bytes(), 10).unwrap_err();
        assert!(err.0.len() < 128, "MIME error must not reflect header value, got {} bytes", err.0.len());
        assert!(!err.0.contains('&'));
    }
}
