use std::time::Instant;

use ratatui::Frame;
use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::app::{
    APPROVAL_OPTIONS, App, Approval, DECLINE_OPTION, Entry, FlashKind, Phase, Selection, ToolStatus,
};
use super::{
    info, markdown,
    sidebar::{Screen, Sidebar},
};
use crate::domain::message::Access;

const TOOL_OUTPUT_PREVIEW: usize = 8;
const DIFF_PREVIEW: usize = 20;
/// Above this many old×new line pairs the LCS table is skipped and the edit shown as remove-all, add-all.
const DIFF_MAX_CELLS: usize = 250_000;
const MAX_INPUT_ROWS: usize = 6;
/// Upper bound of the panel above the input, as a share of the screen height.
const PANEL_SHARE_PCT: usize = 40;
/// Share of the log area taken by the subagent pane; below the minimum width it goes underneath.
const PANE_SHARE_PCT: u16 = 45;
const SIDE_PANE_MIN_WIDTH: u16 = 100;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
// Markers must be single-width and without an emoji variant, or terminals disagree on their size.
const PROMPT: &str = "❯ ";
pub(super) const TOOL_MARK: &str = "●";
// Static: blinking draws the eye, and the status line's spinner already shows activity.
pub(super) const TOOL_RUNNING_MARK: &str = "○";
const SUBAGENT_MARK: &str = "↳";
const AGENT_MARK: &str = "◇";
const WAIT_MARK: &str = "⏳";
pub(super) const OUTPUT_BAR: &str = "│";
const NEWLINE_MARK: &str = " ↵ ";
const UNSEEN_MARK: &str = "↓";
pub(super) const OK_MARK: &str = "✓";
pub(super) const CROSS_MARK: &str = "✗";

