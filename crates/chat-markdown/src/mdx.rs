//! Safe built-in MDX component parser, preprocessor, and attribute sanitizer.
//! No arbitrary JSX/JS is ever executed; unknown tags and malformed expressions
//! remain safely escaped as plain text.

use std::collections::BTreeSet;
use std::ops::Range;

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag};

use crate::{MediaKind, RemoteMedia};

pub(crate) const MAX_MATH_BYTES: usize = 16 * 1024;
pub(crate) const MAX_MATH_MACROS: usize = 512;
const MAX_MDX_DEPTH: usize = 16;
const MAX_TABS_PER_GROUP: usize = 64;
const MAX_INLINE_REPLACEMENTS: usize = 1024;
const MAX_BADGE_BYTES: usize = 512;

pub(crate) fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_DEFINITION_LIST
        | Options::ENABLE_SUPERSCRIPT
        | Options::ENABLE_SUBSCRIPT
}

pub(crate) fn destination(value: &str) -> CowStr<'_> {
    if value.len() > 8192
        || value.trim() != value
        || value.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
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

pub(crate) fn https_image(value: &str) -> bool {
    destination(value).as_ref() == value
        && url::Url::parse(value).is_ok_and(|url| url.scheme() == "https")
}

/// Reject HTML character references (`&amp;`, `&#38;`, `&#x26;`) while allowing
/// raw `&` query-parameter separators inside signed `https://` URLs.
pub(crate) fn contains_html_entity(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &bytes[i + 1..];
            if let Some(semi) = rest.iter().take(34).position(|&b| b == b';') {
                let body = &rest[..semi];
                if !body.is_empty() {
                    if body[0] == b'#' {
                        let digits = &body[1..];
                        let valid_num = if digits.first().is_some_and(|&b| b == b'x' || b == b'X') {
                            digits.len() > 1 && digits[1..].iter().all(u8::is_ascii_hexdigit)
                        } else {
                            !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
                        };
                        if valid_num {
                            return true;
                        }
                    } else if body[0].is_ascii_alphabetic()
                        && body.iter().all(u8::is_ascii_alphanumeric)
                    {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

pub(crate) fn is_valid_media_url(value: &str) -> bool {
    https_image(value) && !contains_html_entity(value)
}

pub(crate) fn bounded_math(source: &str) -> bool {
    source.len() <= MAX_MATH_BYTES
        && source
            .chars()
            .filter(|ch| *ch == '{' || *ch == '\\')
            .count()
            <= MAX_MATH_MACROS
}

pub(crate) fn escape_html(text: &str, output: &mut String) {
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

pub(crate) fn sanitize_code_lang(info: &str) -> String {
    let token = info
        .trim()
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .next()
        .unwrap_or("");
    if token.is_empty()
        || token.len() > 32
        || !token.bytes().enumerate().all(|(i, b)| {
            if i == 0 {
                b.is_ascii_alphanumeric()
            } else {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'#' | b'.')
            }
        })
    {
        String::new()
    } else {
        token.to_ascii_lowercase()
    }
}

pub(crate) fn sanitize_scope_id(scope: &str) -> String {
    let mut out = String::with_capacity(scope.len().min(64));
    for ch in scope.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "scope".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn sanitize_id_fragment(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(128));
    for b in name.bytes() {
        if out.len() >= 120 {
            break;
        }
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "_{b:02x}");
        }
    }
    if out.is_empty() {
        "fn".to_owned()
    } else {
        out
    }
}

fn sanitize_callout_kind(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("tip") => "tip".to_owned(),
        Some("warning") => "warning".to_owned(),
        Some("danger") => "danger".to_owned(),
        Some("info") => "info".to_owned(),
        _ => "note".to_owned(),
    }
}

fn sanitize_badge_variant(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "default".to_owned();
    };
    let clean: String = raw
        .trim()
        .chars()
        .take(32)
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.is_empty() {
        "default".to_owned()
    } else {
        clean
    }
}

#[derive(Debug)]
struct TagHeader<'a> {
    attrs: Vec<(&'a str, Option<&'a str>)>,
    self_closing: bool,
    end: usize,
}

