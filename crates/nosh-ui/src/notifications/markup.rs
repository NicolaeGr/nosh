//! Turns notification bodies into Pango markup.
//!
//! The specification allows a small set of tags, but applications send more
//! HTML than that, and unescaped text. Only known tags pass, and they are
//! always balanced, so the result parses whatever the body holds.

use gtk::glib;
use gtk4 as gtk;

/// The link targets a notification may open. Others, such as `file:`, would
/// let a web page's notification reach local handlers.
const LINK_SCHEMES: [&str; 3] = ["https://", "http://", "mailto:"];

pub(crate) fn set_body_markup(label: &gtk::Label, body: &str) {
    let markup = to_pango(body);
    if gtk::pango::parse_markup(&strip_links(&markup), '\0').is_ok() {
        label.set_markup(&markup);
    } else {
        label.set_text(body);
    }
}

/// Pango itself does not know `<a>`; only `GtkLabel` does. This removes the
/// links for the check above.
fn strip_links(markup: &str) -> String {
    let mut out = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(start) = rest.find("<a ") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out.replace("</a>", "")
}

struct Tag<'a> {
    name: String,
    closing: bool,
    attributes: &'a str,
    /// The bytes the tag takes, with both angle brackets.
    len: usize,
}

/// Converts a body to markup with balanced, known tags and escaped text.
fn to_pango(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut open: Vec<&'static str> = Vec::new();
    let mut rest = body;

    while let Some(index) = rest.find(['<', '&']) {
        out.push_str(&escape(&rest[..index]));
        rest = &rest[index..];

        if rest.starts_with('&') {
            let len = entity_len(rest);
            match &rest[..len] {
                "&" => out.push_str("&amp;"),
                "&nbsp;" => out.push(' '),
                entity => out.push_str(entity),
            }
            rest = &rest[len..];
            continue;
        }

        let Some(tag) = parse_tag(rest) else {
            out.push_str("&lt;");
            rest = &rest[1..];
            continue;
        };
        rest = &rest[tag.len..];
        apply_tag(&tag, &mut open, &mut out);
    }
    out.push_str(&escape(rest));
    while let Some(name) = open.pop() {
        close_tag(name, &mut out);
    }
    out
}

fn apply_tag(tag: &Tag, open: &mut Vec<&'static str>, out: &mut String) {
    let name = match tag.name.as_str() {
        "b" | "strong" => "b",
        "i" | "em" => "i",
        "u" => "u",
        "s" | "del" | "strike" => "s",
        "tt" | "code" | "pre" => "tt",
        "a" => "a",
        "br" => {
            out.push('\n');
            return;
        }
        "p" | "div" => {
            if tag.closing && !out.ends_with('\n') {
                out.push('\n');
            }
            return;
        }
        "img" => {
            if let Some(text) = attribute(tag.attributes, "alt") {
                out.push_str(&escape_text(text));
            }
            return;
        }
        // An unknown tag goes, and its text stays.
        _ => return,
    };

    if tag.closing {
        // Closes what was opened inside it too, so tags never overlap.
        if let Some(position) = open.iter().rposition(|item| *item == name) {
            for name in open.drain(position..).rev() {
                close_tag(name, out);
            }
        }
        return;
    }
    if name == "a" {
        let target = attribute(tag.attributes, "href").filter(|target| is_safe_link(target));
        let Some(target) = target.filter(|_| !open.contains(&"a")) else {
            return;
        };
        out.push_str("<a href=\"");
        out.push_str(&escape_text(target));
        out.push_str("\">");
    } else {
        out.push('<');
        out.push_str(name);
        out.push('>');
    }
    open.push(name);
}

fn close_tag(name: &str, out: &mut String) {
    out.push_str("</");
    out.push_str(name);
    out.push('>');
}

fn is_safe_link(target: &str) -> bool {
    let lower = target.trim_start().to_ascii_lowercase();
    LINK_SCHEMES.iter().any(|scheme| lower.starts_with(scheme))
}

/// Reads the tag at the start of `input`, which begins with `<`. `None` means
/// the bracket is plain text.
fn parse_tag(input: &str) -> Option<Tag<'_>> {
    let end = tag_end(input)?;
    let inner = &input[1..end];
    let (closing, inner) = match inner.strip_prefix('/') {
        Some(inner) => (true, inner),
        None => (false, inner),
    };
    let inner = inner.strip_suffix('/').unwrap_or(inner);
    let split = inner.find(char::is_whitespace).unwrap_or(inner.len());
    let (name, attributes) = inner.split_at(split);
    let valid = name.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');
    valid.then(|| Tag {
        name: name.to_ascii_lowercase(),
        closing,
        attributes,
        len: end + 1,
    })
}