pub fn draw(f: &mut Frame, app: &mut App, now: Instant) -> Option<u64> {
    // The input line is the decline reason; while a question is on display it is shown
    // only while the "no" option is highlighted, with the question panel as the focus.
    let decline = app
        .approval()
        .is_some_and(|a| a.choice == Some(DECLINE_OPTION));
    let prompt = if decline { "Reason: " } else { PROMPT };
    let width = (f.area().width as usize)
        .saturating_sub(prompt.width())
        .max(1);
    let inspecting =
        app.sidebar.is_open() && !app.sidebar.command_entry && app.approval().is_none();
    let input = if inspecting {
        "Esc close to write · / command"
    } else {
        &app.input
    };
    let (rows, cur_row, cur_col) =
        input_lines(input, if inspecting { 0 } else { app.cursor }, width);
    let input_rows = rows.len().clamp(1, MAX_INPUT_ROWS);
    let accent = match app.access {
        Access::Plan => Color::Cyan,
        _ => Color::LightBlue,
    };
    let panel_cap = (f.area().height as usize * PANEL_SHARE_PCT / 100).max(1);
    let (panel, keep) = panel_lines(app, f.area().width as usize, panel_cap, accent, now);
    // The live row is always there, so the log doesn't jump when a turn starts or ends.
    let [log_area, live_area, panel_area, input_area, status_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(panel.len().min(panel_cap) as u16),
        Constraint::Length(input_rows as u16 + 2),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let log_area = if app.sidebar.is_open() {
        let side = log_area.width >= SIDE_PANE_MIN_WIDTH;
        let [main, pane] = if side {
            Layout::horizontal([Constraint::Min(1), Constraint::Percentage(PANE_SHARE_PCT)])
                .areas(log_area)
        } else {
            Layout::vertical([Constraint::Min(1), Constraint::Percentage(PANE_SHARE_PCT)])
                .areas(log_area)
        };
        sidebar_pane(f, pane, &mut app.sidebar, side, now);
        // A drag inside the pane copies its text; the flag stays for the main log otherwise.
        let copied = if app.copy && app.sidebar.selection.is_some() {
            app.copy = false;
            app.sidebar
                .selection
                .and_then(|sel| app.sidebar.selection_text(sel))
                .filter(|text| !text.is_empty())
        } else {
            None
        };
        if let Some(text) = copied {
            app.clipboard.copy(&text);
            app.notify(FlashKind::Ok, format!("{OK_MARK} copied"));
        }
        main
    } else {
        log_area
    };

    if app.scroll == 0 {
        app.main_view.end();
    } else {
        let old_max = app.main_view.max_scroll();
        let desired = old_max.saturating_sub(app.scroll);
        let delta = desired as isize - app.main_view.top as isize;
        if delta != 0 {
            app.main_view.scroll(&app.log, delta);
        }
    }
    if app.log_area != log_area {
        app.selection = None;
    }
    app.main_view.update(&app.log, log_area);
    let mut log = app.log.prepare(log_area.width);
    if !log_area.is_empty() {
        app.log_total = log.total;
        app.scroll = log
            .total
            .saturating_sub(log_area.height as usize)
            .saturating_sub(app.main_view.top);
        app.unseen = app.main_view.unseen;
    }
    app.log_area = log_area;
    let offset = app.main_view.top;
    let copied = if std::mem::take(&mut app.copy) {
        app.selection
            .map(|sel| selected_text(&mut log, log_area.width, sel))
            .filter(|text| !text.is_empty())
    } else {
        None
    };
    log.paint(log_area, offset, f.buffer_mut());
    drop(log);
    if let Some(text) = copied {
        app.clipboard.copy(&text);
        app.notify(FlashKind::Ok, format!("{OK_MARK} copied"));
    }
    if let Some(sel) = app.selection {
        highlight(f.buffer_mut(), log_area, offset, sel);
    }
    f.render_widget(live_line(app, now), live_area);
    if let Some(flash) = app.flash() {
        let color = match flash.kind {
            FlashKind::Info => Color::DarkGray,
            FlashKind::Ok => Color::Green,
            FlashKind::Error => Color::LightRed,
        };
        let line = Line::from(Span::styled(
            format!("{} ", flash.text),
            Style::new().fg(color),
        ));
        // Right-aligned over the live line, which it may cover when long.
        let w = (line.width() as u16).min(live_area.width);
        let row = Rect {
            x: live_area.right() - w,
            width: w,
            ..live_area
        };
        f.render_widget(Clear, row);
        f.render_widget(line, row);
    }
    let skip = (keep as u16 + 1).saturating_sub(panel_area.height);
    f.render_widget(Paragraph::new(panel).scroll((skip, 0)), panel_area);

    // With a question on display the input line is hidden unless the "no" option is
    // highlighted; the area stays blank, keeping the layout stable.
    if !app.approval().is_some() || decline {
        let first = (cur_row + 1).saturating_sub(input_rows);
        let visible: Vec<Line> = rows
            .into_iter()
            .enumerate()
            .skip(first)
            .take(input_rows)
            .map(|(i, r)| {
                if i == 0 && first == 0 {
                    Line::from(vec![
                        Span::styled(prompt, Style::new().fg(accent).bold()),
                        Span::raw(r),
                    ])
                } else {
                    Line::from(r)
                }
            })
            .collect();
        f.render_widget(
            Paragraph::new(visible).block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(Style::new().fg(Color::Gray)),
            ),
            input_area,
        );
        let cursor_col = if first == 0 && cur_row == 0 {
            cur_col + prompt.width()
        } else {
            cur_col
        };
        if !inspecting {
            f.set_cursor_position(Position::new(
                input_area.x + cursor_col as u16,
                input_area.y + 1 + (cur_row - first) as u16,
            ));
        }
    }
    let status = status_line(app, status_area.width as usize);
    let used = status.width();
    f.render_widget(status, status_area);
    // Styled as a span: a line's own style would be applied over the whole area, recoloring the status.
    let location = Line::from(Span::styled(
        format!("{} ", app.location),
        Style::new().fg(Color::DarkGray),
    ));
    // Hidden when it would overlap the status.
    if used + location.width() < status_area.width as usize {
        f.render_widget(location.right_aligned(), status_area);
    }
    app.approval()
        .filter(|_| !panel_area.is_empty())
        .map(|a| a.presentation_id)
}

