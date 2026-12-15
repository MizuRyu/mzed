//! CJK-friendly emphasis.
//!
//! CommonMark lets a `*` / `~~` run open or close emphasis depending on
//! whether its neighbours are whitespace or punctuation, which presumes
//! space-separated words. In `**「強調」**は` the closing run follows
//! punctuation and precedes a letter, so it cannot close and the `**` stay
//! literal. pulldown-cmark follows the spec and has no option for this.
//!
//! [`relax_flanking`] applies the "CJK-friendly amendments"
//! (<https://github.com/tats-u/markdown-cjk-friendly>) by putting a
//! [`MARKER`] on both sides of every such run that touches a CJK character.
//! The parser then sees a letter on each side, so the run may both open and
//! close — exactly what the amendments grant — and the usual pairing rules
//! decide the rest. Callers pass the `Text` events through [`strip_marker`].
//!
//! Not covered: `_` (a marker cannot lift its intraword restriction) and the
//! amendments' variation-selector cases.

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;

/// A Unicode noncharacter: neither whitespace nor punctuation to the parser,
/// and not meant to occur in text, so one already in the source is dropped
/// along with the added ones.
const MARKER: char = '\u{FDD0}';

/// Remove the markers [`relax_flanking`] added from the text of an event.
pub(super) fn strip_marker(text: CowStr<'_>) -> CowStr<'_> {
    if text.contains(MARKER) {
        text.replace(MARKER, "").into()
    } else {
        text
    }
}

/// Mark the delimiter runs of `source` that touch a CJK character.
pub(super) fn relax_flanking(source: &str, options: Options) -> Cow<'_, str> {
    if source.is_ascii() || !source.contains(['*', '~']) {
        return Cow::Borrowed(source);
    }

    let bytes = source.as_bytes();
    let mut cuts: Vec<usize> = Vec::new();
    let mut in_code_block = false;
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        // Where the parser saw a delimiter: an unmatched one is a `Text` of
        // its own, a matched pair sits at both ends of its span.
        let delimiters = match event {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code_block = true;
                continue;
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = false;
                continue;
            }
            Event::Text(_) if !in_code_block && range.len() == 1 => [range.start, range.start],
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => {
                [range.start, range.end - 1]
            }
            _ => continue,
        };
        for at in delimiters {
            let delimiter = bytes[at];
            if !matches!(delimiter, b'*' | b'~') {
                continue;
            }
            let same = |b: &&u8| **b == delimiter;
            let start = at - bytes[..at].iter().rev().take_while(same).count();
            let end = at + bytes[at..].iter().take_while(same).count();
            let backslashes = bytes[..start]
                .iter()
                .rev()
                .take_while(|b| **b == b'\\')
                .count();
            let (Some(prev), Some(next)) = (
                source[..start].chars().next_back(),
                source[end..].chars().next(),
            ) else {
                continue;
            };
            if backslashes % 2 == 0
                && !prev.is_whitespace()
                && !next.is_whitespace()
                && (is_cjk(prev) || is_cjk(next))
            {
                cuts.extend([start, end]);
            }
        }
    }
    if cuts.is_empty() {
        return Cow::Borrowed(source);
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut out = String::with_capacity(source.len() + cuts.len() * MARKER.len_utf8());
    let mut last = 0;
    for cut in cuts {
        out.push_str(&source[last..cut]);
        out.push(MARKER);
        last = cut;
    }
    out.push_str(&source[last..]);
    Cow::Owned(out)
}

/// "CJK character" of the amendments: East Asian Width W / F / H without
/// default emoji presentation, or Hangul script. Snapshot of the ranges in
/// <https://github.com/tats-u/markdown-cjk-friendly/blob/main/ranges.md>
/// (Unicode 18).
fn is_cjk(c: char) -> bool {
    matches!(
        u32::from(c),
        0x1100..=0x11FF
            | 0x20A9
            | 0x2329..=0x232A
            | 0x2630..=0x2637
            | 0x268A..=0x268F
            | 0x2E80..=0x2E99
            | 0x2E9B..=0x2EF3
            | 0x2F00..=0x2FD5
            | 0x2FF0..=0x303E
            | 0x3041..=0x3096
            | 0x3099..=0x30FF
            | 0x3105..=0x312F
            | 0x3131..=0x318E
            | 0x3190..=0x31E5
            | 0x31EF..=0x321E
            | 0x3220..=0x3247
            | 0x3250..=0xA48C
            | 0xA490..=0xA4C6
            | 0xA960..=0xA97C
            | 0xAC00..=0xD7A3
            | 0xD7B0..=0xD7C6
            | 0xD7CB..=0xD7FB
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE52
            | 0xFE54..=0xFE66
            | 0xFE68..=0xFE6B
            | 0xFF01..=0xFFBE
            | 0xFFC2..=0xFFC7
            | 0xFFCA..=0xFFCF
            | 0xFFD2..=0xFFD7
            | 0xFFDA..=0xFFDC
            | 0xFFE0..=0xFFE6
            | 0xFFE8..=0xFFEE
            | 0x16FE0..=0x16FE4
            | 0x16FF0..=0x16FF6
            | 0x17000..=0x18CDA
            | 0x18CFF..=0x18D20
            | 0x18D80..=0x18DF2
            | 0x18E00..=0x19191
            | 0x191A0..=0x191D2
            | 0x1AFF0..=0x1AFF3
            | 0x1AFF5..=0x1AFFB
            | 0x1AFFD..=0x1AFFE
            | 0x1B000..=0x1B128
            | 0x1B132
            | 0x1B150..=0x1B152
            | 0x1B155
            | 0x1B164..=0x1B168
            | 0x1B170..=0x1B2FB
            | 0x1D300..=0x1D356
            | 0x1D360..=0x1D376
            | 0x1F1AE
            | 0x1F200
            | 0x1F202
            | 0x1F210..=0x1F219
            | 0x1F21B..=0x1F22E
            | 0x1F230..=0x1F231
            | 0x1F237
            | 0x1F23B
            | 0x1F240..=0x1F248
            | 0x1F260..=0x1F265
            | 0x1F7DA
            | 0x20000..=0x3FFFD
    )
}

