//! Long answers in parts that Telegram takes.

use unicode_segmentation::UnicodeSegmentation;

/// UTF-16 units of one message. Never fewer than its characters.
pub const PART_MAX: usize = 4096;

/// Cuts at the last paragraph break that fits, else at the last line break, else at the
/// last white space, else between two graphemes, and inside one only if it is longer than
/// a part. The whole run of white space at a cut belongs to no part; apart from that the
/// parts joined are the text. What shows nothing gives no part.
pub fn split(text: &str) -> Vec<&str> {
    #[cfg(test)]
    let limit = LIMIT.get();
    #[cfg(not(test))]
    let limit = PART_MAX;
    split_to(text, limit)
}

/// The same with parts of `limit` units.
pub fn split_to(text: &str, limit: usize) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.trim_start().is_empty() {
        let fits = prefix(rest, limit);
        let (part, next) = if fits == rest.len() { (rest, "") } else { cut(rest, fits) };
        if !blank(part) {
            parts.push(part);
        }
        rest = next;
    }
    parts
}

#[cfg(test)]
thread_local!(pub(crate) static LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(PART_MAX) });

/// Bytes of the longest prefix of whole characters that is no longer than a part.
fn prefix(text: &str, limit: usize) -> usize {
    let mut units = 0;
    let over = text.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > limit
    });
    over.map_or(text.len(), |(at, _)| at)
}

fn cut(text: &str, fits: usize) -> (&str, &str) {
    let first = text.len() - text.trim_start().len();
    if first >= fits {
        return ("", &text[first..]);
    }
    let mut best: Option<(usize, usize, usize)> = None;
    let mut from = first;
    while let Some(start) = text[from..].find(char::is_whitespace).map(|i| from + i).filter(|s| *s <= fits) {
        let end = text.len() - text[start..].trim_start().len();
        let breaks = text[start..end].matches('\n').count().min(2);
        if best.is_none_or(|(b, ..)| breaks >= b) {
            best = Some((breaks, start, end));
        }
        from = end;
    }
    if let Some((_, start, end)) = best {
        return (&text[..start], &text[end..]);
    }
    let bounds = text.grapheme_indices(true).map(|(at, _)| at);
    let last = bounds.take_while(|at| *at <= fits).filter(|at| *at > first).last();
    match last {
        Some(at) => text.split_at(at),
        None if first > 0 => ("", &text[first..]),
        None => text.split_at(fits),
    }
}

/// Shows nothing: Telegram refuses such a message.
pub(crate) fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || c.is_control() || is_invisible(c))
}