/// Parse attributes starting right after `<TagName`.
/// Refuses unquoted values, `{expr}` JSX bindings, newlines inside values, and malformed tokens.
fn parse_tag_header(input: &str) -> Option<TagHeader<'_>> {
    let first = input.chars().next()?;
    if !(first.is_ascii_whitespace() || first == '>' || first == '/') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut attrs = Vec::new();
    let mut seen_names = BTreeSet::new();

    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        if bytes[pos] == b'>' {
            return Some(TagHeader {
                attrs,
                self_closing: false,
                end: pos + 1,
            });
        }
        if input[pos..].starts_with("/>") {
            return Some(TagHeader {
                attrs,
                self_closing: true,
                end: pos + 2,
            });
        }
        let name_start = pos;
        while pos < bytes.len()
            && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'-' | b'_' | b':'))
        {
            pos += 1;
        }
        if pos == name_start {
            return None;
        }
        let name = &input[name_start..pos];
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b'=' {
            pos += 1;
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            let quote = *bytes.get(pos)?;
            if quote != b'"' && quote != b'\'' {
                return None;
            }
            pos += 1;
            let val_start = pos;
            while pos < bytes.len() && bytes[pos] != quote {
                if matches!(bytes[pos], b'\n' | b'\r' | b'\0') {
                    return None;
                }
                pos += 1;
            }
            if pos >= bytes.len() {
                return None;
            }
            let val = &input[val_start..pos];
            pos += 1;
            let lower = name.to_ascii_lowercase();
            if !seen_names.insert(lower) {
                return None;
            }
            attrs.push((name, Some(val)));
        } else {
            let lower = name.to_ascii_lowercase();
            if lower == "src" || !seen_names.insert(lower) {
                return None;
            }
            attrs.push((name, None));
        }
    }
}

fn attr_value<'a>(header: &TagHeader<'a>, target: &str) -> Option<&'a str> {
    header
        .attrs
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(target))
        .and_then(|(_, val)| *val)
}

fn has_bool_attr(header: &TagHeader<'_>, target: &str) -> bool {
    header.attrs.iter().any(|(name, val)| {
        name.eq_ignore_ascii_case(target)
            && match val {
                None => true,
                Some(v) => v.eq_ignore_ascii_case("true") || v.is_empty(),
            }
    })
}

fn extract_source_child_url(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'<'
            && body[pos..].len() >= 7
            && body[pos..pos + 7].eq_ignore_ascii_case("<source")
            && let Some(header) = parse_tag_header(&body[pos + 7..])
        {
            if let Some(src) = attr_value(&header, "src")
                && is_valid_media_url(src)
            {
                return Some(src.to_owned());
            }
            pos += 7 + header.end;
            continue;
        }
        pos += 1;
    }
    None
}

fn match_closing_tag_at(slice: &str, tag_name: &str, case_insensitive: bool) -> Option<usize> {
    if !slice.starts_with("</") {
        return None;
    }
    let after_slash = &slice[2..];
    if after_slash.len() <= tag_name.len() {
        return None;
    }
    let name_part = &after_slash[..tag_name.len()];
    let matches_name = if case_insensitive {
        name_part.eq_ignore_ascii_case(tag_name)
    } else {
        name_part == tag_name
    };
    if !matches_name {
        return None;
    }
    let rest = &after_slash[tag_name.len()..];
    let ws = rest
        .bytes()
        .take_while(|b| b.is_ascii_whitespace())
        .count();
    if rest.as_bytes().get(ws) == Some(&b'>') {
        Some(2 + tag_name.len() + ws + 1)
    } else {
        None
    }
}

/// Recognize literal `<audio>` / `<video>` (case-insensitive) with either a `src`
/// attribute or a `<source src="https://...">` child element. Allows `&` query
/// parameters while refusing HTML entities, `{expr}` bindings, and non-HTTPS URLs.
pub(crate) fn literal_media_tag(input: &str) -> Option<RemoteMedia> {
    let trimmed = input.trim_start();
    if trimmed.len() < 6 {
        return None;
    }
    let (kind, tag_name, rest) = if trimmed[..6].eq_ignore_ascii_case("<audio") {
        (MediaKind::Audio, "audio", &trimmed[6..])
    } else if trimmed[..6].eq_ignore_ascii_case("<video") {
        (MediaKind::Video, "video", &trimmed[6..])
    } else {
        return None;
    };
    let header = parse_tag_header(rest)?;
    if let Some(src) = attr_value(&header, "src") {
        return is_valid_media_url(src).then(|| RemoteMedia {
            url: src.to_owned(),
            kind,
        });
    }
    if header.self_closing {
        return None;
    }
    let body = &rest[header.end..];
    let body_end = find_case_insensitive_closing(body, tag_name).unwrap_or(body.len());
    let url = extract_source_child_url(&body[..body_end])?;
    Some(RemoteMedia { url, kind })
}

