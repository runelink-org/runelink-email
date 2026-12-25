//! Turns HTML into text. This reads the tags one after the other instead of
//! building a page from them, since a crafted email could make that take very
//! long, or more memory than there is.

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use html5ever::{
    Attribute,
    tendril::StrTendril,
    tokenizer::{
        BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult,
        Tokenizer, states::RawKind,
    },
};

/// How long to read an email's HTML before leaving out the rest, which only
/// crafted ones take.
const MAX_TIME: Duration = Duration::from_secs(2);
/// How much to read before looking at the time.
const CHUNK_BYTES: usize = 4 * 1024;
const MAX_QUOTE_DEPTH: usize = 5;

pub fn to_text(html: &str) -> String {
    let start = Instant::now();
    let tokenizer =
        Tokenizer::new(Sink(RefCell::default()), Default::default());
    let mut rest = html;
    while !rest.is_empty() && start.elapsed() < MAX_TIME {
        let (chunk, after) =
            rest.split_at(rest.ceil_char_boundary(CHUNK_BYTES));
        rest = after;
        let input = BufferQueue::default();
        input.push_back(StrTendril::from(chunk));
        // It only stops early for scripts, which the sink doesn't run
        let _ = tokenizer.feed(&input);
    }
    tokenizer.end();
    tokenizer.sink.0.into_inner().text
}

struct Sink(RefCell<Writer>);

