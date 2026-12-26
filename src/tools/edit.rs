use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use futures::FutureExt;
use futures::future::{self, BoxFuture};

use crate::domain::message::{Message, ToolCall};
use crate::domain::ports::{Tool, ToolSpec};

pub struct Replace;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Structured {
    Delete,
    Insert,
    Symbol,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgs {
    path: String,
    start_line: usize,
    end_line: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InsertArgs {
    path: String,
    line: usize,
    position: Position,
    text: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Position {
    Before,
    After,
}

impl Position {
    fn with_anchor(self, anchor: &str, text: &str) -> String {
        match self {
            Self::Before => {
                let text = text
                    .strip_suffix("\r\n")
                    .or_else(|| text.strip_suffix('\n'))
                    .unwrap_or(text);
                format!("{text}\n{anchor}\n")
            }
            Self::After => format!("{anchor}\n{text}"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SymbolArgs {
    path: String,
    symbol: String,
    new_string: String,
}

struct Edit {
    path: String,
    start: usize,
    end: usize,
    new_string: String,
    symbol: Option<String>,
    position: Option<Position>,
}

impl Structured {
    pub(super) fn named(name: &str) -> Option<Self> {
        match name {
            "delete_lines" => Some(Self::Delete),
            "insert" => Some(Self::Insert),
            "replace_symbol" => Some(Self::Symbol),
            _ => None,
        }
    }

    fn parse(self, args: Value, root: &Path, history: &[Message]) -> Result<Edit> {
        let edit = match self {
            Self::Delete => {
                let a: DeleteArgs = super::parse(args)?;
                Edit {
                    path: a.path,
                    start: a.start_line,
                    end: a.end_line,
                    new_string: String::new(),
                    symbol: None,
                    position: None,
                }
            }
            Self::Insert => {
                let a: InsertArgs = super::parse(args)?;
                ensure!(!a.text.is_empty(), "provide new lines to insert");
                Edit {
                    path: a.path,
                    start: a.line,
                    end: a.line,
                    new_string: a.text,
                    symbol: None,
                    position: Some(a.position),
                }
            }
            Self::Symbol => {
                let a: SymbolArgs = super::parse(args)?;
                ensure!(
                    !a.new_string.trim().is_empty() && !a.symbol.trim().is_empty(),
                    "provide the symbol and its complete replacement"
                );
                let (start, end) = symbol_snapshot(root, history, &a.path, &a.symbol)
                    .context("first read this symbol alone with read_symbol(path, symbol), then use the exact name from its header")?;
                Edit {
                    path: a.path,
                    start,
                    end,
                    new_string: a.new_string,
                    symbol: Some(a.symbol),
                    position: None,
                }
            }
        };
        ensure!(
            edit.start > 0 && edit.end >= edit.start,
            "expected positive line numbers in ascending order"
        );
        Ok(edit)
    }
}

/// Only reorder consecutive, disjoint ranges of the same lexical path. A read,
/// a different file or a malformed call may change what later edits depend on.
pub(crate) fn edit_order(root: &Path, calls: &[ToolCall]) -> Vec<usize> {
    let mut order: Vec<_> = (0..calls.len()).collect();
    let ranges: Vec<_> = calls
        .iter()
        .map(|call| {
            let kind = Structured::named(&call.name)?;
            if kind == Structured::Symbol {
                return None;
            }
            let a = kind
                .parse(serde_json::from_str(&call.arguments).ok()?, root, &[])
                .ok()?;
            Some((super::lexical(root, &a.path), a.start, a.end))
        })
        .collect();
    for group in order
        .chunk_by_mut(|&i, &j| matches!((&ranges[i], &ranges[j]), (Some(a), Some(b)) if a.0 == b.0))
    {
        if group.len() < 2 {
            continue;
        }
        let range = |i: usize| ranges[i].as_ref().unwrap();
        group.sort_unstable_by_key(|&i| std::cmp::Reverse(range(i).1));
        if group
            .windows(2)
            .any(|pair| range(pair[1]).2 >= range(pair[0]).1)
        {
            group.sort_unstable();
        }
    }
    order
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

impl Tool for Structured {
    fn spec(&self) -> ToolSpec {
        let path = json!({"type":"string"});
        let line = json!({"type":"integer","minimum":1});
        let new = json!({"type":"string","minLength":1,"description":"Indented source without line numbers"});
        let (name, description, properties, required) = match self {
            Self::Delete => (
                "delete_lines",
                "Delete whole lines, 1-based and inclusive. Read them first. For one line use the same start_line and end_line. Batch disjoint line edits using original numbers.",
                json!({"path":path,"start_line":line,"end_line":line}),
                json!(["path", "start_line", "end_line"]),
            ),
            Self::Insert => (
                "insert",
                "Insert whole lines before or after a 1-based line from the latest read. Supply only the added lines in text. Use original numbers within a batch, then reread shifted lines.",
                json!({
                    "path": path, "line": line,
                    "position": {"type":"string","enum":["before","after"]},
                    "text": new
                }),
                json!(["path", "line", "position", "text"]),
            ),
            Self::Symbol => (
                "replace_symbol",
                "Replace one complete definition occupying whole lines. First read it alone with read_symbol(path, symbol). Copy the exact qualified name from the header. Include any displayed docs, attributes and indentation in the new definition. For partial changes use replace.",
                json!({"path":path,"symbol":{"type":"string","minLength":1},"new_string":new}),
                json!(["path", "symbol", "new_string"]),
            ),
        };
        ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters: json!({
                "type":"object","properties":properties,"required":required,"additionalProperties":false
            }),
        }
    }

    fn mutating(&self) -> bool {
        true
    }

    fn run(&self, args: Value, root: &Path) -> BoxFuture<'static, Result<String>> {
        future::ready(self.call(args, root, &[], None)).boxed()
    }
}

impl Structured {
    pub(super) fn call(
        &self,
        args: Value,
        root: &Path,
        history: &[Message],
        preview_cap: Option<usize>,
    ) -> Result<String> {
        let Edit {
            path,
            start,
            end,
            mut new_string,
            symbol,
            position,
        } = self.parse(args, root, history)?;
        update_file(root, &path, preview_cap, |file, text| {
            if let Some(name) = symbol {
                let current = super::symbol::replacement_range(&path, text, &name)?;
                ensure!(
                    current == (start, end),
                    "definition moved or changed since read; read the symbol again"
                );
            }
            let Some(expected) = read_lines(root, history, file, start, end)? else {
                let Some(cap) = preview_cap else {
                    bail!("range not fully read; file reading is unavailable to this agent");
                };
                return Err(unread_range(text, start, end, cap));
            };
            ensure!(
                text.lines()
                    .skip(start - 1)
                    .take(expected.len())
                    .eq(expected.iter().copied()),
                "lines {start}-{end} changed since read; read the current range again before editing"
            );
            let lines: Vec<_> = text.split_inclusive('\n').collect();
            if let Some(position) = position {
                new_string = position.with_anchor(expected[0], &new_string);
            }
            let (updated, at) = replace_lines(&lines, start - 1, &expected, &new_string, false);
            // The anchor is unchanged. Only report the inserted lines.
            let at = match (position, at) {
                (Some(Position::Before), At::Lines(first, last)) => At::Lines(first, last - 1),
                (Some(Position::After), At::Lines(first, last)) => At::Lines(first + 1, last),
                (_, at) => at,
            };
            Ok((updated, at))
        })
    }
}

impl Tool for Replace {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "replace".into(),
            description: "Prefer this for small edits within a file. Match a short, unique old_string unless replacing all occurrences.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string", "minLength": 1 },
                    "new_string": { "type": "string", "description": "Replacement text. Empty deletes the match." },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)" }
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        }
    }

    fn mutating(&self) -> bool {
        true
    }

    fn run(&self, args: Value, root: &Path) -> BoxFuture<'static, Result<String>> {
        future::ready(self.call(args, root, None)).boxed()
    }
}

impl Replace {
    pub(super) fn call(
        &self,
        args: Value,
        root: &Path,
        preview_cap: Option<usize>,
    ) -> Result<String> {
        let a: ReplaceArgs = super::parse(args)?;
        update_file(root, &a.path, preview_cap, |_, text| {
            apply(text, &a.old_string, &a.new_string, a.replace_all)
        })
    }
}

fn update_file(
    root: &Path,
    name: &str,
    preview_cap: Option<usize>,
    edit: impl FnOnce(&Path, &str) -> Result<(String, At)>,
) -> Result<String> {
    let path = super::resolve_path(root, name)?;
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {name}"))?;
    let (updated, at) = edit(&path, &text)?;
    std::fs::write(&path, &updated).with_context(|| format!("writing {name}"))?;
    let delta = updated.lines().count() as i64 - text.lines().count() as i64;
    let change = match delta {
        1 | -1 => format!("{delta:+} line"),
        _ => format!("{delta:+} lines"),
    };
    let mut report = match at {
        At::Lines(first, last) => format!("edited {name}:{first}-{last} ({change})"),
        At::Count(n) => format!("edited {name} ({n} replacements, {change})"),
    };
    if let Some(cap) = preview_cap {
        edit_preview(&mut report, &text, &updated, cap.min(1600));
    }
    Ok(report)
}

// Trim shared lines first, so even a large replacement can have a tiny preview.
// Only numbered read results can authorize a later range edit.
fn edit_preview(report: &mut String, before: &str, after: &str, cap: usize) {
    let old: Vec<_> = before.lines().collect();
    let new: Vec<_> = after.lines().collect();
    let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (end_old, end) = (old.len() - tail, new.len() - tail);
    if start == end_old && start == end {
        return;
    }

    // Check both joins, including the single join left by a deletion.
    for (i, previous) in [(start, start), (end, end_old)] {
        if i > 0
            && i < new.len()
            && new[i - 1] == new[i]
            && new[i].contains(char::is_alphanumeric)
            && !(previous > 0 && old.get(previous) == Some(&new[i]) && old[previous - 1] == new[i])
        {
            let warning = format!(
                "\nWarning: new duplicate lines {i}-{}. Check the edit boundary. Keep one copy and do not repeat the following line.",
                i + 1
            );
            if report.len() + warning.len() <= cap {
                report.push_str(&warning);
            }
            break;
        }
    }

    let context = start.saturating_sub(2);
    let hint = format!(
        "\nPartial diff. Inspect with diff or read offset={}.",
        context + 1
    );
    let budget = cap.saturating_sub(report.len());
    // Reduce the number of rows before shortening individual lines. Keep both
    // ends of each side so a long deletion cannot crowd out the additions.
    for edge in (1..=4).rev() {
        let mut preview = String::new();
        let mut partial = false;
        let row_limit = if edge == 1 { 128 } else { budget };
        for (mark, offset, rows) in [
            (' ', context, &new[context..start]),
            ('-', start, &old[start..end_old]),
            ('+', start, &new[start..end]),
            (' ', end, &new[end..new.len().min(end + 2)]),
        ] {
            let mut j = 0;
            while j < rows.len() {
                if j == edge && rows.len() > 2 * edge {
                    let skipped = rows.len() - 2 * edge;
                    preview.push_str(&format!("\n… {skipped} lines omitted"));
                    partial = true;
                    j += skipped;
                }
                let line = rows[j];
                let cut = line.floor_char_boundary(row_limit);
                preview.push_str(&format!("\n{mark}{:>5} {}", offset + j + 1, &line[..cut]));
                if cut < line.len() {
                    preview.push('…');
                    partial = true;
                }
                j += 1;
            }
        }
        if partial {
            preview.push_str(&hint);
        }
        if preview.len() <= budget {
            report.push_str(&preview);
            return;
        }
    }
    if hint.len() <= budget {
        report.push_str(&hint);
    }
}

const UNREAD: &str =
    "range not fully read; no edit made. Check the numbered lines before retrying.\n";

/// Show only complete lines from the approved file. Keep the continuation
/// inside the result budget so the generic command-output cap never splits a row.
fn unread_range(text: &str, start: usize, end: usize, cap: usize) -> anyhow::Error {
    let mut output = String::from(UNREAD);
    let mut lines = text.lines().skip(start - 1);
    for n in start..=end {
        let Some(line) = lines.next() else {
            output.push_str(&format!("[end of file before line {n}; adjust the range]"));
            break;
        };
        let number = format!("{n:>5}\t");
        // Reserve space for the error prefix and the longest continuation below.
        if output.len() + number.len() + line.len() + 1 + 128 > cap {
            output.push_str(&format!(
                "[output limit reached; continue with read, next offset={n} limit={}]",
                end - n + 1
            ));
            break;
        }
        output.push_str(&number);
        output.push_str(line);
        output.push('\n');
    }
    anyhow::anyhow!(output)
}

/// Reconstruct only the numbered lines the model actually saw, after result
/// limits. Later reads supersede older ones, including partial lines.
fn read_lines<'a>(
    root: &Path,
    history: &'a [Message],
    path: &Path,
    start: usize,
    end: usize,
) -> Result<Option<Vec<&'a str>>> {
    ensure!(
        start > 0 && end >= start,
        "expected 1 <= start_line <= end_line"
    );
    let mut lines = BTreeMap::new();
    for (i, message) in history.iter().enumerate().rev() {
        let Message::Assistant { tool_calls, .. } = message else {
            continue;
        };
        for (j, call) in tool_calls.iter().enumerate().rev() {
            if !matches!(
                call.name.as_str(),
                "read"
                    | "read_file"
                    | "read_symbol"
                    | "delete_lines"
                    | "insert"
                    | "replace_symbol"
                    | "edit_file"
            ) {
                continue;
            }
            let Some(Message::Tool { call_id, content }) = history.get(i + 1 + j) else {
                continue;
            };
            if call_id != &call.id {
                continue;
            }
            let content = if call.name == "edit_file" || Structured::named(&call.name).is_some() {
                let Some(rows) = content
                    .strip_prefix("error: ")
                    .and_then(|s| s.strip_prefix(UNREAD))
                else {
                    continue;
                };
                rows
            } else if content.starts_with("error:") || content.starts_with("[outline of ") {
                continue;
            } else {
                content.as_str()
            };
            let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else {
                continue;
            };
            let symbols = matches!(call.name.as_str(), "read" | "read_symbol")
                && !args["symbol"].is_null()
                || call.name == "read_symbol" && !args["name"].is_null();
            let mut selected = !symbols
                && args["path"]
                    .as_str()
                    .is_some_and(|p| super::lexical(root, p) == path);
            if !symbols && !selected {
                continue;
            }
            let offset = args["offset"].as_u64().unwrap_or(1).max(1);
            let partial_start = args["column"].as_u64().unwrap_or(1) > 1;
            let mut rows = content.lines().peekable();
            while let Some(row) = rows.next() {
                let Some((n, text)) = row
                    .split_once('\t')
                    .and_then(|(n, text)| Some((n.trim().parse::<usize>().ok()?, text)))
                else {
                    // A symbol lookup may return several files, even without a path argument.
                    if symbols {
                        selected =
                            symbol_path(row).is_some_and(|p| super::lexical(root, p) == path);
                    }
                    continue;
                };
                if !selected || !(start..=end).contains(&n) {
                    continue;
                }
                let partial = (partial_start && n as u64 == offset)
                    || rows
                        .peek()
                        .is_some_and(|s| s.starts_with('[') && s.contains(" incomplete;"));
                lines.entry(n).or_insert((!partial).then_some(text));
            }
            if lines.len() == end - start + 1 {
                return lines
                    .into_values()
                    .collect::<Option<_>>()
                    .map(Some)
                    .context("range includes a partial line; read complete lines before editing");
            }
        }
    }
    Ok(None)
}

