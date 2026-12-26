use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use anyhow::{anyhow, bail};
use futures::future::{BoxFuture, join_all};
use futures::{FutureExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use crate::config::{ModelConfig, merge};
use crate::domain::message::{Access, Message, ToolCall};
use crate::domain::ports::{ChatRequest, ContextOverflow, LlmEvent, LlmProvider, ToolSpec};
use crate::metrics;
use crate::subagents::{self, Subagent, Subagents};
use crate::tools::{self, MAX_TOOL_OUTPUT, MIN_TOOL_OUTPUT, SKILL_TOOL, ToolRegistry};

/// Ephemeral identity; labels may recur within the same session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExecutionId {
    pub generation: u64,
    pub number: usize,
}

#[derive(Clone, Default)]
pub struct ExecutionScope {
    pub generation: u64,
    counter: Arc<AtomicUsize>,
}

impl ExecutionScope {
    pub fn allocate(&self, label: String, background: bool) -> Execution {
        Execution {
            id: ExecutionId {
                generation: self.generation,
                number: self.counter.fetch_add(1, Ordering::Relaxed),
            },
            label,
            background,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Execution {
    pub id: ExecutionId,
    pub label: String,
    pub background: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalOutcome {
    Completed,
    Failed,
    Interrupted,
}

pub enum AgentEvent {
    ChildStarted {
        execution: Execution,
        task: String,
    },
    ChildEvent {
        id: ExecutionId,
        event: Box<AgentEvent>,
    },
    ChildFinished {
        id: ExecutionId,
        outcome: TerminalOutcome,
        truncated: bool,
        explanation: Option<String>,
    },
    RetryFinished {
        sequence: usize,
    },
    TextDelta(String),
    Thinking,
    /// `agent` is the label of the subagent making the call, `None` for the main agent.
    ToolStart {
        name: String,
        arguments: String,
        agent: Option<String>,
    },
    ToolResult {
        output: String,
        is_error: bool,
        agent: Option<String>,
    },
    /// Assistant message plus its tool results, appended to history atomically so an
    /// interrupted run never leaves tool calls without results.
    Commit {
        messages: Vec<Message>,
    },
    /// Replaces the whole history (`/compact`).
    Compacted(Vec<Message>),
    /// Context usage after a model response, as reported by the server.
    Usage {
        used: u32,
        window: Option<u32>,
        cached: Option<u32>,
        scale: f64,
    },
    RequestStarted(Box<metrics::Request>),
    Diagnostic(Value),
    ContextFull {
        prompt: u32,
        reserve: u32,
        window: u32,
    },
    /// Ephemeral reasoning was released under context pressure; messages and tool results stay.
    ReasoningPruned {
        estimated_tokens: u32,
        /// Reasoning was cleared from all messages before this history index.
        before: usize,
    },
    /// A request finished, with its tool calls run.
    Metrics(Box<metrics::Request>),
    /// A tool call waits for the user's answer.
    Approve {
        name: String,
        arguments: String,
        agent: Option<String>,
        reply: oneshot::Sender<Answer>,
    },
    /// A failed request is sent again after `delay`; shown while it waits, not logged.
    Retrying {
        sequence: usize,
        reason: String,
        delay: std::time::Duration,
    },
    Error(String),
    Finished,
}

pub enum Answer {
    Yes,
    /// Declined, optionally with what the model should do instead.
    No(Option<String>),
}

pub struct Run {
    pub executions: ExecutionScope,
    pub provider: Arc<dyn LlmProvider>,
    pub model: ModelConfig,
    pub access: Access,
    pub history: Vec<Message>,
    pub token_scale: f64,
    pub tools: Arc<ToolRegistry>,
    pub instructions: Option<Arc<str>>,
    /// Skill catalog, built at startup only, like the repo map.
    pub skills: Option<Arc<str>>,
    pub repo_map: Option<Arc<str>>,
    pub extra: Option<Value>,
    pub agents: Arc<Subagents>,
    /// Set when this run is a subagent's.
    pub sub: Option<Arc<Subagent>>,
    /// `None` for subagents.
    pub background: Option<Arc<Background>>,
}

pub enum BackgroundEvent {
    /// Sent before any of its events; labels are unique per session.
    Started { execution: Execution },
    /// Tool starts, approvals and metrics of a running subagent, tagged with its label.
    Event(AgentEvent),
    Finished {
        id: ExecutionId,
        label: String,
        report: String,
    },
}

/// Subagents started with `background`. They outlive the turn that started them, so their events
/// bypass the `run_id` check, and report to the TUI when done.
pub struct Background {
    tx: UnboundedSender<BackgroundEvent>,
    tasks: Mutex<BackgroundTasks>,
    started: AtomicUsize,
}

#[derive(Default)]
struct BackgroundTasks {
    generation: u64,
    handles: Vec<AbortHandle>,
}

impl Background {
    pub fn new(tx: UnboundedSender<BackgroundEvent>) -> Self {
        Self {
            tx,
            tasks: Mutex::default(),
            started: AtomicUsize::new(0),
        }
    }

    /// Stops all of them, for `/clear` and `/resume`: their reports belong to another history.
    pub fn cancel(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        tasks.generation += 1;
        for task in tasks.handles.drain(..) {
            task.abort();
        }
    }

    /// `prefix` goes before the report, as it does before a foreground one.
    fn spawn(&self, mut sub: Run, def: &Subagent, prefix: String) -> anyhow::Result<String> {
        // Serialize registration with reset: an aborted old parent cannot register a late
        // background child after the departing session's cancellation pass.
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if sub.executions.generation != tasks.generation {
            bail!("the execution's session has ended");
        }
        let n = self.started.fetch_add(1, Ordering::Relaxed) + 1;
        let label = format!("{}#bg{n}", def.name);
        let execution = sub.executions.allocate(label.clone(), true);
        let id = execution.id;
        let _ = self.tx.send(BackgroundEvent::Started {
            execution: execution.clone(),
        });
        let tx = self.tx.clone();
        let sink: Sink = Arc::new(move |ev| {
            let _ = tx.send(BackgroundEvent::Event(ev));
        });
        let sink = sub_sink(&sink, def, execution, task(&sub));
        let tx = self.tx.clone();
        let task_label = label.clone();
        let task = tokio::spawn(async move {
            let result = drive(&mut sub, &sink).await;
            emit_terminal(&tx_sink(&tx), id, &result);
            let report = match result {
                Ok(o) if o.text.trim().is_empty() => "It ended without a report.".into(),
                Ok(o) if o.truncated => format!("{prefix}{}\n[cut off at max_tokens]", o.text),
                Ok(o) => prefix + &o.text,
                Err(e) => format!("It failed: {e:#}"),
            };
            let _ = tx.send(BackgroundEvent::Finished {
                id,
                label: task_label,
                report,
            });
        });
        tasks.handles.retain(|t| !t.is_finished());
        tasks.handles.push(task.abort_handle());
        Ok(label)
    }
}

fn tx_sink(tx: &UnboundedSender<BackgroundEvent>) -> Sink {
    let tx = tx.clone();
    Arc::new(move |event| {
        let _ = tx.send(BackgroundEvent::Event(event));
    })
}

fn emit_terminal(sink: &Sink, id: ExecutionId, result: &anyhow::Result<Outcome>) {
    let (outcome, truncated, explanation) = match result {
        Ok(o) if !o.text.trim().is_empty() => (
            TerminalOutcome::Completed,
            o.truncated,
            o.truncated.then(|| "cut off at max_tokens".into()),
        ),
        Ok(o) => (
            TerminalOutcome::Failed,
            o.truncated,
            Some(
                if o.truncated {
                    "the subagent's response was cut off at max_tokens"
                } else {
                    "the subagent ended without a report"
                }
                .into(),
            ),
        ),
        Err(e) => (TerminalOutcome::Failed, false, Some(format!("{e:#}"))),
    };
    sink(AgentEvent::ChildFinished {
        id,
        outcome,
        truncated,
        explanation,
    });
}

/// The provider owns backoff; this deadline only describes the visible waiting interval.
#[derive(Default)]
struct RetryTimer {
    pending: Option<(usize, tokio::time::Instant)>,
}

impl RetryTimer {
    async fn next(
        &mut self,
        stream: &mut futures::stream::BoxStream<'static, anyhow::Result<LlmEvent>>,
        sequence: &mut usize,
        sink: &Sink,
    ) -> Option<anyhow::Result<LlmEvent>> {
        loop {
            let deadline = self.pending.map(|(_, at)| at);
            let item = tokio::select! {
                biased;
                item = stream.next() => item,
                _ = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await; } else { std::future::pending::<()>().await; } } => {
                    self.expire(sink);
                    continue;
                }
            };
            match &item {
                Some(Ok(LlmEvent::Retry { delay, .. })) => {
                    *sequence += 1;
                    self.pending = Some((*sequence, tokio::time::Instant::now() + *delay));
                }
                None | Some(Err(_) | Ok(LlmEvent::Done { .. })) => self.pending = None,
                _ => {}
            }
            // Expire only after the caller has emitted Retry's start, on the next receive.
            if !matches!(item, Some(Ok(LlmEvent::Retry { .. }))) {
                self.expire(sink);
            }
            return item;
        }
    }
    fn expire(&mut self, sink: &Sink) {
        if self
            .pending
            .is_some_and(|(_, at)| at <= tokio::time::Instant::now())
        {
            let (sequence, _) = self.pending.take().unwrap();
            sink(AgentEvent::RetryFinished { sequence });
        }
    }
}

type Sink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Requests with tool calls a subagent may make; the next one gets no tools and must report.
const MAX_SUBAGENT_STEPS: usize = 40;

const WRAP_UP: &str = "You have used up your tool calls. Do not call any more tools: report now \
                       what you have found so far, and say what is still unverified.";

/// Result of a call made after the wrap-up note. Weak models ignore the note, and with the tools
/// left out of the request they write the call as plain text instead, which ends the turn with it.
const REFUSED: &str = "Not run: no more tool calls are allowed. Answer now with what you have \
                       found so far.";

/// Start of the answer put in the model's mouth when it calls tools again after the refusal.
/// `tool_choice: "none"` alone only makes it write the call as text; continuing this, it answers.
/// It begins a list: after a bare sentence weak models still go on with a call as text.
/// llama.cpp echoes it in the response.
const PREFILL: &str = "No more tool calls; here is what I found so far:\n\n1. ";

/// Tool-call markup models write as text when calls are off. Sent as stop sequences with the
/// prefill, and cut from the answer for servers that ignore them.
const CALL_MARKUP: [&str; 2] = ["<tool_call>", "<function="];

/// Mutating calls the user may decline in a `/plan` turn before it is wrapped up.
const MAX_PLAN_DECLINES: usize = 2;

const PLAN_WRAP_UP: &str = "The user keeps declining changes in this planning turn. Do not call \
                            any more tools: write the plan now from what you have found, and say \
                            what is still unverified.";

const PLAN_PREFILL: &str = "No more tool calls; here is the plan:\n\n1. ";

/// Times in a row a subagent's cut-off response is discarded and requested again.
const MAX_CUT_OFFS: usize = 2;

const CUT_OFF: &str = "Your previous response was cut off at the output token limit and has \
                       been discarded. Respond again: keep your reasoning short, be concise, \
                       and split long writes into several smaller tool calls.";

struct Outcome {
    /// Text of the final response.
    text: String,
    truncated: bool,
}

pub async fn run(mut r: Run, tx: UnboundedSender<(u64, AgentEvent)>, run_id: u64) {
    let sink: Sink = Arc::new(move |ev| {
        let _ = tx.send((run_id, ev));
    });
    match drive(&mut r, &sink).await {
        Ok(o) if o.truncated => sink(AgentEvent::Error(
            "response cut off at max_tokens (reasoning may have used it up)".into(),
        )),
        Ok(_) => {}
        Err(e) => sink(AgentEvent::Error(format!("{e:#}"))),
    }
    sink(AgentEvent::Finished);
}

/// Requests and runs tool calls until the model answers without any.
async fn drive(r: &mut Run, sink: &Sink) -> anyhow::Result<Outcome> {
    let mut retry_sequence = 0;
    let mut context_window = match r.model.context_window {
        Some(c) => Some(c),
        None => r.provider.context_window(&r.model.id).await,
    };
    let mut window_origin = window_source(r, context_window).to_string();
    // Server-reported prompt size / our char-based estimate; corrects the estimator per model.
    let mut scale = r.token_scale;
    let mut retried = false;
    let mut server_rejected = false;
    let mut steps = 0;
    let mut reads = metrics::ReadTracker::new();
    let mut cut_offs = 0;
    let mut refused = false;
    let mut forced = false;
    let mut declined = 0;
    'turn: loop {
        let system = system_prompt(
            r.access,
            &r.tools,
            r.instructions.as_deref(),
            r.skills.as_deref(),
            r.repo_map.as_deref(),
            r.sub.as_deref(),
        );
        // Subagents at their step limit and repeatedly declined plan turns report what they
        // found. Context pressure never drops committed history or forces a fabricated answer.
        let planned = declined >= MAX_PLAN_DECLINES;
        let wrap_up = planned || r.sub.is_some() && steps >= MAX_SUBAGENT_STEPS;
        let mut tools = r
            .tools
            .specs(r.access, r.sub.as_ref().and_then(|s| s.tools.as_deref()));
        if r.sub.is_none() {
            tools.extend(r.agents.spec());
        }
        let (internal_specs, mcp_specs) = spec_split(&tools);
        let reserve = r.model.max_tokens.unwrap_or(DEFAULT_OUTPUT_RESERVE);
        let mut messages = vec![Message::System(system)];
        messages.extend(r.history.iter().cloned());
        // One message: some chat templates reject two user messages in a row.
        let wrap_up_note = if planned { PLAN_WRAP_UP } else { WRAP_UP };
        let notes: Vec<&str> = [(cut_offs > 0, CUT_OFF), (wrap_up, wrap_up_note)]
            .into_iter()
            .filter_map(|(on, s)| on.then_some(s))
            .collect();
        if !notes.is_empty() {
            messages.push(Message::User(notes.join("\n\n")));
        }
        let mut extra = r.extra.clone();
        if forced {
            messages.push(Message::Assistant {
                content: if planned { PLAN_PREFILL } else { PREFILL }.to_string(),
                reasoning: String::new(),
                tool_calls: Vec::new(),
            });
            let none = serde_json::json!({ "tool_choice": "none", "stop": CALL_MARKUP });
            match &mut extra {
                Some(x) => merge(x, none),
                None => extra = Some(none),
            }
        }
        let estimated =
            internal_specs + mcp_specs + messages.iter().map(message_tokens).sum::<usize>();
        let mut stats = metrics::Request {
            context_window,
            window_source: window_origin.clone(),
            output_reserve: reserve,
            max_tokens: r.model.max_tokens,
            estimate_scale: scale,
            messages: messages.len(),
            estimated,
            ..request_breakdown(r, &messages, internal_specs, mcp_specs)
        };
        let prompt = (estimated as f64 * scale).ceil() as u32;
        if let Some(window) = context_window
            && (std::mem::take(&mut server_rejected) || prompt.saturating_add(reserve) > window)
        {
            // Keep the prefix stable while it fits. Before stopping, reclaim only ephemeral
            // reasoning from earlier steps; keep the latest step's reasoning for continuity.
            let (before, reclaimed) = prune_reasoning(&mut r.history);
            if reclaimed > 0 {
                sink(AgentEvent::ReasoningPruned {
                    estimated_tokens: (reclaimed as f64 * scale).ceil() as u32,
                    before,
                });
                continue 'turn;
            }
            stats.outcome = "context_full".into();
            sink(AgentEvent::Metrics(Box::new(stats)));
            sink(AgentEvent::ContextFull {
                prompt,
                reserve,
                window,
            });
            bail!(
                "Context needs about {prompt} input tokens + {reserve} reserved for the answer, window {window}. History kept. Use /compact to summarize or /clear to start a new session."
            );
        }
        let req = ChatRequest {
            model: r.model.id.clone(),
            max_tokens: r.model.max_tokens,
            temperature: r.model.temperature,
            messages,
            tools,
            extra,
        };

        sink(AgentEvent::RequestStarted(Box::new(stats.clone())));
        let started = Instant::now();
        let mut stream = r.provider.stream(req);
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut calls = Vec::new();
        let mut truncated = false;
        let mut done = false;
        // Server tokens of this request and response, if reported.
        let mut used = None;
        let mut retry = RetryTimer::default();
        while let Some(ev) = retry.next(&mut stream, &mut retry_sequence, sink).await {
            if stats.first_token_ms.is_none()
                && matches!(ev, Ok(LlmEvent::TextDelta(_) | LlmEvent::ReasoningDelta(_)))
            {
                stats.first_token_ms = Some(started.elapsed().as_millis() as u64);
            }
            match ev {
                Ok(LlmEvent::TextDelta(t)) => {
                    text.push_str(&t);
                    sink(AgentEvent::TextDelta(t));
                }
                Ok(LlmEvent::ReasoningDelta(t)) => {
                    reasoning.push_str(&t);
                    sink(AgentEvent::Thinking);
                }
                Ok(LlmEvent::Done {
                    tool_calls,
                    prompt_tokens,
                    completion_tokens,
                    reasoning_tokens,
                    cached_tokens,
                    truncated: t,
                }) => {
                    done = true;
                    // A cut-off tool call likely has incomplete arguments; don't run it.
                    calls = if t { Vec::new() } else { tool_calls };
                    truncated = t;
                    stats.prompt_tokens = prompt_tokens;
                    stats.completion_tokens = completion_tokens;
                    stats.reasoning_tokens = reasoning_tokens;
                    stats.cached_tokens = cached_tokens;
                    if let Some(n) = prompt_tokens {
                        scale = n as f64 / estimated as f64;
                        used = Some(n + completion_tokens.unwrap_or(0));
                        sink(AgentEvent::Usage {
                            used: n + completion_tokens.unwrap_or(0),
                            window: context_window,
                            cached: cached_tokens,
                            scale,
                        });
                    }
                }
                Ok(LlmEvent::Retry { reason, delay }) => {
                    text.clear();
                    reasoning.clear();
                    stats.first_token_ms = None;
                    sink(AgentEvent::Retrying {
                        sequence: retry_sequence,
                        reason,
                        delay,
                    });
                }
                Err(e) => {
                    if let Some(o) = e.downcast_ref::<ContextOverflow>()
                        && !retried
                        && text.is_empty()
                    {
                        scale = o.prompt_tokens as f64 / estimated as f64;
                        context_window = Some(
                            context_window.map_or(o.context_window, |c| c.min(o.context_window)),
                        );
                        retried = true;
                        server_rejected = true;
                        stats.outcome = "context_overflow".into();
                        stats.prompt_tokens = Some(o.prompt_tokens);
                        stats.context_window = context_window;
                        stats.window_source = "server_error".into();
                        window_origin = "server_error".into();
                        stats.duration_ms = started.elapsed().as_millis() as u64;
                        sink(AgentEvent::Metrics(Box::new(stats)));
                        continue 'turn;
                    }
                    stats.outcome = format!("error: {e:#}");
                    stats.duration_ms = started.elapsed().as_millis() as u64;
                    sink(AgentEvent::Metrics(Box::new(stats)));
                    return Err(e);
                }
            }
        }

        stats.duration_ms = started.elapsed().as_millis() as u64;
        if !done {
            stats.outcome = "incomplete_response".into();
            sink(AgentEvent::Metrics(Box::new(stats)));
            bail!("model response ended without a completion event; history kept");
        }
        stats.outcome = if truncated {
            "output_limit"
        } else if calls.is_empty() {
            "answer"
        } else {
            "tool_calls"
        }
        .into();
        retried = false;
        if forced {
            cut_call_markup(&mut text);
        }
        // A subagent's report is all its caller gets, so a cut-off one is worth another try.
        // The partial response stays out of history: the retry reuses the same prefix.
        if truncated && r.sub.is_some() && cut_offs < MAX_CUT_OFFS {
            cut_offs += 1;
            sink(AgentEvent::Metrics(Box::new(stats)));
            continue;
        }
        cut_offs = 0;
        // Calls are refused once; made again, the response is dropped (the request is repeated on
        // the same prefix) and the answer is begun for the model. If it still calls tools, they
        // are dropped and the turn ends with the text.
        if wrap_up && refused && !calls.is_empty() {
            if !forced {
                forced = true;
                sink(AgentEvent::Metrics(Box::new(stats)));
                continue;
            }
            calls.clear();
            sink(AgentEvent::Error(
                "kept calling tools after being told to answer; turn ended".into(),
            ));
        }
        let tools_started = Instant::now();
        let final_text = calls.is_empty().then(|| text.clone());
        let mut batch = vec![Message::Assistant {
            content: text,
            reasoning,
            tool_calls: calls.clone(),
        }];
        let reserve = r.model.max_tokens.unwrap_or(DEFAULT_OUTPUT_RESERVE);
        let used = used.unwrap_or((estimated as f64 * scale) as u32);
        let free = context_window.map_or(0, |w| w.saturating_sub(used + reserve));
        let cap = output_cap(context_window, free, scale, calls.len());
        let outputs = if wrap_up {
            refused = !calls.is_empty();
            calls.iter().map(|_| (REFUSED.to_string(), true)).collect()
        } else {
            let (outputs, n) = run_calls(r, &calls, cap, sink).await;
            declined += n;
            outputs
        };
        for (c, (output, is_error)) in calls.iter().zip(outputs) {
            stats
                .tools
                .push(reads.record(r.tools.root(), steps, c, &output, is_error));
            batch.push(Message::Tool {
                call_id: c.id.clone(),
                content: output,
            });
        }
        stats.tools_ms = tools_started.elapsed().as_millis() as u64;
        sink(AgentEvent::Metrics(Box::new(stats)));
        r.history.extend(batch.iter().cloned());
        // Keep reasoning in session memory too; Message's serialization omits it from disk.
        sink(AgentEvent::Commit { messages: batch });

        if let Some(text) = final_text {
            return Ok(Outcome { text, truncated });
        }
        steps += 1;
    }
}

/// With `parallel`, consecutive `agent` calls form one group and run in parallel; any other call
/// is a group of its own. Independent line edits are ordered separately in run_calls.
fn call_groups(calls: &[ToolCall], parallel: bool) -> Vec<Range<usize>> {
    let mut groups: Vec<Range<usize>> = Vec::new();
    for (i, c) in calls.iter().enumerate() {
        match groups.last_mut() {
            Some(g)
                if parallel
                    && c.name == subagents::TOOL
                    && calls[g.start].name == subagents::TOOL =>
            {
                g.end = i + 1
            }
            _ => groups.push(i..i + 1),
        }
    }
    groups
}

/// Outputs of `calls`, in order, and how many of them were `PlanDeclined`.
async fn run_calls(
    r: &Run,
    calls: &[ToolCall],
    cap: usize,
    sink: &Sink,
) -> (Vec<(String, bool)>, usize) {
    let start = |c: &ToolCall| {
        sink(AgentEvent::ToolStart {
            name: c.name.clone(),
            arguments: tools::display_arguments(r.tools.root(), &r.history, c),
            agent: None,
        })
    };
    // Execution can be bottom-up, but the committed results must match call IDs in model order.
    let order = tools::edit_order(r.tools.root(), calls);
    let mut out = vec![(String::new(), false); calls.len()];
    let mut declined = 0;
    for range in call_groups(calls, r.agents.parallel) {
        let group = &calls[range.clone()];
        if group[0].name == subagents::TOOL && r.sub.is_none() {
            group.iter().for_each(start);
            let runs = group.iter().enumerate().map(|(k, c)| {
                let label = (group.len() > 1).then(|| format!("#{}", k + 1));
                delegate(r, c, label, sink)
            });
            for (i, result) in range.zip(join_all(runs).await) {
                out[i] = finish(r, subagents::TOOL, result, cap, sink);
            }
        } else {
            for &i in &order[range] {
                let c = &calls[i];
                start(c);
                // The refusal of a repeat is only for the model: the user gets an empty,
                // non-error result, which ends the call without logging anything.
                if let Some(output) = repeat_error(r, &calls[..i], &out[..i], c) {
                    sink(AgentEvent::ToolResult {
                        output: String::new(),
                        is_error: false,
                        agent: None,
                    });
                    out[i] = (output, true);
                    continue;
                }
                let result = call_tool(r, c, sink, cap).await;
                if result.as_ref().is_err_and(|e| e.is::<PlanDeclined>()) {
                    declined += 1;
                }
                out[i] = finish(r, &c.name, result, cap, sink);
            }
        }
    }
    (out, declined)
}

/// Match calls and results by position within each committed batch. Stop at a
/// mutation or turn boundary, and never re-read a file just to suggest a symbol.
fn repeat_error(
    r: &Run,
    earlier: &[ToolCall],
    outputs: &[(String, bool)],
    c: &ToolCall,
) -> Option<String> {
    let changes =
        |p: &ToolCall| p.name == subagents::TOOL || r.tools.call_is_mutating(&p.name, &p.arguments);
    if changes(c) {
        return None;
    }
    let turn = r
        .history
        .iter()
        .enumerate()
        .rev()
        .take_while(|(_, m)| !matches!(m, Message::User(_)))
        .filter_map(|(i, m)| match m {
            Message::Assistant { tool_calls, .. } => {
                Some(tool_calls.iter().enumerate().rev().map(move |(j, call)| {
                    let result = match r.history.get(i + 1 + j) {
                        Some(Message::Tool { call_id, content }) if call_id == &call.id => {
                            content.as_str()
                        }
                        _ => "",
                    };
                    (call, result)
                }))
            }
            _ => None,
        })
        .flatten();
    let batch = earlier
        .iter()
        .zip(outputs)
        .rev()
        .map(|(call, (s, _))| (call, s.as_str()));
    for (p, result) in batch.chain(turn) {
        if p.name == c.name && same_args(&p.arguments, &c.arguments) {
            if matches!(c.name.as_str(), "read" | "outline") {
                let prefix = "error: already returned ";
                let header = result.strip_prefix(prefix).unwrap_or(result);
                if header.starts_with("[outline of ") {
                    return Some(format!("{prefix}{}", header.lines().next().unwrap()));
                }
            }
            return Some(
                "error: this exact call was already made in this turn and \
                         nothing has changed since; use its result above instead of \
                         repeating it"
                    .into(),
            );
        }
        if changes(p) {
            return None;
        }
    }
    None
}

fn same_args(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (serde_json::from_str::<Value>(a), serde_json::from_str::<Value>(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

fn finish(
    r: &Run,
    name: &str,
    result: anyhow::Result<String>,
    cap: usize,
    sink: &Sink,
) -> (String, bool) {
    let (output, is_error) = match result {
        Ok(out) => (out, false),
        Err(e) => (format!("error: {e:#}"), true),
    };
    let original_bytes = output.len();
    let output = match name {
        SKILL_TOOL if !is_error => output,
        "read" | "read_file" if !is_error => cap_read(output, cap, r.tools.root()),
        "diff" | "read_symbol" | "outline" if !is_error => cap_symbol(output, cap, r.tools.root()),
        _ => cap_output(output, cap, r.tools.root()),
    };
    if original_bytes > cap && (name != SKILL_TOOL || is_error) {
        sink(AgentEvent::Diagnostic(serde_json::json!({
            "event": "tool_output_limited", "tool": name, "reason": "output_limit",
            "original_bytes": original_bytes, "shown_bytes": output.len(), "limit_bytes": cap
        })));
    }
    sink(AgentEvent::ToolResult {
        output: output.clone(),
        is_error,
        agent: None,
    });
    (output, is_error)
}

fn check_elided(c: &ToolCall) -> anyhow::Result<()> {
    if c.arguments.contains(ELIDED_ARG) {
        // Models imitate the elided calls they see in history; running such a call would
        // write the mark into a file instead of the content.
        bail!(
            "`{ELIDED_ARG}` is a placeholder from elided history, not real content; \
             pass the actual text"
        );
    }
    Ok(())
}

async fn call_tool(r: &Run, c: &ToolCall, sink: &Sink, cap: usize) -> anyhow::Result<String> {
    check_elided(c)?;
    if c.name == subagents::TOOL {
        bail!("subagents cannot start other agents");
    }
    // A job's report arrives after the subagent has finished, as a notice to the main agent,
    // which never saw the job start.
    if r.sub.is_some()
        && c.name == "run"
        && serde_json::from_str::<serde_json::Value>(&c.arguments)
            .is_ok_and(|a| a["background"] == true)
    {
        bail!("subagents cannot start background jobs; run the command without `background`");
    }
    let allow = r.sub.as_ref().and_then(|s| s.tools.as_deref());
    let (name, arguments) = r
        .tools
        .resolve_call(r.access, allow, &c.name, &c.arguments)?;
    let answer = if r.tools.needs_approval(r.access, &name, &arguments) {
        let (reply, answer) = oneshot::channel();
        sink(AgentEvent::Approve {
            name: name.clone(),
            arguments: if matches!(
                c.name.as_str(),
                "delete_lines" | "insert" | "replace_symbol"
            ) {
                tools::display_arguments(r.tools.root(), &r.history, c)
            } else {
                arguments.clone()
            },
            agent: None,
            reply,
        });
        answer.await.unwrap_or(Answer::No(None))
    } else {
        Answer::Yes
    };
    match answer {
        Answer::Yes => {
            r.tools
                .run_with_history(r.access, allow, &name, &arguments, &r.history, cap)
                .await
        }
        Answer::No(reason) if r.access == Access::Plan && r.tools.is_mutating(&name) => {
            Err(PlanDeclined(reason).into())
        }
        Answer::No(None) => Err(anyhow!("the user declined this call")),
        Answer::No(Some(reason)) => Err(anyhow!("the user declined this call and said: {reason}")),
    }
}

/// A mutating call the user declined in a `/plan` turn, with what they said. Counted by
/// `run_calls`: after `MAX_PLAN_DECLINES` the turn must answer.
#[derive(Debug)]
struct PlanDeclined(Option<String>);

impl std::fmt::Display for PlanDeclined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the user declined this call")?;
        if let Some(reason) = &self.0 {
            write!(f, " and said: {reason}")?;
        }
        f.write_str(
            ". This turn is for planning, not for changes: describe this change in your plan \
             instead of making it",
        )
    }
}

impl std::error::Error for PlanDeclined {}

#[derive(Deserialize)]
struct DelegateArgs {
    agent: String,
    task: String,
    dir: Option<String>,
    #[serde(default)]
    background: bool,
}

/// Where a subagent works when the call sets `dir`.
struct Workdir {
    tools: Arc<ToolRegistry>,
    instructions: Option<Arc<str>>,
    repo_map: Option<Arc<str>>,
    /// Outside the caller's root: read-only, so one approval does not widen the write sandbox.
    read_only: bool,
}

async fn workdir(r: &Run, c: &ToolCall, dir: &str, sink: &Sink) -> anyhow::Result<Option<Workdir>> {
    let root = r.tools.root();
    let path = tools::resolve_path(root, dir)?;
    if path == root {
        return Ok(None);
    }
    if !path.is_dir() {
        bail!("`{dir}` is not a directory");
    }
    let read_only = !path.starts_with(root);
    if read_only {
        let (reply, answer) = oneshot::channel();
        sink(AgentEvent::Approve {
            name: c.name.clone(),
            arguments: c.arguments.clone(),
            agent: None,
            reply,
        });
        match answer.await.unwrap_or(Answer::No(None)) {
            Answer::Yes => {}
            Answer::No(None) => bail!("the user declined this call"),
            Answer::No(Some(reason)) => bail!("the user declined this call and said: {reason}"),
        }
    }
    let ctx = r.agents.dir_context(&path).await;
    Ok(Some(Workdir {
        tools: Arc::new(r.tools.rooted(path)),
        instructions: ctx.instructions.clone(),
        repo_map: ctx.repo_map.clone(),
        read_only,
    }))
}

/// Runs an `agent` call: a subagent with a history of its own, starting from the task alone.
/// Only its final response comes back. `suffix` tells parallel runs apart in the TUI.
fn delegate<'a>(
    r: &'a Run,
    c: &'a ToolCall,
    suffix: Option<String>,
    sink: &'a Sink,
) -> BoxFuture<'a, anyhow::Result<String>> {
    async move {
        check_elided(c)?;
        let a: DelegateArgs =
            serde_json::from_str(&c.arguments).map_err(|e| anyhow!("invalid arguments: {e}"))?;
        let def = r
            .agents
            .get(&a.agent)
            .ok_or_else(|| anyhow!("unknown agent `{}`", a.agent))?;
        let (provider, model) = match &def.target {
            Some(t) => (Arc::clone(&t.provider), t.model.clone()),
            None => (Arc::clone(&r.provider), r.model.clone()),
        };
        // On the caller's model the caller's level applies unless one is set; an own model
        // starts at its default level.
        let level = match (&def.think, &def.target) {
            (Some(l), _) => Some(l.clone()),
            (None, Some(_)) => model.think.as_ref().and_then(|t| t.default.clone()),
            (None, None) => None,
        };
        let mut extra = match level {
            Some(l) => Some(
                model
                    .think
                    .as_ref()
                    .and_then(|t| t.levels.get(&l))
                    .cloned()
                    .ok_or_else(|| anyhow!("model `{}` has no think level `{l}`", model.id))?,
            ),
            None if def.target.is_some() => None,
            None => r.extra.clone(),
        };
        if let Some(e) = &def.extra {
            match &mut extra {
                Some(x) => merge(x, e.clone()),
                None => extra = Some(e.clone()),
            }
        }
        let wd = match &a.dir {
            Some(d) => workdir(r, c, d, sink).await?,
            None => None,
        };
        let moved = wd.is_some();
        // A subagent has a prompt of its own, so hiding its mutating tools costs the caller's
        // cache nothing; of a `/plan` turn too, fixed at start, since a background one outlives it.
        let (read_only, tools, instructions, repo_map) = match wd {
            Some(w) => (w.read_only, w.tools, w.instructions, w.repo_map),
            None => (
                false,
                Arc::clone(&r.tools),
                r.instructions.clone(),
                r.repo_map.clone(),
            ),
        };
        let access = if read_only || r.access != Access::Full {
            Access::ReadOnly
        } else {
            Access::Full
        };
        let mut sub = Run {
            executions: r.executions.clone(),
            provider,
            model,
            access,
            history: vec![Message::User(a.task)],
            token_scale: 1.0,
            tools,
            instructions,
            skills: r.skills.clone().filter(|_| def.allows(SKILL_TOOL)),
            repo_map,
            extra,
            agents: Arc::clone(&r.agents),
            sub: Some(Arc::clone(def)),
            background: None,
        };
        let prefix = if moved {
            format!("(paths relative to {})\n", sub.tools.root().display())
        } else {
            String::new()
        };
        if a.background {
            let bg = r
                .background
                .as_ref()
                .filter(|_| r.agents.parallel)
                .ok_or_else(|| anyhow!("background agents are unavailable"))?;
            let label = bg.spawn(sub, def, prefix)?;
            return Ok(format!(
                "Started in the background as `{label}`. Its report arrives as a new message when \
                 it finishes: do not wait or poll for it, continue with other work or end your turn."
            ));
        }
        let label = format!("{}{}", def.name, suffix.unwrap_or_default());
        let execution = r.executions.allocate(label, false);
        let id = execution.id;
        let sub_sink = sub_sink(sink, def, execution, task(&sub));
        let result = drive(&mut sub, &sub_sink).await;
        emit_terminal(sink, id, &result);
        let out = result?;
        if out.text.trim().is_empty() {
            bail!(if out.truncated {
                "the subagent's response was cut off at max_tokens"
            } else {
                "the subagent ended without a report"
            });
        }
        if out.truncated {
            return Ok(format!("{prefix}{}\n[cut off at max_tokens]", out.text));
        }
        Ok(prefix + &out.text)
    }
    .boxed()
}

