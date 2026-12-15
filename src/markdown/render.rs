//! Markdown -> HTML pipeline.

use pulldown_cmark::{html, CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::ops::Range;

use super::toc::{level_to_u8, slugify, unique_anchor, TocEntry};
use super::{alerts, frontmatter, raw_html, security, wikilink};
use serde::{Deserialize, Serialize};

/// How a single newline inside a paragraph is rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LineBreaks {
    /// A line break (`<br>`).
    #[default]
    Newline,
    /// CommonMark: the newline collapses into a space.
    Commonmark,
}

fn markdown_options() -> Options {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    options
}

/// Render Markdown to an HTML fragment.
///
/// Pipeline: split YAML frontmatter, pre-process GitHub alerts, parse GFM, and
/// turn fenced ```mermaid blocks into `<pre class="mermaid">` for the JS layer.
/// Other fenced code keeps pulldown-cmark's `<pre><code class="language-…">`,
/// which highlight.js picks up in the WebView. Frontmatter, if any, is rendered
/// as a collapsible table before the body.
/// `frontmatter_open` renders the Metadata disclosure expanded instead of
/// collapsed (config `frontmatter_default_open`).
/// `line_breaks` decides how a single newline inside a paragraph renders.
#[cfg_attr(not(test), allow(dead_code))]
pub fn render_with(input: &str, frontmatter_open: bool, line_breaks: LineBreaks) -> String {
    render_document(input, frontmatter_open, line_breaks).0
}

/// [`render_with`], plus the table of contents of the headings it emitted.
/// One pass names both, so every ToC anchor is the `id` of the heading at the
/// same position: same frontmatter split, same escaping, same text.
pub fn render_document(
    input: &str,
    frontmatter_open: bool,
    line_breaks: LineBreaks,
) -> (String, Vec<TocEntry>) {
    let (front, body) = frontmatter::split_frontmatter(input);
    let options = markdown_options();
    let body = security::escape_user_html(&body, options);
    let (body, trusted_html) = alerts::preprocess_alerts(&body);

    let parser = Parser::new_ext(&body, options);

    let mut in_mermaid = false;
    let mut events: Vec<Event> = Vec::new();

    // Heading id injection: buffer a heading's inner events until its end so we
    // can derive the slug from the full text, then emit a raw <hN id="…"> open
    // tag. The ToC entry is recorded here too, so its anchor is this id.
    let mut anchor_counts: HashMap<String, usize> = HashMap::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut heading: Option<(pulldown_cmark::HeadingLevel, Vec<Event>, HeadingText)> = None;

    for event in parser {
        // why: all user HTML was escaped above, so any HTML the re-parse yields
        // is an artifact of a shifted delimiter; only the exact strings alerts
        // generated are safe to pass, everything else becomes literal text.
        let event = match event {
            Event::Html(t) | Event::InlineHtml(t)
                if !trusted_html.iter().any(|h| h == t.trim_end_matches('\n')) =>
            {
                Event::Text(t)
            }
            other => other,
        };
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(ref lang)))
                if lang.as_ref() == "mermaid" =>
            {
                in_mermaid = true;
                events.push(Event::Html(r#"<pre class="mermaid">"#.into()));
            }
            Event::End(TagEnd::CodeBlock) if in_mermaid => {
                in_mermaid = false;
                events.push(Event::Html("</pre>".into()));
            }
            Event::Text(t) if in_mermaid => {
                events.push(Event::Text(t));
            }
            Event::Start(Tag::Heading { level, .. }) => {
                heading = Some((level, Vec::new(), HeadingText::default()));
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, inner, text)) = heading.take() {
                    let (plain, label) = text.finish();
                    let anchor = unique_anchor(&slugify(plain.trim()), &mut anchor_counts);
                    toc.push(TocEntry {
                        level: level_to_u8(level),
                        text: label.trim().to_string(),
                        anchor: anchor.clone(),
                    });
                    events.push(Event::Start(Tag::Heading {
                        level,
                        id: Some(anchor.into()),
                        classes: Vec::new(),
                        attrs: Vec::new(),
                    }));
                    events.extend(inner);
                    events.push(Event::End(TagEnd::Heading(level)));
                }
            }
            other => {
                let other = security::sanitize_url_event(other);
                if let Some((_, inner, text)) = heading.as_mut() {
                    text.see(&other);
                    inner.push(other);
                } else {
                    events.push(other);
                }
            }
        }
    }

    let events = autolink_pass(events);
    let events = match line_breaks {
        LineBreaks::Newline => soft_breaks_to_hard(events),
        LineBreaks::Commonmark => events,
    };

    let mut out = String::new();
    if let Some(front) = front {
        out.push_str(&frontmatter::frontmatter_to_html(&front, frontmatter_open));
    }
    html::push_html(&mut out, events.into_iter());
    (out, toc)
}

/// A heading's text, gathered from its inner events. `plain` (every text and
/// code span) names the anchor; `label` is the ToC entry, which leaves out
/// what the body renders as markup rather than text: allow-listed raw HTML
/// tags and an embed's width marker.
#[derive(Default)]
struct HeadingText {
    plain: String,
    label: String,
    /// Text not yet in `label`. Tags are stripped from a whole run, since the
    /// parser may split one tag across several text events.
    prose: String,
    in_image: bool,
}