// Headers emitted by symbol::source are "path:first-last [names]".
fn symbol_path(header: &str) -> Option<&str> {
    let (path, range) = header.split_once(" [")?.0.rsplit_once(':')?;
    let (first, last) = range.split_once('-')?;
    first.parse::<usize>().ok()?;
    last.parse::<usize>().ok()?;
    Some(path)
}

// The approval preview must come from history, without reading an unapproved path.
// A merged header may include adjacent definitions, so require a single exact name.
fn symbol_snapshot(
    root: &Path,
    history: &[Message],
    path: &str,
    name: &str,
) -> Option<(usize, usize)> {
    let path = super::lexical(root, path);
    let suffix = format!(" [{name}]");
    for (i, message) in history.iter().enumerate().rev() {
        let Message::Assistant { tool_calls, .. } = message else {
            continue;
        };
        for (j, call) in tool_calls.iter().enumerate().rev() {
            if !matches!(call.name.as_str(), "read" | "read_symbol") {
                continue;
            }
            let Some(Message::Tool { call_id, content }) = history.get(i + 1 + j) else {
                continue;
            };
            if call_id != &call.id || content.starts_with("error:") {
                continue;
            }
            for row in content.lines() {
                if !row.contains('\t')
                    && let Some(header) = row.strip_suffix(&suffix)
                    && let Some((file, range)) = header.rsplit_once(':')
                    && super::lexical(root, file) == path
                    && let Some((start, end)) = range.split_once('-')
                {
                    return Some((start.parse().ok()?, end.parse().ok()?));
                }
            }
        }
    }
    None
}