fn task(sub: &Run) -> String {
    match sub.history.first() {
        Some(Message::User(t)) => t.clone(),
        _ => String::new(),
    }
}

/// Passes on what the TUI shows of a subagent's work, tagged with `label`. Its history and
/// context usage stay with it: only the final response reaches the caller.
fn sub_sink(parent: &Sink, def: &Subagent, execution: Execution, task: String) -> Sink {
    let label = execution.label.clone();
    let id = execution.id;
    parent(AgentEvent::ChildStarted { execution, task });
    let outer = Arc::clone(parent);
    let parent: Sink = Arc::new(move |event| {
        outer(AgentEvent::ChildEvent {
            id,
            event: Box::new(event),
        })
    });
    let model = def.target.as_ref().map(|t| t.label.clone());
    Arc::new(move |ev| match ev {
        AgentEvent::TextDelta(text) => parent(AgentEvent::TextDelta(text)),
        AgentEvent::ToolStart {
            name, arguments, ..
        } => parent(AgentEvent::ToolStart {
            name,
            arguments,
            agent: Some(label.clone()),
        }),
        AgentEvent::ToolResult {
            output, is_error, ..
        } => parent(AgentEvent::ToolResult {
            output,
            is_error,
            agent: Some(label.clone()),
        }),
        AgentEvent::Approve {
            name,
            arguments,
            reply,
            ..
        } => parent(AgentEvent::Approve {
            name,
            arguments,
            agent: Some(label.clone()),
            reply,
        }),
        AgentEvent::Metrics(mut m) => {
            m.model = model.clone().unwrap_or_default();
            m.agent = Some(label.clone());
            parent(AgentEvent::Metrics(m))
        }
        AgentEvent::RequestStarted(mut m) => {
            m.model = model.clone().unwrap_or_default();
            m.agent = Some(label.clone());
            parent(AgentEvent::RequestStarted(m))
        }
        AgentEvent::Diagnostic(mut meta) => {
            meta["agent"] = serde_json::json!(label);
            if let Some(model) = &model {
                meta["model"] = serde_json::json!(model);
            }
            parent(AgentEvent::Diagnostic(meta))
        }
        AgentEvent::ReasoningPruned {
            estimated_tokens, ..
        } => parent(AgentEvent::Diagnostic(serde_json::json!({
            "event": "reasoning_pruned", "estimated_tokens": estimated_tokens,
            "agent": label, "model": model
        }))),
        AgentEvent::Retrying {
            sequence,
            reason,
            delay,
        } => parent(AgentEvent::Retrying {
            sequence,
            reason: format!("{label}: {reason}"),
            delay,
        }),
        AgentEvent::RetryFinished { sequence } => parent(AgentEvent::RetryFinished { sequence }),
        _ => {}
    })
}

