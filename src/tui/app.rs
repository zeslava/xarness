use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::clipboard::Clipboard;
use super::commands::{self, Command, Completion};
use super::log::Log;
use super::sidebar::{Screen, Sidebar};
use crate::adapters::build_provider;
use crate::adapters::mcp;
use crate::agent::{self, AgentEvent, Answer, Background, BackgroundEvent, ExecutionId, Run};
use crate::config::{Config, ModelConfig};
use crate::domain::message::{Access, Message};
use crate::domain::ports::{LlmProvider, ToolSpec};
use crate::metrics;
use crate::repomap;
use crate::session::{self, Session, Shown};
use crate::skills::{Skill, Skills};
use crate::subagents::{Subagents, Target};
use crate::tools::{ToolRegistry, clip};

const WHEEL_LINES: usize = 3;
const FLASH_TTL: Duration = Duration::from_millis(1500);
/// Pastes over either limit are shown in the input as a `[Pasted #n]` placeholder.
const PASTE_MAX_LINES: usize = 5;
const PASTE_MAX_CHARS: usize = 1000;
/// In the log a paste over this many lines keeps only `PASTE_PREVIEW_EDGE` lines at each end.
const PASTE_PREVIEW_LINES: usize = 10;
const PASTE_PREVIEW_EDGE: usize = 5;

type McpStatus = Vec<(String, Result<Vec<ToolSpec>, String>)>;

/// Sidebar MCP pane content: whether servers are configured at all and their latest status.
#[derive(Clone)]
pub struct McpPane {
    pub configured: bool,
    pub status: Option<McpStatus>,
}

#[derive(Clone, Copy)]
pub enum FlashKind {
    Info,
    Ok,
    Error,
}

/// Short-lived notification shown at the right of the status line.
pub struct Flash {
    pub text: String,
    pub kind: FlashKind,
}

/// Mouse selection in the log, in content coordinates (wrapped line from the top, column),
/// so it stays on the same text while the log scrolls.
#[derive(Clone, Copy)]
pub struct Selection {
    anchor: (usize, u16),
    head: (usize, u16),
    dragged: bool,
}