/// Draw only the selected document; unselected retained logs are not prepared.
fn sidebar_pane(f: &mut Frame, area: Rect, sidebar: &mut Sidebar, side: bool, now: Instant) {
    let back = matches!(sidebar.screen, Screen::AgentOutput(_));
    let hint = if back {
        "Esc close · ← list"
    } else {
        "Esc close"
    };
    let label = match sidebar.screen {
        Screen::AgentList => "Agents".into(),
        Screen::Mcp => "MCP".into(),
        Screen::Stats => "Stats".into(),
        Screen::Map => "Map".into(),
        Screen::AgentOutput(id) => sidebar
            .get(id)
            .map(|r| {
                let elapsed = r
                    .ended
                    .unwrap_or(now)
                    .saturating_duration_since(r.started)
                    .as_secs();
                let tool = r
                    .last_tool
                    .as_ref()
                    .map(|t| format!(" · last tool {t}"))
                    .unwrap_or_default();
                let retry = if matches!(r.state, super::sidebar::State::Retrying(_)) {
                    format!(" ({}s delay)", r.retry_delay.as_secs())
                } else {
                    String::new()
                };
                format!(
                    "{}{retry}{} · {elapsed}s · {}{tool}",
                    r.state.label(),
                    if r.truncated { " (truncated)" } else { "" },
                    r.execution.label
                )
            })
            .unwrap_or_default(),
        Screen::Closed => String::new(),
    };
    let title = format!(
        " {hint} {}",
        truncate(
            &label,
            (area.width as usize).saturating_sub(hint.width() + 3)
        )
    );
    let block = Block::default()
        .borders(if side { Borders::LEFT } else { Borders::TOP })
        .border_style(Style::new().fg(Color::Gray));
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Always reserve a real heading row, including when a side border has no top edge.
    let heading = Rect::new(inner.x, inner.y, inner.width, inner.height.min(1));
    let content = Rect::new(
        inner.x,
        inner.y.saturating_add(heading.height),
        inner.width,
        inner.height.saturating_sub(heading.height),
    );
    sidebar.area = content;
    sidebar.back = if back { heading } else { Rect::default() };
    sidebar.hits.clear();
    let heading_text = &title;
    f.render_widget(
        Line::styled(heading_text, Style::new().fg(Color::Magenta)),
        heading,
    );
    match sidebar.screen {
        Screen::AgentList => {
            let pos = sidebar
                .selected
                .and_then(|id| sidebar.records.iter().position(|r| r.execution.id == id))
                .unwrap_or(0);
            let height = content.height as usize;
            if pos < sidebar.list_top {
                sidebar.list_top = pos;
            }
            if height > 0 && pos >= sidebar.list_top + height {
                sidebar.list_top = pos + 1 - height;
            }
            if sidebar.records.is_empty() {
                f.render_widget(
                    Paragraph::new("No running agents. /agents list shows definitions."),
                    content,
                );
            }
            for (row, r) in sidebar
                .records
                .iter()
                .skip(sidebar.list_top)
                .take(height)
                .enumerate()
            {
                let rect = Rect::new(content.x, content.y + row as u16, content.width, 1);
                let line = Line::from(format!(
                    "{} · {} · {}",
                    r.execution.label,
                    r.state.label(),
                    r.task.replace('\n', " ")
                ));
                f.render_widget(
                    if sidebar.selected == Some(r.execution.id) {
                        line.reversed()
                    } else {
                        line
                    },
                    rect,
                );
                sidebar.hits.push((rect, r.execution.id));
            }
        }
        Screen::AgentOutput(id) => {
            if let Some(r) = sidebar.get_mut(id) {
                r.viewport.update(&r.log, content);
                r.log
                    .prepare(content.width)
                    .paint(content, r.viewport.top, f.buffer_mut());
                if r.viewport.unseen > 0 && heading.width > 40 {
                    f.render_widget(
                        Line::styled("↓ new · End", Style::new().fg(Color::Yellow)).right_aligned(),
                        heading,
                    );
                }
            }
            if let Some(sel) = sidebar.selection {
                let top = sidebar.get(id).map_or(0, |r| r.viewport.top);
                highlight(f.buffer_mut(), content, top, sel);
            }
        }
        Screen::Mcp => {
            sidebar.mcp_view.update(&sidebar.mcp, content);
            sidebar
                .mcp
                .prepare(content.width)
                .paint(content, sidebar.mcp_view.top, f.buffer_mut());
            if let Some(sel) = sidebar.selection {
                highlight(f.buffer_mut(), content, sidebar.mcp_view.top, sel);
            }
        }
        Screen::Stats => {
            sidebar.stats_view.update(&sidebar.stats, content);
            sidebar.stats.prepare(content.width).paint(
                content,
                sidebar.stats_view.top,
                f.buffer_mut(),
            );
            if let Some(sel) = sidebar.selection {
                highlight(f.buffer_mut(), content, sidebar.stats_view.top, sel);
            }
        }
        Screen::Map => {
            sidebar.map_view.update(&sidebar.map, content);
            sidebar
                .map
                .prepare(content.width)
                .paint(content, sidebar.map_view.top, f.buffer_mut());
            if let Some(sel) = sidebar.selection {
                highlight(f.buffer_mut(), content, sidebar.map_view.top, sel);
            }
        }
        Screen::Closed => {}
    }
}

fn highlight(buf: &mut Buffer, area: Rect, offset: usize, sel: Selection) {
    let ((l0, c0), (l1, c1)) = sel.range();
    for row in 0..area.height {
        let line = offset + row as usize;
        if line < l0 || line > l1 {
            continue;
        }
        let from = if line == l0 { c0 } else { 0 };
        let to = if line == l1 { c1 } else { area.width - 1 };
        buf.set_style(
            Rect::new(area.x + from, area.y + row, to - from + 1, 1),
            Style::new().add_modifier(Modifier::REVERSED),
        );
    }
}

/// Renders only the selected wrapped lines off-screen and reads the cells back, so the text
/// matches what was highlighted even where it has scrolled out of view.
pub(super) fn selected_text(log: &mut super::log::Rendered, width: u16, sel: Selection) -> String {
    let ((l0, c0), (l1, c1)) = sel.range();
    if width == 0 {
        return String::new();
    }
    let mut lines = Vec::new();
    for first in (l0..=l1).step_by(128) {
        let height = (l1 - first + 1).min(128) as u16;
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        log.paint(area, first, &mut buf);
        for y in 0..height {
            let row = first + y as usize;
            let from = if row == l0 { c0 } else { 0 };
            let to = if row == l1 { c1 } else { width - 1 };
            let mut line = String::new();
            let mut hidden = 0;
            for x in 0..width {
                let sym = buf[(x, y)].symbol();
                if hidden > 0 {
                    hidden -= 1;
                    continue;
                }
                hidden = buf[(x, y)].cell_width().saturating_sub(1) as usize;
                if (from..=to).contains(&x) {
                    line.push_str(sym);
                }
            }
            lines.push(line.trim_end().to_string());
        }
    }
    lines.join("\n")
}

