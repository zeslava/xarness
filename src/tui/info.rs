//! Sidebar pane content: the MCP server list and the session stats, styled after the chat log.
//! The stats input is `metrics::summary` output; unrecognized lines fall back to plain dim text.
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::McpPane;
use super::ui;

const LABEL: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
const MAGENTA: Style = Style::new().fg(Color::Magenta).bold();
/// The `    │ ` prefix in front of tool descriptions.
const PREFIX_WIDTH: usize = 6;

pub(super) fn mcp_lines(pane: &McpPane, width: u16) -> Vec<Line<'static>> {
    let message = |text: &str, style: Style| {
        vec![Line::from(vec![
            Span::styled(format!("{} ", ui::TOOL_RUNNING_MARK), Style::new().dim()),
            Span::styled(text.to_string(), style),
        ])]
    };
    if !pane.configured {
        return message("no servers configured", Style::new().dim());
    }
    let Some(status) = &pane.status else {
        return message("connecting…", Style::new().fg(Color::Yellow));
    };
    if status.is_empty() {
        return message("all servers disabled", Style::new().dim());
    }
    let mut blocks: Vec<Vec<Line<'static>>> = Vec::new();
    for (name, result) in status {
        let head =
            |status: Span<'static>| Line::from(vec![Span::styled(name.clone(), LABEL), status]);
        let block = match result {
            Ok(tools) => {
                let mut block = vec![head(Span::styled(
                    format!(" {} {} tools", ui::OK_MARK, tools.len()),
                    Style::new().fg(Color::Green).bold(),
                ))];
                for tool in tools {
                    block.push(Line::styled(
                        tool.name.clone(),
                        Style::new().fg(Color::LightBlue),
                    ));
                    let description = tool.description.trim();
                    if description.is_empty() {
                        block.push(Line::styled(
                            format!("    {} (no description)", ui::OUTPUT_BAR),
                            Style::new().dim(),
                        ));
                    } else {
                        let max = (width as usize).saturating_sub(PREFIX_WIDTH);
                        for line in wrap_lines(description, max) {
                            block.push(Line::styled(
                                format!("    {} {line}", ui::OUTPUT_BAR),
                                Style::new().dim(),
                            ));
                        }
                    }
                }
                block
            }
            Err(e) => vec![
                head(Span::styled(
                    format!(" {} failed", ui::CROSS_MARK),
                    Style::new().fg(Color::Red).bold(),
                )),
                Line::styled(
                    format!("  {} {e}", ui::OUTPUT_BAR),
                    Style::new().fg(Color::Red),
                ),
            ],
        };
        blocks.push(block);
    }
    let mut lines = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        if i > 0 {
            lines.push(Line::default());
        }
        lines.extend(block.iter().cloned());
    }
    lines
}

/// Wraps a description into lines no wider than `max` columns, on word or grapheme boundaries.
fn wrap_lines(text: &str, max: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        let mut line_w = 0;
        for word in para.split_inclusive(' ') {
            let w = UnicodeWidthStr::width(word);
            if line_w + w > max && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line_w = 0;
            }
            // A word wider than the limit splits across lines.
            if w > max {
                for ch in word.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if line_w + cw > max && !line.is_empty() {
                        lines.push(std::mem::take(&mut line));
                        line_w = 0;
                    }
                    line.push(ch);
                    line_w += cw;
                }
                continue;
            }
            line.push_str(word);
            line_w += w;
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

/// Colors a percentage by how much of the limit it takes: green below 50, yellow below 80, red above.
fn load_style(pct: u64) -> Style {
    let color = match pct {
        ..=49 => Color::Green,
        50..=79 => Color::Yellow,
        _ => Color::Red,
    };
    Style::new().fg(color).bold()
}

/// Colors the repo map, lightly: file paths cyan, definition keywords magenta, definition
/// names yellow. Unindented lines are paths; indented ones are declarations.
pub(super) fn map_lines(text: &str) -> Vec<Line<'static>> {
    text.lines().map(map_line).collect()
}

