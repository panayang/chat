//! Bounded native rendering for standalone Markdown display equations.
use iced::{
    Element, Length,
    widget::{column, container, markdown, svg, text},
};
use pulldown_cmark::{Event, Options, Parser, Tag};

pub(crate) enum Part {
    Markdown(Vec<markdown::Item>),
    Formula {
        original: String,
        image: Option<svg::Handle>,
    },
}
pub(crate) struct Document {
    pub font_size: u16,
    parts: Vec<Part>,
}

fn bounded(latex: &str) -> bool {
    latex.len() <= 1024 && latex.chars().filter(|c| matches!(c, '{' | '\\')).count() <= 64
}
fn standalone(source: &str, range: &std::ops::Range<usize>) -> bool {
    let line_start = source[..range.start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[range.end..]
        .find('\n')
        .map_or(source.len(), |i| range.end + i);
    source[line_start..range.start].trim().is_empty()
        && source[range.end..line_end].trim().is_empty()
}

/// Formula ranges come from the Markdown parser so fenced/inline code is not
/// interpreted. Only whole-line display equations are split from surrounding
/// Markdown, preserving lists and tables containing inline formulas.
pub(crate) fn parse(source: &str, font_size: u16) -> Option<Document> {
    let mut ranges = Vec::new();
    let mut protected = Vec::new();
    for (event, range) in Parser::new_ext(source, Options::ENABLE_MATH).into_offset_iter() {
        if matches!(
            &event,
            Event::Code(_)
                | Event::Html(_)
                | Event::InlineHtml(_)
                | Event::InlineMath(_)
                | Event::DisplayMath(_)
                | Event::Start(Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. })
        ) {
            protected.push(range.clone());
        }
        let Event::DisplayMath(latex) = event else {
            continue;
        };
        if ranges.len() < 32 && standalone(source, &range) && bounded(&latex) {
            ranges.push((range, latex.into_string()));
        }
    }
    // Many models emit \[...\] rather than $$...$$. Scan original bytes,
    // excluding Markdown code, links, images, HTML and already parsed math.
    let bytes = source.as_bytes();
    let mut pos = 0;
    let mut attempts = 0;
    while pos + 1 < bytes.len() && ranges.len() < 32 && attempts < 256 {
        if bytes[pos] != b'\\'
            || bytes[pos + 1] != b'['
            || protected.iter().any(|r| r.contains(&pos))
        {
            pos += 1;
            continue;
        }
        attempts += 1;
        let preceding = bytes[..pos]
            .iter()
            .rev()
            .take_while(|b| **b == b'\\')
            .count();
        if preceding % 2 != 0 {
            pos += 2;
            continue;
        }
        let Some(relative) = source[pos + 2..].find("\\]") else {
            break;
        };
        let end = pos + 2 + relative + 2;
        let range = pos..end;
        let latex = &source[pos + 2..end - 2];
        if standalone(source, &range)
            && bounded(latex)
            && !protected.iter().any(|r| r.start < end && r.end > pos)
        {
            ranges.push((range, latex.to_owned()));
        }
        pos = end;
    }
    ranges.sort_by_key(|(range, _)| range.start);
    ranges.truncate(32);
    if ranges.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut start = 0;
    for (range, latex) in ranges {
        if range.start < start {
            continue;
        }
        let before = &source[start..range.start];
        if !before.trim().is_empty() {
            parts.push(Part::Markdown(markdown::parse(before).collect()));
        }
        let rendered = iced_math::MathRenderer::new()
            .font_size(f32::from(font_size))
            .display_style(true)
            .to_svg(&latex)
            .ok()
            .filter(|bytes| bytes.len() <= 512 * 1024)
            .map(svg::Handle::from_memory);
        parts.push(Part::Formula {
            original: source[range.clone()].to_owned(),
            image: rendered,
        });
        start = range.end;
    }
    let after = &source[start..];
    if !after.trim().is_empty() {
        parts.push(Part::Markdown(markdown::parse(after).collect()));
    }
    Some(Document { font_size, parts })
}

pub(crate) fn view<'a, Message: 'a>(
    document: &'a Document,
    theme: iced::Theme,
    on_link: fn(markdown::Uri) -> Message,
) -> Element<'a, Message> {
    let mut content = column![].spacing(8).width(Length::Fill);
    for part in &document.parts {
        let element: Element<'a, Message> = match part {
            Part::Markdown(items) => markdown::view(
                items,
                markdown::Settings::with_text_size(f32::from(document.font_size), theme.clone()),
            )
            .map(on_link),
            Part::Formula {
                image: Some(handle),
                ..
            } => container(
                svg(handle.clone())
                    .width(Length::Shrink)
                    .height(Length::Shrink)
                    .style(|theme: &iced::Theme, _| svg::Style {
                        color: Some(theme.palette().text),
                    }),
            )
            .center_x(Length::Fill)
            .into(),
            Part::Formula {
                original,
                image: None,
            } => text(original).size(u32::from(document.font_size)).into(),
        };
        content = content.push(element);
    }
    content.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn displays_standalone_math_but_preserves_code_and_inline_markup() {
        let source = "before **bold**\n\n$$\\frac{a}{b}$$\n\n```\n$$x$$\n```\n\ninline $x$";
        let doc = parse(source, 18).unwrap();
        assert_eq!(doc.parts.len(), 3);
        assert!(matches!(
            &doc.parts[1],
            Part::Formula { image: Some(_), .. }
        ));
        assert!(parse("`$$x$$`\n\n```\n$$x$$\n```", 18).is_none());
        assert!(parse("text $$x$$ more", 18).is_none());
    }
    #[test]
    fn recognizes_bracket_display_math_but_not_code_or_links() {
        let source = "before\n\n\\[\\frac{a}{b}\\]\n\n```\n\\[x\\]\n```\n\n[\\[x\\]](https://example.test/)\n\n$$y$$";
        let doc = parse(source, 18).unwrap();
        assert_eq!(
            doc.parts
                .iter()
                .filter(|p| matches!(p, Part::Formula { .. }))
                .count(),
            2
        );
        assert!(parse("`\\[x\\]`\n\n```\n\\[x\\]\n```", 18).is_none());
        assert!(parse("prefix \\[x\\] suffix", 18).is_none());
        assert!(parse("\\\\[x\\]", 18).is_none());
    }
    #[test]
    fn preserves_unsupported_or_excessive_formula_as_text() {
        let doc = parse("$$\\unsupportedcommand{x}$$", 18).unwrap();
        assert!(matches!(&doc.parts[0], Part::Formula { image: None, .. }));
        let too_long = format!("$${}$$", "x".repeat(1025));
        assert!(parse(&too_long, 18).is_none());
    }
}