impl Selection {
    /// Start and end, both inclusive, in reading order.
    pub fn range(&self) -> ((usize, u16), (usize, u16)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

#[cfg_attr(test, derive(Clone))]
pub enum Entry {
    User(String),
    Assistant(String),
    CompactSummary(String),
    /// `agent` is the label of the subagent making the call.
    Tool {
        name: String,
        arguments: String,
        agent: Option<String>,
        status: ToolStatus,
    },
    ToolOutput {
        text: String,
        is_error: bool,
        agent: Option<String>,
    },
    Info(String),
    Error(String),
    /// Sidebar-only panes, rendered by `info` with the chat palette.
    Mcp(McpPane),
    Stats(String),
    /// The repo map text, highlighted by `info::map_lines`.
    Map(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Done,
}

impl Entry {
    /// Results arrive in call order for each agent, including parallel `agent` calls.
    pub(super) fn finish_tool(log: &mut Log, label: Option<&str>) {
        let mut found = false;
        log.update_where(
            |entry| {
                let matches = !found
                    && matches!(entry,
                        Entry::Tool { agent, status: ToolStatus::Running, .. }
                            if agent.as_deref() == label
                    );
                found |= matches;
                matches
            },
            |entry| {
                if let Entry::Tool { status, .. } = entry {
                    *status = ToolStatus::Done;
                }
            },
        );
    }

    /// Calls cut short by an interrupt or a turn's end have no result to show.
    pub(super) fn finish_tools(log: &mut Log) {
        log.update_where(
            |entry| {
                matches!(
                    entry,
                    Entry::Tool {
                        status: ToolStatus::Running,
                        ..
                    }
                )
            },
            |entry| {
                if let Entry::Tool { status, .. } = entry {
                    *status = ToolStatus::Done;
                }
            },
        );
    }

    /// Label of the subagent the entry comes from.
    fn agent(&self) -> Option<&String> {
        match self {
            Entry::Tool { agent, .. } | Entry::ToolOutput { agent, .. } => agent.as_ref(),
            _ => None,
        }
    }
}

/// What an active run is doing, for the live row above the input.
#[derive(PartialEq)]
pub enum Phase {
    /// Request sent, nothing streamed yet (prompt processing).
    Waiting,
    Thinking,
    Writing,
    Running(String),
    /// A failed request waits for its retry at `until`.
    Retrying {
        reason: String,
        until: Instant,
    },
}

pub struct ContextUsage {
    pub used: u32,
    pub window: Option<u32>,
    pub cached: Option<u32>,
}

/// Skills available as `/name`; built-in commands take precedence.
fn is_command(skill: &Skill) -> bool {
    skill.user_invocable && !commands::is_builtin(&skill.name)
}

impl App {
    /// Whether slash input is a built-in command or an invocable skill.
    /// Anything else (e.g. a path like `/home/…`) is regular user input.
    fn is_known_command(&self, cmd: &Command) -> bool {
        match cmd {
            Command::Other { name, .. } => self.skills.get(name).is_some_and(is_command),
            _ => true,
        }
    }
}

fn default_think(model: &ModelConfig) -> Option<String> {
    model.think.as_ref().and_then(|t| t.default.clone())
}

/// The log of a restored session. Tool outputs are left out, as successful ones are live.
fn paste_preview(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= PASTE_PREVIEW_LINES {
        return text.to_string();
    }
    let hidden = lines.len() - 2 * PASTE_PREVIEW_EDGE;
    format!(
        "{}\n… (hidden {hidden} lines)\n{}",
        lines[..PASTE_PREVIEW_EDGE].join("\n"),
        lines[lines.len() - PASTE_PREVIEW_EDGE..].join("\n")
    )
}

fn history_log(root: &std::path::Path, history: &[Message], shown: &Shown) -> Vec<Entry> {
    let mut log = Vec::new();
    for (i, m) in history.iter().enumerate() {
        match m {
            Message::User(t) => log.push(Entry::User(shown.get(&i).unwrap_or(t).clone())),
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                if !content.is_empty() {
                    log.push(Entry::Assistant(content.clone()));
                }
                log.extend(tool_calls.iter().map(|c| Entry::Tool {
                    name: c.name.clone(),
                    arguments: crate::tools::display_arguments(root, &history[..i], c),
                    agent: None,
                    status: ToolStatus::Done,
                }));
            }
            Message::System(_) | Message::Tool { .. } => {}
        }
    }
    log
}

struct Active {
    provider_name: String,
    model: ModelConfig,
    provider: Arc<dyn LlmProvider>,
}

impl Active {
    fn new(config: &Config, provider_name: String, model: ModelConfig) -> Self {
        Self {
            provider: build_provider(&config.providers[&provider_name]),
            provider_name,
            model,
        }
    }
}

/// Answers to a tool call approval, in menu order.
pub const APPROVAL_OPTIONS: [&str; 3] = ["yes", "allow for session", "no"];
/// Index of the decline option, the only one that shows and collects a typed reason.
pub const DECLINE_OPTION: usize = APPROVAL_OPTIONS.len() - 1;

pub struct BackgroundRun {
    pub id: ExecutionId,
    pub label: String,
    /// Its latest tool call.
    pub tool: Option<String>,
    pub started: Instant,
}

pub struct Approval {
    reply: oneshot::Sender<Answer>,
    pub name: String,
    pub arguments: String,
    /// Label of the subagent asking.
    pub agent: Option<String>,
    /// From a background subagent, which an interrupt does not stop.
    background: bool,
    /// Highlighted index into `APPROVAL_OPTIONS`.
    pub choice: Option<usize>,
    pub presentation_id: u64,
    pub presented: bool,
    execution: Option<ExecutionId>,
}

const NO_PROVIDERS: &str = "no providers configured: add one to ~/.config/xarness/config.json \
     or ./.xarness/config.json, then restart";
const NO_MODEL_SELECTED: &str = "no model selected: choose one with /model";
const MODELS_NOT_LOADED: &str = "no models loaded: providers are configured but none returned a \
     model list; check that the servers are reachable or add `models` to the config, then restart";

pub struct App {
    executions: agent::ExecutionScope,
    config: Config,
    /// `None` until a provider with models is configured.
    active: Option<Active>,
    /// Selected key of `model.think.levels`.
    pub think: Option<String>,
    tools: Arc<ToolRegistry>,
    /// Contents of AGENTS.md in the working directory, read at startup and after `/cd`.
    instructions: Option<Arc<str>>,
    skills: Arc<Skills>,
    agents: Arc<Subagents>,
    /// Built at startup only, so the system prompt prefix stays cacheable.
    skill_catalog: Option<Arc<str>>,
    /// Per server: available tool specs or connection error; `None` while connecting.
    mcp: Option<McpStatus>,
    /// Stable within a session except for explicit refresh and compaction.
    repo_map: Option<Arc<str>>,
    map_generation: u64,
    /// Maps are built in the background and arrive through the event loop.
    map_tx: UnboundedSender<(u64, Option<repomap::RepoMap>)>,
    /// Shown one at a time, each for `FLASH_TTL`; the front one is on screen since `flash_at`.
    flashes: VecDeque<Flash>,
    flash_at: Instant,
    /// Of the running turn: `Plan` while a read-only skill's turn runs, `Full` otherwise.
    pub access: Access,
    history: Vec<Message>,
    shown: Shown,
    /// `None` after a failed write, until `/clear` or `/resume` starts over.
    session: Option<Session>,
    pub writer: session::Writer,
    sessions: Vec<session::Summary>,
    session_request: u64,
    session_loading: bool,
    session_completion: bool,
    /// Requests of the current session, also recorded as diagnostic metadata.
    metrics: Vec<metrics::Request>,
    token_scale: f64,
    context_blocked: bool,
    pub usage: Option<ContextUsage>,
    pub log: Log,
    pub input: String,
    /// Cursor position in chars, not bytes.
    pub cursor: usize,
    /// Submitted inputs, slash commands included; survives `/clear` like shell history.
    sent: Vec<String>,
    /// While browsing `sent` with Up/Down or Ctrl+P/Ctrl+N: how many entries back from the newest (0 = newest).
    recall: Option<usize>,
    /// Selected row of the slash-command completion popup.
    pub completion: usize,
    pub(super) paths: super::paths::Paths,
    /// Lines scrolled up from the bottom of the log.
    pub scroll: usize,
    /// Log viewport from the last draw, for page scrolling and mapping the mouse.
    pub log_area: Rect,
    /// Wrapped log height from the last draw, to keep a scrolled view in place as it grows.
    pub log_total: usize,
    /// Lines added below the view since it was scrolled up.
    pub unseen: usize,
    pub selection: Option<Selection>,
    /// Set when a drag ends; the next draw copies the selection, as it has the rendered log.
    pub copy: bool,
    /// Discard the terminal's diff buffer and repaint after external screen corruption.
    pub redraw: bool,
    pub clipboard: Clipboard,
    /// Monotonic origin shared by every spinner frame.
    pub animation_started: Instant,
    running: Option<JoinHandle<()>>,
    /// The active run is a compaction; its `Finished` must not trigger another one.
    compacting: bool,
    /// Current phase of the active run and when it began.
    pub phase: (Phase, Instant),
    /// Messages submitted while a run was active, sent together as one turn when it finishes.
    pub queued: VecDeque<String>,
    /// Background subagents still running, in start order; shown in the panel.
    pub background_runs: Vec<BackgroundRun>,
    background_started: BTreeSet<ExecutionId>,
    pub(super) sidebar: Sidebar,
    pub(super) main_view: super::log::Viewport,
    approval_serial: u64,
    parked_editor: Option<(String, usize, Option<usize>, usize)>,
    /// Large pastes, the nth shown as `paste_label(n)` and expanded when sent. Kept for the whole
    /// session so recalled and queued inputs still expand.
    pastes: Vec<String>,
    /// Reports of exited background jobs not yet sent to the model. They start a turn of their
    /// own when idle, otherwise they ride along with the next message.
    notices: Vec<String>,
    /// Calls waiting for approval; the front one is shown. Parallel subagents can ask at once.
    approval: VecDeque<Approval>,
    /// Tools answered with "always": approved without asking until the app exits.
    pub always: BTreeSet<String>,
    run_id: u64,
    tx: UnboundedSender<(u64, AgentEvent)>,
    background: Arc<Background>,
    /// Set by the first Ctrl+C; the next key either quits (Ctrl+C) or disarms it.
    pub quit_armed: bool,
    pub quit: bool,
    /// Working directory and git branch; refreshed after each run, which may switch branches.
    pub location: super::location::Location,
}

impl App {
    pub fn new(
        config: Config,
        tools: ToolRegistry,
        skills: Arc<Skills>,
        tx: UnboundedSender<(u64, AgentEvent)>,
        background_tx: UnboundedSender<BackgroundEvent>,
        map_tx: UnboundedSender<(u64, Option<repomap::RepoMap>)>,
        resume: bool,
    ) -> anyhow::Result<Self> {
        let (active, log) = match config.default_model() {
            Ok(Some((name, model))) => (Some(Active::new(&config, name, model)), Vec::new()),
            Ok(None) => (
                None,
                vec![Entry::Info(Self::empty_models_notice(&config).into())],
            ),
            // Start anyway: the user can pick a model with /model.
            Err(e) => {
                let spec = config.default.as_deref().unwrap_or("<invalid>");
                (
                    None,
                    vec![Entry::Error(format!(
                        "default model `{spec}` is unavailable: {e}; choose one with /model"
                    ))],
                )
            }
        };
        let instructions = std::fs::read_to_string(tools.root().join("AGENTS.md"))
            .ok()
            .map(Arc::from);
        crate::tools::clear_spills(tools.root());
        let session = Session::new(tools.root());
        let agents = Self::discover_agents(&config, tools.root());
        let paths = super::paths::Paths::new(tools.root().to_path_buf());
        let mut app = Self {
            location: super::location::Location::new(tools.root()),
            think: active.as_ref().and_then(|a| default_think(&a.model)),
            active,
            config,
            tools: Arc::new(tools),
            mcp: None,
            instructions,
            skill_catalog: skills.catalog().map(Arc::from),
            skills,
            agents: Arc::new(agents),
            repo_map: None,
            map_generation: 0,
            map_tx,
            flashes: VecDeque::new(),
            flash_at: Instant::now(),
            access: Access::Full,
            history: Vec::new(),
            shown: Shown::new(),
            metrics: Vec::new(),
            session: Some(session),
            writer: session::Writer::new(),
            sessions: Vec::new(),
            session_request: 0,
            session_loading: false,
            session_completion: false,
            token_scale: 1.0,
            context_blocked: false,
            usage: None,
            log: log.into(),
            input: String::new(),
            cursor: 0,
            sent: Vec::new(),
            recall: None,
            completion: 0,
            paths,
            scroll: 0,
            log_area: Rect::default(),
            log_total: 0,
            unseen: 0,
            selection: None,
            copy: false,
            redraw: false,
            clipboard: Clipboard::new(),
            animation_started: Instant::now(),
            running: None,
            compacting: false,
            phase: (Phase::Waiting, Instant::now()),
            queued: VecDeque::new(),
            background_runs: Vec::new(),
            background_started: BTreeSet::new(),
            executions: agent::ExecutionScope::default(),
            sidebar: Sidebar::default(),
            main_view: super::log::Viewport::default(),
            approval_serial: 0,
            parked_editor: None,
            pastes: Vec::new(),
            notices: Vec::new(),
            approval: VecDeque::new(),
            always: BTreeSet::new(),
            run_id: 0,
            tx,
            background: Arc::new(Background::new(background_tx)),
            quit_armed: false,
            quit: false,
        };
        let root = app.tools.root().to_path_buf();
        if let Err(e) = app.writer.clean(&root, app.config.session_max_age_days) {
            app.log
                .push(Entry::Error(format!("can't clean sessions: {e}")));
        }
        app.refresh_sessions(false);
        if resume {
            app.resume_index(0);
        }
        if !app.session_loading {
            app.build_map();
        }
        Ok(app)
    }
    fn discover_agents(config: &Config, root: &Path) -> Subagents {
        let mut agents = Subagents::discover(root, &config.agents, |spec| {
            let (provider, model) = config.resolve_model(spec)?;
            Ok(Target {
                label: spec.to_string(),
                provider: build_provider(&config.providers[&provider]),
                model,
            })
        });
        agents.parallel = config.agents_parallel;
        agents
    }

    fn resume_index(&mut self, index: usize) {
        self.session_request += 1;
        if let Err(e) = self
            .writer
            .resume(self.tools.root(), index, self.session_request)
        {
            self.log
                .push(Entry::Error(format!("can't load session: {e}")));
        } else {
            self.session_loading = true;
        }
    }

    fn refresh_sessions(&mut self, show: bool) {
        if let Err(e) = self.writer.list(self.tools.root(), show) {
            self.log
                .push(Entry::Error(format!("can't list sessions: {e}")));
        }
    }

    pub fn on_session(&mut self, event: session::Event) {
        match event {
            session::Event::Failed { path, error } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.path() == path)
                {
                    self.session = None;
                }
                self.push_log(Entry::Error(format!("session not saved: {error}")));
            }
            session::Event::Loaded { request, result } if request == self.session_request => {
                self.session_loading = false;
                let loaded = result.is_ok();
                self.loaded_session(result);
                if !loaded {
                    self.interrupt();
                } else if !self.queued.is_empty() {
                    let next = self.queued.drain(..).collect::<Vec<_>>().join("\n\n");
                    self.send(next);
                } else if !self.notices.is_empty() && self.active.is_some() {
                    self.send_notices();
                }
            }
            session::Event::Loaded { .. } => {}
            session::Event::Listed { sessions, show } => {
                self.sessions = sessions;
                if show {
                    let msg = if self.sessions.is_empty() {
                        "no saved sessions".into()
                    } else {
                        self.sessions
                            .iter()
                            .enumerate()
                            .map(|(i, s)| format!("{:>2}  {:>9}  {}", i + 1, s.age(), s.title))
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    self.log.push(Entry::Info(msg));
                }
            }
            session::Event::Cleaned { result } => match result {
                Ok((0, _)) => {}
                Ok((removed, freed)) => {
                    self.refresh_sessions(false);
                    self.log.push(Entry::Info(format!(
                        "cleaned {removed} session{} ({})",
                        if removed == 1 { "" } else { "s" },
                        metrics::k(freed as usize)
                    )));
                }
                Err(e) => self
                    .log
                    .push(Entry::Error(format!("can't clean sessions: {e}"))),
            },
        }
    }

    fn loaded_session(&mut self, result: std::io::Result<(Session, Vec<Message>, Shown)>) {
        match result {
            Ok((session, history, shown)) => {
                self.stop_background();
                self.notices.clear();
                self.log = history_log(self.tools.root(), &history, &shown).into();
                self.log.push(Entry::Info("session resumed".into()));
                self.history = history;
                self.shown = shown;
                self.metrics.clear();
                self.session = Some(session);
                self.token_scale = 1.0;
                self.context_blocked = false;
                self.usage = None;
                self.scroll = 0;
                self.reset_map();
            }
            Err(e) => {
                // Startup with --resume defers the initial build until loading finishes.
                if self.map_generation == 0 {
                    self.build_map();
                }
                self.log
                    .push(Entry::Error(format!("can't load session: {e}")));
            }
        }
    }

    /// Appends committed history, or a checkpoint after explicit/opt-in compaction.
    fn persist(&mut self, rewrite: bool) {
        let Some(session) = &mut self.session else {
            return;
        };
        let first_save = session.saved_empty();
        let res = self
            .writer
            .save(session, &self.history, &self.shown, rewrite);
        if let Err(e) = res {
            self.session = None;
            self.push_log(Entry::Error(format!("session not saved: {e}")));
        } else if first_save {
            self.refresh_sessions(false);
        }
    }

    pub fn approval(&self) -> Option<&Approval> {
        self.approval.front()
    }

    pub fn run_id(&self) -> u64 {
        self.run_id
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some() || self.session_loading
    }

    pub fn model_label(&self) -> String {
        match &self.active {
            Some(a) => format!(
                "{}/{}",
                a.provider_name,
                a.model.name.as_deref().unwrap_or(&a.model.id)
            ),
            None => "no model".into(),
        }
    }

    pub fn on_term_event(&mut self, ev: Event) {
        match ev {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key),
            Event::Paste(text)
                if self
                    .approval()
                    .is_some_and(|a| a.presented && a.choice == Some(DECLINE_OPTION))
                    || (self.approval.is_empty()
                        && (!self.sidebar.is_open() || self.sidebar.command_entry)) =>
            {
                self.paste(&text)
            }
            Event::Mouse(m) => self.on_mouse(m),
            // Content coordinates depend on the wrap width.
            Event::Resize(..) => {
                self.selection = None;
                self.sidebar.selection = None;
            }
            _ => {}
        }
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        let point = Position::new(m.column, m.row);
        if !self.approval.is_empty() {
            return;
        }
        if self.sidebar.is_open() {
            if self.sidebar.area.contains(point) {
                let text = matches!(
                    self.sidebar.screen,
                    Screen::Mcp | Screen::AgentOutput(_) | Screen::Stats | Screen::Map
                );
                match m.kind {
                    MouseEventKind::ScrollUp => self.sidebar.scroll(-(WHEEL_LINES as isize)),
                    MouseEventKind::ScrollDown => self.sidebar.scroll(WHEEL_LINES as isize),
                    MouseEventKind::Down(MouseButton::Left) if text => {
                        let at = self.sidebar_pos(m.column, m.row);
                        self.sidebar.selection = Some(Selection {
                            anchor: at,
                            head: at,
                            dragged: false,
                        });
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some((_, id)) = self
                            .sidebar
                            .hits
                            .iter()
                            .find(|(rect, _)| rect.contains(point))
                        {
                            self.sidebar.open(*id);
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                        if text && self.sidebar.selection.is_some() =>
                    {
                        // Past the edges the pane scrolls, like the main log.
                        if m.row < self.sidebar.area.y {
                            self.sidebar.scroll(-1);
                        } else if m.row >= self.sidebar.area.bottom() {
                            self.sidebar.scroll(1);
                        }
                        let head = self.sidebar_pos(m.column, m.row);
                        if let Some(s) = &mut self.sidebar.selection {
                            s.head = head;
                            s.dragged = true;
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) if text => match self.sidebar.selection {
                        Some(s) if s.dragged => self.copy = true,
                        // A plain click clears the selection.
                        _ => self.sidebar.selection = None,
                    },
                    _ => {}
                }
                return;
            }
            if m.kind == MouseEventKind::Down(MouseButton::Left)
                && self.sidebar.back.contains(point)
            {
                self.sidebar.set_screen(Screen::AgentList);
                return;
            }
        }
        if matches!(
            m.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) && !self.log_area.contains(point)
        {
            return;
        }
        let area = self.log_area;
        match m.kind {
            MouseEventKind::ScrollUp => self.scroll = self.scroll.saturating_add(WHEEL_LINES),
            MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_sub(WHEEL_LINES),
            MouseEventKind::Down(MouseButton::Left) => {
                self.sidebar.selection = None;
                self.selection = area.contains(Position::new(m.column, m.row)).then(|| {
                    let at = self.log_pos(m.column, m.row);
                    Selection {
                        anchor: at,
                        head: at,
                        dragged: false,
                    }
                });
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selection.is_some() => {
                // Past the edges the log scrolls, so a selection can span more than a screen.
                if m.row < area.y {
                    self.scroll = self.scroll.saturating_add(1);
                } else if m.row >= area.bottom() {
                    self.scroll = self.scroll.saturating_sub(1);
                }
                let head = self.log_pos(m.column, m.row);
                if let Some(s) = &mut self.selection {
                    s.head = head;
                    s.dragged = true;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => match self.selection {
                Some(s) if s.dragged => self.copy = true,
                // A plain click clears the selection.
                _ => self.selection = None,
            },
            _ => {}
        }
    }

    /// Screen cell to content coordinates, clamped into the log viewport.
    fn log_pos(&self, col: u16, row: u16) -> (usize, u16) {
        let area = self.log_area;
        let row = row.clamp(area.y, area.bottom().saturating_sub(1)) - area.y;
        let col = col.clamp(area.x, area.right().saturating_sub(1)) - area.x;
        let max_scroll = self.log_total.saturating_sub(area.height as usize);
        let offset = max_scroll.saturating_sub(self.scroll);
        (offset + row as usize, col)
    }

    /// Screen cell to sidebar content coordinates, clamped into the pane, mirroring log_pos.
    fn sidebar_pos(&self, col: u16, row: u16) -> (usize, u16) {
        let area = self.sidebar.area;
        let row = row.clamp(area.y, area.bottom().saturating_sub(1)) - area.y;
        let col = col.clamp(area.x, area.right().saturating_sub(1)) - area.x;
        let offset = match self.sidebar.screen {
            Screen::Mcp => self.sidebar.mcp_view.top,
            Screen::Stats => self.sidebar.stats_view.top,
            Screen::Map => self.sidebar.map_view.top,
            Screen::AgentOutput(id) => self.sidebar.get(id).map_or(0, |r| r.viewport.top),
            _ => 0,
        };
        (offset + row as usize, col)
    }

    fn paste(&mut self, text: &str) {
        // The input renderer assumes one cell per char, so tabs become spaces.
        let text = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        if text.lines().count() > PASTE_MAX_LINES || text.chars().count() > PASTE_MAX_CHARS {
            self.pastes.push(text);
            let label = self.paste_label(self.pastes.len() - 1);
            self.insert(&label);
        } else {
            self.insert(&text);
        }
    }

    fn paste_label(&self, n: usize) -> String {
        format!(
            "[Pasted #{} +{} lines]",
            n + 1,
            self.pastes[n].lines().count()
        )
    }

    /// Replaces paste placeholders with their text; a placeholder edited by hand stays as typed.
    fn expand_pastes(&self, text: &str) -> String {
        (0..self.pastes.len()).fold(text.to_string(), |acc, n| {
            acc.replace(&self.paste_label(n), &self.pastes[n])
        })
    }

    /// Replaces paste placeholders with a preview of their text, for the log.
    fn preview_pastes(&self, text: &str) -> String {
        (0..self.pastes.len()).fold(text.to_string(), |acc, n| {
            acc.replace(&self.paste_label(n), &paste_preview(&self.pastes[n]))
        })
    }

    fn insert(&mut self, text: &str) {
        self.recall = None;
        self.completion = 0;
        let at = self.byte_pos();
        self.input.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    /// Removes chars `from..to` (char indices) and puts the cursor at `from`.
    fn delete(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        self.recall = None;
        self.completion = 0;
        let byte = |i: usize| {
            self.input
                .char_indices()
                .nth(i)
                .map_or(self.input.len(), |(b, _)| b)
        };
        let range = byte(from)..byte(to);
        self.input.replace_range(range, "");
        self.cursor = from;
    }

    /// Start of the word before the cursor, skipping whitespace first, as readline's Ctrl+W.
    fn word_back(&self) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let mut i = self.cursor;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    fn word_forward(&self) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let mut i = self.cursor;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        i
    }

    /// Char bounds of the input line holding the cursor, newline excluded.
    fn line_bounds(&self) -> (usize, usize) {
        let chars: Vec<char> = self.input.chars().collect();
        let start = chars[..self.cursor]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1);
        let end = chars[self.cursor..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |i| self.cursor + i);
        (start, end)
    }

    fn on_key(&mut self, key: KeyEvent) {
        let key = latin_shortcut(key);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let quit_armed = std::mem::take(&mut self.quit_armed);
        if ctrl && key.code == KeyCode::Char('l') {
            self.redraw = true;
            return;
        }
        if ctrl && key.code == KeyCode::Char('c') {
            if quit_armed {
                self.quit = true;
            } else if self.is_running() || !self.approval.is_empty() {
                self.interrupt();
            } else {
                self.input.clear();
                self.cursor = 0;
                self.recall = None;
            }
            self.quit_armed = !self.quit;
            return;
        }
        if let Some(a) = self.approval.front_mut() {
            if key.code == KeyCode::Esc {
                return self.interrupt();
            }
            if !a.presented {
                return;
            }
            if key.code == KeyCode::Enter && !alt && !key.modifiers.contains(KeyModifiers::SHIFT) {
                if a.choice.is_some() {
                    let a = self.approval.pop_front().unwrap();
                    self.answer(a);
                }
                return;
            }
            let n = APPROVAL_OPTIONS.len();
            let step = match key.code {
                KeyCode::Tab => Some(1),
                KeyCode::BackTab => Some(n - 1),
                KeyCode::Right if self.input.is_empty() => Some(1),
                KeyCode::Left if self.input.is_empty() => Some(n - 1),
                _ => None,
            };
            if let Some(step) = step {
                a.choice = Some(
                    a.choice
                        .map_or(if step == 1 { 0 } else { n - 1 }, |i| (i + step) % n),
                );
                return;
            }
            // Only the decline option collects a typed reason; everything else stays with
            // the question while it is on display.
            if a.choice != Some(DECLINE_OPTION)
                || matches!(key.code, KeyCode::Up | KeyCode::Down)
                || (ctrl && matches!(key.code, KeyCode::Char('p' | 'n')))
            {
                return;
            }
        } else if self.sidebar.is_open() {
            if key.code == KeyCode::Esc {
                self.sidebar.close();
                self.selection = None;
                return;
            }
            if !self.sidebar.command_entry {
                match key.code {
                    KeyCode::Char('/') if !ctrl && !alt => {
                        self.input = "/".into();
                        self.cursor = 1;
                        self.recall = None;
                        self.completion = 0;
                        self.sidebar.command_entry = true;
                    }
                    KeyCode::Up => self.sidebar.scroll(-1),
                    KeyCode::Down => self.sidebar.scroll(1),
                    KeyCode::PageUp => self
                        .sidebar
                        .scroll(-(self.sidebar.area.height.saturating_sub(1).max(1) as isize)),
                    KeyCode::PageDown => self
                        .sidebar
                        .scroll(self.sidebar.area.height.saturating_sub(1).max(1) as isize),
                    KeyCode::Home => self.sidebar.edge(false),
                    KeyCode::End => self.sidebar.edge(true),
                    KeyCode::Left if matches!(self.sidebar.screen, Screen::AgentOutput(_)) => {
                        self.sidebar.set_screen(Screen::AgentList)
                    }
                    KeyCode::Enter if self.sidebar.screen == Screen::AgentList => {
                        if let Some(id) = self.sidebar.selected {
                            self.sidebar.open(id);
                        }
                    }
                    _ => {}
                }
                return;
            }
            if key.code == KeyCode::Enter && !self.input.starts_with('/') {
                return;
            }
        }
        // Text input belongs either to command entry, approval reason or the conversation.
        let newline = match key.code {
            KeyCode::Enter => alt || key.modifiers.contains(KeyModifiers::SHIFT),
            KeyCode::Char('j') => ctrl,
            _ => false,
        };
        if newline {
            return self.insert("\n");
        }
        if !ctrl
            && matches!(
                key.code,
                KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
            )
        {
            // Editing a recalled entry turns it into ordinary input.
            self.recall = None;
            self.completion = 0;
        }
        if key.code == KeyCode::Esc && self.approval.is_empty() && self.paths.is_active() {
            self.paths.dismiss(&self.input, self.cursor);
            self.completion = 0;
            return;
        }
        let path_items = self.paths.completions();
        if !path_items.is_empty() && self.approval.is_empty() {
            let n = path_items.len();
            match key.code {
                KeyCode::Up if self.recall.is_none() => {
                    self.completion = (self.completion + n - 1) % n;
                    return;
                }
                KeyCode::Down | KeyCode::BackTab if self.recall.is_none() => {
                    self.completion = (self.completion + 1) % n;
                    return;
                }
                KeyCode::Tab | KeyCode::Enter => {
                    self.paths
                        .accept(self.completion, &mut self.input, &mut self.cursor);
                    self.completion = 0;
                    self.recall = None;
                    return;
                }
                _ => {}
            }
        }
        let completions = self.completions();
        if self.input.starts_with('/') && !completions.is_empty() && self.approval.is_empty() {
            let n = completions.len();
            let selected = &completions[self.completion.min(n - 1)].insert;
            // A recalled slash command shows completions too; Up/Down keep browsing history.
            let browsing = self.recall.is_some();
            match key.code {
                KeyCode::Up if !browsing => {
                    self.completion = (self.completion + n - 1) % n;
                    return;
                }
                KeyCode::Down if !browsing => {
                    self.completion = (self.completion + 1) % n;
                    return;
                }
                // Arguments are cycled rather than inserted: inserting one would filter the
                // list down to it. Enter takes the selected one.
                KeyCode::Tab if self.input[..self.byte_pos()].contains(char::is_whitespace) => {
                    self.completion = (self.completion + 1) % n;
                    return;
                }
                // Complete only the part typed before the cursor; keep the rest of the line.
                KeyCode::Tab | KeyCode::Enter => {
                    let end = self.byte_pos();
                    self.input.replace_range(0..end, selected);
                    self.cursor = selected.chars().count();
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('p') if ctrl => self.recall_older(),
            KeyCode::Char('n') if ctrl => self.recall_newer(),
            KeyCode::Up => self.recall_older(),
            KeyCode::Down => self.recall_newer(),
            KeyCode::Esc => self.interrupt(),
            KeyCode::Enter => self.submit(),
            KeyCode::Char('w') if ctrl => self.delete(self.word_back(), self.cursor),
            KeyCode::Backspace if alt || ctrl => self.delete(self.word_back(), self.cursor),
            KeyCode::Char('u') if ctrl => self.delete(self.line_bounds().0, self.cursor),
            KeyCode::Char('k') if ctrl => self.delete(self.cursor, self.line_bounds().1),
            KeyCode::Char('a') if ctrl => self.cursor = self.line_bounds().0,
            KeyCode::Char('e') if ctrl => self.cursor = self.line_bounds().1,
            KeyCode::Char('b') if alt => self.cursor = self.word_back(),
            KeyCode::Char('f') if alt => self.cursor = self.word_forward(),
            KeyCode::Left if ctrl || alt => self.cursor = self.word_back(),
            KeyCode::Right if ctrl || alt => self.cursor = self.word_forward(),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace if self.cursor > 0 => self.delete(self.cursor - 1, self.cursor),
            KeyCode::Delete => self.delete(self.cursor, self.cursor + 1),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = self.line_bounds().0,
            KeyCode::End => self.cursor = self.line_bounds().1,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(self.page()),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page()),
            _ => {}
        }
    }

    pub(super) fn refresh_paths(&mut self) {
        let session_completion = self.input.starts_with("/resume");
        if session_completion && !self.session_completion {
            self.refresh_sessions(false);
        }
        self.session_completion = session_completion;
        if self
            .paths
            .refresh(&self.input, self.cursor, self.approval.is_empty())
        {
            self.completion = 0;
        }
    }

    pub fn completions(&self) -> Vec<Completion> {
        let paths = self.paths.completions();
        if !paths.is_empty() {
            return paths;
        }
        let skills = self
            .user_skills()
            .map(|s| (s.name.clone(), s.short_description(60)))
            .collect();
        // Complete only the text before the cursor, so a command typed mid-line works.
        commands::complete(&self.input[..self.byte_pos()], skills, |name| {
            self.arg_candidates(name)
        })
    }

    fn user_skills(&self) -> impl Iterator<Item = &Skill> {
        self.skills.list.iter().filter(|s| is_command(s))
    }

    fn arg_candidates(&self, command: &str) -> Vec<(String, String)> {
        let mark = |current: bool| if current { "current" } else { "" }.to_string();
        match command {
            "think" => self
                .active
                .as_ref()
                .and_then(|a| a.model.think.as_ref())
                .map(|t| {
                    t.levels
                        .keys()
                        .map(|l| (l.clone(), mark(Some(l) == self.think.as_ref())))
                        .collect()
                })
                .unwrap_or_default(),
            "model" => {
                let current = self
                    .active
                    .as_ref()
                    .map(|a| format!("{}/{}", a.provider_name, a.model.id));
                self.config
                    .all_models()
                    .map(|m| {
                        let desc = mark(Some(&m) == current.as_ref());
                        (m, desc)
                    })
                    .collect()
            }
            "map" => vec![("show".into(), "show the map in the sidebar".into())],
            "agents" => vec![("list".into(), "defined and running subagents".into())],
            "resume" => self
                .sessions
                .iter()
                .enumerate()
                .map(|(i, s)| ((i + 1).to_string(), format!("{}  {}", s.age(), s.title)))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn page(&self) -> usize {
        self.log_area.height.saturating_sub(1).max(1) as usize
    }

    fn recall_older(&mut self) {
        match self.recall {
            Some(n) if n + 1 < self.sent.len() => self.show_recalled(n + 1),
            Some(_) => {}
            // Don't clobber text being typed.
            None if self.input.is_empty() && !self.sent.is_empty() => self.show_recalled(0),
            None => {}
        }
    }

    fn recall_newer(&mut self) {
        match self.recall {
            Some(0) => {
                self.recall = None;
                self.input.clear();
                self.cursor = 0;
            }
            Some(n) => self.show_recalled(n - 1),
            None => {}
        }
    }

    fn show_recalled(&mut self, n: usize) {
        self.recall = Some(n);
        self.input = self.sent[self.sent.len() - 1 - n].clone();
        self.cursor = self.input.chars().count();
    }

    fn byte_pos(&self) -> usize {
        self.input
            .char_indices()
            .nth(self.cursor)
            .map_or(self.input.len(), |(i, _)| i)
    }

    /// Notice for a config with an empty model list: no providers at all, or configured
    /// providers whose servers did not report models.
    fn empty_models_notice(config: &Config) -> &str {
        if config.providers.is_empty() {
            NO_PROVIDERS
        } else {
            MODELS_NOT_LOADED
        }
    }

    /// Notice for an action that needs a model: no models at all (see `empty_models_notice`),
    /// or models exist but none is selected (e.g. the configured `default` is not available).
    fn missing_model_notice(&self) -> &str {
        if self.config.providers.values().any(|p| !p.models.is_empty()) {
            NO_MODEL_SELECTED
        } else {
            Self::empty_models_notice(&self.config)
        }
    }

    fn submit(&mut self) {
        let text = std::mem::take(&mut self.input).trim().to_string();
        self.cursor = 0;
        if text.is_empty() {
            return;
        }
        self.recall = None;
        if self.sent.last() != Some(&text) {
            self.sent.push(text.clone());
        }
        self.scroll = 0;
        if text.starts_with('/') {
            self.sidebar.command_entry = false;
            let cmd = commands::parse(&self.expand_pastes(&text));
            if self.is_known_command(&cmd) {
                self.command(cmd);
                return;
            }
            // Unrecognized slash input (e.g. a path like `/home/…`): treat as a regular message.
        }
        if self.active.is_none() {
            self.log
                .push(Entry::Error(self.missing_model_notice().into()));
            self.input = text;
            self.cursor = self.input.chars().count();
            return;
        }
        if self.is_running() {
            self.queued.push_back(text);
            return;
        }
        self.send(text);
    }

    /// The log keeps typed paths and paste previews; the model gets absolute paths and full pastes.
    fn send(&mut self, text: String) {
        let resolved = super::paths::resolve_mentions(&text, self.tools.root());
        let full = self.expand_pastes(&resolved);
        let shown = self.preview_pastes(&text);
        self.send_as(shown, full);
    }

    /// `shown` goes to the log, `text` to the model.
    fn send_as(&mut self, shown: String, text: String) {
        self.push_log(Entry::User(shown.clone()));
        let content = match self.take_notices() {
            Some(notices) => format!("{notices}\n\n{text}"),
            None => text,
        };
        if shown != content {
            self.shown.insert(self.history.len(), shown);
        }
        self.history.push(Message::User(content));
        self.persist(false);
        self.start_run();
    }

    fn send_notices(&mut self) {
        if let Some(notices) = self.take_notices() {
            self.history.push(Message::User(notices));
            self.persist(false);
            self.start_run();
        }
    }

    fn take_notices(&mut self) -> Option<String> {
        if self.notices.is_empty() {
            return None;
        }
        Some(
            self.notices
                .drain(..)
                .map(|n| format!("[automatic notice, not written by the user] {n}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    }

    pub fn on_job(&mut self, report: String) {
        let summary = report.lines().next().unwrap_or_default();
        self.push_log(Entry::Info(format!("job {summary}")));
        self.notices
            .push(format!("Background job exited:\n{report}"));
        if !self.is_running() && !self.context_blocked && self.active.is_some() {
            self.send_notices();
        }
    }

    pub fn has_background(&self) -> bool {
        !self.background_runs.is_empty() || self.running_jobs() > 0
    }

    pub fn running_jobs(&self) -> usize {
        self.tools.running_jobs()
    }

    /// Regenerates the stats pane text while the Stats screen is on display, so it tracks
    /// running metrics instead of the last `/stats` command.
    fn refresh_stats(&mut self) {
        if self.sidebar.screen != Screen::Stats {
            return;
        }
        let mut msg = metrics::summary(&self.metrics);
        if let Some(u) = &self.usage {
            let mut ctx = format!("context: {}", metrics::k(u.used as usize));
            if let Some(w) = u.window.filter(|&w| w > 0) {
                let pct = u.used as u64 * 100 / w as u64;
                ctx += &format!(" / {} ({pct}%)", metrics::k(w as usize));
            }
            if let Some(c) = u.cached {
                ctx += &format!(", cached {}", metrics::k(c as usize));
            }
            msg = format!("{ctx}\n{msg}");
        }
        self.sidebar.update_stats(msg);
    }

    pub fn on_background(&mut self, ev: BackgroundEvent) {
        match ev {
            BackgroundEvent::Started { execution }
                if execution.id.generation == self.executions.generation
                    && execution.background =>
            {
                if self.background_started.insert(execution.id) {
                    self.background_runs.push(BackgroundRun {
                        id: execution.id,
                        label: execution.label,
                        tool: None,
                        started: Instant::now(),
                    });
                }
            }
            BackgroundEvent::Event(ev) => self.child_event(ev, true),
            BackgroundEvent::Finished { id, label, report }
                if id.generation == self.executions.generation
                    && self.background_runs.iter().any(|b| b.id == id) =>
            {
                self.background_runs.retain(|b| b.id != id);
                self.push_log(Entry::Info(format!("agent {label} finished")));
                self.notices
                    .push(format!("Background agent `{label}` finished:\n{report}"));
                if !self.is_running() && !self.context_blocked && self.active.is_some() {
                    self.send_notices();
                }
            }
            _ => {}
        }
    }

    fn child_event(&mut self, ev: AgentEvent, background: bool) {
        match ev {
            AgentEvent::ChildStarted { execution, task }
                if execution.id.generation == self.executions.generation
                    && execution.background == background
                    && (!background
                        || self.background_runs.iter().any(|b| b.id == execution.id)) =>
            {
                self.sidebar.start(execution, task)
            }
            AgentEvent::ChildFinished {
                id,
                outcome,
                truncated,
                explanation,
            } if self.valid_child(id, background) => {
                self.sidebar.finish(id, outcome, truncated, explanation)
            }
            AgentEvent::ChildEvent { id, event } if self.valid_child(id, background) => {
                self.sidebar.event(id, &event);
                match *event {
                    AgentEvent::Approve {
                        name,
                        arguments,
                        agent,
                        reply,
                    } => self.ask(name, arguments, agent, reply, background, Some(id)),
                    AgentEvent::Metrics(stats) => self.push_metrics(*stats),
                    AgentEvent::RequestStarted(stats) => {
                        self.record_request("request_started", *stats)
                    }
                    AgentEvent::Diagnostic(meta) => self.record_diagnostic(meta),
                    AgentEvent::ToolStart { ref name, .. } if background => {
                        if let Some(b) = self.background_runs.iter_mut().find(|b| b.id == id) {
                            b.tool = Some(name.clone());
                        }
                    }
                    ev @ (AgentEvent::ToolStart { .. } | AgentEvent::ToolResult { .. })
                        if !background =>
                    {
                        self.on_agent_event(self.run_id, ev)
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn valid_child(&self, id: ExecutionId, background: bool) -> bool {
        id.generation == self.executions.generation
            && self
                .sidebar
                .get(id)
                .is_some_and(|r| r.state.live() && r.execution.background == background)
    }

    pub fn acknowledge_approval(&mut self, id: u64) {
        if let Some(a) = self
            .approval
            .front_mut()
            .filter(|a| a.presentation_id == id)
        {
            a.presented = true;
        }
    }

    fn restore_editor(&mut self) {
        if self.approval.is_empty()
            && let Some((input, cursor, recall, completion)) = self.parked_editor.take()
        {
            self.input = input;
            self.cursor = cursor;
            self.recall = recall;
            self.completion = completion;
        }
    }

    fn record_diagnostic(&mut self, mut meta: Value) {
        meta["run_id"] = serde_json::json!(self.run_id);
        meta["history_messages"] = serde_json::json!(self.history.len());
        if meta.get("model").is_none() {
            meta["model"] = serde_json::json!(self.model_label());
        }
        let Some(session) = &mut self.session else {
            return;
        };
        if let Err(e) = self.writer.record(session, meta) {
            self.session = None;
            self.push_log(Entry::Error(format!("session not saved: {e}")));
        }
    }

    fn record_request(&mut self, event: &str, mut stats: metrics::Request) {
        if stats.model.is_empty() {
            stats.model = self.model_label();
        }
        self.record_diagnostic(serde_json::json!({
            "event": event, "model": &stats.model, "agent": &stats.agent, "request": &stats
        }));
    }

    fn push_metrics(&mut self, mut stats: metrics::Request) {
        self.record_request("request_finished", stats.clone());
        if stats.model.is_empty() {
            stats.model = self.model_label();
        }
        if let Some(a) = &stats.agent {
            stats.model = format!("{} (agent {a})", stats.model);
        }
        self.metrics.push(stats);
        self.refresh_stats();
    }

    /// Queues an approval, unless the tool was answered with "always".
    fn ask(
        &mut self,
        name: String,
        arguments: String,
        agent: Option<String>,
        reply: oneshot::Sender<Answer>,
        background: bool,
        execution: Option<ExecutionId>,
    ) {
        // In a `/plan` turn a change is asked about even when its tool was answered "always".
        let plan = !background && self.access == Access::Plan && self.tools.is_mutating(&name);
        if self.always.contains(&name) && !plan {
            self.sidebar.approval(execution, false);
            let _ = reply.send(Answer::Yes);
            return;
        }
        if self.parked_editor.is_none() {
            self.parked_editor = Some((
                std::mem::take(&mut self.input),
                self.cursor,
                self.recall.take(),
                self.completion,
            ));
            self.cursor = 0;
            self.completion = 0;
        }
        self.sidebar.approval(execution, true);
        self.approval_serial += 1;
        self.approval.push_back(Approval {
            reply,
            name,
            arguments,
            agent,
            background,
            choice: (!self.sidebar.is_open()).then_some(0),
            presentation_id: self.approval_serial,
            presented: false,
            execution,
        });
    }

    /// Their reports and pending approvals belong to the history being left.
    fn stop_background(&mut self) {
        self.background.cancel();
        self.background_runs.clear();
        self.background_started.clear();
        self.executions.generation += 1;
        self.run_id += 1;
        self.sidebar.reset();
        self.approval.clear();
        self.restore_editor();
    }

    fn start_run(&mut self) {
        self.session_request += 1;
        let Some(run) = self.new_run() else {
            return;
        };
        self.running = Some(tokio::spawn(agent::run(run, self.tx.clone(), self.run_id)));
        self.compacting = false;
        self.phase = (Phase::Waiting, Instant::now());
    }

    fn start_compact(&mut self, focus: Option<String>, automatic: bool) {
        self.session_request += 1;
        let Some(run) = self.new_run() else {
            self.log
                .push(Entry::Error(self.missing_model_notice().into()));
            return;
        };
        self.record_diagnostic(
            serde_json::json!({ "event": "compaction_started", "automatic": automatic }),
        );
        self.running = Some(tokio::spawn(agent::compact(
            run,
            focus,
            self.tx.clone(),
            self.run_id,
        )));
        self.compacting = true;
        self.phase = (Phase::Waiting, Instant::now());
    }

    /// Context fill after the last response, if it crossed `auto_compact`.
    fn auto_compact_due(&self) -> Option<f32> {
        let threshold = self
            .active
            .as_ref()
            .and_then(|a| a.model.auto_compact)
            .or(self.config.auto_compact)?;
        let usage = self.usage.as_ref()?;
        let reserve = self.active.as_ref()?.model.max_tokens.unwrap_or(2048);
        let fill = usage.used as f32 / usage.window?.saturating_sub(reserve).max(1) as f32;
        (fill >= threshold).then_some(fill)
    }

    fn new_run(&mut self) -> Option<Run> {
        let active = self.active.as_ref()?;
        let run = Run {
            executions: self.executions.clone(),
            provider: active.provider.clone(),
            model: active.model.clone(),
            access: self.access,
            history: self.history.clone(),
            token_scale: self.token_scale,
            tools: self.tools.clone(),
            instructions: self.instructions.clone(),
            skills: self.skill_catalog.clone(),
            repo_map: self.repo_map.clone(),
            extra: self.think_patch(),
            agents: Arc::clone(&self.agents),
            sub: None,
            background: Some(Arc::clone(&self.background)),
        };
        self.run_id += 1;
        Some(run)
    }

    fn set_phase(&mut self, phase: Phase) {
        if self.phase.0 != phase {
            self.phase = (phase, Instant::now());
        }
    }

    fn think_patch(&self) -> Option<Value> {
        let level = self.think.as_ref()?;
        self.active
            .as_ref()?
            .model
            .think
            .as_ref()?
            .levels
            .get(level)
            .cloned()
    }

    fn interrupt(&mut self) {
        if std::mem::take(&mut self.session_loading) {
            self.session_request += 1;
        }
        Entry::finish_tools(&mut self.log);
        let old_approval = self.approval.front().map(|a| a.presentation_id);
        self.approval.retain(|a| a.background);
        if old_approval != self.approval.front().map(|a| a.presentation_id) {
            self.input.clear();
            self.cursor = 0;
            self.recall = None;
        }
        self.restore_editor();
        self.log.retain(|e| e.agent().is_none());
        self.sidebar.interrupt_foreground();
        self.access = Access::Full;
        if let Some(h) = self.running.take() {
            h.abort();
            self.record_diagnostic(serde_json::json!({ "event": "cancelled" }));
            // Invalidate events already queued by the aborted run.
            self.run_id += 1;
            self.push_log(Entry::Info("interrupted".into()));
        }
        // A surviving background approval keeps its reason editor. Return queued messages
        // to the parked conversation editor, never concatenate them with a decline reason.
        if !self.queued.is_empty() {
            let mut parts: Vec<String> = self.queued.drain(..).collect();
            if let Some((input, cursor, recall, completion)) = &mut self.parked_editor {
                if !input.is_empty() {
                    parts.push(std::mem::take(input));
                }
                *input = parts.join("\n");
                *cursor = input.chars().count();
                *recall = None;
                *completion = 0;
            } else {
                if !self.input.is_empty() {
                    parts.push(std::mem::take(&mut self.input));
                }
                self.input = parts.join("\n");
                self.cursor = self.input.chars().count();
            }
        }
    }

    /// Declining sends the typed input along as the reason.
    fn answer(&mut self, a: Approval) {
        self.sidebar.approval(a.execution, false);
        let answer = match a.choice {
            Some(0) => Answer::Yes,
            Some(1) => {
                // Parallel subagents may be waiting on the same tool.
                let (same, rest) = std::mem::take(&mut self.approval)
                    .into_iter()
                    .partition(|q| q.name == a.name);
                self.approval = rest;
                for q in same {
                    self.sidebar.approval(q.execution, false);
                    let _ = q.reply.send(Answer::Yes);
                }
                self.always.insert(a.name);
                Answer::Yes
            }
            _ => {
                let reason = std::mem::take(&mut self.input).trim().to_string();
                self.cursor = 0;
                self.recall = None;
                Answer::No((!reason.is_empty()).then_some(reason))
            }
        };
        let _ = a.reply.send(answer);
        self.input.clear();
        self.cursor = 0;
        self.restore_editor();
    }

    /// The directory `/cd <arg>` switches to: one pair of surrounding quotes is stripped and
    /// the target must be an existing directory. Resolution is lexical, like every path in
    /// the tools (`crate::tools::resolve_path`): a leading `~` is the home directory, relative
    /// paths start at the current working directory and `.`/`..` components are removed.
    fn cd_target(&self, arg: &str) -> Result<PathBuf, String> {
        let arg = arg.trim();
        let arg = match arg.len() {
            n if n >= 2 && arg.starts_with('"') && arg.ends_with('"') => &arg[1..n - 1],
            _ => arg,
        };
        if arg.is_empty() {
            return Err("usage: /cd <dir>".into());
        }
        let target =
            crate::tools::resolve_path(self.tools.root(), arg).map_err(|e| e.to_string())?;
        match std::fs::metadata(&target) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("`{}` is not a directory", target.display())),
            Err(e) => return Err(format!("can't change directory: {e}")),
        }
        Ok(target)
    }

    /// Switch the working directory. Like `/clear` — the history is left behind and a fresh
    /// session starts — and the new root's AGENTS.md, subagents, spills, repo map and session
    /// list replace the old ones. Runs already started keep their directories.
    fn reroot(&mut self, target: PathBuf) {
        self.session_request += 1;
        self.record_diagnostic(serde_json::json!({
            "event": "directory_changed",
            "from": self.tools.root(),
            "to": target,
        }));
        self.stop_background();
        self.tools = Arc::new(self.tools.rooted(target.clone()));
        self.instructions = std::fs::read_to_string(target.join("AGENTS.md"))
            .ok()
            .map(Arc::from);
        self.paths = super::paths::Paths::new(target.clone());
        self.location = super::location::Location::new(&target);
        self.agents = Arc::new(Self::discover_agents(&self.config, &target));
        crate::tools::clear_spills(&target);
        self.history.clear();
        self.shown.clear();
        self.session = Some(Session::new(&target));
        self.metrics.clear();
        self.token_scale = 1.0;
        self.context_blocked = false;
        self.usage = None;
        self.sidebar.reset();
        self.log.clear();
        self.reset_map();
        self.refresh_sessions(false);
    }

    fn command(&mut self, cmd: Command) {
        match cmd {
            Command::Model(None) => {
                let current = self
                    .active
                    .as_ref()
                    .map(|a| format!("{}/{}", a.provider_name, a.model.id));
                let list = self
                    .config
                    .all_models()
                    .map(|m| {
                        let mark = if Some(m.clone()) == current { "*" } else { " " };
                        format!("{mark} {m}")
                    })
                    .collect::<Vec<_>>();
                if list.is_empty() {
                    self.log
                        .push(Entry::Info(Self::empty_models_notice(&self.config).into()));
                } else {
                    self.log.push(Entry::Info(list.join("\n")));
                }
            }
            Command::Model(Some(spec)) => match self.config.resolve_model(&spec) {
                Ok((provider, model)) => {
                    self.think = default_think(&model);
                    self.active = Some(Active::new(&self.config, provider, model));
                    self.token_scale = 1.0;
                    self.context_blocked = false;
                    self.usage = None;
                    self.log
                        .push(Entry::Info(format!("model: {}", self.model_label())));
                }
                Err(e) => self.log.push(Entry::Error(e.to_string())),
            },
            Command::Think(arg) => {
                let Some(think) = self.active.as_ref().and_then(|a| a.model.think.as_ref()) else {
                    self.log.push(Entry::Error(
                        "no think levels configured for this model".into(),
                    ));
                    return;
                };
                match arg {
                    None => {
                        let list = think
                            .levels
                            .keys()
                            .map(|l| {
                                let mark = if Some(l) == self.think.as_ref() {
                                    "*"
                                } else {
                                    " "
                                };
                                format!("{mark} {l}")
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.log.push(Entry::Info(list));
                    }
                    Some(level) if think.levels.contains_key(&level) => self.think = Some(level),
                    Some(level) => {
                        let available = think.levels.keys().cloned().collect::<Vec<_>>().join(", ");
                        self.log.push(Entry::Error(format!(
                            "unknown think level `{level}`; available: {available}"
                        )));
                    }
                }
            }
            Command::Map => self.build_map(),
            Command::MapShow => {
                self.sidebar.update_map(self.repo_map_text());
                self.sidebar.open_map();
                self.selection = None;
            }
            Command::Mcp => {
                let pane = McpPane {
                    configured: !self.config.mcp.is_empty(),
                    status: self.mcp.clone(),
                };
                self.sidebar.update_mcp(pane);
                self.sidebar.open_mcp();
                self.selection = None;
            }
            Command::Lsp => {
                self.log.push(Entry::Info(self.tools.lsp_status()));
            }
            Command::Skills => {
                let msg = self.skills_status();
                self.log.push(Entry::Info(msg));
            }
            Command::Agents => {
                self.sidebar.agents();
                self.selection = None;
            }
            Command::AgentsList => {
                let msg = self.agents_status();
                self.log.push(Entry::Info(msg));
            }
            Command::Clear => {
                self.session_request += 1;
                self.interrupt();
                self.record_diagnostic(serde_json::json!({ "event": "session_cleared" }));
                self.stop_background();
                self.history.clear();
                self.shown.clear();
                crate::tools::clear_spills(self.tools.root());
                self.session = Some(Session::new(self.tools.root()));
                self.metrics.clear();
                self.token_scale = 1.0;
                self.context_blocked = false;
                self.usage = None;
                self.sidebar.reset();
                self.log.clear();
                self.reset_map();
            }
            Command::Cd(None) => {
                self.log.push(Entry::Info(format!(
                    "working directory: {}",
                    self.tools.root().display()
                )));
            }
            Command::Cd(Some(arg)) => {
                if self.is_running() {
                    self.log.push(Entry::Error(
                        "a run is active; wait for it or interrupt (Esc)".into(),
                    ));
                    return;
                }
                match self.cd_target(&arg) {
                    Ok(target) => {
                        self.reroot(target);
                        self.log.push(Entry::Info(format!(
                            "working directory: {}",
                            self.tools.root().display()
                        )));
                    }
                    Err(e) => self.log.push(Entry::Error(e)),
                }
            }
            Command::Resume(None) => {
                self.refresh_sessions(true);
            }
            Command::Stats => {
                let mut msg = metrics::summary(&self.metrics);
                if let Some(u) = &self.usage {
                    let mut ctx = format!("context: {}", metrics::k(u.used as usize));
                    if let Some(w) = u.window.filter(|&w| w > 0) {
                        let pct = u.used as u64 * 100 / w as u64;
                        ctx += &format!(" / {} ({pct}%)", metrics::k(w as usize));
                    }
                    if let Some(c) = u.cached {
                        ctx += &format!(", cached {}", metrics::k(c as usize));
                    }
                    msg = format!("{ctx}\n{msg}");
                }
                self.sidebar.update_stats(msg);
                self.sidebar.open_stats();
                self.selection = None;
            }
            Command::Resume(Some(arg)) => {
                let picked = arg.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
                if self.is_running() {
                    self.log.push(Entry::Error(
                        "a run is active; wait for it or interrupt (Esc)".into(),
                    ));
                } else if let Some(index) = picked {
                    self.resume_index(index);
                } else {
                    self.log.push(Entry::Error(format!(
                        "no session `{arg}`; /resume lists them"
                    )));
                }
            }
            Command::Compact(focus) => {
                if self.is_running() {
                    self.log.push(Entry::Error(
                        "a run is active; wait for it or interrupt (Esc)".into(),
                    ));
                } else if self.history.is_empty() {
                    self.log.push(Entry::Info("nothing to compact".into()));
                } else {
                    self.start_compact(focus, false);
                }
            }
            Command::Help => self.log.push(Entry::Info(commands::HELP.into())),
            Command::Quit => self.quit = true,
            Command::Other { name, arg } => {
                let skills = Arc::clone(&self.skills);
                match skills.get(&name).filter(|s| is_command(s)) {
                    Some(skill) => self.invoke_skill(skill, arg),
                    None => {
                        let name = match arg {
                            Some(a) => format!("{name} {a}"),
                            None => name,
                        };
                        self.log
                            .push(Entry::Error(format!("unknown command /{name}; /help")))
                    }
                }
            }
        }
    }

    pub fn on_agent_event(&mut self, run_id: u64, ev: AgentEvent) {
        if run_id != self.run_id {
            return;
        }
        match ev {
            ev @ (AgentEvent::ChildStarted { .. }
            | AgentEvent::ChildEvent { .. }
            | AgentEvent::ChildFinished { .. }) => self.child_event(ev, false),
            AgentEvent::RetryFinished { .. } => {}
            AgentEvent::TextDelta(t) => {
                self.set_phase(Phase::Writing);
                if self.compacting {
                    match self.log.last_mut() {
                        Some(Entry::CompactSummary(s)) => s.push_str(&t),
                        _ => self.push_log(Entry::CompactSummary(t)),
                    }
                } else {
                    match self.log.last_mut() {
                        Some(Entry::Assistant(s)) => s.push_str(&t),
                        _ => self.push_log(Entry::Assistant(t)),
                    }
                }
            }
            AgentEvent::Thinking => self.set_phase(Phase::Thinking),
            AgentEvent::ToolStart {
                name,
                arguments,
                agent,
            } => {
                self.set_phase(Phase::Running(match &agent {
                    Some(a) => format!("{a}: {name}"),
                    None => name.clone(),
                }));
                if let Some(a) = &agent {
                    self.log.retain(|e| e.agent() != Some(a));
                }
                self.push_log(Entry::Tool {
                    name,
                    arguments,
                    agent,
                    status: ToolStatus::Running,
                })
            }
            // Successful tool output is noise in the log; only errors are shown.
            AgentEvent::ToolResult {
                output,
                is_error,
                agent,
            } => {
                Entry::finish_tool(&mut self.log, agent.as_deref());
                self.set_phase(match &agent {
                    Some(a) => Phase::Running(a.clone()),
                    None => Phase::Waiting,
                });
                if agent.is_none() {
                    self.log.retain(|e| e.agent().is_none());
                }
                if is_error {
                    self.push_log(Entry::ToolOutput {
                        text: output,
                        is_error,
                        agent,
                    })
                }
            }
            AgentEvent::Commit { messages } => {
                self.history.extend(messages);
                self.persist(false);
            }
            AgentEvent::Compacted(messages) => {
                self.reset_map();
                self.history = messages;
                self.shown.clear();
                self.persist(true);
                self.context_blocked = false;
                self.usage = None;
                self.record_diagnostic(serde_json::json!({ "event": "compacted" }));
                self.push_log(Entry::Info(
                    "history compacted; send a message to continue".into(),
                ));
            }
            AgentEvent::Usage {
                used,
                window,
                cached,
                scale,
            } => {
                self.token_scale = scale;
                self.usage = Some(ContextUsage {
                    used,
                    window,
                    cached,
                });
                self.refresh_stats();
            }
            AgentEvent::RequestStarted(stats) => self.record_request("request_started", *stats),
            AgentEvent::Diagnostic(meta) => self.record_diagnostic(meta),
            AgentEvent::ReasoningPruned {
                estimated_tokens,
                before,
            } => {
                for message in self.history.iter_mut().take(before) {
                    if let Message::Assistant { reasoning, .. } = message {
                        reasoning.clear();
                    }
                }
                self.record_diagnostic(serde_json::json!({
                    "event": "reasoning_pruned", "estimated_tokens": estimated_tokens
                }));
                self.push_log(Entry::Info(format!(
                    "Context: released about {estimated_tokens} tokens of earlier reasoning; latest reasoning in the current turn and all messages/tool results kept."
                )));
            }
            AgentEvent::ContextFull {
                prompt,
                reserve,
                window,
            } => {
                self.context_blocked = true;
                self.record_diagnostic(serde_json::json!({ "event": "context_full", "prompt_tokens": prompt, "output_reserve": reserve, "context_window": window }));
            }
            AgentEvent::Metrics(stats) => self.push_metrics(*stats),
            AgentEvent::Approve {
                name,
                arguments,
                agent,
                reply,
            } => self.ask(name, arguments, agent, reply, false, None),
            AgentEvent::Retrying { reason, delay, .. } => self.set_phase(Phase::Retrying {
                reason,
                until: Instant::now() + delay,
            }),
            AgentEvent::Error(e) => {
                self.record_diagnostic(serde_json::json!({ "event": "error", "error": e }));
                self.push_log(Entry::Error(e));
            }
            AgentEvent::Finished => {
                Entry::finish_tools(&mut self.log);
                self.running = None;
                self.access = Access::Full;
                self.location.refresh();

                if self.context_blocked {
                    self.compacting = false;
                    return;
                }
                if !self.compacting
                    && self.auto_compact_due().is_none()
                    && let Some(usage) = &self.usage
                    && let Some(window) = usage.window
                {
                    let reserve = self
                        .active
                        .as_ref()
                        .and_then(|a| a.model.max_tokens)
                        .unwrap_or(2048);
                    if usage.used.saturating_add(reserve) as u64 * 10 >= window as u64 * 9 {
                        self.push_log(Entry::Info(format!(
                            "Context: {} used + {reserve} reserved for the next answer / {window}. Use /compact or /clear before continuing.", usage.used
                        )));
                    }
                }
                // Queued messages and notices wait for the compaction's own `Finished`.
                if !std::mem::take(&mut self.compacting)
                    && let Some(fill) = self.auto_compact_due()
                {
                    self.push_log(Entry::Info(format!(
                        "context {:.0}% full, compacting",
                        fill * 100.0
                    )));
                    self.start_compact(None, true);
                } else if !self.queued.is_empty() {
                    let next = self.queued.drain(..).collect::<Vec<_>>().join("\n\n");
                    self.send(next);
                } else if !self.notices.is_empty() {
                    // Without an entry of its own the new turn's text would extend the last answer.
                    self.push_log(Entry::Info("sending background reports".into()));
                    self.send_notices();
                }
            }
        }
    }

    pub fn on_mcp(&mut self, servers: mcp::Connected) {
        let status: Vec<_> = servers
            .into_iter()
            .map(|(name, res)| match res {
                Ok(tools) => {
                    let mut specs: Vec<_> = tools.iter().map(|t| t.spec()).collect();
                    specs.sort_by(|a, b| a.name.cmp(&b.name));
                    self.tools.add_mcp(tools);
                    (name, Ok(specs))
                }
                Err(e) => (name, Err(format!("{e:#}"))),
            })
            .collect();
        let total = status.len();
        let ok = status.iter().filter(|(_, r)| r.is_ok()).count();
        let tools: usize = status
            .iter()
            .filter_map(|(_, r)| r.as_ref().ok())
            .map(Vec::len)
            .sum();
        self.mcp = Some(status);
        self.sidebar.update_mcp(McpPane {
            configured: !self.config.mcp.is_empty(),
            status: self.mcp.clone(),
        });
        if total == 0 {
            return;
        }
        if ok == total {
            self.notify(FlashKind::Info, format!("mcp: {total} · {tools} tools"));
        } else {
            self.notify(
                FlashKind::Error,
                format!("mcp: {ok}/{total} · {tools} tools ✗"),
            );
        }
    }

    fn reset_map(&mut self) {
        self.repo_map = None;
        self.build_map();
    }

    fn build_map(&mut self) {
        self.map_generation += 1;
        let generation = self.map_generation;
        let root = self.tools.root().to_path_buf();
        let tx = self.map_tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send((generation, repomap::build(&root)));
        });
    }

    pub fn on_repo_map(&mut self, generation: u64, map: Option<repomap::RepoMap>) {
        if generation != self.map_generation {
            return;
        }
        let msg = match &map {
            Some(m) => format!("map: {} files", m.files),
            None => "map: no files".into(),
        };
        self.repo_map = map.map(|m| Arc::from(m.text));
        if self.sidebar.screen == Screen::Map {
            self.sidebar.update_map(self.repo_map_text());
        }
        self.notify(FlashKind::Info, msg);
    }

    fn repo_map_text(&self) -> String {
        match &self.repo_map {
            Some(m) => m.to_string(),
            None => "repo map: none".into(),
        }
    }

    pub fn notify(&mut self, kind: FlashKind, text: impl Into<String>) {
        if self.flashes.is_empty() {
            self.flash_at = Instant::now();
        }
        self.flashes.push_back(Flash {
            text: text.into(),
            kind,
        });
    }

    pub fn flash(&self) -> Option<&Flash> {
        self.flashes.front()
    }

    pub fn on_tick(&mut self, now: Instant) {
        if !self.flashes.is_empty() && now.saturating_duration_since(self.flash_at) >= FLASH_TTL {
            self.flashes.pop_front();
            self.flash_at = now;
        }
    }

    fn invoke_skill(&mut self, skill: &Skill, arg: Option<String>) {
        if self.active.is_none() {
            self.log
                .push(Entry::Error(self.missing_model_notice().into()));
            return;
        }
        if self.is_running() {
            self.log.push(Entry::Error(
                "a run is active; wait for it or interrupt (Esc)".into(),
            ));
            return;
        }
        let body = match skill.body() {
            Ok(b) => b,
            Err(e) => {
                self.log.push(Entry::Error(format!("{e:#}")));
                return;
            }
        };
        let mut text = format!("[skill `{}` invoked by the user]\n\n{body}", skill.name);
        let mut shown = format!("/{}", skill.name);
        if let Some(a) = arg {
            // Resolve @path mentions in the arguments like `send` does for messages.
            text.push_str(&format!(
                "\n\nArguments: {}",
                super::paths::resolve_mentions(&a, self.tools.root())
            ));
            shown.push_str(&format!(" {a}"));
        }
        self.access = if skill.read_only {
            Access::Plan
        } else {
            Access::Full
        };
        self.send_as(shown, text);
    }

    fn skills_status(&self) -> String {
        let mut lines: Vec<String> = self
            .skills
            .list
            .iter()
            .map(|s| {
                let mut flags = Vec::new();
                if !s.model_invocable {
                    flags.push("user only".to_string());
                }
                if !s.user_invocable {
                    flags.push("model only".to_string());
                } else if commands::is_builtin(&s.name) {
                    flags.push(format!("/{} is built in", s.name));
                }
                let flags = match flags.is_empty() {
                    true => String::new(),
                    false => format!(" ({})", flags.join(", ")),
                };
                format!(
                    "{}{flags}: {}\n  {}",
                    s.name,
                    s.short_description(100),
                    match s.builtin {
                        Some(_) => "built in".to_string(),
                        None => s.dir.display().to_string(),
                    }
                )
            })
            .collect();
        if lines.is_empty() {
            lines.push("skills: none found".into());
        }
        lines.extend(self.skills.warnings.iter().map(|w| format!("! {w}")));
        lines.join("\n")
    }

    fn agents_status(&self) -> String {
        let root = self.tools.root();
        let home = dirs::home_dir();
        let mut blocks: Vec<String> = self
            .agents
            .list
            .iter()
            .map(|a| {
                let p = &a.path;
                let place = match (
                    p.strip_prefix(root),
                    home.as_ref().map(|h| p.strip_prefix(h)),
                ) {
                    (Ok(rel), _) => rel.display().to_string(),
                    (_, Some(Ok(rel))) => format!("~/{}", rel.display()),
                    _ => p.display().to_string(),
                };
                let model = a.target.as_ref().map_or("caller's model", |t| &t.label);
                let mut settings = vec![format!("model: {model}")];
                if let Some(t) = &a.think {
                    settings.push(format!("think: {t}"));
                }
                settings.push(match &a.tools {
                    Some(t) => format!("tools: {}", t.join(", ")),
                    None => "tools: all".into(),
                });
                format!(
                    "{} · {place}\n  {}\n  {}",
                    a.name,
                    clip(&a.short_description(), 100),
                    settings.join(" · ")
                )
            })
            .collect();
        if blocks.is_empty() {
            blocks.push("agents: none".into());
        }
        if self.sidebar.records.iter().any(|r| r.state.live()) {
            let running: Vec<&str> = self
                .sidebar
                .records
                .iter()
                .filter(|r| r.state.live())
                .map(|r| r.execution.label.as_str())
                .collect();
            blocks.insert(0, format!("running: {}", running.join(", ")));
        }
        let mut out = blocks.join("\n\n");
        for w in &self.agents.warnings {
            out.push_str(&format!("\n! {w}"));
        }
        out
    }

    fn push_log(&mut self, entry: Entry) {
        self.log.push(entry);
    }
}

/// With the kitty protocol a shortcut typed in a non-Latin layout arrives as that layout's char
/// (Ctrl+с, not Ctrl+c), and crossterm drops the base-layout key, so map Russian ЙЦУКЕН back.
fn latin_shortcut(mut key: KeyEvent) -> KeyEvent {
    const RU: &str = "йцукенгшщзфывапролдячсмитьбю";
    const EN: &str = "qwertyuiopasdfghjklzxcvbnm,.";
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && let KeyCode::Char(c) = key.code
        && let Some(i) = RU
            .chars()
            .position(|r| r == c.to_lowercase().next().unwrap_or(c))
    {
        key.code = KeyCode::Char(EN.as_bytes()[i] as char);
    }
    key
}

#[cfg(test)]
mod path_tests {
    use super::*;

    fn key(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn test_app(name: &str) -> (App, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("xarness-sidebar-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        (
            App::new(
                serde_json::from_str("{}").unwrap(),
                ToolRegistry::new(root.clone(), skills.clone()),
                skills,
                tx,
                bg,
                map,
                false,
            )
            .unwrap(),
            root,
        )
    }

    fn child(app: &mut App, label: &str, background: bool) -> ExecutionId {
        let execution = app.executions.allocate(label.into(), background);
        let id = execution.id;
        if background {
            app.on_background(BackgroundEvent::Started {
                execution: execution.clone(),
            });
        }
        let event = AgentEvent::ChildStarted {
            execution,
            task: "inspect the whole task".into(),
        };
        if background {
            app.on_background(BackgroundEvent::Event(event));
        } else {
            app.on_agent_event(app.run_id, event);
        }
        id
    }

    fn present(app: &mut App, width: u16, height: u16) -> (ratatui::buffer::Buffer, Option<u64>) {
        use ratatui::{Terminal, backend::TestBackend};
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut id = None;
        terminal
            .draw(|f| {
                id = super::super::ui::draw(f, app, Instant::now());
            })
            .unwrap();
        (terminal.backend().buffer().clone(), id)
    }

    #[tokio::test]
    async fn inspection_owns_keys_paste_and_scroll_without_model_messages() {
        let (mut app, root) = test_app("input");
        app.log.push(Entry::Info("conversation\n".repeat(100)));
        assert!(!app.sidebar.is_open());
        key(&mut app, KeyCode::Char('o'));
        assert_eq!(app.input, "o");
        app.input = "/agents".into();
        app.cursor = app.input.chars().count();
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.sidebar.screen, Screen::AgentList);
        assert!(app.history.is_empty());
        let a = child(&mut app, "worker", false);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.sidebar.screen, Screen::AgentOutput(a));
        app.on_agent_event(
            app.run_id,
            AgentEvent::ChildEvent {
                id: a,
                event: Box::new(AgentEvent::TextDelta("line\n\n".repeat(100))),
            },
        );
        present(&mut app, 120, 35);
        let main_top = app.main_view.top;
        key(&mut app, KeyCode::PageUp);
        let output_top = app.sidebar.get(a).unwrap().viewport.top;
        key(&mut app, KeyCode::Char('x'));
        app.on_term_event(Event::Paste("unrelated\nmessage".into()));
        key(&mut app, KeyCode::Enter);
        assert!(app.input.is_empty());
        assert!(app.history.is_empty());
        assert_eq!(app.main_view.top, main_top);
        let side_point = app.sidebar.area;
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: side_point.x,
            row: side_point.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.sidebar.get(a).unwrap().viewport.top < output_top);
        let before = app.sidebar.get(a).unwrap().viewport.top;
        app.on_agent_event(
            app.run_id,
            AgentEvent::ChildEvent {
                id: a,
                event: Box::new(AgentEvent::TextDelta("more\n\n".repeat(10))),
            },
        );
        present(&mut app, 120, 35);
        assert_eq!(app.sidebar.get(a).unwrap().viewport.top, before);
        assert!(app.sidebar.get(a).unwrap().viewport.unseen > 0);
        key(&mut app, KeyCode::Char('/'));
        for ch in "mcp".chars() {
            key(&mut app, KeyCode::Char(ch));
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.sidebar.screen, Screen::Mcp);
        app.on_agent_event(
            app.run_id,
            AgentEvent::ChildFinished {
                id: a,
                outcome: agent::TerminalOutcome::Completed,
                truncated: false,
                explanation: None,
            },
        );
        key(&mut app, KeyCode::Char('/'));
        for ch in "agents".chars() {
            key(&mut app, KeyCode::Char(ch));
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.sidebar.screen, Screen::AgentOutput(a));
        assert_eq!(app.sidebar.get(a).unwrap().viewport.top, before);
        key(&mut app, KeyCode::Char('/'));
        key(&mut app, KeyCode::Char('h'));
        key(&mut app, KeyCode::Esc);
        assert!(!app.sidebar.is_open());
        assert_eq!(app.input, "/h");
        assert!(app.sidebar.records.is_empty());
        assert!(app.history.is_empty());
        assert!(app.queued.is_empty());
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn approvals_require_a_presented_frame_and_deliberate_choice_restore_command() {
        let (mut app, root) = test_app("approval");
        let a = child(&mut app, "worker", false);
        app.command(Command::Agents);
        key(&mut app, KeyCode::Char('/'));
        key(&mut app, KeyCode::Char('m'));
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        app.ask(
            "run".into(),
            "{}".into(),
            Some("worker".into()),
            tx1,
            false,
            Some(a),
        );
        app.ask("write_file".into(), "{}".into(), None, tx2, false, None);
        let first = app.approval().unwrap().presentation_id;
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.approval().unwrap().choice, None);
        let (_, drawn) = present(&mut app, 120, 35);
        assert_eq!(drawn, Some(first));
        // Drawing in memory alone cannot arm the approval.
        assert!(!app.approval().unwrap().presented);
        app.acknowledge_approval(first + 1);
        assert!(!app.approval().unwrap().presented);
        app.acknowledge_approval(first);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.approval.len(), 2);
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Enter);
        assert!(matches!(rx1.await.unwrap(), Answer::Yes));
        assert_eq!(
            app.sidebar.get(a).unwrap().state,
            super::super::sidebar::State::Running
        );
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.approval.len(), 1);
        let second = app.approval().unwrap().presentation_id;
        app.acknowledge_approval(first);
        assert!(!app.approval().unwrap().presented);
        present(&mut app, 80, 24);
        app.acknowledge_approval(second);
        key(&mut app, KeyCode::Left);
        for ch in "try another path".chars() {
            key(&mut app, KeyCode::Char(ch));
        }
        key(&mut app, KeyCode::Enter);
        assert!(matches!(rx2.await.unwrap(), Answer::No(Some(s)) if s == "try another path"));
        assert_eq!(app.input, "/m");
        assert_eq!(app.cursor, 2);
        assert!(app.sent.is_empty());
        assert!(app.sidebar.command_entry);
        assert!(app.sidebar.is_open());
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn automatic_and_session_allow_release_waiting_execution_states() {
        let (mut app, root) = test_app("allow");
        let a = child(&mut app, "a", false);
        let b = child(&mut app, "b", true);
        app.command(Command::Agents);
        let (ta, ra) = oneshot::channel();
        let (tb, rb) = oneshot::channel();
        app.ask(
            "run".into(),
            "{}".into(),
            Some("a".into()),
            ta,
            false,
            Some(a),
        );
        app.ask(
            "run".into(),
            "{}".into(),
            Some("b".into()),
            tb,
            true,
            Some(b),
        );
        let id = app.approval().unwrap().presentation_id;
        present(&mut app, 100, 30);
        app.acknowledge_approval(id);
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Enter);
        assert!(matches!(ra.await.unwrap(), Answer::Yes));
        assert!(matches!(rb.await.unwrap(), Answer::Yes));
        for id in [a, b] {
            assert_eq!(
                app.sidebar.get(id).unwrap().state,
                super::super::sidebar::State::Running
            );
        }
        let (tx, rx) = oneshot::channel();
        app.ask(
            "run".into(),
            "{}".into(),
            Some("a".into()),
            tx,
            false,
            Some(a),
        );
        assert!(matches!(rx.await.unwrap(), Answer::Yes));
        assert!(app.approval.is_empty());
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn reset_rejects_all_departing_session_events_but_interrupt_keeps_background() {
        let (mut app, root) = test_app("reset");
        let foreground = child(&mut app, "fg", false);
        let background = child(&mut app, "bg", true);
        let old_scope = app.executions.clone();
        let old_run = app.run_id;
        app.command(Command::Agents);
        app.sidebar.open(foreground);
        app.sidebar.open(background);
        app.running = Some(tokio::spawn(std::future::pending()));
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            app.sidebar.get(foreground).unwrap().state,
            super::super::sidebar::State::Terminal(agent::TerminalOutcome::Interrupted)
        );
        assert!(app.sidebar.get(background).unwrap().state.live());
        assert_eq!(app.background_runs.len(), 1);
        let before_clear = app.run_id;
        app.command(Command::Clear);
        app.on_agent_event(
            before_clear,
            AgentEvent::Commit {
                messages: vec![Message::User("stale commit".into())],
            },
        );
        let generation = app.executions.generation;
        let late = old_scope.allocate("queued-start".into(), true);
        app.on_background(BackgroundEvent::Started {
            execution: late.clone(),
        });
        app.on_background(BackgroundEvent::Event(AgentEvent::ChildStarted {
            execution: late.clone(),
            task: "old".into(),
        }));
        let (tx, mut rx) = oneshot::channel();
        for event in [
            AgentEvent::TextDelta("old".into()),
            AgentEvent::ToolResult {
                output: "old".into(),
                is_error: false,
                agent: Some("bg".into()),
            },
            AgentEvent::Approve {
                name: "run".into(),
                arguments: "{}".into(),
                agent: Some("bg".into()),
                reply: tx,
            },
        ] {
            app.on_background(BackgroundEvent::Event(AgentEvent::ChildEvent {
                id: background,
                event: Box::new(event),
            }));
        }
        app.on_background(BackgroundEvent::Event(AgentEvent::ChildFinished {
            id: background,
            outcome: agent::TerminalOutcome::Completed,
            truncated: false,
            explanation: None,
        }));
        app.on_background(BackgroundEvent::Finished {
            id: background,
            label: "bg".into(),
            report: "stale report".into(),
        });
        app.on_agent_event(
            old_run,
            AgentEvent::ChildStarted {
                execution: old_scope.allocate("fg".into(), false),
                task: "old".into(),
            },
        );
        assert!(rx.try_recv().is_err());
        assert!(app.approval.is_empty());
        assert!(app.sidebar.records.is_empty());
        assert!(app.background_runs.is_empty());
        assert!(app.notices.is_empty());
        assert!(app.history.is_empty());
        app.loaded_session(Err(std::io::Error::other("failed resume")));
        assert_eq!(app.executions.generation, generation);
        app.loaded_session(Ok((Session::new(&root), Vec::new(), Shown::default())));
        assert!(app.executions.generation > generation);
        app.on_background(BackgroundEvent::Started { execution: late });
        assert!(app.background_runs.is_empty());
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sidebar_geometry_and_clicks_follow_wide_narrow_and_short_layouts() {
        let (mut app, root) = test_app("geometry");
        let a = child(&mut app, &"long-label".repeat(20), false);
        let b = child(&mut app, "second", false);
        app.command(Command::Agents);
        let (buf, _) = present(&mut app, 120, 35);
        let text = buf.content.iter().map(|c| c.symbol()).collect::<String>();
        assert!(text.contains("Esc close"));
        assert!(app.sidebar.area.x > app.log_area.x);
        assert_eq!(app.sidebar.hits.len(), 2);
        let hit = app.sidebar.hits.iter().find(|(_, id)| *id == a).unwrap().0;
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.x,
            row: hit.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.sidebar.screen, Screen::AgentOutput(a));
        app.on_agent_event(
            app.run_id,
            AgentEvent::ChildFinished {
                id: a,
                outcome: agent::TerminalOutcome::Completed,
                truncated: true,
                explanation: Some("cut off".into()),
            },
        );
        let (buf, _) = present(&mut app, 90, 40);
        assert!(app.sidebar.area.y > app.log_area.y);
        let text = buf.content.iter().map(|c| c.symbol()).collect::<String>();
        assert!(text.contains("Esc close"));
        key(&mut app, KeyCode::Left);
        assert_eq!(app.sidebar.screen, Screen::AgentList);
        assert_eq!(app.sidebar.selected, Some(a));
        key(&mut app, KeyCode::Home);
        assert_eq!(app.sidebar.selected, Some(b));
        for (width, height) in [(12, 4), (1, 1), (80, 24)] {
            present(&mut app, width, height);
        }
        app.command(Command::Mcp);
        let (buf, _) = present(&mut app, 120, 35);
        let text = buf.content.iter().map(|c| c.symbol()).collect::<String>();
        assert!(text.contains("mcp:") || text.contains("MCP"));
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn interrupt_returns_queue_to_parked_editor_without_mixing_approval_reasons() {
        let (mut app, root) = test_app("interrupt-approval");
        let a = child(&mut app, "foreground", false);
        let b = child(&mut app, "background", true);
        app.command(Command::Agents);
        app.sidebar.open(a);
        app.sidebar.open(b);
        key(&mut app, KeyCode::Char('/'));
        key(&mut app, KeyCode::Char('m'));
        let (fg, fg_reply) = oneshot::channel();
        let (bg, bg_reply) = oneshot::channel();
        app.ask(
            "run".into(),
            "{}".into(),
            Some("foreground".into()),
            fg,
            false,
            Some(a),
        );
        app.ask(
            "run".into(),
            "{}".into(),
            Some("background".into()),
            bg,
            true,
            Some(b),
        );
        app.input = "foreground decline reason".into();
        app.cursor = app.input.chars().count();
        app.queued.push_back("queued task".into());
        app.running = Some(tokio::spawn(std::future::pending()));
        key(&mut app, KeyCode::Esc);
        assert!(fg_reply.await.is_err());
        assert_eq!(app.approval.len(), 1);
        assert!(app.input.is_empty());
        assert_eq!(app.parked_editor.as_ref().unwrap().0, "queued task\n/m");
        assert_eq!(
            app.sidebar.get(a).unwrap().state,
            super::super::sidebar::State::Terminal(agent::TerminalOutcome::Interrupted)
        );
        assert_eq!(
            app.sidebar.get(b).unwrap().state,
            super::super::sidebar::State::AwaitingApproval
        );
        let (_, presented) = present(&mut app, 120, 35);
        app.acknowledge_approval(presented.unwrap());
        key(&mut app, KeyCode::Left);
        app.on_term_event(Event::Paste("background decline reason".into()));
        key(&mut app, KeyCode::Enter);
        assert!(
            matches!(bg_reply.await.unwrap(), Answer::No(Some(s)) if s == "background decline reason")
        );
        assert_eq!(
            app.sidebar.get(b).unwrap().state,
            super::super::sidebar::State::Running
        );
        assert_eq!(app.input, "queued task\n/m");
        assert!(app.history.is_empty());
        assert!(app.queued.is_empty());
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn background_report_survives_uninspected_completion_and_is_delivered_once() {
        let (mut app, root) = test_app("report");
        let id = child(&mut app, "background", true);
        app.running = Some(tokio::spawn(std::future::pending()));
        app.on_background(BackgroundEvent::Event(AgentEvent::ChildFinished {
            id,
            outcome: agent::TerminalOutcome::Completed,
            truncated: false,
            explanation: None,
        }));
        assert!(app.sidebar.get(id).is_none());
        assert_eq!(app.background_runs.len(), 1);
        for _ in 0..2 {
            app.on_background(BackgroundEvent::Finished {
                id,
                label: "background".into(),
                report: "single report".into(),
            });
        }
        assert_eq!(app.notices.len(), 1);
        assert!(app.history.is_empty());
        assert!(app.background_runs.is_empty());
        app.interrupt();
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn mcp_projects_existing_pending_disabled_error_and_tool_information_only() {
        let (mut app, root) = test_app("mcp");
        let initial_log = app.log.prepare(80).text.to_string();
        app.command(Command::Mcp);
        assert_eq!(
            app.sidebar.mcp.prepare(80).text.to_string().trim(),
            "○ no servers configured"
        );
        app.config.mcp =
            serde_json::from_value(serde_json::json!({"fixture":{"command":"unused"}})).unwrap();
        app.command(Command::Mcp);
        assert!(
            app.sidebar
                .mcp
                .prepare(80)
                .text
                .to_string()
                .contains("connecting")
        );
        app.on_mcp(Vec::new());
        assert!(
            app.sidebar
                .mcp
                .prepare(80)
                .text
                .to_string()
                .contains("all servers disabled")
        );
        app.on_mcp(vec![(
            "fixture".into(),
            Err(anyhow::anyhow!("fixture error")),
        )]);
        let text = app.sidebar.mcp.prepare(80).text.to_string();
        assert!(text.contains("fixture ✗ failed"), "{text}");
        assert!(text.contains("fixture error"), "{text}");
        app.mcp = Some(vec![
            ("zero".into(), Ok(Vec::new())),
            (
                "populated".into(),
                Ok(vec![ToolSpec {
                    name: "server__tool".into(),
                    description: "full description".into(),
                    parameters: serde_json::json!({}),
                }]),
            ),
        ]);
        app.command(Command::Mcp);
        let text = app.sidebar.mcp.prepare(80).text.to_string();
        assert!(text.contains("zero ✓ 0 tools"), "{text}");
        assert!(text.contains("server__tool"));
        assert!(text.contains("full description"));
        app.command(Command::Agents);
        app.command(Command::Mcp);
        assert_eq!(app.sidebar.mcp.prepare(80).text.to_string(), text);
        assert!(app.history.is_empty());
        assert_eq!(app.log.prepare(80).text.to_string(), initial_log);
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn long_selection_copy_uses_logical_rows_and_tiny_resize_preserves_main_anchor() {
        let (mut app, root) = test_app("long-main");
        app.log.clear();
        app.log.push(Entry::Info(
            (0..70000).map(|i| format!("row-{i}\n")).collect(),
        ));
        let selection = Selection {
            anchor: (65536, 0),
            head: (65538, 11),
            dragged: true,
        };
        let copied = super::super::ui::selected_text(&mut app.log.prepare(30), 30, selection);
        assert_eq!(copied, "row-65536\nrow-65537\nrow-65538");
        present(&mut app, 120, 35);
        key(&mut app, KeyCode::PageUp);
        present(&mut app, 120, 35);
        let top = app.main_view.top;
        present(&mut app, 0, 0);
        present(&mut app, 120, 35);
        assert_eq!(app.main_view.top, top);
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn sidebar_map_drag_selection_yields_the_text() {
        let (mut app, root) = test_app("map-drag");
        app.repo_map =
            Some("src/lib.rs (3 lines)\n  fn alpha() {}\n  fn beta(x: usize) -> usize\n".into());
        app.command(Command::MapShow);
        present(&mut app, 120, 35);
        let area = app.sidebar.area;
        assert!(!area.is_empty());
        let mouse = |kind| MouseEvent {
            kind,
            column: area.x + 2,
            row: area.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
        assert!(app.sidebar.selection.is_some());
        app.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left)));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
        assert!(app.copy);
        let text = app
            .sidebar
            .selection_text(app.sidebar.selection.unwrap())
            .unwrap();
        assert!(!text.is_empty());
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn flush_session(app: &mut App) {
        app.writer.flush().await.unwrap();
        while let Ok(event) = app.writer.events.try_recv() {
            app.on_session(event);
        }
    }

    #[tokio::test]
    async fn sending_resolves_paths_and_preserves_shown_text() {
        let base = std::env::temp_dir().join(format!("xarness-send-paths-{}", std::process::id()));
        let root = base.join("parent/project");
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            serde_json::from_str("{}").unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        // Resolving input must not rewrite the contents of a stored paste.
        app.pastes.push("literal @../../in-paste.rs".into());
        app.send(format!("Прочти @../../file.rs\n{}", app.paste_label(0)));
        let shown = "Прочти @../../file.rs\nliteral @../../in-paste.rs";
        let expected = format!(
            "Прочти {}\nliteral @../../in-paste.rs",
            base.join("file.rs").display()
        );
        assert!(matches!(&app.history[0], Message::User(text) if text == &expected));
        assert_eq!(app.shown[&0], shown);
        assert!(matches!(app.log.last_mut(), Some(Entry::User(text)) if text == shown));

        flush_session(&mut app).await;
        let saved = session::list(&root);
        let (_, history, shown) = Session::open(saved[0].path.clone()).unwrap();
        assert!(matches!(&history[0], Message::User(text) if text == &expected));
        assert_eq!(shown, app.shown);

        app.history.clear();
        app.shown.clear();
        app.log.clear();
        app.resume_index(0);
        flush_session(&mut app).await;
        assert!(matches!(&app.history[0], Message::User(text) if text == &expected));
        assert_eq!(app.shown, shown);
        let displayed = app.log.prepare(120).text.to_string();
        assert!(displayed.contains("@../../file.rs"));
        assert!(!displayed.contains(&base.join("file.rs").display().to_string()));
        app.resume_index(0);
        assert!(app.session_loading);
        app.command(Command::Clear);
        let fresh_session = app.session.as_ref().unwrap().path().to_path_buf();
        flush_session(&mut app).await;
        assert!(
            app.history.is_empty(),
            "a stale resume replaced the cleared history"
        );
        assert!(!app.is_running());
        assert_eq!(app.session.as_ref().unwrap().path(), fresh_session);
        assert_ne!(fresh_session, saved[0].path);
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn session_reasoning_survives_runs_and_interrupts_but_pruning_and_resume_clear_it() {
        use crate::domain::message::ToolCall;

        let root =
            std::env::temp_dir().join(format!("xarness-reasoning-ui-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            serde_json::from_value(serde_json::json!({
                "providers": { "test": {
                    "base_url": "http://127.0.0.1:1/v1",
                    "models": [{ "id": "test", "context_window": 128_000 }]
                } }
            }))
            .unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        app.history.push(Message::User("task".into()));
        app.on_agent_event(
            app.run_id,
            AgentEvent::Commit {
                messages: vec![
                    Message::Assistant {
                        content: "inspect".into(),
                        reasoning: "private session reasoning".into(),
                        tool_calls: vec![ToolCall {
                            id: "read".into(),
                            name: "read_file".into(),
                            arguments: "{}".into(),
                        }],
                    },
                    Message::Tool {
                        call_id: "read".into(),
                        content: "saved result".into(),
                    },
                ],
            },
        );
        app.on_agent_event(app.run_id, AgentEvent::Finished);
        app.history.push(Message::User("next task".into()));
        let next = app.new_run().unwrap();
        assert!(
            matches!(&next.history[1], Message::Assistant { reasoning, .. }
            if reasoning == "private session reasoning")
        );

        // Esc keeps committed reasoning; a stale cleanup must not change the session.
        let interrupted_id = app.run_id;
        app.running = Some(tokio::spawn(std::future::pending()));
        app.interrupt();
        app.on_agent_event(
            interrupted_id,
            AgentEvent::ReasoningPruned {
                before: 2,
                estimated_tokens: 10,
            },
        );
        assert!(
            matches!(&app.new_run().unwrap().history[1], Message::Assistant { reasoning, .. }
            if reasoning == "private session reasoning")
        );

        // Cleanup is applied to session memory, so a later run cannot restore it.
        app.on_agent_event(
            app.run_id,
            AgentEvent::ReasoningPruned {
                before: 2,
                estimated_tokens: 10,
            },
        );
        assert!(
            matches!(&app.new_run().unwrap().history[1], Message::Assistant { reasoning, .. }
            if reasoning.is_empty())
        );
        app.on_agent_event(
            app.run_id,
            AgentEvent::Commit {
                messages: vec![Message::Assistant {
                    content: "answer".into(),
                    reasoning: "private latest reasoning".into(),
                    tool_calls: Vec::new(),
                }],
            },
        );
        flush_session(&mut app).await;
        let path = session::list(&root)[0].path.clone();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("private session reasoning"));
        assert!(!raw.contains("private latest reasoning"));
        assert!(raw.contains("saved result"));
        app.resume_index(0);
        flush_session(&mut app).await;
        let resumed = app.new_run().unwrap();
        assert!(resumed.history.iter().all(|m| match m {
            Message::Assistant { reasoning, .. } => reasoning.is_empty(),
            _ => true,
        }));
        assert!(
            matches!(&resumed.history[2], Message::Tool { content, .. } if content == "saved result")
        );
        app.command(Command::Clear);
        assert!(app.new_run().unwrap().history.is_empty());
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn context_pause_keeps_queued_work_and_diagnostics_out_of_history() {
        let root = std::env::temp_dir().join(format!("xarness-context-ui-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            serde_json::from_str("{}").unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        app.history.push(Message::User("approved task".into()));
        app.persist(false);
        app.queued.push_back("next task".into());
        app.notices.push("background report".into());
        let stats = metrics::Request {
            id: "diagnostic-marker".into(),
            ..metrics::Request::new()
        };
        app.on_agent_event(
            app.run_id + 1,
            AgentEvent::RequestStarted(Box::new(stats.clone())),
        );
        app.on_background(BackgroundEvent::Event(AgentEvent::Diagnostic(
            serde_json::json!({ "event": "stale-background-marker", "agent": "old#bg1" }),
        )));
        flush_session(&mut app).await;
        let path = session::list(&root)[0].path.clone();
        let initial = std::fs::read_to_string(&path).unwrap();
        assert!(!initial.contains("diagnostic-marker"));
        assert!(!initial.contains("stale-background-marker"));
        app.on_agent_event(
            app.run_id + 1,
            AgentEvent::ReasoningPruned {
                estimated_tokens: 50_000,
                before: 1,
            },
        );
        assert!(!app.log.prepare(120).text.to_string().contains("released"));
        app.on_agent_event(
            app.run_id,
            AgentEvent::ReasoningPruned {
                estimated_tokens: 50_000,
                before: 1,
            },
        );
        assert!(
            app.log
                .prepare(120)
                .text
                .to_string()
                .contains("released about 50000")
        );
        assert!(!app.context_blocked);
        app.on_agent_event(app.run_id, AgentEvent::RequestStarted(Box::new(stats)));
        app.on_agent_event(
            app.run_id,
            AgentEvent::ContextFull {
                prompt: 17_000,
                reserve: 8192,
                window: 24_576,
            },
        );
        app.on_agent_event(app.run_id, AgentEvent::Finished);
        assert!(app.context_blocked);
        assert_eq!(app.queued.len(), 1);
        assert_eq!(app.notices.len(), 1);
        assert!(!app.is_running());
        flush_session(&mut app).await;
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("diagnostic-marker"));
        assert!(raw.contains("context_full"));
        assert!(raw.contains("reasoning_pruned"));
        let (_, history, _) = Session::open(path.clone()).unwrap();
        assert!(matches!(&history[..], [Message::User(t)] if t == "approved task"));
        let generation = app.map_generation;
        app.repo_map = Some("before compaction".into());
        app.on_agent_event(
            app.run_id,
            AgentEvent::Compacted(vec![Message::User("summary".into())]),
        );
        assert!(app.repo_map.is_none());
        assert!(app.map_generation > generation);
        assert!(!app.context_blocked);
        flush_session(&mut app).await;
        let (_, history, _) = Session::open(path.clone()).unwrap();
        assert!(matches!(&history[..], [Message::User(t)] if t == "summary"));
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .contains("approved task")
        );
        app.writer.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copying_cached_wrapped_markdown_matches_visible_text() {
        let log = Log::from(vec![Entry::Assistant("**hello** world".into())]);
        let mut rendered = log.prepare(5);
        let selection = Selection {
            anchor: (0, 0),
            head: (1, 4),
            dragged: true,
        };
        assert_eq!(
            super::super::ui::selected_text(&mut rendered, 5, selection),
            "hello\nworld"
        );
    }

    #[tokio::test]
    async fn input_and_panels_work_between_scheduled_frames() {
        use super::super::{render::Frames, ui};
        use ratatui::{Terminal, backend::TestBackend};
        let root = std::env::temp_dir().join(format!("xarness-render-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            serde_json::from_str("{}").unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        app.running = Some(tokio::spawn(std::future::pending()));
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let start = tokio::time::Instant::now();
        let mut frames = Frames::new(start);
        terminal
            .draw(|f| {
                ui::draw(f, &mut app, start.into_std());
            })
            .unwrap();
        frames.drawn(start);
        // A burst of reasoning and text must not require a draw to process keys.
        for _ in 0..1000 {
            app.on_agent_event(app.run_id, AgentEvent::Thinking);
            app.on_agent_event(app.run_id, AgentEvent::TextDelta("word ".into()));
            frames.invalidate();
            assert!(!frames.due(start, true));
        }
        for ch in "queued input".chars() {
            app.on_term_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(app.input, "queued input");
        for ch in ['l', 'д'] {
            app.on_term_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::CONTROL,
            )));
            assert!(std::mem::take(&mut app.redraw));
            assert_eq!(app.input, "queued input");
            assert!(app.is_running());
        }
        let next = start + Duration::from_millis(34);
        assert!(frames.due(next, true));
        terminal
            .draw(|f| {
                ui::draw(f, &mut app, next.into_std());
            })
            .unwrap();
        assert!(app.log_total > 30);
        app.on_agent_event(
            app.run_id,
            AgentEvent::ChildStarted {
                execution: app.executions.allocate("worker".into(), false),
                task: "inspect".into(),
            },
        );
        app.sidebar.agents();
        terminal
            .draw(|f| {
                ui::draw(f, &mut app, next.into_std());
            })
            .unwrap();
        assert!(app.log_area.width < 120);
        app.sidebar.close();
        terminal
            .draw(|f| {
                ui::draw(f, &mut app, next.into_std());
            })
            .unwrap();
        assert_eq!(app.log_area.width, 120);
        app.on_agent_event(app.run_id, AgentEvent::Finished);
        terminal
            .draw(|f| {
                ui::draw(f, &mut app, next.into_std());
            })
            .unwrap();
        assert!(!app.is_running());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn path_keys_preserve_text_and_do_not_submit() {
        let root = std::env::temp_dir().join(format!("xarness-path-keys-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("alpha"), "").unwrap();
        std::fs::write(root.join("beta"), "").unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            serde_json::from_str("{}").unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        app.input = "read @ then test".into();
        app.cursor = 6;
        app.refresh_paths();
        app.paths.receive().await;
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input, "read @beta then test");
        assert!(app.history.is_empty());
        assert!(app.queued.is_empty());
        app.refresh_paths();
        assert!(app.completions().is_empty());
        app.cursor = 10;
        app.refresh_paths();
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.refresh_paths();
        assert!(app.completions().is_empty());
        assert_eq!(app.input, "read @beta then test");
        // Moving to the mention reopens it; Tab also accepts without submitting.
        app.cursor = 6;
        app.refresh_paths();
        app.paths.receive().await;
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input, "read @alpha then test");
        assert!(app.history.is_empty());
        // Slash completion continues to replace and complete the command.
        app.input = "/qui".into();
        app.cursor = 4;
        app.refresh_paths();
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input, "/quit ");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn invalid_default_starts_with_a_prompt_to_pick_a_model() {
        let root = std::env::temp_dir().join(format!("xarness-bad-default-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            serde_json::from_value(serde_json::json!({
                "default": "test/missing",
                "providers": { "test": {
                    "base_url": "http://127.0.0.1:1/v1",
                    "models": [{ "id": "present" }]
                } }
            }))
            .unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        assert!(app.active.is_none());
        let last = app.log.last();
        assert!(
            matches!(last, Some(Entry::Error(msg)) if msg.contains("test/missing") && msg.contains("/model")),
            "startup log must name the bad default and point to /model, got an error entry: {:?}",
            last.is_some_and(|e| matches!(e, Entry::Error(_)))
        );
        // Submitting a message asks for a model instead of repeating the providers hint.
        app.input = "hello".into();
        app.cursor = 5;
        app.submit();
        let last = app.log.last();
        assert!(
            matches!(last, Some(Entry::Error(msg)) if msg.contains("no model selected")),
            "submit without a model must ask to pick one, got an entry: {}",
            last.is_some()
        );
        // /model lists what is available without an active model.
        app.command(Command::Model(None));
        let last = app.log.last();
        assert!(
            matches!(last, Some(Entry::Info(msg)) if msg.contains("test/present")),
            "/model must list available models"
        );
        // The selection then works as usual.
        app.command(Command::Model(Some("test/present".into())));
        assert!(app.active.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn configured_provider_without_models_reports_a_failed_load() {
        let root = std::env::temp_dir().join(format!("xarness-no-models-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            serde_json::from_value(serde_json::json!({
                "providers": { "local": { "base_url": "http://127.0.0.1:1/v1" } }
            }))
            .unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        assert!(app.active.is_none());
        let last = app.log.last();
        assert!(
            matches!(last, Some(Entry::Info(msg)) if msg.contains("no models loaded")),
            "startup must report the failed model load, not missing providers: {:?}",
            last.is_some()
        );
        // Same for sending without a model.
        app.input = "hello".into();
        app.cursor = 5;
        app.submit();
        let last = app.log.last();
        assert!(
            matches!(last, Some(Entry::Error(msg)) if msg.contains("no models loaded")),
            "submit without a model must report the failed load, got an error entry: {}",
            last.is_some()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn provider_think_is_selectable_for_server_fetched_models() {
        let root =
            std::env::temp_dir().join(format!("xarness-think-fetched-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let skills = Arc::new(Skills::default());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (bg, _) = tokio::sync::mpsc::unbounded_channel();
        let (map, _) = tokio::sync::mpsc::unbounded_channel();
        // The provider state as fill_models leaves it after a successful fetch: the model's
        // own `think` is unset, the provider's is inherited at resolution.
        let mut app = App::new(
            serde_json::from_value(serde_json::json!({
                "default": "local/server-model",
                "providers": { "local": {
                    "base_url": "http://127.0.0.1:1/v1",
                    "think": { "kind": "qwen", "default": "off", "levels": ["off", "high"] },
                    "models": [{ "id": "server-model" }]
                } }
            }))
            .unwrap(),
            ToolRegistry::new(root.clone(), skills.clone()),
            skills,
            tx,
            bg,
            map,
            false,
        )
        .unwrap();
        assert!(app.active.is_some());
        assert_eq!(app.think.as_deref(), Some("off"));
        // /think lists the inherited levels...
        app.command(Command::Think(None));
        let last = app.log.last();
        assert!(
            matches!(last, Some(Entry::Info(msg)) if msg.contains("off") && msg.contains("high")),
            "/think must list the provider's levels: {:?}",
            last.is_some()
        );
        // ...and switching works and reaches the run.
        app.command(Command::Think(Some("high".into())));
        assert_eq!(app.think.as_deref(), Some("high"));
        assert!(app.think_patch().is_some());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn session_changes_refresh_map_and_ignore_late_builds() {
        let (mut app, root) = test_app("map-refresh");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.map_tx = tx;
        app.repo_map = Some("old".into());
        std::fs::write(root.join("lib.rs"), "fn fresh() {}").unwrap();
        app.command(Command::Clear);
        assert!(app.repo_map.is_none());
        let (generation, map) = rx.recv().await.unwrap();
        app.on_repo_map(generation, map);
        assert!(app.repo_map.as_deref().unwrap().contains("fresh"));

        app.loaded_session(Err(std::io::Error::other("failed resume")));
        assert_eq!(app.map_generation, generation);
        assert!(app.repo_map.is_some());
        std::fs::write(root.join("lib.rs"), "fn updated() {}").unwrap();
        app.loaded_session(Ok((Session::new(&root), Vec::new(), Shown::default())));
        assert!(app.repo_map.is_none());
        let (next, map) = rx.recv().await.unwrap();
        app.on_repo_map(next, map);
        app.on_repo_map(generation, None);
        assert!(app.repo_map.as_deref().unwrap().contains("updated"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cd_switches_the_working_directory_and_resets_like_clear() {
        let (mut app, root) = test_app("cd");
        let target = root.join("other project");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("AGENTS.md"), "new instructions").unwrap();
        app.history.push(Message::User("old turn".into()));
        app.repo_map = Some("old project".into());
        let previous = app.map_generation;
        // A relative path resolves from the current root; one pair of quotes is stripped.
        app.command(Command::Cd(Some("\"other project\"".into())));
        assert_eq!(app.tools.root(), target.as_path());
        assert!(app.repo_map.is_none());
        assert!(app.map_generation > previous);
        assert_eq!(app.instructions.as_deref(), Some("new instructions"));
        assert!(app.history.is_empty());
        assert!(app.session.as_ref().unwrap().path().starts_with(&target));
        assert!(matches!(
            app.log.last(),
            Some(Entry::Info(msg)) if msg.contains("working directory")
        ));
        // A missing directory is an error and leaves the root and history alone.
        app.history.push(Message::User("kept turn".into()));
        app.command(Command::Cd(Some("nowhere".into())));
        assert_eq!(app.tools.root(), target.as_path());
        assert!(!app.history.is_empty());
        assert!(matches!(app.log.last(), Some(Entry::Error(_))));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
