//! Visit-scoped inspection. No task handles, policy, reports or persisted history live here.
use super::{
    app::{Entry, McpPane, Selection, ToolStatus},
    log::{Log, Viewport},
    ui::selected_text,
};
use crate::agent::{AgentEvent, Execution, ExecutionId, TerminalOutcome};
use ratatui::layout::Rect;
use std::{collections::BTreeSet, time::Instant};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) enum Screen {
    #[default]
    Closed,
    AgentList,
    AgentOutput(ExecutionId),
    Mcp,
    Stats,
    Map,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Running,
    AwaitingApproval,
    Retrying(usize),
    Terminal(TerminalOutcome),
}
impl State {
    pub fn live(self) -> bool {
        !matches!(self, Self::Terminal(_))
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting approval",
            Self::Retrying(_) => "retrying",
            Self::Terminal(TerminalOutcome::Completed) => "completed",
            Self::Terminal(TerminalOutcome::Failed) => "failed",
            Self::Terminal(TerminalOutcome::Interrupted) => "interrupted",
        }
    }
}

pub(super) struct Record {
    pub execution: Execution,
    pub task: String,
    pub started: Instant,
    pub ended: Option<Instant>,
    pub state: State,
    pub last_tool: Option<String>,
    pub retry_delay: std::time::Duration,
    pub truncated: bool,
    pub log: Log,
    pub viewport: Viewport,
}

#[derive(Default)]
pub(super) struct Sidebar {
    pub screen: Screen,
    pub records: Vec<Record>,
    visited: BTreeSet<ExecutionId>,
    seen: BTreeSet<ExecutionId>,
    pub selected: Option<ExecutionId>,
    pub list_top: usize,
    pub command_entry: bool,
    pub area: Rect,
    pub back: Rect,
    pub hits: Vec<(Rect, ExecutionId)>,
    pub mcp: Log,
    pub mcp_view: Viewport,
    pub stats: Log,
    stats_text: Option<String>,
    pub stats_view: Viewport,
    pub map: Log,
    map_text: Option<String>,
    pub map_view: Viewport,
    /// Drag selection inside the pane, in the same content coordinates as the main log's.
    pub selection: Option<Selection>,
}

