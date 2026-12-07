//! Shared HTML tag scanning for web result cards and documentation pages.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<!--.*?-->|<![^>]*>|<(/?)([a-z][a-z0-9:_-]*)((?:[^<>'"]|"[^"]*"|'[^']*')*)>"#)
        .expect("valid tag pattern")
});
static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([^\s=/"'<>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>]+)))?"#).expect("valid attribute pattern")
});

pub(super) struct Tag<'a> {
    pub name: &'a str,
    pub closing: bool,
    pub start: usize,
    pub end: usize,
    attributes: &'a str,
}

impl<'a> Tag<'a> {
    pub fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    pub fn attribute(&self, name: &str) -> Option<&'a str> {
        ATTRIBUTE.captures_iter(self.attributes).find_map(|capture| {
            (capture.get(1)?.as_str().eq_ignore_ascii_case(name))
                .then(|| capture.get(2).or_else(|| capture.get(3)).or_else(|| capture.get(4)))?
                .map(|value| value.as_str())
        })
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.attribute("class").is_some_and(|value| value.split_ascii_whitespace().any(|entry| entry == class))
    }

    pub fn heading_level(&self) -> Option<u8> {
        match self.name.as_bytes() {
            [b'h' | b'H', level @ b'1'..=b'6'] => Some(level - b'0'),
            _ => None,
        }
    }
}

pub(super) fn tags(html: &str) -> impl Iterator<Item = Tag<'_>> {
    TAG.captures_iter(html).filter_map(|capture| {
        let full = capture.get(0)?;
        Some(Tag {
            name: capture.get(2)?.as_str(),
            closing: !capture.get(1)?.is_empty(),
            start: full.start(),
            end: full.end(),
            attributes: capture.get(3)?.as_str(),
        })
    })
}

pub(super) fn element_body(html: &str, tag: &Tag<'_>) -> Option<Range<usize>> {
    let mut depth = 1;
    for next in tags(&html[tag.end..]).filter(|next| next.is(tag.name)) {
        if next.closing {
            depth -= 1;
            if depth == 0 {
                return Some(tag.end..tag.end + next.start);
            }
        } else if !next.attributes.trim_end().ends_with('/') {
            depth += 1;
        }
    }
    None
}

pub(super) fn strip_tags(html: &str) -> std::borrow::Cow<'_, str> {
    TAG.replace_all(html, "")
}
