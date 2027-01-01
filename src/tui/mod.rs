pub mod markdown;
pub mod model_config;

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::ValueEnum;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Mutex};
use unicode_width::UnicodeWidthChar;

use crate::engine::context::{format_token_count, ContextStats};
use crate::engine::{Agent, AgentEvent, RunStats};
use crate::error::{ApprovalDecision, Permission};
use crate::llm::Message;
use crate::session::SessionStore;
use crate::tools::{args_brief, Approver};
use markdown::{MarkdownRenderer, THINKING_COLOR};

const RUNNING_PLACEHOLDER: &str = "执行中…";

pub struct TuiApprover {
    tx: mpsc::UnboundedSender<UiEvent>,
}

impl TuiApprover {
    pub fn new(tx: mpsc::UnboundedSender<UiEvent>) -> Self {
        Self { tx }
    }
}

#[async_trait::async_trait]
impl Approver for TuiApprover {
    async fn approve(&self, description: &str, permission: Permission) -> Result<ApprovalDecision> {
        let (respond, rx) = oneshot::channel();
        self.tx.send(UiEvent::Approval {
            description: description.to_string(),
            permission,
            respond,
        })?;
        Ok(rx.await.unwrap_or(ApprovalDecision::Deny))
    }
}

pub enum UiEvent {
    Agent(AgentEvent),
    Approval {
        description: String,
        permission: Permission,
        respond: oneshot::Sender<ApprovalDecision>,
    },
    Done {
        stats: RunStats,
    },
    Error(String),
}

struct PendingApproval {
    description: String,
    permission: Permission,
    respond: oneshot::Sender<ApprovalDecision>,
}

