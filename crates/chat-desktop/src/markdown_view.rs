//! Native Iced renderer for `chat_markdown::RichBlock` AST (Markdown + safe MDX + LaTeX SVG).
use chat_markdown::{InlineSpan, RichBlock};
use iced::{
    Border, Color, Element, Font, Length,
    font::{Style, Weight},
    widget::{button, column, container, rich_text, row, rule, span, svg, text},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub(crate) struct RenderedDoc {
    pub(crate) source: String,
    pub(crate) font_size: u16,
    pub(crate) blocks: Vec<RichBlock>,
    pub(crate) math_svgs: BTreeMap<usize, svg::Handle>,
}

impl RenderedDoc {
    pub(crate) fn parse(source: String, font_size: u16) -> Self {
        let blocks = chat_markdown::parse_blocks(&source);
        let mut math_svgs = BTreeMap::new();
        collect_math_svgs(&blocks, font_size, &mut math_svgs);
        Self {
            source,
            font_size,
            blocks,
            math_svgs,
        }
    }
}

fn collect_math_svgs(blocks: &[RichBlock], font_size: u16, out: &mut BTreeMap<usize, svg::Handle>) {
    for (idx, b) in blocks.iter().enumerate() {
        match b {
            RichBlock::MathBlock(tex) => {
                if let Ok(bytes) = iced_math::MathRenderer::new()
                    .font_size(f32::from(font_size))
                    .display_style(true)
                    .to_svg(tex)
                    && bytes.len() <= 512 * 1024
                {
                    // Key by hashed tex string pointer/length combination so nested blocks also hit cleanly.
                    out.insert(hash_tex(tex, idx), svg::Handle::from_memory(bytes));
                }
            }
            RichBlock::BlockQuote(inner)
            | RichBlock::Callout { blocks: inner, .. }
            | RichBlock::Details { blocks: inner, .. }
            | RichBlock::Card { blocks: inner, .. } => collect_math_svgs(inner, font_size, out),
            RichBlock::List { items, .. } => {
                for it in items {
                    collect_math_svgs(&it.blocks, font_size, out);
                }
            }
            RichBlock::Tabs(tabs) => {
                for tab in tabs {
                    collect_math_svgs(&tab.blocks, font_size, out);
                }
            }
            _ => {}
        }
    }
}

fn hash_tex(tex: &str, idx: usize) -> usize {
    let mut h = idx.wrapping_mul(1315423911);
    for b in tex.bytes() {
        h = h.wrapping_mul(31).wrapping_add(usize::from(b));
    }
    h
}

pub(crate) fn view<'a, M: Clone + 'a>(
    doc: &'a RenderedDoc,
    prefix: String,
    expanded_details: &'a BTreeSet<String>,
    active_tabs: &'a BTreeMap<String, usize>,
    on_link: fn(String) -> M,
    on_copy: fn(String) -> M,
    on_toggle_detail: fn(String) -> M,
    on_select_tab: fn(String, usize) -> M,
) -> Element<'a, M> {
    render_blocks(
        &doc.blocks,
        &doc.math_svgs,
        doc.font_size,
        &prefix,
        expanded_details,
        active_tabs,
        on_link,
        on_copy,
        on_toggle_detail,
        on_select_tab,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_blocks<'a, M: Clone + 'a>(
    blocks: &'a [RichBlock],
    math_svgs: &'a BTreeMap<usize, svg::Handle>,
    font_size: u16,
    prefix: &str,
    expanded_details: &'a BTreeSet<String>,
    active_tabs: &'a BTreeMap<String, usize>,
    on_link: fn(String) -> M,
    on_copy: fn(String) -> M,
    on_toggle_detail: fn(String) -> M,
    on_select_tab: fn(String, usize) -> M,
) -> Element<'a, M> {
    let mut col = column![].spacing(10).width(Length::Fill);
    for (idx, block) in blocks.iter().enumerate() {
        let key = format!("{prefix}.{idx}");
        let el: Element<'a, M> = match block {
            RichBlock::Heading { level, spans } => {
                let sz = match level {
                    1 => font_size.saturating_add(8),
                    2 => font_size.saturating_add(5),
                    3 => font_size.saturating_add(3),
                    _ => font_size.saturating_add(1),
                };
                render_spans(spans, sz, true, on_link)
            }
            RichBlock::Paragraph(spans) => render_spans(spans, font_size, false, on_link),
            RichBlock::CodeBlock { language, code } => {
                let lang = language.as_deref().unwrap_or("text");
                let code_copy = code.clone();
                let header = row![
                    text(lang).size(12),
                    iced::widget::Space::new().width(Length::Fill),
                    button(text("Copy").size(12))
                        .padding([2, 8])
                        .on_press(on_copy(code_copy)),
                ]
                .align_y(iced::Alignment::Center);
                let body = container(
                    text(code.as_str())
                        .font(Font::MONOSPACE)
                        .size(u32::from(font_size.saturating_sub(2).max(11))),
                )
                .padding([8, 12])
                .width(Length::Fill);
                container(column![
                    container(header).padding([5, 10]).width(Length::Fill),
                    rule::horizontal(1),
                    body,
                ])
                .width(Length::Fill)
                .style(|theme: &iced::Theme| {
                    let p = theme.extended_palette();
                    container::Style {
                        background: Some(p.background.strong.color.scale_alpha(0.25).into()),
                        border: Border {
                            color: p.background.strong.color,
                            width: 1.0,
                            radius: 10.0.into(),
                        },
                        ..container::Style::default()
                    }
                })
                .into()
            }
            RichBlock::MathBlock(tex) => {
                if let Some(handle) = math_svgs.get(&hash_tex(tex, idx)) {
                    container(
                        svg(handle.clone())
                            .width(Length::Shrink)
                            .height(Length::Shrink)
                            .style(|theme: &iced::Theme, _| svg::Style {
                                color: Some(theme.palette().text),
                            }),
                    )
                    .center_x(Length::Fill)
                    .padding([4, 0])
                    .into()
                } else {
                    text(format!("$${tex}$$"))
                        .font(Font::MONOSPACE)
                        .size(u32::from(font_size))
                        .into()
                }
            }
            RichBlock::BlockQuote(inner) => {
                let inner_el = render_blocks(
                    inner,
                    math_svgs,
                    font_size,
                    &key,
                    expanded_details,
                    active_tabs,
                    on_link,
                    on_copy,
                    on_toggle_detail,
                    on_select_tab,
                );
                container(inner_el)
                    .padding([6, 12])
                    .width(Length::Fill)
                    .style(|theme: &iced::Theme| {
                        let p = theme.extended_palette();
                        container::Style {
                            background: Some(p.background.weak.color.scale_alpha(0.35).into()),
                            border: Border {
                                color: p.primary.base.color,
                                width: 1.0,
                                radius: 8.0.into(),
                            },
                            ..container::Style::default()
                        }
                    })
                    .into()
            }
            RichBlock::Callout { kind, title, blocks: inner } => {
                let heading = title.clone().unwrap_or_else(|| kind.to_uppercase());
                let kind_copy = kind.clone();
                let inner_el = render_blocks(
                    inner,
                    math_svgs,
                    font_size,
                    &key,
                    expanded_details,
                    active_tabs,
                    on_link,
                    on_copy,
                    on_toggle_detail,
                    on_select_tab,
                );
                container(column![text(heading).size(13), inner_el].spacing(6))
                    .padding(12)
                    .width(Length::Fill)
                    .style(move |theme: &iced::Theme| {
                        let p = theme.extended_palette();
                        let accent = match kind_copy.as_str() {
                            "warning" => Color::from_rgb8(224, 160, 48),
                            "danger" | "caution" => p.danger.base.color,
                            "tip" => p.success.base.color,
                            _ => p.primary.base.color,
                        };
                        container::Style {
                            background: Some(accent.scale_alpha(0.10).into()),
                            border: Border {
                                color: accent,
                                width: 1.5,
                                radius: 10.0.into(),
                            },
                            ..container::Style::default()
                        }
                    })
                    .into()
            }
            RichBlock::List { ordered, start, items } => {
                let mut list_col = column![].spacing(6).width(Length::Fill);
                for (i, item) in items.iter().enumerate() {
                    let bullet = match item.checked {
                        Some(true) => "[x] ".to_owned(),
                        Some(false) => "[ ] ".to_owned(),
                        None if *ordered => format!("{}. ", start + i as u64),
                        None => "• ".to_owned(),
                    };
                    let item_el = render_blocks(
                        &item.blocks,
                        math_svgs,
                        font_size,
                        &format!("{key}.L{i}"),
                        expanded_details,
                        active_tabs,
                        on_link,
                        on_copy,
                        on_toggle_detail,
                        on_select_tab,
                    );
                    list_col = list_col.push(
                        row![text(bullet).size(u32::from(font_size)), item_el].spacing(6),
                    );
                }
                list_col.into()
            }
            RichBlock::Table { headers, rows } => {
                let mut table = column![].spacing(0).width(Length::Fill);
                let mut hrow = row![].spacing(4).width(Length::Fill);
                for cell in headers {
                    hrow = hrow.push(
                        container(render_spans(cell, font_size, true, on_link))
                            .padding([6, 8])
                            .width(Length::Fill),
                    );
                }
                table = table.push(
                    container(hrow)
                        .width(Length::Fill)
                        .style(|theme: &iced::Theme| container::Style {
                            background: Some(theme.extended_palette().background.weak.color.into()),
                            ..container::Style::default()
                        }),
                );
                for r in rows {
                    table = table.push(rule::horizontal(1));
                    let mut rrow = row![].spacing(4).width(Length::Fill);
                    for cell in r {
                        rrow = rrow.push(
                            container(render_spans(cell, font_size, false, on_link))
                                .padding([6, 8])
                                .width(Length::Fill),
                        );
                    }
                    table = table.push(rrow);
                }
                container(table)
                    .width(Length::Fill)
                    .style(|theme: &iced::Theme| container::Style {
                        border: Border {
                            color: theme.extended_palette().background.strong.color,
                            width: 1.0,
                            radius: 8.0.into(),
                        },
                        ..container::Style::default()
                    })
                    .into()
            }
            RichBlock::Details { summary, blocks: inner } => {
                let open = expanded_details.contains(&key);
                let marker = if open { "▾ " } else { "▸ " };
                let mut card = column![
                    button(text(format!("{marker}{summary}")).size(14))
                        .on_press(on_toggle_detail(key.clone()))
                ]
                .spacing(6);
                if open {
                    card = card.push(render_blocks(
                        inner,
                        math_svgs,
                        font_size,
                        &key,
                        expanded_details,
                        active_tabs,
                        on_link,
                        on_copy,
                        on_toggle_detail,
                        on_select_tab,
                    ));
                }
                container(card).padding(10).width(Length::Fill).style(container::bordered_box).into()
            }
            RichBlock::Tabs(tabs) => {
                if tabs.is_empty() {
                    column![].into()
                } else {
                    let active = active_tabs.get(&key).copied().unwrap_or(0).min(tabs.len() - 1);
                    let mut bar = row![].spacing(6);
                    for (tidx, tab) in tabs.iter().enumerate() {
                        bar = bar.push(
                            button(text(tab.label.as_str()).size(13))
                                .on_press(on_select_tab(key.clone(), tidx)),
                        );
                    }
                    let body = render_blocks(
                        &tabs[active].blocks,
                        math_svgs,
                        font_size,
                        &format!("{key}.T{active}"),
                        expanded_details,
                        active_tabs,
                        on_link,
                        on_copy,
                        on_toggle_detail,
                        on_select_tab,
                    );
                    container(column![bar, rule::horizontal(1), body].spacing(8))
                        .padding(10)
                        .width(Length::Fill)
                        .style(container::bordered_box)
                        .into()
                }
            }
            RichBlock::Card { title, subtitle, blocks: inner } => {
                let mut card = column![text(title.as_str()).size(u32::from(font_size + 2))].spacing(6);
                if let Some(sub) = subtitle {
                    card = card.push(text(sub.as_str()).size(12));
                }
                card = card.push(render_blocks(
                    inner,
                    math_svgs,
                    font_size,
                    &key,
                    expanded_details,
                    active_tabs,
                    on_link,
                    on_copy,
                    on_toggle_detail,
                    on_select_tab,
                ));
                container(card).padding(12).width(Length::Fill).style(container::bordered_box).into()
            }
            RichBlock::Image { url, alt, caption } => {
                let label = if let Some(cap) = caption {
                    format!("🖼 {alt} ({cap})")
                } else if !alt.is_empty() {
                    format!("🖼 {alt}")
                } else {
                    format!("🖼 {url}")
                };
                button(text(label).size(13)).on_press(on_link(url.clone())).into()
            }
            RichBlock::Audio { url, title } => {
                let label = title.as_deref().unwrap_or("Audio");
                button(text(format!("🔊 {label}")).size(13)).on_press(on_link(url.clone())).into()
            }
            RichBlock::Video { url, .. } => {
                button(text("🎬 Video").size(13)).on_press(on_link(url.clone())).into()
            }
            RichBlock::Rule => rule::horizontal(1).into(),
        };
        col = col.push(el);
    }
    col.into()
}

