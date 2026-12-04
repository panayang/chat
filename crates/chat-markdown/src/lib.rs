//! Safe, non-executable Markdown output for untrusted chat messages.
//! Raw HTML/MDX is displayed as text; images are links, so rendering makes no
//! network requests. Supported LaTeX math is converted to validated MathML;
//! unsupported or unsafe input remains escaped text. MDX is never executed.
use pulldown_cmark::{BlockQuoteKind, CowStr, Event, Options, Parser, Tag, TagEnd, html};

fn destination(value: &str) -> CowStr<'_> {
    if value.len() > 8192
        || value.trim() != value
        || value.chars().any(|ch| ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return "#blocked-link".into();
    }
    if value.starts_with('#') {
        return value.into();
    }
    match url::Url::parse(value) {
        Ok(url)
            if matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none() =>
        {
            value.into()
        }
        _ => "#blocked-link".into(),
    }
}

const MATH_NS: &str = "http://www.w3.org/1998/Math/MathML";

fn escape(text: &str, output: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            _ => output.push(ch),
        }
    }
}

// The converter emits raw text inside XML; parse and reserialize a narrow
// MathML subset before treating any output as trusted HTML.
fn safe_math(source: &str, display: bool) -> Option<String> {
    if source.len() > 1024
        || source
            .chars()
            .filter(|ch| *ch == '{' || *ch == '\\')
            .count()
            > 64
    {
        return None;
    }
    let style = if display {
        latex2mathml::DisplayStyle::Block
    } else {
        latex2mathml::DisplayStyle::Inline
    };
    let raw = latex2mathml::latex_to_mathml(source, style).ok()?;
    if raw.len() > 65536 || raw.contains("[PARSE ERROR:") {
        return None;
    }
    let doc = roxmltree::Document::parse(&raw).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "math" || doc.descendants().count() > 4096 {
        return None;
    }
    fn serialize(node: roxmltree::Node<'_, '_>, out: &mut String, depth: usize) -> Option<()> {
        if depth > 80 {
            return None;
        }
        if node.is_text() {
            escape(node.text()?, out);
            return Some(());
        }
        if !node.is_element() || node.tag_name().namespace() != Some(MATH_NS) {
            return None;
        }
        let name = node.tag_name().name();
        if !matches!(
            name,
            "math"
                | "mrow"
                | "mi"
                | "mn"
                | "mo"
                | "mfrac"
                | "msqrt"
                | "mroot"
                | "msub"
                | "msup"
                | "msubsup"
                | "mtext"
                | "mstyle"
                | "mspace"
                | "mtable"
                | "mtr"
                | "mtd"
                | "mover"
                | "munder"
                | "munderover"
                | "mpadded"
                | "menclose"
        ) {
            return None;
        }
        out.push('<');
        out.push_str(name);
        if depth == 0 {
            out.push_str(" xmlns=\"http://www.w3.org/1998/Math/MathML\"");
        }
        for attr in node.attributes() {
            if attr.namespace().is_some()
                || !matches!(
                    attr.name(),
                    "display"
                        | "mathvariant"
                        | "stretchy"
                        | "form"
                        | "accent"
                        | "width"
                        | "linethickness"
                        | "displaystyle"
                        | "columnalign"
                        | "maxsize"
                        | "minsize"
                        | "notation"
                )
                || attr.value().len() > 128
                || !attr
                    .value()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '+' | '-' | '%'))
            {
                return None;
            }
            out.push(' ');
            out.push_str(attr.name());
            out.push_str("=\"");
            escape(attr.value(), out);
            out.push('"');
        }
        out.push('>');
        for child in node.children() {
            serialize(child, out, depth + 1)?;
        }
        out.push_str("</");
        out.push_str(name);
        out.push('>');
        Some(())
    }
    let mut result = String::new();
    serialize(root, &mut result, 0)?;
    Some(result)
}

/// Produce HTML solely from trusted Markdown constructs. The output is safe to
/// insert as HTML, provided later code does not append untrusted raw fragments.
pub fn render(source: &str) -> String {
    render_with_remote_images(source, false)
}

/// Report whether a message has at least one valid HTTPS image destination.
pub fn has_remote_images(source: &str) -> bool {
    remote_image_count(source) > 0
}
pub fn remote_image_count(source: &str) -> usize {
    Parser::new_ext(source, markdown_options())
        .filter(|event| {
            matches!(event,
        Event::Start(Tag::Image { dest_url, .. }) if https_image(dest_url))
        })
        .count()
}