enum DisplayItem {
    User(String),
    /// Streamed model reasoning (display-only, not persisted in history).
    Thinking {
        text: String,
        lines: Vec<Line<'static>>,
        dirty: bool,
        collapsed: bool,
    },
    Assistant {
        text: String,
        lines: Vec<Line<'static>>,
        dirty: bool,
    },
    Tool {
        /// Provider tool-call id: read-only calls may finish in any order, so
        /// results are matched by id instead of by tool name.
        id: String,
        name: String,
        args_brief: String,
        output: String,
        is_error: bool,
        collapsed: bool,
    },
    Notice(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Input,
    Messages,
}

fn next_selectable_index(items: &[DisplayItem], current: usize, forward: bool) -> Option<usize> {
    let len = items.len();
    if len == 0 {
        return None;
    }
    let start = current.min(len - 1);
    let is_selectable = |idx: usize| {
        matches!(
            items[idx],
            DisplayItem::Tool { .. } | DisplayItem::Thinking { .. }
        )
    };
    for step in 1..=len {
        let idx = if forward {
            (start + step) % len
        } else {
            (start + len - (step % len)) % len
        };
        if is_selectable(idx) {
            return Some(idx);
        }
    }
    None
}

/// Cached display lines for one `(width, selected)` state. Rebuilt only when
/// items change, the selection changes, or the terminal is resized; `draw`
/// then clones just the visible viewport instead of re-wrapping all history.
struct LineCache {
    width: usize,
    selected: usize,
    lines: Vec<Line<'static>>,
    starts: Vec<usize>,
}

struct TuiApp {
    config: Arc<crate::config::Config>,
    agent: Agent,
    messages: Arc<Mutex<Vec<Message>>>,
    store: Arc<SessionStore>,
    session_id: Option<String>,
    tx: mpsc::UnboundedSender<UiEvent>,
    renderer: MarkdownRenderer,
    items: Vec<DisplayItem>,
    input: String,
    cursor: usize,
    input_view_start: usize,
    history: Vec<String>,
    hist_index: usize,
    completion: Option<crate::SlashCompletionState>,
    focus: Focus,
    selected: usize,
    context_stats: ContextStats,
    scroll: usize,
    max_scroll: usize,
    viewport_height: usize,
    line_cache: Option<LineCache>,
    lines_dirty: bool,
    stick_bottom: bool,
    reveal_selected: bool,
    running: bool,
    interrupt_tx: Option<oneshot::Sender<()>>,
    pending_approval: Option<PendingApproval>,
    should_quit: bool,
}

impl TuiApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: Arc<crate::config::Config>,
        agent: Agent,
        messages: Arc<Mutex<Vec<Message>>>,
        store: Arc<SessionStore>,
        session_id: Option<String>,
        tx: mpsc::UnboundedSender<UiEvent>,
        notes: Vec<String>,
        restored: &[Message],
    ) -> Self {
        if let Some(id) = session_id.as_deref() {
            agent.provider.set_session(id);
        }
        let items: Vec<DisplayItem> = notes.into_iter().map(DisplayItem::Notice).collect();
        let context_stats = agent.context_stats(restored);
        let mut app = Self {
            config,
            agent,
            messages,
            store,
            session_id,
            tx,
            renderer: MarkdownRenderer::new(),
            items,
            input: String::new(),
            cursor: 0,
            input_view_start: 0,
            history: Vec::new(),
            hist_index: 0,
            completion: None,
            focus: Focus::Input,
            selected: 0,
            context_stats,
            scroll: 0,
            max_scroll: 0,
            viewport_height: 10,
            line_cache: None,
            lines_dirty: true,
            stick_bottom: true,
            reveal_selected: false,
            running: false,
            interrupt_tx: None,
            pending_approval: None,
            should_quit: false,
        };
        if let Some(id) = app.session_id.clone() {
            if !restored.is_empty() {
                app.restore_items(restored);
            }
            app.push_notice(format!("已恢复会话 {id}（{} 条消息）", restored.len()));
        } else {
            app.push_notice("输入任务或 / 命令开始（/ 后按 Tab 补全）；Tab 进入消息区并跳转工具/思考项，Enter 展开/折叠");
        }
        app
    }

    /// All mutations of `items` go through here so the rendered line cache is
    /// invalidated exactly once per change without touching callers.
    fn items_mut(&mut self) -> &mut Vec<DisplayItem> {
        self.lines_dirty = true;
        &mut self.items
    }

    fn push_notice(&mut self, text: impl Into<String>) {
        self.items_mut().push(DisplayItem::Notice(text.into()));
        self.select_latest();
    }

    fn select_latest(&mut self) {
        let next = self.items.len().saturating_sub(1);
        if self.selected != next {
            self.selected = next;
            self.lines_dirty = true;
        }
        self.reveal_selected = false;
    }

    /// Rebuild display items from a restored conversation so resumed sessions are visible.
    fn restore_items(&mut self, messages: &[Message]) {
        let mut calls: HashMap<String, (String, Value)> = HashMap::new();
        for m in messages {
            match m.role.as_str() {
                "user" => {
                    if let Some(content) = m.content.as_deref().filter(|c| !c.trim().is_empty()) {
                        self.items_mut()
                            .push(DisplayItem::User(content.to_string()));
                    }
                }
                "assistant" => {
                    if let Some(tc) = &m.tool_calls {
                        for c in tc {
                            let args =
                                serde_json::from_str(&c.function.arguments).unwrap_or(Value::Null);
                            calls.insert(c.id.clone(), (c.function.name.clone(), args));
                        }
                    }
                    if let Some(content) = m.content.as_deref().filter(|c| !c.trim().is_empty()) {
                        self.items_mut().push(DisplayItem::Assistant {
                            text: content.to_string(),
                            lines: Vec::new(),
                            dirty: true,
                        });
                    }
                }
                "tool" => {
                    let id = m.tool_call_id.clone().unwrap_or_default();
                    let (name, args) = calls
                        .remove(&id)
                        .unwrap_or_else(|| ("tool".to_string(), Value::Null));
                    let output = m.content.clone().unwrap_or_default();
                    let is_error = output.starts_with("Error:");
                    self.items_mut().push(DisplayItem::Tool {
                        id,
                        name,
                        args_brief: args_brief(&args),
                        output,
                        is_error,
                        collapsed: true,
                    });
                }
                _ => {}
            }
        }
        self.select_latest();
    }

    /// Resolve tool cards stuck in the running state after an error/interrupt.
    fn settle_running_tools(&mut self, reason: &str) {
        for item in self.items_mut().iter_mut() {
            if let DisplayItem::Tool {
                output, is_error, ..
            } = item
            {
                if output == RUNNING_PLACEHOLDER {
                    *output = reason.to_string();
                    *is_error = true;
                }
            }
        }
    }

    fn handle_event(&mut self, ev: UiEvent) {
        match ev {
            UiEvent::Agent(agent_ev) => match agent_ev {
                AgentEvent::ThinkingDelta(delta) => {
                    if let Some(DisplayItem::Thinking { text, dirty, .. }) =
                        self.items_mut().last_mut()
                    {
                        text.push_str(&delta);
                        *dirty = true;
                    } else {
                        self.items_mut().push(DisplayItem::Thinking {
                            text: delta,
                            lines: Vec::new(),
                            dirty: true,
                            collapsed: false,
                        });
                    }
                    self.select_latest();
                }
                AgentEvent::TextDelta(delta) => {
                    self.context_stats.message_tokens += crate::llm::approx_text_tokens(&delta);
                    if let Some(DisplayItem::Assistant { text, dirty, .. }) =
                        self.items_mut().last_mut()
                    {
                        text.push_str(&delta);
                        *dirty = true;
                    } else {
                        self.items_mut().push(DisplayItem::Assistant {
                            text: delta,
                            lines: Vec::new(),
                            dirty: true,
                        });
                    }
                    self.select_latest();
                }
                AgentEvent::ToolStart {
                    id,
                    name,
                    args_brief,
                } => {
                    self.items_mut().push(DisplayItem::Tool {
                        id,
                        name,
                        args_brief,
                        output: RUNNING_PLACEHOLDER.into(),
                        is_error: false,
                        collapsed: true,
                    });
                    self.select_latest();
                }
                AgentEvent::ToolEnd {
                    id,
                    name: _,
                    output,
                    is_error,
                } => {
                    // Match by call id: concurrent read-only calls with the same
                    // tool name must not steal each other's results.
                    let pos = self.items.iter().rposition(|item| {
                        matches!(item, DisplayItem::Tool { id: item_id, .. } if *item_id == id)
                    });
                    if let Some(pos) = pos {
                        if let DisplayItem::Tool {
                            output: slot,
                            is_error: err,
                            ..
                        } = &mut self.items_mut()[pos]
                        {
                            // Move the output into the item instead of cloning it:
                            // tool outputs can be up to max_tool_output_bytes each.
                            *slot = output;
                            *err = is_error;
                        }
                    }
                }
                AgentEvent::Notice(note) => self.push_notice(note),
                AgentEvent::ContextStats(stats) => self.context_stats = stats,
            },
            UiEvent::Approval {
                description,
                permission,
                respond,
            } => {
                self.pending_approval = Some(PendingApproval {
                    description,
                    permission,
                    respond,
                });
            }
            UiEvent::Done { stats } => {
                self.running = false;
                self.interrupt_tx = None;
                self.settle_running_tools("已中断，未返回结果");
                let folded = self
                    .items
                    .iter()
                    .filter(|i| {
                        matches!(
                            i,
                            DisplayItem::Tool {
                                collapsed: true,
                                ..
                            }
                        )
                    })
                    .count();
                let cache = if stats.usage.cached_tokens > 0 {
                    format!(
                        " · 缓存 {}/{}",
                        stats.usage.cached_tokens, stats.usage.prompt_tokens
                    )
                } else {
                    String::new()
                };
                self.push_notice(format!(
                    "{} 轮 · {} 次工具调用（{folded} 项折叠）· {} tokens{cache}{}{}",
                    stats.turns,
                    stats.tool_calls,
                    stats.usage.total_tokens(),
                    if stats.interrupted {
                        " · 已中断"
                    } else {
                        ""
                    },
                    if stats.limit_reached {
                        " · 达到轮次上限"
                    } else {
                        ""
                    },
                ));
            }
            UiEvent::Error(msg) => {
                self.running = false;
                self.interrupt_tx = None;
                self.settle_running_tools("执行失败，未返回结果");
                self.push_notice(format!("错误: {msg}"));
            }
        }
    }

    async fn submit(&mut self) -> Result<()> {
        if self.running || self.pending_approval.is_some() {
            return Ok(());
        }
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        self.input.clear();
        self.cursor = 0;
        self.input_view_start = 0;
        self.completion = None;
        self.history.push(text.clone());
        self.hist_index = self.history.len();

        if text.starts_with('/') {
            self.stick_bottom = true;
            let cmd = text.split_whitespace().next().unwrap_or("");
            let mut guard = self.messages.lock().await;
            let outcome = crate::handle_slash(
                &text,
                &mut self.config,
                &mut self.agent,
                &mut guard,
                &self.store,
                &mut self.session_id,
            )
            .await;
            let stats_after = self.agent.context_stats(&guard);
            let snapshot = if cmd == "/resume" && outcome.is_ok() {
                Some(guard.clone())
            } else {
                None
            };
            drop(guard);
            self.context_stats = stats_after;
            match outcome {
                Ok(Some(lines)) => {
                    if let Some(msgs) = snapshot {
                        self.items_mut().clear();
                        self.restore_items(&msgs);
                    } else if crate::slash_clears_context(&text) {
                        self.items_mut().clear();
                    }
                    for line in lines {
                        self.push_notice(line);
                    }
                }
                Ok(None) => self.should_quit = true,
                Err(e) => self.push_notice(format!("错误: {e:#}")),
            }
            return Ok(());
        }

        if self.session_id.is_none() {
            let id = crate::new_session(&self.store, &self.config)?;
            self.agent.provider.set_session(&id);
            self.session_id = Some(id);
        }
        if let Some(id) = &self.session_id {
            crate::log::set_session(id);
        }
        crate::log::info(
            "turn.start",
            serde_json::json!({
                "session_id": self.session_id.as_deref().unwrap_or_default(),
                "input_chars": text.chars().count(),
                "source": "tui",
            }),
        );
        self.items_mut().push(DisplayItem::User(text.clone()));
        self.select_latest();
        self.stick_bottom = true;
        self.running = true;

        let (interrupt_tx, mut interrupt_rx) = oneshot::channel::<()>();
        self.interrupt_tx = Some(interrupt_tx);

        let agent = self.agent.clone();
        let messages = self.messages.clone();
        let store = self.store.clone();
        let session_id = self.session_id.clone().unwrap();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut guard = messages.lock().await;
            crate::engine::repair_history(&mut guard);
            let before = guard.len();
            guard.push(Message::user(text.as_str()));
            let mut cb = |ev| {
                let _ = tx.send(UiEvent::Agent(ev));
            };
            let run = agent.run(&mut guard, &mut cb);
            let result = tokio::select! {
                res = run => Some(res),
                _ = &mut interrupt_rx => None,
            };
            match result {
                Some(Ok(stats)) => {
                    persist_new(&store, &session_id, &guard, before);
                    let _ = tx.send(UiEvent::Agent(AgentEvent::ContextStats(
                        agent.context_stats(&guard),
                    )));
                    let _ = tx.send(UiEvent::Done { stats });
                }
                Some(Err(e)) => {
                    crate::engine::repair_history(&mut guard);
                    persist_new(&store, &session_id, &guard, before);
                    let _ = tx.send(UiEvent::Agent(AgentEvent::ContextStats(
                        agent.context_stats(&guard),
                    )));
                    let _ = tx.send(UiEvent::Error(format!("{e:#}")));
                }
                None => {
                    // `select!` already dropped the unfinished run future, which
                    // terminates any child process through `kill_on_drop`.
                    crate::log::warn(
                        "turn.interrupted",
                        serde_json::json!({ "session_id": session_id, "source": "tui" }),
                    );
                    crate::engine::repair_history(&mut guard);
                    persist_new(&store, &session_id, &guard, before);
                    let _ = tx.send(UiEvent::Agent(AgentEvent::ContextStats(
                        agent.context_stats(&guard),
                    )));
                    let stats = RunStats {
                        interrupted: true,
                        ..Default::default()
                    };
                    let _ = tx.send(UiEvent::Done { stats });
                }
            }
        });
        Ok(())
    }

    async fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(pending) = self.pending_approval.take() {
            let decision = match (key.code, ctrl) {
                (KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter, _) => {
                    ApprovalDecision::Allow
                }
                (KeyCode::Char('a') | KeyCode::Char('A'), _) => ApprovalDecision::AllowSession,
                (KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N'), _)
                | (KeyCode::Char('c') | KeyCode::Char('q'), true) => ApprovalDecision::Deny,
                _ => {
                    self.pending_approval = Some(pending);
                    return Ok(());
                }
            };
            let _ = pending.respond.send(decision);
            return Ok(());
        }

        if !matches!(key.code, KeyCode::Tab) {
            self.completion = None;
        }

        match (key.code, ctrl) {
            (KeyCode::Char('c'), true) => {
                if self.running {
                    if let Some(tx) = self.interrupt_tx.take() {
                        let _ = tx.send(());
                    }
                    crate::log::info(
                        "turn.interrupt_requested",
                        serde_json::json!({ "source": "tui" }),
                    );
                    self.push_notice("已发送中断");
                } else {
                    self.should_quit = true;
                }
            }
            (KeyCode::Char('q'), true) => self.should_quit = true,
            (KeyCode::Esc, _) => {
                if self.focus == Focus::Messages {
                    self.focus = Focus::Input;
                    self.stick_bottom = true;
                    self.completion = None;
                } else {
                    self.should_quit = true;
                }
            }
            (KeyCode::Char('t'), true) => self.toggle_all_fold(),
            (KeyCode::PageUp, _) => self.scroll_by(-8),
            (KeyCode::PageDown, _) => self.scroll_by(8),
            (KeyCode::Tab, _) => {
                if self.focus == Focus::Input && self.complete_slash() {
                    // Slash completion consumed Tab.
                } else if self.focus == Focus::Input {
                    self.focus = Focus::Messages;
                    self.stick_bottom = false;
                    self.completion = None;
                    if !self.selected_is_collapsible() {
                        if let Some(next) = next_selectable_index(&self.items, self.selected, false)
                        {
                            self.select_index(next);
                        }
                    }
                } else {
                    self.completion = None;
                    self.cycle_selection(true);
                }
            }
            (KeyCode::BackTab, _) if self.focus == Focus::Messages => {
                self.completion = None;
                self.cycle_selection(false);
            }
            _ if self.focus == Focus::Messages => match key.code {
                KeyCode::Up => self.move_selection(-1),
                KeyCode::Down => self.move_selection(1),
                KeyCode::Enter | KeyCode::Char(' ') => self.toggle_selected_fold(),
                _ => {}
            },
            _ => match (key.code, ctrl) {
                (KeyCode::Enter, _) => self.submit().await?,
                (KeyCode::Char('u'), true) => {
                    self.input.clear();
                    self.cursor = 0;
                    self.input_view_start = 0;
                }
                (KeyCode::Char(ch), false) => self.insert_char(ch),
                (KeyCode::Backspace, _) => {
                    if self.cursor > 0 {
                        let idx = self.char_to_byte(self.cursor - 1);
                        self.input.remove(idx);
                        self.cursor -= 1;
                    }
                }
                (KeyCode::Delete, _) => {
                    if self.cursor < self.char_len() {
                        let idx = self.char_to_byte(self.cursor);
                        self.input.remove(idx);
                    }
                }
                (KeyCode::Left, _) => self.cursor = self.cursor.saturating_sub(1),
                (KeyCode::Right, _) => self.cursor = (self.cursor + 1).min(self.char_len()),
                (KeyCode::Home, _) => self.cursor = 0,
                (KeyCode::End, _) => self.cursor = self.char_len(),
                (KeyCode::Up, _) => {
                    if !self.history.is_empty() {
                        self.hist_index = self.hist_index.saturating_sub(1);
                        self.input = self
                            .history
                            .get(self.hist_index)
                            .cloned()
                            .unwrap_or_default();
                        self.cursor = self.char_len();
                    }
                }
                (KeyCode::Down, _) if self.hist_index < self.history.len() => {
                    self.hist_index += 1;
                    self.input = self
                        .history
                        .get(self.hist_index)
                        .cloned()
                        .unwrap_or_default();
                    self.cursor = self.char_len();
                }
                _ => {}
            },
        }
        Ok(())
    }

    fn char_len(&self) -> usize {
        self.input.chars().count()
    }

    fn char_to_byte(&self, char_idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.input.len())
    }

    fn complete_slash(&mut self) -> bool {
        let Some((input, cursor, completion)) =
            crate::slash_tab_complete(&self.input, self.cursor, self.completion.as_ref())
        else {
            return false;
        };
        self.input = input;
        self.cursor = cursor;
        self.completion = completion;
        true
    }

    fn insert_char(&mut self, ch: char) {
        let byte = self.char_to_byte(self.cursor);
        self.input.insert(byte, ch);
        self.cursor += 1;
    }

    /// Terminal paste arrives as one event; keep it on a single input line.
    fn insert_paste(&mut self, text: &str) {
        if self.pending_approval.is_some() {
            return;
        }
        let clean: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if clean.is_empty() {
            return;
        }
        let byte = self.char_to_byte(self.cursor);
        self.input.insert_str(byte, &clean);
        self.cursor += clean.chars().count();
        self.completion = None;
    }

    fn selected_is_collapsible(&self) -> bool {
        matches!(
            self.items.get(self.selected),
            Some(DisplayItem::Tool { .. } | DisplayItem::Thinking { .. })
        )
    }

    fn select_index(&mut self, next: usize) {
        if self.selected != next {
            self.selected = next;
            self.lines_dirty = true;
        }
        self.stick_bottom = false;
        self.reveal_selected = true;
    }

    fn move_selection(&mut self, delta: i32) {
        if self.items.is_empty() {
            return;
        }
        let next = (self.selected as i32 + delta).clamp(0, self.items.len() as i32 - 1) as usize;
        self.select_index(next);
    }

    fn cycle_selection(&mut self, forward: bool) {
        if let Some(next) = next_selectable_index(&self.items, self.selected, forward) {
            self.select_index(next);
        }
    }

    fn toggle_selected_fold(&mut self) {
        let selected = self.selected;
        match self.items_mut().get_mut(selected) {
            Some(DisplayItem::Tool { collapsed, .. })
            | Some(DisplayItem::Thinking { collapsed, .. }) => {
                *collapsed = !*collapsed;
                self.stick_bottom = false;
                self.reveal_selected = true;
            }
            _ => {}
        }
    }

    fn toggle_all_fold(&mut self) {
        let all_collapsed =
            self.items
                .iter()
                .filter_map(|i| match i {
                    DisplayItem::Tool { collapsed, .. }
                    | DisplayItem::Thinking { collapsed, .. } => Some(*collapsed),
                    _ => None,
                })
                .all(|c| c);
        for item in self.items_mut().iter_mut() {
            match item {
                DisplayItem::Tool { collapsed, .. } | DisplayItem::Thinking { collapsed, .. } => {
                    *collapsed = !all_collapsed
                }
                _ => {}
            }
        }
        self.stick_bottom = false;
        self.reveal_selected = true;
    }

    fn scroll_by(&mut self, delta: i32) {
        if self.max_scroll == 0 {
            self.stick_bottom = true;
            self.scroll = 0;
            return;
        }
        let current = if self.stick_bottom {
            self.max_scroll
        } else {
            self.scroll.min(self.max_scroll)
        } as i64;
        let next = (current + delta as i64).clamp(0, self.max_scroll as i64) as usize;
        self.scroll = next;
        self.stick_bottom = next >= self.max_scroll;
        self.reveal_selected = false;
    }

    fn build_lines(&mut self, width: usize) -> LineCache {
        let (lines, starts) = render_display_lines(
            &mut self.items,
            &self.renderer,
            self.focus,
            self.selected,
            width,
        );
        LineCache {
            width,
            selected: self.selected,
            lines,
            starts,
        }
    }

    fn ensure_lines(&mut self, width: usize) -> &LineCache {
        let stale = self
            .line_cache
            .as_ref()
            .is_some_and(|c| c.width != width || c.selected != self.selected);
        if self.lines_dirty || stale || self.line_cache.is_none() {
            let cache = self.build_lines(width);
            self.line_cache = Some(cache);
            self.lines_dirty = false;
        }
        self.line_cache.as_ref().expect("line cache initialized")
    }
}