fn find_case_insensitive_closing(body: &str, tag_name: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'<' && match_closing_tag_at(&body[pos..], tag_name, true).is_some() {
            return Some(pos);
        }
        pos += 1;
    }
    None
}

pub(crate) fn parse_inline_media_open_kind(tag: &str) -> Option<MediaKind> {
    let trimmed = tag.trim_start();
    if trimmed.len() < 6 {
        return None;
    }
    let (kind, rest) = if trimmed[..6].eq_ignore_ascii_case("<audio") {
        (MediaKind::Audio, &trimmed[6..])
    } else if trimmed[..6].eq_ignore_ascii_case("<video") {
        (MediaKind::Video, &trimmed[6..])
    } else {
        return None;
    };
    let header = parse_tag_header(rest)?;
    if header.self_closing || attr_value(&header, "src").is_some() {
        return None;
    }
    Some(kind)
}

pub(crate) fn is_media_close_tag(tag: &str, kind: MediaKind) -> bool {
    let target = match kind {
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
    };
    match_closing_tag_at(tag.trim_start(), target, true).is_some()
}

pub(crate) fn parse_source_tag_src(tag: &str) -> Option<String> {
    let trimmed = tag.trim_start();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("<source") {
        return None;
    }
    let header = parse_tag_header(&trimmed[7..])?;
    let src = attr_value(&header, "src")?;
    is_valid_media_url(src).then(|| src.to_owned())
}