fn https_image(value: &str) -> bool {
    destination(value).as_ref() == value
        && url::Url::parse(value).is_ok_and(|url| url.scheme() == "https")
}

/// A media link from Markdown. No request is made by this parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMedia {
    pub url: String,
    pub kind: MediaKind,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Audio,
    Video,
}

// Recognize only a single literal opening audio/video tag. Extract the src
// attribute as data; all other attributes and the original markup remain inert.
// Expressions, entities, malformed tags and duplicate src attributes are refused.
fn literal_media_tag(input: &str) -> Option<RemoteMedia> {
    let input = input.trim_start();
    let (kind, rest) = if let Some(rest) = input.strip_prefix("<audio") {
        (MediaKind::Audio, rest)
    } else {
        (MediaKind::Video, input.strip_prefix("<video")?)
    };
    if !rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
        return None;
    }
    let mut rest = rest;
    let mut src = None;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if rest.starts_with('>') || rest.starts_with("/>") {
            break;
        }
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b':'))
            .count();
        if len == 0 {
            return None;
        }
        let (name, tail) = rest.split_at(len);
        rest = tail.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if !rest.starts_with('=') {
            if name.eq_ignore_ascii_case("src") {
                return None;
            }
            continue;
        }
        rest = rest[1..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let quote = rest.chars().next()?;
        if quote != '\"' && quote != '\'' {
            return None;
        }
        rest = &rest[1..];
        let end = rest.find(quote)?;
        let value = &rest[..end];
        rest = &rest[end + 1..];
        if name.eq_ignore_ascii_case("src") {
            if src.is_some() || value.contains('&') || !https_image(value) {
                return None;
            }
            src = Some(value.to_owned());
        }
    }
    Some(RemoteMedia { url: src?, kind })
}

/// Find up to 32 distinct HTTPS audio/video links or literal audio/video tags.
/// Tags are never rendered as HTML; a client may explicitly activate a player.
pub fn remote_media(source: &str) -> Vec<RemoteMedia> {
    let mut result = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for event in Parser::new_ext(source, markdown_options()) {
        let candidate = match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                let value = dest_url.as_ref();
                if !https_image(value) {
                    continue;
                }
                let Ok(url) = url::Url::parse(value) else {
                    continue;
                };
                let Some(extension) = url
                    .path()
                    .rsplit('/')
                    .next()
                    .and_then(|part| part.rsplit_once('.'))
                    .map(|(_, ext)| ext.to_ascii_lowercase())
                else {
                    continue;
                };
                let kind = match extension.as_str() {
                    "mp3" | "m4a" | "wav" | "ogg" | "opus" | "flac" | "aac" => MediaKind::Audio,
                    "mp4" | "webm" | "mov" => MediaKind::Video,
                    _ => continue,
                };
                RemoteMedia {
                    url: value.to_owned(),
                    kind,
                }
            }
            Event::Html(value) | Event::InlineHtml(value) => {
                let Some(media) = literal_media_tag(&value) else {
                    continue;
                };
                media
            }
            _ => continue,
        };
        if seen.insert(candidate.url.clone()) {
            result.push(candidate);
            if result.len() == 32 {
                break;
            }
        }
    }
    result
}

fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_DEFINITION_LIST
        | Options::ENABLE_SUPERSCRIPT
}

