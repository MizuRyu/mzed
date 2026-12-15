//! Table-of-contents extraction and heading slug generation.
//!
//! `slugify` turns heading text into a URL anchor and `unique_anchor` keeps it
//! unique within a document. `render` applies both as it emits each
//! `<h2 id="…">` and records the [`TocEntry`] in the same step.

use pulldown_cmark::HeadingLevel;
use std::collections::HashMap;

/// A single heading in the table of contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
    /// Heading level, 1..=6.
    pub level: u8,
    /// Visible heading text (inline markup stripped to plain text).
    pub text: String,
    /// Unique anchor matching the `id` attribute emitted by `render`.
    pub anchor: String,
}

/// Lowercase, keep ASCII alphanumerics and a few word chars, turn everything
/// else into `-`, collapse runs of `-`, and trim leading/trailing `-`.
pub fn slugify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_dash = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for low in ch.to_lowercase() {
                out.push(low);
            }
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Disambiguate repeated slugs the way GitHub does: `slug`, `slug-1`, `slug-2`…
/// skipping any of those an earlier heading already took (a heading literally
/// titled `slug-1`). `counts` holds every anchor handed out, mapped to the last
/// suffix tried for it as a base.
pub fn unique_anchor(base: &str, counts: &mut HashMap<String, usize>) -> String {
    let base = if base.is_empty() { "section" } else { base };
    let mut anchor = base.to_string();
    while counts.contains_key(&anchor) {
        let n = counts.entry(base.to_string()).or_insert(0);
        *n += 1;
        anchor = format!("{base}-{n}");
    }
    counts.insert(anchor.clone(), 0);
    anchor
}

pub(super) fn level_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// The table of contents [`render_document`](super::render::render_document)
/// builds for `input`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn toc(input: &str) -> Vec<TocEntry> {
    super::render::render_document(input, false, super::render::LineBreaks::default()).1
}

#[cfg(test)]
#[allow(non_snake_case)] // Japanese test names may embed ASCII.
mod tests {
    use super::*;
    use indoc::indoc;

    #[test]
    fn slugifyは小文字化し非英数をハイフンにする() {
        assert_eq!(slugify("Hello World"), "hello-world");
        assert_eq!(slugify("Foo: Bar / Baz"), "foo-bar-baz");
        assert_eq!(slugify("  trim me  "), "trim-me");
    }

    #[test]
    fn slugifyは連続ハイフンを圧縮し前後をトリムする() {
        assert_eq!(slugify("a -- b"), "a-b");
        assert_eq!(slugify("!!!start"), "start");
        assert_eq!(slugify("end!!!"), "end");
    }

    #[test]
    fn slugifyは日本語をそのまま残す() {
        // is_alphanumeric は日本語も真。アンカーとして使えれば十分。
        assert_eq!(slugify("はじめに"), "はじめに");
        assert_eq!(slugify("第1章 概要"), "第1章-概要");
    }

    #[test]
    fn tocは見出しのみを抽出する() {
        let md = indoc! {r#"
            # Title

            本文は無視される。

            ## Section A

            - リストも無視

            ### Sub
        "#};
        let entries = toc(md);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].level, 1);
        assert_eq!(entries[0].text, "Title");
        assert_eq!(entries[0].anchor, "title");
        assert_eq!(entries[1].level, 2);
        assert_eq!(entries[1].anchor, "section-a");
        assert_eq!(entries[2].level, 3);
        assert_eq!(entries[2].text, "Sub");
    }

    #[test]
    fn toc同名見出しはアンカーが衝突しない() {
        let md = indoc! {r#"
            ## 概要

            ## 概要

            ## 概要
        "#};
        let entries = toc(md);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].anchor, "概要");
        assert_eq!(entries[1].anchor, "概要-1");
        assert_eq!(entries[2].anchor, "概要-2");
    }

    #[test]
    fn 採番した名前と同じ見出しがあってもアンカーが衝突しない() {
        for (md, expected) in [
            (
                "## 概要\n\n## 概要\n\n## 概要-1\n",
                ["概要", "概要-1", "概要-1-1"],
            ),
            (
                "## 概要-1\n\n## 概要\n\n## 概要\n",
                ["概要-1", "概要", "概要-2"],
            ),
        ] {
            let (html, entries) = crate::markdown::render_document(md, false, Default::default());
            let anchors: Vec<&str> = entries.iter().map(|e| e.anchor.as_str()).collect();
            let ids: Vec<&str> = html
                .split(" id=\"")
                .skip(1)
                .map(|rest| &rest[..rest.find('"').unwrap()])
                .collect();
            assert_eq!(anchors, expected, "{md:?}");
            assert_eq!(ids, expected, "{md:?}");
        }
    }

    #[test]
    fn tocはインラインコードや装飾を含む見出しを平文化する() {
        let md = "## Use `foo()` **bold**\n";
        let entries = toc(md);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "Use foo() bold");
        assert_eq!(entries[0].anchor, "use-foo-bold");
    }
}