/// Only the UI receives the reconstructed preimage. Never send it back as a tool argument.
pub(crate) fn display_arguments(root: &Path, history: &[Message], call: &ToolCall) -> String {
    if let Some(kind) = Structured::named(&call.name)
        && let Ok(mut args) = serde_json::from_str::<Value>(&call.arguments)
        && let Ok(edit) = kind.parse(args.clone(), root, history)
        && let Ok(Some(lines)) = read_lines(
            root,
            history,
            &super::lexical(root, &edit.path),
            edit.start,
            edit.end,
        )
    {
        let old = lines.join("\n") + "\n";
        args["new_string"] = if let Some(position) = edit.position {
            json!(position.with_anchor(lines[0], &edit.new_string))
        } else {
            json!(edit.new_string)
        };
        args["old_string"] = json!(old);
        return args.to_string();
    }
    // Previously saved sessions may still contain line-range replacements.
    if call.name == "edit_file"
        && let Ok(mut args) = serde_json::from_str::<Value>(&call.arguments)
        && args["old_string"].is_null()
        && let (Some(path), Some(start), Some(end)) = (
            args["path"].as_str(),
            args["start_line"].as_u64(),
            args["end_line"].as_u64(),
        )
        && let Ok(path) = super::resolve_path(root, path)
        && let Ok(Some(lines)) = read_lines(root, history, &path, start as usize, end as usize)
    {
        args["old_string"] = Value::String(lines.join("\n") + "\n");
        return args.to_string();
    }
    call.arguments.clone()
}