#[derive(Default)]
struct Writer {
    text: String,
    /// Line breaks and a space to write before the next text.
    breaks: u8,
    space: bool,
    /// Whether the next text starts a list item.
    bullet: bool,
    quote_depth: usize,
    /// How many elements keep spaces and line breaks as they are.
    pre_depth: usize,
    /// Whether the text belongs to an element that isn't shown.
    is_hidden: bool,
    /// The target of the open link, and where its text starts.
    link: Option<(String, usize)>,
}

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut writer = self.0.borrow_mut();
        match token {
            Token::CharacterTokens(text) if !writer.is_hidden => {
                writer.write(&text);
            }
            Token::TagToken(tag) if tag.kind == TagKind::EndTag => {
                writer.is_hidden = false;
                writer.end(&tag.name);
            }
            Token::TagToken(tag) => {
                let raw = match &*tag.name {
                    "script" => RawKind::ScriptData,
                    "style" | "iframe" | "noembed" | "noframes" | "xmp" => {
                        RawKind::Rawtext
                    }
                    "title" | "textarea" => RawKind::Rcdata,
                    _ => {
                        writer.start(&tag);
                        return TokenSinkResult::Continue;
                    }
                };
                writer.is_hidden = true;
                return TokenSinkResult::RawData(raw);
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

impl Writer {
    fn start(&mut self, tag: &Tag) {
        self.break_around(&tag.name);
        match &*tag.name {
            "br" => self.breaks = (self.breaks + 1).min(2),
            "li" => self.bullet = true,
            "pre" => self.pre_depth += 1,
            "blockquote" => self.quote_depth += 1,
            "a" => {
                self.end_link();
                self.link = attribute(tag, "href")
                    .and_then(link_target)
                    .map(|target| (target, self.text.len()));
            }
            "img" => {
                if let Some(description) = attribute(tag, "alt") {
                    self.write(description);
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        self.break_around(name);
        match name {
            "td" | "th" => self.space = true,
            "li" => self.bullet = false,
            "pre" => self.pre_depth = self.pre_depth.saturating_sub(1),
            "blockquote" => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            "a" => self.end_link(),
            _ => {}
        }
    }

    /// Start a new line, or a paragraph, before and after some elements.
    fn break_around(&mut self, name: &str) {
        let breaks = match name {
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote"
            | "pre" | "hr" => 2,
            "address" | "article" | "aside" | "body" | "center" | "dd"
            | "div" | "dl" | "dt" | "figcaption" | "figure" | "footer"
            | "form" | "header" | "li" | "main" | "nav" | "ol" | "section"
            | "table" | "tr" | "ul" => 1,
            _ => return,
        };
        self.breaks = self.breaks.max(breaks);
    }

    fn write(&mut self, text: &str) {
        for c in text.chars() {
            if !c.is_whitespace() {
                self.write_breaks();
                self.text.push(c);
            } else if self.pre_depth == 0 {
                self.space = true;
            } else if c == '\n' {
                self.breaks = (self.breaks + 1).min(2);
            } else {
                self.write_breaks();
                self.text.push(c);
            }
        }
    }

    fn write_breaks(&mut self) {
        let breaks = std::mem::take(&mut self.breaks);
        let space = std::mem::take(&mut self.space);
        if breaks > 0 || self.text.is_empty() {
            if !self.text.is_empty() {
                self.text.extend((0..breaks).map(|_| '\n'));
            }
            for _ in 0..self.quote_depth.min(MAX_QUOTE_DEPTH) {
                self.text.push_str("> ");
            }
        } else if space {
            self.text.push(' ');
        }
        if std::mem::take(&mut self.bullet) {
            self.text.push_str("- ");
        }
    }

    /// Write where a link leads, unless its text says so.
    fn end_link(&mut self) {
        let Some((target, start)) = self.link.take() else {
            return;
        };
        let text = self.text[start..].trim();
        if !text.is_empty() && without_scheme(text) != without_scheme(&target) {
            self.text.push_str(&format!(" ({target})"));
        }
    }
}

fn attribute<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    let is_named = |attribute: &&Attribute| &*attribute.name.local == name;
    tag.attrs
        .iter()
        .find(is_named)
        .map(|attribute| &*attribute.value)
}

/// Where a link leads, if that is a website or an address.
fn link_target(href: &str) -> Option<String> {
    let target = href.split_whitespace().collect::<String>();
    let (scheme, _) = target.split_once(':')?;
    ["http", "https", "mailto"]
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
        .then_some(target)
}

fn without_scheme(link: &str) -> &str {
    ["https://", "http://", "mailto:"]
        .iter()
        .find_map(|scheme| link.strip_prefix(scheme))
        .unwrap_or(link)
        .trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_text() {
        for (html, text) in [
            ("a \n b<br>c<br><br><br>d", "a b\nc\n\nd"),
            ("<div>a</div><div><br></div><div>b</div>", "a\n\nb"),
            (
                "<p>a<b>b</b> <i>c</i></p>\n<p>d &amp; &lt;e&gt;</p>",
                "ab c\n\nd & <e>",
            ),
            (
                "x<ul><li>a<li><p>b</p></li><li></li></ul>c",
                "x\n- a\n\n- b\n\nc",
            ),
            (
                "<table><tr><td>Total</td><td>$1</td></tr><tr><td>x",
                "Total $1\nx",
            ),
            ("<pre>a  b\n  c\n</pre>d", "a  b\n  c\n\nd"),
            (
                "Hi<blockquote>a<blockquote>b</blockquote></blockquote>c",
                "Hi\n\n> a\n\n> > b\n\nc",
            ),
            (
                "<title>t</title><style>p{}</style><script>'<p>'</script>a<!-- b -->",
                "a",
            ),
            ("a<style>never closed <p>b", "a"),
        ] {
            assert_eq!(to_text(html), text, "{html}");
        }
    }

    #[test]
    fn links_show_where_they_lead() {
        for (html, text) in [
            (
                "<a href='https://a.b/c?d=1&amp;e=2'>here</a>.",
                "here (https://a.b/c?d=1&e=2).",
            ),
            (
                "<a href='https://a.b/'>a.b</a> <a href='mailto:x@y.z'>x@y.z</a>",
                "a.b x@y.z",
            ),
            (
                "<a href='https://evil.example'>https://bank.example</a>",
                "https://bank.example (https://evil.example)",
            ),
            ("<a href='#top'>a</a><a href='javascript:x'>b</a>", "ab"),
            (
                "<a href='https://a.b'><div><img alt='Open it'></div></a>c",
                "Open it (https://a.b)\nc",
            ),
            ("<a href='https://a.b'><img src='x'></a>c", "c"),
        ] {
            assert_eq!(to_text(html), text, "{html}");
        }
    }

    #[test]
    fn crafted_html_takes_little_time() {
        let attributes = (0..).map(|n| format!(" a{n}")).take(100_000);
        for html in [
            "<div><blockquote>".repeat(50_000),
            "<b><p>".repeat(100_000),
            "<a href=https://a.b>x".repeat(50_000),
            "<table><tr><td>".repeat(50_000),
            format!("<a{}>", attributes.collect::<String>()),
            "&".repeat(1_000_000),
            "<!--".repeat(250_000),
        ] {
            let start = std::time::Instant::now();
            to_text(&html);
            let elapsed = start.elapsed();
            assert!(elapsed < MAX_TIME * 2, "{elapsed:?} {}", &html[..20]);
        }
    }
}
