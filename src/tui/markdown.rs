use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use unicode_width::UnicodeWidthStr;

pub fn parse(md: &str) -> Document {
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut r = Renderer::default();
    for event in Parser::new_ext(md, opts) {
        r.event(event);
    }
    r.flush();
    Document { blocks: r.blocks }
}

pub struct Document {
    blocks: Vec<Block>,
}

enum Block {
    Line(Line<'static>),
    Table {
        table: Table,
        first_prefix: Vec<Span<'static>>,
        prefix: Vec<Span<'static>>,
    },
}

impl Document {
    pub fn render(&self, width: u16) -> Text<'static> {
        let mut lines = Vec::new();
        for block in &self.blocks {
            match block {
                Block::Line(line) => lines.push(line.clone()),
                Block::Table {
                    table,
                    first_prefix,
                    prefix,
                } => {
                    let indent = first_prefix
                        .iter()
                        .map(Span::width)
                        .sum::<usize>()
                        .max(prefix.iter().map(Span::width).sum());
                    let available = (width as usize).saturating_sub(indent);
                    for (i, row) in table.render(available).into_iter().enumerate() {
                        let mut spans = if i == 0 { first_prefix } else { prefix }.clone();
                        spans.extend(row);
                        lines.push(Line::from(spans));
                    }
                }
            }
        }
        Text::from(lines)
    }
}

#[derive(Default)]
struct Renderer {
    blocks: Vec<Block>,
    spans: Vec<Span<'static>>,
    styles: Vec<Style>,
    /// One entry per open list: the next number for ordered lists.
    lists: Vec<Option<u64>>,
    quote: usize,
    marker: Option<String>,
    in_code: bool,
    link: Option<(String, String)>,
    need_blank: bool,
    table: Option<Table>,
}

/// Cells are buffered until the table ends, since column widths depend on every row.
struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
}

impl Renderer {
    fn event(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) if self.in_code => {
                let mut parts = t.split('\n').peekable();
                while let Some(part) = parts.next() {
                    if !part.is_empty() {
                        self.push(part.to_string(), Style::new().fg(Color::LightBlue));
                    }
                    if parts.peek().is_some() {
                        self.flush_line(true);
                    }
                }
            }
            Event::Text(t) => {
                if let Some((_, text)) = &mut self.link {
                    text.push_str(&t);
                }
                self.push(t.into_string(), self.style());
            }
            Event::Code(t) => self.push(t.into_string(), self.style().fg(Color::LightBlue)),
            Event::Html(t) | Event::InlineHtml(t) => self.push(t.into_string(), self.style()),
            Event::SoftBreak => self.push(" ".into(), self.style()),
            Event::HardBreak => self.flush_line(true),
            Event::Rule => {
                self.flush();
                self.push("─".repeat(40), Style::new().add_modifier(Modifier::DIM));
                self.flush_block();
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "[x] " } else { "[ ] " };
                self.push(mark.into(), self.style());
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush();
                let mut style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
                if level == HeadingLevel::H1 {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                self.styles.push(style);
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                if let CodeBlockKind::Fenced(lang) = kind
                    && !lang.is_empty()
                {
                    self.push(lang.into_string(), Style::new().add_modifier(Modifier::DIM));
                    self.flush_line(false);
                }
                self.in_code = true;
            }
            Tag::List(start) => {
                self.flush_line(false);
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush_line(false);
                self.marker = Some(match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "• ".into(),
                });
            }
            Tag::Emphasis => self
                .styles
                .push(Style::new().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(Style::new().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self
                .styles
                .push(Style::new().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.styles.push(
                    Style::new()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::UNDERLINED),
                );
                self.link = Some((dest_url.into_string(), String::new()));
            }
            Tag::Table(aligns) => {
                self.flush();
                self.table = Some(Table {
                    aligns,
                    rows: Vec::new(),
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push(Vec::new());
                }
                if matches!(tag, Tag::TableHead) {
                    self.styles.push(Style::new().add_modifier(Modifier::BOLD));
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.flush_block();
            }
            TagEnd::Paragraph => self.flush_block(),
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.begin_line();
                    let first_prefix = std::mem::take(&mut self.spans);
                    self.begin_line();
                    let mut prefix = std::mem::take(&mut self.spans);
                    // Ordered list markers may be wider than the usual continuation indent.
                    let padding = cell_width(&first_prefix).saturating_sub(cell_width(&prefix));
                    if padding > 0 {
                        prefix.push(Span::raw(" ".repeat(padding)));
                    }
                    self.blocks.push(Block::Table {
                        table: t,
                        first_prefix,
                        prefix,
                    });
                }
                self.need_blank = true;
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.spans);
                if let Some(row) = self.table.as_mut().and_then(|t| t.rows.last_mut()) {
                    row.push(cell);
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_block();
                self.quote -= 1;
            }
            TagEnd::CodeBlock => {
                self.in_code = false;
                self.flush_block();
            }
            TagEnd::List(_) => {
                self.flush_line(false);
                self.lists.pop();
                if self.lists.is_empty() {
                    self.need_blank = true;
                }
            }
            TagEnd::Item => self.flush_line(false),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some((url, text)) = self.link.take()
                    && !url.is_empty()
                    && url != text
                {
                    self.push(
                        format!(" ({url})"),
                        Style::new().add_modifier(Modifier::DIM),
                    );
                }
            }
            TagEnd::TableHead => {
                self.styles.pop();
            }
            _ => {}
        }
    }

    fn style(&self) -> Style {
        self.styles
            .iter()
            .fold(Style::new(), |acc, s| acc.patch(*s))
    }

    fn push(&mut self, text: String, style: Style) {
        if self.spans.is_empty() && self.table.is_none() {
            self.begin_line();
        }
        self.spans.push(Span::styled(text, style));
    }

    fn begin_line(&mut self) {
        if self.need_blank && !self.blocks.is_empty() {
            self.blocks
                .push(Block::Line(Line::from(self.quote_prefix())));
        }
        self.need_blank = false;
        self.spans = self.quote_prefix();
        if let Some(depth) = self.lists.len().checked_sub(1) {
            self.spans.push(Span::raw("  ".repeat(depth)));
            let marker = self.marker.take().unwrap_or_else(|| "  ".into());
            self.spans
                .push(Span::styled(marker, Style::new().fg(Color::DarkGray)));
        }
        if self.in_code {
            self.spans.push(Span::raw("  "));
        }
    }

    fn quote_prefix(&self) -> Vec<Span<'static>> {
        let style = Style::new().fg(Color::DarkGray);
        (0..self.quote).map(|_| Span::styled("│ ", style)).collect()
    }

    /// `force` emits a line even with no content, for blank lines inside code blocks and
    /// hard breaks.
    fn flush_line(&mut self, force: bool) {
        if self.spans.is_empty() {
            if !force {
                return;
            }
            self.begin_line();
        }
        self.blocks
            .push(Block::Line(Line::from(std::mem::take(&mut self.spans))));
    }

    fn flush(&mut self) {
        self.flush_line(false);
    }

    fn flush_block(&mut self) {
        self.flush();
        self.need_blank = true;
    }
}