const PATH: Style = Style::new().fg(Color::Cyan).bold();
const NAME: Style = Style::new().fg(Color::Yellow).bold();
const KEYWORDS: &[&str] = &[
    "abstract",
    "async",
    "class",
    "const",
    "coroutine",
    "crate",
    "data",
    "def",
    "default",
    "enum",
    "extern",
    "export",
    "extension",
    "final",
    "fn",
    "func",
    "fun",
    "function",
    "impl",
    "in",
    "interface",
    "macro",
    "macro_rules",
    "method",
    "mod",
    "module",
    "namespace",
    "object",
    "open",
    "override",
    "package",
    "private",
    "private_proposed",
    "protocol",
    "pub",
    "public",
    "record",
    "sealed",
    "sig",
    "static",
    "struct",
    "trait",
    "type",
    "union",
    "unsafe",
    "val",
    "variant",
    "virtual",
];

fn map_line(line: &str) -> Line<'static> {
    if line.trim().is_empty() {
        return Line::default();
    }
    let indent_len = line.len() - line.trim_start().len();
    let trimmed = &line[indent_len..];
    if indent_len == 0 {
        // A path line, optionally with the " (N lines)" suffix.
        return match trimmed.rfind(" (") {
            Some(pos) => Line::from(vec![
                Span::styled(trimmed[..pos].to_string(), PATH),
                Span::styled(trimmed[pos..].to_string(), Style::new().dim()),
            ]),
            None => Line::from(vec![Span::styled(trimmed.to_string(), PATH)]),
        };
    }
    let mut spans = vec![Span::styled(" ".repeat(indent_len), Style::new().dim())];
    // `qualified: declaration` — the qualifier is an identifier path, never signature text.
    let mut rest = trimmed;
    if let Some((qual, after)) = trimmed.split_once(": ")
        && qual.contains("::")
        && qual
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '<' | '>' | '[' | ']'))
    {
        spans.push(Span::styled(qual.to_string(), NAME));
        spans.push(Span::raw(": "));
        rest = after;
    }
    let mut name_done = false;
    let mut pos = 0;
    // Text between words (spaces, punctuation) must survive into the spans.
    let mut seg_start = 0;
    while pos < rest.len() {
        let ch = rest[pos..].chars().next().unwrap_or(' ');
        if !ch.is_alphanumeric() && ch != '_' {
            pos += ch.len_utf8();
            continue;
        }
        if pos > seg_start {
            spans.push(Span::raw(rest[seg_start..pos].to_string()));
        }
        let start = pos;
        pos += ch.len_utf8();
        while pos < rest.len() {
            let c = rest[pos..].chars().next().unwrap_or(' ');
            if c.is_alphanumeric() || c == '_' {
                pos += c.len_utf8();
            } else {
                break;
            }
        }
        let word = &rest[start..pos];
        if word.parse::<usize>().is_ok() {
            // Numbers are not definition names.
            spans.push(Span::raw(word.to_string()));
        } else if !name_done && KEYWORDS.contains(&word) {
            spans.push(Span::styled(word.to_string(), MAGENTA));
        } else if !name_done {
            spans.push(Span::styled(word.to_string(), NAME));
            name_done = true;
        } else {
            spans.push(Span::raw(word.to_string()));
        }
        seg_start = pos;
    }
    if rest.len() > seg_start {
        spans.push(Span::raw(rest[seg_start..].to_string()));
    }
    Line::from(spans)
}

pub(super) fn stats_lines(text: &str) -> Vec<Line<'static>> {
    text.lines().map(stats_line).collect()
}

fn stats_line(line: &str) -> Line<'static> {
    if line.is_empty() {
        return Line::default();
    }
    if let Some(rest) = line.strip_prefix("context: ") {
        return context_line(rest);
    }
    if line.starts_with("context of the last request (") {
        return Line::styled(line.to_string(), LABEL);
    }
    if let Some(rest) = line.strip_prefix("  ") {
        if rest.starts_with("tool results (") || rest.starts_with("tool_args (") {
            return Line::styled(rest.to_string(), Style::new().bold());
        }
        return detail_line(rest);
    }
    match line.split_once(": ") {
        Some(("tools", list)) => tools_line(list),
        Some((head, tail)) => {
            let mut spans = vec![Span::styled(head.to_string(), LABEL), Span::raw(": ")];
            spans.extend(model_tail(tail));
            Line::from(spans)
        }
        None => Line::styled(line.to_string(), Style::new().dim()),
    }
}