const COMPACT_PROMPT: &str = "You summarize a conversation between a user and a coding agent \
so the agent can continue the work from the summary alone. Keep: the user's goals and constraints, \
decisions made and why, files read or changed and what changed in them, commands run and their \
outcomes, errors and unresolved problems, the current state and next steps. Be specific: exact \
paths, identifiers, values. Omit pleasantries. Write in the language the user writes in.";
const COMPACT_REQUEST: &str = "Summarize the conversation so far.";

/// Summarizes the history with the model and sends it back as a request/summary pair, so roles
/// keep alternating once the next user message is appended. On failure the history is kept.
pub async fn compact(
    r: Run,
    focus: Option<String>,
    tx: UnboundedSender<(u64, AgentEvent)>,
    run_id: u64,
) {
    let context_window = match r.model.context_window {
        Some(c) => Some(c),
        None => r.provider.context_window(&r.model.id).await,
    };
    let sink: Sink = Arc::new(move |ev| {
        let _ = tx.send((run_id, ev));
    });
    match summarize_history(&r, focus.as_deref(), context_window, &sink).await {
        Ok(summary) => {
            sink(AgentEvent::TextDelta(summary.clone()));
            sink(AgentEvent::Compacted(vec![
                Message::User(COMPACT_REQUEST.into()),
                Message::Assistant {
                    content: summary,
                    reasoning: String::new(),
                    tool_calls: Vec::new(),
                },
            ]));
        }
        Err(e) => sink(AgentEvent::Error(format!(
            "compaction failed; history kept: {e:#}"
        ))),
    }
    sink(AgentEvent::Finished);
}

/// Ask for a summary as an ordinary continuation, preserving the native chat history.
async fn summarize_history(
    r: &Run,
    focus: Option<&str>,
    window: Option<u32>,
    sink: &Sink,
) -> anyhow::Result<String> {
    let mut server_window = None;
    loop {
        let (mut req, internal_tokens, mcp_tokens) = summary_request(r, focus);
        let tool_tokens = internal_tokens + mcp_tokens;
        let reserve = req.max_tokens.unwrap_or(DEFAULT_OUTPUT_RESERVE);
        let mut estimated = tool_tokens + req.messages.iter().map(message_tokens).sum::<usize>();
        let prompt = (estimated as f64 * r.token_scale).ceil() as u32;
        // Keep the cached prefix when possible. The summary starts a new user turn,
        // so all reasoning in this private copy is disposable under pressure.
        let pressure =
            server_window.is_some() || window.is_some_and(|w| prompt.saturating_add(reserve) > w);
        if pressure {
            clear_reasoning(&mut req.messages);
            estimated = tool_tokens + req.messages.iter().map(message_tokens).sum::<usize>();
        }
        let stats = metrics::Request {
            compact: true,
            context_window: server_window.or(window),
            window_source: if server_window.is_some() {
                "server_error"
            } else {
                window_source(r, window)
            }
            .into(),
            output_reserve: reserve,
            max_tokens: req.max_tokens,
            estimate_scale: r.token_scale,
            messages: req.messages.len(),
            estimated,
            ..request_breakdown(r, &req.messages, internal_tokens, mcp_tokens)
        };
        let can_retry = !pressure
            && req.messages.iter().any(
                |m| matches!(m, Message::Assistant { reasoning, .. } if !reasoning.is_empty()),
            );
        let result = send_summary(r, req, stats, sink).await;
        if can_retry
            && let Err(e) = &result
            && let Some(o) = e.downcast_ref::<ContextOverflow>()
        {
            server_window = Some(o.context_window);
            continue;
        }
        return result;
    }
}

fn summary_request(r: &Run, focus: Option<&str>) -> (ChatRequest, usize, usize) {
    let system = system_prompt(
        r.access,
        &r.tools,
        r.instructions.as_deref(),
        r.skills.as_deref(),
        r.repo_map.as_deref(),
        r.sub.as_deref(),
    );
    let mut tools = r
        .tools
        .specs(r.access, r.sub.as_ref().and_then(|s| s.tools.as_deref()));
    if r.sub.is_none() {
        tools.extend(r.agents.spec());
    }
    let (tool_tokens, mcp_tokens) = spec_split(&tools);
    let mut messages = vec![Message::System(system)];
    messages.extend(r.history.iter().cloned());
    let mut request = format!(
        "{COMPACT_REQUEST}\n\n{COMPACT_PROMPT}\nDo not call tools. Return only the summary."
    );
    if let Some(focus) = focus {
        request.push_str(&format!("\nFocus on: {focus}"));
    }
    messages.push(Message::User(request));
    let req = ChatRequest {
        model: r.model.id.clone(),
        max_tokens: r.model.max_tokens,
        temperature: r.model.temperature,
        messages,
        tools,
        extra: r.extra.clone(),
    };
    (req, tool_tokens, mcp_tokens)
}

