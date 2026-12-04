//! Safe, non-executable Markdown and built-in MDX output for untrusted chat messages.
//! Arbitrary HTML/JSX is escaped as text; remote images remain links unless opted in;
//! remote audio/video never auto-fetch; supported LaTeX math converts to allowlisted MathML
//! with escaped `data-tex` attributes for optional KaTeX progressive enhancement.

mod ast;
mod mdx;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, CowStr, Event, Parser, Tag, TagEnd, html};

pub use ast::{InlineSpan, ListItem, RichBlock, TabItem, parse_blocks};

use mdx::{
    InlineReplacement, MdxBlock, Segment, bounded_math, destination, escape_html, https_image,
    is_media_close_tag, literal_media_tag, markdown_options, next_marker,
    parse_inline_media_open_kind, parse_source_tag_src, preprocess_inline, sanitize_code_lang,
    sanitize_id_fragment, sanitize_scope_id, split_blocks,
};

const MATH_NS: &str = "http://www.w3.org/1998/Math/MathML";
const MAX_RENDER_DEPTH: usize = 16;

static NEXT_RENDER_SCOPE: AtomicU64 = AtomicU64::new(0);

// The converter emits raw text inside XML; parse and reserialize a narrow
// MathML subset before treating any output as trusted HTML.
fn safe_math(source: &str, display: bool) -> Option<String> {
    if !bounded_math(source) {
        return None;
    }
    let style = if display {
        latex2mathml::DisplayStyle::Block
    } else {
        latex2mathml::DisplayStyle::Inline
    };
    let raw = latex2mathml::latex_to_mathml(source, style).ok()?;
    if raw.len() > 512 * 1024 || raw.contains("[PARSE ERROR:") {
        return None;
    }
    let doc = roxmltree::Document::parse(&raw).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "math" || doc.descendants().count() > 16384 {
        return None;
    }
    fn serialize(node: roxmltree::Node<'_, '_>, out: &mut String, depth: usize) -> Option<()> {
        if depth > 128 {
            return None;
        }
        if node.is_text() {
            escape_html(node.text()?, out);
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
            escape_html(attr.value(), out);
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

fn render_math_html(tex: &str, display: bool, raw_fallback: &str) -> Option<String> {
    if !bounded_math(tex) {
        return None;
    }
    let inner = safe_math(tex, display).unwrap_or_else(|| {
        let mut s = String::new();
        escape_html(raw_fallback, &mut s);
        s
    });
    let mut out = String::new();
    if display {
        out.push_str("<div class=\"math-block\" data-tex=\"");
        escape_html(tex, &mut out);
        out.push_str("\">");
        out.push_str(&inner);
        out.push_str("</div>");
    } else {
        out.push_str("<span class=\"math-inline\" data-tex=\"");
        escape_html(tex, &mut out);
        out.push_str("\">");
        out.push_str(&inner);
        out.push_str("</span>");
    }
    Some(out)
}

/// Produce HTML solely from trusted Markdown and built-in safe MDX constructs.
/// The output is safe to insert as HTML, provided later code does not append
/// untrusted raw fragments.
pub fn render(source: &str) -> String {
    render_with_remote_images(source, false)
}

/// Report whether a message has at least one valid HTTPS image destination.
pub fn has_remote_images(source: &str) -> bool {
    remote_image_count(source) > 0
}

pub fn remote_image_count(source: &str) -> usize {
    fn count_depth(source: &str, depth: usize) -> usize {
        if depth > MAX_RENDER_DEPTH {
            return 0;
        }
        let mut count = 0usize;
        for segment in split_blocks(source) {
            match segment {
                Segment::Mdx(block) => match block {
                    MdxBlock::Image { .. } => count += 1,
                    MdxBlock::Callout { body, .. }
                    | MdxBlock::Details { body, .. }
                    | MdxBlock::Card { body, .. } => count += count_depth(&body, depth + 1),
                    MdxBlock::Tabs(tabs) => {
                        for tab in tabs {
                            count += count_depth(&tab.body, depth + 1);
                        }
                    }
                    MdxBlock::MathBlock(_) | MdxBlock::Audio { .. } | MdxBlock::Video { .. } => {}
                },
                Segment::Markdown(md) => {
                    let (normalized, prefix, replacements) = preprocess_inline(md);
                    let mut in_code_block = false;
                    for event in Parser::new_ext(&normalized, markdown_options()) {
                        match event {
                            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
                            Event::End(TagEnd::CodeBlock) => in_code_block = false,
                            Event::Start(Tag::Image { dest_url, .. }) if https_image(&dest_url) => {
                                count += 1;
                            }
                            Event::Text(text) if !in_code_block => {
                                let mut rem = text.as_ref();
                                while let Some((_, end, idx)) = next_marker(rem, &prefix) {
                                    if matches!(
                                        replacements.get(idx),
                                        Some(InlineReplacement::Image { .. })
                                    ) {
                                        count += 1;
                                    }
                                    rem = &rem[end..];
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        count
    }
    count_depth(source, 0)
}

/// A media link from Markdown or MDX. No request is made by this parser.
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

fn push_media(
    candidate: RemoteMedia,
    seen: &mut BTreeSet<String>,
    result: &mut Vec<RemoteMedia>,
) -> bool {
    if seen.insert(candidate.url.clone()) {
        result.push(candidate);
        if result.len() >= 32 {
            return false;
        }
    }
    true
}

fn is_raw_container_open(html: &str) -> bool {
    let lower = html.trim_start().to_ascii_lowercase();
    ["<script", "<style", "<textarea", "<iframe"]
        .iter()
        .any(|prefix| {
            lower.starts_with(prefix)
                && lower
                    .as_bytes()
                    .get(prefix.len())
                    .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
        })
        && !lower.trim_end().ends_with("/>")
}

fn is_raw_container_close(html: &str) -> bool {
    let lower = html.trim_start().to_ascii_lowercase();
    ["</script", "</style", "</textarea", "</iframe"]
        .iter()
        .any(|prefix| {
            lower.starts_with(prefix)
                && lower
                    .as_bytes()
                    .get(prefix.len())
                    .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>')
        })
}

/// Find up to 32 distinct HTTPS audio/video links, literal HTML media tags
/// (including `<source>` child elements), or MDX `<Audio>`/`<Video>` components.
/// Media URLs are never auto-fetched by this renderer; a client may explicitly activate a player.
pub fn remote_media(source: &str) -> Vec<RemoteMedia> {
    fn collect_depth(
        source: &str,
        depth: usize,
        seen: &mut BTreeSet<String>,
        result: &mut Vec<RemoteMedia>,
    ) {
        if depth > MAX_RENDER_DEPTH || result.len() >= 32 {
            return;
        }
        for segment in split_blocks(source) {
            if result.len() >= 32 {
                break;
            }
            match segment {
                Segment::Mdx(block) => match block {
                    MdxBlock::Audio { url, .. } => {
                        if !push_media(
                            RemoteMedia {
                                url,
                                kind: MediaKind::Audio,
                            },
                            seen,
                            result,
                        ) {
                            break;
                        }
                    }
                    MdxBlock::Video { url, .. } => {
                        if !push_media(
                            RemoteMedia {
                                url,
                                kind: MediaKind::Video,
                            },
                            seen,
                            result,
                        ) {
                            break;
                        }
                    }
                    MdxBlock::Callout { body, .. }
                    | MdxBlock::Details { body, .. }
                    | MdxBlock::Card { body, .. } => {
                        collect_depth(&body, depth + 1, seen, result);
                    }
                    MdxBlock::Tabs(tabs) => {
                        for tab in tabs {
                            collect_depth(&tab.body, depth + 1, seen, result);
                            if result.len() >= 32 {
                                break;
                            }
                        }
                    }
                    MdxBlock::MathBlock(_) | MdxBlock::Image { .. } => {}
                },
                Segment::Markdown(md) => {
                    let (normalized, prefix, replacements) = preprocess_inline(md);
                    let mut in_code_block = false;
                    let mut raw_depth = 0usize;
                    let mut pending_inline_media: Option<MediaKind> = None;

                    for event in Parser::new_ext(&normalized, markdown_options()) {
                        if result.len() >= 32 {
                            break;
                        }
                        match event {
                            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
                            Event::End(TagEnd::CodeBlock) => in_code_block = false,
                            Event::Start(Tag::Link { dest_url, .. }) if raw_depth == 0 => {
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
                                    "mp3" | "m4a" | "wav" | "ogg" | "opus" | "flac" | "aac" => {
                                        MediaKind::Audio
                                    }
                                    "mp4" | "webm" | "mov" => MediaKind::Video,
                                    _ => continue,
                                };
                                if !push_media(
                                    RemoteMedia {
                                        url: value.to_owned(),
                                        kind,
                                    },
                                    seen,
                                    result,
                                ) {
                                    break;
                                }
                            }
                            Event::Text(text) if !in_code_block && raw_depth == 0 => {
                                let mut rem = text.as_ref();
                                while let Some((_, end, idx)) = next_marker(rem, &prefix) {
                                    let cand = match replacements.get(idx) {
                                        Some(InlineReplacement::Audio { url, .. }) => {
                                            Some(RemoteMedia {
                                                url: url.clone(),
                                                kind: MediaKind::Audio,
                                            })
                                        }
                                        Some(InlineReplacement::Video { url, .. }) => {
                                            Some(RemoteMedia {
                                                url: url.clone(),
                                                kind: MediaKind::Video,
                                            })
                                        }
                                        _ => None,
                                    };
                                    if let Some(c) = cand
                                        && !push_media(c, seen, result)
                                    {
                                        return;
                                    }
                                    rem = &rem[end..];
                                }
                            }
                            Event::Html(value) | Event::InlineHtml(value) => {
                                if is_raw_container_open(&value) {
                                    raw_depth += 1;
                                    pending_inline_media = None;
                                    continue;
                                }
                                if is_raw_container_close(&value) {
                                    raw_depth = raw_depth.saturating_sub(1);
                                    continue;
                                }
                                if raw_depth > 0 {
                                    continue;
                                }
                                if let Some(media) = literal_media_tag(&value) {
                                    pending_inline_media = None;
                                    if !push_media(media, seen, result) {
                                        break;
                                    }
                                } else if let Some(kind) = parse_inline_media_open_kind(&value) {
                                    pending_inline_media = Some(kind);
                                } else if let Some(kind) = pending_inline_media {
                                    if is_media_close_tag(&value, kind) {
                                        pending_inline_media = None;
                                    } else if let Some(url) = parse_source_tag_src(&value) {
                                        pending_inline_media = None;
                                        if !push_media(RemoteMedia { url, kind }, seen, result) {
                                            break;
                                        }
                                    }
                                }
                            }
                            Event::End(TagEnd::Paragraph) => {
                                pending_inline_media = None;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    collect_depth(source, 0, &mut seen, &mut result);
    result
}

/// Remote images are rendered only after explicit user consent. Their hosts
/// can observe the request and browser IP. All other images remain links.
pub fn render_with_remote_images(source: &str, allow: bool) -> String {
    render_with_remote_image_limit(source, if allow { 16 } else { 0 })
}

/// Render at most `limit` approved images; remaining images stay as links.
/// Generates a fresh per-render scope ID so footnotes and radio tabs do not collide
/// across multiple messages on the same page.
pub fn render_with_remote_image_limit(source: &str, limit: usize) -> String {
    let id = NEXT_RENDER_SCOPE.fetch_add(1, Ordering::Relaxed);
    let scope = format!("m{id}");
    render_scoped_with_remote_image_limit(source, limit, &scope)
}

/// Render Markdown + safe built-in MDX with an explicit caller-provided DOM `scope_id`
/// for footnotes and pure-CSS radio `<Tabs>`.
pub fn render_scoped_with_remote_image_limit(
    source: &str,
    limit: usize,
    scope_id: &str,
) -> String {
    let scope = sanitize_scope_id(scope_id);
    let mut ctx = RenderContext {
        scope: &scope,
        limit,
        image_count: 0,
        tabs_counter: 0,
        sub_block_counter: 0,
    };
    let mut output = String::new();
    render_blocks_html(source, &scope, 0, &mut ctx, &mut output);
    output
}

struct RenderContext<'a> {
    scope: &'a str,
    limit: usize,
    image_count: usize,
    tabs_counter: usize,
    sub_block_counter: usize,
}

fn callout_default_label(kind: &str) -> &'static str {
    match kind {
        "tip" => "Tip",
        "warning" => "Warning",
        "danger" => "Danger",
        "info" => "Info",
        _ => "Note",
    }
}

fn render_badge_html(variant: &str, text: &str) -> String {
    let mut out = String::with_capacity(64 + text.len());
    out.push_str("<span class=\"mdx-badge mdx-badge-");
    escape_html(variant, &mut out);
    out.push_str("\">");
    escape_html(text, &mut out);
    out.push_str("</span>");
    out
}

fn render_mdx_image_html(
    url: &str,
    alt: &str,
    caption: Option<&str>,
    inline: bool,
    ctx: &mut RenderContext<'_>,
) -> String {
    let show = ctx.image_count < ctx.limit && https_image(url);
    if show {
        ctx.image_count += 1;
    }
    let mut out = String::new();
    let wrapper = if inline { "span" } else { "figure" };
    if show {
        out.push('<');
        out.push_str(wrapper);
        out.push_str(" class=\"mdx-image\">");
        out.push_str(
            "<img loading=\"lazy\" referrerpolicy=\"no-referrer\" crossorigin=\"anonymous\" src=\"",
        );
        escape_html(url, &mut out);
        out.push_str("\" alt=\"");
        escape_html(alt, &mut out);
        out.push_str("\" />");
    } else {
        out.push('<');
        out.push_str(wrapper);
        out.push_str(" class=\"mdx-image mdx-image-blocked\"><a href=\"");
        escape_html(url, &mut out);
        out.push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">");
        escape_html(if alt.is_empty() { url } else { alt }, &mut out);
        out.push_str("</a>");
    }
    if let Some(cap) = caption {
        if inline {
            out.push_str("<span class=\"mdx-image-caption\">");
            escape_html(cap, &mut out);
            out.push_str("</span>");
        } else {
            out.push_str("<figcaption>");
            escape_html(cap, &mut out);
            out.push_str("</figcaption>");
        }
    }
    out.push_str("</");
    out.push_str(wrapper);
    out.push('>');
    if !inline {
        out.push('\n');
    }
    out
}

fn render_mdx_audio_html(url: &str, title: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("<div class=\"mdx-media mdx-audio\" data-media-kind=\"audio\" data-media-src=\"");
    escape_html(url, &mut out);
    out.push_str("\"><span class=\"mdx-media-title\">");
    escape_html(title.unwrap_or(url), &mut out);
    out.push_str(
        "</span><button type=\"button\" class=\"mdx-media-load\" data-media-kind=\"audio\" data-media-src=\"",
    );
    escape_html(url, &mut out);
    out.push_str("\">Load audio</button><a class=\"mdx-media-link\" href=\"");
    escape_html(url, &mut out);
    out.push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">Open audio</a></div>\n");
    out
}

fn render_mdx_video_html(url: &str, poster: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("<div class=\"mdx-media mdx-video\" data-media-kind=\"video\" data-media-src=\"");
    escape_html(url, &mut out);
    out.push('"');
    if let Some(poster) = poster {
        out.push_str(" data-media-poster=\"");
        escape_html(poster, &mut out);
        out.push('"');
    }
    out.push_str("><span class=\"mdx-media-title\">");
    escape_html(url, &mut out);
    out.push_str(
        "</span><button type=\"button\" class=\"mdx-media-load\" data-media-kind=\"video\" data-media-src=\"",
    );
    escape_html(url, &mut out);
    out.push_str("\">Load video</button><a class=\"mdx-media-link\" href=\"");
    escape_html(url, &mut out);
    out.push_str("\" rel=\"noopener noreferrer\" target=\"_blank\">Open video</a></div>\n");
    out
}

fn render_anchor_open(safe_url: &str, title: &str) -> String {
    let mut out = String::from("<a href=\"");
    escape_html(safe_url, &mut out);
    out.push('"');
    if !title.is_empty() {
        out.push_str(" title=\"");
        escape_html(title, &mut out);
        out.push('"');
    }
    if !safe_url.starts_with('#') {
        out.push_str(" rel=\"noopener noreferrer\" target=\"_blank\"");
    }
    out.push('>');
    out
}

fn render_code_block_html(lang: &str, code: &str) -> String {
    let mut out = String::with_capacity(code.len() + 192);
    out.push_str("<div class=\"code-block\" data-lang=\"");
    escape_html(lang, &mut out);
    out.push_str("\"><div class=\"code-header\"><span class=\"code-lang\">");
    escape_html(lang, &mut out);
    out.push_str(
        "</span><button type=\"button\" class=\"copy-code-btn\">Copy</button></div><pre><code",
    );
    if !lang.is_empty() {
        out.push_str(" class=\"language-");
        escape_html(lang, &mut out);
        out.push('"');
    }
    out.push('>');
    escape_html(code, &mut out);
    out.push_str("</code></pre></div>\n");
    out
}

fn render_blocks_html(
    source: &str,
    fn_scope: &str,
    depth: usize,
    ctx: &mut RenderContext<'_>,
    out: &mut String,
) {
    if depth > MAX_RENDER_DEPTH {
        out.push_str("<p>");
        escape_html(source, out);
        out.push_str("</p>\n");
        return;
    }

    for segment in split_blocks(source) {
        match segment {
            Segment::Markdown(md) => {
                render_markdown_segment_html(md, fn_scope, ctx, out);
            }
            Segment::Mdx(block) => match block {
                MdxBlock::Callout { kind, title, body } => {
                    out.push_str("<div class=\"mdx-callout mdx-callout-");
                    out.push_str(&kind);
                    out.push_str("\" data-callout-type=\"");
                    out.push_str(&kind);
                    out.push_str("\">\n<div class=\"mdx-callout-title\">");
                    escape_html(
                        title.as_deref().unwrap_or_else(|| callout_default_label(&kind)),
                        out,
                    );
                    out.push_str("</div>\n<div class=\"mdx-callout-body\">\n");
                    let sub_scope = next_sub_scope(ctx);
                    render_blocks_html(&body, &sub_scope, depth + 1, ctx, out);
                    out.push_str("</div>\n</div>\n");
                }
                MdxBlock::Tabs(tabs) => {
                    let tabs_idx = ctx.tabs_counter;
                    ctx.tabs_counter += 1;
                    let group_name = format!("mdx-tabs-{}-{}", ctx.scope, tabs_idx);
                    out.push_str("<div class=\"mdx-tabs\" data-tabs-scope=\"");
                    out.push_str(&group_name);
                    out.push_str("\">\n");
                    for (tab_idx, tab) in tabs.into_iter().enumerate() {
                        let tab_id = format!("mdx-tab-{}-{}-{}", ctx.scope, tabs_idx, tab_idx);
                        out.push_str("<input type=\"radio\" class=\"mdx-tab-radio\" name=\"");
                        out.push_str(&group_name);
                        out.push_str("\" id=\"");
                        out.push_str(&tab_id);
                        out.push('"');
                        if tab_idx == 0 {
                            out.push_str(" checked");
                        }
                        out.push_str(" />\n<label class=\"mdx-tab-label\" for=\"");
                        out.push_str(&tab_id);
                        out.push_str("\">");
                        escape_html(&tab.label, out);
                        out.push_str("</label>\n<div class=\"mdx-tab-panel\" data-tab-label=\"");
                        escape_html(&tab.label, out);
                        out.push_str("\">\n");
                        let sub_scope = next_sub_scope(ctx);
                        render_blocks_html(&tab.body, &sub_scope, depth + 1, ctx, out);
                        out.push_str("</div>\n");
                    }
                    out.push_str("</div>\n");
                }
                MdxBlock::Details {
                    summary,
                    open,
                    body,
                } => {
                    out.push_str("<details class=\"mdx-details\"");
                    if open {
                        out.push_str(" open");
                    }
                    out.push_str("><summary>");
                    escape_html(&summary, out);
                    out.push_str("</summary>\n<div class=\"mdx-details-body\">\n");
                    let sub_scope = next_sub_scope(ctx);
                    render_blocks_html(&body, &sub_scope, depth + 1, ctx, out);
                    out.push_str("</div>\n</details>\n");
                }
                MdxBlock::Card {
                    title,
                    subtitle,
                    body,
                } => {
                    out.push_str("<div class=\"mdx-card\">\n");
                    if !title.is_empty() || subtitle.is_some() {
                        out.push_str("<div class=\"mdx-card-header\">");
                        if !title.is_empty() {
                            out.push_str("<div class=\"mdx-card-title\">");
                            escape_html(&title, out);
                            out.push_str("</div>");
                        }
                        if let Some(sub) = subtitle {
                            out.push_str("<div class=\"mdx-card-subtitle\">");
                            escape_html(&sub, out);
                            out.push_str("</div>");
                        }
                        out.push_str("</div>\n");
                    }
                    out.push_str("<div class=\"mdx-card-body\">\n");
                    let sub_scope = next_sub_scope(ctx);
                    render_blocks_html(&body, &sub_scope, depth + 1, ctx, out);
                    out.push_str("</div>\n</div>\n");
                }
                MdxBlock::MathBlock(tex) => {
                    if let Some(html) = render_math_html(&tex, true, &tex) {
                        out.push_str(&html);
                        out.push('\n');
                    } else {
                        out.push_str("<p>");
                        escape_html(&tex, out);
                        out.push_str("</p>\n");
                    }
                }
                MdxBlock::Image { url, alt, caption } => {
                    out.push_str(&render_mdx_image_html(
                        &url,
                        &alt,
                        caption.as_deref(),
                        false,
                        ctx,
                    ));
                }
                MdxBlock::Audio { url, title } => {
                    out.push_str(&render_mdx_audio_html(&url, title.as_deref()));
                }
                MdxBlock::Video { url, poster } => {
                    out.push_str(&render_mdx_video_html(&url, poster.as_deref()));
                }
            },
        }
    }
}

fn next_sub_scope(ctx: &mut RenderContext<'_>) -> String {
    let idx = ctx.sub_block_counter;
    ctx.sub_block_counter += 1;
    format!("{}-b{idx}", ctx.scope)
}

#[derive(Debug, Clone)]
enum RichEvent<'a> {
    Std(Event<'a>),
    BlockHtml(String),
}

fn render_markdown_segment_html(
    source: &str,
    fn_scope: &str,
    ctx: &mut RenderContext<'_>,
    out: &mut String,
) {
    let (normalized, prefix, replacements) = preprocess_inline(source);
    let raw_events: Vec<Event<'_>> = Parser::new_ext(&normalized, markdown_options()).collect();
    let mut transformed: Vec<RichEvent<'_>> = Vec::with_capacity(raw_events.len());
    let mut link_depth = 0usize;
    let mut i = 0usize;

    while i < raw_events.len() {
        match &raw_events[i] {
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => Some(sanitize_code_lang(info)),
                    CodeBlockKind::Indented => None,
                };
                let mut code = String::new();
                i += 1;
                while i < raw_events.len() {
                    match &raw_events[i] {
                        Event::End(TagEnd::CodeBlock) => {
                            i += 1;
                            break;
                        }
                        Event::Text(t) => code.push_str(t),
                        _ => {}
                    }
                    i += 1;
                }
                if let Some(lang) = lang {
                    transformed.push(RichEvent::BlockHtml(render_code_block_html(&lang, &code)));
                } else {
                    transformed.push(RichEvent::Std(Event::Start(Tag::CodeBlock(
                        CodeBlockKind::Indented,
                    ))));
                    transformed.push(RichEvent::Std(Event::Text(code.into())));
                    transformed.push(RichEvent::Std(Event::End(TagEnd::CodeBlock)));
                }
                continue;
            }
            Event::Start(Tag::Link {
                dest_url, title, ..
            }) => {
                let safe_url = destination(dest_url);
                let anchor = render_anchor_open(safe_url.as_ref(), title.as_ref());
                transformed.push(RichEvent::Std(Event::Html(anchor.into())));
                link_depth += 1;
                i += 1;
                continue;
            }
            Event::End(TagEnd::Link) => {
                link_depth = link_depth.saturating_sub(1);
                transformed.push(RichEvent::Std(Event::Html("</a>".into())));
                i += 1;
                continue;
            }
            Event::Start(Tag::Image {
                dest_url, title, ..
            }) => {
                let dest = dest_url.as_ref().to_owned();
                let img_title = title.as_ref().to_owned();
                let mut inner = Vec::new();
                let mut img_depth = 1usize;
                i += 1;
                while i < raw_events.len() && img_depth > 0 {
                    match &raw_events[i] {
                        Event::Start(Tag::Image { .. }) => {
                            img_depth += 1;
                            inner.push(raw_events[i].clone());
                        }
                        Event::End(TagEnd::Image) => {
                            img_depth -= 1;
                            if img_depth > 0 {
                                inner.push(raw_events[i].clone());
                            }
                        }
                        other => inner.push(other.clone()),
                    }
                    i += 1;
                }
                let show = ctx.image_count < ctx.limit && https_image(&dest);
                if show {
                    ctx.image_count += 1;
                    let mut alt = String::new();
                    for ev in &inner {
                        match ev {
                            Event::Text(t) | Event::Code(t) => alt.push_str(t),
                            Event::SoftBreak | Event::HardBreak => alt.push(' '),
                            _ => {}
                        }
                    }
                    let mut img = String::from(
                        "<img loading=\"lazy\" referrerpolicy=\"no-referrer\" crossorigin=\"anonymous\" src=\"",
                    );
                    escape_html(&dest, &mut img);
                    img.push_str("\" alt=\"");
                    escape_html(&alt, &mut img);
                    img.push('"');
                    if !img_title.is_empty() {
                        img.push_str(" title=\"");
                        escape_html(&img_title, &mut img);
                        img.push('"');
                    }
                    img.push_str(" />");
                    transformed.push(RichEvent::Std(Event::Html(img.into())));
                } else {
                    let safe_url = destination(&dest);
                    if link_depth == 0 {
                        let open = render_anchor_open(safe_url.as_ref(), &img_title);
                        transformed.push(RichEvent::Std(Event::Html(open.into())));
                    }
                    for ev in inner {
                        match ev {
                            Event::Html(t) | Event::InlineHtml(t) => {
                                transformed.push(RichEvent::Std(Event::Text(t)));
                            }
                            other => transformed.push(RichEvent::Std(other)),
                        }
                    }
                    if link_depth == 0 {
                        transformed.push(RichEvent::Std(Event::Html("</a>".into())));
                    }
                }
                continue;
            }
            Event::Start(Tag::FootnoteDefinition(name)) => {
                let scoped = format!("fn-{fn_scope}-{}", sanitize_id_fragment(name));
                transformed.push(RichEvent::Std(Event::Start(Tag::FootnoteDefinition(
                    scoped.into(),
                ))));
            }
            Event::FootnoteReference(name) => {
                let scoped = format!("fn-{fn_scope}-{}", sanitize_id_fragment(name));
                transformed.push(RichEvent::Std(Event::FootnoteReference(scoped.into())));
            }
            Event::Start(Tag::BlockQuote(Some(kind))) => {
                transformed.push(RichEvent::Std(Event::Start(Tag::BlockQuote(Some(*kind)))));
                let label = match kind {
                    BlockQuoteKind::Note => "<p class=\"alert-label\">Note</p>",
                    BlockQuoteKind::Tip => "<p class=\"alert-label\">Tip</p>",
                    BlockQuoteKind::Important => "<p class=\"alert-label\">Important</p>",
                    BlockQuoteKind::Warning => "<p class=\"alert-label\">Warning</p>",
                    BlockQuoteKind::Caution => "<p class=\"alert-label\">Caution</p>",
                };
                transformed.push(RichEvent::Std(Event::Html(label.into())));
            }
            Event::Html(text) | Event::InlineHtml(text) => {
                transformed.push(RichEvent::Std(Event::Text(text.clone())));
            }
            Event::InlineMath(tex) => {
                let fallback = format!("${tex}$");
                if let Some(html) = render_math_html(tex, false, &fallback) {
                    transformed.push(RichEvent::Std(Event::Html(html.into())));
                } else {
                    transformed.push(RichEvent::Std(Event::Text(fallback.into())));
                }
            }
            Event::DisplayMath(tex) => {
                let fallback = format!("$${tex}$$");
                if let Some(html) = render_math_html(tex, true, &fallback) {
                    transformed.push(RichEvent::BlockHtml(html));
                } else {
                    transformed.push(RichEvent::Std(Event::Text(fallback.into())));
                }
            }
            Event::Text(text) => {
                let mut remaining = text.as_ref();
                while let Some((start, end, idx)) = next_marker(remaining, &prefix) {
                    if start > 0 {
                        transformed.push(RichEvent::Std(Event::Text(
                            remaining[..start].to_owned().into(),
                        )));
                    }
                    if let Some(rep) = replacements.get(idx) {
                        match rep {
                            InlineReplacement::InlineMath { tex, raw } => {
                                if let Some(html) = render_math_html(tex, false, raw) {
                                    transformed.push(RichEvent::Std(Event::Html(html.into())));
                                } else {
                                    transformed.push(RichEvent::Std(Event::Text(
                                        raw.clone().into(),
                                    )));
                                }
                            }
                            InlineReplacement::DisplayMath { tex, raw } => {
                                if let Some(html) = render_math_html(tex, true, raw) {
                                    transformed.push(RichEvent::BlockHtml(html));
                                } else {
                                    transformed.push(RichEvent::Std(Event::Text(
                                        raw.clone().into(),
                                    )));
                                }
                            }
                            InlineReplacement::Badge { variant, text } => {
                                transformed.push(RichEvent::Std(Event::Html(
                                    render_badge_html(variant, text).into(),
                                )));
                            }
                            InlineReplacement::Image { url, alt, caption } => {
                                let html = render_mdx_image_html(
                                    url,
                                    alt,
                                    caption.as_deref(),
                                    true,
                                    ctx,
                                );
                                transformed.push(RichEvent::Std(Event::Html(html.into())));
                            }
                            InlineReplacement::Audio { url, title } => {
                                transformed.push(RichEvent::BlockHtml(render_mdx_audio_html(
                                    url,
                                    title.as_deref(),
                                )));
                            }
                            InlineReplacement::Video { url, poster } => {
                                transformed.push(RichEvent::BlockHtml(render_mdx_video_html(
                                    url,
                                    poster.as_deref(),
                                )));
                            }
                        }
                    }
                    remaining = &remaining[end..];
                }
                if !remaining.is_empty() {
                    transformed.push(RichEvent::Std(Event::Text(remaining.to_owned().into())));
                }
            }
            other => transformed.push(RichEvent::Std(other.clone())),
        }
        i += 1;
    }

    // Split paragraphs around any `BlockHtml` items (`div.math-block`, `div.mdx-media`, etc.)
    // so flow elements are never wrapped inside `<p>...</p>`.
    let mut final_events: Vec<Event<'_>> = Vec::with_capacity(transformed.len());
    let mut k = 0usize;
    while k < transformed.len() {
        if matches!(transformed[k], RichEvent::Std(Event::Start(Tag::Paragraph))) {
            let mut end = k + 1;
            let mut has_block = false;
            while end < transformed.len() {
                match &transformed[end] {
                    RichEvent::Std(Event::End(TagEnd::Paragraph)) => break,
                    RichEvent::BlockHtml(_) => has_block = true,
                    _ => {}
                }
                end += 1;
            }
            if has_block && end < transformed.len() {
                let mut pending_inline: Vec<Event<'_>> = Vec::new();
                for item in &transformed[k + 1..end] {
                    match item {
                        RichEvent::Std(ev) => pending_inline.push(ev.clone()),
                        RichEvent::BlockHtml(html) => {
                            flush_non_empty_paragraph(&mut pending_inline, &mut final_events);
                            final_events.push(Event::Html(CowStr::from(format!("{html}\n"))));
                        }
                    }
                }
                flush_non_empty_paragraph(&mut pending_inline, &mut final_events);
                k = end + 1;
                continue;
            }
        }
        match &transformed[k] {
            RichEvent::Std(ev) => final_events.push(ev.clone()),
            RichEvent::BlockHtml(html) => {
                final_events.push(Event::Html(CowStr::from(html.clone())));
            }
        }
        k += 1;
    }

    html::push_html(out, final_events.into_iter());
}

fn flush_non_empty_paragraph<'a>(
    pending: &mut Vec<Event<'a>>,
    out: &mut Vec<Event<'a>>,
) {
    let has_content = pending.iter().any(|ev| match ev {
        Event::Text(t) => !t.trim().is_empty(),
        Event::SoftBreak => false,
        _ => true,
    });
    if has_content {
        out.push(Event::Start(Tag::Paragraph));
        out.append(pending);
        out.push(Event::End(TagEnd::Paragraph));
    } else {
        pending.clear();
    }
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
            "> [!NOTE]\n> Useful <script>bad</script>\n\nTerm\n: definition\n\n^super^, ~sub~, and ~~deleted~~",
        );
        assert!(output.contains("markdown-alert-note"), "{output}");
        assert!(
            output.contains("<p class=\"alert-label\">Note</p>"),
            "{output}"
        );
        assert!(output.contains("<dl>"), "{output}");
        assert!(output.contains("<sup>super</sup>"), "{output}");
        assert!(output.contains("<sub>sub</sub>"), "{output}");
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
        assert!(html.contains("rel=\"noopener noreferrer\" target=\"_blank\""));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn external_links_receive_rel_and_target_blank_while_fragments_do_not() {
        let html = render("[ext](https://example.test/page) [local](#section) [blocked](javascript:alert(1))");
        assert!(
            html.contains(
                "<a href=\"https://example.test/page\" rel=\"noopener noreferrer\" target=\"_blank\">ext</a>"
            ),
            "{html}"
        );
        assert!(html.contains("<a href=\"#section\">local</a>"), "{html}");
        assert!(html.contains("<a href=\"#blocked-link\">blocked</a>"), "{html}");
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
    fn mdx_image_respects_remote_image_limit_and_consent() {
        let src = r#"<Image src="https://cdn.example/pic.png" alt="Diagram" caption="Figure 1" />"#;
        assert_eq!(remote_image_count(src), 1);
        assert!(has_remote_images(src));
        let blocked = render(src);
        assert!(!blocked.contains("<img"), "{blocked}");
        assert!(blocked.contains("<a href=\"https://cdn.example/pic.png\" rel=\"noopener noreferrer\" target=\"_blank\">Diagram</a>"), "{blocked}");
        assert!(blocked.contains("<figcaption>Figure 1</figcaption>"), "{blocked}");

        let allowed = render_with_remote_image_limit(src, 1);
        assert!(allowed.contains("<img loading=\"lazy\" referrerpolicy=\"no-referrer\" crossorigin=\"anonymous\" src=\"https://cdn.example/pic.png\" alt=\"Diagram\" />"), "{allowed}");
        assert!(allowed.contains("<figcaption>Figure 1</figcaption>"), "{allowed}");

        // Shared budget across Markdown images and MDX <Image> inside <Callout>
        let mixed = "![md](https://cdn.example/1.png)\n\n<Callout type=\"info\">\n<Image src=\"https://cdn.example/2.png\" alt=\"Two\" />\n</Callout>";
        assert_eq!(remote_image_count(mixed), 2);
        let one_only = render_with_remote_image_limit(mixed, 1);
        assert_eq!(one_only.matches("<img ").count(), 1, "{one_only}");
        assert!(one_only.contains("<a href=\"https://cdn.example/2.png\""), "{one_only}");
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
    fn literal_media_tag_supports_signed_ampersand_urls_case_insensitivity_and_source_children() {
        // Signed query URLs with `&` must succeed
        let signed = literal_media_tag(
            "<AUDIO controls src=\"https://cdn.example/track.mp3?Expires=1700000000&Signature=abc123&Key-Pair-Id=K1\"></AUDIO>",
        )
        .expect("signed audio URL should be accepted");
        assert_eq!(signed.kind, MediaKind::Audio);
        assert_eq!(
            signed.url,
            "https://cdn.example/track.mp3?Expires=1700000000&Signature=abc123&Key-Pair-Id=K1"
        );

        // Case-insensitive <Video> and <source> child elements
        let video = literal_media_tag(
            "<Video controls poster=\"https://cdn.example/p.jpg\">\n  <SOURCE src=\"https://cdn.example/v.mp4?a=1&b=2\" type=\"video/mp4\" />\n</Video>",
        )
        .expect("Video with <source> child should be extracted");
        assert_eq!(video.kind, MediaKind::Video);
        assert_eq!(video.url, "https://cdn.example/v.mp4?a=1&b=2");

        // Inline single-line <audio><source src="..."></audio> inside a paragraph
        let inline_doc = "Listen: <audio controls><source src=\"https://cdn.example/inline.mp3?x=1&y=2\"></audio>";
        let found = remote_media(inline_doc);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, MediaKind::Audio);
        assert_eq!(found[0].url, "https://cdn.example/inline.mp3?x=1&y=2");

        // MDX <Audio> and <Video> extract into remote_media AND render safely without <audio>/<video>
        let mdx = "<Audio src=\"https://cdn.example/a.mp3?t=1&s=2\" title=\"Episode 1\" />\n\n<Video src=\"https://cdn.example/v.mp4?t=1&s=2\" poster=\"https://cdn.example/p.jpg\" />";
        let mdx_media = remote_media(mdx);
        assert_eq!(mdx_media.len(), 2, "{mdx_media:?}");
        assert_eq!(mdx_media[0].kind, MediaKind::Audio);
        assert_eq!(mdx_media[1].kind, MediaKind::Video);
        let html = render(mdx);
        assert!(!html.contains("<audio"), "{html}");
        assert!(!html.contains("<video"), "{html}");
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("class=\"mdx-media mdx-audio\""), "{html}");
        assert!(html.contains("class=\"mdx-media mdx-video\""), "{html}");
        assert!(html.contains("data-media-src=\"https://cdn.example/a.mp3?t=1&amp;s=2\""), "{html}");
        assert!(html.contains("data-media-poster=\"https://cdn.example/p.jpg\""), "{html}");
        assert!(html.contains("class=\"mdx-media-load\""), "{html}");
    }

    #[test]
    fn math_is_converted_without_executing_untrusted_markup() {
        let output = render(r"Inline $\frac{a}{b}$ and $$x^2$$. ` $x$ `");
        assert!(output.contains("<mfrac>"), "{output}");
        assert!(output.contains("<msup>"), "{output}");
        assert!(output.contains("display=\"inline\""));
        assert!(output.contains("display=\"block\""));
        assert!(output.contains("class=\"math-inline\" data-tex=\"\\frac{a}{b}\""), "{output}");
        assert!(output.contains("class=\"math-block\" data-tex=\"x^2\""), "{output}");
        assert!(output.contains("<code>$x$</code>"));

        let malicious = render(r"$\text{</mtext><script>alert(1)</script><mtext>}$");
        assert!(!malicious.contains("<script>"), "{malicious}");
        assert!(!malicious.contains("<img"));

        // Lifted limits: 65 macros and multi-KiB formulas succeed, >512 macros or >16 KiB are rejected
        let within_lifted = format!(
            "${}$",
            (0..65).map(|_| "\\alpha").collect::<Vec<_>>().join("+")
        );
        assert!(render(&within_lifted).contains("<math "), "{within_lifted}");
        let over_macros = format!("${}$", "{".repeat(513));
        assert!(!render(&over_macros).contains("<math"));
        assert!(!render(&over_macros).contains("data-tex="));
        let large_within = format!("\\[{}\\]", "x+".repeat(2000) + "x");
        assert!(render(&large_within).contains("<math "), "large within 16 KiB failed");
        let over_bytes = format!("\\[{}\\]", "x".repeat(16 * 1024 + 1));
        assert!(!render(&over_bytes).contains("<math"));
        assert!(!render(&over_bytes).contains("data-tex="));
    }

    #[test]
    fn preserves_data_tex_for_cases_aligned_and_mdx_math() {
        let cases_doc = r"$$\begin{cases} x & x > 0 \\ -x & x \le 0 \end{cases}$$";
        let html = render(cases_doc);
        assert!(html.contains("<div class=\"math-block\" data-tex=\"\\begin{cases} x &amp; x &gt; 0 \\\\ -x &amp; x \\le 0 \\end{cases}\">"), "{html}");
        assert!(!html.contains("<p><div"), "{html}");

        let aligned_doc = r"\[\begin{aligned} a &= b + c \\ d &= e \end{aligned}\]";
        let html2 = render(aligned_doc);
        assert!(html2.contains("<div class=\"math-block\" data-tex=\"\\begin{aligned} a &amp;= b + c \\\\ d &amp;= e \\end{aligned}\">"), "{html2}");

        let mdx_math = "<Math>x < y</Math>\n\n<Math block>\n\\frac{1}{2}\n</Math>";
        let html3 = render(mdx_math);
        assert!(html3.contains("<span class=\"math-inline\" data-tex=\"x &lt; y\">"), "{html3}");
        assert!(html3.contains("<div class=\"math-block\" data-tex=\"\\frac{1}{2}\">"), "{html3}");
        assert!(html3.contains("<mfrac>"), "{html3}");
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
        let collision = render(r"CHATMDXMARKER0END \(x\)");
        assert!(collision.contains("CHATMDXMARKER0END"));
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

    #[test]
    fn renders_all_safe_mdx_components_and_css_radio_tabs() {
        let mdx = r#"
<Callout type="warning" title="Heads Up">
Check **bold** and <Badge variant="danger">Critical</Badge>.
</Callout>

<Tabs>
  <Tab label="Rust">
    ```rust
    fn main() {}
    ```
  </Tab>
  <Tab label="Python">
    Print `hello`.
  </Tab>
</Tabs>

<Details summary="Expand me">
Hidden **content** inside details.
</Details>

<Card title="Model Card" subtitle="v1.0">
Fast and safe.
</Card>
"#;
        let html1 = render_scoped_with_remote_image_limit(mdx, 0, "msg-1");
        let html2 = render_scoped_with_remote_image_limit(mdx, 0, "msg-2");

        assert!(html1.contains("class=\"mdx-callout mdx-callout-warning\""), "{html1}");
        assert!(html1.contains("<div class=\"mdx-callout-title\">Heads Up</div>"), "{html1}");
        assert!(html1.contains("<span class=\"mdx-badge mdx-badge-danger\">Critical</span>"), "{html1}");

        // Pure CSS radio tabs with zero JS and unique scoped names/ids
        assert!(!html1.contains("<script"), "{html1}");
        assert!(html1.contains("<input type=\"radio\" class=\"mdx-tab-radio\" name=\"mdx-tabs-msg-1-0\" id=\"mdx-tab-msg-1-0-0\" checked />"), "{html1}");
        assert!(html1.contains("<label class=\"mdx-tab-label\" for=\"mdx-tab-msg-1-0-0\">Rust</label>"), "{html1}");
        assert!(html1.contains("<input type=\"radio\" class=\"mdx-tab-radio\" name=\"mdx-tabs-msg-1-0\" id=\"mdx-tab-msg-1-0-1\" />"), "{html1}");
        assert!(html1.contains("<label class=\"mdx-tab-label\" for=\"mdx-tab-msg-1-0-1\">Python</label>"), "{html1}");
        assert!(html1.contains("<div class=\"code-block\" data-lang=\"rust\">"), "{html1}");
        assert!(html2.contains("name=\"mdx-tabs-msg-2-0\""), "{html2}");
        assert!(!html2.contains("msg-1"), "{html2}");

        assert!(html1.contains("<details class=\"mdx-details\"><summary>Expand me</summary>"), "{html1}");
        assert!(html1.contains("<div class=\"mdx-card-title\">Model Card</div>"), "{html1}");
        assert!(html1.contains("<div class=\"mdx-card-subtitle\">v1.0</div>"), "{html1}");
    }

    #[test]
    fn escapes_xss_unknown_jsx_event_handlers_and_mdx_inside_code() {
        let nasty = r#"
<CustomWidget onClick={alert(1)} foo="bar">hello</CustomWidget>

<Callout type="tip" onclick="alert(1)" onmouseover="evil()" title="Safe <script>x</script>">
Body <img src=x onerror=alert(1)>
</Callout>

<Details summary="More" ontoggle="alert(1)">
<Badge variant="info"><script>alert(1)</script></Badge>
</Details>

<Image src="javascript:alert(1)" alt="evil" />
<Audio src={dangerous} />

```mdx
<Callout type="danger">Not rendered</Callout>
<Image src="https://cdn.example/in-code.png" />
<Audio src="https://cdn.example/in-code.mp3" />
```

    <Card title="Indented">Not rendered</Card>
"#;
        let html = render(nasty);
        assert!(!html.contains("<CustomWidget"), "{html}");
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("<img"), "{html}");
        assert!(!html.contains("onclick="), "{html}");
        assert!(!html.contains("onmouseover="), "{html}");
        assert!(!html.contains("ontoggle="), "{html}");
        assert!(!html.contains("<Image"), "{html}");
        assert!(!html.contains("<Audio"), "{html}");
        assert!(!html.contains("href=\"javascript:"), "{html}");
        assert!(html.contains("&lt;Image src=\"javascript:alert(1)\""), "{html}");
        assert!(html.contains("&lt;Audio src={dangerous} /&gt;"), "{html}");
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"), "{html}");
        assert!(html.contains("<span class=\"mdx-badge mdx-badge-info\">&lt;script&gt;alert(1)&lt;/script&gt;</span>"), "{html}");
        assert!(html.contains("&lt;CustomWidget"), "{html}");
        assert!(html.contains("class=\"mdx-callout mdx-callout-tip\""), "{html}");
        assert!(html.contains("&lt;script&gt;x&lt;/script&gt;"), "{html}");
        assert_eq!(remote_image_count(nasty), 0);
        assert!(remote_media(nasty).is_empty());
        // Only the safe Callout and Details should render as MDX, not the ones inside code blocks
        assert_eq!(html.matches("class=\"mdx-callout ").count(), 1, "{html}");
        assert!(!html.contains("class=\"mdx-card\""), "{html}");
    }

    #[test]
    fn nested_mdx_and_closing_tags_inside_fenced_code_work_cleanly() {
        let md = r#"
<Callout type="info" title="Nested">
```html
</Callout>
```
Still inside callout!
</Callout>

<Callout type="note">Unclosed callout stays escaped text
"#;
        let html = render(md);
        assert_eq!(html.matches("class=\"mdx-callout ").count(), 1, "{html}");
        assert!(html.contains("Still inside callout!"), "{html}");
        assert!(html.contains("&lt;/Callout&gt;"), "{html}");
        assert!(html.contains("&lt;Callout type=\"note\"&gt;Unclosed callout"), "{html}");
    }

    #[test]
    fn fenced_code_blocks_wrap_and_sanitize_language_tag() {
        let md = "```rust,no_run\nlet a = \"<script>\";\n```\n\n```rust\" onclick=\"alert(1)\nlet x = 1;\n```\n\n```\nplain\n```";
        let html = render(md);
        assert!(html.contains("<div class=\"code-block\" data-lang=\"rust\"><div class=\"code-header\"><span class=\"code-lang\">rust</span><button type=\"button\" class=\"copy-code-btn\">Copy</button></div><pre><code class=\"language-rust\">let a = &quot;&lt;script&gt;&quot;;\n</code></pre></div>"), "{html}");
        assert!(!html.contains("onclick"), "{html}");
        assert!(html.contains("<div class=\"code-block\" data-lang=\"\"><div class=\"code-header\"><span class=\"code-lang\"></span><button type=\"button\" class=\"copy-code-btn\">Copy</button></div><pre><code>plain\n</code></pre></div>"), "{html}");
    }

    #[test]
    fn footnotes_are_scoped_per_render_and_per_explicit_scope() {
        let md = "Text with footnote[^1].\n\n[^1]: Note body.";
        let a = render_scoped_with_remote_image_limit(md, 0, "msgA");
        let b = render_scoped_with_remote_image_limit(md, 0, "msgB");
        assert!(a.contains("href=\"#fn-msgA-1\""), "{a}");
        assert!(a.contains("id=\"fn-msgA-1\""), "{a}");
        assert!(b.contains("href=\"#fn-msgB-1\""), "{b}");
        assert!(b.contains("id=\"fn-msgB-1\""), "{b}");
        assert!(!a.contains("msgB"));

        // Default render() also produces unique scopes per render call
        let r1 = render(md);
        let r2 = render(md);
        assert_ne!(r1, r2);
    }

    #[test]
    fn parse_blocks_produces_complete_ast_for_markdown_and_mdx() {
        let doc = r#"# Heading 1

Hello **bold**, *italic*, ~~strike~~, `code`, ~sub~, ^sup^, $\frac{a}{b}$, [link](https://example.test/p), <Badge variant="info">New</Badge>.  
Next line.

> Simple quote

> [!WARNING]
> Be careful

- [x] Done
- [ ] Todo
  1. Nested ordered

| Col1 | Col2 |
| ---- | ---- |
| val1 | val2 |

```rust
let x = 1;
```

$$\begin{cases} x & x > 0 \\ -x & x \le 0 \end{cases}$$

<Callout type="danger" title="Alert">
Inside callout.
</Callout>

<Tabs>
  <Tab label="First">Tab 1 body</Tab>
  <Tab label="Second">Tab 2 body</Tab>
</Tabs>

<Details summary="More">Hidden text</Details>

<Card title="Title" subtitle="Sub">Card body</Card>

<Image src="https://cdn.example/pic.png" alt="Pic" caption="Cap" />

<Audio src="https://cdn.example/a.mp3?x=1&y=2" title="Song" />

<Video src="https://cdn.example/v.mp4" poster="https://cdn.example/p.jpg" />

---
"#;
        let blocks = parse_blocks(doc);
        assert!(matches!(
            &blocks[0],
            RichBlock::Heading { level: 1, spans }
                if matches!(&spans[0], InlineSpan::Text(t) if t == "Heading 1")
        ));
        assert!(matches!(&blocks[1], RichBlock::Paragraph(spans) if
            spans.iter().any(|s| matches!(s, InlineSpan::Bold(_)))
            && spans.iter().any(|s| matches!(s, InlineSpan::Italic(_)))
            && spans.iter().any(|s| matches!(s, InlineSpan::Strike(_)))
            && spans.iter().any(|s| matches!(s, InlineSpan::Code(c) if c == "code"))
            && spans.iter().any(|s| matches!(s, InlineSpan::Subscript(sub) if sub == "sub"))
            && spans.iter().any(|s| matches!(s, InlineSpan::Superscript(sup) if sup == "sup"))
            && spans.iter().any(|s| matches!(s, InlineSpan::Math(m) if m == r"\frac{a}{b}"))
            && spans.iter().any(|s| matches!(s, InlineSpan::Link { text, url } if text == "link" && url == "https://example.test/p"))
            && spans.iter().any(|s| matches!(s, InlineSpan::Badge { variant, text } if variant == "info" && text == "New"))
            && spans.iter().any(|s| matches!(s, InlineSpan::Break))
        ));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::BlockQuote(_))));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Callout { kind, title: None, .. } if kind == "warning")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::List { ordered: false, items, .. } if items.len() == 2 && items[0].checked == Some(true) && items[1].checked == Some(false))));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Table { headers, rows } if headers.len() == 2 && rows.len() == 1)));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::CodeBlock { language: Some(l), code } if l == "rust" && code == "let x = 1;")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::MathBlock(m) if m.contains(r"\begin{cases}"))));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Callout { kind, title: Some(t), .. } if kind == "danger" && t == "Alert")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Tabs(tabs) if tabs.len() == 2 && tabs[0].label == "First")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Details { summary, .. } if summary == "More")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Card { title, subtitle: Some(s), .. } if title == "Title" && s == "Sub")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Image { url, alt, caption: Some(c) } if url == "https://cdn.example/pic.png" && alt == "Pic" && c == "Cap")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Audio { url, title: Some(t) } if url == "https://cdn.example/a.mp3?x=1&y=2" && t == "Song")));
        assert!(blocks.iter().any(|b| matches!(b, RichBlock::Video { url, poster: Some(p) } if url == "https://cdn.example/v.mp4" && p == "https://cdn.example/p.jpg")));
        assert!(matches!(blocks.last(), Some(RichBlock::Rule)));
    }
}