/// The panel between the log and the input shows one thing at a time, by priority:
/// a pending approval, slash-command completions, background subagents and queued messages. Returns its lines,
/// sized to the content, and the row to keep visible if they exceed `cap`.
fn panel_lines(
    app: &App,
    width: usize,
    cap: usize,
    accent: Color,
    now: Instant,
) -> (Vec<Line<'static>>, usize) {
    if let Some(a) = app.approval() {
        let lines = approval_lines(a, width, cap, accent);
        let last = lines.len().saturating_sub(1);
        return (lines, last);
    }
    let items = if app.sidebar.is_open() && !app.sidebar.command_entry {
        Vec::new()
    } else {
        app.completions()
    };
    if !items.is_empty() {
        let selected = app.completion.min(items.len() - 1);
        let name_width = items.iter().map(|c| c.label.len()).max().unwrap_or(0) + 1;
        let lines = items
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let line = Line::from(vec![
                    Span::raw(format!(" {:<name_width$}", c.label)),
                    Span::styled(format!(" {} ", c.desc), Style::new().dim()),
                ]);
                if i == selected { line.reversed() } else { line }
            })
            .collect();
        return (lines, selected);
    }
    // Newest last, nearest the input; overflow hides the oldest.
    let background = app.background_runs.iter().map(|b| {
        let tool = b
            .tool
            .as_deref()
            .map(|t| format!(" · {}", display_name(t)))
            .unwrap_or_default();
        Line::from(vec![
            Span::styled(
                format!("{AGENT_MARK} {}{tool} ", b.label),
                Style::new().fg(Color::Magenta),
            ),
            Span::styled(elapsed(b.started, now), Style::new().dim()),
        ])
    });
    let lines: Vec<Line> = background
        .chain(app.queued.iter().map(|m| {
            let first = m.lines().next().unwrap_or_default();
            let shown = truncate(first, width.saturating_sub(4));
            let shown = if m.contains('\n') && !shown.ends_with('…') {
                shown + "…"
            } else {
                shown
            };
            Line::styled(format!("{WAIT_MARK} {shown}"), Style::new().dim())
        }))
        .collect();
    let last = lines.len().saturating_sub(1);
    (lines, last)
}

/// Title, a preview of what the call will do and the options on one row.
/// The preview is cut to fit `cap` so the options always stay visible.
fn approval_lines(a: &Approval, width: usize, cap: usize, accent: Color) -> Vec<Line<'static>> {
    let mut title = vec![Span::styled(
        match &a.agent {
            Some(agent) => format!("Allow {agent}: {}?", display_name(&a.name)),
            None => format!("Allow {}?", display_name(&a.name)),
        },
        Style::new().fg(Color::Magenta).bold(),
    )];
    // For `run` the summary is the command itself, already shown in full below.
    if a.name != "run" {
        title.push(Span::styled(
            format!(" {}", truncate(&tool_summary(&a.name, &a.arguments), width)),
            Style::new().dim(),
        ));
    }
    let mut lines = vec![Line::from(title)];
    let room = cap.saturating_sub(2);
    // Hard-wrapped rather than truncated: the whole command must be visible to approve it.
    let dim = Style::new().dim();
    let preview: Vec<(Style, String)> = approval_preview(&a.name, &a.arguments)
        .iter()
        .flat_map(|l| {
            let style = if is_edit(&a.name) {
                l.chars().next().map_or(dim, diff_style)
            } else {
                dim
            };
            let chars: Vec<char> = l.chars().collect();
            let chunks: Vec<String> = chars
                .chunks(width.saturating_sub(4).max(1))
                .map(|c| c.iter().collect())
                .collect();
            if chunks.is_empty() {
                vec![(style, String::new())]
            } else {
                chunks.into_iter().map(|c| (style, c)).collect()
            }
        })
        .collect();
    let shown = if preview.len() > room {
        room.saturating_sub(1)
    } else {
        preview.len()
    };
    lines.extend(
        preview[..shown]
            .iter()
            .map(|(style, l)| Line::styled(format!("  {OUTPUT_BAR} {l}"), *style)),
    );
    if shown < preview.len() && room > 0 {
        lines.push(Line::styled(
            format!("  {OUTPUT_BAR} … {} more lines", preview.len() - shown),
            dim,
        ));
    }
    let mut options = Vec::new();
    for (i, label) in APPROVAL_OPTIONS.iter().enumerate() {
        let text = format!(" {label} ");
        options.push(if Some(i) == a.choice {
            Span::styled(text, Style::new().fg(accent).bold().reversed())
        } else {
            Span::raw(text)
        });
        options.push(Span::raw(" "));
    }
    if a.choice.is_none() {
        options.push(Span::raw("←/→/Tab choose, Enter confirm"));
    }
    lines.push(Line::from(options));
    lines
}