#[cfg(test)]
#[allow(non_snake_case)]
mod tests {
    use super::super::{render_with, toc, LineBreaks};
    use super::MARKER;

    fn render(input: &str) -> String {
        let out = render_with(input, false, LineBreaks::Commonmark);
        assert!(!out.contains(MARKER), "marker leaked: {out:?}");
        out
    }

    #[test]
    fn 約物の直後で閉じる太字は文字が続いても太字になる() {
        let out = render("**案 1「見出しと、本文 1 か所」**は、既存の組み合わせです。");
        assert_eq!(
            out,
            "<p><strong>案 1「見出しと、本文 1 か所」</strong>は、既存の組み合わせです。</p>\n"
        );
    }

    #[test]
    fn 文字の直後に約物から開く太字も太字になる() {
        assert_eq!(
            render("これは**「重要」**です。"),
            "<p>これは<strong>「重要」</strong>です。</p>\n"
        );
    }

    #[test]
    fn 半角の約物でも隣がCJK文字なら強調になる() {
        assert_eq!(
            render("結果は**foo()**可です。"),
            "<p>結果は<strong>foo()</strong>可です。</p>\n"
        );
    }

    #[test]
    fn 斜体と取り消し線にも同じ規則が効く() {
        assert_eq!(render("*「強調」*は"), "<p><em>「強調」</em>は</p>\n");
        assert_eq!(render("~~「旧案」~~を"), "<p><del>「旧案」</del>を</p>\n");
    }

    #[test]
    fn 標準規則が先に組んだ対より手前の閉じを優先する() {
        // CommonMark alone pairs the 2nd and 3rd runs: `**a「b」<strong>c</strong>`.
        assert_eq!(
            render("**a「b」**c**"),
            "<p><strong>a「b」</strong>c**</p>\n"
        );
    }

    #[test]
    fn 見出し_表_リンクの中でも太字になる() {
        let out = render(
            "## **「重要」**な設定\n\n[**「案」**は](a.md)\n\n| 列 |\n|---|\n|**「値」**は|\n",
        );
        assert!(
            out.contains(r#"<h2 id="重要-な設定"><strong>「重要」</strong>な設定</h2>"#),
            "got: {out}"
        );
        assert!(out.contains("<strong>「案」</strong>は</a>"), "got: {out}");
        assert!(
            out.contains("<td><strong>「値」</strong>は</td>"),
            "got: {out}"
        );
    }

    #[test]
    fn 目次の見出しにも記号が残らない() {
        let entries = toc("## **「重要」**な設定\n");
        assert_eq!(entries[0].text, "「重要」な設定");
        assert_eq!(entries[0].anchor, "重要-な設定");
    }

    #[test]
    fn 強調の中の生htmlはescapeされたまま() {
        let out = render("**「<script>alert(1)</script>」**は");
        assert_eq!(
            out,
            "<p><strong>「&lt;script&gt;alert(1)&lt;/script&gt;」</strong>は</p>\n"
        );
    }

    #[test]
    fn 対にならない記号は文字のまま残る() {
        assert_eq!(
            render("価格は**「未定」です"),
            "<p>価格は**「未定」です</p>\n"
        );
    }

    #[test]
    fn 英語の文は変わらない() {
        // CommonMark: the closing run follows punctuation and precedes a letter.
        assert_eq!(render("**foo()**bar"), "<p>**foo()**bar</p>\n");
        assert_eq!(
            render("a **b** and *c* ~~d~~"),
            "<p>a <strong>b</strong> and <em>c</em> <del>d</del></p>\n"
        );
    }

    #[test]
    fn コードとエスケープの中は変わらない() {
        assert_eq!(
            render("`**「案」**は`"),
            "<p><code>**「案」**は</code></p>\n"
        );
        assert_eq!(
            render("```\n**「案」**は\n```\n"),
            "<pre><code>**「案」**は\n</code></pre>\n"
        );
        assert_eq!(render(r"\*\*「案」\*\*は"), "<p>**「案」**は</p>\n");
    }
}