impl HeadingText {
    fn see(&mut self, event: &Event) {
        match event {
            Event::Start(Tag::Image { .. }) => self.in_image = true,
            Event::End(TagEnd::Image) => self.in_image = false,
            Event::Text(t) => {
                self.plain.push_str(t);
                if !(self.in_image && wikilink::embed_width(t).is_some()) {
                    self.prose.push_str(t);
                }
            }
            Event::Code(t) => {
                self.plain.push_str(t);
                self.end_prose();
                self.label.push_str(t);
            }
            _ => {}
        }
    }

    fn end_prose(&mut self) {
        let prose = std::mem::take(&mut self.prose);
        self.label.push_str(&raw_html::strip_allowed_tags(&prose));
    }

    /// The anchor's source text and the ToC label, untrimmed.
    fn finish(mut self) -> (String, String) {
        self.end_prose();
        (self.plain, self.label)
    }
}

/// Turn each `SoftBreak` into a `HardBreak`, except next to an allow-listed raw
/// HTML tag.
///
/// why: user raw HTML is escaped to text here and only becomes real tags in
/// post_process (`raw_html::reconstruct_allowed`), so the line boundary is judged
/// on the (coalesced) text: a `<br>` or a block tag (`<p>`, `<details>`, `<img>`…)
/// already breaks the line, and another `<br>` would double it.
fn soft_breaks_to_hard(mut events: Vec<Event<'static>>) -> Vec<Event<'static>> {
    for i in 0..events.len() {
        if !matches!(events[i], Event::SoftBreak) {
            continue;
        }
        // Adjacent Text events (split at `<`, `_`, link labels…) read as one run.
        let mut before = String::new();
        for e in events[..i].iter().rev() {
            match e {
                Event::Text(t) => before.insert_str(0, t),
                _ => break,
            }
        }
        let after: String = events[i + 1..]
            .iter()
            .map_while(|e| match e {
                Event::Text(t) => Some(t.as_ref()),
                _ => None,
            })
            .collect();
        let prev_tag = raw_html::ends_with_allowed_tag(&before);
        let next_tag = raw_html::starts_with_allowed_tag(&after);
        if !prev_tag && !next_tag {
            events[i] = Event::HardBreak;
        }
    }
    events
}

/// GFM-style autolink pass for bare `http(s)://…` URLs in prose.
///
/// Runs over the final event stream because pulldown-cmark splits `Text`
/// runs at emphasis-candidate characters (`_`, `*`, …), which would cut
/// URLs mid-way if linkified per event: consecutive `Text` events outside
/// code blocks and links are coalesced first, then linkified as one run.
fn autolink_pass(events: Vec<Event<'_>>) -> Vec<Event<'static>> {
    let mut out: Vec<Event<'static>> = Vec::new();
    let mut in_code_block = false;
    let mut in_link = false;
    let mut text_buf = String::new();

    fn flush(buf: &mut String, out: &mut Vec<Event<'static>>) {
        if buf.is_empty() {
            return;
        }
        if buf.contains("http://")
            || buf.contains("https://")
            || buf.contains("www.")
            || buf.contains('@')
        {
            out.extend(linkify_bare_urls(buf));
        } else {
            out.push(Event::Text(std::mem::take(buf).into()));
        }
        buf.clear();
    }

    for event in events {
        match &event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Start(Tag::Link { .. }) => in_link = true,
            Event::End(TagEnd::Link) => in_link = false,
            _ => {}
        }
        match event {
            Event::Text(t) if !in_code_block && !in_link => text_buf.push_str(&t),
            other => {
                flush(&mut text_buf, &mut out);
                out.push(own_event(other));
            }
        }
    }
    flush(&mut text_buf, &mut out);
    out
}

/// Convert a borrowed event into an owned (`'static`) one.
fn own_event(event: Event<'_>) -> Event<'static> {
    fn own(s: CowStr<'_>) -> CowStr<'static> {
        s.into_string().into()
    }
    match event {
        Event::Text(t) => Event::Text(own(t)),
        Event::Code(t) => Event::Code(own(t)),
        Event::Html(t) => Event::Html(own(t)),
        Event::InlineHtml(t) => Event::InlineHtml(own(t)),
        Event::InlineMath(t) => Event::InlineMath(own(t)),
        Event::DisplayMath(t) => Event::DisplayMath(own(t)),
        Event::FootnoteReference(t) => Event::FootnoteReference(own(t)),
        Event::SoftBreak => Event::SoftBreak,
        Event::HardBreak => Event::HardBreak,
        Event::Rule => Event::Rule,
        Event::TaskListMarker(b) => Event::TaskListMarker(b),
        Event::Start(tag) => Event::Start(own_tag(tag)),
        Event::End(end) => Event::End(end),
    }
}

fn own_tag(tag: Tag<'_>) -> Tag<'static> {
    fn own(s: CowStr<'_>) -> CowStr<'static> {
        s.into_string().into()
    }
    match tag {
        Tag::Paragraph => Tag::Paragraph,
        Tag::Heading {
            level,
            id,
            classes,
            attrs,
        } => Tag::Heading {
            level,
            id: id.map(own),
            classes: classes.into_iter().map(own).collect(),
            attrs: attrs
                .into_iter()
                .map(|(k, v)| (own(k), v.map(own)))
                .collect(),
        },
        Tag::BlockQuote(kind) => Tag::BlockQuote(kind),
        Tag::CodeBlock(kind) => Tag::CodeBlock(match kind {
            CodeBlockKind::Indented => CodeBlockKind::Indented,
            CodeBlockKind::Fenced(l) => CodeBlockKind::Fenced(own(l)),
        }),
        Tag::HtmlBlock => Tag::HtmlBlock,
        Tag::List(n) => Tag::List(n),
        Tag::Item => Tag::Item,
        Tag::FootnoteDefinition(l) => Tag::FootnoteDefinition(own(l)),
        Tag::DefinitionList => Tag::DefinitionList,
        Tag::DefinitionListTitle => Tag::DefinitionListTitle,
        Tag::DefinitionListDefinition => Tag::DefinitionListDefinition,
        Tag::Table(a) => Tag::Table(a),
        Tag::TableHead => Tag::TableHead,
        Tag::TableRow => Tag::TableRow,
        Tag::TableCell => Tag::TableCell,
        Tag::Emphasis => Tag::Emphasis,
        Tag::Strong => Tag::Strong,
        Tag::Strikethrough => Tag::Strikethrough,
        Tag::Superscript => Tag::Superscript,
        Tag::Subscript => Tag::Subscript,
        Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        } => Tag::Link {
            link_type,
            dest_url: own(dest_url),
            title: own(title),
            id: own(id),
        },
        Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        } => Tag::Image {
            link_type,
            dest_url: own(dest_url),
            title: own(title),
            id: own(id),
        },
        Tag::MetadataBlock(k) => Tag::MetadataBlock(k),
    }
}

/// Split a prose text run into Text/Link events, turning bare `http(s)://…`
/// substrings into autolinks (GFM-flavoured, simplified).
///
/// - URL start requires a word boundary (start of text, or a preceding char
///   that is not alphanumeric / `/` / `.` / `-` / `_`).
/// - URL runs over ASCII URL characters only, so it naturally stops at
///   whitespace and at CJK prose that follows a pasted URL without a space
///   (raw non-ASCII URLs are out of scope; browsers copy them
///   percent-encoded).
/// - Trailing ASCII punctuation is trimmed; a trailing `)` is kept only
///   while the URL has an unmatched `(`.
fn linkify_bare_urls(text: &str) -> Vec<Event<'static>> {
    fn is_url_char(c: char) -> bool {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '-' | '.'
                    | '_'
                    | '~'
                    | ':'
                    | '/'
                    | '?'
                    | '#'
                    | '['
                    | ']'
                    | '@'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
                    | '%'
            )
    }
    fn trim_trailing(mut url: &str) -> &str {
        // why: counted once up front; trimming a `)` only lowers the close count.
        let opens = url.matches('(').count();
        let mut closes = url.matches(')').count();
        while let Some(last) = url.chars().next_back() {
            let trim = match last {
                '.' | ',' | ':' | ';' | '!' | '?' | '\'' | '*' | '_' | '~' => true,
                ')' => opens < closes,
                _ => false,
            };
            if !trim {
                break;
            }
            if last == ')' {
                closes -= 1;
            }
            url = &url[..url.len() - last.len_utf8()];
        }
        url
    }
    // Word boundary before `i`. A match right at the scan floor (just after an
    // earlier link) counts as bounded too; callers check that case themselves.
    fn bounded_at(s: &str, i: usize) -> bool {
        match s[..i].chars().next_back() {
            None => true,
            Some(prev) => !prev.is_alphanumeric() && !matches!(prev, '/' | '.' | '-' | '_' | '@'),
        }
    }
    // Length of the http(s):// or www. link starting at `start`, if any.
    fn url_len(s: &str, start: usize) -> Option<usize> {
        let tail = &s[start..];
        let end = tail.find(|c: char| !is_url_char(c)).unwrap_or(tail.len());
        #[cfg(test)]
        SCANNED.with(|n| n.set(n.get() + end));
        let url = trim_trailing(&tail[..end]);
        // A bare scheme / bare "www." with no host is not a link.
        if url.is_empty() || url == "http://" || url == "https://" || url == "www." {
            return None;
        }
        Some(url.len())
    }
    // For the `@` at `at` (GFM-flavoured, simplified e-mail): where its local
    // part starts (`at` when empty) and the domain length, if the domain is valid.
    fn email_facts(s: &str, at: usize) -> (usize, Option<usize>) {
        fn is_local(c: char) -> bool {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
        }
        fn is_domain(c: char) -> bool {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '-')
        }
        let local_start = s[..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_local(*c))
            .last()
            .map_or(at, |(i, _)| i);
        let after = &s[at + 1..];
        let dom_end = after.find(|c: char| !is_domain(c)).unwrap_or(after.len());
        #[cfg(test)]
        SCANNED.with(|n| n.set(n.get() + (at - local_start) + dom_end));
        let mut domain = &after[..dom_end];
        while domain.ends_with('.') || domain.ends_with('-') {
            domain = &domain[..domain.len() - 1];
        }
        let valid = !domain.is_empty() && domain.contains('.');
        (local_start, valid.then_some(domain.len()))
    }

    let mut url_starts: Vec<usize> = text
        .match_indices("http")
        .map(|(i, _)| i)
        .filter(|&i| text[i..].starts_with("http://") || text[i..].starts_with("https://"))
        .chain(text.match_indices("www.").map(|(i, _)| i))
        .collect();
    url_starts.sort_unstable();
    let mut urls = Candidates::new(url_starts);
    let mut emails = Candidates::new(text.match_indices('@').map(|(i, _)| i).collect());

    let mut out = Vec::new();
    let mut floor = 0;
    loop {
        let url = urls.next(floor, |start, len| {
            if start != floor && !bounded_at(text, start) {
                return None;
            }
            let len = (*len.get_or_init(|| url_len(text, start)))?;
            Some(start..start + len)
        });
        // The local part never reaches back past the floor.
        let email = emails.next(floor, |at, facts| {
            let (local_start, domain_len) = *facts.get_or_init(|| email_facts(text, at));
            let start = local_start.max(floor);
            if start == at || (start != floor && !bounded_at(text, start)) {
                return None;
            }
            Some(start..at + 1 + domain_len?)
        });
        let (range, is_email) = match (url, email) {
            (Some(u), Some(e)) if e.start < u.start => (e, true),
            (Some(u), _) => (u, false),
            (None, Some(e)) => (e, true),
            (None, None) => break,
        };
        let literal = &text[range.clone()];
        let dest = if is_email {
            format!("mailto:{literal}")
        } else if literal.starts_with("www.") {
            // GFM www autolinks assume http.
            format!("http://{literal}")
        } else {
            literal.to_string()
        };
        if range.start > floor {
            out.push(Event::Text(text[floor..range.start].to_string().into()));
        }
        out.push(Event::Start(Tag::Link {
            link_type: LinkType::Autolink,
            dest_url: dest.into(),
            title: "".into(),
            id: "".into(),
        }));
        out.push(Event::Text(literal.to_string().into()));
        out.push(Event::End(TagEnd::Link));
        floor = range.end;
    }
    if floor < text.len() {
        out.push(Event::Text(text[floor..].to_string().into()));
    }
    out
}