/// What a call needing approval will do, one string per line.
fn approval_preview(name: &str, arguments: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return vec!["invalid arguments".into()];
    };
    let str_arg = |k: &str| v.get(k).and_then(|x| x.as_str());
    let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
    match name {
        "run" if str_arg("command").is_some() => lines(str_arg("command").unwrap_or_default()),
        _ if is_edit(name) && str_arg("old_string").is_some() => line_diff(
            str_arg("old_string").unwrap_or_default(),
            str_arg("new_string").unwrap_or_default(),
        )
        .into_iter()
        .map(|(c, l)| format!("{c} {l}"))
        .collect(),
        "write_file" if str_arg("content").is_some() => {
            lines(str_arg("content").unwrap_or_default())
        }
        _ => match v.as_object() {
            Some(args) => args
                .iter()
                .flat_map(|(key, value)| lines(&format!("{key}: {}", argument_value(value))))
                .collect(),
            None => lines(&argument_value(&v)),
        },
    }
}

/// Splits on newlines, then hard-wraps by chars so the cursor position is trivially computable.
/// Returns the rows and the cursor's (row, col).
fn input_lines(input: &str, cursor: usize, width: usize) -> (Vec<String>, usize, usize) {
    let mut lines = Vec::new();
    let mut pos = (0, 0);
    let mut start = 0;
    for logical in input.split('\n') {
        let chars: Vec<char> = logical.chars().collect();
        if (start..=start + chars.len()).contains(&cursor) {
            let off = cursor - start;
            pos = (lines.len() + off / width, off % width);
        }
        lines.extend(chars.chunks(width).map(|c| c.iter().collect::<String>()));
        if chars.len().is_multiple_of(width) {
            lines.push(String::new());
        }
        start += chars.len() + 1;
    }
    (lines, pos.0, pos.1)
}

fn status_line(app: &App, width: usize) -> Line<'static> {
    let mut spans = Vec::new();
    if app.access == Access::Plan {
        spans.push(Span::styled(
            " PLAN ",
            Style::new().fg(Color::Black).bg(Color::Cyan).bold(),
        ));
    }
    spans.push(Span::raw(format!(" {} ", app.model_label())));
    if let Some(think) = &app.think {
        spans.push(Span::styled(
            format!("· think {think} "),
            Style::new().fg(Color::DarkGray),
        ));
    }
    if let Some(u) = &app.usage {
        // Details are in `/stats`.
        let (s, fg) = match u.window.filter(|&w| w > 0) {
            Some(w) => {
                let pct = u.used as u64 * 100 / w as u64;
                let fg = match pct {
                    0..50 => Color::DarkGray,
                    50..75 => Color::Gray,
                    _ => Color::LightRed,
                };
                (format!("· ctx {}", kilo(u.used)), fg)
            }
            None => (format!("· ctx {}", kilo(u.used)), Color::DarkGray),
        };
        spans.push(Span::styled(s, Style::new().fg(fg)));
    }
    let mut alerts = Vec::new();
    if app.unseen > 0 {
        alerts.push(Span::styled(
            format!(" · {UNSEEN_MARK} {} new lines", app.unseen),
            Style::new().fg(Color::Yellow),
        ));
    }
    if app.quit_armed {
        alerts.push(Span::styled(
            " · Ctrl+C again to quit",
            Style::new().fg(Color::Yellow).bold(),
        ));
    }
    if !app.always.is_empty() {
        // Keep the tool list within a third of the row and leave room for alerts.
        let used: usize = spans.iter().chain(&alerts).map(Span::width).sum();
        let room = width.saturating_sub(used).min(width / 3);
        let tools = app.always.iter().cloned().collect::<Vec<_>>().join(", ");
        let full = format!(" · auto {tools}");
        let compact = format!(" · auto {}", app.always.len());
        if let Some(text) = [full, compact].into_iter().find(|s| s.width() <= room) {
            spans.push(Span::styled(text, Style::new().fg(Color::Yellow)));
        }
    }
    spans.extend(alerts);
    Line::from(spans)
}