impl Sidebar {
    pub fn is_open(&self) -> bool {
        self.screen != Screen::Closed
    }
    pub fn get(&self, id: ExecutionId) -> Option<&Record> {
        self.records.iter().find(|r| r.execution.id == id)
    }
    pub fn get_mut(&mut self, id: ExecutionId) -> Option<&mut Record> {
        self.records.iter_mut().find(|r| r.execution.id == id)
    }
    pub fn start(&mut self, execution: Execution, task: String) {
        if !self.seen.insert(execution.id) {
            return;
        }
        if self.selected.is_none() {
            self.selected = Some(execution.id);
        }
        let position = self
            .records
            .iter()
            .position(|r| r.execution.id.number < execution.id.number)
            .unwrap_or(self.records.len());
        self.records.insert(
            position,
            Record {
                execution,
                task: task.clone(),
                started: Instant::now(),
                ended: None,
                state: State::Running,
                last_tool: None,
                retry_delay: std::time::Duration::ZERO,
                truncated: false,
                log: vec![Entry::User(task)].into(),
                viewport: Viewport::default(),
            },
        );
    }
    pub fn event(&mut self, id: ExecutionId, event: &AgentEvent) {
        let Some(r) = self.get_mut(id).filter(|r| r.state.live()) else {
            return;
        };
        match event {
            AgentEvent::TextDelta(text) => match r.log.last_mut() {
                Some(Entry::Assistant(s)) => s.push_str(text),
                _ => r.log.push(Entry::Assistant(text.clone())),
            },
            AgentEvent::ToolStart {
                name, arguments, ..
            } => {
                r.last_tool = Some(name.clone());
                r.log.push(Entry::Tool {
                    name: name.clone(),
                    arguments: arguments.clone(),
                    agent: None,
                    status: ToolStatus::Running,
                });
            }
            AgentEvent::ToolResult {
                output, is_error, ..
            } => {
                Entry::finish_tool(&mut r.log, None);
                r.log.push(Entry::ToolOutput {
                    text: output.clone(),
                    is_error: *is_error,
                    agent: None,
                });
            }
            AgentEvent::Retrying {
                sequence, delay, ..
            } => {
                r.state = State::Retrying(*sequence);
                r.retry_delay = *delay;
            }
            AgentEvent::RetryFinished { sequence } if r.state == State::Retrying(*sequence) => {
                r.state = State::Running
            }
            _ => {}
        }
    }
    pub fn approval(&mut self, id: Option<ExecutionId>, waiting: bool) {
        if let Some(r) = id
            .and_then(|id| self.get_mut(id))
            .filter(|r| r.state.live())
        {
            r.state = if waiting {
                State::AwaitingApproval
            } else {
                State::Running
            };
        }
    }
    pub fn finish(
        &mut self,
        id: ExecutionId,
        outcome: TerminalOutcome,
        truncated: bool,
        explanation: Option<String>,
    ) {
        let Some(r) = self.get_mut(id).filter(|r| r.state.live()) else {
            return;
        };
        r.state = State::Terminal(outcome);
        r.truncated = truncated;
        r.ended = Some(Instant::now());
        Entry::finish_tools(&mut r.log);
        if let Some(text) = explanation {
            r.log.push(if outcome == TerminalOutcome::Failed {
                Entry::Error(text)
            } else {
                Entry::Info(text)
            });
        }
        if !self.visited.contains(&id) {
            self.remove(id);
        }
    }
    fn remove(&mut self, id: ExecutionId) {
        let pos = self
            .records
            .iter()
            .position(|r| r.execution.id == id)
            .unwrap_or(0);
        self.records.retain(|r| r.execution.id != id);
        if self.selected == Some(id) {
            self.selected = self
                .records
                .get(pos.min(self.records.len().saturating_sub(1)))
                .map(|r| r.execution.id);
        }
    }
    pub fn interrupt_foreground(&mut self) {
        let ids: Vec<_> = self
            .records
            .iter()
            .filter(|r| !r.execution.background && r.state.live())
            .map(|r| r.execution.id)
            .collect();
        for id in ids {
            self.finish(
                id,
                TerminalOutcome::Interrupted,
                false,
                Some("interrupted".into()),
            );
        }
    }
    fn begin(&mut self) {
        if !self.is_open() {
            self.mcp_view = Viewport::default();
            self.mcp_view.follow = false;
        }
        self.command_entry = false;
    }
    pub fn agents(&mut self) {
        self.begin();
        if self.records.len() == 1 {
            self.open(self.records[0].execution.id);
        } else {
            self.set_screen(Screen::AgentList);
        }
    }
    /// Changes the visible screen, dropping a drag selection tied to the old one.
    pub fn set_screen(&mut self, screen: Screen) {
        self.screen = screen;
        self.selection = None;
    }
    /// The dragged selection rendered back as text; None when the screen has no log.
    pub fn selection_text(&mut self, sel: Selection) -> Option<String> {
        let width = self.area.width;
        if width == 0 {
            return None;
        }
        match self.screen {
            Screen::Mcp => Some(selected_text(&mut self.mcp.prepare(width), width, sel)),
            Screen::Stats => Some(selected_text(&mut self.stats.prepare(width), width, sel)),
            Screen::Map => Some(selected_text(&mut self.map.prepare(width), width, sel)),
            Screen::AgentOutput(id) => Some(selected_text(
                &mut self.get_mut(id)?.log.prepare(width),
                width,
                sel,
            )),
            _ => None,
        }
    }
    pub fn update_mcp(&mut self, pane: McpPane) {
        self.mcp.clear();
        self.mcp.push(Entry::Mcp(pane));
    }
    pub fn open_mcp(&mut self) {
        self.begin();
        self.set_screen(Screen::Mcp);
    }
    pub fn update_stats(&mut self, text: String) {
        if self.stats_text.as_ref() != Some(&text) {
            self.stats.clear();
            self.stats.push(Entry::Stats(text.clone()));
            self.stats_text = Some(text);
        }
    }
    pub fn open_stats(&mut self) {
        self.begin();
        self.set_screen(Screen::Stats);
    }
    pub fn update_map(&mut self, text: String) {
        if self.map_text.as_ref() != Some(&text) {
            self.map.clear();
            self.map.push(Entry::Map(text.clone()));
            self.map_text = Some(text);
        }
    }
    pub fn open_map(&mut self) {
        self.begin();
        self.set_screen(Screen::Map);
    }
    pub fn open(&mut self, id: ExecutionId) {
        if self.get(id).is_some() {
            self.visited.insert(id);
            self.selected = Some(id);
            self.set_screen(Screen::AgentOutput(id));
        }
    }
    pub fn close(&mut self) {
        self.set_screen(Screen::Closed);
        self.command_entry = false;
        self.visited.clear();
        let ids: Vec<_> = self
            .records
            .iter()
            .filter(|r| !r.state.live())
            .map(|r| r.execution.id)
            .collect();
        for id in ids {
            self.remove(id);
        }
        self.hits.clear();
        self.back = Rect::default();
        self.area = Rect::default();
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn select(&mut self, delta: isize) {
        let pos = self
            .selected
            .and_then(|id| self.records.iter().position(|r| r.execution.id == id))
            .unwrap_or(0);
        self.selected = self
            .records
            .get(
                pos.saturating_add_signed(delta)
                    .min(self.records.len().saturating_sub(1)),
            )
            .map(|r| r.execution.id);
    }
    pub fn scroll(&mut self, delta: isize) {
        match self.screen {
            Screen::AgentList => self.select(delta),
            Screen::AgentOutput(id) => {
                if let Some(r) = self.get_mut(id) {
                    r.viewport.scroll(&r.log, delta);
                }
            }
            Screen::Mcp => self.mcp_view.scroll(&self.mcp, delta),
            Screen::Stats => self.stats_view.scroll(&self.stats, delta),
            Screen::Map => self.map_view.scroll(&self.map, delta),
            _ => {}
        }
    }
    pub fn edge(&mut self, end: bool) {
        match self.screen {
            Screen::AgentList => {
                self.selected = (if end {
                    self.records.last()
                } else {
                    self.records.first()
                })
                .map(|r| r.execution.id)
            }
            Screen::AgentOutput(id) => {
                if let Some(r) = self.get_mut(id) {
                    if end {
                        r.viewport.end();
                    } else {
                        r.viewport.home(&r.log);
                    }
                }
            }
            Screen::Mcp => {
                if end {
                    self.mcp_view.end();
                } else {
                    self.mcp_view.home(&self.mcp);
                }
            }
            Screen::Stats => {
                if end {
                    self.stats_view.end();
                } else {
                    self.stats_view.home(&self.stats);
                }
            }
            Screen::Map => {
                if end {
                    self.map_view.end();
                } else {
                    self.map_view.home(&self.map);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::ExecutionScope;

    #[test]
    fn inspected_results_survive_switching_until_close_and_live_work_survives() {
        let scope = ExecutionScope::default();
        let a = scope.allocate("same".into(), false);
        let b = scope.allocate("same".into(), true);
        let c = scope.allocate("unseen".into(), false);
        let mut s = Sidebar::default();
        for e in [&a, &b, &c] {
            s.start(e.clone(), "full task".into());
        }
        s.agents();
        assert_eq!(s.screen, Screen::AgentList);
        s.open(a.id);
        s.get_mut(a.id).unwrap().viewport.top = 13;
        s.open(b.id);
        s.open_mcp();
        for e in [&a, &b, &c] {
            s.finish(e.id, TerminalOutcome::Completed, false, None);
        }
        assert_eq!(s.records.len(), 2);
        assert_eq!(s.get(a.id).unwrap().viewport.top, 13);
        s.agents();
        assert_eq!(s.screen, Screen::AgentList);
        s.event(a.id, &AgentEvent::TextDelta("late".into()));
        assert!(
            !s.get(a.id)
                .unwrap()
                .log
                .prepare(80)
                .text
                .to_string()
                .contains("late")
        );
        s.start(a.clone(), "duplicate".into());
        assert_eq!(s.records.len(), 2);
        let live = scope.allocate("live".into(), true);
        s.start(live.clone(), "task".into());
        s.close();
        assert_eq!(s.records.len(), 1);
        assert!(s.get(live.id).unwrap().state.live());
        s.agents();
        assert_eq!(s.screen, Screen::AgentOutput(live.id));
        assert!(s.get(a.id).is_none());
        s.reset();
        assert!(s.records.is_empty());
        assert!(!s.is_open());
    }

    #[test]
    fn stable_selection_and_nearest_survivor_without_auto_open() {
        let scope = ExecutionScope::default();
        let mut s = Sidebar::default();
        s.agents();
        assert_eq!(s.screen, Screen::AgentList);
        let a = scope.allocate("a".into(), false);
        let b = scope.allocate("b".into(), false);
        let c = scope.allocate("c".into(), false);
        s.start(a.clone(), "a".into());
        s.start(b.clone(), "b".into());
        assert_eq!(s.selected, Some(a.id));
        assert_eq!(s.screen, Screen::AgentList);
        s.selected = Some(b.id);
        s.start(c.clone(), "c".into());
        assert_eq!(s.selected, Some(b.id));
        s.finish(b.id, TerminalOutcome::Completed, false, None);
        assert_eq!(s.selected, Some(a.id));
        assert_eq!(s.screen, Screen::AgentList);
    }

    #[test]
    fn approvals_retry_sequences_and_terminal_states_are_independent() {
        let scope = ExecutionScope::default();
        let e = scope.allocate("worker".into(), false);
        let mut s = Sidebar::default();
        s.start(e.clone(), "task".into());
        s.agents();
        s.approval(Some(e.id), true);
        assert_eq!(s.get(e.id).unwrap().state, State::AwaitingApproval);
        s.approval(Some(e.id), false);
        assert_eq!(s.get(e.id).unwrap().state, State::Running);
        for sequence in [1, 2] {
            s.event(
                e.id,
                &AgentEvent::Retrying {
                    sequence,
                    reason: "busy".into(),
                    delay: std::time::Duration::from_secs(3),
                },
            );
        }
        s.event(e.id, &AgentEvent::RetryFinished { sequence: 1 });
        assert_eq!(s.get(e.id).unwrap().state, State::Retrying(2));
        s.event(e.id, &AgentEvent::RetryFinished { sequence: 2 });
        assert_eq!(s.get(e.id).unwrap().state, State::Running);
        s.interrupt_foreground();
        s.event(e.id, &AgentEvent::RetryFinished { sequence: 2 });
        s.approval(Some(e.id), false);
        assert_eq!(
            s.get(e.id).unwrap().state,
            State::Terminal(TerminalOutcome::Interrupted)
        );
    }
}
