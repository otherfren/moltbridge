//! The one multipart body the bridge writes: a few plain fields and one file.

const TRIES: usize = 4;

/// The name between quotes: no CR, LF, quote, backslash or control character; what else it holds stays.
pub(super) fn file_name(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control() && !matches!(c, '"' | '\\')).collect();
    if clean.trim().is_empty() { "file".into() } else { clean }
}

/// A type that fits into a header line as it is, or the one for any bytes.
pub(super) fn mime(told: &str) -> &str {
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b));
    match told.split_once('/') {
        Some((kind, sub)) if word(kind) && word(sub) => told,
        _ => "application/octet-stream",
    }
}

/// A boundary that stands nowhere in the content; `None` without randomness.
pub(super) fn boundary(fields: &[(&str, String)], bytes: &[u8]) -> Option<String> {
    for _ in 0..TRIES {
        let mut raw = [0u8; 16];
        getrandom::getrandom(&mut raw).ok()?;
        let b = crate::store::hex(&raw);
        let within = |hay: &[u8]| hay.windows(b.len()).any(|w| w == b.as_bytes());
        if !within(bytes) && !fields.iter().any(|(_, v)| within(v.as_bytes())) {
            return Some(b);
        }
    }
    None
}

/// The body: `fields` by name, then the file as the field `field`. `bytes` becomes the body, so the file is held once.
pub(super) fn body(boundary: &str, fields: &[(&str, String)], field: &str, name: &str, mime_told: &str, mut bytes: Vec<u8>) -> Vec<u8> {
    let mut head = Vec::new();
    for (name, value) in fields {
        head.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    head.extend_from_slice(format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
        file_name(name), mime(mime_told),
    ).as_bytes());
    bytes.reserve_exact(head.len() + boundary.len() + 8);
    bytes.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    bytes.splice(0..0, head);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_is_these_bytes() {
        let fields = [("chat_id", "42".to_owned()), ("reply_parameters", "{\"message_id\":7}".to_owned())];
        let out = body("XX", &fields, "document", "Bericht \u{e4}\"\r\n\\\u{7}.pdf", "application/pdf", b"a\r\n--b".to_vec());
        let want = "--XX\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n42\r\n\
            --XX\r\nContent-Disposition: form-data; name=\"reply_parameters\"\r\n\r\n{\"message_id\":7}\r\n\
            --XX\r\nContent-Disposition: form-data; name=\"document\"; filename=\"Bericht \u{e4}.pdf\"\r\n\
            Content-Type: application/pdf\r\n\r\na\r\n--b\r\n--XX--\r\n";
        assert_eq!(String::from_utf8(out).expect("text"), want);
    }

    #[test]
    fn a_name_or_type_that_would_break_a_line_is_not_written() {
        assert_eq!(file_name("\r\n\"\u{1}"), "file");
        assert_eq!(file_name("a\u{85}b\u{2028}c"), "ab\u{2028}c");
        for bad in ["", "text", "text/plain\r\nX: y", "text/pl ain", "a/b; c=\"d\"", "\u{e4}/x"] {
            assert_eq!(mime(bad), "application/octet-stream", "{bad:?}");
        }
        assert_eq!(mime("image/svg+xml"), "image/svg+xml");
    }

    #[test]
    fn the_boundary_is_new_each_time_and_not_in_the_content() {
        let fields = [("chat_id", "1".to_owned())];
        let (a, b) = (boundary(&fields, b"x").expect("a"), boundary(&fields, b"x").expect("b"));
        assert!(a != b && a.len() == 32);
    }
}
