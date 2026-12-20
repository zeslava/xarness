use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use futures::FutureExt;
use futures::future::{self, BoxFuture};

use crate::domain::message::{Message, ToolCall};
use crate::domain::ports::{Tool, ToolSpec};

pub struct EditFile;
pub struct ReplaceString;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RangeArgs {
    path: String,
    start_line: usize,
    end_line: usize,
    new_string: String,
}

/// Only reorder consecutive, disjoint ranges of the same lexical path. A read,
/// a different file or a malformed call may change what later edits depend on.
pub(crate) fn edit_order(root: &Path, calls: &[ToolCall]) -> Vec<usize> {
    let mut order: Vec<_> = (0..calls.len()).collect();
    if !calls
        .windows(2)
        .any(|pair| pair.iter().all(|c| c.name == "edit_file"))
    {
        return order;
    }
    let ranges: Vec<_> = calls
        .iter()
        .map(|call| {
            if call.name != "edit_file" {
                return None;
            }
            let a: RangeArgs = serde_json::from_str(&call.arguments).ok()?;
            (a.start_line > 0 && a.start_line <= a.end_line)
                .then(|| (super::lexical(root, &a.path), a.start_line, a.end_line))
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

impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace whole lines by number. Prefer this for blocks. First obtain complete lines via read. Output from run, grep or diff does not count. If the range was not fully read, no edit is made and the numbered lines are returned for review. Group disjoint edits to one file together using the original line numbers. They run bottom to top.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1, "description": "First line to replace, 1-based" },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Last line to replace, inclusive" },
                    "new_string": { "type": "string", "description": "Replacement lines with indentation, without line numbers. Empty deletes the range." }
                },
                "required": ["path", "start_line", "end_line", "new_string"],
                "additionalProperties": false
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

impl EditFile {
    pub(super) fn call(
        &self,
        args: Value,
        root: &Path,
        history: &[Message],
        preview_cap: Option<usize>,
    ) -> Result<String> {
        let RangeArgs {
            path,
            start_line: start,
            end_line: end,
            new_string,
        } = super::parse(args)?;
        update_file(root, &path, |file, text| {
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
            Ok(replace_lines(
                &lines,
                start - 1,
                &expected,
                &new_string,
                false,
            ))
        })
    }
}

impl Tool for ReplaceString {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "replace_string".into(),
            description: "Replace a substring in a file. Use a short, unique old_string unless replacing all occurrences. For whole blocks prefer edit_file with line numbers.".into(),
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
        future::ready(self.call(args, root)).boxed()
    }
}

impl ReplaceString {
    fn call(&self, args: Value, root: &Path) -> Result<String> {
        let a: ReplaceArgs = super::parse(args)?;
        update_file(root, &a.path, |_, text| {
            apply(text, &a.old_string, &a.new_string, a.replace_all)
        })
    }
}

fn update_file(
    root: &Path,
    name: &str,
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
    Ok(match at {
        At::Lines(first, last) => format!("edited {name}:{first}-{last} ({change})"),
        At::Count(n) => format!("edited {name} ({n} replacements, {change})"),
    })
}