impl Table {
    fn render(&self, available: usize) -> Vec<Vec<Span<'static>>> {
        let cols = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return Vec::new();
        }
        let mut widths: Vec<usize> = (0..cols)
            .map(|i| {
                self.rows
                    .iter()
                    .filter_map(|r| r.get(i))
                    .map(|c| cell_width(c))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        // Never split a grapheme or allocate a column too narrow to display it.
        let minimums: Vec<usize> = (0..cols)
            .map(|i| {
                self.rows
                    .iter()
                    .filter_map(|row| row.get(i))
                    .flatten()
                    .flat_map(|span| span.styled_graphemes(Style::new()))
                    .map(|g| g.symbol.width())
                    .max()
                    .unwrap_or(1)
                    .max(1)
            })
            .collect();
        let overhead = cols * 3 + 1; // separators and one space on each side
        if overhead + minimums.iter().sum::<usize>() > available {
            return self.stacked();
        }
        for (width, minimum) in widths.iter_mut().zip(&minimums) {
            *width = (*width).max(*minimum);
        }
        let budget = available - overhead;
        // Find a cap for wide columns, leaving short columns at their natural width.
        let mut low = 0;
        let mut high = widths.iter().copied().max().unwrap_or(0);
        while low < high {
            let cap = low + (high - low).div_ceil(2);
            let used: usize = widths
                .iter()
                .zip(&minimums)
                .map(|(&w, &min)| w.min(cap).max(min))
                .sum();
            if used <= budget {
                low = cap;
            } else {
                high = cap - 1;
            }
        }
        let natural = widths.clone();
        for (width, minimum) in widths.iter_mut().zip(&minimums) {
            *width = (*width).min(low).max(*minimum);
        }
        let mut remaining = budget.saturating_sub(widths.iter().sum());
        for (width, natural) in widths.iter_mut().zip(natural) {
            if remaining > 0 && *width < natural {
                *width += 1;
                remaining -= 1;
            }
        }
        let border = Style::new().fg(Color::DarkGray);
        let rule = |l: &str, m: &str, r: &str| {
            let mid: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            vec![Span::styled(format!("{l}{}{r}", mid.join(m)), border)]
        };

        let mut out = vec![rule("┌", "┬", "┐")];
        for (i, row) in self.rows.iter().enumerate() {
            let cells: Vec<_> = (0..cols)
                .map(|j| wrap_cell(row.get(j).map(Vec::as_slice).unwrap_or_default(), widths[j]))
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for y in 0..height {
                let mut line = vec![Span::styled("│", border)];
                for (j, cell_lines) in cells.iter().enumerate() {
                    let cell = cell_lines.get(y).map(Vec::as_slice).unwrap_or_default();
                    let pad = widths[j] - cell_width(cell);
                    let left = match self.aligns.get(j) {
                        Some(Alignment::Right) => pad,
                        Some(Alignment::Center) => pad / 2,
                        _ => 0,
                    };
                    line.push(Span::raw(" ".repeat(left + 1)));
                    line.extend_from_slice(cell);
                    line.push(Span::raw(" ".repeat(pad - left + 1)));
                    line.push(Span::styled("│", border));
                }
                out.push(line);
            }
            if i == 0 {
                out.push(rule("├", "┼", "┤"));
            }
        }
        out.push(rule("└", "┴", "┘"));

        out
    }

    /// At widths where even the borders cannot fit, show each row as labeled fields.
    fn stacked(&self) -> Vec<Vec<Span<'static>>> {
        let mut out = Vec::new();
        for (i, row) in self.rows.iter().enumerate() {
            if i > 0 {
                out.push(Vec::new());
            }
            for (j, cell) in row.iter().enumerate() {
                let mut line = Vec::new();
                if i > 0
                    && let Some(label) = self.rows[0].get(j)
                {
                    line.extend_from_slice(label);
                    line.push(Span::raw(": "));
                }
                line.extend_from_slice(cell);
                out.push(line);
            }
        }
        out
    }
}

