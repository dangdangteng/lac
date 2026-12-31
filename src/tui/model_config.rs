use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{enable_raw_mode, EnterAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthChar;

use crate::config::{self, ModelSettings, ProviderKind};
use crate::engine::context::format_token_count;
use crate::tui::TermGuard;

pub struct SavedModelConfig {
    pub path: PathBuf,
    pub settings: ModelSettings,
}

pub enum ModelConfigOutcome {
    Saved(SavedModelConfig),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Provider,
    Model,
    BaseUrl,
    ApiKey,
    ContextWindow,
}

impl Focus {
    const ALL: [Self; 5] = [
        Self::Provider,
        Self::Model,
        Self::BaseUrl,
        Self::ApiKey,
        Self::ContextWindow,
    ];

    fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderDraft {
    provider: ProviderKind,
    model: String,
    base_url: String,
    api_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormAction {
    None,
    Save,
    Cancel,
}

pub struct ModelConfigForm {
    workdir: PathBuf,
    target: PathBuf,
    drafts: Vec<ProviderDraft>,
    provider_idx: usize,
    context_window: String,
    context_window_auto: bool,
    focus: Focus,
    cursor: usize,
    message: Option<String>,
    message_color: Color,
    discard_armed: bool,
    baseline_drafts: Vec<ProviderDraft>,
    baseline_window: String,
}

impl ModelConfigForm {
    fn new(existing: ModelSettings, workdir: PathBuf, target: PathBuf) -> Self {
        let provider_idx = ProviderKind::ALL
            .iter()
            .position(|p| *p == existing.provider)
            .unwrap_or(0);
        let drafts: Vec<ProviderDraft> = ProviderKind::ALL
            .iter()
            .enumerate()
            .map(|(idx, kind)| {
                let current = idx == provider_idx;
                let explicit_model = existing.model.trim();
                let model = if current && !explicit_model.is_empty() {
                    explicit_model.to_string()
                } else {
                    kind.default_model().to_string()
                };
                let base_url = if current {
                    existing.base_url.clone().unwrap_or_default()
                } else {
                    String::new()
                };
                let api_key = if current {
                    existing.api_key.clone().unwrap_or_default()
                } else {
                    String::new()
                };
                ProviderDraft {
                    provider: *kind,
                    model,
                    base_url,
                    api_key,
                }
            })
            .collect();
        let context_window = existing.effective_context_window().to_string();
        let context_window_auto = existing.context_window.is_none()
            || existing.context_window == Some(existing.inferred_context_window());
        let baseline_drafts = drafts.clone();
        let baseline_window = context_window.clone();
        Self {
            workdir,
            target,
            drafts,
            provider_idx,
            context_window,
            context_window_auto,
            focus: Focus::Provider,
            cursor: 0,
            message: None,
            message_color: Color::Red,
            discard_armed: false,
            baseline_drafts,
            baseline_window,
        }
    }

    fn selected_provider(&self) -> ProviderKind {
        ProviderKind::ALL[self.provider_idx.min(ProviderKind::ALL.len() - 1)]
    }

    fn active_text(&self) -> &str {
        match self.focus {
            Focus::Provider => "",
            Focus::Model => &self.drafts[self.provider_idx].model,
            Focus::BaseUrl => &self.drafts[self.provider_idx].base_url,
            Focus::ApiKey => &self.drafts[self.provider_idx].api_key,
            Focus::ContextWindow => &self.context_window,
        }
    }

    fn active_text_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            Focus::Provider => None,
            Focus::Model => Some(&mut self.drafts[self.provider_idx].model),
            Focus::BaseUrl => Some(&mut self.drafts[self.provider_idx].base_url),
            Focus::ApiKey => Some(&mut self.drafts[self.provider_idx].api_key),
            Focus::ContextWindow => Some(&mut self.context_window),
        }
    }

    fn focus_field(&mut self, focus: Focus) {
        self.focus = focus;
        self.cursor = if focus == Focus::Provider {
            0
        } else {
            self.active_text().chars().count()
        };
    }

    fn select_provider_index(&mut self, idx: usize) {
        if idx < self.drafts.len() && idx != self.provider_idx {
            self.provider_idx = idx;
            self.message = None;
            self.discard_armed = false;
            self.sync_context_window_from_model();
        }
    }

    fn sync_context_window_from_model(&mut self) {
        if !self.context_window_auto {
            return;
        }
        let draft = &self.drafts[self.provider_idx];
        let model = draft.model.trim();
        let model = if model.is_empty() {
            draft.provider.default_model()
        } else {
            model
        };
        self.context_window =
            config::infer_context_window(draft.provider, model).to_string();
    }

    fn select_provider(&mut self, delta: i32) {
        let len = self.drafts.len() as i32;
        let next = (self.provider_idx as i32 + delta).rem_euclid(len) as usize;
        self.select_provider_index(next);
    }

    fn is_dirty(&self) -> bool {
        self.drafts != self.baseline_drafts
            || (!self.context_window_auto && self.context_window != self.baseline_window)
    }

    fn set_message(&mut self, text: impl Into<String>, color: Color) {
        self.message = Some(text.into());
        self.message_color = color;
    }

    fn clear_feedback(&mut self) {
        self.message = None;
        self.message_color = Color::Red;
    }

    fn insert_paste(&mut self, text: &str) {
        if self.focus == Focus::Provider {
            return;
        }
        let clean: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if clean.is_empty() {
            return;
        }
        let cursor = self.cursor;
        if let Some(field) = self.active_text_mut() {
            let byte = char_to_byte(field, cursor);
            field.insert_str(byte, &clean);
            self.cursor += clean.chars().count();
        }
        match self.focus {
            Focus::Model => self.sync_context_window_from_model(),
            Focus::ContextWindow => self.context_window_auto = false,
            _ => {}
        }
        self.clear_feedback();
    }

    fn handle_key(&mut self, key: KeyEvent) -> FormAction {
        if key.kind == KeyEventKind::Release {
            return FormAction::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl {
            match key.code {
                KeyCode::Char('s') => return FormAction::Save,
                KeyCode::Char('c') => return FormAction::Cancel,
                KeyCode::Char('u') if self.focus != Focus::Provider => {
                    if let Some(field) = self.active_text_mut() {
                        field.clear();
                    }
                    self.cursor = 0;
                    if self.focus == Focus::ContextWindow {
                        self.context_window_auto = false;
                    } else if self.focus == Focus::Model {
                        self.sync_context_window_from_model();
                    }
                    self.clear_feedback();
                    return FormAction::None;
                }
                _ => return FormAction::None,
            }
        }
        if alt {
            return FormAction::None;
        }
        if key.code == KeyCode::Esc {
            if self.discard_armed || !self.is_dirty() {
                return FormAction::Cancel;
            }
            self.discard_armed = true;
            self.set_message(
                "有未保存的修改：再按 Esc 放弃，按其他键继续编辑",
                Color::Yellow,
            );
            return FormAction::None;
        }
        if self.discard_armed {
            self.discard_armed = false;
            if self.message_color == Color::Yellow {
                self.clear_feedback();
            }
        }
        if self.focus == Focus::Provider {
            match key.code {
                KeyCode::Left | KeyCode::Up => self.select_provider(-1),
                KeyCode::Right | KeyCode::Down => self.select_provider(1),
                KeyCode::Char(c @ '1'..='4') => {
                    self.select_provider_index((c as u8 - b'1') as usize)
                }
                KeyCode::Tab | KeyCode::Enter => self.focus_field(Focus::Model),
                KeyCode::BackTab => self.focus_field(Focus::ContextWindow),
                _ => {}
            }
            return FormAction::None;
        }
        match key.code {
            KeyCode::Tab | KeyCode::Down => self.focus_field(self.focus.next()),
            KeyCode::BackTab | KeyCode::Up => self.focus_field(self.focus.prev()),
            KeyCode::Enter => {
                if self.focus == Focus::ContextWindow {
                    return FormAction::Save;
                }
                self.focus_field(self.focus.next());
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => {
                let len = self.active_text().chars().count();
                self.cursor = (self.cursor + 1).min(len);
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.active_text().chars().count(),
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let idx = char_to_byte(self.active_text(), self.cursor - 1);
                    if let Some(field) = self.active_text_mut() {
                        field.remove(idx);
                    }
                    self.cursor -= 1;
                    self.after_text_edit();
                }
            }
            KeyCode::Delete => {
                let len = self.active_text().chars().count();
                if self.cursor < len {
                    let idx = char_to_byte(self.active_text(), self.cursor);
                    if let Some(field) = self.active_text_mut() {
                        field.remove(idx);
                    }
                    self.after_text_edit();
                }
            }
            KeyCode::Char(ch) if !ch.is_control() => {
                let idx = char_to_byte(self.active_text(), self.cursor);
                if let Some(field) = self.active_text_mut() {
                    field.insert(idx, ch);
                }
                self.cursor += 1;
                self.after_text_edit();
            }
            _ => {}
        }
        FormAction::None
    }

    fn after_text_edit(&mut self) {
        match self.focus {
            Focus::Model => self.sync_context_window_from_model(),
            Focus::ContextWindow => self.context_window_auto = false,
            _ => {}
        }
        self.clear_feedback();
    }

    fn prepare_save(&mut self) -> Option<ModelSettings> {
        let draft = self.drafts[self.provider_idx].clone();
        let model = draft.model.trim().to_string();
        if model.is_empty() {
            self.focus_field(Focus::Model);
            self.set_message("模型名称不能为空", Color::Red);
            return None;
        }
        let base_url = draft.base_url.trim().to_string();
        if !base_url.is_empty()
            && !(base_url.starts_with("http://") || base_url.starts_with("https://"))
        {
            self.focus_field(Focus::BaseUrl);
            self.set_message(
                "Base URL 需以 http:// 或 https:// 开头（留空使用默认端点）",
                Color::Red,
            );
            return None;
        }
        let Some(context_window) = parse_context_window(&self.context_window) else {
            self.focus_field(Focus::ContextWindow);
            self.set_message(
                "上下文窗口无效：请输入正整数，或 128k / 1m 等写法",
                Color::Red,
            );
            return None;
        };
        let api_key = draft.api_key.trim().to_string();
        let inferred = config::infer_context_window(draft.provider, &model);
        let context_window = if context_window == inferred {
            None
        } else {
            Some(context_window)
        };
        Some(ModelSettings {
            provider: draft.provider,
            model,
            base_url: (!base_url.is_empty()).then_some(base_url),
            api_key: (!api_key.is_empty()).then_some(api_key),
            context_window,
        })
    }

    fn draw(&self, frame: &mut Frame<'_>) {
        let full = frame.area();
        let width = full.width.saturating_sub(2).clamp(1, 88);
        let height = full.height.clamp(1, 18);
        let area = Rect::new(
            full.x + (full.width.saturating_sub(width)) / 2,
            full.y + (full.height.saturating_sub(height)) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, area);
        frame.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " 模型配置 · lac -cm ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
            area,
        );
        if width < 3 || height < 3 {
            return;
        }
        let inner = Rect::new(area.x + 1, area.y + 1, width - 2, height - 2);
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(2),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        self.draw_provider_tabs(frame, rows[0]);
        let hint = self.provider_hint();
        frame.render_widget(
            Paragraph::new(hint)
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: true }),
            rows[1],
        );
        let draft = &self.drafts[self.provider_idx];
        let provider = self.selected_provider();
        let default_url = config::provider_default_base_url(provider);
        let key_placeholder = match provider.api_key_env() {
            Some(env) => format!("留空使用环境变量 {env}"),
            None => "本地 Ollama 无需 API Key".to_string(),
        };
        self.draw_field(
            frame,
            rows[3],
            rows[4],
            "模型名称 *",
            Focus::Model,
            &draft.model,
            false,
            "",
        );
        self.draw_field(
            frame,
            rows[5],
            rows[6],
            "Base URL（可选，留空使用默认端点）",
            Focus::BaseUrl,
            &draft.base_url,
            false,
            &format!("默认：{default_url}"),
        );
        self.draw_field(
            frame,
            rows[7],
            rows[8],
            "API Key（可选；输入仅以圆点显示，Ctrl+U 清空）",
            Focus::ApiKey,
            &draft.api_key,
            true,
            &key_placeholder,
        );
        let model_for_window = if draft.model.trim().is_empty() {
            provider.default_model()
        } else {
            draft.model.trim()
        };
        let inferred_window = config::infer_context_window(provider, model_for_window);
        let window_hint = if self.context_window_auto {
            format!(
                "按当前模型自动推断（{}）；手动修改将写入 context_window",
                format_token_count(inferred_window)
            )
        } else {
            format!(
                "已手动指定；当前模型推断为 {}（留空自动由模型决定）",
                format_token_count(inferred_window)
            )
        };
        self.draw_field(
            frame,
            rows[9],
            rows[10],
            "上下文窗口（tokens，支持 128k / 1m 写法）",
            Focus::ContextWindow,
            &self.context_window,
            false,
            &window_hint,
        );

        if let Some(message) = &self.message {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!("! {message}"),
                    Style::default()
                        .fg(self.message_color)
                        .add_modifier(Modifier::BOLD),
                ))),
                rows[12],
            );
        }
        let mut target_note = format!("保存到：{}（保留其它配置项）", display_path(&self.target));
        if self.workdir.join(".lac").join("config.toml").exists() {
            target_note.push_str(" · 项目配置中的 provider/model 会覆盖全局");
        }
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                target_note,
                Style::default().fg(Color::DarkGray),
            ))),
            rows[13],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Tab/↑↓ 切换字段 · ←→ 选类型/移光标 · Enter 下一步/保存 · Ctrl+S 保存 · Esc 取消",
                Style::default().fg(Color::Gray),
            ))),
            rows[14],
        );
    }

    fn draw_provider_tabs(&self, frame: &mut Frame<'_>, area: Rect) {
        let mut spans = vec![Span::styled("类型：", Style::default().fg(Color::DarkGray))];
        for (idx, kind) in ProviderKind::ALL.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::raw("  "));
            }
            let selected = idx == self.provider_idx;
            let focused = self.focus == Focus::Provider && selected;
            let marker = if selected { "●" } else { "○" };
            let style = if focused {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else if selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            spans.push(Span::styled(format!("{marker} {}", kind.label()), style));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn provider_hint(&self) -> String {
        let kind = self.selected_provider();
        let env_hint = match kind.api_key_env() {
            Some(name) => format!("Key 环境变量 {name}"),
            None => "无需 API Key".to_string(),
        };
        format!(
            "默认模型 {} · 默认端点 {} · {}",
            kind.default_model(),
            config::provider_default_base_url(kind),
            env_hint
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_field(
        &self,
        frame: &mut Frame<'_>,
        label_area: Rect,
        input_area: Rect,
        label: &str,
        field: Focus,
        value: &str,
        mask: bool,
        placeholder: &str,
    ) {
        let active = self.focus == field;
        let label_style = if active {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let prefix = if active { "▸ " } else { "  " };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("{prefix}{label}"),
                label_style,
            ))),
            label_area,
        );
        let bg = if active {
            Color::Rgb(52, 58, 72)
        } else {
            Color::Rgb(36, 38, 44)
        };
        let shown = if mask {
            mask_secret(value)
        } else {
            value.to_string()
        };
        let empty = shown.is_empty();
        let text = if empty && !active {
            placeholder.to_string()
        } else {
            shown
        };
        let chars: Vec<char> = text.chars().collect();
        let cursor = if active {
            self.cursor.min(chars.len())
        } else {
            0
        };
        let avail = input_area.width.saturating_sub(2).max(1) as usize;
        let mut start = 0usize;
        while start < cursor && slice_width(&chars[start..cursor]) >= avail {
            start += 1;
        }
        let visible: String = chars[start..].iter().collect();
        let col = if active {
            slice_width(&chars[start..cursor])
        } else {
            0
        };
        let fg = if empty && !active {
            Color::DarkGray
        } else if active {
            Color::White
        } else {
            Color::Gray
        };
        let line = Line::from(Span::styled(
            format!(" {visible}"),
            Style::default().fg(fg).bg(bg),
        ));
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(bg)),
            input_area,
        );
        if active && !input_area.is_empty() {
            let x = (input_area.x + 1 + col as u16)
                .min(input_area.x + input_area.width.saturating_sub(1));
            frame.set_cursor_position((x, input_area.y));
        }
    }
}