async fn send_summary(
    r: &Run,
    req: ChatRequest,
    mut stats: metrics::Request,
    sink: &Sink,
) -> anyhow::Result<String> {
    sink(AgentEvent::RequestStarted(Box::new(stats.clone())));
    let started = Instant::now();
    let mut stream = r.provider.stream(req);
    let mut summary = String::new();
    let mut failure = None;
    let mut overflow = false;
    let mut done = false;
    let mut retry_sequence = 0;
    let mut retry = RetryTimer::default();
    while let Some(ev) = retry.next(&mut stream, &mut retry_sequence, sink).await {
        if stats.first_token_ms.is_none()
            && matches!(ev, Ok(LlmEvent::TextDelta(_) | LlmEvent::ReasoningDelta(_)))
        {
            stats.first_token_ms = Some(started.elapsed().as_millis() as u64);
        }
        match ev {
            Ok(LlmEvent::TextDelta(t)) => summary.push_str(&t),
            Ok(LlmEvent::ReasoningDelta(_)) => sink(AgentEvent::Thinking),
            Ok(LlmEvent::Done {
                truncated,
                tool_calls,
                prompt_tokens,
                completion_tokens,
                reasoning_tokens,
                cached_tokens,
            }) => {
                done = true;
                stats.prompt_tokens = prompt_tokens;
                stats.completion_tokens = completion_tokens;
                stats.reasoning_tokens = reasoning_tokens;
                stats.cached_tokens = cached_tokens;
                if truncated {
                    failure = Some(anyhow!("summary cut off at max_tokens"));
                } else if !tool_calls.is_empty() {
                    failure = Some(anyhow!(
                        "expected a summary, but the model requested tool calls"
                    ));
                }
            }
            Ok(LlmEvent::Retry { reason, delay }) => {
                summary.clear();
                stats.first_token_ms = None;
                sink(AgentEvent::Retrying {
                    sequence: retry_sequence,
                    reason,
                    delay,
                });
            }
            Err(e) => {
                overflow = e.is::<ContextOverflow>();
                if let Some(o) = e.downcast_ref::<ContextOverflow>() {
                    stats.context_window = Some(o.context_window);
                    stats.window_source = "server_error".into();
                    stats.prompt_tokens = Some(o.prompt_tokens);
                }
                failure = Some(e);
                break;
            }
        }
    }
    stats.duration_ms = started.elapsed().as_millis() as u64;
    stats.outcome = if overflow {
        "context_overflow"
    } else if failure.is_some() || !done || summary.trim().is_empty() {
        "error"
    } else {
        "summary"
    }
    .into();
    sink(AgentEvent::Metrics(Box::new(stats)));
    if let Some(e) = failure {
        return Err(e);
    }
    anyhow::ensure!(
        done && !summary.trim().is_empty(),
        "summary is empty or response incomplete"
    );
    Ok(summary)
}

const DEFAULT_OUTPUT_RESERVE: u32 = 2048;
/// Initial guess before the server reports real counts; ~3 chars/token errs on the safe side.
const CHARS_PER_TOKEN: usize = 3;

fn estimate_tokens(s: &str) -> usize {
    s.len() / CHARS_PER_TOKEN + 1
}

fn message_tokens(m: &Message) -> usize {
    // +4 for per-message role/framing overhead
    4 + match m {
        Message::System(c) | Message::User(c) | Message::Tool { content: c, .. } => {
            estimate_tokens(c)
        }
        Message::Assistant {
            content,
            reasoning,
            tool_calls,
        } => {
            estimate_tokens(content)
                + estimate_tokens(reasoning)
                + tool_calls
                    .iter()
                    .map(|c| estimate_tokens(&c.name) + estimate_tokens(&c.arguments))
                    .sum::<usize>()
        }
    }
}

/// Estimated tokens of tool specs, split into built-in tools and the external MCP aggregate
/// (a single spec whose description carries the server/tool map).
fn spec_split(tools: &[ToolSpec]) -> (usize, usize) {
    let spec = |t: &ToolSpec| {
        estimate_tokens(&t.name)
            + estimate_tokens(&t.description)
            + estimate_tokens(&t.parameters.to_string())
    };
    let mcp = tools.iter().filter(|t| t.name == "mcp").map(&spec).sum();
    (
        tools.iter().filter(|t| t.name != "mcp").map(&spec).sum(),
        mcp,
    )
}

/// Use the actual outgoing messages for both regular and compaction requests.
fn request_breakdown(
    r: &Run,
    messages: &[Message],
    builtin: usize,
    mcp: usize,
) -> metrics::Request {
    let mut stats = metrics::Request::new();
    breakdown(&mut stats, messages);
    for (key, value) in [
        ("agents_md", r.instructions.as_deref().map(str::trim)),
        ("skills", r.skills.as_deref()),
        ("repomap", r.repo_map.as_deref()),
    ] {
        if let Some(text) = value {
            let tokens = estimate_tokens(text);
            *stats.context.get_mut("system").expect("system prompt") -= tokens;
            stats.context.insert(key.into(), tokens);
        }
    }
    for (key, tokens) in [("tool_specs", builtin), ("tool_specs_mcp", mcp)] {
        if tokens > 0 {
            stats.context.insert(key.into(), tokens);
        }
    }
    stats
}

fn breakdown(stats: &mut metrics::Request, history: &[Message]) {
    let mut add = |key: &str, tokens: usize| {
        *stats.context.entry(key.to_owned()).or_default() += tokens;
        if key.starts_with("tool:") || key.starts_with("tool_args:") {
            let part = stats.context_calls.entry(key.to_owned()).or_default();
            part.calls += 1;
            part.max = part.max.max(tokens);
        }
    };
    let mut names: HashMap<&str, &str> = HashMap::new();
    for m in history {
        match m {
            Message::System(c) => add("system", 4 + estimate_tokens(c)),
            Message::User(c) => add("user", 4 + estimate_tokens(c)),
            Message::Tool { call_id, content } => {
                let name = names.get(call_id.as_str()).copied().unwrap_or("?");
                add(&format!("tool:{name}"), 4 + estimate_tokens(content));
            }
            Message::Assistant {
                content,
                reasoning,
                tool_calls,
            } => {
                let reasoning = estimate_tokens(reasoning);
                if reasoning > 1 {
                    add("reasoning", reasoning);
                    add("assistant", 4 + estimate_tokens(content));
                } else {
                    add("assistant", 4 + estimate_tokens(content) + reasoning);
                }
                for c in tool_calls {
                    names.insert(&c.id, &c.name);
                    add(
                        &format!("tool_args:{}", c.name),
                        estimate_tokens(&c.name) + estimate_tokens(&c.arguments),
                    );
                }
            }
        }
    }
}

// Kept to reject placeholders generated by older versions of xarness.
const ELIDED_ARG: &str = "[argument from an earlier turn elided]";

fn last_user(history: &[Message]) -> usize {
    history
        .iter()
        .rposition(|m| matches!(m, Message::User(_)))
        .unwrap_or(0)
}

/// Release session reasoning once the next request no longer fits, keeping the latest
/// assistant's reasoning in the current turn. Return the cleared prefix boundary and token
/// estimate so the session can apply the same change. Messages and tool results stay intact.
fn prune_reasoning(history: &mut [Message]) -> (usize, usize) {
    let turn = last_user(history);
    let before = history
        .iter()
        .rposition(|m| matches!(m, Message::Assistant { .. }))
        .filter(|&i| i > turn)
        .unwrap_or(history.len());
    (before, clear_reasoning(&mut history[..before]))
}

fn clear_reasoning(history: &mut [Message]) -> usize {
    let mut reclaimed = 0;
    for message in history {
        if let Message::Assistant { reasoning, .. } = message
            && !reasoning.is_empty()
        {
            reclaimed += (estimate_tokens(reasoning) - estimate_tokens("")).max(1);
            reasoning.clear();
        }
    }
    reclaimed
}

fn window_source(r: &Run, window: Option<u32>) -> &'static str {
    if r.model.context_window.is_some() {
        "config"
    } else if window.is_some() {
        "provider"
    } else {
        "unknown"
    }
}

/// With a small context window one output may take at most this fraction of it, so a single
/// read does not crowd out the rest of the turn.
const OUTPUT_WINDOW_SHARE: f64 = 0.15;
/// The outputs of one response together may take at most this fraction of the room the window
/// has left, the rest is for later steps of the turn.
const OUTPUT_FREE_SHARE: f64 = 0.5;

/// Per output, in bytes. `free` is the window's room in tokens after this response and the
/// next one's reserve; `scale` converts the char-based estimate to server tokens.
fn output_cap(context_window: Option<u32>, free: u32, scale: f64, calls: usize) -> usize {
    context_window.map_or(MAX_TOOL_OUTPUT, |w| {
        let tokens = (w as f64 * OUTPUT_WINDOW_SHARE)
            .min(free as f64 * OUTPUT_FREE_SHARE / calls.max(1) as f64);
        ((tokens * CHARS_PER_TOKEN as f64 / scale) as usize).clamp(MIN_TOOL_OUTPUT, MAX_TOOL_OUTPUT)
    })
}

/// Keeps the head and a longer tail, both cut at line ends: a file reads from its start, while a
/// command's errors and summary come last. The full output is saved under `root` so the model
/// can read the rest in parts.
fn cap_output(s: String, cap: usize, root: &Path) -> String {
    if s.len() <= cap {
        return s;
    }
    let mut head = cap / 3;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let head = s[..head].rfind('\n').map_or(head, |i| i + 1);
    let mut tail = s.len() - (cap - cap / 3);
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    let tail = s[tail..].find('\n').map_or(tail, |i| tail + i + 1);
    let mut note = format!("…[{} of {} bytes cut here", tail - head, s.len());
    if let Some(p) = tools::spill(root, &s) {
        note += &format!("; {}", tools::spilled_note(&p));
    }
    format!("{}{note}]\n{}", &s[..head], &s[tail..])
}

fn cut_call_markup(text: &mut String) {
    if let Some(i) = CALL_MARKUP.iter().filter_map(|m| text.find(m)).min() {
        text.truncate(text[..i].trim_end().len());
    }
}

/// Numbered `read` output is cut to whole lines from its start, with the offset to continue at: the
/// file is already on disk, and a spilled copy would only be read whole and cut again.
fn cap_read(s: String, cap: usize, root: &Path) -> String {
    if s.len() <= cap {
        return s;
    }
    let line_no = |l: &str| l.split('\t').next()?.trim().parse::<usize>().ok();
    let mut end = cap;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    // A small file can be a single line larger than the minimum output budget.
    // Reads starting mid-line already fit their first fragment (see tools::read).
    if !s[..end].contains('\n')
        && let Some((number, fragment)) = s[..end].split_once('\t')
        && let Ok(n) = number.trim().parse::<usize>()
    {
        return format!(
            "{}\n[output limit reached; line {n} incomplete; next offset={n} column={}]\n",
            &s[..end],
            fragment.chars().count() + 1
        );
    }
    let end = s[..end].rfind('\n').map_or(0, |i| i + 1);
    let shown = &s[..end];
    match (
        shown.lines().next().and_then(line_no),
        shown.lines().last().and_then(line_no),
    ) {
        // All source lines fit, but the continuation footer did not. Keep its column:
        // advancing to the next line here would skip the rest of a partial long line.
        (Some(_), Some(_)) if s[end..].starts_with("[showing lines ") => format!(
            "{shown}{}",
            s[end..].replacen(
                "[showing lines ",
                "[output limit reached; showing lines ",
                1
            )
        ),
        (Some(first), Some(last)) => format!(
            "{shown}[showing lines {first}–{last}, output limit reached; next offset={}]\n",
            last + 1
        ),
        // Outlines, candidates and definitions have headers, not source line numbers.
        _ => cap_symbol(s, cap, root),
    }
}

/// Keep symbol results sequential, including outlines and definitions from multiple files.
/// Continue in the saved result so later definitions and missing-name notices remain available.
fn cap_symbol(s: String, cap: usize, root: &Path) -> String {
    if s.len() <= cap {
        return s;
    }
    let mut end = cap;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let end = s[..end].rfind('\n').map_or(0, |i| i + 1);
    let shown = &s[..end];
    let continuation = match tools::spill(root, &s) {
        Some(path) => {
            let path = root.join(path);
            format!(
                "full output saved to {}; use read with path={} and offset={} to continue",
                path.display(),
                serde_json::json!(path),
                shown.lines().count() + 1
            )
        }
        None => {
            "could not save full output; request fewer definitions or use read on the source".into()
        }
    };
    format!("{shown}[partial read result, output limit reached; {continuation}]\n")
}

const SUBAGENT_NOTE: &str = "You are a subagent: the task comes from another agent, not from the \
user, and you cannot ask it anything. Work on your own, then end with a final message reporting the \
result. It is passed to that agent verbatim and is all it sees of your work, so make it complete \
and concise.";

const SUBAGENT_READ_ONLY_NOTE: &str = "Tools that change files or run commands are unavailable to you. If the task needs such changes, do the read-only part and report exactly \
what would have to be changed or run.";

/// The same for every turn, `/plan` ones included, so the prompt prefix stays cached.
const MAIN_TASK: &str = "Match your work to the kind of request. A question (how, why, where, \
what does X do): answer it; do not change files or run commands that change state. A request to \
analyze, review, plan or propose: explore, report, and stop unless the user also requested changes. \
Your own conclusions are not user approval. A request to \
change something: make the change. A terse command is a request to act on its most \
literal reading (a tool name means that tool). Read the relevant parts before editing a file. \
Change only what the task requires: no unrelated refactoring, renaming, reformatting, \
extra features, comments, tests or new files unless asked. Ask one short question instead \
of guessing only if no literal reading makes sense or a broader change seems necessary. \
Prefer replace for small changes. To add whole lines use \
insert with position before or after and only the new lines in text. To remove lines use delete_lines. Use replace_symbol \
for an entire definition after reading it by symbol. Avoid rewriting files for small changes.";

