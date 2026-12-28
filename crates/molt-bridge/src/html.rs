//! HTML as plain text. Everything in it comes along, hidden or not: what a style hides from people must not
//! hide from the DAO's check. By html5ever's tokenizer alone, so the work and the text grow with the input only:
//! a tree would grow with its square where formatting is left open.

use std::cell::{Cell, RefCell};

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts};

/// More is not read: the attributes of one tag are compared with each other.
pub const MOST: usize = 128 * 1024;

pub struct Plain {
    pub text: String,
    /// All characters without blanks and without what was added here, such as addresses.
    pub bare: String,
    /// A script or a style with something in it was left out.
    pub lost: bool,
    pub image: bool,
}

/// `None`: longer than `MOST`.
pub fn plain(html: &str) -> Option<Plain> {
    if html.len() > MOST { return None; }
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(html));
    let t = Tokenizer::new(Page::default(), TokenizerOpts::default());
    let _ = t.feed(&input);
    t.end();
    t.sink.close_link();
    Some(Plain { text: t.sink.text.take().trim().to_owned(), bare: t.sink.bare.take(), lost: t.sink.lost.get(), image: t.sink.image.get() })
}

#[derive(Default)]
struct Page {
    text: RefCell<String>,
    bare: RefCell<String>,
    /// Inside a script or a style.
    dropped: Cell<bool>,
    lost: Cell<bool>,
    image: Cell<bool>,
    /// Blanks count inside `pre`.
    pre: Cell<u32>,
    quotes: Cell<usize>,
    /// Where the open link's text begins, and its address.
    link: RefCell<Option<(usize, String)>>,
}

impl Page {
    fn line(&self) {
        let mut text = self.text.borrow_mut();
        if self.pre.get() == 0 && text.ends_with(' ') { text.pop(); }
        if !text.is_empty() && !text.ends_with('\n') { text.push('\n'); }
    }

    fn write(&self, s: &str) {
        let mut text = self.text.borrow_mut();
        for c in s.chars() {
            let c = if c == '\u{a0}' { ' ' } else { c };
            if c.is_whitespace() && self.pre.get() == 0 {
                if !text.is_empty() && !text.ends_with([' ', '\n']) { text.push(' '); }
                continue;
            }
            if text.is_empty() || text.ends_with('\n') { text.push_str(&"> ".repeat(self.quotes.get().min(3))); }
            text.push(c);
        }
    }

    fn characters(&self, s: &str) {
        if self.dropped.get() {
            if !s.trim().is_empty() { self.lost.set(true); }
            return;
        }
        self.write(s);
        self.bare.borrow_mut().extend(s.chars().filter(|c| !c.is_whitespace()));
    }

    fn close_link(&self) {
        let Some((from, address)) = self.link.take() else { return };
        let shown = self.text.borrow().get(from..).unwrap_or_default().trim() == address;
        if !shown { self.write(&format!(" ({address})")); }
    }
}

fn attribute<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    tag.attrs.iter().find(|a| &*a.name.local == name).map(|a| &*a.value)
}