fn cell_width(cell: &[Span]) -> usize {
    cell.iter()
        .flat_map(|span| span.styled_graphemes(Style::new()))
        .map(|g| g.symbol.width())
        .sum()
}

fn wrap_cell(cell: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let graphemes: Vec<_> = cell
        .iter()
        .flat_map(|span| span.styled_graphemes(Style::new()))
        .collect();
    let mut lines = Vec::new();
    let mut start = 0;
    while start < graphemes.len() {
        let mut end = start;
        let mut used = 0;
        let mut word_break = None;
        while end < graphemes.len() && used + graphemes[end].symbol.width() <= width {
            used += graphemes[end].symbol.width();
            if graphemes[end].symbol.chars().all(char::is_whitespace) {
                word_break = Some(end);
            }
            end += 1;
        }
        let mut next = end;
        if end < graphemes.len()
            && !graphemes[end].symbol.chars().all(char::is_whitespace)
            && let Some(at) = word_break.filter(|&at| at > start)
        {
            end = at;
            next = at + 1;
        }
        while next < graphemes.len() && graphemes[next].symbol.chars().all(char::is_whitespace) {
            next += 1;
        }
        let mut line: Vec<Span<'static>> = Vec::new();
        for g in &graphemes[start..end] {
            if let Some(span) = line.last_mut().filter(|span| span.style == g.style) {
                span.content.to_mut().push_str(g.symbol);
            } else {
                line.push(Span::styled(g.symbol.to_owned(), g.style));
            }
        }
        lines.push(line);
        start = next;
    }
    if lines.is_empty() {
        lines.push(Vec::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(md: &str) -> Vec<String> {
        parse(md)
            .render(u16::MAX)
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn blocks_are_separated_by_one_blank_line() {
        assert_eq!(
            plain("# T\n\ntext\n\n- a\n- b\n\nend"),
            ["T", "", "text", "", "• a", "• b", "", "end"]
        );
    }

    #[test]
    fn code_block_keeps_blank_lines() {
        assert_eq!(
            plain("```rs\nfn a() {}\n\nfn b() {}\n```"),
            ["rs", "  fn a() {}", "  ", "  fn b() {}"]
        );
    }

    #[test]
    fn unclosed_fence_renders_while_streaming() {
        assert_eq!(plain("```\nlet x"), ["  let x"]);
    }

    #[test]
    fn nested_and_ordered_lists() {
        assert_eq!(plain("1. a\n   - b\n2. c"), ["1. a", "  • b", "2. c"]);
    }

    #[test]
    fn table_columns_are_aligned() {
        assert_eq!(
            plain("| a | bbb |\n|---|--:|\n| long | 1 |\n\nend"),
            [
                "┌──────┬─────┐",
                "│ a    │ bbb │",
                "├──────┼─────┤",
                "│ long │   1 │",
                "└──────┴─────┘",
                "",
                "end",
            ]
        );
    }

    #[test]
    fn wide_table_wraps_inside_cells_and_keeps_styles_and_alignment() {
        use ratatui::{
            buffer::Buffer,
            layout::Rect,
            widgets::{Paragraph, Widget, Wrap},
        };

        let text =
            parse("| Key | Value |\n|:--|--:|\n| `abcdefghij` | **one two three** |").render(21);
        let expected = [
            "┌─────────┬─────────┐",
            "│ Key     │   Value │",
            "├─────────┼─────────┤",
            "│ abcdefg │ one two │",
            "│ hij     │   three │",
            "└─────────┴─────────┘",
        ];
        let area = Rect::new(0, 0, 21, 6);
        let mut buffer = Buffer::empty(area);
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        assert_eq!(paragraph.line_count(21), expected.len());
        paragraph.render(area, &mut buffer);
        for (y, expected) in expected.iter().enumerate() {
            let visible: String = (0..21).map(|x| buffer[(x, y as u16)].symbol()).collect();
            assert_eq!(visible, *expected);
        }
        assert_eq!(buffer[(2, 4)].fg, Color::LightBlue);
        assert!(buffer[(14, 4)].modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn unicode_table_borders_stay_in_the_same_terminal_columns() {
        use ratatui::{
            buffer::Buffer,
            layout::Rect,
            widgets::{Paragraph, Widget, Wrap},
        };

        let doc = parse("| Имя | 值 |\n|---|:---:|\n| **длинное имя** | 界👩‍💻é |\n| x | z |");
        for width in 13..40 {
            let text = doc.render(width);
            let height = text.lines.len() as u16;
            let border_columns: Vec<_> = text.lines[0]
                .spans
                .iter()
                .flat_map(|span| span.content.chars())
                .enumerate()
                .filter_map(|(i, c)| matches!(c, '┌' | '┬' | '┐').then_some(i as u16))
                .collect();
            let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
            assert_eq!(paragraph.line_count(width), height as usize);
            let area = Rect::new(0, 0, width, height);
            let mut buffer = Buffer::empty(area);
            paragraph.render(area, &mut buffer);
            let symbols: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            for grapheme in ["界", "👩‍💻", "é"] {
                assert!(symbols.contains(grapheme));
            }
            for y in 0..height {
                for &x in &border_columns {
                    assert!(
                        matches!(
                            buffer[(x, y)].symbol(),
                            "┌" | "┬" | "┐" | "│" | "├" | "┼" | "┤" | "└" | "┴" | "┘"
                        ),
                        "border at ({x}, {y}), width {width}: {buffer:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nested_tables_reserve_space_for_quote_and_list_prefixes() {
        use ratatui::widgets::{Paragraph, Wrap};

        for md in [
            "> | a | b |\n> |---|---|\n> | long cell content | more content |",
            "- | a | b |\n  |---|---|\n  | long cell content | more content |",
            "123. | a | b |\n     |---|---|\n     | long cell content | more content |",
        ] {
            let text = parse(md).render(20);
            assert!(text.lines.iter().all(|line| line.width() <= 20));
            let left = text.lines[0]
                .to_string()
                .chars()
                .position(|c| c == '┌')
                .unwrap();
            assert!(
                text.lines.iter().skip(1).all(|line| matches!(
                    line.to_string().chars().nth(left),
                    Some('│' | '├' | '└')
                ))
            );
            assert_eq!(
                Paragraph::new(text.clone())
                    .wrap(Wrap { trim: false })
                    .line_count(20),
                text.lines.len()
            );
        }
    }

    #[test]
    fn very_narrow_tables_show_all_fields_without_broken_borders() {
        let text = parse("| a | b | c |\n|---|---|---|\n| one | two | three |\n\nend").render(10);
        assert_eq!(
            text.to_string(),
            "a\nb\nc\n\na: one\nb: two\nc: three\n\nend"
        );
    }

    #[test]
    fn link_shows_url_unless_autolink() {
        assert_eq!(plain("[x](http://a) <http://b>"), ["x (http://a) http://b"]);
    }
}