fn check_fence_line(line: &str) -> Option<(u8, usize)> {
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    let rest = &line[spaces..];
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    if first == b'`' && rest[len..].bytes().any(|b| b == b'`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_fence_line(line: &str, fchar: u8, flen: usize) -> bool {
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    let rest = &line[spaces..];
    let len = rest.bytes().take_while(|&b| b == fchar).count();
    len >= flen && rest[len..].trim_matches(|c: char| c.is_ascii_whitespace()).is_empty()
}

fn find_matching_closing_tag(body: &str, tag_name: &str) -> Option<(usize, usize)> {
    if tag_name == "Math" {
        let bytes = body.as_bytes();
        let limit = bytes.len().min(MAX_MATH_BYTES + 16);
        let mut pos = 0usize;
        while pos < limit {
            if bytes[pos] == b'<'
                && let Some(clen) = match_closing_tag_at(&body[pos..], "Math", false)
            {
                if pos <= MAX_MATH_BYTES {
                    return Some((pos, pos + clen));
                }
                return None;
            }
            pos += 1;
        }
        return None;
    }

    if tag_name == "Badge" {
        let bytes = body.as_bytes();
        let limit = bytes.len().min(MAX_BADGE_BYTES + 16);
        let mut pos = 0usize;
        while pos < limit {
            if body[pos..].starts_with("\n\n") || body[pos..].starts_with("\r\n\r\n") {
                return None;
            }
            if bytes[pos] == b'`' {
                let tick_len = bytes[pos..].iter().take_while(|&&b| b == b'`').count();
                let mut scan = pos + tick_len;
                while scan < limit {
                    if bytes[scan] == b'`' {
                        let run = bytes[scan..].iter().take_while(|&&b| b == b'`').count();
                        if run == tick_len {
                            pos = scan + run;
                            break;
                        }
                        scan += run;
                        continue;
                    }
                    scan += 1;
                }
                if scan >= limit {
                    pos += tick_len;
                }
                continue;
            }
            if bytes[pos] == b'<' {
                if let Some(clen) = match_closing_tag_at(&body[pos..], "Badge", false) {
                    if pos <= MAX_BADGE_BYTES {
                        return Some((pos, pos + clen));
                    }
                    return None;
                }
                if body[pos..].starts_with("<Badge")
                    && body
                        .as_bytes()
                        .get(pos + 6)
                        .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
                {
                    return None;
                }
            }
            pos += 1;
        }
        return None;
    }

    let bytes = body.as_bytes();
    let mut pos = 0usize;
    let mut depth = 1usize;
    let mut fence: Option<(u8, usize)> = None;

    while pos < bytes.len() {
        let is_line_start = pos > 0 && bytes[pos - 1] == b'\n';
        if is_line_start {
            let line_end = body[pos..].find('\n').map_or(body.len(), |i| pos + i);
            let line = body[pos..line_end].trim_end_matches('\r');
            if let Some((fchar, flen)) = fence {
                if is_closing_fence_line(line, fchar, flen) {
                    fence = None;
                }
                pos = (line_end + 1).min(body.len());
                continue;
            } else if let Some(new_fence) = check_fence_line(line) {
                fence = Some(new_fence);
                pos = (line_end + 1).min(body.len());
                continue;
            }
        }
        if fence.is_some() {
            pos += 1;
            continue;
        }
        if bytes[pos] == b'`' {
            let tick_len = bytes[pos..].iter().take_while(|&&b| b == b'`').count();
            let mut scan = pos + tick_len;
            let mut found_close = None;
            while scan < bytes.len() {
                if body[scan..].starts_with("\n\n") || body[scan..].starts_with("\r\n\r\n") {
                    break;
                }
                if bytes[scan] == b'`' {
                    let run = bytes[scan..].iter().take_while(|&&b| b == b'`').count();
                    if run == tick_len {
                        found_close = Some(scan + run);
                        break;
                    }
                    scan += run;
                    continue;
                }
                scan += 1;
            }
            if let Some(close_end) = found_close {
                pos = close_end;
                continue;
            }
            pos += tick_len;
            continue;
        }
        if bytes[pos] == b'<' {
            if let Some(clen) = match_closing_tag_at(&body[pos..], tag_name, false) {
                depth -= 1;
                if depth == 0 {
                    return Some((pos, pos + clen));
                }
                pos += clen;
                continue;
            }
            if body[pos + 1..].starts_with(tag_name) {
                let after = &body[pos + 1 + tag_name.len()..];
                if let Some(header) = parse_tag_header(after) {
                    if !header.self_closing {
                        depth += 1;
                        if depth > MAX_MDX_DEPTH {
                            return None;
                        }
                    }
                    pos += 1 + tag_name.len() + header.end;
                    continue;
                }
            }
        }
        pos += 1;
    }
    None
}

fn dedent_mdx_body(raw: &str) -> String {
    if !raw.contains('\n') {
        return raw.trim().to_owned();
    }
    let mut trimmed = raw;
    if let Some(rest) = trimmed.strip_prefix("\r\n") {
        trimmed = rest;
    } else if let Some(rest) = trimmed.strip_prefix('\n') {
        trimmed = rest;
    }
    // Trim trailing spaces/tabs on the closing tag line if it was on its own line.
    if let Some(last_nl) = trimmed.rfind('\n')
        && trimmed[last_nl + 1..]
            .trim_matches(|c: char| c == ' ' || c == '\t' || c == '\r')
            .is_empty()
    {
        trimmed = &trimmed[..last_nl];
    }
    let trimmed = trimmed.trim_matches(|c: char| c == '\n' || c == '\r');
    let mut common_indent: Option<&str> = None;
    for line in trimmed.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        let ws_len = line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let ws = &line[..ws_len];
        common_indent = Some(match common_indent {
            None => ws,
            Some(prev) => {
                let same = prev
                    .bytes()
                    .zip(ws.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                &prev[..same]
            }
        });
    }
    let indent_len = common_indent.map_or(0, str::len);
    if indent_len == 0 {
        return trimmed.to_owned();
    }
    let mut out = String::with_capacity(trimmed.len());
    for (idx, line) in trimmed.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.len() >= indent_len && line.trim().is_empty() {
            // Leave blank lines empty
        } else if line.len() >= indent_len {
            out.push_str(&line[indent_len..]);
        } else {
            out.push_str(line);
        }
    }
    out
}