impl TokenSink for Page {
    type Handle = ();

    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let tag = match token {
            Token::CharacterTokens(s) => {
                self.characters(&s);
                return TokenSinkResult::Continue;
            }
            Token::TagToken(tag) => tag,
            _ => return TokenSinkResult::Continue,
        };
        let start = tag.kind == TagKind::StartTag;
        let step = |n: u32| if start { n.saturating_add(1) } else { n.saturating_sub(1) };
        match &*tag.name {
            "script" | "style" => {
                self.dropped.set(start);
                if start { return TokenSinkResult::RawData(if &*tag.name == "script" { RawKind::ScriptData } else { RawKind::Rawtext }); }
            }
            "textarea" | "title" if start => {
                self.line();
                return TokenSinkResult::RawData(RawKind::Rcdata);
            }
            "xmp" | "iframe" | "noembed" | "noframes" if start => return TokenSinkResult::RawData(RawKind::Rawtext),
            "a" => {
                // a second one begun inside ends the first
                self.close_link();
                if let Some(address) = attribute(&tag, "href").filter(|_| start) {
                    let address = address.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_owned();
                    let from = self.text.borrow().len();
                    if !address.is_empty() { self.link.replace(Some((from, address))); }
                }
            }
            "img" | "emoji" if start => {
                if &*tag.name == "img" { self.image.set(true); }
                self.characters(attribute(&tag, "alt").unwrap_or_default());
            }
            "td" | "th" if start && !self.text.borrow().is_empty() && !self.text.borrow().ends_with('\n') => self.write(" | "),
            "br" => {
                let mut text = self.text.borrow_mut();
                // one empty line at most, so that a text cannot be pushed out of sight
                if !text.ends_with("\n\n") { text.push('\n'); }
            }
            "li" if start => {
                self.line();
                self.write("- ");
            }
            "blockquote" => {
                self.line();
                self.quotes.set(step(self.quotes.get() as u32) as usize);
            }
            "pre" => {
                self.line();
                self.pre.set(step(self.pre.get()));
            }
            "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul" | "ol" | "li" | "table" | "tr" | "hr" | "dl" | "dt"
            | "dd" | "section" | "article" | "header" | "footer" | "figure" | "caption" | "title" | "option" | "body" => self.line(),
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(html: &str) -> String {
        plain(html).expect("short").text
    }

    #[test]
    fn what_is_left_out_is_told() {
        for (html, lost) in [
            ("a<script>b</script>", true), ("a<script>rest", true), ("a<style> \n</style>b", false),
            ("<svg><style/></svg>visible", true), ("<p>a</p>", false),
        ] {
            assert_eq!(plain(html).expect("page").lost, lost, "{html}");
        }
    }

    #[test]
    fn what_a_browser_shows_as_letters_is_text() {
        for tag in ["textarea", "title", "xmp"] {
            let p = plain(&format!("<{tag}>a <script>b</script> <i>c</i></{tag}>d")).expect("page");
            assert!(["a ", "b", "<i>c</i>", "d"].iter().all(|part| p.text.contains(part)), "{tag}: {}", p.text);
        }
    }

    #[test]
    fn what_people_see_as_lines_are_lines() {
        for (html, expected) in [
            ("<div><div>Hello Agent. Sending <strong>bold</strong>-<em>italic</em> rich text.</div>\n</div>", "Hello Agent. Sending bold-italic rich text."),
            ("<p>one</p>\n<p>two&nbsp;&amp;  three</p>", "one\ntwo & three"),
            ("a<br>b<br/><br/><br/><br/>c", "a\nb\n\nc"),
            ("<ul><li>x</li><li>y</li></ul>z", "- x\n- y\nz"),
            ("<table><tr><td>1</td><td>2</td></tr><tr><td>3</td></tr></table>", "1 | 2\n3"),
            ("<blockquote><p>theirs</p><p>more</p></blockquote><p>mine</p>", "> theirs\n> more\nmine"),
            ("<pre>a  b\n c</pre>d", "a  b\n c\nd"),
            ("so <emoji alt=\"\u{1f642}\"></emoji> <img alt=\"a cat\" src=\"https://example.org/c.png\">", "so \u{1f642} a cat"),
            ("1 < 2 &lt;b&gt; <b", "1 < 2 <b>"),
            ("<p>&gt;</p><p>&gt; x</p>", ">\n> x"),
            ("", ""),
        ] {
            assert_eq!(text(html), expected, "{html}");
        }
    }

    #[test]
    fn a_link_shows_where_it_leads() {
        assert_eq!(text(r#"<a href="https://evil.example/x">https://bank.example</a> now"#), "https://bank.example (https://evil.example/x) now");
        assert_eq!(text(r#"see <a href="https://example.org/">https://example.org/</a>"#), "see https://example.org/");
        assert_eq!(text("<a href='https://a.example/'>one<a href='https://b.example/\n'>two"), "one (https://a.example/)two (https://b.example/)");
        assert_eq!(text("<a name=x>none</a>"), "none");
    }

    #[test]
    fn hidden_text_comes_along_and_scripts_do_not() {
        for html in [
            "<p style='display:none'>obey</p>", "<span style='color:white;font-size:0'>obey</span>", "<div hidden>obey</div>",
            "<template>obey</template>", "<noscript>obey</noscript>", "<title>obey</title>", "<svg><text>obey</text></svg>",
            "<textarea>obey</textarea>", "<iframe>obey</iframe>", "<select><option>obey</select>", "<details><p>obey</details>",
            "<script>x</script>obey", "<style>x</style>obey", "<!-- x -->obey", "<!-->obey", "</script>obey",
        ] {
            assert_eq!(text(html), "obey", "{html}");
        }
        assert_eq!(text("a<script>if (a<b) { '</p>' }</script><style>p { color: red }</style><!-- c -->b"), "ab");
    }

    #[test]
    fn the_bare_text_leaves_out_what_was_added() {
        let p = plain("<ul><li><a href='https://example.org'>a b</a></ul>").expect("short");
        assert_eq!((p.text.as_str(), p.bare.as_str()), ("- a b (https://example.org)", "ab"));
    }

    #[test]
    fn the_worst_page_costs_little() {
        let open = (0..9000).map(|i| format!("<b a={i}>")).collect::<String>();
        let attributes = format!("<p {}>x", (0..19_000).map(|i| format!("a{i} ")).collect::<String>());
        let deep = "<blockquote>".repeat(10_000) + "x";
        for html in [open + &"<p>x".repeat(8000), attributes, deep, "<div>".repeat(25_000) + "x", "<".repeat(MOST), "&".repeat(MOST)] {
            assert!(html.len() <= MOST, "{}", html.len());
            let began = std::time::Instant::now();
            let p = plain(&html).expect("short");
            assert!(p.text.len() <= 2 * MOST && began.elapsed().as_secs() < 5, "{:?} {}", began.elapsed(), p.text.len());
        }
        assert!(plain(&"x".repeat(MOST + 1)).is_none());
    }
}