/// Unicode's Default_Ignorable_Code_Point, and the empty Braille pattern.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
        | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}' | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(s: &str) -> usize {
        s.encode_utf16().count()
    }

    /// The parts, and that they keep the rule.
    fn parts(text: &str) -> Vec<&str> {
        let parts = split(text);
        let mut at = 0;
        for (i, p) in parts.iter().enumerate() {
            assert!((1..=PART_MAX).contains(&units(p)) && !blank(p), "part {i} of {} units", units(p));
            let start = p.as_ptr() as usize - text.as_ptr() as usize;
            assert!(blank(&text[at..start]), "lost before part {i}: {:?}", &text[at..start]);
            at = start + p.len();
        }
        assert!(blank(&text[at..]), "lost at the end");
        parts
    }

    fn lens(text: &str) -> Vec<usize> {
        parts(text).into_iter().map(units).collect()
    }

    #[test]
    fn what_fits_is_one_part_unchanged() {
        for text in ["a", " a \n", "\n\nfive\n\ncartons  \n"] {
            assert_eq!(parts(text), [text]);
        }
        assert_eq!(lens(&"x".repeat(4095)), [4095]);
        assert_eq!(lens(&"x".repeat(4096)), [4096]);
        assert_eq!(lens(&"x".repeat(4097)), [4096, 1]);
        let spaced = format!("{}  ", "x".repeat(4094));
        assert_eq!(parts(&spaced), [spaced.as_str()]);
    }

    #[test]
    fn units_count_not_characters_and_no_pair_is_torn() {
        assert_eq!(lens(&"\u{1f680}".repeat(2048)), [4096]);
        assert_eq!(lens(&"\u{1f680}".repeat(2049)), [4096, 2]);
        assert_eq!(lens(&format!("x{}", "\u{1f680}".repeat(2048))), [4095, 2]);
        assert_eq!(lens(&"\u{20ac}".repeat(4097)), [4096, 1], "three bytes, one unit");
    }

    #[test]
    fn nothing_but_white_space_is_no_part() {
        for text in ["", " ", "\n\t \u{a0}\u{3000}\r\n", &" ".repeat(9000)] {
            assert_eq!(split(text), Vec::<&str>::new());
        }
    }

    #[test]
    fn a_paragraph_goes_before_a_line_and_a_line_before_a_word() {
        let (a, b) = ("a".repeat(3000), "b".repeat(500));
        let tail = "c".repeat(2000);
        assert_eq!(parts(&format!("{a}\n\n{b}\n{b} {tail}"))[0], a);
        assert_eq!(parts(&format!("{a}\n{b} {tail}"))[0], a);
        assert_eq!(parts(&format!("{a} {b} {tail}"))[0], format!("{a} {b}"));
        // the last one that fits, and a blank line may hold blanks
        assert_eq!(parts(&format!("{b}\n\n{a}\r\n \t\r\n{tail}")), [format!("{b}\n\n{a}"), tail]);
    }

    #[test]
    fn the_white_space_at_a_cut_belongs_to_no_part() {
        let (a, b) = ("a".repeat(4096), "b".repeat(10));
        assert_eq!(parts(&format!("{a} \n\n  {b}")), [&a, &b]);
        assert_eq!(parts(&format!("{a}{}{b}", " ".repeat(9000))), [&a, &b], "longer than a part");
        assert_eq!(parts(&format!("{a}{}", " ".repeat(9000))), [&a], "nothing after it");
        assert_eq!(parts(&format!("{}{b}", " ".repeat(9000))), [&b], "nothing before it");
        // the indent of the first line is no cut
        let indented = format!("  {}\n\n  {b}", "a".repeat(4094));
        assert_eq!(parts(&indented)[0].len(), 4096);
        assert_eq!(parts(&indented)[1], b);
    }

    #[test]
    fn a_long_word_is_cut_between_graphemes() {
        let word = "x".repeat(10_000);
        assert_eq!(lens(&word), [4096, 4096, 1808]);
        assert_eq!(lens(&format!("see {word}")), [3, 4096, 4096, 1808]);
        // eight units each, eleven with a skin tone and more; 4096 is no multiple of either
        let family = "\u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let painter = "\u{1f9d1}\u{1f3fd}\u{200d}\u{1f3a8}\u{fe0f}";
        for cluster in [family, painter, "\u{1f1e9}\u{1f1ea}", "e\u{301}\u{323}"] {
            let text = format!("x{}", cluster.repeat(5000));
            let all = parts(&text);
            assert!(all.len() > 3);
            assert!(all[1..].iter().all(|p| p.starts_with(cluster)), "{cluster:?}");
        }
    }

    #[test]
    fn a_grapheme_after_a_long_indent_is_not_torn() {
        for cluster in ["e\u{301}", "\u{1f680}", "\u{1f469}\u{200d}\u{1f467}"] {
            for indent in 4080..=4096 {
                let text = format!("{}{cluster}", " ".repeat(indent));
                assert!(parts(&text)[0].ends_with(cluster), "{indent} before {cluster:?}");
                assert_eq!(parts(&text).len(), 1);
            }
        }
    }

    #[test]
    fn nothing_visible_is_no_part() {
        for text in ["\u{200b}", "\u{feff} \u{2060}\n", "\u{2800}\u{3164}", "\u{ad}\u{e0001}", "\u{1}"] {
            assert_eq!(split(text), Vec::<&str>::new(), "{text:?}");
        }
        assert_eq!(split(&"\u{200b}".repeat(9000)), Vec::<&str>::new());
        let (a, gap) = ("a".repeat(4096), "\u{200b}".repeat(4096));
        assert_eq!(parts(&format!("{a}\n\n{gap}\n\nb")), [&a, "b"]);
        // beside something visible it stays
        for text in ["\u{200b}a", "\u{1f468}\u{200d}\u{1f4bb}", "\u{301}"] {
            assert_eq!(parts(text), [text]);
        }
    }

    #[test]
    fn a_grapheme_longer_than_a_part_is_cut_between_characters() {
        let zalgo = format!("a{}", "\u{301}".repeat(5000));
        assert_eq!(lens(&zalgo), [4096, 905]);
        assert_eq!(lens(&format!("{}\u{1f680}{}", "\u{301}".repeat(4095), "\u{301}".repeat(9))), [4095, 11]);
    }

    #[test]
    fn any_mix_keeps_the_rule() {
        let pieces = ["a", " ", "\n", "\n\n", "\u{1f680}", "\u{200d}", "wort", "\u{301}", "\r\n", "\u{a0}", "\u{2028}"];
        let mut seed = 7_u64;
        for round in 0..60 {
            let text: String = (0..6000)
                .map(|_| {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    let pick = (seed >> 33) as usize;
                    // some rounds hold hardly any white space
                    if round % 3 == 0 && !pick.is_multiple_of(50) { "\u{1f469}\u{200d}\u{1f680}" } else { pieces[pick % pieces.len()] }
                })
                .collect();
            parts(&text);
        }
    }
}