fn render_spans<'a, M: Clone + 'a>(
    spans_ast: &'a [InlineSpan],
    font_size: u16,
    force_bold: bool,
    on_link: fn(String) -> M,
) -> Element<'a, M> {
    let mut flat = Vec::new();
    collect_spans(spans_ast, false, false, false, force_bold, &mut flat);
    rich_text(flat)
        .on_link_click(on_link)
        .size(u32::from(font_size))
        .into()
}

fn collect_spans<'a>(
    nodes: &'a [InlineSpan],
    bold: bool,
    italic: bool,
    strike: bool,
    force_bold: bool,
    out: &mut Vec<iced::widget::text::Span<'a, String, Font>>,
) {
    let apply_style = |mut s: iced::widget::text::Span<'a, String, Font>, b: bool, it: bool, st: bool| {
        let mut f = Font::DEFAULT;
        if b || force_bold {
            f.weight = Weight::Bold;
        }
        if it {
            f.style = Style::Italic;
        }
        s = s.font(f);
        if st {
            s = s.strikethrough(true);
        }
        s
    };

    for n in nodes {
        match n {
            InlineSpan::Text(t) => out.push(apply_style(span(t.as_str()), bold, italic, strike)),
            InlineSpan::Bold(c) => collect_spans(c, true, italic, strike, force_bold, out),
            InlineSpan::Italic(c) => collect_spans(c, bold, true, strike, force_bold, out),
            InlineSpan::Strike(c) => collect_spans(c, bold, italic, true, force_bold, out),
            InlineSpan::Code(c) => out.push(span(c.as_str()).font(Font::MONOSPACE)),
            InlineSpan::Math(tex) => {
                let mut f = Font::DEFAULT;
                f.style = Style::Italic;
                out.push(span(tex.as_str()).font(f));
            }
            InlineSpan::Link { text: t, url } => {
                out.push(
                    apply_style(span(t.as_str()), bold, italic, strike)
                        .link(url.clone())
                        .underline(true),
                );
            }
            InlineSpan::Subscript(s) | InlineSpan::Superscript(s) => {
                out.push(apply_style(span(s.as_str()), bold, italic, strike));
            }
            InlineSpan::Badge { text: t, .. } => {
                out.push(apply_style(span(format!("[{t}]")), true, false, false));
            }
            InlineSpan::Break => out.push(span("\n")),
        }
    }
}