/// The position of the `>` that ends the tag, outside of quotes.
fn tag_end(input: &str) -> Option<usize> {
    let mut quote = None;
    for (index, ch) in input.char_indices().skip(1) {
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            (None, '>') => return Some(index),
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

/// The value of a quoted attribute.
fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attributes;
    loop {
        let (key, value) = rest.split_once('=')?;
        let value = value.trim_start();
        let quote = value.chars().next().filter(|ch| matches!(ch, '"' | '\''))?;
        let value = &value[1..];
        let end = value.find(quote)?;
        if key.trim().eq_ignore_ascii_case(name) {
            return Some(&value[..end]);
        }
        rest = &value[end + 1..];
    }
}

/// The length of the entity at the start of `input`, or 1 for a bare `&`.
fn entity_len(input: &str) -> usize {
    const NAMED: [&str; 6] = ["&amp;", "&lt;", "&gt;", "&quot;", "&apos;", "&nbsp;"];
    if let Some(entity) = NAMED.iter().find(|entity| input.starts_with(**entity)) {
        return entity.len();
    }
    let Some(digits) = input.strip_prefix("&#") else {
        return 1;
    };
    let Some(end) = digits.find(';') else {
        return 1;
    };
    let code = match digits[..end].strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => digits[..end].parse().ok(),
    };
    let printable = code
        .and_then(char::from_u32)
        .is_some_and(|ch| !ch.is_control() || ch == '\n' || ch == '\t');
    if printable {
        end + 3
    } else {
        1
    }
}

fn escape(text: &str) -> String {
    glib::markup_escape_text(text).to_string()
}

/// Escapes a value that may already hold entities.
fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&escape(&rest[..index]));
        rest = &rest[index..];
        let len = entity_len(rest);
        out.push_str(match &rest[..len] {
            "&" => "&amp;",
            "&nbsp;" => " ",
            entity => entity,
        });
        rest = &rest[len..];
    }
    out.push_str(&escape(rest));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_breaks_and_paragraphs_become_newlines() {
        assert_eq!(to_pango("one<br>two<BR/>three"), "one\ntwo\nthree");
        assert_eq!(to_pango("<p>one</p><p>two</p>"), "one\ntwo\n");
    }

    #[test]
    fn html_names_map_to_pango_ones() {
        assert_eq!(
            to_pango("<strong>bold</strong> <em>italic</em> <code>x</code>"),
            "<b>bold</b> <i>italic</i> <tt>x</tt>"
        );
    }

    #[test]
    fn bare_characters_are_escaped_and_entities_survive() {
        assert_eq!(to_pango("Tom & Jerry"), "Tom &amp; Jerry");
        assert_eq!(to_pango("a &amp; b &#38; c"), "a &amp; b &#38; c");
        assert_eq!(
            to_pango("&#0; &#x; &#99999999;"),
            "&amp;#0; &amp;#x; &amp;#99999999;"
        );
        assert_eq!(to_pango("5 < 6 > 4"), "5 &lt; 6 &gt; 4");
        assert_eq!(to_pango("<me@x.test>"), "&lt;me@x.test&gt;");
    }

    #[test]
    fn only_web_and_mail_links_pass() {
        assert_eq!(
            to_pango("<a href=\"https://x.test/?a=1&b=2\">link</a>"),
            "<a href=\"https://x.test/?a=1&amp;b=2\">link</a>"
        );
        assert_eq!(to_pango("<a href=\"file:///etc/passwd\">x</a>"), "x");
        assert_eq!(
            to_pango("<a class='y' href='mailto:a@b'>x</a>"),
            "<a href=\"mailto:a@b\">x</a>"
        );
    }

    #[test]
    fn unknown_tags_go_and_images_show_their_text() {
        assert_eq!(to_pango("<tg-spoiler>hidden</tg-spoiler>"), "hidden");
        assert_eq!(to_pango("<span size=\"9999999\">big</span>"), "big");
        assert_eq!(to_pango("<img src=\"a\" alt=\"a cat\"/>"), "a cat");
    }

    #[test]
    fn tags_are_balanced() {
        assert_eq!(to_pango("<b>open"), "<b>open</b>");
        assert_eq!(to_pango("<b><i>x</b>y</i>"), "<b><i>x</i></b>y");
        assert_eq!(to_pango("stray</b>"), "stray");
    }

    #[test]
    fn the_result_always_parses() {
        for body in [
            "<b>a<a href=\"https://x.test/?q=<>&\">b</b></a>",
            "<a href='https://x.test/\"'>q</a>",
            "&&lt;<<b>>",
            "<",
            "é<b>ü</b>&",
        ] {
            let markup = to_pango(body);
            assert!(
                gtk::pango::parse_markup(&strip_links(&markup), '\0').is_ok(),
                "{body} became {markup}"
            );
        }
    }
}
