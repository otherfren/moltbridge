#![no_main]
//! HTML to text: the text grows with the input only, and what was not added stands in it.
use libfuzzer_sys::fuzz_target;
use molt_bridge::html::{plain, MOST};

fuzz_target!(|data: &[u8]| {
    let Ok(html) = std::str::from_utf8(data) else { return };
    let Some(p) = plain(html) else { return assert!(html.len() > MOST) };
    assert!(p.text.len() <= 16 * html.len() + 16);
    let mut text = p.text.chars();
    assert!(p.bare.chars().all(|c| text.any(|t| t == c)));
});