fn parse_context_window(input: &str) -> Option<usize> {
    let s = input.trim().to_ascii_lowercase().replace('_', "");
    if s.is_empty() {
        return None;
    }
    let (digits, multiplier) = if let Some(prefix) = s.strip_suffix('m') {
        (prefix, 1_000_000usize)
    } else if let Some(prefix) = s.strip_suffix('k') {
        (prefix, 1_000usize)
    } else {
        (s.as_str(), 1usize)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let base: usize = digits.parse().ok()?;
    let value = base.checked_mul(multiplier)?;
    (value > 0).then_some(value)
}

fn mask_secret(value: &str) -> String {
    "•".repeat(value.chars().count())
}

fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len())
}

fn slice_width(chars: &[char]) -> usize {
    chars
        .iter()
        .map(|c| UnicodeWidthChar::width(*c).unwrap_or(0))
        .sum()
}

fn display_path(path: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

/// Runs the standalone model config popup (`lac -cm`) on the alternate screen.
pub fn run_model_config(workdir: &Path) -> Result<ModelConfigOutcome> {
    let target = config::global_config_path()
        .ok_or_else(|| anyhow!("无法确定用户主目录（~/.lac），无法保存模型配置"))?;
    let existing = ModelSettings::load_global()?;
    let mut form = ModelConfigForm::new(existing, workdir.to_path_buf(), target);
    enable_raw_mode()?;
    let _guard = TermGuard;
    {
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            crossterm::event::EnableBracketedPaste
        )?;
    }
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let result = event_loop(&mut terminal, &mut form);
    let _ = terminal.show_cursor();
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    form: &mut ModelConfigForm,
) -> Result<ModelConfigOutcome> {
    terminal.draw(|frame| form.draw(frame))?;
    loop {
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => match form.handle_key(key) {
                FormAction::None => {}
                FormAction::Cancel => return Ok(ModelConfigOutcome::Cancelled),
                FormAction::Save => {
                    if let Some(settings) = form.prepare_save() {
                        match settings.save_global() {
                            Ok(path) => {
                                return Ok(ModelConfigOutcome::Saved(SavedModelConfig {
                                    path,
                                    settings,
                                }))
                            }
                            Err(err) => {
                                form.set_message(format!("保存失败：{err:#}"), Color::Red);
                            }
                        }
                    }
                }
            },
            Event::Paste(text) => form.insert_paste(&text),
            Event::Resize(_, _) => {}
            _ => continue,
        }
        terminal.draw(|frame| form.draw(frame))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn form(existing: ModelSettings) -> ModelConfigForm {
        ModelConfigForm::new(
            existing,
            PathBuf::from("/tmp/lac-modal-work"),
            PathBuf::from("/tmp/lac-modal-home/.lac/config/config.toml"),
        )
    }

    fn default_existing() -> ModelSettings {
        ModelSettings {
            provider: ProviderKind::OpenAi,
            model: String::new(),
            base_url: None,
            api_key: None,
            context_window: None,
        }
    }

    #[test]
    fn parses_context_window_numbers_and_suffixes() {
        assert_eq!(parse_context_window("128000"), Some(128_000));
        assert_eq!(parse_context_window("128k"), Some(128_000));
        assert_eq!(parse_context_window(" 1M "), Some(1_000_000));
        assert_eq!(parse_context_window("128_000"), Some(128_000));
        assert_eq!(parse_context_window("0"), None);
        assert_eq!(parse_context_window("abc"), None);
        assert_eq!(parse_context_window("-1"), None);
        assert_eq!(parse_context_window("12x"), None);
        assert_eq!(parse_context_window(""), None);
        assert_eq!(parse_context_window("999999999999999999999m"), None);
    }

    #[test]
    fn new_form_prefills_active_provider_and_defaults() {
        let existing = ModelSettings {
            provider: ProviderKind::Anthropic,
            model: String::new(),
            base_url: None,
            api_key: Some("sk-ant-existing".into()),
            context_window: Some(1_000_000),
        };
        let f = form(existing);
        assert_eq!(f.selected_provider(), ProviderKind::Anthropic);
        assert_eq!(f.focus, Focus::Provider);
        assert!(!f.is_dirty());
        assert_eq!(f.drafts[0].provider, ProviderKind::OpenAi);
        assert_eq!(f.drafts[0].model, "gpt-4o");
        assert_eq!(f.drafts[1].model, "claude-sonnet-4-20250514");
        assert_eq!(f.drafts[1].api_key, "sk-ant-existing");
        assert_eq!(f.context_window, "1000000");
        assert!(!f.context_window_auto);
    }

    #[test]
    fn switching_provider_keeps_per_provider_drafts() {
        let mut f = form(default_existing());
        assert_eq!(f.selected_provider(), ProviderKind::OpenAi);
        assert_eq!(f.handle_key(key(KeyCode::Right)), FormAction::None);
        assert_eq!(f.selected_provider(), ProviderKind::Anthropic);
        assert_eq!(f.handle_key(key(KeyCode::Enter)), FormAction::None);
        assert_eq!(f.focus, Focus::Model);
        assert!(!f.is_dirty());
        for ch in "claude-x".chars() {
            f.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(f.drafts[1].model, "claude-sonnet-4-20250514claude-x");
        assert!(f.is_dirty());
        f.handle_key(key(KeyCode::Esc));
        assert_eq!(f.handle_key(key(KeyCode::BackTab)), FormAction::None);
        assert_eq!(f.focus, Focus::Provider);
        assert_eq!(f.handle_key(key(KeyCode::Left)), FormAction::None);
        assert_eq!(f.selected_provider(), ProviderKind::OpenAi);
        assert_eq!(f.drafts[0].model, "gpt-4o");
        assert_eq!(f.drafts[1].model, "claude-sonnet-4-20250514claude-x");
    }

    #[test]
    fn validation_reports_actionable_messages_and_builds_settings() {
        let mut f = form(default_existing());
        f.focus_field(Focus::Model);
        f.handle_key(key(KeyCode::Char('x')));
        assert_eq!(f.prepare_save().unwrap().model, "gpt-4ox");

        let mut f = form(default_existing());
        f.focus_field(Focus::Model);
        f.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(f.prepare_save().is_none());
        assert_eq!(f.focus, Focus::Model);
        assert!(f.message.as_deref().unwrap().contains("模型名称不能为空"));

        let mut f = form(default_existing());
        f.drafts[0].base_url = "api.example.com/v1".into();
        assert!(f.prepare_save().is_none());
        assert_eq!(f.focus, Focus::BaseUrl);
        assert!(f.message.as_deref().unwrap().contains("http://"));

        let mut f = form(default_existing());
        f.context_window = "0".into();
        assert!(f.prepare_save().is_none());
        assert_eq!(f.focus, Focus::ContextWindow);
        assert!(f.message.as_deref().unwrap().contains("上下文窗口"));

        let mut f = form(default_existing());
        f.drafts[0].model = "  gpt-4.1  ".into();
        f.drafts[0].base_url = "  https://api.example.com/v1  ".into();
        f.drafts[0].api_key = "  sk-test  ".into();
        f.context_window = "1m".into();
        let settings = f.prepare_save().unwrap();
        assert_eq!(settings.provider, ProviderKind::OpenAi);
        assert_eq!(settings.model, "gpt-4.1");
        assert_eq!(
            settings.base_url.as_deref(),
            Some("https://api.example.com/v1")
        );
        assert_eq!(settings.api_key.as_deref(), Some("sk-test"));
        assert_eq!(settings.context_window, Some(1_000_000));
    }

    #[test]
    fn context_window_follows_selected_model_until_manually_overridden() {
        let existing = ModelSettings {
            provider: ProviderKind::Magpie,
            model: "group/freeauto".into(),
            base_url: None,
            api_key: None,
            context_window: None,
        };
        let mut f = form(existing);
        assert!(f.context_window_auto);
        assert_eq!(f.context_window, "1048576");
        f.handle_key(key(KeyCode::Right));
        assert_eq!(f.selected_provider(), ProviderKind::OpenAi);
        assert_eq!(f.context_window, "128000");
        f.handle_key(key(KeyCode::Right));
        assert_eq!(f.selected_provider(), ProviderKind::Anthropic);
        assert_eq!(f.context_window, "200000");

        f.handle_key(key(KeyCode::BackTab));
        assert_eq!(f.focus, Focus::ContextWindow);
        f.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(!f.context_window_auto);
        for ch in "128k".chars() {
            f.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(f.prepare_save().unwrap().context_window, Some(128_000));
        f.focus_field(Focus::Provider);
        f.handle_key(key(KeyCode::Right));
        assert_eq!(f.selected_provider(), ProviderKind::Ollama);
        assert_eq!(f.context_window, "128k");
    }

    #[test]
    fn escape_confirms_before_discarding_dirty_changes() {
        let mut f = form(default_existing());
        assert_eq!(f.handle_key(key(KeyCode::Esc)), FormAction::Cancel);

        let mut f = form(default_existing());
        f.focus_field(Focus::Model);
        f.handle_key(key(KeyCode::End));
        f.handle_key(key(KeyCode::Char('x')));
        assert_eq!(f.handle_key(key(KeyCode::Esc)), FormAction::None);
        assert!(f.discard_armed);
        assert!(f.message.as_deref().unwrap().contains("未保存"));
        assert_eq!(f.handle_key(key(KeyCode::Char('y'))), FormAction::None);
        assert!(!f.discard_armed);
        assert_eq!(f.handle_key(key(KeyCode::Esc)), FormAction::None);
        assert_eq!(f.handle_key(key(KeyCode::Esc)), FormAction::Cancel);
    }

    #[test]
    fn masked_api_key_never_renders_plain_text() {
        assert_eq!(mask_secret("sk-secret"), "•••••••••");
        assert_eq!(mask_secret(""), "");
        let existing = ModelSettings {
            api_key: Some("sk-super-secret".into()),
            ..default_existing()
        };
        let f = form(existing);
        assert_eq!(f.drafts[0].api_key, "sk-super-secret");
        assert!(!mask_secret(&f.drafts[0].api_key).contains("secret"));
    }

    #[test]
    fn prepare_and_save_writes_selected_model_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut f =
            ModelConfigForm::new(default_existing(), PathBuf::from("/tmp/work"), path.clone());
        f.handle_key(key(KeyCode::Down));
        f.handle_key(key(KeyCode::Down));
        f.handle_key(key(KeyCode::Enter));
        f.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for ch in "llama3.2".chars() {
            f.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(f.selected_provider(), ProviderKind::Ollama);
        let settings = f.prepare_save().unwrap();
        assert_eq!(settings.provider, ProviderKind::Ollama);
        assert_eq!(settings.model, "llama3.2");
        settings.save_to(&path).unwrap();
        let loaded = ModelSettings::load_from(&path).unwrap();
        assert_eq!(loaded.provider, ProviderKind::Ollama);
        assert_eq!(loaded.model, "llama3.2");
        assert_eq!(loaded.base_url, None);
        assert_eq!(loaded.api_key, None);
    }

    #[test]
    fn draw_renders_popup_fields_and_masks_key() {
        let existing = ModelSettings {
            api_key: Some("sk-visible-secret".into()),
            model: "gpt-4o".into(),
            ..default_existing()
        };
        let f = form(existing);
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| f.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let content: String = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<Vec<_>>()
            .join("");
        let compact: String = content.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(compact.contains("模型配置"), "{content:?}");
        assert!(compact.contains("OpenAI"));
        assert!(compact.contains("Anthropic"));
        assert!(compact.contains("Ollama"));
        assert!(compact.contains("Magpie"));
        assert!(compact.contains("模型名称"));
        assert!(compact.contains("上下文窗口"));
        assert!(!compact.contains("sk-visible-secret"));
        assert!(compact.contains("••••"));
    }
}