fn live_line(app: &App, now: Instant) -> Line<'static> {
    // A pending approval has the panel as its foreground indicator.
    let foreground = app.is_running() && app.approval().is_none();
    let jobs = app.running_jobs();
    if !foreground && jobs == 0 {
        return Line::default();
    }
    let icon = SPINNER[spinner_frame(app.animation_started, now)];
    let style = Style::new().fg(Color::Magenta).bold();
    let mut spans = vec![Span::styled(format!("{icon} "), style)];
    if foreground {
        let (label, time) = phase_label(&app.phase, now);
        spans.push(Span::styled(format!("{label} "), style));
        spans.push(Span::styled(time, Style::new().dim()));
    }
    if jobs > 0 {
        if foreground {
            spans.push(Span::styled(" · ", Style::new().dim()));
        }
        let suffix = if jobs == 1 { "" } else { "s" };
        spans.push(Span::styled(
            format!("{jobs} background job{suffix} running"),
            style,
        ));
    }
    Line::from(spans)
}

fn phase_label((phase, started): &(Phase, Instant), now: Instant) -> (String, String) {
    match phase {
        Phase::Waiting => ("waiting".to_string(), elapsed(*started, now)),
        Phase::Thinking => ("thinking".to_string(), elapsed(*started, now)),
        Phase::Writing => ("writing".to_string(), elapsed(*started, now)),
        Phase::Running(name) => (format!("running {name}"), elapsed(*started, now)),
        // Counts down to the retry, then times the retried request like `Waiting`.
        Phase::Retrying { reason, until } => match until.checked_duration_since(now) {
            Some(left) => (reason.clone(), format!("retry in {}s", left.as_secs() + 1)),
            None => ("waiting".to_string(), elapsed(*until, now)),
        },
    }
}

fn spinner_frame(started: Instant, now: Instant) -> usize {
    (now.saturating_duration_since(started).as_millis() / 100 % SPINNER.len() as u128) as usize
}

fn elapsed(since: Instant, now: Instant) -> String {
    let secs = now.saturating_duration_since(since).as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn kilo(n: u32) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.0)
    }
}

pub(super) fn compact_separator(width: u16) -> Line<'static> {
    Line::styled("─".repeat(width as usize), Style::new().fg(Color::DarkGray))
}

pub(super) fn log_text(log: &[Entry], width: u16) -> Text<'static> {
    let mut lines: Vec<Line> = Vec::new();
    for entry in log.iter() {
        match entry {
            Entry::User(t) => {
                for (i, l) in t.lines().enumerate() {
                    let prefix = if i == 0 { PROMPT } else { "  " };
                    lines.push(Line::from(format!("{prefix}{l}")).bold().fg(Color::Blue));
                }
            }
            Entry::Assistant(t) | Entry::CompactSummary(t) => {
                if matches!(entry, Entry::CompactSummary(_)) {
                    lines.push(compact_separator(width));
                    lines.push(Line::default());
                }
                lines.extend(markdown::parse(t).render(width).lines);
            }
            Entry::Tool {
                name,
                arguments,
                agent,
                status,
            } => {
                let marker_style = Style::new().fg(Color::Magenta).bold();
                let mark = match status {
                    ToolStatus::Running => TOOL_RUNNING_MARK,
                    _ => TOOL_MARK,
                };
                let mut spans = match agent {
                    Some(a) => vec![
                        Span::styled(format!("  {SUBAGENT_MARK} "), marker_style),
                        Span::styled(
                            format!("{a} {} ", display_name(name)),
                            Style::new().fg(Color::Magenta),
                        ),
                    ],
                    None => vec![
                        Span::styled(format!("{mark} "), marker_style),
                        Span::styled(
                            format!("{} ", display_name(name)),
                            Style::new().fg(Color::Magenta).bold(),
                        ),
                    ],
                };
                spans.push(Span::styled(
                    truncate(&tool_summary(name, arguments), 200),
                    Style::new().dim(),
                ));
                lines.push(Line::from(spans));
                if agent.is_none() && is_edit(name) {
                    lines.extend(edit_diff_lines(arguments));
                }
            }
            Entry::ToolOutput {
                text,
                is_error,
                agent,
            } => {
                let indent = if agent.is_some() { "    " } else { "  " };
                let style = if *is_error {
                    Style::new().fg(Color::Red)
                } else {
                    Style::new().add_modifier(Modifier::DIM)
                };
                let total = text.lines().count();
                for l in text.lines().take(TOOL_OUTPUT_PREVIEW) {
                    lines.push(Line::styled(format!("{indent}{OUTPUT_BAR} {l}"), style));
                }
                if total > TOOL_OUTPUT_PREVIEW {
                    lines.push(Line::styled(
                        format!(
                            "{indent}{OUTPUT_BAR} … {} more lines",
                            total - TOOL_OUTPUT_PREVIEW
                        ),
                        style,
                    ));
                }
            }
            Entry::Info(t) => lines.extend(
                t.lines()
                    .map(|l| Line::styled(l.to_string(), Style::new().dim())),
            ),
            Entry::Error(t) => lines.extend(
                t.lines()
                    .map(|l| Line::styled(l.to_string(), Style::new().fg(Color::Red))),
            ),
            Entry::Mcp(pane) => lines.extend(info::mcp_lines(pane, width)),
            Entry::Stats(t) => lines.extend(info::stats_lines(t)),
            Entry::Map(t) => lines.extend(info::map_lines(t)),
        }
        lines.push(Line::default());
    }
    Text::from(lines)
}

