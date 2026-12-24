use serde::Deserialize;

/// Objects only: serde would also fill a struct from an array, by position. Its errors can
/// quote the text, so they are not passed on.
pub(crate) fn object<'a, T: Deserialize<'a>>(json: &'a str) -> Option<T> {
    json.trim_start().starts_with('{').then(|| serde_json::from_str(json).ok()).flatten()
}

pub(crate) fn object_bytes<'a, T: Deserialize<'a>>(json: &'a [u8]) -> Option<T> {
    std::str::from_utf8(json).ok().and_then(object)
}