enum At {
    Lines(usize, usize),
    Count(usize),
}

fn apply(text: &str, old: &str, new: &str, replace_all: bool) -> Result<(String, At)> {
    if old.is_empty() {
        bail!("old_string must not be empty");
    }
    let starts: Vec<usize> = text.match_indices(old).map(|(i, _)| i).collect();
    match starts.len() {
        0 => {}
        1 => {
            let (i, first) = (starts[0], line_of(text, starts[0]));
            let last = first + new.lines().count().saturating_sub(1);
            let updated = format!("{}{new}{}", &text[..i], &text[i + old.len()..]);
            return Ok((updated, At::Lines(first, last)));
        }
        n if replace_all => return Ok((text.replace(old, new), At::Count(n))),
        n => {
            let lines: Vec<usize> = starts.iter().map(|&i| line_of(text, i)).collect();
            bail!("{}", ambiguous(n, &lines));
        }
    }

    // Small models often get trailing whitespace or indentation wrong; retry on whole lines,
    // still requiring a unique match.
    let file: Vec<&str> = text.split_inclusive('\n').collect();
    let olds: Vec<&str> = old.lines().collect();
    let strategies: [fn(&str, &str) -> bool; 2] = [
        |a, b| a.trim_end() == b.trim_end(),
        |a, b| a.trim() == b.trim(),
    ];
    for (reindent, eq) in strategies.into_iter().enumerate() {
        let found: Vec<usize> = windows(file.len(), olds.len())
            .filter(|&k| (0..olds.len()).all(|j| eq(file[k + j], olds[j])))
            .collect();
        match found[..] {
            [] => continue,
            [k] => return Ok(replace_lines(&file, k, &olds, new, reindent == 1)),
            _ => {
                let lines: Vec<usize> = found.iter().map(|k| k + 1).collect();
                bail!("{}", ambiguous(found.len(), &lines));
            }
        }
    }
    let hint = "Read the current text and retry with a short unique old_string.";
    match closest(&file, &olds) {
        Some(k) => {
            let shown = olds.len().clamp(1, MAX_SHOWN_LINES);
            let end = (k + shown).min(file.len());
            let mut msg = format!(
                "old_string not found, closest match at lines {}-{end}:\n",
                k + 1
            );
            for (i, l) in file[k..end].iter().enumerate() {
                let l = l.trim_end_matches(['\n', '\r']);
                msg.push_str(&format!(
                    "{:>5}\t{}\n",
                    k + i + 1,
                    super::clip(l, MAX_LINE_CHARS)
                ));
            }
            bail!("{msg}{hint}")
        }
        None => bail!("old_string not found. {hint}"),
    }
}