#[cfg(test)]
thread_local! {
    /// Bytes read while measuring URL / e-mail extents in `linkify_bare_urls`.
    static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Sorted candidate positions of one kind of autolink, consumed as the scan
/// floor moves forward. Each candidate's floor-independent facts are computed
/// at most once, so a text run is linkified in linear time.
struct Candidates<M> {
    pos: Vec<usize>,
    facts: Vec<OnceCell<M>>,
    /// First candidate at or after the floor.
    cursor: usize,
    /// Index of the last match found (`pos.len()` when none was left).
    hit: Option<usize>,
}

impl<M> Candidates<M> {
    fn new(pos: Vec<usize>) -> Self {
        Self {
            facts: pos.iter().map(|_| OnceCell::new()).collect(),
            pos,
            cursor: 0,
            hit: None,
        }
    }

    /// The first candidate at or after `floor` that `eval` accepts.
    fn next(
        &mut self,
        floor: usize,
        eval: impl Fn(usize, &OnceCell<M>) -> Option<Range<usize>>,
    ) -> Option<Range<usize>> {
        while self.pos.get(self.cursor).is_some_and(|&p| p < floor) {
            self.cursor += 1;
        }
        let known = self.hit.filter(|&h| h >= self.cursor);
        let mut i = self.cursor;
        while i < self.pos.len() {
            if let Some(m) = eval(self.pos[i], &self.facts[i]) {
                self.hit = Some(i);
                return Some(m);
            }
            // why: those between the cursor and a known hit were rejected at
            // a lower floor, and raising the floor can only change the verdict
            // on the candidate at the cursor.
            i = match known {
                Some(h) if i < h => h,
                _ => i + 1,
            };
        }
        self.hit = Some(self.pos.len());
        None
    }
}

#[cfg(test)]
#[allow(non_snake_case)] // Japanese test names may embed ASCII.
mod tests {
    use super::*;
    use indoc::indoc;

    /// Test shorthand: render with the default (collapsed) frontmatter state
    /// and the default line-break mode.
    fn render(input: &str) -> String {
        render_with(input, false, LineBreaks::default())
    }

    #[test]
    fn renders_heading_and_table() {
        let md = indoc! {r#"
            # Title

            | a | b |
            |---|---|
            | 1 | 2 |
        "#};
        let html = render(md);
        assert!(html.contains(r#"<h1 id="title">Title</h1>"#));
        assert!(html.contains("<table>"));
        assert!(html.contains("<td>1</td>"));
    }

    #[test]
    fn 見出しにslug由来のidが付与される() {
        let md = indoc! {r#"
            ## Hello World

            ### Use `foo()`
        "#};
        let html = render(md);
        assert!(html.contains(r#"<h2 id="hello-world">"#));
        assert!(html.contains(r#"<h3 id="use-foo">"#));
    }

    #[test]
    fn 同名見出しのidは衝突しない() {
        let md = indoc! {r#"
            ## 概要

            ## 概要
        "#};
        let html = render(md);
        assert!(html.contains(r#"<h2 id="概要">"#));
        assert!(html.contains(r#"<h2 id="概要-1">"#));
    }

    #[test]
    fn mermaid_block_becomes_pre() {
        let md = indoc! {r#"
            ```mermaid
            graph TD; A-->B;
            ```
        "#};
        let html = render(md);
        assert!(html.contains(r#"<pre class="mermaid">"#));
        assert!(html.contains("graph TD"));
        assert!(!html.contains("<code"));
    }

    #[test]
    fn コードブロックはhighlight用のlanguageクラスを持つ() {
        // mermaid 以外のコードは pulldown-cmark の language クラスを残し、
        // WebView 側の highlight.js が拾えるようにする
        let md = indoc! {r#"
            ```rust
            fn main() {}
            ```
        "#};
        let html = render(md);
        assert!(html.contains(r#"class="language-rust""#));
    }

    #[test]
    fn render時にフロントマターとアラートが両方反映される() {
        let md = "---\ntitle: T\n---\n\n> [!WARNING]\n> 注意文\n";
        let html = render(md);
        assert!(html.contains("<details")); // フロントマター
        assert!(html.contains("markdown-alert-warning")); // アラート
        assert!(html.contains("注意文"));
    }

    #[test]
    fn raw_html_is_rendered_as_text_not_executed() {
        let html = render(r#"<script>alert(1)</script><img src=x onerror=alert(2)>"#);

        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img src=x"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&lt;img src=x onerror=alert(2)&gt;"));
    }

    #[test]
    fn unsafe_markdown_urls_are_replaced_before_html_rendering() {
        let html = render(
            r#"[x](javascript:alert(1)) [y](data:text/html,<script>) ![z](file:///tmp/a.png)"#,
        );

        assert!(!html.contains("javascript:"));
        assert!(!html.contains("data:text/html"));
        assert!(!html.contains("file:///"));
        assert!(html.contains(r##"<a href="#">x</a>"##));
        assert!(html.contains(r#"<img src="" alt="z" />"#));
    }

    #[test]
    fn mermaid_block_escapes_html_breakout_text() {
        let html = render(indoc! {r#"
            ```mermaid
            </pre><img src=x onerror=alert(1)>
            ```
        "#});

        assert!(html.contains(r#"<pre class="mermaid">"#));
        assert!(html.contains("&lt;/pre&gt;&lt;img src=x onerror=alert(1)&gt;"));
        assert!(!html.contains(r#"</pre><img"#));
    }

    #[test]
    fn 裸のURLが自動リンクになる() {
        let html = render("参照: https://example.com/path?q=1 を見て。");
        assert!(html.contains(
            r#"<a href="https://example.com/path?q=1">https://example.com/path?q=1</a>"#
        ));
    }

    #[test]
    fn 裸URLの末尾句読点はリンクに含めない() {
        let html = render("See https://example.com. Also https://example.com/a、次へ");
        assert!(html.contains(r#"<a href="https://example.com">"#));
        assert!(html.contains(r#"<a href="https://example.com/a">"#));
        assert!(!html.contains(r#"href="https://example.com.""#));
    }

    #[test]
    fn 括弧内の裸URLは閉じ括弧を含めない() {
        let html = render("(https://example.com/x) と (https://en.wikipedia.org/wiki/Foo_(bar))");
        assert!(html.contains(r#"<a href="https://example.com/x">"#));
        // バランスした括弧は URL の一部として保持（Wikipedia 形式）
        assert!(html.contains(r#"<a href="https://en.wikipedia.org/wiki/Foo_(bar)">"#));
    }

    #[test]
    fn コードブロックとインラインコード内のURLはリンク化しない() {
        let md = "`https://inline.example` \n\n```\nhttps://block.example\n```\n";
        let html = render(md);
        assert!(!html.contains(r#"href="https://inline.example""#));
        assert!(!html.contains(r#"href="https://block.example""#));
    }

    #[test]
    fn 既存リンクのラベル内URLは二重リンク化しない() {
        let html = render("[https://example.com](https://example.com)");
        assert_eq!(html.matches("<a href=").count(), 1);
    }

    #[test]
    fn wwwドット始まりが自動リンクになる() {
        let html = render("www.example.com を見て。xwww.example.com は境界なし");
        assert!(html.contains(r#"<a href="http://www.example.com">www.example.com</a>"#));
        assert!(!html.contains(r#"href="http://xwww"#));
        assert_eq!(html.matches("<a href=").count(), 1);
    }

    #[test]
    fn 裸のメールアドレスがmailtoリンクになる() {
        let html = render(
            "連絡は a.b+c@example.co.jp まで。user@localhost はドメインにドットがないので対象外",
        );
        assert!(html.contains(r#"<a href="mailto:a.b+c@example.co.jp">a.b+c@example.co.jp</a>"#));
        assert!(!html.contains(r#"mailto:user@localhost"#));
    }

    #[test]
    fn URL内のアットマークはメールとして誤検出しない() {
        let html = render("https://example.com/user@name/path を参照");
        assert!(html.contains(r#"<a href="https://example.com/user@name/path">"#));
        assert!(!html.contains("mailto:"));
    }

    #[test]
    fn コード内のメールとwwwはリンク化しない() {
        let html = render("`a@b.com` と `www.example.com`");
        assert!(!html.contains("<a href="));
    }

    #[test]
    fn 単語に埋め込まれたhttpはリンク化しない() {
        let html = render("xhttps://example.com は境界がないのでリンクにしない");
        assert!(!html.contains("<a href="));
    }

    /// Links produced and bytes scanned for extents while linkifying `text`.
    fn linkify_cost(text: &str) -> (usize, usize) {
        let before = SCANNED.with(|n| n.get());
        let links = linkify_bare_urls(text)
            .iter()
            .filter(|e| matches!(e, Event::Start(Tag::Link { .. })))
            .count();
        (links, SCANNED.with(|n| n.get()) - before)
    }

    #[test]
    fn 大量の裸URLとメールは各候補を1回だけ走査する() {
        let text: String = (0..10_000)
            .map(|i| format!("https://example.com/{i} a{i}@example.com "))
            .collect();
        let (links, scanned) = linkify_cost(&text);
        assert_eq!(links, 20_000);
        assert!(scanned <= text.len(), "scanned {scanned} of {}", text.len());
    }

    #[test]
    fn メールの後ろの長いURLは1回だけ走査する() {
        for n in [1_000, 2_000, 4_000] {
            let text = format!(
                "{}https://example.com/{}",
                "a@b.co ".repeat(n),
                "x".repeat(n)
            );
            let (links, scanned) = linkify_cost(&text);
            assert_eq!(links, n + 1);
            assert!(
                scanned <= text.len(),
                "n={n}: scanned {scanned} of {}",
                text.len()
            );
        }
    }

    #[test]
    fn 閉じ括弧が続くURLは対応する分だけ残す() {
        let html = render("https://example.com/a_(b)_(c))))");
        assert!(html.contains(r#"<a href="https://example.com/a_(b)_(c)">"#));
    }

    #[test]
    fn BOM付きファイルは正規化後にフロントマターと見出しが効く() {
        // A raw BOM breaks frontmatter/heading parsing; normalize_source strips it.
        let raw = "\u{feff}---\ntitle: T\n---\n\n# 見出し\n";
        let broken = render(raw);
        assert!(!broken.contains("<details"), "BOM未処理でも壊れない前提");

        let fixed = render(&super::super::normalize_source(raw));
        assert!(fixed.contains("<details"), "got: {fixed}");
        assert!(
            fixed.contains(r#"<h1 id="見出し">見出し</h1>"#),
            "got: {fixed}"
        );
    }

    #[test]
    fn CRLFファイルは正規化後にフロントマターが効く() {
        let raw = "---\r\ntitle: T\r\n---\r\n\r\n# 本文\r\n";
        let fixed = render(&super::super::normalize_source(raw));
        assert!(fixed.contains("<details"), "got: {fixed}");
        assert!(fixed.contains(r#"<h1 id="本文">"#), "got: {fixed}");
    }

    #[test]
    fn alert_body_raw_html_is_not_double_escaped() {
        let html = render("> [!NOTE]\n> <b>x</b>\n");

        assert!(html.contains("&lt;b&gt;x&lt;/b&gt;"));
        assert!(!html.contains("&amp;lt;b&amp;gt;"));
    }

    fn full(input: &str, lb: LineBreaks) -> String {
        let dir = tempfile::tempdir().unwrap();
        let html = render_with(input, false, lb);
        super::super::post_process::post_process(&html, dir.path(), &[dir.path().to_path_buf()])
    }

    fn br_count(html: &str) -> usize {
        html.matches("<br").count()
    }

    #[test]
    fn 一回の改行はnewlineでbrになりcommonmarkでは改行文字のまま() {
        assert_eq!(
            render_with("a\nb", false, LineBreaks::Newline),
            "<p>a<br />\nb</p>\n"
        );
        assert_eq!(
            render_with("a\nb", false, LineBreaks::Commonmark),
            "<p>a\nb</p>\n"
        );
    }

    #[test]
    fn 行末スペースと円記号の改行はどちらの設定でもbr1つ() {
        for lb in [LineBreaks::Newline, LineBreaks::Commonmark] {
            assert_eq!(br_count(&full("a  \nb", lb)), 1, "spaces {lb:?}");
            assert_eq!(br_count(&full("a\\\nb", lb)), 1, "backslash {lb:?}");
        }
    }

    #[test]
    fn 行末のraw_br変種の直後は二重改行にしない() {
        for src in [
            "a<br>\nb",
            "a<br/>\nb",
            "a<BR />\nb",
            "**a**<br>\nb",
            "a<br class=\"x\">\nb",
            "a<br  />\nb",
            "a<br/ >\nb",
        ] {
            let out = full(src, LineBreaks::Newline);
            assert_eq!(br_count(&out), 1, "{src}: {out}");
        }
    }

    #[test]
    fn タグ切り出しは判定と再構築で一致する() {
        // `<` inside an attribute value: still one `<br>`.
        let out = full("a<br title=\"<\">\nb", LineBreaks::Newline);
        assert_eq!(br_count(&out), 1, "{out}");
        // `>` inside an attribute value cuts the tag early: not rebuilt, so the
        // line break is kept.
        let out = full("a<img alt=\">\" src=\"x.png\">\nb", LineBreaks::Newline);
        assert!(!out.contains("<img"), "{out}");
        assert_eq!(br_count(&out), 1, "{out}");
    }

    #[test]
    fn リンクラベル内のタグに接した改行は変換しない() {
        for src in ["[a<br>\nb](x.md)", "[a\n<br>b](x.md)"] {
            let out = full(src, LineBreaks::Newline);
            assert_eq!(br_count(&out), 1, "{src}: {out}");
        }
    }

    #[test]
    fn コメントは文字なのでその前後の改行は変換する() {
        let out = full("a<br><!-- c -->\nb", LineBreaks::Newline);
        assert_eq!(br_count(&out), 2, "{out}");
    }

    #[test]
    fn 危険な入力は単一改行付きでも両設定で無害() {
        let md = "<script>alert(1)</script>\nx\n<img src=x onerror=alert(1)>\ny\n\
                  [l](javascript:alert(1))\nz\n<a href=\"javascript:alert(1)\">h</a>\nw\n";
        for lb in [LineBreaks::Newline, LineBreaks::Commonmark] {
            let out = full(md, lb);
            assert!(!out.contains("<script"), "{lb:?} {out}");
            assert!(!out.contains("onerror"), "{lb:?} {out}");
            assert!(!out.contains("<a href=\"javascript"), "{lb:?} {out}");
        }
    }

    fn both(input: &str) -> Vec<String> {
        [LineBreaks::Newline, LineBreaks::Commonmark]
            .into_iter()
            .map(|lb| full(input, lb))
            .collect()
    }

    #[test]
    fn インラインコード内のhtmlは文字のまま() {
        for (src, want) in [
            ("`<br>`", "<code>&lt;br&gt;</code>"),
            (
                "`<p align=\"center\">`",
                "<code>&lt;p align=\"center\"&gt;</code>",
            ),
            (
                "`<img src=\"x.png\">`",
                "<code>&lt;img src=\"x.png\"&gt;</code>",
            ),
            (
                "`<img src=x onerror=alert(1)>`",
                "<code>&lt;img src=x onerror=alert(1)&gt;</code>",
            ),
        ] {
            for out in both(src) {
                assert!(out.contains(want), "{src}: {out}");
            }
        }
    }

    #[test]
    fn コードブロック内のhtmlは文字のまま() {
        for fence in ["```", "```html"] {
            let src = format!("{fence}\n<br>\n<p align=\"center\">\n<details>\n```\n");
            for out in both(&src) {
                assert!(!out.contains("<br") && !out.contains("<details"), "{out}");
                assert!(!out.contains("<p align"), "{out}");
                assert!(out.contains("&lt;details&gt;"), "{out}");
            }
        }
    }

    #[test]
    fn コードの後の地の文のhtmlは復元される() {
        let src = "`c` <br> x\n\n```\ncode\n```\n\n<p align=\"center\"><img src=\"x.png\"></p>\n";
        for out in both(src) {
            assert!(out.contains("<code>c</code> <br>"), "{out}");
            assert!(out.contains("<p align=\"center\">"), "{out}");
            assert!(out.contains("</p>"), "{out}");
        }
    }

    #[test]
    fn 閉じないpreはパニックせず以降を復元しない() {
        let out = super::raw_html::reconstruct_allowed("<pre>&lt;br&gt; &lt;p&gt;");
        assert_eq!(out, "<pre>&lt;br&gt; &lt;p&gt;");
        let out = super::raw_html::reconstruct_allowed("</pre></code>&lt;br&gt;");
        assert_eq!(out, "</pre></code><br>");
    }

    #[test]
    fn mermaidのpre内は復元されずソースの形を保つ() {
        let out = full("```mermaid\nA[a<br>b] --> B\n```\n", LineBreaks::Newline);
        assert!(out.contains("A[a&lt;br&gt;b]"), "{out}");
    }

    const EXPLOITS: &[&str] = &[
        "y <span title=\"`\"> `<script>alert(1)</script>`\n\nz <a title=\"`\"> `<img src=x onerror=alert(2)>` w\n",
        "<a title=\"`\"> `<script>alert(1)</script>`\n",
        "<b title=\"``\"> ``<script>alert(1)</script>``\n",
        "<i a=\"``\" b=\"`\"> `<script>alert(1)</script>`\n",
        "<span title=\"`\"> `<details open ontoggle=alert(1)>`\n",
        "<div>\n```\n</div>\n\n```\n<script>alert(1)</script>\n```\n",
        "<div>\n~~~\n</div>\n\n~~~\n<img src=x onerror=alert(1)>\n~~~\n",
    ];

    /// Escaped text never contains a literal `<`, so any `<script` or a real
    /// tag carrying an `on*=` attribute is live HTML.
    fn assert_no_live_html(out: &str, ctx: &str) {
        assert!(!out.contains("<script"), "{ctx}: {out}");
        for (i, _) in out.match_indices('<') {
            let tag = &out[i..out[i..].find('>').map_or(out.len(), |e| i + e)];
            assert!(
                !tag.contains("onerror") && !tag.contains("ontoggle"),
                "{ctx}: {out}"
            );
        }
    }

    #[test]
    fn 再パースでraw_htmlが露出しない() {
        for src in EXPLOITS {
            for lb in [LineBreaks::Newline, LineBreaks::Commonmark] {
                assert_no_live_html(&full(src, lb), &format!("{lb:?} {src}"));
            }
        }
    }

    #[test]
    fn alertsは本文に強調やbrがあっても描画される() {
        for kind in ["NOTE", "TIP", "IMPORTANT", "WARNING", "CAUTION"] {
            let src = format!("> [!{kind}]\n> **b** and <br> x\n> line2\n");
            for out in both(&src) {
                let k = kind.to_lowercase();
                assert!(out.contains(&format!("markdown-alert-{k}\"")), "{out}");
                assert!(out.contains("<p class=\"markdown-alert-title\">"), "{out}");
                assert!(!out.contains("&lt;div"), "{out}");
            }
        }
    }

    /// Names of every attribute on every element, parsed as HTML.
    fn attribute_names(html: &str) -> Vec<String> {
        use std::cell::RefCell;
        let names = RefCell::new(Vec::new());
        lol_html::rewrite_str(
            html,
            lol_html::RewriteStrSettings {
                element_content_handlers: vec![lol_html::element!("*", |el| {
                    names
                        .borrow_mut()
                        .extend(el.attributes().iter().map(|a| a.name()));
                    Ok(())
                })],
                ..lol_html::RewriteStrSettings::new()
            },
        )
        .unwrap();
        names.into_inner()
    }

    fn assert_no_event_attrs(src: &str) {
        for out in both(src) {
            let bad: Vec<_> = attribute_names(&out)
                .into_iter()
                .filter(|n| n.starts_with("on"))
                .collect();
            assert!(bad.is_empty(), "{src}: {bad:?} in {out}");
        }
    }

    #[test]
    fn 属性値の中の許可タグはイベント属性を注入できない() {
        assert_no_event_attrs(
            "[x](https://example.com \"<img src=x&amp;#32;onmouseover=alert(1)&amp;#32;>\")",
        );
        assert_no_event_attrs("![<img src=x&amp;#32;onerror=alert(1)&amp;#32;>](x.png)");
        assert_no_event_attrs(
            "[x](https://example.com \"<img src=\\\"y\\\" onmouseover=alert(1)>\")",
        );
    }

    #[test]
    fn 属性値の中のタグは文字のまま残る() {
        for tag in ["<p align='center'>", "<br>", "<details open>"] {
            let src = format!("[x](https://example.com \"{tag}\")");
            for out in both(&src) {
                assert!(!out.contains(&format!("title=\"{tag}")), "{src}: {out}");
                assert!(out.contains("title=\"&lt;"), "{src}: {out}");
            }
        }
        for out in both("![<br>](x.png)") {
            assert!(out.contains("alt=\"&lt;br&gt;\""), "{out}");
        }
    }

    #[test]
    fn pulldown_cmarkは属性値の山括弧を必ずescapeする() {
        let mut out = String::new();
        let md = "[x](u \"<a>&\\\"\")";
        html::push_html(&mut out, Parser::new(md));
        let title = out
            .split("title=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(!title.contains(['<', '>']), "{out}");
    }

    #[test]
    fn 本文の許可タグ復元は属性値の対策後も効く() {
        let src = "<p align=\"center\"><img src=\"x.png\"></p>\n\n<details><summary>s</summary>\n\nb\n</details>\n\na<br>b\n";
        for out in both(src) {
            assert!(out.contains("<p align=\"center\">"), "{out}");
            assert!(
                out.contains("<details>") && out.contains("<summary>"),
                "{out}"
            );
            assert!(out.contains("a<br>"), "{out}");
        }
    }

    #[test]
    fn インラインコード内のbrは判定に使わない() {
        let out = render_with("a `<br>`\nb", false, LineBreaks::Newline);
        assert_eq!(out.matches("<br />").count(), 1, "{out}");
    }

    #[test]
    fn タグに接した改行は変換しない() {
        let centered = "<p align=\"center\">\n<img src=\"x.png\" width=\"128\">\n</p>\n";
        assert_eq!(br_count(&full(centered, LineBreaks::Newline)), 0);
        let details = "<details>\n<summary>s</summary>\n\nbody\n</details>\n";
        assert_eq!(br_count(&full(details, LineBreaks::Newline)), 0);
        let div = full("<div>\nfoo\nbar\n</div>\n", LineBreaks::Newline);
        assert_eq!(br_count(&div), 1, "{div}");
    }

    #[test]
    fn 許可外タグや文中のタグに接しても改行は変換する() {
        let out = full("a <b>\nc\n", LineBreaks::Newline);
        assert_eq!(br_count(&out), 1, "{out}");
        let out = full("x <img src=\"a.png\"> y\nz\n", LineBreaks::Newline);
        assert_eq!(br_count(&out), 1, "{out}");
    }

    #[test]
    fn 段落区切りとコードブロックは変わらない() {
        let out = full("a\n\nb", LineBreaks::Newline);
        assert_eq!(out.matches("<p>").count(), 2, "{out}");
        assert_eq!(br_count(&out), 0, "{out}");
        let out = full("```\nx\ny\n```\n", LineBreaks::Newline);
        assert_eq!(br_count(&out), 0, "{out}");
    }

    #[test]
    fn リストの継続行と引用の複数行はnewlineでbrになる() {
        assert_eq!(br_count(&full("- a\n  b\n", LineBreaks::Newline)), 1);
        assert_eq!(br_count(&full("> a\n> b\n", LineBreaks::Newline)), 1);
    }
}