const UNREAD: &str =
    "range not fully read; no edit made. Check the numbered lines before retrying edit_file.\n";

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
                "read" | "read_file" | "read_symbol" | "edit_file"
            ) {
                continue;
            }
            let Some(Message::Tool { call_id, content }) = history.get(i + 1 + j) else {
                continue;
            };
            if call_id != &call.id {
                continue;
            }
            let content = if call.name == "edit_file" {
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
            let symbols =
                !args["symbol"].is_null() || call.name == "read_symbol" && !args["name"].is_null();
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

/// Only the UI receives the reconstructed preimage. Never send it back as a tool argument.
pub(crate) fn display_arguments(root: &Path, history: &[Message], call: &ToolCall) -> String {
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
    let hint = "For whole lines, use read then edit_file with start_line and end_line.";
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
        "old_string matches {n} times (lines {}); use edit_file with line numbers from read for a whole block, add context for a substring, or set replace_all for every match",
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
        let id = history.len().to_string();
        let call = ToolCall {
            id: id.clone(),
            name: "read".into(),
            arguments: args.to_string(),
        };
        let result = Read.run(args, &root.0).now_or_never().unwrap().unwrap();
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
    fn range_edits_use_exact_positions_and_preserve_line_endings() {
        let root = Workspace::new();
        let file = root.file("a.txt", "same\r\nsame\r\nend");
        let mut history = vec![];
        read(&root, &mut history, json!({"path":"./a.txt","limit":2}));
        read(&root, &mut history, json!({"path":"a.txt","offset":3}));
        let edit = |start: usize, end: usize, new: &str| {
            EditFile.call(
                json!({"path":"a.txt","start_line":start,"end_line":end,"new_string":new}),
                &root.0,
                &history,
                None,
            )
        };
        edit(2, 3, "  first\nsecond\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "same\r\n  first\r\nsecond"
        );
        edit(1, 1, "").unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "  first\r\nsecond");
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
        let args = json!({"path":"a.rs","start_line":2,"end_line":2,"new_string":"    new();"});
        assert!(
            EditFile
                .call(args.clone(), &root.0, &history, None)
                .is_err()
        );
        read(
            &root,
            &mut history,
            json!({"path":"a.rs","offset":2,"limit":1}),
        );
        assert!(
            EditFile
                .call(
                    json!({"start_line":1,"end_line":2,"path":"a.rs","new_string":""}),
                    &root.0,
                    &history,
                    None
                )
                .is_err()
        );
        let changed = "fn f() {\n  old();\n}\n";
        root.file("a.rs", changed);
        let err = EditFile
            .call(args.clone(), &root.0, &history, None)
            .unwrap_err();
        assert!(err.to_string().contains("changed since read"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), changed);
        read(&root, &mut history, json!({"path":"a.rs"}));
        EditFile.call(args, &root.0, &history, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "fn f() {\n    new();\n}\n"
        );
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
        let err = EditFile
            .call(
                json!({"path":"a.txt","start_line":1,"end_line":1,"new_string":""}),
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
            EditFile
                .call(
                    json!({"path":path,"start_line":1,"end_line":1,"new_string":"// done"}),
                    &root.0,
                    &history,
                    None,
                )
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(root.0.join(path)).unwrap(),
                "// done\n"
            );
        }
    }

    #[test]
    fn order_only_disjoint_edits_in_one_uninterrupted_file_group() {
        let edit = |path: &str, start: usize, end: usize| ToolCall {
            id: start.to_string(),
            name: "edit_file".into(),
            arguments: json!({"path":path,"start_line":start,"end_line":end,"new_string":"x"})
                .to_string(),
        };
        let root = Path::new("/project");
        let first = edit("a", 1, 2);
        let last = edit("./a", 5, 6);
        let middle = edit("src/../a", 3, 4);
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
        let range = EditFile.spec().parameters;
        let replace = ReplaceString.spec().parameters;
        for schema in [&range, &replace] {
            assert_eq!(schema["additionalProperties"], false);
            assert!(schema.get("oneOf").is_none());
        }
        assert_eq!(
            range["required"],
            json!(["path", "start_line", "end_line", "new_string"])
        );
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
                EditFile
                    .call(args.clone(), &root.0, &history, None)
                    .is_err()
            );
            assert!(ReplaceString.call(args, &root.0).is_err());
        }
        assert_eq!(std::fs::read_to_string(file).unwrap(), "old");
    }

    #[test]
    fn success_reports_location_and_actual_line_delta_without_source() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file("a.txt", "before\nold\nafter\n");
        let edit = |old: &str, new: &str, all: bool| {
            ReplaceString.call(
                json!({"path":"a.txt","old_string":old,"new_string":new,"replace_all":all}),
                &root.0,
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