fn is_edit(name: &str) -> bool {
    matches!(
        name,
        "edit_file"
            | "insert_after"
            | "replace_string"
            | "insert"
            | "delete_lines"
            | "replace_symbol"
            | "replace"
    )
}

fn edit_diff_lines(arguments: &str) -> Vec<Line<'static>> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return Vec::new();
    };
    let str_arg = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default();
    let diff = line_diff(str_arg("old_string"), str_arg("new_string"));
    let mut out: Vec<Line> = diff
        .iter()
        .take(DIFF_PREVIEW)
        .map(|(c, l)| Line::styled(format!("  {OUTPUT_BAR} {c} {l}"), diff_style(*c)))
        .collect();
    if diff.len() > DIFF_PREVIEW {
        out.push(Line::styled(
            format!("  {OUTPUT_BAR} … {} more lines", diff.len() - DIFF_PREVIEW),
            Style::new().dim(),
        ));
    }
    out
}

fn diff_style(mark: char) -> Style {
    match mark {
        '+' => Style::new().fg(Color::Green),
        '-' => Style::new().fg(Color::Red),
        _ => Style::new().dim(),
    }
}

/// Line diff by longest common subsequence: each line marked `' '`, `'-'` or `'+'`.
fn line_diff<'a>(old: &'a str, new: &'a str) -> Vec<(char, &'a str)> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    if n * m > DIFF_MAX_CELLS {
        let removed = a.into_iter().map(|l| ('-', l));
        return removed.chain(b.into_iter().map(|l| ('+', l))).collect();
    }
    // lcs[i][j]: LCS length of a[i..] and b[j..].
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::with_capacity(n.max(m));
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push(('-', a[i]));
            i += 1;
        } else {
            out.push(('+', b[j]));
            j += 1;
        }
    }
    out
}