const MAX_SHOWN_LINES: usize = 40;
const MAX_LINE_CHARS: usize = 500;

fn line_of(text: &str, byte: usize) -> usize {
    text[..byte].matches('\n').count() + 1
}

fn ambiguous(n: usize, lines: &[usize]) -> String {
    let listed: Vec<String> = lines.iter().take(10).map(|l| l.to_string()).collect();
    format!(
        "old_string matches {n} times (lines {}); include nearby text to make old_string unique, or set replace_all for every match",
        listed.join(", ")
    )
}

fn windows(n: usize, m: usize) -> impl Iterator<Item = usize> {
    (0..(n + 1).saturating_sub(m)).filter(move |_| m > 0)
}

/// Replaces `file[k..k + olds.len()]` with `new`, keeping the file's line endings. With `reindent`,
/// shifts `new` by the indentation difference between `old_string` and the matched lines.
fn replace_lines(
    file: &[&str],
    k: usize,
    olds: &[&str],
    new: &str,
    reindent: bool,
) -> (String, At) {
    let m = olds.len();
    let eol = if file[k].ends_with("\r\n")
        || (!file[k].ends_with('\n') && k > 0 && file[k - 1].ends_with("\r\n"))
    {
        "\r\n"
    } else {
        "\n"
    };
    let shift = reindent
        .then(|| indent_shift(&file[k..k + m], olds))
        .flatten();
    let lines: Vec<String> = new
        .lines()
        .map(|l| match &shift {
            Some(_) if l.trim().is_empty() => l.to_string(),
            Some(Shift::Add(p)) => format!("{p}{l}"),
            Some(Shift::Strip(p)) => l.strip_prefix(p.as_str()).unwrap_or(l).to_string(),
            None => l.to_string(),
        })
        .collect();
    let mut out: String = file[..k].concat();
    if !lines.is_empty() {
        out.push_str(&lines.join(eol));
        if file[k + m - 1].ends_with('\n') {
            out.push_str(eol);
        }
    }
    out.push_str(&file[k + m..].concat());
    (out, At::Lines(k + 1, k + lines.len().max(1)))
}

enum Shift {
    Add(String),
    Strip(String),
}

fn indent_shift(matched: &[&str], olds: &[&str]) -> Option<Shift> {
    let indent = |s: &str| s[..s.len() - s.trim_start().len()].to_string();
    let j = olds.iter().position(|l| !l.trim().is_empty())?;
    let (have, want) = (indent(olds[j]), indent(matched[j]));
    if let Some(p) = want.strip_prefix(have.as_str()) {
        (!p.is_empty()).then(|| Shift::Add(p.to_string()))
    } else {
        have.strip_prefix(want.as_str())
            .map(|p| Shift::Strip(p.to_string()))
    }
}

