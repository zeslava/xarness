//! Log mutations invalidate only the entries they expose for editing.
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use std::cell::{OnceCell, RefCell, RefMut};
use std::collections::VecDeque;
use std::ops::Range;

use super::{
    app::{Entry, McpPane},
    info, markdown, ui,
};
use ratatui::{
    buffer::{Buffer, CellWidth},
    layout::Rect,
    text::Text,
};

struct CachedEntry {
    key: usize,
    entry: Entry,
    text: OnceCell<EntryText>,
}

enum EntryText {
    Static(Text<'static>),
    Mcp {
        pane: McpPane,
        layout: RefCell<Option<(u16, Text<'static>)>>,
    },
    Markdown {
        doc: markdown::Document,
        compact: bool,
        layout: RefCell<Option<(u16, Text<'static>)>>,
    },
}

impl EntryText {
    fn new(entry: &Entry) -> Self {
        match entry {
            Entry::Assistant(text) | Entry::CompactSummary(text) => Self::Markdown {
                doc: markdown::parse(text),
                compact: matches!(entry, Entry::CompactSummary(_)),
                layout: RefCell::new(None),
            },
            // Descriptions wrap to the pane width, so the lines depend on it.
            Entry::Mcp(pane) => Self::Mcp {
                pane: pane.clone(),
                layout: RefCell::new(None),
            },
            // The highlighting depends only on the text, not on the width.
            Entry::Map(text) => Self::Static(info::map_lines(text).into()),
            _ => Self::Static(ui::log_text(std::slice::from_ref(entry), u16::MAX)),
        }
    }

    fn render(&self, width: u16) -> Text<'static> {
        match self {
            Self::Static(text) => text.clone(),
            Self::Mcp { pane, layout } => {
                if let Some((cached_width, text)) = &*layout.borrow()
                    && *cached_width == width
                {
                    return text.clone();
                }
                let text = Text::from(info::mcp_lines(pane, width));
                *layout.borrow_mut() = Some((width, text.clone()));
                text
            }
            Self::Markdown {
                doc,
                compact,
                layout,
            } => {
                if let Some((cached_width, text)) = &*layout.borrow()
                    && *cached_width == width
                {
                    return text.clone();
                }
                let mut text = doc.render(width);
                if *compact {
                    text.lines.insert(0, ui::compact_separator(width));
                    text.lines.insert(1, Line::default());
                }
                text.lines.push(Default::default());
                *layout.borrow_mut() = Some((width, text.clone()));
                text
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Log {
    entries: Vec<CachedEntry>,
    cache: RefCell<Rendered>,
    next_key: usize,
    revision: usize,
}

#[derive(Default)]
pub(super) struct Rendered {
    pub text: Text<'static>,
    pub total: usize,
    valid: bool,
    #[cfg(test)]
    builds: usize,
    #[cfg(test)]
    paints: usize,
    width: Option<u16>,
    viewport: Option<(Rect, usize, Buffer)>,
    rows: Vec<VisualRow>,
    pub revision: usize,
}

impl From<Vec<Entry>> for Log {
    fn from(entries: Vec<Entry>) -> Self {
        let mut log = Self::default();
        for entry in entries {
            log.push(entry);
        }
        log
    }
}

impl Log {
    fn invalidate(&mut self) {
        self.cache.get_mut().valid = false;
        self.revision += 1;
    }
    pub fn push(&mut self, entry: Entry) {
        self.invalidate();
        self.entries.push(CachedEntry {
            key: self.next_key,
            entry,
            text: OnceCell::new(),
        });
        self.next_key += 1;
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.revision += 1;
        // Release both the old text and viewport immediately.
        *self.cache.get_mut() = Rendered::default();
    }
    pub fn retain(&mut self, mut keep: impl FnMut(&Entry) -> bool) {
        let old = self.entries.len();
        self.entries.retain(|e| keep(&e.entry));
        if old != self.entries.len() {
            self.invalidate();
        }
    }
    pub fn last_mut(&mut self) -> Option<&mut Entry> {
        self.invalidate();
        self.entries.last_mut().map(|e| {
            e.text.take();
            &mut e.entry
        })
    }
    #[cfg(test)]
    pub fn last(&self) -> Option<&Entry> {
        self.entries.last().map(|e| &e.entry)
    }
    pub fn update_where(
        &mut self,
        mut matches: impl FnMut(&Entry) -> bool,
        mut update: impl FnMut(&mut Entry),
    ) {
        let mut changed = false;
        for cached in &mut self.entries {
            if matches(&cached.entry) {
                cached.text.take();
                update(&mut cached.entry);
                changed = true;
            }
        }
        if changed {
            self.invalidate();
        }
    }
    pub fn prepare(&self, width: u16) -> RefMut<'_, Rendered> {
        let mut cache = self.cache.borrow_mut();
        if !cache.valid || cache.width != Some(width) {
            #[cfg(test)]
            {
                cache.builds += 1;
            }
            let mut lines = Vec::new();
            let mut origins = Vec::new();
            for e in &self.entries {
                let text = e
                    .text
                    .get_or_init(|| EntryText::new(&e.entry))
                    .render(width);
                for (line, content) in text.lines.into_iter().enumerate() {
                    origins.push((e.key, line));
                    lines.push(content);
                }
            }
            cache.text = Text::from(lines);
            cache.rows = prepare_rows(&cache.text, &origins, width);
            cache.valid = true;
            cache.total = cache.rows.len();
            cache.revision = self.revision;
            cache.width = Some(width);
            cache.viewport = None;
        }
        cache
    }
}

impl Rendered {
    pub fn anchor(&self, row: usize) -> Option<Anchor> {
        self.rows.get(row).map(|r| r.origin)
    }

    pub fn locate(&self, anchor: Anchor) -> usize {
        self.rows
            .iter()
            .enumerate()
            .min_by_key(|(_, r)| {
                (
                    r.origin.entry.abs_diff(anchor.entry),
                    r.origin.line.abs_diff(anchor.line),
                    usize::from(r.origin.grapheme > anchor.grapheme),
                    r.origin.grapheme.abs_diff(anchor.grapheme),
                )
            })
            .map_or(0, |(i, _)| i)
    }

    pub fn window(&self, offset: usize, height: usize) -> Text<'static> {
        Text::from(
            self.rows
                .iter()
                .skip(offset)
                .take(height)
                .map(|r| {
                    let source = &self.text.lines[r.line];
                    Line::from(
                        r.pieces
                            .iter()
                            .map(|p| {
                                Span::styled(
                                    source.spans[p.span].content[p.bytes.clone()].to_owned(),
                                    p.style,
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                    .alignment(source.alignment.unwrap_or_default())
                })
                .collect::<Vec<_>>(),
        )
    }

    pub fn paint(&mut self, area: Rect, offset: usize, target: &mut Buffer) {
        if !self
            .viewport
            .as_ref()
            .is_some_and(|(a, o, _)| *a == area && *o == offset)
        {
            #[cfg(test)]
            {
                self.paints += 1;
            }
            let mut buffer = Buffer::empty(area);
            for (y, line) in self
                .window(offset, area.height as usize)
                .lines
                .iter()
                .enumerate()
            {
                let width: usize = line
                    .styled_graphemes(Style::default())
                    .map(|g| g.symbol.cell_width() as usize)
                    .sum();
                let mut x = match line.alignment.unwrap_or_default() {
                    ratatui::layout::Alignment::Left => 0,
                    ratatui::layout::Alignment::Center => {
                        (area.width as usize / 2).saturating_sub(width / 2)
                    }
                    ratatui::layout::Alignment::Right => {
                        (area.width as usize).saturating_sub(width)
                    }
                };
                for g in line.styled_graphemes(Style::default()) {
                    let w = g.symbol.cell_width() as usize;
                    if w == 0 {
                        continue;
                    }
                    if x < area.width as usize {
                        buffer[(area.x + x as u16, area.y + y as u16)]
                            .set_symbol(g.symbol)
                            .set_style(g.style);
                    }
                    x += w;
                }
            }
            self.viewport = Some((area, offset, buffer));
        }
        let buffer = &self.viewport.as_ref().unwrap().2;
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                target[(x, y)] = buffer[(x, y)].clone();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Anchor {
    entry: usize,
    line: usize,
    grapheme: usize,
}

struct Piece {
    span: usize,
    bytes: Range<usize>,
    style: Style,
}
struct VisualRow {
    line: usize,
    pieces: Vec<Piece>,
    origin: Anchor,
}

// Wrapping adapted from Ratatui's WordWrapper (trim=false).
// The MIT License (MIT)
// Copyright (c) 2016-2022 Florian Dehau
// Copyright (c) 2023-2025 The Ratatui Developers
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
fn prepare_rows(text: &Text, origins: &[(usize, usize)], width: u16) -> Vec<VisualRow> {
    let mut rows = Vec::new();
    if width == 0 {
        return rows;
    }
    let max = width as usize;
    for (line_index, line) in text.lines.iter().enumerate() {
        let symbols: Vec<_> = line.styled_graphemes(text.style).collect();
        let mut wrapped = Vec::new();
        let mut pending = Vec::new();
        let mut word = Vec::new();
        let mut spaces: VecDeque<usize> = VecDeque::new();
        let (mut line_width, mut word_width, mut space_width) = (0, 0, 0);
        let mut previous = false;
        for (i, g) in symbols.iter().enumerate() {
            let whitespace = g.is_whitespace();
            let w = g.symbol.cell_width() as usize;
            if w > max {
                continue;
            }
            if (previous && whitespace)
                || (pending.is_empty() && word_width + space_width + w > max)
            {
                pending.extend(spaces.drain(..));
                line_width += space_width;
                pending.append(&mut word);
                line_width += word_width;
                space_width = 0;
                word_width = 0;
            }
            if line_width >= max || (w > 0 && line_width + space_width + word_width >= max) {
                let mut remaining = max.saturating_sub(line_width);
                wrapped.push(std::mem::take(&mut pending));
                line_width = 0;
                while let Some(&j) = spaces.front() {
                    let sw = symbols[j].symbol.cell_width() as usize;
                    if sw > remaining {
                        break;
                    }
                    space_width -= sw;
                    remaining -= sw;
                    spaces.pop_front();
                }
                if whitespace && spaces.is_empty() {
                    continue;
                }
            }
            if whitespace {
                space_width += w;
                spaces.push_back(i);
            } else {
                word_width += w;
                word.push(i);
            }
            previous = !whitespace;
        }
        pending.extend(spaces);
        pending.append(&mut word);
        if !pending.is_empty() {
            wrapped.push(pending);
        }
        if wrapped.is_empty() {
            wrapped.push(Vec::new());
        }
        for indices in wrapped {
            let origin = Anchor {
                entry: origins[line_index].0,
                line: origins[line_index].1,
                grapheme: indices.first().copied().unwrap_or(0),
            };
            let mut pieces: Vec<Piece> = Vec::new();
            for i in indices {
                let g = &symbols[i];
                let ptr = g.symbol.as_ptr() as usize;
                let (span, source) = line
                    .spans
                    .iter()
                    .enumerate()
                    .find(|(_, s)| {
                        let base = s.content.as_ptr() as usize;
                        ptr >= base && ptr < base + s.content.len()
                    })
                    .unwrap();
                let from = ptr - source.content.as_ptr() as usize;
                let to = from + g.symbol.len();
                if let Some(last) = pieces.last_mut()
                    && last.span == span
                    && last.bytes.end == from
                    && last.style == g.style
                {
                    last.bytes.end = to;
                } else {
                    pieces.push(Piece {
                        span,
                        bytes: from..to,
                        style: g.style,
                    });
                }
            }
            rows.push(VisualRow {
                line: line_index,
                pieces,
                origin,
            });
        }
    }
    rows
}

/// A document's own reading position, independent of the conversation and other outputs.
pub(super) struct Viewport {
    pub top: usize,
    pub follow: bool,
    pub unseen: usize,
    pub area: Rect,
    anchor: Option<Anchor>,
    revision: Option<usize>,
    width: u16,
    total: usize,
    height: u16,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            top: 0,
            follow: true,
            unseen: 0,
            area: Rect::default(),
            anchor: None,
            revision: None,
            width: 0,
            total: 0,
            height: 0,
        }
    }
}

impl Viewport {
    pub fn update(&mut self, log: &Log, area: Rect) {
        if area.is_empty() {
            self.area = area;
            return;
        }
        // Observe growth at the previous width before a simultaneous resize.
        if self.revision.is_some() && self.revision != Some(log.revision) && !self.follow {
            let old = log.prepare(self.width);
            self.unseen += old.total.saturating_sub(self.total).max(1);
        }
        let prepared = log.prepare(area.width);
        let max = prepared.total.saturating_sub(area.height as usize);
        self.top = if self.follow {
            max
        } else {
            self.anchor
                .map_or(self.top, |a| prepared.locate(a))
                .min(max)
        };
        self.area = area;
        self.width = area.width;
        self.height = area.height;
        self.total = prepared.total;
        self.revision = Some(prepared.revision);
        self.anchor = prepared.anchor(self.top);
        if self.follow {
            self.unseen = 0;
        }
    }
    pub fn max_scroll(&self) -> usize {
        self.total.saturating_sub(self.height as usize)
    }
    pub fn scroll(&mut self, log: &Log, delta: isize) {
        if self.area.is_empty() {
            return;
        }
        let prepared = log.prepare(self.area.width);
        let max = prepared.total.saturating_sub(self.area.height as usize);
        self.top = self.top.saturating_add_signed(delta).min(max);
        self.follow = self.top == max;
        self.anchor = prepared.anchor(self.top);
        if self.follow {
            self.unseen = 0;
        }
    }
    pub fn home(&mut self, log: &Log) {
        self.top = 0;
        self.follow = false;
        self.anchor = log.prepare(self.area.width).anchor(0);
    }
    pub fn end(&mut self) {
        self.follow = true;
        self.unseen = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::super::app::ToolStatus;
    use super::*;
    use ratatui::{
        Terminal,
        backend::TestBackend,
        widgets::{Paragraph, Wrap},
    };

    fn assert_matches_uncached(log: &Log, width: u16, height: u16, offset: u16) {
        let entries: Vec<_> = log.entries.iter().map(|e| e.entry.clone()).collect();
        let text = ui::log_text(&entries, width);
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let mut cached = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut reference = Terminal::new(TestBackend::new(width, height)).unwrap();
        cached
            .draw(|f| {
                let mut rendered = log.prepare(width);
                assert_eq!(rendered.total, paragraph.line_count(width));
                rendered.paint(f.area(), offset as usize, f.buffer_mut());
            })
            .unwrap();
        reference
            .draw(|f| f.render_widget(paragraph.clone().scroll((offset, 0)), f.area()))
            .unwrap();
        assert_eq!(cached.backend().buffer(), reference.backend().buffer());
    }

    #[test]
    fn cached_view_matches_full_render_after_mutations_and_resize() {
        let mut log = Log::from(vec![
            Entry::User("a long prompt that wraps onto several lines".into()),
            Entry::Assistant("**hello**\n\n```rust\nlet x = 1;\n```\n\n| key | value |\n|---|---|\n| first | a long value that wraps |".into()),
        ]);
        for (width, height, offset) in [(40, 10, 0), (12, 4, 2), (40, 3, 1)] {
            assert_matches_uncached(&log, width, height, offset);
        }
        if let Some(Entry::Assistant(text)) = log.last_mut() {
            text.push_str("\nmore text");
        }
        assert_matches_uncached(&log, 20, 5, 1);
        log.push(Entry::Tool {
            name: "edit_file".into(),
            arguments: r#"{"old_string":"a\nb","new_string":"a\nc"}"#.into(),
            agent: None,
            status: ToolStatus::Running,
        });
        assert_matches_uncached(&log, 30, 12, 0);
        log.update_where(
            |e| matches!(e, Entry::Tool { .. }),
            |e| {
                if let Entry::Tool { status, .. } = e {
                    *status = ToolStatus::Done;
                }
            },
        );
        assert_matches_uncached(&log, 30, 12, 0);
        log.retain(|e| !matches!(e, Entry::Tool { .. }));
        assert_matches_uncached(&log, 30, 12, 0);
        log.clear();
        assert_matches_uncached(&log, 30, 12, 0);
        log = vec![Entry::Info("session resumed".into())].into();
        assert_matches_uncached(&log, 30, 12, 0);
    }

    #[test]
    fn unchanged_frames_reuse_text_and_viewport() {
        let mut log = Log::from(vec![
            Entry::Assistant("**finished**".into()),
            Entry::Assistant("stream".into()),
        ]);
        let area = Rect::new(2, 1, 25, 4);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 10));
        for _ in 0..100 {
            log.prepare(area.width).paint(area, 0, &mut buffer);
        }
        assert_eq!(log.cache.borrow().builds, 1);
        assert_eq!(log.cache.borrow().paints, 1);
        if let Some(Entry::Assistant(text)) = log.last_mut() {
            text.push_str(" delta");
        }
        assert!(log.entries[0].text.get().is_some());
        assert!(log.entries[1].text.get().is_none());
        log.prepare(area.width).paint(area, 0, &mut buffer);
        assert_eq!(log.cache.borrow().builds, 2);
        assert_eq!(log.cache.borrow().paints, 2);
        // Geometry changes lay out the cached documents without parsing them again.
        log.prepare(15)
            .paint(Rect::new(0, 0, 15, 3), 1, &mut buffer);
        assert_eq!(log.cache.borrow().builds, 3);
        assert_eq!(log.cache.borrow().paints, 3);
    }

    #[test]
    fn whitespace_unicode_and_styles_match_paragraph() {
        for content in [
            "    indented words   with spaces",
            "a\t b\u{00a0}c\u{200b}d",
            "界界 e\u{301}  **bold**  end",
            "aaaaaaaaaaaaaaaaaaaaaa",
            "   ",
            "\n\n",
        ] {
            let log = Log::from(vec![Entry::Assistant(content.into())]);
            for width in 1..16 {
                for offset in 0..5 {
                    assert_matches_uncached(&log, width, 4, offset);
                }
            }
        }
    }

    #[test]
    fn long_documents_and_single_lines_address_rows_past_u16() {
        let log = Log::from(vec![Entry::Info(
            (0..80000).map(|i| format!("row{i}\n")).collect(),
        )]);
        let prepared = log.prepare(20);
        assert!(prepared.total > 80000);
        assert!(prepared.window(65536, 1).to_string().contains("row65536"));
        drop(prepared);
        let log = Log::from(vec![Entry::Assistant(format!("{}Z", "a".repeat(140000)))]);
        let prepared = log.prepare(2);
        assert!(prepared.total > 65536);
        assert!(prepared.window(70000, 1).to_string().contains('Z'));
        drop(prepared);
        let log = Log::from(vec![Entry::Assistant(format!(
            "**{}Z**",
            "界e\u{301}".repeat(70000)
        ))]);
        let prepared = log.prepare(3);
        assert_eq!(prepared.window(65536, 1).to_string(), "界e\u{301}");
        assert!(prepared.window(70000, 1).to_string().contains('Z'));
    }

    #[test]
    fn viewport_preserves_source_across_growth_resize_and_empty_areas() {
        let mut log = Log::from(vec![Entry::Info(
            (0..100)
                .map(|i| format!("passage-{i} words words words words\n"))
                .collect(),
        )]);
        let mut view = Viewport::default();
        view.update(&log, Rect::new(0, 0, 30, 8));
        view.scroll(&log, -35);
        let anchor = view.anchor.unwrap();
        let before = view.top;
        let unseen = view.unseen;
        view.update(&log, Rect::new(0, 0, 12, 8));
        assert_eq!(view.unseen, unseen);
        assert_eq!(log.prepare(12).rows[view.top].origin.entry, anchor.entry);
        assert_eq!(log.prepare(12).rows[view.top].origin.line, anchor.line);
        view.update(&log, Rect::new(0, 0, 30, 8));
        assert_eq!(view.top, before);
        log.push(Entry::Info("new text\n".repeat(10)));
        view.update(&log, Rect::new(0, 0, 20, 8));
        assert!(view.unseen > 0);
        assert_eq!(log.prepare(20).rows[view.top].origin.line, anchor.line);
        let top = view.top;
        view.update(&log, Rect::default());
        assert_eq!(view.top, top);
        assert!(!view.follow);
        view.update(&log, Rect::new(0, 0, 30, 8));
        view.end();
        view.update(&log, Rect::new(0, 0, 30, 8));
        assert_eq!(view.unseen, 0);
        assert_eq!(view.top, log.prepare(30).total - 8);
    }

    #[test]
    fn same_row_growth_sets_unseen_and_clear_does_not_reuse_source_identity() {
        let mut log = Log::from(vec![Entry::Info("short".into())]);
        let mut view = Viewport::default();
        view.update(&log, Rect::new(0, 0, 80, 1));
        view.home(&log);
        let first = log.entries[0].key;
        if let Some(Entry::Info(s)) = log.last_mut() {
            s.push('!');
        }
        view.update(&log, Rect::new(0, 0, 80, 1));
        assert!(view.unseen > 0);
        log.clear();
        log.push(Entry::Info("replacement".into()));
        assert!(log.entries[0].key > first);
    }

    #[test]
    fn tables_reflow_after_resize_and_streamed_cell_updates() {
        let mut log = Log::from(vec![Entry::Assistant(
            "| key | value |\n|---|---|\n| a | abcdefghijklmnop |".into(),
        )]);
        let wide = log.prepare(40).text.to_string();
        let narrow = log.prepare(15).text.to_string();
        assert_ne!(wide, narrow);
        assert!(
            log.prepare(15)
                .text
                .lines
                .iter()
                .all(|line| line.width() <= 15)
        );
        assert_eq!(log.prepare(40).text.to_string(), wide);
        if let Some(Entry::Assistant(text)) = log.last_mut() {
            text.push_str("\n| b | more text |");
        }
        let rendered = log.prepare(15);
        assert!(rendered.text.lines.iter().all(|line| line.width() <= 15));
        assert!(rendered.text.to_string().contains("more"));
    }
}