/// The usage line prepended by the app: `used / window (pct%)`, optionally `, cached k`.
fn context_line(rest: &str) -> Line<'static> {
    let (main, cached) = match rest.split_once(", cached ") {
        Some((main, cached)) => (main, Some(cached)),
        None => (rest, None),
    };
    let mut spans = vec![
        Span::styled("context", LABEL),
        Span::raw(": "),
        Span::styled(main.to_string(), Style::new().bold()),
    ];
    if let Some(at) = main.find(" (") {
        let head = &main[..at];
        let tail = &main[at + 2..main.len() - 1];
        if let Some(pct) = tail.strip_suffix('%')
            && let Ok(n) = pct.parse::<u64>()
            && let Some((used, window)) = head.split_once(" / ")
        {
            spans = vec![
                Span::styled("context", LABEL),
                Span::raw(": "),
                Span::styled(used.to_string(), Style::new().bold()),
                Span::styled(" / ", Style::new().dim()),
                Span::styled(window.to_string(), Style::new()),
                Span::styled(format!(" ({pct}%)"), load_style(n)),
            ];
        }
    }
    if let Some(cached) = cached {
        spans.push(Span::styled(
            format!(", cached {cached}"),
            Style::new().dim(),
        ));
    }
    Line::from(spans)
}

/// A model line's tail: `cached N%` highlights by hit rate.
fn model_tail(tail: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = tail;
    while let Some(i) = rest.find("cached ") {
        spans.push(Span::raw(rest[..i].to_string()));
        rest = &rest[i + "cached ".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() && rest[digits.len()..].starts_with('%') {
            let pct: u64 = digits.parse().unwrap_or(0);
            let color = if pct >= 50 {
                Color::Green
            } else {
                Color::Yellow
            };
            spans.push(Span::styled(
                format!("cached {}%", &rest[..digits.len() + 1]),
                Style::new().fg(color),
            ));
            rest = &rest[digits.len() + 1..];
        } else {
            spans.push(Span::raw("cached ".to_string()));
        }
    }
    spans.push(Span::raw(rest.to_string()));
    spans
}

fn detail_line(rest: &str) -> Line<'static> {
    let segments: Vec<&str> = rest.split(", ").collect();
    if segments.len() == 3
        && segments[0].ends_with(" tool calls")
        && segments[1].contains(" errors (")
        && segments[2].ends_with(" context overflows")
    {
        let count = |s: &str| {
            s.split(' ')
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        };
        let (err_count, overflow_count) = (count(segments[1]), count(segments[2]));
        return Line::from(vec![
            Span::raw(format!("{}, ", segments[0])),
            Span::styled(
                format!("{}, ", segments[1]),
                if err_count > 0 {
                    Style::new().fg(Color::Red).bold()
                } else {
                    Style::new().fg(Color::Green)
                },
            ),
            Span::styled(
                segments[2].to_string(),
                if overflow_count > 0 {
                    Style::new().fg(Color::Red).bold()
                } else {
                    Style::new().dim()
                },
            ),
        ]);
    }
    match rest.split_once(": ") {
        Some((head, tail)) => Line::from(vec![
            Span::styled(head.to_string(), Style::new().bold()),
            Span::raw(format!(": {tail}")),
        ]),
        None => Line::styled(rest.to_string(), Style::new().dim()),
    }
}

/// `name calls[, N err][, N cut], ~size` entries separated by ` · `.
fn tools_line(list: &str) -> Line<'static> {
    let mut spans = vec![Span::styled("tools", LABEL), Span::raw(": ")];
    for (i, item) in list.split(" · ").enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", Style::new().dim()));
        }
        match item.split_once(' ') {
            Some((name, rest)) => spans.extend([
                Span::styled(name.to_string(), MAGENTA),
                Span::styled(format!(" {rest}"), Style::new().dim()),
            ]),
            None => spans.push(Span::styled(item.to_string(), Style::new().dim())),
        }
    }
    Line::from(spans)
}
#[cfg(test)]
mod tests {
    use super::*;

    /// The rendered spans must reconstruct the input exactly: highlighting colors words,
    /// it never eats spaces or punctuation.
    fn rendered(line: &str) -> String {
        map_line(line)
            .spans
            .into_iter()
            .map(|s| s.content.to_string())
            .collect()
    }

    #[test]
    fn map_highlighting_preserves_every_character() {
        for line in [
            "src/config.rs (916 lines)",
            "src/config.rs",
            "  impl TryFrom<ThinkSpec> for ThinkConfig {",
            "    App::insert: fn insert(&mut self, text: &str)",
            "  pub async fn run(&self, args: Value) -> Result<String>",
            "    fn f1(a: usize, b: usize) -> usize",
        ] {
            assert_eq!(rendered(line), line);
        }
    }
}