/// Start of the window sharing the most non-trivial trimmed lines with `old_string`.
fn closest(file: &[&str], olds: &[&str]) -> Option<usize> {
    let m = olds.len().min(file.len());
    windows(file.len(), m)
        .map(|k| {
            let score = (0..m)
                .filter(|&j| olds[j].trim().len() > 2 && file[k + j].trim() == olds[j].trim())
                .count();
            (score, k)
        })
        .filter(|&(score, _)| score > 0)
        .max_by_key(|&(score, k)| (score, std::cmp::Reverse(k)))
        .map(|(_, k)| k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::lsp::tests::Workspace;
    use crate::tools::read::Read;

    fn read(root: &Workspace, history: &mut Vec<Message>, args: Value) {
        let tool: &dyn Tool = if args.get("symbol").is_some() {
            &crate::tools::symbol::ReadSymbol
        } else {
            &Read
        };
        let id = history.len().to_string();
        let call = ToolCall {
            id: id.clone(),
            name: tool.spec().name,
            arguments: args.to_string(),
        };
        let result = tool.run(args, &root.0).now_or_never().unwrap().unwrap();
        history.push(Message::Assistant {
            content: String::new(),
            reasoning: String::new(),
            tool_calls: vec![call],
        });
        history.push(Message::Tool {
            call_id: id,
            content: result,
        });
    }

    #[test]
    fn insert_before_first_line_requires_an_explicit_position() {
        let root = Workspace::new();
        let file = root.file("a.txt", "first\r\nlast");
        let mut history = vec![];
        read(&root, &mut history, json!({"path":"a.txt"}));
        let mut args = json!({"path":"a.txt","line":1,"text":"a\nb\n"});
        let insert = |args| Structured::Insert.call(args, &root.0, &history, None);
        assert!(insert(args.clone()).is_err());
        args["position"] = json!("before");
        assert_eq!(insert(args).unwrap(), "edited a.txt:1-2 (+2 lines)");
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "a\r\nb\r\nfirst\r\nlast"
        );
    }

    #[test]
    fn range_edits_use_exact_positions_and_preserve_line_endings() {
        let root = Workspace::new();
        let file = root.file("a.txt", "same\r\nsame\r\nend");
        let mut history = vec![];
        read(&root, &mut history, json!({"path":"./a.txt","limit":2}));
        read(&root, &mut history, json!({"path":"a.txt","offset":3}));
        Structured::Insert
            .call(
                json!({"path":"a.txt","line":3,"position":"after","text":"  first\nsecond\n"}),
                &root.0,
                &history,
                None,
            )
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "same\r\nsame\r\nend\r\n  first\r\nsecond"
        );
        Structured::Delete
            .call(
                json!({"path":"a.txt","start_line":1,"end_line":3}),
                &root.0,
                &history,
                None,
            )
            .unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "  first\r\nsecond");
    }

    #[test]
    fn symbol_edits_use_the_read_span_and_check_current_source() {
        let root = Workspace::new();
        let original = "struct A;\nimpl A {\n    /// old\n    fn f() {}\n}\nfn other() {}\n";
        let file = root.file("a.rs", original);
        let mut history = vec![];
        let args =
            json!({"path":"a.rs","symbol":"A::f","new_string":"    /// new\n    fn f() { go(); }"});
        let apply = |history: &[Message]| {
            Structured::Symbol.call(args.clone(), &root.0, history, Some(4000))
        };
        assert!(apply(&history).is_err());
        read(&root, &mut history, json!({"path":"a.rs","symbol":"A::f"}));
        let call = ToolCall {
            id: "s".into(),
            name: "replace_symbol".into(),
            arguments: args.to_string(),
        };
        let preview: Value =
            serde_json::from_str(&display_arguments(&root.0, &history, &call)).unwrap();
        assert_eq!(preview["old_string"], "    /// old\n    fn f() {}\n");
        root.file("a.rs", &original.replace("old", "external"));
        assert!(
            apply(&history)
                .unwrap_err()
                .to_string()
                .contains("changed since read")
        );
        root.file("a.rs", original);
        apply(&history).unwrap();
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "struct A;\nimpl A {\n    /// new\n    fn f() { go(); }\n}\nfn other() {}\n"
        );
    }

    #[test]
    fn symbol_replacement_rejects_ambiguity_and_shared_lines() {
        for src in [
            "fn f() {} fn other() {}\n",
            "fn f() {}\nfn f() {}\n",
            "fn f() {} // keep\n",
        ] {
            let root = Workspace::new();
            let file = root.file("a.rs", src);
            let mut history = vec![];
            read(&root, &mut history, json!({"path":"a.rs","symbol":"f"}));
            let args = json!({"path":"a.rs","symbol":"f","new_string":"fn f() { go(); }"});
            assert!(
                Structured::Symbol
                    .call(args, &root.0, &history, None)
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(file).unwrap(), src);
        }
    }

    #[test]
    fn range_requires_complete_unchanged_lines_from_this_file() {
        let root = Workspace::new();
        let file = root.file("a.rs", "fn f() {\n    old();\n}\n");
        root.file("b.rs", "fn f() {\n    old();\n}\n");
        let mut history = vec![];
        read(&root, &mut history, json!({"path":"b.rs"}));
        read(&root, &mut history, json!({"path":"a.rs","outline":true}));
        read(
            &root,
            &mut history,
            json!({"path":"a.rs","offset":2,"column":3}),
        );
        let args = json!({"path":"a.rs","start_line":2,"end_line":2});
        assert!(
            Structured::Delete
                .call(args.clone(), &root.0, &history, None)
                .is_err()
        );
        read(
            &root,
            &mut history,
            json!({"path":"a.rs","offset":2,"limit":1}),
        );
        assert!(
            Structured::Delete
                .call(
                    json!({"start_line":1,"end_line":2,"path":"a.rs"}),
                    &root.0,
                    &history,
                    None
                )
                .is_err()
        );
        let changed = "fn f() {\n  old();\n}\n";
        root.file("a.rs", changed);
        let err = Structured::Delete
            .call(args.clone(), &root.0, &history, None)
            .unwrap_err();
        assert!(err.to_string().contains("changed since read"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), changed);
        read(&root, &mut history, json!({"path":"a.rs"}));
        Structured::Delete
            .call(args, &root.0, &history, None)
            .unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "fn f() {\n}\n");
    }

    #[test]
    fn partial_long_line_is_not_a_snapshot_even_if_now_shortened_to_that_prefix() {
        let root = Workspace::new();
        root.file("a.txt", &"a".repeat(5000));
        let mut history = vec![];
        read(&root, &mut history, json!({"path":"a.txt"}));
        let Message::Tool { content, .. } = &history[1] else {
            unreachable!()
        };
        let partial = content.lines().next().unwrap().split_once('\t').unwrap().1;
        root.file("a.txt", partial);
        let err = Structured::Delete
            .call(
                json!({"path":"a.txt","start_line":1,"end_line":1}),
                &root.0,
                &history,
                None,
            )
            .unwrap_err();
        assert!(err.to_string().contains("partial line"));
    }

    #[test]
    fn pathless_symbols_only_authorize_lines_in_their_own_file() {
        let root = Workspace::new();
        root.file("one.rs", "fn one() {}\n");
        root.file("two.rs", "fn two() {}\n");
        let mut history = vec![];
        read(&root, &mut history, json!({"symbol":["one","two"]}));
        for path in ["one.rs", "two.rs"] {
            Structured::Delete
                .call(
                    json!({"path":path,"start_line":1,"end_line":1}),
                    &root.0,
                    &history,
                    None,
                )
                .unwrap();
            assert_eq!(std::fs::read_to_string(root.0.join(path)).unwrap(), "");
        }
    }

    #[test]
    fn order_only_disjoint_edits_in_one_uninterrupted_file_group() {
        let edit = |path: &str, start: usize, end: usize| ToolCall {
            id: start.to_string(),
            name: "delete_lines".into(),
            arguments: json!({"path":path,"start_line":start,"end_line":end}).to_string(),
        };
        let root = Path::new("/project");
        let first = edit("a", 1, 2);
        let last = edit("./a", 5, 6);
        let middle = edit("src/../a", 3, 4);
        let insert = ToolCall {
            id: "insert".into(),
            name: "insert".into(),
            arguments: json!({"path":"a","line":3,"position":"after","text":"new"}).to_string(),
        };
        assert_eq!(
            edit_order(root, &[first.clone(), insert, last.clone()]),
            [2, 1, 0]
        );
        assert_eq!(
            edit_order(root, &[middle, first.clone(), last.clone()]),
            [2, 0, 1]
        );
        assert_eq!(
            edit_order(root, &[first.clone(), last.clone(), edit("a", 2, 4)]),
            [0, 1, 2]
        );
        for barrier in [
            edit("b", 3, 4),
            edit("a", 4, 3),
            ToolCall {
                name: "read".into(),
                ..first.clone()
            },
            ToolCall {
                arguments: "{}".into(),
                ..first.clone()
            },
        ] {
            assert_eq!(
                edit_order(root, &[first.clone(), barrier, last.clone()]),
                [0, 1, 2]
            );
        }
    }

    #[test]
    fn edit_tools_have_disjoint_selectors() {
        let range = Structured::Delete.spec().parameters;
        let replace = Replace.spec().parameters;
        let insert = Structured::Insert.spec().parameters;
        let symbol = Structured::Symbol.spec().parameters;
        assert_eq!(
            insert["required"],
            json!(["path", "line", "position", "text"])
        );
        assert_eq!(symbol["required"], json!(["path", "symbol", "new_string"]));
        for schema in [&range, &insert, &symbol, &replace] {
            assert_eq!(schema["additionalProperties"], false);
            assert!(schema.get("oneOf").is_none());
        }
        assert_eq!(range["required"], json!(["path", "start_line", "end_line"]));
        assert_eq!(
            replace["required"],
            json!(["path", "old_string", "new_string"])
        );
        assert!(range["properties"].get("old_string").is_none());
        assert!(replace["properties"].get("start_line").is_none());
    }

    #[test]
    fn invalid_or_mixed_selectors_cannot_write() {
        let root = Workspace::new();
        let file = root.file("a.txt", "old");
        let mut history = vec![];
        read(&root, &mut history, json!({"path":"a.txt"}));
        for mut args in [
            json!({}),
            json!({"replace_all":true}),
            json!({"old_string":""}),
            json!({"old_string":"old","start_line":1}),
            json!({"old_string":"old","end_line":1}),
            json!({"old_string":"old","end_line":null}),
            json!({"old_string":"old","start":1}),
            json!({"start_line":1,"end_line":1,"old_string":null}),
            json!({"start_line":0,"end_line":1}),
            json!({"start_line":2,"end_line":1}),
            json!({"start_line":1}),
            json!({"end_line":1}),
            json!({"start_line":1,"end_line":1,"old_string":"old"}),
            json!({"start_line":1,"end_line":1,"replace_all":true}),
            json!({"start_line":1,"end_line":2}),
        ] {
            args["path"] = json!("a.txt");
            args["new_string"] = json!("new");
            assert!(
                Structured::Delete
                    .call(args.clone(), &root.0, &history, None)
                    .is_err()
            );
            assert!(Replace.call(args, &root.0, None).is_err());
        }
        assert_eq!(std::fs::read_to_string(file).unwrap(), "old");
    }

    #[test]
    fn moving_a_duplicate_parameter_warns_and_shows_the_unchanged_neighbor() {
        let root = Workspace::new();
        root.file(
            "a.rs",
            "fn f(\n    x: i32,\n    x: i32,\n    y: i32,\n) {}\n",
        );
        let result = Replace.call(
            json!({"path":"a.rs","old_string":"    x: i32,\n    x: i32,","new_string":"    x: i32,\n    y: i32,"}),
            &root.0, Some(4000),
        ).unwrap();
        assert!(result.contains("new duplicate lines 3-4"), "{result}");
        assert!(
            result.contains("-    3     x: i32,\n+    3     y: i32,\n     4     y: i32,"),
            "{result}"
        );
    }

    #[test]
    fn long_preview_keeps_both_ends_of_each_side_and_context() {
        let block = |prefix: &str| {
            let rows = (1..=20)
                .map(|n| format!("{prefix}{n}\n"))
                .collect::<String>();
            format!("before\n{rows}after\n")
        };
        let mut report = String::from("edited");
        edit_preview(&mut report, &block("old"), &block("new"), 1600);
        for row in [
            "     1 before",
            "-    2 old1",
            "-   21 old20",
            "+    2 new1",
            "+   21 new20",
            "    22 after",
        ] {
            assert!(report.contains(row), "{report}");
        }
        assert_eq!(report.matches("12 lines omitted").count(), 2);
        assert!(report.contains("offset=1"));
        assert!(!report.contains("new10"));
    }

    #[test]
    fn wide_preview_keeps_utf8_boundaries_and_the_end_of_an_insertion() {
        let mut report = String::from("edited");
        let row = "ж🦀".repeat(500);
        let after = format!("start\n{}last\nend", format!("{row}\n").repeat(10));
        edit_preview(&mut report, "start\nend", &after, 1600);
        assert!(report.len() <= 1600);
        assert!(report.contains("+    2 ж🦀") && report.contains("+   12 last"));
        assert!(report.contains("offset=1"));
    }

    #[test]
    fn substring_preview_checks_both_joins_and_limits_output() {
        let root = Workspace::new();
        let edit = |text: &str, old: &str, new: &str| {
            root.file("a.txt", text);
            Replace
                .call(
                    json!({"path":"a.txt","old_string":old,"new_string":new}),
                    &root.0,
                    Some(4000),
                )
                .unwrap()
        };
        for (text, old, new) in [
            ("a\nb\nc", "b", "a"),
            ("a\nb\nc", "b", "c"),
            ("a\nb\na", "b\n", ""),
            ("a\nb", "a", "x\na\na"),
        ] {
            let result = edit(text, old, new);
            assert!(result.contains("Warning:"), "{result}");
        }
        for (text, old, new) in [
            ("a\na\nb", "b", "c"),
            ("a\nb\n}", "b", "}"),
            ("a\nb\n", "b", ""),
        ] {
            let result = edit(text, old, new);
            assert!(!result.contains("Warning:"), "{result}");
        }
        let result = edit("a\nb", "b", &"🦀".repeat(1000));
        assert!(result.len() <= 1600 && result.contains("offset=1"));
    }

    #[test]
    fn success_without_read_access_reports_only_location_and_delta() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file("a.txt", "before\nold\nafter\n");
        let edit = |old: &str, new: &str, all: bool| {
            Replace.call(
                json!({"path":"a.txt","old_string":old,"new_string":new,"replace_all":all}),
                &root.0,
                None,
            )
        };
        assert_eq!(
            edit("old", "one\ntwo", false).unwrap(),
            "edited a.txt:2-3 (+1 line)"
        );
        assert_eq!(
            edit("two\n", "", false).unwrap(),
            "edited a.txt:3-3 (-1 line)"
        );
        assert_eq!(
            edit("e", "E", true).unwrap(),
            "edited a.txt (4 replacements, +0 lines)"
        );
        let err = edit("bEforE\nmissing", "x", false).unwrap_err().to_string();
        assert!(
            err.contains("closest match at lines 1-2") && err.contains("bEforE"),
            "{err}"
        );
    }

    #[test]
    fn unique_match() {
        assert_eq!(apply("a b c", "b", "x", false).unwrap().0, "a x c");
    }

    #[test]
    fn ambiguous_match_fails() {
        assert!(apply("a a", "a", "x", false).is_err());
        assert_eq!(apply("a a", "a", "x", true).unwrap().0, "x x");
    }

    #[test]
    fn missing_match_fails() {
        assert!(apply("abc", "z", "x", false).is_err());
    }
}