/// Human-readable arguments for built-ins and arbitrary MCP tools.
fn tool_summary(name: &str, arguments: &str) -> String {
    if arguments.trim().is_empty() {
        return "no arguments".into();
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return "invalid arguments".into();
    };
    let fallback = || argument_value(&v).trim().replace('\n', NEWLINE_MARK);
    let str_arg = |k: &str| v.get(k).and_then(|x| x.as_str());
    let path = str_arg("path");
    match (name, path) {
        ("diff", _) if v["path"].is_null() && v["mode"] == "signatures" => {
            "local changes (signatures)".into()
        }
        ("diff", _) if v["path"].is_null() => "local changes".into(),
        ("diff", _) => {
            let mut label = argument_value(&v["path"]);
            if let Some(name) = str_arg("symbol") {
                label = format!("{name} in {label}");
            } else if !v["hunk"].is_null() {
                label.push_str(&format!(" hunks {}", argument_value(&v["hunk"])));
            }
            if let Some(mode) = str_arg("mode") {
                label.push_str(&format!(" ({mode})"));
            }
            if let Some(n) = v["context"].as_u64() {
                label.push_str(&format!(" -U{n}"));
            }
            label
        }
        ("outline", Some(p)) => p.to_string(),
        ("read" | "read_symbol", _) if v.get("symbol").is_some() => {
            let names = argument_value(&v["symbol"]);
            path.map_or_else(|| names.clone(), |p| format!("{names} in {p}"))
        }
        ("read", Some(p)) if v["outline"] == true => format!("outline {p}"),
        ("read" | "read_file", Some(p)) => {
            let offset = v.get("offset").and_then(|x| x.as_u64());
            let limit = v.get("limit").and_then(|x| x.as_u64());
            match (offset, limit) {
                (Some(o), Some(l)) => format!("{p}:{o}-{}", o + l.saturating_sub(1)),
                (Some(o), None) => format!("{p}:{o}-"),
                (None, Some(l)) => format!("{p}:1-{l}"),
                (None, None) => p.to_string(),
            }
        }
        ("read_symbol" | "find_usages" | "goto_definition", Some(p)) => match v.get("name") {
            Some(n) => {
                // Models sometimes encode a list of names as a JSON string.
                let decoded = n
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok());
                let names = match decoded {
                    Some(names) => names.join(", "),
                    None => argument_value(n),
                };
                format!("{names} in {p}")
            }
            _ if v.get("line").is_some() => match v.get("column") {
                Some(column) => format!(
                    "{p}:{}:{}",
                    argument_value(&v["line"]),
                    argument_value(column)
                ),
                None => format!("{p}:{}", argument_value(&v["line"])),
            },
            // Small files come back whole, so "outline" would be misleading.
            _ => p.to_string(),
        },
        ("grep", _) => match str_arg("pattern") {
            Some(pat) => {
                let mut summary = format!("/{pat}/ in {}", path.unwrap_or("."));
                if let Some(n) = v["context"].as_u64().filter(|&n| n > 0) {
                    summary.push_str(&format!(" (-C {n})"));
                }
                summary
            }
            None => fallback(),
        },
        ("list_dir", _) => path.unwrap_or(".").to_string(),
        ("write_file", Some(p)) => match str_arg("content") {
            Some(c) => format!("{p} ({} lines)", c.lines().count()),
            None => p.to_string(),
        },
        (_, Some(p)) if is_edit(name) => {
            if let Some(line) = v["line"].as_u64() {
                match str_arg("position") {
                    Some(position) => format!("{p}:{line} ({position})"),
                    None => format!("{p}:{line}"),
                }
            } else if let Some(symbol) = str_arg("symbol") {
                format!("{p} [{symbol}]")
            } else if let (Some(start), Some(end)) =
                (v["start_line"].as_u64(), v["end_line"].as_u64())
            {
                format!("{p}:{start}-{end}")
            } else if v.get("replace_all").and_then(|x| x.as_bool()) == Some(true) {
                format!("{p} (replace all)")
            } else {
                p.to_string()
            }
        }
        // A span can't hold line breaks, so multi-line scripts are flattened.
        ("run", _) => match str_arg("command") {
            Some(c) if v.get("background").and_then(|x| x.as_bool()) == Some(true) => {
                format!("{} &", c.trim().replace('\n', NEWLINE_MARK))
            }
            Some(c) => c.trim().replace('\n', NEWLINE_MARK),
            None => fallback(),
        },
        ("agent", _) => match (str_arg("agent"), str_arg("task")) {
            (Some(a), Some(t)) => format!("{a}: {}", t.trim().replace('\n', NEWLINE_MARK)),
            _ => fallback(),
        },
        ("job", _) => match v.get("id") {
            Some(id) if v.get("kill").and_then(|x| x.as_bool()) == Some(true) => {
                format!("stop #{}", argument_value(id))
            }
            Some(id) => format!("#{}", argument_value(id)),
            None => "list".into(),
        },
        ("skill", _) => match (str_arg("name"), str_arg("file")) {
            (Some(skill), Some(file)) => format!("{file} in {skill}"),
            (Some(skill), None) => skill.to_string(),
            _ => fallback(),
        },
        ("mcp", _) => {
            let target = match (str_arg("server"), str_arg("tool")) {
                (Some(server), Some(tool)) => format!("{server}/{tool}"),
                (Some(server), None) => server.into(),
                _ => "all tools".into(),
            };
            match str_arg("action") {
                Some("help") => format!("help {target}"),
                Some("call") => match v.get("arguments") {
                    Some(args) => format!(
                        "call {target}: {}",
                        argument_value(args).replace('\n', NEWLINE_MARK)
                    ),
                    None => format!("call {target}"),
                },
                _ => fallback(),
            }
        }
        (n, _) if n.contains("__") => match v.as_object() {
            Some(args) if args.len() == 1 => argument_value(args.values().next().unwrap())
                .trim()
                .replace('\n', NEWLINE_MARK),
            _ => fallback(),
        },
        _ => fallback(),
    }
}

/// Keep nested arguments readable without JSON punctuation or string escaping.
fn argument_value(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::String(s) => s.clone(),
        Value::Array(values) => values
            .iter()
            .map(argument_value)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(obj) if obj.is_empty() => "no arguments".into(),
        Value::Object(obj) => obj
            .iter()
            .map(|(k, x)| format!("{k}={}", argument_value(x)))
            .collect::<Vec<_>>()
            .join("  "),
        Value::Null => "none".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
    }
}

/// `server__tool` → `server: tool`; built-in names are returned as is.
fn display_name(name: &str) -> String {
    match name.split_once("__") {
        Some((server, tool)) => format!("{server}: {tool}"),
        None => name.to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;

    #[test]
    fn approval_shows_substring_diff_and_replacement_scope() {
        let args =
            r#"{"path":"a.txt","old_string":"before","new_string":"after","replace_all":true}"#;
        assert_eq!(tool_summary("replace", args), "a.txt (replace all)");
        for name in ["edit_file", "replace"] {
            assert_eq!(approval_preview(name, args), ["- before", "+ after"]);
        }
    }
}

#[cfg(test)]
mod animation_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn spinner_uses_time_and_skips_missed_frames() {
        let start = Instant::now();
        assert_eq!(spinner_frame(start, start), 0);
        assert_eq!(spinner_frame(start, start + Duration::from_millis(99)), 0);
        assert_eq!(spinner_frame(start, start + Duration::from_millis(100)), 1);
        let delayed = start + Duration::from_millis(2350);
        for _ in 0..1000 {
            assert_eq!(spinner_frame(start, delayed), 3);
        }
        assert_eq!(spinner_frame(start, start + Duration::from_secs(300)), 0);
    }
}