pub(crate) fn compute_protected_ranges(source: &str) -> Vec<Range<usize>> {
    let mut protected = Vec::new();
    let mut inline_raw_depth = 0usize;
    let mut inline_raw_start = 0usize;

    for (event, range) in Parser::new_ext(source, markdown_options()).into_offset_iter() {
        match event {
            Event::Code(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::Start(Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. }) => {
                protected.push(range);
            }
            Event::Html(html) => {
                let lower = html.trim_start().to_ascii_lowercase();
                if lower.starts_with("<!--")
                    || starts_with_tag_ci(&lower, "<script")
                    || starts_with_tag_ci(&lower, "<style")
                    || starts_with_tag_ci(&lower, "<pre")
                    || starts_with_tag_ci(&lower, "<textarea")
                    || starts_with_tag_ci(&lower, "<iframe")
                {
                    protected.push(range);
                }
            }
            Event::InlineHtml(html) => {
                let trimmed = html.trim();
                let lower = trimmed.to_ascii_lowercase();
                if lower.starts_with("<!--") && lower.ends_with("-->") {
                    protected.push(range);
                } else if (starts_with_tag_ci(&lower, "<script")
                    || starts_with_tag_ci(&lower, "<style")
                    || starts_with_tag_ci(&lower, "<textarea")
                    || starts_with_tag_ci(&lower, "<iframe"))
                    && !lower.ends_with("/>")
                {
                    if inline_raw_depth == 0 {
                        inline_raw_start = range.start;
                    }
                    inline_raw_depth += 1;
                } else if (starts_with_tag_ci(&lower, "</script")
                    || starts_with_tag_ci(&lower, "</style")
                    || starts_with_tag_ci(&lower, "</textarea")
                    || starts_with_tag_ci(&lower, "</iframe"))
                    && inline_raw_depth > 0
                {
                    inline_raw_depth -= 1;
                    if inline_raw_depth == 0 {
                        protected.push(inline_raw_start..range.end);
                    }
                }
            }
            _ => {}
        }
    }
    if inline_raw_depth > 0 {
        protected.push(inline_raw_start..source.len());
    }
    protected.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in protected {
        if let Some(last) = merged.last_mut().filter(|last| range.start <= last.end) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

fn starts_with_tag_ci(lower: &str, prefix: &str) -> bool {
    lower.starts_with(prefix)
        && lower
            .as_bytes()
            .get(prefix.len())
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
}

#[derive(Debug, Clone)]
pub(crate) struct RawTab {
    pub label: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub(crate) enum MdxBlock {
    Callout {
        kind: String,
        title: Option<String>,
        body: String,
    },
    Tabs(Vec<RawTab>),
    Details {
        summary: String,
        open: bool,
        body: String,
    },
    Card {
        title: String,
        subtitle: Option<String>,
        body: String,
    },
    MathBlock(String),
    Image {
        url: String,
        alt: String,
        caption: Option<String>,
    },
    Audio {
        url: String,
        title: Option<String>,
    },
    Video {
        url: String,
        poster: Option<String>,
    },
}

#[derive(Debug)]
pub(crate) enum Segment<'a> {
    Markdown(&'a str),
    Mdx(MdxBlock),
}

fn parse_tabs_children(inner: &str) -> Option<Vec<RawTab>> {
    let bytes = inner.as_bytes();
    let mut pos = 0usize;
    let mut tabs = Vec::new();
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        if !inner[pos..].starts_with("<Tab") {
            return None;
        }
        let header = parse_tag_header(&inner[pos + 4..])?;
        let label = attr_value(&header, "label")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Tab {}", tabs.len() + 1));
        let after_open = pos + 4 + header.end;
        let (body, next_pos) = if header.self_closing {
            (String::new(), after_open)
        } else {
            let (body_end_rel, close_end_rel) =
                find_matching_closing_tag(&inner[after_open..], "Tab")?;
            (
                dedent_mdx_body(&inner[after_open..after_open + body_end_rel]),
                after_open + close_end_rel,
            )
        };
        tabs.push(RawTab { label, body });
        if tabs.len() > MAX_TABS_PER_GROUP {
            return None;
        }
        pos = next_pos;
    }
    (!tabs.is_empty()).then_some(tabs)
}

fn try_parse_block_mdx(slice: &str) -> Option<(MdxBlock, usize)> {
    for tag in ["Callout", "Tabs", "Details", "Card", "Math", "Image", "Audio", "Video"] {
        if !slice.starts_with('<') || !slice[1..].starts_with(tag) {
            continue;
        }
        let after_name = 1 + tag.len();
        let header = parse_tag_header(&slice[after_name..])?;
        let after_open = after_name + header.end;

        let (body_slice, total_end) = if header.self_closing {
            ("", after_open)
        } else {
            let (body_end_rel, close_end_rel) =
                find_matching_closing_tag(&slice[after_open..], tag)?;
            (
                &slice[after_open..after_open + body_end_rel],
                after_open + close_end_rel,
            )
        };

        // For Image/Audio/Video, only split out as a block segment when standalone on its line;
        // if inline text follows on the same line, let `preprocess_inline` handle it in paragraph context.
        if matches!(tag, "Image" | "Audio" | "Video") {
            let rest_of_line = slice[total_end..]
                .split('\n')
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| c.is_ascii_whitespace());
            if !rest_of_line.is_empty() {
                return None;
            }
        }
        if tag == "Math" && !has_bool_attr(&header, "block") {
            return None;
        }

        let block = match tag {
            "Callout" => {
                if header.self_closing {
                    return None;
                }
                let kind = sanitize_callout_kind(attr_value(&header, "type"));
                let title = attr_value(&header, "title")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                MdxBlock::Callout {
                    kind,
                    title,
                    body: dedent_mdx_body(body_slice),
                }
            }
            "Tabs" => {
                if header.self_closing {
                    return None;
                }
                let tabs = parse_tabs_children(body_slice)?;
                MdxBlock::Tabs(tabs)
            }
            "Details" => {
                if header.self_closing {
                    return None;
                }
                let summary = attr_value(&header, "summary")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Details")
                    .to_owned();
                let open = has_bool_attr(&header, "open");
                MdxBlock::Details {
                    summary,
                    open,
                    body: dedent_mdx_body(body_slice),
                }
            }
            "Card" => {
                if header.self_closing {
                    return None;
                }
                let title = attr_value(&header, "title")
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                let subtitle = attr_value(&header, "subtitle")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                MdxBlock::Card {
                    title,
                    subtitle,
                    body: dedent_mdx_body(body_slice),
                }
            }
            "Math" => {
                if header.self_closing {
                    return None;
                }
                let tex = body_slice.trim();
                if tex.is_empty() || !bounded_math(tex) {
                    return None;
                }
                MdxBlock::MathBlock(tex.to_owned())
            }
            "Image" => {
                let url = attr_value(&header, "src")?;
                if !is_valid_media_url(url) {
                    return None;
                }
                let alt = attr_value(&header, "alt").unwrap_or("").to_owned();
                let caption = attr_value(&header, "caption")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                MdxBlock::Image {
                    url: url.to_owned(),
                    alt,
                    caption,
                }
            }
            "Audio" => {
                let url = match attr_value(&header, "src") {
                    Some(u) if is_valid_media_url(u) => u.to_owned(),
                    Some(_) => return None,
                    None if !header.self_closing => extract_source_child_url(body_slice)?,
                    None => return None,
                };
                let title = attr_value(&header, "title")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                MdxBlock::Audio { url, title }
            }
            "Video" => {
                let url = match attr_value(&header, "src") {
                    Some(u) if is_valid_media_url(u) => u.to_owned(),
                    Some(_) => return None,
                    None if !header.self_closing => extract_source_child_url(body_slice)?,
                    None => return None,
                };
                let poster = attr_value(&header, "poster")
                    .filter(|p| is_valid_media_url(p))
                    .map(ToOwned::to_owned);
                MdxBlock::Video { url, poster }
            }
            _ => unreachable!(),
        };
        return Some((block, total_end));
    }
    None
}

pub(crate) fn split_blocks(source: &str) -> Vec<Segment<'_>> {
    let protected = compute_protected_ranges(source);
    let bytes = source.as_bytes();
    let mut segments = Vec::new();
    let mut pos = 0usize;
    let mut copied = 0usize;
    let mut prot_idx = 0usize;

    while pos < bytes.len() {
        while prot_idx < protected.len() && protected[prot_idx].end <= pos {
            prot_idx += 1;
        }
        if prot_idx < protected.len() && protected[prot_idx].start <= pos {
            pos = protected[prot_idx].end;
            continue;
        }
        let is_line_start = pos == 0 || bytes[pos - 1] == b'\n';
        if is_line_start {
            let spaces = bytes[pos..].iter().take(3).take_while(|&&b| b == b' ').count();
            let tag_pos = pos + spaces;
            if tag_pos < bytes.len()
                && bytes[tag_pos] == b'<'
                && !(prot_idx < protected.len() && protected[prot_idx].start <= tag_pos)
                && let Some((block, len)) = try_parse_block_mdx(&source[tag_pos..])
            {
                if tag_pos > copied && !source[copied..tag_pos].trim().is_empty() {
                    segments.push(Segment::Markdown(&source[copied..tag_pos]));
                } else if tag_pos > copied && segments.is_empty() {
                    // Preserve nothing for leading blank space before first MDX block.
                }
                segments.push(Segment::Mdx(block));
                let mut next = tag_pos + len;
                if next < bytes.len() && bytes[next] == b'\r' {
                    next += 1;
                }
                if next < bytes.len() && bytes[next] == b'\n' {
                    next += 1;
                }
                copied = next;
                pos = next;
                continue;
            }
        }
        if let Some(nl) = source[pos..].find('\n') {
            pos += nl + 1;
        } else {
            break;
        }
    }
    if copied < source.len() {
        let tail = &source[copied..];
        if !tail.trim().is_empty() || segments.is_empty() {
            segments.push(Segment::Markdown(tail));
        }
    }
    segments
}

