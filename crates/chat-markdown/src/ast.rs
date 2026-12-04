//! Structured AST representation (`RichBlock` / `InlineSpan`) for native clients.

use std::mem;

use pulldown_cmark::{
    BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Parser, Tag, TagEnd,
};

use crate::mdx::{
    InlineReplacement, MdxBlock, Segment, bounded_math, destination, https_image,
    markdown_options, next_marker, preprocess_inline, sanitize_code_lang, split_blocks,
};

const MAX_AST_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineSpan {
    Text(String),
    Bold(Vec<InlineSpan>),
    Italic(Vec<InlineSpan>),
    Strike(Vec<InlineSpan>),
    Code(String),
    Math(String),
    Link { text: String, url: String },
    Subscript(String),
    Superscript(String),
    Badge { variant: String, text: String },
    Break,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub checked: Option<bool>,
    pub blocks: Vec<RichBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabItem {
    pub label: String,
    pub blocks: Vec<RichBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RichBlock {
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    Paragraph(Vec<InlineSpan>),
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    MathBlock(String),
    BlockQuote(Vec<RichBlock>),
    Callout {
        kind: String,
        title: Option<String>,
        blocks: Vec<RichBlock>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Table {
        headers: Vec<Vec<InlineSpan>>,
        rows: Vec<Vec<Vec<InlineSpan>>>,
    },
    Details {
        summary: String,
        blocks: Vec<RichBlock>,
    },
    Tabs(Vec<TabItem>),
    Card {
        title: String,
        subtitle: Option<String>,
        blocks: Vec<RichBlock>,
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
    Rule,
}

/// Parse Markdown and safe built-in MDX components into a structured block AST
/// suitable for native renderers.
pub fn parse_blocks(source: &str) -> Vec<RichBlock> {
    parse_blocks_depth(source, 0)
}

fn parse_blocks_depth(source: &str, depth: usize) -> Vec<RichBlock> {
    if depth > MAX_AST_DEPTH {
        let trimmed = source.trim();
        return if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![RichBlock::Paragraph(vec![InlineSpan::Text(
                trimmed.to_owned(),
            )])]
        };
    }

    let mut out = Vec::new();
    for segment in split_blocks(source) {
        match segment {
            Segment::Markdown(slice) => parse_markdown_segment(slice, &mut out),
            Segment::Mdx(block) => match block {
                MdxBlock::Callout { kind, title, body } => out.push(RichBlock::Callout {
                    kind,
                    title,
                    blocks: parse_blocks_depth(&body, depth + 1),
                }),
                MdxBlock::Tabs(tabs) => {
                    let items = tabs
                        .into_iter()
                        .map(|t| TabItem {
                            label: t.label,
                            blocks: parse_blocks_depth(&t.body, depth + 1),
                        })
                        .collect();
                    out.push(RichBlock::Tabs(items));
                }
                MdxBlock::Details {
                    summary,
                    open: _,
                    body,
                } => out.push(RichBlock::Details {
                    summary,
                    blocks: parse_blocks_depth(&body, depth + 1),
                }),
                MdxBlock::Card {
                    title,
                    subtitle,
                    body,
                } => out.push(RichBlock::Card {
                    title,
                    subtitle,
                    blocks: parse_blocks_depth(&body, depth + 1),
                }),
                MdxBlock::MathBlock(tex) => out.push(RichBlock::MathBlock(tex)),
                MdxBlock::Image { url, alt, caption } => {
                    out.push(RichBlock::Image { url, alt, caption })
                }
                MdxBlock::Audio { url, title } => out.push(RichBlock::Audio { url, title }),
                MdxBlock::Video { url, poster } => out.push(RichBlock::Video { url, poster }),
            },
        }
    }
    out
}

#[derive(Debug)]
enum ParaItem {
    Span(InlineSpan),
    Block(RichBlock),
    MarkdownImage {
        url: String,
        alt: String,
        caption: Option<String>,
    },
}

#[derive(Debug)]
enum InlineFrame {
    Bold(Vec<InlineSpan>),
    Italic(Vec<InlineSpan>),
    Strike(Vec<InlineSpan>),
    Link { url: String, text: String },
    Subscript(String),
    Superscript(String),
    Image {
        url: String,
        alt: String,
        caption: Option<String>,
    },
}

#[derive(Debug)]
enum BlockFrame {
    Root(Vec<RichBlock>),
    BlockQuote {
        kind: Option<BlockQuoteKind>,
        blocks: Vec<RichBlock>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    ListItem {
        checked: Option<bool>,
        blocks: Vec<RichBlock>,
        inline: Vec<ParaItem>,
    },
    Paragraph(Vec<ParaItem>),
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    Table {
        headers: Vec<Vec<InlineSpan>>,
        rows: Vec<Vec<Vec<InlineSpan>>>,
        in_head: bool,
        current_row: Vec<Vec<InlineSpan>>,
        current_cell: Vec<InlineSpan>,
        in_cell: bool,
    },
    FootnoteDefinition {
        name: String,
        blocks: Vec<RichBlock>,
    },
    DefinitionList(Vec<RichBlock>),
    DefinitionTitle(Vec<InlineSpan>),
    DefinitionBody(Vec<RichBlock>),
}

fn push_inline_span(spans: &mut Vec<InlineSpan>, span: InlineSpan) {
    match span {
        InlineSpan::Text(s) => {
            if s.is_empty() {
                return;
            }
            if let Some(InlineSpan::Text(prev)) = spans.last_mut() {
                prev.push_str(&s);
            } else {
                spans.push(InlineSpan::Text(s));
            }
        }
        other => spans.push(other),
    }
}

fn push_para_span(items: &mut Vec<ParaItem>, span: InlineSpan) {
    match span {
        InlineSpan::Text(s) => {
            if s.is_empty() {
                return;
            }
            if let Some(ParaItem::Span(InlineSpan::Text(prev))) = items.last_mut() {
                prev.push_str(&s);
            } else {
                items.push(ParaItem::Span(InlineSpan::Text(s)));
            }
        }
        other => items.push(ParaItem::Span(other)),
    }
}

fn flush_para_items(items: Vec<ParaItem>, target: &mut Vec<RichBlock>) {
    if items.is_empty() {
        return;
    }
    let mut non_ws_count = 0usize;
    let mut only_image = false;
    for item in &items {
        match item {
            ParaItem::Span(InlineSpan::Text(t)) if t.trim().is_empty() => {}
            ParaItem::MarkdownImage { .. } => {
                non_ws_count += 1;
                only_image = non_ws_count == 1;
            }
            _ => {
                non_ws_count += 1;
                only_image = false;
            }
        }
    }
    if only_image {
        for item in items {
            if let ParaItem::MarkdownImage { url, alt, caption } = item {
                if https_image(&url) {
                    target.push(RichBlock::Image { url, alt, caption });
                } else {
                    let safe_url = destination(&url).into_string();
                    let label = if alt.is_empty() {
                        safe_url.clone()
                    } else {
                        alt
                    };
                    target.push(RichBlock::Paragraph(vec![InlineSpan::Link {
                        text: label,
                        url: safe_url,
                    }]));
                }
                return;
            }
        }
        return;
    }

    let mut current_spans = Vec::new();
    for item in items {
        match item {
            ParaItem::Span(span) => push_inline_span(&mut current_spans, span),
            ParaItem::Block(block) => {
                if !is_whitespace_only_spans(&current_spans) {
                    target.push(RichBlock::Paragraph(mem::take(&mut current_spans)));
                } else {
                    current_spans.clear();
                }
                target.push(block);
            }
            ParaItem::MarkdownImage { url, alt, .. } => {
                let safe_url = destination(&url).into_string();
                let text = if alt.is_empty() {
                    safe_url.clone()
                } else {
                    alt
                };
                push_inline_span(&mut current_spans, InlineSpan::Link { text, url: safe_url });
            }
        }
    }
    if !is_whitespace_only_spans(&current_spans) {
        target.push(RichBlock::Paragraph(current_spans));
    }
}

fn is_whitespace_only_spans(spans: &[InlineSpan]) -> bool {
    spans.iter().all(|s| match s {
        InlineSpan::Text(t) => t.trim().is_empty(),
        _ => false,
    })
}

fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn blockquote_kind_str(kind: BlockQuoteKind) -> &'static str {
    match kind {
        BlockQuoteKind::Note => "note",
        BlockQuoteKind::Tip => "tip",
        BlockQuoteKind::Important => "important",
        BlockQuoteKind::Warning => "warning",
        BlockQuoteKind::Caution => "caution",
    }
}

struct AstBuilder {
    stack: Vec<BlockFrame>,
    inline_stack: Vec<InlineFrame>,
}

impl AstBuilder {
    fn new() -> Self {
        Self {
            stack: vec![BlockFrame::Root(Vec::new())],
            inline_stack: Vec::new(),
        }
    }

    fn flush_list_item_inline(&mut self) {
        if let Some(BlockFrame::ListItem { blocks, inline, .. }) = self.stack.last_mut()
            && !inline.is_empty()
        {
            flush_para_items(mem::take(inline), blocks);
        }
    }

    fn push_block(&mut self, block: RichBlock) {
        self.flush_list_item_inline();
        if let Some(
            BlockFrame::Root(blocks)
            | BlockFrame::BlockQuote { blocks, .. }
            | BlockFrame::ListItem { blocks, .. }
            | BlockFrame::FootnoteDefinition { blocks, .. }
            | BlockFrame::DefinitionList(blocks)
            | BlockFrame::DefinitionBody(blocks),
        ) = self.stack.last_mut()
        {
            blocks.push(block);
        }
    }

    fn push_span(&mut self, span: InlineSpan) {
        if let Some(frame) = self.inline_stack.last_mut() {
            match frame {
                InlineFrame::Bold(v) | InlineFrame::Italic(v) | InlineFrame::Strike(v) => {
                    push_inline_span(v, span);
                }
                InlineFrame::Link { text, .. }
                | InlineFrame::Subscript(text)
                | InlineFrame::Superscript(text) => {
                    append_plain_text(text, &span);
                }
                InlineFrame::Image { alt, .. } => {
                    append_plain_text(alt, &span);
                }
            }
            return;
        }
        match self.stack.last_mut() {
            Some(BlockFrame::Paragraph(items) | BlockFrame::ListItem { inline: items, .. }) => {
                push_para_span(items, span);
            }
            Some(BlockFrame::Heading { spans, .. } | BlockFrame::DefinitionTitle(spans)) => {
                push_inline_span(spans, span);
            }
            Some(BlockFrame::Table {
                current_cell,
                in_cell: true,
                ..
            }) => {
                push_inline_span(current_cell, span);
            }
            _ => {}
        }
    }

    fn push_para_block(&mut self, block: RichBlock) {
        if !self.inline_stack.is_empty() {
            let text = match &block {
                RichBlock::MathBlock(t) => t.clone(),
                RichBlock::Image { url, .. }
                | RichBlock::Audio { url, .. }
                | RichBlock::Video { url, .. } => url.clone(),
                _ => String::new(),
            };
            self.push_span(InlineSpan::Text(text));
            return;
        }
        match self.stack.last_mut() {
            Some(BlockFrame::Paragraph(items) | BlockFrame::ListItem { inline: items, .. }) => {
                items.push(ParaItem::Block(block));
            }
            Some(BlockFrame::Heading { spans, .. }) => {
                if let RichBlock::MathBlock(tex) = block {
                    push_inline_span(spans, InlineSpan::Math(tex));
                }
            }
            _ => self.push_block(block),
        }
    }

    fn push_text(&mut self, text: &str, prefix: &str, replacements: &[InlineReplacement]) {
        if let Some(BlockFrame::CodeBlock { code, .. }) = self.stack.last_mut() {
            code.push_str(text);
            return;
        }
        let mut remaining = text;
        while let Some((start, end, idx)) = next_marker(remaining, prefix) {
            if start > 0 {
                self.push_span(InlineSpan::Text(remaining[..start].to_owned()));
            }
            if let Some(rep) = replacements.get(idx) {
                match rep {
                    InlineReplacement::InlineMath { tex, raw } => {
                        if bounded_math(tex) {
                            self.push_span(InlineSpan::Math(tex.clone()));
                        } else {
                            self.push_span(InlineSpan::Text(raw.clone()));
                        }
                    }
                    InlineReplacement::DisplayMath { tex, raw } => {
                        if bounded_math(tex) {
                            self.push_para_block(RichBlock::MathBlock(tex.clone()));
                        } else {
                            self.push_span(InlineSpan::Text(raw.clone()));
                        }
                    }
                    InlineReplacement::Badge { variant, text } => {
                        self.push_span(InlineSpan::Badge {
                            variant: variant.clone(),
                            text: text.clone(),
                        });
                    }
                    InlineReplacement::Image { url, alt, caption } => {
                        self.push_para_block(RichBlock::Image {
                            url: url.clone(),
                            alt: alt.clone(),
                            caption: caption.clone(),
                        });
                    }
                    InlineReplacement::Audio { url, title } => {
                        self.push_para_block(RichBlock::Audio {
                            url: url.clone(),
                            title: title.clone(),
                        });
                    }
                    InlineReplacement::Video { url, poster } => {
                        self.push_para_block(RichBlock::Video {
                            url: url.clone(),
                            poster: poster.clone(),
                        });
                    }
                }
            }
            remaining = &remaining[end..];
        }
        if !remaining.is_empty() {
            self.push_span(InlineSpan::Text(remaining.to_owned()));
        }
    }
}

fn append_plain_text(out: &mut String, span: &InlineSpan) {
    match span {
        InlineSpan::Text(s)
        | InlineSpan::Code(s)
        | InlineSpan::Math(s)
        | InlineSpan::Subscript(s)
        | InlineSpan::Superscript(s) => out.push_str(s),
        InlineSpan::Bold(children) | InlineSpan::Italic(children) | InlineSpan::Strike(children) => {
            for child in children {
                append_plain_text(out, child);
            }
        }
        InlineSpan::Link { text, .. } | InlineSpan::Badge { text, .. } => out.push_str(text),
        InlineSpan::Break => out.push(' '),
    }
}

fn parse_markdown_segment(source: &str, out: &mut Vec<RichBlock>) {
    let (normalized, prefix, replacements) = preprocess_inline(source);
    let mut builder = AstBuilder::new();

    for event in Parser::new_ext(&normalized, markdown_options()) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    builder.flush_list_item_inline();
                    builder.stack.push(BlockFrame::Paragraph(Vec::new()));
                }
                Tag::Heading { level, .. } => {
                    builder.flush_list_item_inline();
                    builder.stack.push(BlockFrame::Heading {
                        level: heading_level_u8(level),
                        spans: Vec::new(),
                    });
                }
                Tag::BlockQuote(kind) => {
                    builder.flush_list_item_inline();
                    builder.stack.push(BlockFrame::BlockQuote {
                        kind,
                        blocks: Vec::new(),
                    });
                }
                Tag::CodeBlock(kind) => {
                    builder.flush_list_item_inline();
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => {
                            let lang = sanitize_code_lang(&info);
                            (!lang.is_empty()).then_some(lang)
                        }
                        CodeBlockKind::Indented => None,
                    };
                    builder.stack.push(BlockFrame::CodeBlock {
                        language,
                        code: String::new(),
                    });
                }
                Tag::List(start) => {
                    builder.flush_list_item_inline();
                    builder.stack.push(BlockFrame::List {
                        ordered: start.is_some(),
                        start: start.unwrap_or(1),
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    builder.stack.push(BlockFrame::ListItem {
                        checked: None,
                        blocks: Vec::new(),
                        inline: Vec::new(),
                    });
                }
                Tag::Table(_) => {
                    builder.flush_list_item_inline();
                    builder.stack.push(BlockFrame::Table {
                        headers: Vec::new(),
                        rows: Vec::new(),
                        in_head: false,
                        current_row: Vec::new(),
                        current_cell: Vec::new(),
                        in_cell: false,
                    });
                }
                Tag::TableHead => {
                    if let Some(BlockFrame::Table {
                        in_head,
                        current_row,
                        ..
                    }) = builder.stack.last_mut()
                    {
                        *in_head = true;
                        current_row.clear();
                    }
                }
                Tag::TableRow => {
                    if let Some(BlockFrame::Table { current_row, .. }) = builder.stack.last_mut() {
                        current_row.clear();
                    }
                }
                Tag::TableCell => {
                    if let Some(BlockFrame::Table {
                        current_cell,
                        in_cell,
                        ..
                    }) = builder.stack.last_mut()
                    {
                        current_cell.clear();
                        *in_cell = true;
                    }
                }
                Tag::FootnoteDefinition(name) => {
                    builder.flush_list_item_inline();
                    builder.stack.push(BlockFrame::FootnoteDefinition {
                        name: name.into_string(),
                        blocks: Vec::new(),
                    });
                }
                Tag::DefinitionList => {
                    builder.flush_list_item_inline();
                    builder.stack.push(BlockFrame::DefinitionList(Vec::new()));
                }
                Tag::DefinitionListTitle => {
                    builder.stack.push(BlockFrame::DefinitionTitle(Vec::new()));
                }
                Tag::DefinitionListDefinition => {
                    builder.stack.push(BlockFrame::DefinitionBody(Vec::new()));
                }
                Tag::Strong => builder.inline_stack.push(InlineFrame::Bold(Vec::new())),
                Tag::Emphasis => builder.inline_stack.push(InlineFrame::Italic(Vec::new())),
                Tag::Strikethrough => builder.inline_stack.push(InlineFrame::Strike(Vec::new())),
                Tag::Link { dest_url, .. } => builder.inline_stack.push(InlineFrame::Link {
                    url: destination(&dest_url).into_string(),
                    text: String::new(),
                }),
                Tag::Subscript => builder.inline_stack.push(InlineFrame::Subscript(String::new())),
                Tag::Superscript => builder
                    .inline_stack
                    .push(InlineFrame::Superscript(String::new())),
                Tag::Image {
                    dest_url, title, ..
                } => builder.inline_stack.push(InlineFrame::Image {
                    url: dest_url.into_string(),
                    alt: String::new(),
                    caption: (!title.is_empty()).then(|| title.into_string()),
                }),
                Tag::HtmlBlock | Tag::MetadataBlock(_) => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => {
                    if let Some(BlockFrame::Paragraph(items)) = builder.stack.pop() {
                        let mut blocks = Vec::new();
                        flush_para_items(items, &mut blocks);
                        for b in blocks {
                            builder.push_block(b);
                        }
                    }
                }
                TagEnd::Heading(_) => {
                    if let Some(BlockFrame::Heading { level, spans }) = builder.stack.pop() {
                        builder.push_block(RichBlock::Heading { level, spans });
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(BlockFrame::BlockQuote { kind, blocks }) = builder.stack.pop() {
                        match kind {
                            Some(k) => builder.push_block(RichBlock::Callout {
                                kind: blockquote_kind_str(k).to_owned(),
                                title: None,
                                blocks,
                            }),
                            None => builder.push_block(RichBlock::BlockQuote(blocks)),
                        }
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(BlockFrame::CodeBlock { language, mut code }) = builder.stack.pop()
                    {
                        if code.ends_with('\n') {
                            code.pop();
                            if code.ends_with('\r') {
                                code.pop();
                            }
                        }
                        builder.push_block(RichBlock::CodeBlock { language, code });
                    }
                }
                TagEnd::Item => {
                    builder.flush_list_item_inline();
                    if let Some(BlockFrame::ListItem {
                        checked, blocks, ..
                    }) = builder.stack.pop()
                        && let Some(BlockFrame::List { items, .. }) = builder.stack.last_mut()
                    {
                        items.push(ListItem { checked, blocks });
                    }
                }
                TagEnd::List(_) => {
                    if let Some(BlockFrame::List {
                        ordered,
                        start,
                        items,
                    }) = builder.stack.pop()
                    {
                        builder.push_block(RichBlock::List {
                            ordered,
                            start,
                            items,
                        });
                    }
                }
                TagEnd::TableCell => {
                    if let Some(BlockFrame::Table {
                        current_row,
                        current_cell,
                        in_cell,
                        ..
                    }) = builder.stack.last_mut()
                    {
                        current_row.push(mem::take(current_cell));
                        *in_cell = false;
                    }
                }
                TagEnd::TableHead => {
                    if let Some(BlockFrame::Table {
                        headers,
                        in_head,
                        current_row,
                        ..
                    }) = builder.stack.last_mut()
                    {
                        *headers = mem::take(current_row);
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(BlockFrame::Table {
                        rows, current_row, ..
                    }) = builder.stack.last_mut()
                    {
                        rows.push(mem::take(current_row));
                    }
                }
                TagEnd::Table => {
                    if let Some(BlockFrame::Table { headers, rows, .. }) = builder.stack.pop() {
                        builder.push_block(RichBlock::Table { headers, rows });
                    }
                }
                TagEnd::FootnoteDefinition => {
                    if let Some(BlockFrame::FootnoteDefinition { name, mut blocks }) =
                        builder.stack.pop()
                    {
                        let prefix = InlineSpan::Bold(vec![InlineSpan::Text(format!(
                            "[^{name}]: "
                        ))]);
                        if let Some(RichBlock::Paragraph(spans)) = blocks.first_mut() {
                            spans.insert(0, prefix);
                        } else {
                            blocks.insert(0, RichBlock::Paragraph(vec![prefix]));
                        }
                        for b in blocks {
                            builder.push_block(b);
                        }
                    }
                }
                TagEnd::DefinitionListTitle => {
                    if let Some(BlockFrame::DefinitionTitle(spans)) = builder.stack.pop() {
                        builder.push_block(RichBlock::Paragraph(vec![InlineSpan::Bold(spans)]));
                    }
                }
                TagEnd::DefinitionListDefinition => {
                    if let Some(BlockFrame::DefinitionBody(blocks)) = builder.stack.pop() {
                        for b in blocks {
                            builder.push_block(b);
                        }
                    }
                }
                TagEnd::DefinitionList => {
                    if let Some(BlockFrame::DefinitionList(blocks)) = builder.stack.pop() {
                        for b in blocks {
                            builder.push_block(b);
                        }
                    }
                }
                TagEnd::Strong => {
                    if let Some(InlineFrame::Bold(children)) = builder.inline_stack.pop() {
                        builder.push_span(InlineSpan::Bold(children));
                    }
                }
                TagEnd::Emphasis => {
                    if let Some(InlineFrame::Italic(children)) = builder.inline_stack.pop() {
                        builder.push_span(InlineSpan::Italic(children));
                    }
                }
                TagEnd::Strikethrough => {
                    if let Some(InlineFrame::Strike(children)) = builder.inline_stack.pop() {
                        builder.push_span(InlineSpan::Strike(children));
                    }
                }
                TagEnd::Link => {
                    if let Some(InlineFrame::Link { url, text }) = builder.inline_stack.pop() {
                        builder.push_span(InlineSpan::Link { text, url });
                    }
                }
                TagEnd::Subscript => {
                    if let Some(InlineFrame::Subscript(text)) = builder.inline_stack.pop() {
                        builder.push_span(InlineSpan::Subscript(text));
                    }
                }
                TagEnd::Superscript => {
                    if let Some(InlineFrame::Superscript(text)) = builder.inline_stack.pop() {
                        builder.push_span(InlineSpan::Superscript(text));
                    }
                }
                TagEnd::Image => {
                    if let Some(InlineFrame::Image { url, alt, caption }) =
                        builder.inline_stack.pop()
                    {
                        if !builder.inline_stack.is_empty() {
                            let safe_url = destination(&url).into_string();
                            let label = if alt.is_empty() {
                                safe_url.clone()
                            } else {
                                alt
                            };
                            builder.push_span(InlineSpan::Link {
                                text: label,
                                url: safe_url,
                            });
                        } else if let Some(
                            BlockFrame::Paragraph(items) | BlockFrame::ListItem { inline: items, .. },
                        ) = builder.stack.last_mut()
                        {
                            items.push(ParaItem::MarkdownImage { url, alt, caption });
                        } else {
                            let safe_url = destination(&url).into_string();
                            let label = if alt.is_empty() {
                                safe_url.clone()
                            } else {
                                alt
                            };
                            builder.push_span(InlineSpan::Link {
                                text: label,
                                url: safe_url,
                            });
                        }
                    }
                }
                TagEnd::HtmlBlock | TagEnd::MetadataBlock(_) => {}
            },
            Event::Text(text) => builder.push_text(&text, &prefix, &replacements),
            Event::Code(code) => builder.push_span(InlineSpan::Code(code.into_string())),
            Event::InlineMath(tex) => {
                if bounded_math(&tex) {
                    builder.push_span(InlineSpan::Math(tex.into_string()));
                } else {
                    builder.push_span(InlineSpan::Text(format!("${tex}$")));
                }
            }
            Event::DisplayMath(tex) => {
                if bounded_math(&tex) {
                    builder.push_para_block(RichBlock::MathBlock(tex.into_string()));
                } else {
                    builder.push_span(InlineSpan::Text(format!("$${tex}$$")));
                }
            }
            Event::Html(text) | Event::InlineHtml(text) => {
                let s = text.into_string();
                if matches!(
                    builder.stack.last(),
                    Some(BlockFrame::Root(_) | BlockFrame::BlockQuote { .. })
                ) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        builder.push_block(RichBlock::Paragraph(vec![InlineSpan::Text(
                            trimmed.to_owned(),
                        )]));
                    }
                } else {
                    builder.push_span(InlineSpan::Text(s));
                }
            }
            Event::FootnoteReference(name) => {
                builder.push_span(InlineSpan::Superscript(format!("[{name}]")));
            }
            Event::SoftBreak => builder.push_span(InlineSpan::Text(" ".to_owned())),
            Event::HardBreak => builder.push_span(InlineSpan::Break),
            Event::Rule => builder.push_block(RichBlock::Rule),
            Event::TaskListMarker(checked) => {
                if let Some(BlockFrame::ListItem {
                    checked: slot, ..
                }) = builder.stack.last_mut()
                {
                    *slot = Some(checked);
                }
            }
        }
    }

    if let Some(BlockFrame::Root(blocks)) = builder.stack.pop() {
        out.extend(blocks);
    }
}