// Models commonly emit LaTeX's \(...\) and \[...\] delimiters, which
// pulldown-cmark does not recognize. Replace bounded expressions with
// collision-free plain-text markers before Markdown parsing. Unsupported math
// is restored as literal text. Protected Markdown constructs remain untouched.
fn latex_delimited_math(source: &str) -> (String, Vec<(String, Event<'static>)>) {
    let mut protected = Vec::new();
    for (event, range) in Parser::new_ext(source, markdown_options()).into_offset_iter() {
        if matches!(
            event,
            Event::Code(_)
                | Event::Html(_)
                | Event::InlineHtml(_)
                | Event::InlineMath(_)
                | Event::DisplayMath(_)
                | Event::Start(Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. })
        ) {
            protected.push(range);
        }
    }
    protected.sort_by_key(|range| range.start);
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for range in protected {
        if let Some(last) = merged.last_mut().filter(|last| range.start <= last.end) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    let mut prefix = "CHATLATEXMARKER".to_owned();
    while source.contains(&prefix) {
        if prefix.len() >= 256 {
            return (source.to_owned(), Vec::new());
        }
        prefix.push('X');
    }
    let bytes = source.as_bytes();
    let mut output = String::with_capacity(source.len());
    let mut replacements = Vec::new();
    let mut pos = 0;
    let mut copied = 0;
    let mut protected_index = 0;
    while pos + 1 < bytes.len() {
        if replacements.len() >= 256 {
            break;
        }
        while protected_index < merged.len() && merged[protected_index].end <= pos {
            protected_index += 1;
        }
        if protected_index < merged.len() && merged[protected_index].start <= pos {
            pos = merged[protected_index].end;
            continue;
        }
        if bytes[pos] != b'\\' || !matches!(bytes[pos + 1], b'(' | b'[') {
            pos += 1;
            continue;
        }
        // An even run of backslashes escapes the delimiter itself.
        let mut preceding = pos;
        while preceding > 0 && bytes[preceding - 1] == b'\\' {
            preceding -= 1;
        }
        if (pos - preceding) % 2 != 0 {
            pos += 2;
            continue;
        }
        let display = bytes[pos + 1] == b'[';
        let close = if display { b']' } else { b')' };
        let mut end = pos + 2;
        while end + 1 < bytes.len() {
            if end - pos - 2 > 1024
                || (protected_index < merged.len() && end >= merged[protected_index].start)
            {
                break;
            }
            if bytes[end] == b'\\' && bytes[end + 1] == close {
                let mut start = end;
                while start > pos + 2 && bytes[start - 1] == b'\\' {
                    start -= 1;
                }
                if (end - start) % 2 == 0 {
                    break;
                }
            }
            end += 1;
        }
        if end + 1 >= bytes.len()
            || end - pos - 2 > 1024
            || (protected_index < merged.len() && end + 2 > merged[protected_index].start)
        {
            pos += 2;
            continue;
        }
        let replacement = match safe_math(&source[pos + 2..end], display) {
            Some(math) => Event::Html(math.into()),
            None => Event::Text(source[pos..end + 2].to_owned().into()),
        };
        let marker = format!("{prefix}{}END", replacements.len());
        output.push_str(&source[copied..pos]);
        output.push_str(&marker);
        replacements.push((marker, replacement));
        copied = end + 2;
        pos = copied;
    }
    output.push_str(&source[copied..]);
    (output, replacements)
}

/// Remote images are rendered only after explicit user consent. Their hosts
/// can observe the request and browser IP. All other images remain links.
pub fn render_with_remote_images(source: &str, allow: bool) -> String {
    render_with_remote_image_limit(source, if allow { 16 } else { 0 })
}

/// Render at most `limit` approved images; remaining images stay as links.
pub fn render_with_remote_image_limit(source: &str, limit: usize) -> String {
    let options = markdown_options();
    let (normalized, math_replacements) = latex_delimited_math(source);
    let mut image_stack = Vec::new();
    let mut image_count = 0usize;
    let parser = Parser::new_ext(&normalized, options).flat_map(|event| {
        let event = match event {
            Event::Html(text) | Event::InlineHtml(text) => Event::Text(text),
            Event::InlineMath(source) => match safe_math(&source, false) {
                Some(math) => Event::Html(math.into()),
                None => Event::Text(format!("${source}$").into()),
            },
            Event::DisplayMath(source) => match safe_math(&source, true) {
                Some(math) => Event::Html(math.into()),
                None => Event::Text(format!("$${source}$$").into()),
            },
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Link {
                link_type,
                dest_url: destination(&dest_url).into_static(),
                title,
                id,
            }),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let show = image_count < limit && https_image(&dest_url);
                if show {
                    image_count += 1;
                }
                image_stack.push(show);
                if show {
                    Event::Start(Tag::Image {
                        link_type,
                        dest_url,
                        title,
                        id,
                    })
                } else {
                    Event::Start(Tag::Link {
                        link_type,
                        dest_url: destination(&dest_url).into_static(),
                        title,
                        id,
                    })
                }
            }
            Event::End(TagEnd::Image) => {
                if image_stack.pop().unwrap_or(false) {
                    Event::End(TagEnd::Image)
                } else {
                    Event::End(TagEnd::Link)
                }
            }
            other => other,
        };
        // pulldown-cmark consumes the marker when parsing alerts; explicitly
        // preserve its meaning as text so warnings are not visually lost.
        let label = match &event {
            Event::Start(Tag::BlockQuote(Some(kind))) => Some(match kind {
                BlockQuoteKind::Note => "<p class=\"alert-label\">Note</p>",
                BlockQuoteKind::Tip => "<p class=\"alert-label\">Tip</p>",
                BlockQuoteKind::Important => "<p class=\"alert-label\">Important</p>",
                BlockQuoteKind::Warning => "<p class=\"alert-label\">Warning</p>",
                BlockQuoteKind::Caution => "<p class=\"alert-label\">Caution</p>",
            }),
            _ => None,
        };
        std::iter::once(event).chain(label.map(|label| Event::Html(label.into())))
    });
    // Expand markers only in text events, never in link destinations or other
    // generated HTML attributes. A second Markdown parse can change context.
    let parser = parser.flat_map(|event| {
        let Event::Text(text) = event else {
            return vec![event];
        };
        let mut events = Vec::new();
        let mut remaining = text.as_ref();
        while let Some((index, marker, replacement)) = math_replacements
            .iter()
            .filter_map(|(marker, math)| remaining.find(marker).map(|index| (index, marker, math)))
            .min_by_key(|(index, _, _)| *index)
        {
            if index != 0 {
                events.push(Event::Text(remaining[..index].to_owned().into()));
            }
            events.push(replacement.clone());
            remaining = &remaining[index + marker.len()..];
        }
        if !remaining.is_empty() {
            events.push(Event::Text(remaining.to_owned().into()));
        }
        events
    });
    let mut output = String::new();
    html::push_html(&mut output, parser);
    // Raw user HTML is escaped above, so only generated Markdown images can
    // produce this token. Avoid sending referrers and cross-origin credentials.
    output.replace(
        "<img ",
        "<img loading=\"lazy\" referrerpolicy=\"no-referrer\" crossorigin=\"anonymous\" ",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn renders_common_formats_and_tables() {
        let html = render(
            "# Title\n\n**bold** and `code`\n\n| A | B |\n| - | - |\n| 1 | 2 |\n\n- [x] done",
        );
        assert!(html.contains("<h1>Title</h1>"));
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<table>"));
        assert!(html.contains("type=\"checkbox\""));
    }
    #[test]
    fn renders_extended_markdown_without_enabling_raw_html() {
        let output = render(
            "> [!NOTE]\n> Useful <script>bad</script>\n\nTerm\n: definition\n\n^super^ and ~deleted~",
        );
        assert!(output.contains("markdown-alert-note"), "{output}");
        assert!(
            output.contains("<p class=\"alert-label\">Note</p>"),
            "{output}"
        );
        assert!(output.contains("<dl>"), "{output}");
        assert!(output.contains("<sup>super</sup>"), "{output}");
        assert!(output.contains("<del>deleted</del>"), "{output}");
        assert!(!output.contains("<script>"), "{output}");
    }
    #[test]
    fn blocks_html_scripts_unsafe_links_and_automatic_images() {
        let html = render(
            "<script>alert(1)</script>\n\n[bad](javascript:alert%281%29) ![photo](https://tracker.example/a) <img src=x onerror=alert(1)>",
        );
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("href=\"javascript:"));
        assert!(html.contains("href=\"#blocked-link\""));
        assert!(html.contains("href=\"https://tracker.example/a\""));
        assert!(html.contains("&lt;script&gt;"));
    }
    #[test]
    fn remote_images_require_consent_and_safe_https_url() {
        let text = "![valid](https://example.test/x.png) ![insecure](http://example.test/x) ![bad](javascript:alert%281%29)";
        assert!(has_remote_images(text));
        assert!(!render(text).contains("<img"));
        let approved = render_with_remote_images(text, true);
        assert_eq!(approved.matches("<img ").count(), 1, "{approved}");
        assert!(approved.contains("referrerpolicy=\"no-referrer\""));
        assert!(approved.contains("crossorigin=\"anonymous\""));
        assert!(!approved.contains("src=\"http:"));
        assert!(!approved.contains("src=\"javascript:"));
        assert!(!has_remote_images("![bad](http://example.test/x)"));
        let many = "![x](https://example.test/x.png) ".repeat(20);
        let rendered = render_with_remote_images(&many, true);
        assert_eq!(rendered.matches("<img ").count(), 16);
        assert_eq!(rendered.matches("<a href=").count(), 4);
        assert_eq!(remote_image_count(&many), 20);
        assert_eq!(
            render_with_remote_image_limit(&many, 32)
                .matches("<img ")
                .count(),
            20
        );
    }
    #[test]
    fn media_links_and_literal_tags_are_bounded() {
        let text = "[sound](https://media.example/a.MP3?x=1) [video](https://media.example/b.webm) [same](https://media.example/a.MP3?x=1) [insecure](http://media.example/a.mp3) [userinfo](https://u:p@media.example/a.mp4) `https://media.example/b.mp3` <audio src=\"https://media.example/c.mp3\">";
        let found = remote_media(text);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].kind, MediaKind::Audio);
        assert_eq!(found[1].kind, MediaKind::Video);
        assert_eq!(found[2].url, "https://media.example/c.mp3");
        assert!(remote_media(&"[x](https://media.example/x.mp3) ".repeat(100)).len() == 1);
        let many = (0..40)
            .map(|i| format!("[x](https://media.example/{i}.mp3) "))
            .collect::<String>();
        assert_eq!(remote_media(&many).len(), 32);
        assert!(!render(text).contains("<audio"));
    }
    #[test]
    fn literal_media_tags_extract_only_safe_sources_without_execution() {
        let source = r#"<audio controls src="https://media.example/stream" onload="alert(1)"></audio>

<video src='https://media.example/movie' controls></video>

<script><audio src="https://evil.example/x"></audio></script>

`<video src="https://evil.example/code"></video>`

<audio src="http://media.example/insecure"></audio>

<audio src="https://media.example/a" src="https://media.example/b"></audio>

<audio src={dangerous}></audio>"#;
        let media = remote_media(source);
        assert_eq!(media.len(), 2, "{media:?}");
        assert_eq!(media[0].kind, MediaKind::Audio);
        assert_eq!(media[1].kind, MediaKind::Video);
        let html = render(source);
        assert!(!html.contains("<audio"));
        assert!(!html.contains("<video"));
        assert!(!html.contains("<script>"));
        assert!(literal_media_tag("<audio src=\"https://example.test/a&amp;b\">").is_none());
        assert!(literal_media_tag("<audiobook src=\"https://example.test/a\">").is_none());
    }
    #[test]
    fn math_is_converted_without_executing_untrusted_markup() {
        let output = render(r"Inline $\frac{a}{b}$ and $$x^2$$. ` $x$ `");
        assert!(output.contains("<mfrac>"), "{output}");
        assert!(output.contains("<msup>"), "{output}");
        assert!(output.contains("display=\"inline\""));
        assert!(output.contains("display=\"block\""));
        assert!(output.contains("<code>$x$</code>"));
        let malicious = render(r"$\text{</mtext><script>alert(1)</script><mtext>}$");
        assert!(!malicious.contains("<script>"), "{malicious}");
        assert!(!malicious.contains("<img"));
        let over_limit = format!("${}$", "{".repeat(65));
        assert!(!render(&over_limit).contains("<math"));
    }
    #[test]
    fn renders_latex_delimiters_without_touching_code_or_links() {
        let output = render(
            r"Inline \(\frac{a}{b}\) and \[x^2\]. `\(x\)` [literal \(y\)](https://example.test/)",
        );
        assert!(output.contains("<mfrac>"), "{output}");
        assert!(output.contains("<msup>"), "{output}");
        assert_eq!(output.matches("<math ").count(), 2, "{output}");
        assert!(output.contains(r"<code>\(x\)</code>"), "{output}");
        let fenced = render("```text\n\\(x\\)\n```\n\n\\(y\\)");
        assert_eq!(fenced.matches("<math ").count(), 1, "{fenced}");
        let escaped = render(r"\\(x\) and \(z\)");
        assert_eq!(escaped.matches("<math ").count(), 1, "{escaped}");
        let malicious = render(r"\(\text{</mtext><script>alert(1)</script><mtext>}\)");
        assert!(!malicious.contains("<script>"), "{malicious}");
        let collision = render(r"CHATLATEXMARKER0END \(x\)");
        assert!(collision.contains("CHATLATEXMARKER0END"));
        assert_eq!(collision.matches("<math ").count(), 1);
        let unsupported = render(r"Before \(\unknowncommand{a_b}\) after");
        assert!(
            unsupported.contains(r"\(\unknowncommand{a_b}\)"),
            "{unsupported}"
        );
        assert!(!unsupported.contains("<math "), "{unsupported}");
        assert!(!unsupported.contains("<em>"), "{unsupported}");
    }
    #[test]
    fn restricts_schemes_and_userinfo() {
        for uri in [
            "file:///etc/passwd",
            "data:text/html,x",
            "https://user:pass@example.org/",
            "//example.org/x",
            "https://example.org/\npath",
            "https://example.org/\u{202e}path",
        ] {
            assert_eq!(destination(uri).as_ref(), "#blocked-link");
        }
        assert_eq!(
            destination("https://example.org/a").as_ref(),
            "https://example.org/a"
        );
        assert_eq!(destination("#section").as_ref(), "#section");
    }
}