#[derive(Debug, Clone)]
pub(crate) enum InlineReplacement {
    InlineMath {
        tex: String,
        raw: String,
    },
    DisplayMath {
        tex: String,
        raw: String,
    },
    Badge {
        variant: String,
        text: String,
    },
    Image {
        url: String,
        alt: String,
        caption: Option<String>,
    },
    Audio {
        url: String,
        title: Option<String>,
    },
    Video {
        url: String,
        poster: Option<String>,
    },
}

fn try_parse_inline_mdx(slice: &str) -> Option<(InlineReplacement, usize)> {
    for tag in ["Badge", "Math", "Image", "Audio", "Video"] {
        if !slice.starts_with('<') || !slice[1..].starts_with(tag) {
            continue;
        }
        let after_name = 1 + tag.len();
        let header = parse_tag_header(&slice[after_name..])?;
        let after_open = after_name + header.end;
        let (body_slice, total_end) = if header.self_closing {
            ("", after_open)
        } else {
            let (body_end_rel, close_end_rel) =
                find_matching_closing_tag(&slice[after_open..], tag)?;
            (
                &slice[after_open..after_open + body_end_rel],
                after_open + close_end_rel,
            )
        };

        let rep = match tag {
            "Badge" => {
                if header.self_closing {
                    return None;
                }
                let variant = sanitize_badge_variant(attr_value(&header, "variant"));
                InlineReplacement::Badge {
                    variant,
                    text: body_slice.trim().to_owned(),
                }
            }
            "Math" => {
                if header.self_closing {
                    return None;
                }
                let tex = body_slice.trim();
                if tex.is_empty() || !bounded_math(tex) {
                    return None;
                }
                if has_bool_attr(&header, "block") {
                    InlineReplacement::DisplayMath {
                        tex: tex.to_owned(),
                        raw: tex.to_owned(),
                    }
                } else {
                    InlineReplacement::InlineMath {
                        tex: tex.to_owned(),
                        raw: tex.to_owned(),
                    }
                }
            }
            "Image" => {
                let url = attr_value(&header, "src")?;
                if !is_valid_media_url(url) {
                    return None;
                }
                let alt = attr_value(&header, "alt").unwrap_or("").to_owned();
                let caption = attr_value(&header, "caption")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                InlineReplacement::Image {
                    url: url.to_owned(),
                    alt,
                    caption,
                }
            }
            "Audio" => {
                let url = match attr_value(&header, "src") {
                    Some(u) if is_valid_media_url(u) => u.to_owned(),
                    Some(_) => return None,
                    None if !header.self_closing => extract_source_child_url(body_slice)?,
                    None => return None,
                };
                let title = attr_value(&header, "title")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                InlineReplacement::Audio { url, title }
            }
            "Video" => {
                let url = match attr_value(&header, "src") {
                    Some(u) if is_valid_media_url(u) => u.to_owned(),
                    Some(_) => return None,
                    None if !header.self_closing => extract_source_child_url(body_slice)?,
                    None => return None,
                };
                let poster = attr_value(&header, "poster")
                    .filter(|p| is_valid_media_url(p))
                    .map(ToOwned::to_owned);
                InlineReplacement::Video { url, poster }
            }
            _ => unreachable!(),
        };
        return Some((rep, total_end));
    }
    None
}