fn render_display_lines(
    items: &mut [DisplayItem],
    renderer: &MarkdownRenderer,
    focus: Focus,
    selected_idx: usize,
    width: usize,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut lines = Vec::new();
    let mut starts = Vec::new();
    for (idx, item) in items.iter_mut().enumerate() {
        starts.push(lines.len());
        let selected = focus == Focus::Messages && idx == selected_idx;
        let sel_bg = if selected {
            Color::Rgb(52, 58, 72)
        } else {
            Color::Reset
        };
        let mut item_lines: Vec<Line<'static>> = Vec::new();
        match item {
            DisplayItem::User(text) => {
                for (i, part) in text.split('\n').enumerate() {
                    let prefix = if i == 0 { "❯ " } else { "  " };
                    item_lines.push(Line::from(vec![
                        Span::styled(
                            prefix,
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            part.to_string(),
                            Style::default().bg(sel_bg).add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
            }
            DisplayItem::Thinking {
                text,
                lines: th,
                dirty,
                collapsed,
            } => {
                if *dirty {
                    let mut rendered = renderer.render_thinking(text);
                    for line in &mut rendered {
                        line.spans
                            .insert(0, Span::styled("  ", Style::default().fg(THINKING_COLOR)));
                    }
                    *th = rendered;
                    *dirty = false;
                }
                let marker = if *collapsed { "▸" } else { "▾" };
                let chars = text.chars().count();
                let header = if *collapsed {
                    let preview: String = text.chars().take(60).collect();
                    format!("{marker} ✎ 思考 ({chars} 字) {preview}… · Enter 展开")
                } else {
                    format!("{marker} ✎ 思考 ({chars} 字) · Enter 折叠")
                };
                item_lines.push(Line::from(Span::styled(
                    header,
                    Style::default()
                        .fg(THINKING_COLOR)
                        .bg(sel_bg)
                        .add_modifier(Modifier::ITALIC | Modifier::BOLD),
                )));
                if !*collapsed {
                    item_lines.extend(th.iter().cloned());
                }
            }
            DisplayItem::Assistant {
                text,
                lines: md,
                dirty,
            } => {
                if *dirty {
                    *md = renderer.render(text);
                    *dirty = false;
                }
                item_lines.push(Line::from(Span::styled(
                    "● lac",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                )));
                item_lines.extend(md.iter().cloned());
            }
            DisplayItem::Tool {
                name,
                args_brief,
                output,
                is_error,
                collapsed,
                ..
            } => {
                let status = if *is_error {
                    ("失败", Color::Red)
                } else if output == RUNNING_PLACEHOLDER {
                    ("运行中", Color::Yellow)
                } else {
                    ("完成", Color::Green)
                };
                let marker = if *collapsed { "▸" } else { "▾" };
                let mut spans = vec![
                    Span::styled(
                        format!("{marker} {name}({args_brief})"),
                        Style::default()
                            .fg(Color::Cyan)
                            .bg(sel_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  [{}]", status.0),
                        Style::default().fg(status.1).bg(sel_bg),
                    ),
                ];
                if *collapsed {
                    spans.push(Span::styled(
                        "  · Enter 展开",
                        Style::default().fg(Color::DarkGray).bg(sel_bg),
                    ));
                }
                item_lines.push(Line::from(spans));
                if !*collapsed {
                    let color = if *is_error { Color::Red } else { Color::Gray };
                    let mut total = 0usize;
                    for l in output.lines() {
                        total += 1;
                        if total <= 200 {
                            item_lines.push(Line::from(Span::styled(
                                format!("    {l}"),
                                Style::default().fg(color),
                            )));
                        }
                    }
                    if total > 200 {
                        item_lines.push(Line::from(Span::styled(
                            "    ... [输出过长，仅展示前 200 行]",
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                }
            }
            DisplayItem::Notice(text) => {
                item_lines.push(Line::from(Span::styled(
                    format!("• {text}"),
                    Style::default().fg(Color::Yellow).bg(sel_bg),
                )));
            }
        }
        for line in item_lines {
            push_wrapped_line(&mut lines, line, width);
        }
        lines.push(Line::default());
    }
    (lines, starts)
}

impl TuiApp {
    fn draw(&mut self, frame: &mut Frame<'_>) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(frame.area());

        let provider = self
            .config
            .provider
            .to_possible_value()
            .map(|v| v.get_name().to_string())
            .unwrap_or_default();
        let approval = self
            .config
            .approval
            .to_possible_value()
            .map(|v| v.get_name().to_string())
            .unwrap_or_default();
        let instance = self
            .config
            .instance
            .as_deref()
            .map(|i| format!(" · 实例:{i}"))
            .unwrap_or_default();
        let session_label = match self.session_id.as_deref() {
            Some("ephemeral") => "ephemeral（不保存）",
            Some(id) => id,
            None => "未开始",
        };
        let base_style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let context_label = context_header_label(&self.context_stats);
        let context_style = Style::default()
            .fg(context_usage_color(
                self.context_stats.percent(),
                &self.context_stats.compact,
            ))
            .add_modifier(Modifier::BOLD);
        let header = Line::from(vec![
            Span::styled(
                format!(" lac · {provider}/{} · ", self.config.effective_model()),
                base_style,
            ),
            Span::styled(context_label, context_style),
            Span::styled(
                format!(
                    " · 权限:{approval}{instance} · 会话:{session_label} · {} ",
                    if self.running { "生成中" } else { "就绪" }
                ),
                base_style,
            ),
        ]);
        frame.render_widget(Paragraph::new(header), chunks[0]);

        let width = chunks[1].width as usize;
        self.viewport_height = chunks[1].height.saturating_sub(1) as usize;
        let selected = self.selected;
        let (total_lines, sel_start) = {
            let cache = self.ensure_lines(width);
            (cache.lines.len(), cache.starts.get(selected).copied())
        };
        self.max_scroll = total_lines.saturating_sub(self.viewport_height);
        if self.stick_bottom {
            self.scroll = self.max_scroll;
        } else {
            if self.reveal_selected {
                if let Some(sel_start) = sel_start {
                    if sel_start < self.scroll {
                        self.scroll = sel_start;
                    } else if sel_start >= self.scroll.saturating_add(self.viewport_height) {
                        self.scroll =
                            sel_start.saturating_sub(self.viewport_height.saturating_sub(2));
                    }
                }
            }
            self.scroll = self.scroll.min(self.max_scroll);
        }
        self.reveal_selected = false;
        let focus_title = if self.focus == Focus::Messages {
            "消息 [焦点]"
        } else {
            "消息"
        };
        let title = if total_lines > self.viewport_height {
            let first = self.scroll.saturating_add(1).min(total_lines);
            let last = self
                .scroll
                .saturating_add(self.viewport_height)
                .min(total_lines);
            format!(" {focus_title} {first}-{last}/{total_lines} ")
        } else {
            format!(" {focus_title} ")
        };
        // Lines are already wrapped to `width` by `push_wrapped_line`; slice the
        // visible viewport (usize, no u16 cap) and avoid Paragraph's second wrap.
        let from = self.scroll.min(total_lines);
        let to = from.saturating_add(self.viewport_height).min(total_lines);
        let visible = self.ensure_lines(width).lines[from..to].to_vec();
        frame.render_widget(
            Paragraph::new(visible).block(Block::default().borders(Borders::TOP).title(title)),
            chunks[1],
        );

        // Keep the cursor visible: scroll horizontally by whole characters based on display width.
        let inner_w = chunks[2].width.saturating_sub(2) as usize;
        let avail = inner_w.saturating_sub(2).max(1); // room for the "❯ " prompt
        let chars: Vec<char> = self.input.chars().collect();
        let mut start = self.input_view_start.min(self.cursor).min(chars.len());
        while start < self.cursor && display_width(&chars[start..self.cursor]) >= avail {
            start += 1;
        }
        self.input_view_start = start;
        let cursor_col = display_width(&chars[start..self.cursor.min(chars.len())]);
        let visible: String = chars[start..].iter().collect();
        let input_widget = Paragraph::new(Line::from(vec![
            Span::styled(
                "❯ ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(visible),
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(if self.focus == Focus::Input {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                })
                .title(" 输入 "),
        );
        frame.render_widget(input_widget, chunks[2]);
        if self.focus == Focus::Input {
            let max_x = chunks[2].x + chunks[2].width.saturating_sub(2);
            let x = (chunks[2].x + 1 + 2 + cursor_col as u16).min(max_x);
            frame.set_cursor_position((x, chunks[2].y + 1));
        }

        let footer = match self.completion.as_ref().filter(|c| c.candidates.len() > 1) {
            Some(state) => {
                let current = state.candidates[state.index];
                let desc = crate::slash_candidate_desc(current);
                if desc.is_empty() {
                    format!(
                        " Tab 补全：{current}（{}/{}，继续 Tab 切换）",
                        state.index + 1,
                        state.candidates.len()
                    )
                } else {
                    format!(
                        " Tab 补全：{current} — {desc}（{}/{}，继续 Tab 切换）",
                        state.index + 1,
                        state.candidates.len()
                    )
                }
            }
            None => {
                match self.focus {
                    Focus::Messages => {
                        " Tab/Shift+Tab 跳转工具/思考项 · ↑↓ 移动 · Enter 展开/折叠 · PgUp/PgDn/滚轮 滚动 · Esc 返回输入 · /help"
                            .to_string()
                    }
                    Focus::Input => {
                        " / + Tab 补全命令 · Tab 进入消息区并跳转 · Enter 发送 · PgUp/PgDn/滚轮 滚动 · Ctrl+T 全折叠 · Ctrl+U 清空 · Ctrl+C 中断 · Esc 退出 · /help"
                            .to_string()
                    }
                }
            }
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                footer,
                Style::default().fg(Color::DarkGray),
            ))),
            chunks[3],
        );

        if let Some(pending) = &self.pending_approval {
            self.draw_approval(frame, pending);
        }
    }

    fn draw_approval(&self, frame: &mut Frame<'_>, pending: &PendingApproval) {
        let full = frame.area();
        let width = (full.width * 84 / 100).clamp(36, 100).min(full.width);
        let wanted = pending.description.lines().count() as u16 + 6;
        let height = wanted
            .clamp(8, full.height.saturating_sub(2).max(8))
            .min(full.height);
        let area = Rect::new(
            full.x + (full.width.saturating_sub(width)) / 2,
            full.y + (full.height.saturating_sub(height)) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, area);
        let mut lines = vec![
            Line::from(Span::styled(
                format!("[需要授权 · {}]", pending.permission.as_str()),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::default(),
        ];
        for l in pending.description.lines() {
            lines.push(Line::from(Span::raw(l.to_string())));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "[y/Enter] 允许   [a] 本会话全部允许   [n/Esc/Ctrl+C] 拒绝",
            Style::default().fg(Color::Gray),
        )));
        frame.render_widget(
            Paragraph::new(lines)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Yellow))
                        .title(" 权限确认 "),
                )
                .wrap(Wrap { trim: false }),
            area,
        );
    }
}

/// Split styled lines to the message viewport width before handing them to
/// ratatui: `Paragraph::scroll` counts wrapped visual rows, so scroll bounds and
/// item offsets must be computed in the same visual-row space.
fn push_wrapped_line(out: &mut Vec<Line<'static>>, line: Line<'static>, width: usize) {
    let width = width.max(1);
    let line_style = line.style;
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;
    let mut pushed_any = false;
    for span in line.spans {
        let style = span.style;
        let mut chunk = String::new();
        for ch in span.content.chars() {
            if ch == '\n' {
                if !chunk.is_empty() {
                    current.push(Span::styled(std::mem::take(&mut chunk), style));
                }
                let mut finished = Line::from(std::mem::take(&mut current));
                finished.style = line_style;
                out.push(finished);
                pushed_any = true;
                current_width = 0;
                continue;
            }
            let text = if ch == '\t' { "    " } else { "" };
            let char_width = if ch == '\t' {
                4
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(0)
            };
            if current_width > 0 && current_width + char_width > width {
                if !chunk.is_empty() {
                    current.push(Span::styled(std::mem::take(&mut chunk), style));
                }
                let mut finished = Line::from(std::mem::take(&mut current));
                finished.style = line_style;
                out.push(finished);
                pushed_any = true;
                current_width = 0;
            }
            if ch == '\t' {
                chunk.push_str(text);
            } else {
                chunk.push(ch);
            }
            current_width += char_width;
        }
        if !chunk.is_empty() {
            current.push(Span::styled(chunk, style));
        }
    }
    if !current.is_empty() || !pushed_any {
        let mut finished = Line::from(current);
        finished.style = line_style;
        out.push(finished);
    }
}

fn context_header_label(stats: &ContextStats) -> String {
    let label = format!(
        "上下文:{}/{} ({:.1}%)",
        format_token_count(stats.used()),
        format_token_count(stats.window),
        stats.percent()
    );
    let fixed = stats.fixed_tokens();
    let mut label = if fixed > 0 {
        format!("{label} · 固定{}", format_token_count(fixed))
    } else {
        label
    };
    if !stats.compact.enabled {
        label.push_str(" · 压缩:关");
    }
    label
}

fn context_usage_color(percent: f64, compact: &crate::config::CompactConfig) -> Color {
    if percent >= compact.hard_ratio * 100.0 {
        Color::Red
    } else if percent >= compact.soft_ratio * 100.0 {
        Color::Yellow
    } else {
        Color::Cyan
    }
}

fn display_width(chars: &[char]) -> usize {
    chars
        .iter()
        .map(|c| UnicodeWidthChar::width(*c).unwrap_or(0))
        .sum()
}

fn persist_new(store: &SessionStore, session_id: &str, messages: &[Message], before: usize) {
    // One-shot tail hints are session-transient: strip them before writing so a
    // resumed conversation does not replay them as user/tool text.
    let start = before.min(messages.len());
    let persistable = crate::llm::persistable_messages(&messages[start..]);
    if let Err(err) = store.append_messages(session_id, persistable.iter()) {
        crate::log::error_anyhow(
            "session.append_error",
            &err,
            serde_json::json!({ "session_id": session_id }),
        );
    }
}

/// Restores the terminal on normal exit, error return and panic unwinding.
pub(crate) struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(
            out,
            LeaveAlternateScreen,
            DisableMouseCapture,
            crossterm::event::DisableBracketedPaste,
            crossterm::cursor::Show
        );
    }
}

/// Enter alternate screen and run the full-screen TUI.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    config: Arc<crate::config::Config>,
    agent: Agent,
    messages: Arc<Mutex<Vec<Message>>>,
    store: Arc<SessionStore>,
    session_id: Option<String>,
    tx: mpsc::UnboundedSender<UiEvent>,
    mut rx: mpsc::UnboundedReceiver<UiEvent>,
    notes: Vec<String>,
    initial_prompt: Option<String>,
) -> Result<()> {
    let restored = messages.lock().await.clone();
    enable_raw_mode()?;
    let _guard = TermGuard;
    {
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            crossterm::event::EnableBracketedPaste
        )?;
    }
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut app = TuiApp::new(
        config, agent, messages, store, session_id, tx, notes, &restored,
    );
    if let Some(prompt) = initial_prompt {
        app.input = prompt;
        app.submit().await?;
    }

    let result = run_loop(&mut terminal, &mut app, &mut rx).await;
    let _ = terminal.show_cursor();
    result
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut TuiApp,
    rx: &mut mpsc::UnboundedReceiver<UiEvent>,
) -> Result<()> {
    // Redraw only when state actually changed, at most once per tick: the
    // previous loop redrew the whole history (markdown + line cloning) on every
    // 50ms tick even when idle, and once per streamed token while generating.
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut pending_events = false;
    loop {
        if dirty {
            terminal.draw(|f| app.draw(f))?;
            dirty = false;
        }
        if app.should_quit {
            return Ok(());
        }
        tokio::select! {
            maybe = rx.recv() => {
                if let Some(ev) = maybe {
                    app.handle_event(ev);
                }
                // Coalesce a burst of streamed deltas into one upcoming frame.
                while let Ok(ev) = rx.try_recv() {
                    app.handle_event(ev);
                }
                pending_events = true;
            }
            _ = tick.tick() => {
                let mut changed = false;
                while event::poll(Duration::ZERO)? {
                    match event::read()? {
                        Event::Key(key) => {
                            app.handle_key(key).await?;
                            changed = true;
                        }
                        Event::Paste(text) => {
                            app.insert_paste(&text);
                            changed = true;
                        }
                        Event::Mouse(mouse) if app.pending_approval.is_none() => {
                            match mouse.kind {
                                MouseEventKind::ScrollUp => app.scroll_by(-3),
                                MouseEventKind::ScrollDown => app.scroll_by(3),
                                _ => {}
                            }
                            changed = true;
                        }
                        _ => {}
                    }
                }
                if pending_events || changed {
                    pending_events = false;
                    dirty = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(id: &str) -> DisplayItem {
        DisplayItem::Tool {
            id: id.to_string(),
            name: "read_file".to_string(),
            args_brief: "path=a.rs".to_string(),
            output: String::new(),
            is_error: false,
            collapsed: true,
        }
    }

    fn thinking() -> DisplayItem {
        DisplayItem::Thinking {
            text: String::new(),
            lines: Vec::new(),
            dirty: false,
            collapsed: true,
        }
    }

    fn items() -> Vec<DisplayItem> {
        vec![
            DisplayItem::User("hi".to_string()),
            tool("1"),
            DisplayItem::Assistant {
                text: "ok".to_string(),
                lines: Vec::new(),
                dirty: false,
            },
            thinking(),
            DisplayItem::Notice("note".to_string()),
            tool("2"),
        ]
    }

    #[test]
    fn tab_cycles_collapsible_items_and_skips_plain_text() {
        let items = items();
        assert_eq!(next_selectable_index(&items, 0, true), Some(1));
        assert_eq!(next_selectable_index(&items, 1, true), Some(3));
        assert_eq!(next_selectable_index(&items, 3, true), Some(5));
        assert_eq!(next_selectable_index(&items, 5, true), Some(1));
    }

    #[test]
    fn context_header_label_shows_used_window_and_percent() {
        let stats = ContextStats {
            window: 128_000,
            system_tokens: 4_000,
            tools_tokens: 2_000,
            message_tokens: 10_000,
            message_count: 3,
            compact: Default::default(),
        };
        assert_eq!(
            context_header_label(&stats),
            "上下文:16k/128k (12.5%) · 固定6k"
        );
        let cleared = ContextStats {
            message_tokens: 0,
            message_count: 0,
            ..stats
        };
        assert_eq!(
            context_header_label(&cleared),
            "上下文:6k/128k (4.7%) · 固定6k"
        );
        let default = crate::config::CompactConfig::default();
        assert_eq!(context_usage_color(12.5, &default), Color::Cyan);
        assert_eq!(context_usage_color(65.0, &default), Color::Yellow);
        assert_eq!(context_usage_color(80.0, &default), Color::Red);
        let custom = crate::config::CompactConfig {
            soft_ratio: 0.5,
            hard_ratio: 0.7,
            ..Default::default()
        };
        assert_eq!(context_usage_color(55.0, &custom), Color::Yellow);
        assert_eq!(context_usage_color(70.0, &custom), Color::Red);
        let disabled = crate::config::CompactConfig {
            enabled: false,
            ..Default::default()
        };
        let off = ContextStats {
            compact: disabled,
            ..cleared
        };
        assert!(
            context_header_label(&off).ends_with(" · 压缩:关"),
            "{}",
            context_header_label(&off)
        );
    }

    #[test]
    fn wrapped_lines_split_by_display_width_and_keep_styles() {
        let style = Style::default().fg(Color::Red).bg(Color::Blue);
        let line = Line::from(Span::styled("abcdefg", style));
        let mut out = Vec::new();
        push_wrapped_line(&mut out, line, 3);
        let texts: Vec<String> = out
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(texts, vec!["abc", "def", "g"]);
        assert!(out
            .iter()
            .flat_map(|l| l.spans.iter())
            .all(|s| s.style == style));

        let mut wide = Vec::new();
        push_wrapped_line(&mut wide, Line::from(Span::raw("中文测试")), 4);
        let wide_texts: Vec<String> = wide
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(wide_texts, vec!["中文", "测试"]);

        let mut blank = Vec::new();
        push_wrapped_line(&mut blank, Line::default(), 10);
        assert_eq!(blank.len(), 1);
        assert!(blank[0].spans.is_empty());
    }

    #[test]
    fn render_lines_uses_usize_offsets_beyond_u16_max() {
        let mut items: Vec<DisplayItem> = (0..33_000)
            .map(|_| DisplayItem::Notice("x".into()))
            .collect();
        let (lines, starts) =
            render_display_lines(&mut items, &MarkdownRenderer::new(), Focus::Input, 0, 80);
        assert!(lines.len() > u16::MAX as usize);
        assert_eq!(starts.len(), items.len());
        assert!(starts[items.len() - 1] > u16::MAX as usize);
    }

    #[test]
    fn tab_back_cycles_reverse_and_handles_missing_selection() {
        let items = items();
        assert_eq!(next_selectable_index(&items, 5, false), Some(3));
        assert_eq!(next_selectable_index(&items, 1, false), Some(5));
        assert_eq!(next_selectable_index(&items, 4, false), Some(3));
        assert_eq!(next_selectable_index(&items, 0, false), Some(5));
        assert_eq!(next_selectable_index(&[], 0, true), None);
        let plain = vec![DisplayItem::Notice("only".to_string())];
        assert_eq!(next_selectable_index(&plain, 0, true), None);
    }
}