fn system_prompt(
    access: Access,
    tools: &ToolRegistry,
    instructions: Option<&str>,
    skills: Option<&str>,
    repo_map: Option<&str>,
    sub: Option<&Subagent>,
) -> String {
    let cwd = tools.root().display();
    let task = match (sub, access) {
        (Some(s), Access::ReadOnly) => {
            format!("{}\n\n{SUBAGENT_NOTE}\n{SUBAGENT_READ_ONLY_NOTE}", s.prompt)
                .trim()
                .to_string()
        }
        (Some(s), _) => format!("{}\n\n{SUBAGENT_NOTE}", s.prompt)
            .trim()
            .to_string(),
        (None, _) => MAIN_TASK.into(),
    };
    let mut prompt = format!(
        "You are a coding agent working in `{cwd}`. All paths are relative to it; file tools \
         also accept paths outside it (`~/…` or absolute), e.g. dependency sources, after the \
         user approves.\n{task}\n\
         Do exactly what the user asked — nothing more. If you have ideas, improvements or noticed \
         other problems, mention them briefly at the end and ask whether to act on them; do not act \
         on them yourself.\n\
         Ground every claim about the code in what you have read: this prompt (project \
         instructions, repository map, tool list) counts as read. If it already answers the \
         question, answer from it without tool calls; read or search only for details it does not \
         cover, instead of guessing. Stop calling tools as soon as you can answer. Before building \
         on an assumption, state it in one sentence and verify it with a tool.\n\
         When diff is available, start a general analysis of local changes with diff(mode=\"signatures\") \
         for a file overview and affected declarations. Verify behavior and removals in relevant \
         hunks or source, and parameter names in schemas. For a full review, inspect patches in detail.\n\
         Use read for file lines and outline for file structure when available. \
         For local dependencies use paths like cargo:tokio, go:example.org/mod, py:requests, npm:@scope/pkg or bin:script \
         with read_symbol, outline, grep or list_dir. Append /file for read.\n\
         Prefer read_symbol(symbol=\"name\") for known definitions. Use grep with context for nearby lines.\n\
         For semantic navigation to a symbol's definition, prefer the available LSP tool \
         (goto_definition); use the position of a usage to navigate to an imported symbol. \
         External results give locations only: read the \
         returned dependency source when implementation details are needed, with approval for \
         outside-root paths. For library/API documentation and examples, use a relevant available \
         MCP tool, specifying the project's dependency version and checking whether the returned \
         documentation matches it. Do not assume documentation only covers the latest release. \
         Inspect the resolved dependency rather than scanning installed versions unless comparing \
         releases is necessary. Use text search when semantic navigation is unavailable, fails, \
         or leaves a specific gap. Do not claim a tool is unreliable without an observed failure, \
         or claim capabilities absent from its schema.\n\
         For symbol usages, prefer find_usages when available. For a question asking only where \
         a symbol is used, an untruncated result without an incompleteness warning is sufficient, \
         including zero matches: answer only with files, lines and enclosing callers when available, \
         or report no usages, then stop. Explain behavior only when explicitly requested and \
         verified in source. Resolve ambiguous symbols with a qualified name or position. \
         Use grep when semantic search is unavailable, \
         fails, or leaves a specific coverage gap. For these questions, read source only for \
         requested details missing from the result.\n\
         When the user says you are wrong, do not apologize or agree yet: re-check with tools, then \
         state what the code shows. If you were wrong, correct your answer; otherwise cite the \
         evidence.\n\
         Once the build or tests pass after your change, do not re-check what they already \
         confirmed: end the turn with a short report.\n\
         Reply in the language the user writes in.\n\
         Be concise. Copy source excerpts verbatim; put explanations outside the code block. \
         If summarizing or simplifying code, use prose instead of presenting it as a source excerpt."
    );
    if let Some(text) = instructions {
        prompt.push_str("\n\n# Project instructions (AGENTS.md)\n\n");
        prompt.push_str(text.trim());
    }
    if let Some(list) = skills {
        prompt.push_str(
            "\n\n# Skills\n\nInstructions for specific tasks. When a task matches a skill's \
             description, call `skill` with its name before starting and follow what it returns. \
             Skills may name other agents' tools (Bash, Read, Edit, …): use your equivalent tool.\n\n",
        );
        prompt.push_str(list);
    }
    if let Some(map) = repo_map {
        prompt.push_str(
            "\n\n# Repository map\n\nPartial list of declarations; files include line counts. \
             When definition source is needed, request the definition named in the task directly \
             with read_symbol(symbol=\"name\"), even if absent here. For other definitions, use the listed names. \
             Use grep for string literals or to locate unknown definitions. The map may be stale: \
             if read_symbol does not find a name, fall back to grep.\n\n",
        );
        prompt.push_str(map);
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::message::ToolCall;

    #[test]
    fn breakdown_groups_history_arguments_by_tool() {
        let history = [Message::Assistant {
            content: String::new(),
            reasoning: String::new(),
            tool_calls: ["read", "run", "read"]
                .into_iter()
                .enumerate()
                .map(|(i, name)| ToolCall {
                    id: i.to_string(),
                    name: name.into(),
                    arguments: "{}".into(),
                })
                .collect(),
        }];
        let mut stats = metrics::Request::default();
        breakdown(&mut stats, &history);
        assert_eq!(stats.context_calls["tool_args:read"].calls, 2);
        assert_eq!(
            stats.context_calls["tool_args:read"].max,
            estimate_tokens("read") + estimate_tokens("{}")
        );
        let parts = stats.context;
        assert_eq!(
            parts["tool_args:read"],
            2 * (estimate_tokens("read") + estimate_tokens("{}"))
        );
        assert_eq!(
            parts["tool_args:run"],
            estimate_tokens("run") + estimate_tokens("{}")
        );
        assert_eq!(parts.values().sum::<usize>(), message_tokens(&history[0]));
    }

    #[test]
    fn spec_split_separates_builtin_tools_from_the_mcp_aggregate() {
        use crate::domain::ports::ToolSpec;
        let spec = |name: &str| ToolSpec {
            name: name.into(),
            description: "d".into(),
            parameters: serde_json::json!({}),
        };
        let per_spec = estimate_tokens("d") + estimate_tokens("{}");
        let (internal, mcp) = spec_split(&[spec("read"), spec("mcp"), spec("grep")]);
        assert_eq!(internal, 2 * (estimate_tokens("read") + per_spec));
        assert_eq!(mcp, estimate_tokens("mcp") + per_spec);
        let (internal, mcp) = spec_split(&[spec("read")]);
        assert_eq!(internal, estimate_tokens("read") + per_spec);
        assert_eq!(mcp, 0);
    }

    #[derive(Default)]
    struct RecordingProvider {
        requests: Mutex<Vec<ChatRequest>>,
        tool_first: bool,
        overflow: bool,
        reject_first: bool,
        fail_after: Option<usize>,
    }

    impl LlmProvider for RecordingProvider {
        fn stream(
            &self,
            req: ChatRequest,
        ) -> futures::stream::BoxStream<'static, anyhow::Result<LlmEvent>> {
            let mut requests = self.requests.lock().unwrap();
            let first = requests.is_empty();
            let fail = self.fail_after.is_some_and(|n| requests.len() >= n);
            requests.push(req);
            if fail {
                return futures::stream::iter([
                    Ok(LlmEvent::TextDelta("partial summary".into())),
                    Err(anyhow!("offline")),
                ])
                .boxed();
            }
            if first && self.reject_first {
                return futures::stream::iter([Err(anyhow!(ContextOverflow {
                    prompt_tokens: 182666,
                    context_window: 200000
                }))])
                .boxed();
            }
            if self.overflow {
                return futures::stream::iter([Err(anyhow!(ContextOverflow {
                    prompt_tokens: 60_000,
                    context_window: 40_000
                }))])
                .boxed();
            }
            futures::stream::iter([
                Ok(LlmEvent::ReasoningDelta(if self.tool_first && first {
                    "x".repeat(150_000)
                } else {
                    String::new()
                })),
                Ok(LlmEvent::TextDelta("summary".into())),
                Ok(LlmEvent::Done {
                    tool_calls: if self.tool_first && first {
                        vec![ToolCall {
                            id: "call".into(),
                            name: "missing_test_tool".into(),
                            arguments: "{}".into(),
                        }]
                    } else {
                        Vec::new()
                    },
                    prompt_tokens: None,
                    completion_tokens: None,
                    reasoning_tokens: None,
                    cached_tokens: None,
                    truncated: false,
                }),
            ])
            .boxed()
        }
    }

    fn test_run(provider: Arc<RecordingProvider>, window: u32) -> Run {
        Run {
            executions: ExecutionScope::default(),
            provider,
            model: serde_json::from_value(
                serde_json::json!({ "id": "test", "context_window": window, "max_tokens": 256 }),
            )
            .unwrap(),
            access: Access::Full,
            history: vec![Message::User("raise TMDB priority".into())],
            token_scale: 1.0,
            tools: Arc::new(ToolRegistry::new(
                std::env::temp_dir(),
                Arc::new(crate::skills::Skills::default()),
            )),
            instructions: None,
            skills: None,
            repo_map: None,
            extra: None,
            agents: Arc::new(Subagents::default()),
            sub: None,
            background: None,
        }
    }

    #[test]
    fn default_edit_tools_match_the_prompt() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let tools = ToolRegistry::new(root.0.clone(), Arc::new(crate::skills::Skills::default()));
        for access in [Access::Full, Access::Plan] {
            let prompt = system_prompt(access, &tools, None, None, None, None);
            let specs = tools.specs(access, None);
            for name in ["replace", "insert", "delete_lines", "replace_symbol"] {
                assert!(prompt.contains(name));
                assert!(specs.iter().any(|s| s.name == name));
            }
            assert!(!specs.iter().any(|s| s.name == "edit_file"));
        }
    }

    #[tokio::test]
    async fn mcp_help_never_asks_and_calls_approve_the_selected_tool_with_plan_policy() {
        use crate::domain::ports::{Tool, ToolSpec};

        struct Remote(bool);
        impl Tool for Remote {
            fn mcp_address(&self) -> Option<(&str, &str)> {
                Some(("docs", if self.0 { "write" } else { "read" }))
            }
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: if self.0 { "docs__write" } else { "docs__read" }.into(),
                    description: "Documentation tool.".into(),
                    parameters: serde_json::json!({"type":"object"}),
                }
            }
            fn mutating(&self) -> bool {
                self.0
            }
            fn needs_approval(&self, _: &Value) -> bool {
                true
            }
            fn run(&self, args: Value, _: &Path) -> BoxFuture<'static, anyhow::Result<String>> {
                futures::future::ready(Ok(args.to_string())).boxed()
            }
        }

        let mut run = test_run(Arc::new(RecordingProvider::default()), 40_000);
        run.tools
            .add_mcp(vec![Arc::new(Remote(false)), Arc::new(Remote(true))]);
        let approvals = Arc::new(Mutex::new(Vec::new()));
        let recorded = approvals.clone();
        let sink: Sink = Arc::new(move |event| {
            if let AgentEvent::Approve {
                name,
                arguments,
                reply,
                ..
            } = event
            {
                recorded.lock().unwrap().push((name.clone(), arguments));
                let answer = if name == "docs__write" {
                    Answer::No(Some("plan only".into()))
                } else {
                    Answer::Yes
                };
                let _ = reply.send(answer);
            }
        });
        let call = |args: Value| ToolCall {
            id: "mcp-call".into(),
            name: "mcp".into(),
            arguments: args.to_string(),
        };
        let help = call(serde_json::json!({"action":"help","server":"docs","tool":"read"}));
        for access in [Access::Full, Access::Plan, Access::ReadOnly] {
            run.access = access;
            let out = call_tool(&run, &help, &sink, MAX_TOOL_OUTPUT)
                .await
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["tool"], "read");
        }
        assert!(approvals.lock().unwrap().is_empty());
        let read = call(
            serde_json::json!({"action":"call","server":"docs","tool":"read","arguments":{"query":"topic"}}),
        );
        assert_eq!(
            call_tool(&run, &read, &sink, MAX_TOOL_OUTPUT)
                .await
                .unwrap(),
            r#"{"query":"topic"}"#
        );
        assert_eq!(
            *approvals.lock().unwrap(),
            vec![("docs__read".into(), r#"{"query":"topic"}"#.into())]
        );
        run.access = Access::Plan;
        let write = call(
            serde_json::json!({"action":"call","server":"docs","tool":"write","arguments":{"query":"changed"}}),
        );
        let error = call_tool(&run, &write, &sink, MAX_TOOL_OUTPUT)
            .await
            .unwrap_err();
        assert!(error.is::<PlanDeclined>());
        assert_eq!(approvals.lock().unwrap().last().unwrap().0, "docs__write");
        let outputs = [(String::new(), false), (String::new(), false)];
        assert!(repeat_error(&run, std::slice::from_ref(&help), &outputs[..1], &help).is_some());
        assert!(repeat_error(&run, &[help.clone(), write], &outputs, &help).is_none());
    }

    #[tokio::test]
    async fn unread_edit_returns_a_snapshot_for_a_checked_retry() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let original = "private\nвторая\nthird\nlast\n";
        let file = root.file("a.txt", original);
        let mut run = test_run(Arc::new(RecordingProvider::default()), 40_000);
        run.tools = Arc::new(ToolRegistry::new(
            root.0.clone(),
            Arc::new(crate::skills::Skills::default()),
        ));
        let edit = ToolCall {
            id: "e".into(),
            name: "delete_lines".into(),
            arguments: r#"{"path":"a.txt","start_line":2,"end_line":3}"#.into(),
        };
        let sink: Sink = Arc::new(|_| {});
        let (results, _) =
            run_calls(&run, std::slice::from_ref(&edit), MIN_TOOL_OUTPUT, &sink).await;
        let (content, failed) = results.into_iter().next().unwrap();
        assert!(failed);
        assert!(
            content.ends_with("    2\tвторая\n    3\tthird\n"),
            "{content}"
        );
        assert!(!content.contains("private") && !content.contains("last"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        run.history.extend([
            Message::Assistant {
                content: String::new(),
                reasoning: String::new(),
                tool_calls: vec![edit.clone()],
            },
            Message::Tool {
                call_id: edit.id.clone(),
                content,
            },
        ]);
        let preview: Value =
            serde_json::from_str(&tools::display_arguments(&root.0, &run.history, &edit)).unwrap();
        assert_eq!(preview["old_string"], "вторая\nthird\n");
        std::fs::write(&file, "private\nexternal\nthird\nlast\n").unwrap();
        let err = call_tool(&run, &edit, &sink, MIN_TOOL_OUTPUT)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("changed since read"));
        std::fs::write(&file, original).unwrap();
        call_tool(&run, &edit, &sink, MIN_TOOL_OUTPUT)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "private\nlast\n");
    }

    #[tokio::test]
    async fn bottom_up_edits_keep_call_results_and_approvals_independent() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let mut run = test_run(Arc::new(RecordingProvider::default()), 40_000);
        run.tools = Arc::new(ToolRegistry::new(
            root.0.clone(),
            Arc::new(crate::skills::Skills::default()),
        ));
        run.access = Access::Plan;
        run.history.extend([
            Message::Assistant {
                content: String::new(),
                reasoning: String::new(),
                tool_calls: vec![ToolCall {
                    id: "r".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                }],
            },
            Message::Tool {
                call_id: "r".into(),
                content: "    1\tone\n    2\ttwo\n    3\tthree\n".into(),
            },
        ]);
        let edit = |n: usize, new: &str| ToolCall {
            id: n.to_string(),
            name: "insert".into(),
            arguments: serde_json::json!({"path":"a.txt","line":n,"position":"after","text":new})
                .to_string(),
        };
        let calls = [edit(1, "extra"), edit(3, "THREE")];
        for decline_lower in [false, true] {
            let file = root.file("a.txt", "one\ntwo\nthree\n");
            let approvals = Arc::new(Mutex::new(Vec::new()));
            let seen = approvals.clone();
            let sink: Sink = Arc::new(move |event| {
                if let AgentEvent::Approve {
                    arguments, reply, ..
                } = event
                {
                    let args: Value = serde_json::from_str(&arguments).unwrap();
                    let n = args["line"].as_u64().unwrap();
                    seen.lock().unwrap().push(n);
                    let answer = if decline_lower && n == 3 {
                        Answer::No(None)
                    } else {
                        Answer::Yes
                    };
                    assert!(reply.send(answer).is_ok());
                }
            });
            let (results, declined) = run_calls(&run, &calls, MAX_TOOL_OUTPUT, &sink).await;
            assert_eq!(*approvals.lock().unwrap(), [3, 1]);
            assert_eq!(declined, usize::from(decline_lower));
            assert!(!results[0].1);
            assert!(results[0].0.starts_with("edited a.txt:2-2 (+1 line)\n"));
            assert_eq!(results[1].1, decline_lower);
            if !decline_lower {
                assert!(results[1].0.starts_with("edited a.txt:4-4 (+1 line)\n"));
            }
            let last = if decline_lower {
                "three"
            } else {
                "three\nTHREE"
            };
            assert_eq!(
                std::fs::read_to_string(file).unwrap(),
                format!("one\nextra\ntwo\n{last}\n")
            );
        }
    }

    #[tokio::test]
    async fn plan_range_approval_shows_diff_and_rechecks_after_approval() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let file = root.file("a.txt", "one\ntwo\n");
        let mut run = test_run(Arc::new(RecordingProvider::default()), 40_000);
        run.tools = Arc::new(ToolRegistry::new(
            root.0.clone(),
            Arc::new(crate::skills::Skills::default()),
        ));
        let read = ToolCall {
            id: "r".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.txt"}"#.into(),
        };
        run.history.push(Message::Assistant {
            content: String::new(),
            reasoning: String::new(),
            tool_calls: vec![read],
        });
        run.history.push(Message::Tool {
            call_id: "r".into(),
            content: "    1\tone\n    2\ttwo\n".into(),
        });
        let edit = ToolCall {
            id: "e".into(),
            name: "insert".into(),
            arguments: r#"{"path":"a.txt","line":2,"position":"after","text":"changed"}"#.into(),
        };
        let target = file.clone();
        let sink: Sink = Arc::new(move |event| {
            if let AgentEvent::Approve {
                arguments, reply, ..
            } = event
            {
                let preview: Value = serde_json::from_str(&arguments).unwrap();
                assert_eq!(preview["old_string"], "two\n");
                assert_eq!(preview["new_string"], "two\nchanged");
                std::fs::write(&target, "one\nexternal\n").unwrap();
                let _ = reply.send(Answer::Yes);
            }
        });
        run.access = Access::Plan;
        let err = call_tool(&run, &edit, &sink, MAX_TOOL_OUTPUT)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("changed since read"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\nexternal\n");
        assert!(!edit.arguments.contains("old_string"));
        root.file("a.txt", "one\ntwo\n");
        assert!(
            run.tools
                .run_with_history(
                    Access::ReadOnly,
                    None,
                    &edit.name,
                    &edit.arguments,
                    &run.history,
                    MAX_TOOL_OUTPUT
                )
                .await
                .is_err()
        );
        assert!(
            run.tools
                .run_with_history(
                    Access::Full,
                    Some(&["read".into()]),
                    &edit.name,
                    &edit.arguments,
                    &run.history,
                    MAX_TOOL_OUTPUT
                )
                .await
                .is_err()
        );
        run.access = Access::Full;
        call_tool(&run, &edit, &sink, MAX_TOOL_OUTPUT)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "one\ntwo\nchanged\n"
        );
    }

    #[tokio::test]
    async fn repeated_outline_suggests_real_symbol_and_direct_read_across_batches() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file(
            "sidebar.rs",
            &format!(
                "impl Sidebar {{\n fn update_mcp() {{}}\n}}\n{}",
                "// padding\n".repeat(410)
            ),
        );
        let mut run = test_run(Arc::new(RecordingProvider::default()), 40_000);
        run.tools = Arc::new(ToolRegistry::new(
            root.0.clone(),
            Arc::new(crate::skills::Skills::default()),
        ));
        let sink: Sink = Arc::new(|_| {});
        let read = |id: &str, args: Value| ToolCall {
            name: "read".into(),
            id: id.into(),
            arguments: args.to_string(),
        };
        let range = read(
            "lines",
            serde_json::json!({"path":"sidebar.rs","offset":1,"limit":2}),
        );
        let outline = read("map", serde_json::json!({"path":"sidebar.rs"}));
        let calls = vec![range.clone(), outline.clone()];
        let (results, _) = run_calls(&run, &calls, MAX_TOOL_OUTPUT, &sink).await;
        assert!(results[1].0.starts_with("[outline of "));
        run.history.push(Message::Assistant {
            content: String::new(),
            reasoning: String::new(),
            tool_calls: calls.clone(),
        });
        for (c, (content, error)) in calls.iter().zip(results) {
            assert!(!error);
            run.history.push(Message::Tool {
                call_id: c.id.clone(),
                content,
            });
        }
        let (repeats, _) = run_calls(
            &run,
            &[outline.clone(), outline.clone(), range],
            MAX_TOOL_OUTPUT,
            &sink,
        )
        .await;
        assert_eq!(repeats[0], repeats[1]);
        assert!(
            repeats[0].1
                && repeats[0]
                    .0
                    .contains(r#"read_symbol(path="sidebar.rs", symbol="Sidebar::update_mcp")"#)
        );
        assert!(
            repeats[0]
                .0
                .contains(r#"read(path="sidebar.rs", offset=1)"#)
        );
        assert!(repeats[2].0.contains("this exact call"));
        run.history.push(Message::User("next".into()));
        assert!(repeat_error(&run, &[], &[], &outline).is_none());
    }

    #[tokio::test]
    async fn context_full_pauses_without_losing_the_task_or_committed_tool_pair() {
        let provider = Arc::new(RecordingProvider {
            tool_first: true,
            ..Default::default()
        });
        let mut run = test_run(provider.clone(), 40_000);
        run.history.push(Message::User("do it".into()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let sink: Sink = Arc::new(move |e| captured.lock().unwrap().push(e));
        let error = drive(&mut run, &sink).await.err().unwrap().to_string();
        assert!(error.contains("/compact"));
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
        assert_eq!(run.history.len(), 4);
        assert!(matches!(&run.history[0], Message::User(s) if s == "raise TMDB priority"));
        assert!(matches!(&run.history[3], Message::Tool { call_id, .. } if call_id == "call"));
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ContextFull { .. }))
        );
        let pair = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::Commit { messages } => Some(messages),
                _ => None,
            })
            .unwrap();
        assert_eq!(pair.len(), 2);
        assert!(
            matches!(&pair[0], Message::Assistant { reasoning, .. } if reasoning.len() == 150_000)
        );
    }

    #[tokio::test]
    async fn complete_history_is_sent_and_server_overflow_does_not_retry_with_less_history() {
        let provider = Arc::new(RecordingProvider {
            overflow: true,
            ..Default::default()
        });
        let mut run = test_run(provider.clone(), 128_000);
        run.history.extend([
            Message::Tool {
                call_id: "old".into(),
                content: "important result".repeat(500),
            },
            Message::User("do it".into()),
        ]);
        let original = serde_json::to_value(&run.history).unwrap();
        let sink: Sink = Arc::new(|_| {});
        assert!(drive(&mut run, &sink).await.is_err());
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            serde_json::to_value(&requests[0].messages[1..]).unwrap(),
            original
        );
        assert_eq!(serde_json::to_value(&run.history).unwrap(), original);
    }

    #[tokio::test]
    async fn context_pressure_releases_earlier_reasoning_without_losing_messages() {
        for (tool_result_fills_window, completed_turn) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let provider = Arc::new(RecordingProvider::default());
            let mut run = test_run(provider.clone(), 40_000);
            run.history.extend([
                Message::Assistant {
                    content: "load the instructions".into(),
                    reasoning: "x".repeat(150_000),
                    tool_calls: vec![ToolCall {
                        id: "skill".into(),
                        name: SKILL_TOOL.into(),
                        arguments: r#"{"name":"review"}"#.into(),
                    }],
                },
                Message::Tool {
                    call_id: "skill".into(),
                    content: "follow these skill instructions".repeat(100),
                },
                Message::Assistant {
                    content: "inspect the implementation".into(),
                    reasoning: "keep this plan".into(),
                    tool_calls: vec![ToolCall {
                        id: "read".into(),
                        name: "read_file".into(),
                        arguments: r#"{"path":"src/agent.rs"}"#.into(),
                    }],
                },
                Message::Tool {
                    call_id: "read".into(),
                    content: "important file contents".repeat(if tool_result_fills_window {
                        7_000
                    } else {
                        100
                    }),
                },
            ]);
            if completed_turn {
                run.history.insert(3, Message::User("next task".into()));
            }
            let latest = if completed_turn { 4 } else { 3 };
            let original = serde_json::to_value(&run.history).unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = events.clone();
            let sink: Sink = Arc::new(move |e| captured.lock().unwrap().push(e));
            let outcome = drive(&mut run, &sink).await;
            let requests = provider.requests.lock().unwrap();
            let events = events.lock().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(
                        e,
                        AgentEvent::ReasoningPruned {
                            estimated_tokens: 50_000,
                            ..
                        }
                    ))
                    .count(),
                1
            );
            assert!(
                matches!(&run.history[1], Message::Assistant { reasoning, .. } if reasoning.is_empty())
            );
            assert!(
                matches!(&run.history[latest], Message::Assistant { reasoning, .. } if reasoning == "keep this plan")
            );
            if tool_result_fills_window {
                // Reasoning cleanup cannot discard a file or loaded skill to avoid a pause.
                assert!(outcome.err().unwrap().to_string().contains("/compact"));
                assert!(requests.is_empty());
                assert_eq!(serde_json::to_value(&run.history).unwrap(), original);
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e, AgentEvent::ContextFull { .. }))
                );
            } else {
                assert_eq!(outcome.unwrap().text, "summary");
                assert_eq!(requests.len(), 1);
                let sent = &requests[0].messages[1..];
                assert_eq!(serde_json::to_value(sent).unwrap(), original);
                assert!(
                    matches!(&sent[1], Message::Assistant { reasoning, .. } if reasoning.is_empty())
                );
                assert!(
                    matches!(&sent[latest], Message::Assistant { reasoning, .. } if reasoning == "keep this plan")
                );
                assert!(
                    !events
                        .iter()
                        .any(|e| matches!(e, AgentEvent::ContextFull { .. }))
                );
            }
        }
    }

    #[tokio::test]
    async fn completed_turn_reasoning_is_released_before_first_request() {
        let provider = Arc::new(RecordingProvider::default());
        let mut run = test_run(provider.clone(), 40_000);
        run.history.extend([
            Message::Assistant {
                content: "previous answer".into(),
                reasoning: "x".repeat(150_000),
                tool_calls: Vec::new(),
            },
            Message::User("next task".into()),
        ]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let sink: Sink = Arc::new(move |e| captured.lock().unwrap().push(e));
        assert_eq!(drive(&mut run, &sink).await.unwrap().text, "summary");
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            matches!(&requests[0].messages[2], Message::Assistant { content, reasoning, .. }
            if content == "previous answer" && reasoning.is_empty())
        );
        assert!(events.lock().unwrap().iter().any(|e| matches!(
            e,
            AgentEvent::ReasoningPruned {
                before: 3,
                estimated_tokens: 50_000
            }
        )));
    }

    #[tokio::test]
    async fn unknown_window_reclaims_reasoning_on_server_overflow() {
        let provider = Arc::new(RecordingProvider {
            reject_first: true,
            ..Default::default()
        });
        let mut run = test_run(provider.clone(), 200000);
        run.model.context_window = None;
        run.model.max_tokens = Some(18192);
        run.history.push(Message::Assistant {
            content: "prior answer".into(),
            reasoning: "x".repeat(450000),
            tool_calls: vec![],
        });
        run.history.push(Message::User("review".into()));
        let sink: Sink = Arc::new(|_| {});
        drive(&mut run, &sink).await.unwrap();
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            matches!(&requests[1].messages[2],Message::Assistant {reasoning,content,..} if reasoning.is_empty() && content == "prior answer")
        );
    }

    #[tokio::test]
    async fn compaction_reclaims_only_ephemeral_reasoning_and_keeps_live_history() {
        for window in [Some(40000), None] {
            let provider = Arc::new(RecordingProvider {
                reject_first: window.is_none(),
                ..Default::default()
            });
            let mut run = test_run(provider.clone(), 40000);
            run.model.context_window = window;
            run.history.push(Message::Assistant {
                content: "inspect".into(),
                reasoning: "x".repeat(150000),
                tool_calls: vec![ToolCall {
                    id: "r".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
            });
            run.history.push(Message::Tool {
                call_id: "r".into(),
                content: "full result".into(),
            });
            let sink: Sink = Arc::new(|_| {});
            assert_eq!(
                summarize_history(&run, None, window, &sink).await.unwrap(),
                "summary"
            );
            let requests = provider.requests.lock().unwrap();
            assert_eq!(requests.len(), if window.is_none() { 2 } else { 1 });
            let sent = &requests.last().unwrap().messages;
            assert!(matches!(&sent[2],Message::Assistant {reasoning,..} if reasoning.is_empty()));
            assert!(
                matches!(&run.history[1],Message::Assistant {reasoning,..} if reasoning.len()==150000)
            );
            assert_eq!(
                serde_json::to_value(&sent[1..sent.len() - 1]).unwrap(),
                serde_json::to_value(&run.history).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn compaction_sends_native_history_with_a_summary_request() {
        let provider = Arc::new(RecordingProvider::default());
        let mut run = test_run(provider.clone(), 40_000);
        run.instructions = Some("project instructions".into());
        run.repo_map = Some("src/main.rs".into());
        let code = "fn main() {\n    println!(\"🦀\");\n}\n";
        run.history.extend([
            Message::Assistant {
                content: "writing file".into(),
                reasoning: "preserve native history".into(),
                tool_calls: vec![ToolCall {
                    id: "write-1".into(),
                    name: "write_file".into(),
                    arguments: serde_json::json!({"path": "main.rs", "content": code}).to_string(),
                }],
            },
            Message::Tool {
                call_id: "write-1".into(),
                content: "written".into(),
            },
            Message::Assistant {
                content: "готово".into(),
                reasoning: String::new(),
                tool_calls: Vec::new(),
            },
        ]);
        run.skills = Some("skill list".into());
        let (tx, rx) = std::sync::mpsc::channel();
        let sink: Sink = Arc::new(move |event| {
            if let AgentEvent::Metrics(stats) = event {
                tx.send(stats).unwrap();
            }
        });
        assert_eq!(
            summarize_history(&run, Some("remaining work"), Some(40_000), &sink)
                .await
                .unwrap(),
            "summary"
        );
        let stats = rx.try_recv().unwrap();
        assert!(stats.compact);
        assert_eq!(
            stats.context["agents_md"],
            estimate_tokens("project instructions")
        );
        assert_eq!(stats.context["skills"], estimate_tokens("skill list"));
        assert_eq!(stats.context["repomap"], estimate_tokens("src/main.rs"));
        assert_eq!(stats.context.values().sum::<usize>(), stats.estimated);
        assert_eq!(stats.context_calls["tool:write_file"].calls, 1);
        assert_eq!(
            stats.context_calls["tool:write_file"].max,
            4 + estimate_tokens("written")
        );
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.messages.len(), run.history.len() + 2);
        assert!(
            matches!(&request.messages[0], Message::System(s) if s == &system_prompt(
                run.access, &run.tools, run.instructions.as_deref(), run.skills.as_deref(), run.repo_map.as_deref(), None
            ))
        );
        // Debug includes reasoning, unlike the persisted JSON representation.
        assert_eq!(
            format!("{:?}", &request.messages[1..request.messages.len() - 1]),
            format!("{:?}", run.history)
        );
        assert!(matches!(request.messages.last().unwrap(), Message::User(s)
            if s.starts_with(COMPACT_REQUEST) && s.contains(COMPACT_PROMPT) && s.contains("Focus on: remaining work")));
        assert!(!request.tools.is_empty());
        assert_eq!(request.model, run.model.id);
        assert_eq!(request.max_tokens, run.model.max_tokens);
    }

    #[tokio::test]
    async fn compaction_rejects_tool_calls_instead_of_committing_them() {
        let provider = Arc::new(RecordingProvider {
            tool_first: true,
            ..Default::default()
        });
        let run = test_run(provider, 40_000);
        let sink: Sink = Arc::new(|_| {});
        assert!(
            summarize_history(&run, None, Some(40_000), &sink)
                .await
                .unwrap_err()
                .to_string()
                .contains("requested tool calls")
        );
    }

    #[tokio::test]
    async fn active_skill_instructions_are_not_limited_like_command_output() {
        let run = test_run(Arc::new(RecordingProvider::default()), 40_000);
        let instructions = "essential skill instructions\n".repeat(1000);
        let sink: Sink = Arc::new(|event| {
            assert!(!matches!(event, AgentEvent::Diagnostic(_)));
        });
        let (output, error) = finish(&run, SKILL_TOOL, Ok(instructions.clone()), 600, &sink);
        assert!(!error);
        assert_eq!(output, instructions);
    }

    #[tokio::test]
    async fn failed_compaction_never_commits_a_partial_summary() {
        let provider = Arc::new(RecordingProvider {
            fail_after: Some(0),
            ..Default::default()
        });
        let mut run = test_run(provider.clone(), 1024);
        run.history = vec![Message::User("long conversation".repeat(2000))];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        compact(run, None, tx, 7).await;
        let mut finished = false;
        let mut error = false;
        while let Some((id, event)) = rx.recv().await {
            assert_eq!(id, 7);
            match event {
                AgentEvent::Compacted(_) => panic!("partial summary must not replace history"),
                AgentEvent::TextDelta(_) => panic!("partial summary must not be published"),
                AgentEvent::Error(e) => {
                    assert!(e.contains("history kept"));
                    error = true;
                }
                AgentEvent::Finished => finished = true,
                _ => {}
            }
        }
        assert!(finished && error);
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reasoning_preserves_request_prefix_across_runs_but_is_not_serialized() {
        use futures::stream::{self, BoxStream};

        #[derive(Default)]
        struct Provider(Mutex<Vec<ChatRequest>>);

        impl LlmProvider for Provider {
            fn stream(&self, req: ChatRequest) -> BoxStream<'static, anyhow::Result<LlmEvent>> {
                let mut requests = self.0.lock().unwrap();
                let step = requests.len();
                requests.push(req);
                stream::iter([
                    Ok(LlmEvent::ReasoningDelta(format!("thinking {step}"))),
                    Ok(LlmEvent::TextDelta(format!("step {step}"))),
                    Ok(LlmEvent::Done {
                        // Unknown calls produce deterministic tool errors without filesystem IO.
                        tool_calls: if step < 2 {
                            vec![ToolCall {
                                id: format!("call{step}"),
                                name: "missing_test_tool".into(),
                                arguments: "{}".into(),
                            }]
                        } else {
                            Vec::new()
                        },
                        prompt_tokens: None,
                        completion_tokens: None,
                        reasoning_tokens: None,
                        cached_tokens: None,
                        truncated: false,
                    }),
                ])
                .boxed()
            }
        }

        let provider = Arc::new(Provider::default());
        let mut run = Run {
            executions: ExecutionScope::default(),
            provider: provider.clone(),
            model: serde_json::from_value(serde_json::json!({
                "id": "test", "context_window": 128_000
            }))
            .unwrap(),
            access: Access::Full,
            history: vec![Message::User("q".into())],
            token_scale: 1.0,
            tools: Arc::new(ToolRegistry::new(
                std::env::temp_dir(),
                Arc::new(crate::skills::Skills::default()),
            )),
            instructions: None,
            skills: None,
            repo_map: None,
            extra: None,
            agents: Arc::new(Subagents::default()),
            sub: None,
            background: None,
        };
        let committed = Arc::new(Mutex::new(Vec::new()));
        let history = committed.clone();
        let sink: Sink = Arc::new(move |ev| {
            if let AgentEvent::Commit { messages, .. } = ev {
                history.lock().unwrap().extend(messages);
            }
        });
        assert_eq!(drive(&mut run, &sink).await.unwrap().text, "step 2");

        // Recreate the next run from committed session messages, as the TUI does.
        run.history = vec![Message::User("q".into())];
        run.history
            .extend(committed.lock().unwrap().iter().cloned());
        run.history.push(Message::User("next task".into()));
        assert_eq!(drive(&mut run, &sink).await.unwrap().text, "step 3");

        let requests = provider.0.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for (step, req) in requests.iter().enumerate() {
            let reasoning: Vec<_> = req
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Assistant { reasoning, .. } => Some(reasoning.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(reasoning.len(), step);
            for (i, reasoning) in reasoning.iter().enumerate() {
                assert_eq!(*reasoning, format!("thinking {i}"));
            }
            if step > 0 {
                let previous = &requests[step - 1].messages;
                assert_eq!(
                    serde_json::to_value(&req.messages[..previous.len()]).unwrap(),
                    serde_json::to_value(previous).unwrap()
                );
            }
        }
        let committed = committed.lock().unwrap();
        assert_eq!(committed.len(), 6);
        let reasoning: Vec<_> = committed
            .iter()
            .filter_map(|m| match m {
                Message::Assistant { reasoning, .. } => Some(reasoning.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning,
            ["thinking 0", "thinking 1", "thinking 2", "thinking 3"]
        );
        // Session serialization must omit reasoning while retaining messages and results.
        let saved = serde_json::to_string(&run.history).unwrap();
        assert!(!saved.contains("thinking"));
        assert!(!saved.contains("reasoning"));
    }

    #[test]
    fn consecutive_agent_calls_are_grouped() {
        let calls: Vec<ToolCall> = [
            "agent",
            "agent",
            "read_file",
            "agent",
            "edit_file",
            "edit_file",
        ]
        .iter()
        .map(|n| ToolCall {
            id: String::new(),
            name: n.to_string(),
            arguments: "{}".into(),
        })
        .collect();
        assert_eq!(call_groups(&calls, true), [0..2, 2..3, 3..4, 4..5, 5..6]);
        assert_eq!(call_groups(&calls, false).len(), calls.len());
    }

    #[tokio::test]
    async fn long_arguments_preserved_after_turn() {
        let args = serde_json::json!({ "path": "src/a.rs", "old_string": "x".repeat(300) });
        let provider = Arc::new(RecordingProvider::default());
        let mut run = test_run(provider.clone(), 128_000);
        run.history = vec![
            Message::User("q".into()),
            Message::Assistant {
                content: String::new(),
                reasoning: "edit reasoning".into(),
                tool_calls: vec![ToolCall {
                    id: "e".into(),
                    name: "edit_file".into(),
                    arguments: args.to_string(),
                }],
            },
            Message::Tool {
                call_id: "e".into(),
                content: "edited".into(),
            },
            Message::User("next".into()),
        ];
        let sink: Sink = Arc::new(|_| {});
        drive(&mut run, &sink).await.unwrap();
        let requests = provider.requests.lock().unwrap();
        match &requests[0].messages[2] {
            Message::Assistant {
                tool_calls,
                reasoning,
                ..
            } => {
                assert_eq!(
                    serde_json::from_str::<Value>(&tool_calls[0].arguments).unwrap(),
                    args
                );
                assert_eq!(reasoning, "edit reasoning");
            }
            _ => panic!("expected preserved tool call"),
        }
    }

    #[test]
    fn output_cap_scales_with_window() {
        let roomy = u32::MAX;
        assert_eq!(output_cap(None, 0, 1.0, 1), MAX_TOOL_OUTPUT);
        assert_eq!(output_cap(Some(8192), roomy, 1.0, 1), MIN_TOOL_OUTPUT);
        assert_eq!(output_cap(Some(32768), roomy, 1.0, 1), 14_745);
        assert_eq!(output_cap(Some(131072), roomy, 1.0, 1), MAX_TOOL_OUTPUT);
    }

    #[test]
    fn output_cap_shares_free_room() {
        // 8000 free tokens, half of it over 4 calls: 1000 tokens, 3000 bytes, floored.
        assert_eq!(output_cap(Some(131072), 8000, 1.0, 4), MIN_TOOL_OUTPUT);
        // Over 1 call: 4000 tokens; a model counting 2x our estimate gets half the bytes.
        assert_eq!(output_cap(Some(131072), 8000, 1.0, 1), 12_000);
        assert_eq!(output_cap(Some(131072), 8000, 2.0, 1), 6_000);
    }

    #[test]
    fn cap_output_keeps_head_and_tail_lines() {
        let root = std::env::temp_dir().join(format!("xarness-cap-{}", std::process::id()));
        let text: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        let out = cap_output(text, 600, &root);
        let _ = std::fs::remove_dir_all(&root);
        assert!(out.starts_with("line 0\n"));
        assert!(out.ends_with("line 999\n"));
        assert!(out.contains("bytes cut here; full output saved to .xarness/tmp/"));
        assert!(
            out.lines()
                .all(|l| l.starts_with("line ") || l.starts_with('…'))
        );
    }

    #[test]
    fn call_markup_is_cut_from_answer() {
        let mut text = format!("{PREFILL}found X\n\n<tool_call> <function=run> ls </function>");
        cut_call_markup(&mut text);
        assert_eq!(text, format!("{PREFILL}found X"));
    }

    #[test]
    fn small_file_with_one_long_line_resumes_at_the_first_omitted_character() {
        let text = format!("    1\t{}\n", "🦀".repeat(1024));
        let out = cap_read(text, MIN_TOOL_OUTPUT, Path::new("."));
        assert!(out.starts_with(&format!("    1\t{}\n", "🦀".repeat(998))));
        assert!(out.contains("offset=1 column=999"));
    }

    #[test]
    fn cap_read_keeps_head_without_spilling() {
        let root = std::env::temp_dir().join(format!("xarness-cap-read-{}", std::process::id()));
        let text: String = (1..=300).map(|i| format!("{i:>5}\tline {i}\n")).collect();
        let out = cap_read(text, 600, &root);
        assert!(!root.exists());
        assert!(out.starts_with("    1\tline 1\n"));
        let last = out.lines().rev().nth(1).unwrap();
        let n: usize = last.split('\t').next().unwrap().trim().parse().unwrap();
        assert!(out.ends_with(&format!(
            "[showing lines 1–{n}, output limit reached; next offset={}]\n",
            n + 1
        )));
        assert!(out.len() <= 600 + 100);
    }

    #[tokio::test]
    async fn spilled_symbol_long_lines_can_be_read_in_full_using_the_continuations() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let src = format!(
            "fn long() {{ let text = \"{}END\"; }}\n",
            "я🦀".repeat(3000)
        );
        root.file("long.rs", &src);
        let tools = ToolRegistry::new(root.0.clone(), Arc::new(crate::skills::Skills::default()));
        let original = tools
            .run(
                Access::Full,
                None,
                "read",
                r#"{"path":"long.rs","symbol":"long"}"#,
            )
            .await
            .unwrap();
        let limited = cap_symbol(original.clone(), 4000, &root.0);
        let args = limited.split_once("use read with path=").unwrap().1;
        let (path, rest) = args.split_once(" and offset=").unwrap();
        let path: String = serde_json::from_str(path).unwrap();
        let offset: usize = rest.split_whitespace().next().unwrap().parse().unwrap();
        assert_eq!(offset, 2);
        let continuation = regex::Regex::new(r"offset=(\d+)(?: column=(\d+))?").unwrap();
        let mut column = 1;
        let mut restored = String::new();
        loop {
            let args =
                serde_json::json!({"path":path, "offset":offset, "column":column}).to_string();
            let out = tools.run(Access::Full, None, "read", &args).await.unwrap();
            // Force the common limiter to cut just before the continuation footer.
            let first_line_end = out.find('\n').unwrap() + 1;
            let out = cap_read(out, first_line_end, &root.0);
            let (_, text) = out.lines().next().unwrap().split_once('\t').unwrap();
            restored.push_str(text);
            let Some(next) = continuation.captures(&out) else {
                break;
            };
            assert_eq!(next[1].parse::<usize>().unwrap(), offset);
            let next_column = next[2].parse::<usize>().unwrap();
            assert!(next_column > column);
            column = next_column;
        }
        assert_eq!(restored, format!("    1\t{}", src.trim_end()));
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn symbol_and_diff_results_can_continue_without_losing_matches() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let mut run = test_run(Arc::new(RecordingProvider::default()), 40_000);
        run.tools = Arc::new(ToolRegistry::new(
            root.0.clone(),
            Arc::new(crate::skills::Skills::default()),
        ));
        let sink: Sink = Arc::new(|_| {});
        let numbered: String = (10..100).map(|n| format!("{n:>5}\tстрока {n}\n")).collect();
        let results = [
            format!(
                "a.rs:10-99 [a]\n{numbered}\nb.rs:1-1 [b]\n    1\tfn b() {{}}\n\n[no definition `missing` under .]\n"
            ),
            (1..100).map(|n| format!("{n}-{n} fn f{n}()\n")).collect(),
            format!("[outline]\n{numbered}"),
            "я".repeat(500),
        ];
        let patch = format!("a.rs +90 -0\n@@ -0,0 +1,90 @@\n{numbered}b.rs +1 -0\n+fn b() {{}}\n");
        for (tool, original) in results
            .into_iter()
            .map(|s| ("read", s))
            .chain([("diff", patch)])
        {
            let (whole, error) = finish(&run, tool, Ok(original.clone()), original.len(), &sink);
            assert!(!error);
            assert_eq!(whole, original);
            for cap in [0, 1, 200, original.len() - 1] {
                let (out, error) = finish(&run, tool, Ok(original.clone()), cap, &sink);
                assert!(!error);
                let (prefix, note) = out.split_once("[partial read result,").unwrap();
                assert!(original.starts_with(prefix));
                assert!(prefix.len() <= cap);
                assert!(prefix.is_empty() || prefix.ends_with('\n'));
                assert!(note.contains("output limit reached"));
                let args = note.split_once("use read with path=").unwrap().1;
                let (path, rest) = args.split_once(" and offset=").unwrap();
                let path: String = serde_json::from_str(path).unwrap();
                assert!(Path::new(&path).is_absolute());
                let saved = std::fs::read_to_string(path).unwrap();
                assert_eq!(saved, original);
                let offset: usize = rest.split_whitespace().next().unwrap().parse().unwrap();
                assert_eq!(offset, prefix.lines().count() + 1);
                let remaining: String = saved.split_inclusive('\n').skip(offset - 1).collect();
                assert_eq!(format!("{prefix}{remaining}"), original);
            }
        }
    }
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use std::time::Duration;

    fn done(truncated: bool) -> LlmEvent {
        LlmEvent::Done {
            tool_calls: Vec::new(),
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            truncated,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_replacement_zero_delay_and_ready_text_cannot_starve_expiry() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saved = seen.clone();
        let sink: Sink = Arc::new(move |ev| {
            if let AgentEvent::RetryFinished { sequence } = ev {
                saved.lock().unwrap().push(sequence);
            }
        });
        let mut retry = RetryTimer {
            pending: Some((1, tokio::time::Instant::now())),
        };
        let mut seq = 1;
        let mut stream = futures::stream::iter([
            Ok(LlmEvent::Retry {
                reason: "replace".into(),
                delay: Duration::from_secs(5),
            }),
            Ok(LlmEvent::TextDelta("during delay".into())),
            Ok(LlmEvent::Retry {
                reason: "zero".into(),
                delay: Duration::ZERO,
            }),
            Ok(LlmEvent::TextDelta("ready".into())),
            Ok(LlmEvent::TextDelta("also ready".into())),
        ])
        .boxed();
        retry
            .next(&mut stream, &mut seq, &sink)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seq, 2);
        assert!(seen.lock().unwrap().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(
            retry
                .next(&mut stream, &mut seq, &sink)
                .await
                .unwrap()
                .unwrap(),
            LlmEvent::TextDelta(_)
        ));
        assert!(seen.lock().unwrap().is_empty());
        retry
            .next(&mut stream, &mut seq, &sink)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seq, 3);
        assert!(seen.lock().unwrap().is_empty());
        retry
            .next(&mut stream, &mut seq, &sink)
            .await
            .unwrap()
            .unwrap();
        retry
            .next(&mut stream, &mut seq, &sink)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![3]);
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_error_and_abortion_cancel_retry_presentation() {
        for item in [Ok(done(false)), Err(anyhow!("stream failed"))] {
            let sink: Sink = Arc::new(|_| panic!("terminal must win"));
            let mut retry = RetryTimer {
                pending: Some((1, tokio::time::Instant::now())),
            };
            let mut stream = futures::stream::iter([item]).boxed();
            retry.next(&mut stream, &mut 1, &sink).await;
            assert!(retry.pending.is_none());
        }
        let sink: Sink = Arc::new(|_| panic!("aborted timer fired"));
        let task = tokio::spawn(async move {
            let mut retry = RetryTimer {
                pending: Some((1, tokio::time::Instant::now() + Duration::from_secs(5))),
            };
            let mut stream = futures::stream::pending().boxed();
            retry.next(&mut stream, &mut 1, &sink).await;
        });
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::advance(Duration::from_secs(10)).await;
    }

    struct Scripted {
        release: Arc<tokio::sync::Notify>,
    }
    impl LlmProvider for Scripted {
        fn stream(
            &self,
            req: ChatRequest,
        ) -> futures::stream::BoxStream<'static, anyhow::Result<LlmEvent>> {
            let task = req
                .messages
                .iter()
                .find_map(|m| {
                    if let Message::User(t) = m {
                        Some(t.clone())
                    } else {
                        None
                    }
                })
                .unwrap();
            let release = self.release.clone();
            futures::stream::once(async move {
                if task == "slow" {
                    release.notified().await;
                }
                if task == "error" {
                    Err(anyhow!("scripted failure"))
                } else {
                    Ok(LlmEvent::TextDelta(if task == "empty" {
                        String::new()
                    } else {
                        task.clone()
                    }))
                }
            })
            .chain(futures::stream::iter([Ok(done(
                req.messages
                    .iter()
                    .any(|m| matches!(m, Message::User(t) if t == "truncated")),
            ))]))
            .boxed()
        }
    }

    fn scripted_run(release: Arc<tokio::sync::Notify>) -> Run {
        let mut agents = Subagents::default();
        agents.parallel = true;
        agents.list.push(Arc::new(Subagent {
            name: "worker".into(),
            description: "test".into(),
            prompt: "report".into(),
            tools: None,
            model: None,
            target: None,
            think: None,
            extra: None,
            path: std::path::PathBuf::new(),
        }));
        Run {
            executions: ExecutionScope::default(),
            provider: Arc::new(Scripted { release }),
            model: serde_json::from_value(
                serde_json::json!({"id":"test", "context_window":128000}),
            )
            .unwrap(),
            access: Access::Full,
            history: vec![Message::User("parent".into())],
            token_scale: 1.0,
            tools: Arc::new(ToolRegistry::new(
                std::env::temp_dir(),
                Arc::new(crate::skills::Skills::default()),
            )),
            instructions: None,
            skills: None,
            repo_map: None,
            extra: None,
            agents: Arc::new(agents),
            sub: None,
            background: None,
        }
    }
    fn invocation(task: &str) -> ToolCall {
        ToolCall {
            id: task.into(),
            name: subagents::TOOL.into(),
            arguments: serde_json::json!({"agent":"worker", "task":task}).to_string(),
        }
    }

    #[tokio::test]
    async fn parallel_children_finish_individually_before_parent_results_and_repeated_labels_differ()
     {
        let release = Arc::new(tokio::sync::Notify::new());
        let r = scripted_run(release.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink: Sink = Arc::new(move |ev| {
            tx.send(ev).unwrap();
        });
        let task = tokio::spawn(async move {
            let calls = [invocation("fast"), invocation("slow")];
            let (results, _) = run_calls(&r, &calls, 10000, &sink).await;
            assert_eq!(results.len(), 2);
            delegate(&r, &invocation("repeat"), None, &sink)
                .await
                .unwrap();
            delegate(&r, &invocation("repeat"), None, &sink)
                .await
                .unwrap();
        });
        let mut starts = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                AgentEvent::ChildStarted { execution, .. } => starts.push(execution),
                AgentEvent::ChildFinished { id, outcome, .. } => {
                    assert_eq!(id, starts[0].id);
                    assert_eq!(outcome, TerminalOutcome::Completed);
                    break;
                }
                AgentEvent::ToolResult { agent: None, .. } => {
                    panic!("parent result before slow child released")
                }
                _ => {}
            }
        }
        assert!(!task.is_finished());
        release.notify_one();
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::ChildStarted { execution, .. } = ev {
                starts.push(execution);
            }
        }
        task.await.unwrap();
        assert_eq!(starts.len(), 4);
        assert_eq!(starts[2].label, starts[3].label);
        assert_ne!(starts[2].id, starts[3].id);
    }

    #[tokio::test]
    async fn terminal_outcomes_distinguish_error_empty_truncated_and_background_report_order() {
        let mut r = scripted_run(Arc::new(tokio::sync::Notify::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink: Sink = Arc::new(move |ev| {
            tx.send(ev).unwrap();
        });
        for task in ["error", "empty", "truncated"] {
            let _ = delegate(&r, &invocation(task), None, &sink).await;
        }
        let mut terminals = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::ChildFinished {
                outcome,
                truncated,
                explanation,
                ..
            } = event
            {
                terminals.push((outcome, truncated, explanation));
            }
        }
        assert_eq!(terminals.len(), 3);
        assert_eq!(terminals[0].0, TerminalOutcome::Failed);
        assert_eq!(terminals[1].0, TerminalOutcome::Failed);
        assert!(
            terminals[1]
                .2
                .as_deref()
                .unwrap()
                .contains("without a report")
        );
        assert_eq!(terminals[2].0, TerminalOutcome::Completed);
        assert!(terminals[2].1);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        r.background = Some(Arc::new(Background::new(tx)));
        let mut call = invocation("background");
        call.arguments =
            serde_json::json!({"agent":"worker", "task":"background", "background":true})
                .to_string();
        delegate(&r, &call, None, &sink).await.unwrap();
        let mut terminal = None;
        loop {
            match rx.recv().await.unwrap() {
                BackgroundEvent::Event(AgentEvent::ChildFinished { id, .. }) => terminal = Some(id),
                BackgroundEvent::Finished { id, report, .. } => {
                    assert_eq!(terminal, Some(id));
                    assert!(report.contains("background"));
                    break;
                }
                _ => {}
            }
        }
    }
    #[tokio::test]
    async fn reset_rejects_late_background_registration_from_old_parent_scope() {
        let mut r = scripted_run(Arc::new(tokio::sync::Notify::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let bg = Arc::new(Background::new(tx));
        r.background = Some(bg.clone());
        let sink: Sink = Arc::new(|_| {});
        let call = ToolCall {
            id: "late".into(),
            name: subagents::TOOL.into(),
            arguments: serde_json::json!({"agent":"worker", "task":"report", "background":true})
                .to_string(),
        };
        bg.cancel();
        assert!(delegate(&r, &call, None, &sink).await.is_err());
        assert!(rx.try_recv().is_err());
        r.executions.generation += 1;
        delegate(&r, &call, None, &sink).await.unwrap();
        loop {
            if let BackgroundEvent::Finished { id, .. } = rx.recv().await.unwrap() {
                assert_eq!(id.generation, 1);
                break;
            }
        }
    }

    #[test]
    fn identity_is_shared_but_generation_is_captured() {
        let scope = ExecutionScope::default();
        let mut next = scope.clone();
        next.generation += 1;
        let a = scope.allocate("worker".into(), false);
        let b = scope.allocate("worker".into(), false);
        let c = next.allocate("worker".into(), true);
        assert_ne!(a.id, b.id);
        assert_eq!(a.id.generation, 0);
        assert_eq!(c.id.generation, 1);
        assert!(c.id.number > b.id.number);
    }

    #[tokio::test(start_paused = true)]
    async fn presentation_deadline_expires_without_provider_output() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let sink: Sink = Arc::new(move |ev| {
            if let AgentEvent::RetryFinished { sequence } = ev {
                seen.lock().unwrap().push(sequence);
            }
        });
        let mut timer = RetryTimer {
            pending: Some((7, tokio::time::Instant::now() + Duration::from_secs(2))),
        };
        let mut stream = futures::stream::pending().boxed();
        let mut sequence = 7;
        let receive = timer.next(&mut stream, &mut sequence, &sink);
        tokio::pin!(receive);
        tokio::select! {
            _ = &mut receive => panic!("provider is held open"),
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
        assert_eq!(*events.lock().unwrap(), vec![7]);
    }

    #[tokio::test(start_paused = true)]
    async fn ready_terminal_cancels_expired_deadline() {
        let sink: Sink = Arc::new(|_| panic!("cancelled deadline emitted"));
        let mut timer = RetryTimer {
            pending: Some((1, tokio::time::Instant::now())),
        };
        let mut stream = futures::stream::empty().boxed();
        assert!(timer.next(&mut stream, &mut 1, &sink).await.is_none());
        assert!(timer.pending.is_none());
    }
}