/// Replace inline MDX tags and `\(...\)` / `\[...\]` LaTeX math delimiters
/// outside protected Markdown constructs with collision-free markers.
pub(crate) fn preprocess_inline(source: &str) -> (String, String, Vec<InlineReplacement>) {
    let merged = compute_protected_ranges(source);
    let mut prefix = "CHATMDXMARKER".to_owned();
    while source.contains(&prefix) {
        if prefix.len() >= 256 {
            return (source.to_owned(), prefix, Vec::new());
        }
        prefix.push('X');
    }

    let bytes = source.as_bytes();
    let mut output = String::with_capacity(source.len());
    let mut replacements = Vec::new();
    let mut pos = 0usize;
    let mut copied = 0usize;
    let mut prot_idx = 0usize;

    while pos < bytes.len() {
        if replacements.len() >= MAX_INLINE_REPLACEMENTS {
            break;
        }
        while prot_idx < merged.len() && merged[prot_idx].end <= pos {
            prot_idx += 1;
        }
        if prot_idx < merged.len() && merged[prot_idx].start <= pos {
            pos = merged[prot_idx].end;
            continue;
        }

        if bytes[pos] == b'<' {
            if let Some((rep, len)) = try_parse_inline_mdx(&source[pos..]) {
                let end = pos + len;
                let close_protected = merged[prot_idx..]
                    .iter()
                    .take_while(|r| r.start < end)
                    .any(|r| r.contains(&(end - 1)));
                if !close_protected {
                    let marker = format!("{prefix}{}END", replacements.len());
                    output.push_str(&source[copied..pos]);
                    output.push_str(&marker);
                    replacements.push(rep);
                    copied = end;
                    pos = copied;
                    continue;
                }
            }
            pos += 1;
            continue;
        }

        if pos + 1 < bytes.len() && bytes[pos] == b'\\' && matches!(bytes[pos + 1], b'(' | b'[') {
            // An odd run of preceding backslashes escapes the delimiter itself.
            let mut preceding = pos;
            while preceding > 0 && bytes[preceding - 1] == b'\\' {
                preceding -= 1;
            }
            if !(pos - preceding).is_multiple_of(2) {
                pos += 2;
                continue;
            }
            let display = bytes[pos + 1] == b'[';
            let close = if display { b']' } else { b')' };
            let mut end = pos + 2;
            while end + 1 < bytes.len() {
                if end - pos - 2 > MAX_MATH_BYTES
                    || (prot_idx < merged.len() && end >= merged[prot_idx].start)
                {
                    break;
                }
                if bytes[end] == b'\\' && bytes[end + 1] == close {
                    let mut start = end;
                    while start > pos + 2 && bytes[start - 1] == b'\\' {
                        start -= 1;
                    }
                    if (end - start).is_multiple_of(2) {
                        break;
                    }
                }
                end += 1;
            }
            if end + 1 >= bytes.len()
                || end - pos - 2 > MAX_MATH_BYTES
                || (prot_idx < merged.len() && end + 2 > merged[prot_idx].start)
            {
                pos += 2;
                continue;
            }
            let tex = &source[pos + 2..end];
            if bounded_math(tex) {
                let raw = source[pos..end + 2].to_owned();
                let rep = if display {
                    InlineReplacement::DisplayMath {
                        tex: tex.to_owned(),
                        raw,
                    }
                } else {
                    InlineReplacement::InlineMath {
                        tex: tex.to_owned(),
                        raw,
                    }
                };
                let marker = format!("{prefix}{}END", replacements.len());
                output.push_str(&source[copied..pos]);
                output.push_str(&marker);
                replacements.push(rep);
                copied = end + 2;
                pos = copied;
                continue;
            }
            pos += 2;
            continue;
        }

        pos += 1;
    }

    output.push_str(&source[copied..]);
    (output, prefix, replacements)
}

/// Find the next `(start, end, idx)` marker occurrence in `text`.
pub(crate) fn next_marker(text: &str, prefix: &str) -> Option<(usize, usize, usize)> {
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(prefix) {
        let start = search_from + rel;
        let after = &text[start + prefix.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0
            && after[digits..].starts_with("END")
            && let Ok(idx) = after[..digits].parse::<usize>()
        {
            return Some((start, start + prefix.len() + digits + 3, idx));
        }
        search_from = start + prefix.len();
    }
    None
}
