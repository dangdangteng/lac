use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::{Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

const CODE_BG: Color = Color::Rgb(28, 31, 40);

/// Reasoning is rendered in a distinct blue tint; normal assistant output keeps
/// the terminal foreground so the two are easy to tell apart.
pub const THINKING_COLOR: Color = Color::Blue;

struct HighlightAssets {
    syntax_set: SyntaxSet,
    theme: Theme,
}

pub struct MarkdownRenderer {
    /// Syntect's default syntax/theme dumps are megabyte-scale to parse; most
    /// sessions never render a fenced code block, so load them on first use.
    assets: OnceLock<HighlightAssets>,
}

impl Default for MarkdownRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkdownRenderer {
    pub fn new() -> Self {
        Self {
            assets: OnceLock::new(),
        }
    }

    fn assets(&self) -> &HighlightAssets {
        self.assets.get_or_init(|| {
            let syntax_set = SyntaxSet::load_defaults_newlines();
            let themes = ThemeSet::load_defaults();
            let theme = themes
                .themes
                .get("base16-ocean.dark")
                .or_else(|| themes.themes.values().next())
                .cloned()
                .unwrap_or_default();
            HighlightAssets { syntax_set, theme }
        })
    }

    /// Render model reasoning with Markdown + fenced-code highlighting, tinting
    /// prose in a single distinct color while keeping code syntax colors.
    pub fn render_thinking(&self, input: &str) -> Vec<Line<'static>> {
        self.render_inner(input, true)
    }

    pub fn render(&self, input: &str) -> Vec<Line<'static>> {
        self.render_inner(input, false)
    }

    fn render_inner(&self, input: &str, thinking: bool) -> Vec<Line<'static>> {
        let mut opts = Options::empty();
        opts.insert(Options::ENABLE_TABLES);
        opts.insert(Options::ENABLE_TASKLISTS);
        opts.insert(Options::ENABLE_STRIKETHROUGH);
        // Stream events lazily instead of collecting a Vec<Event> for the whole
        // answer on every streaming redraw.
        let mut iter = Parser::new_ext(input, opts).peekable();
        let mut out = Vec::new();
        let mut state = RenderState::default();
        while let Some(event) = iter.next() {
            match &event {
                Event::Start(tag) => match tag {
                    Tag::Paragraph => {
                        state.push_style(Style::default());
                        state.begin_line();
                    }
                    Tag::Heading { level, .. } => {
                        state.flush_line(&mut out);
                        let size = *level as u8;
                        state.prefix = format!("{} ", "#".repeat(size as usize));
                        state.push_style(
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        );
                    }
                    Tag::CodeBlock(kind) => {
                        state.flush_line(&mut out);
                        let lang = match kind {
                            CodeBlockKind::Fenced(s) => s.to_string(),
                            CodeBlockKind::Indented => String::new(),
                        };
                        if !lang.is_empty() {
                            out.push(Line::from(Span::styled(
                                format!("  ⟶ {lang}"),
                                Style::default().fg(Color::Yellow),
                            )));
                        }
                        let mut code = String::new();
                        while let Some(peeked) = iter.peek() {
                            if matches!(peeked, Event::End(TagEnd::CodeBlock)) {
                                break;
                            }
                            if let Event::Text(t) = iter.next().unwrap() {
                                code.push_str(&t);
                            }
                        }
                        let _ = iter.next(); // consume End(TagEnd::CodeBlock)
                        out.extend(self.highlight_code(&code, &lang));
                        continue;
                    }
                    Tag::List(start) => {
                        state.list_stack.push(*start);
                    }
                    Tag::Item => {
                        state.flush_line(&mut out);
                        let depth = state.list_stack.len().saturating_sub(1);
                        let marker = match state.list_stack.last_mut() {
                            Some(Some(n)) => {
                                let s = format!("{n}. ");
                                *n += 1;
                                s
                            }
                            _ => "• ".to_string(),
                        };
                        state.pending_prefix.push_str(&"  ".repeat(depth));
                        state.pending_prefix.push_str(&marker);
                        state.push_style(Style::default());
                    }
                    Tag::BlockQuote(_) => {
                        state.pending_prefix.push_str("│ ");
                        state.push_style(Style::default().fg(Color::DarkGray));
                    }
                    Tag::Strong => state.push_style(Style::default().add_modifier(Modifier::BOLD)),
                    Tag::Emphasis => {
                        state.push_style(Style::default().add_modifier(Modifier::ITALIC))
                    }
                    Tag::Strikethrough => {
                        state.push_style(Style::default().add_modifier(Modifier::CROSSED_OUT))
                    }
                    Tag::Link { dest_url, .. } => {
                        state.push_style(
                            Style::default()
                                .fg(Color::Blue)
                                .add_modifier(Modifier::UNDERLINED),
                        );
                        state.pending_link = dest_url.to_string();
                    }
                    Tag::Table(_) => {}
                    Tag::TableHead | Tag::TableRow => {
                        state.flush_line(&mut out);
                        state.table_cells.clear();
                    }
                    Tag::TableCell => {
                        state.in_table_cell = true;
                        state.table_cell_buf.clear();
                    }
                    _ => {}
                },
                Event::End(tag) => match tag {
                    TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item => {
                        state.flush_line(&mut out);
                        state.pop_style();
                        if matches!(tag, TagEnd::Item) {
                            state.pending_prefix.clear();
                        }
                    }
                    TagEnd::CodeBlock => {}
                    TagEnd::BlockQuote(_) => state.pop_style(),
                    TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => state.pop_style(),
                    TagEnd::Link => {
                        if !state.pending_link.is_empty() {
                            state.current.push(Span::styled(
                                format!(" ({})", state.pending_link),
                                Style::default().fg(Color::DarkGray),
                            ));
                            state.pending_link.clear();
                        }
                        state.pop_style();
                    }
                    TagEnd::List(_) => {
                        state.list_stack.pop();
                        if state.list_stack.is_empty() {
                            // Blank line after a finished list for readability.
                            out.push(Line::default());
                        }
                    }
                    TagEnd::TableHead => {
                        state.flush_line(&mut out);
                        let row = state.table_cells.join(" │ ");
                        out.push(Line::from(Span::styled(
                            format!("  {row}"),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        )));
                        out.push(Line::from(Span::styled(
                            format!("  {}", "─".repeat(row.chars().count().max(8))),
                            Style::default().fg(Color::DarkGray),
                        )));
                        state.table_cells.clear();
                    }
                    TagEnd::TableRow => {
                        state.flush_line(&mut out);
                        let row = state.table_cells.join(" │ ");
                        out.push(Line::from(Span::styled(
                            format!("  {row}"),
                            Style::default().fg(Color::Reset),
                        )));
                        state.table_cells.clear();
                    }
                    TagEnd::TableCell => {
                        state.in_table_cell = false;
                        state
                            .table_cells
                            .push(state.table_cell_buf.trim().to_string());
                        state.table_cell_buf.clear();
                    }
                    TagEnd::Table => {}
                    _ => {}
                },
                Event::Text(text) => {
                    if state.in_table_cell() {
                        state.table_cell_buf.push_str(text);
                    } else {
                        state.append_text(text);
                    }
                }
                Event::Code(code) => {
                    state.current.push(Span::styled(
                        code.to_string(),
                        Style::default().fg(Color::Cyan).bg(Color::DarkGray),
                    ));
                }
                Event::SoftBreak | Event::HardBreak => state.flush_line(&mut out),
                Event::Rule => out.push(Line::from(Span::styled(
                    "─".repeat(48),
                    Style::default().fg(Color::DarkGray),
                ))),
                Event::TaskListMarker(done) => {
                    state.append_text(if *done { "[✓] " } else { "[ ] " });
                }
                _ => {}
            }
        }
        state.flush_line(&mut out);
        while out.last().map(|l| l.spans.is_empty()).unwrap_or(false) {
            out.pop();
        }
        if thinking {
            for line in &mut out {
                for span in &mut line.spans {
                    if span.style.bg != Some(CODE_BG) {
                        span.style.fg = Some(THINKING_COLOR);
                        span.style.add_modifier.insert(Modifier::ITALIC);
                    }
                }
            }
        }
        out
    }

    fn highlight_code(&self, code: &str, lang: &str) -> Vec<Line<'static>> {
        let HighlightAssets { syntax_set, theme } = self.assets();
        let syntax = syntax_set
            .find_syntax_by_token(lang)
            .or_else(|| syntax_set.find_syntax_by_first_line(code.lines().next().unwrap_or("")))
            .unwrap_or_else(|| syntax_set.find_syntax_plain_text());
        let mut highlighter = HighlightLines::new(syntax, theme);
        let mut lines = Vec::new();
        for raw in LinesWithEndings::from(code.trim_end_matches('\n')) {
            let Ok(spans) = highlighter.highlight_line(raw, syntax_set) else {
                lines.push(Line::from(Span::styled(
                    format!("  {raw}"),
                    Style::default().bg(CODE_BG),
                )));
                continue;
            };
            let mut styled = vec![Span::styled("  ", Style::default().bg(CODE_BG))];
            for (style, text) in spans {
                let fg = Color::Rgb(style.foreground.r, style.foreground.g, style.foreground.b);
                styled.push(Span::styled(
                    text.to_string(),
                    Style::default().fg(fg).bg(CODE_BG),
                ));
            }
            lines.push(Line::from(styled));
        }
        lines
    }
}

#[derive(Default)]
struct RenderState {
    pending_lines: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    prefix: String,
    pending_prefix: String,
    pending_link: String,
    style_stack: Vec<Style>,
    list_stack: Vec<Option<u64>>,
    table_cells: Vec<String>,
    table_cell_buf: String,
    in_table_cell: bool,
}

impl RenderState {
    fn begin_line(&mut self) {
        if !self.pending_prefix.is_empty() {
            let prefix = std::mem::take(&mut self.pending_prefix);
            self.current
                .push(Span::styled(prefix, self.current_style().fg(Color::Cyan)));
        } else if !self.prefix.is_empty() {
            let prefix = std::mem::take(&mut self.prefix);
            self.current
                .push(Span::styled(prefix, self.current_style()));
        }
    }

    fn append_text(&mut self, text: &str) {
        self.begin_line();
        let style = self.current_style();
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                // Keep the finished line (the old code flushed it into a
                // discarded temporary Vec, losing text before the newline).
                self.finish_line();
                self.begin_line();
            }
            if !part.is_empty() {
                self.current.push(Span::styled(part.to_string(), style));
            }
        }
    }

    /// Moves the in-progress line into `pending_lines` so it survives until the
    /// next `flush_line`.
    fn finish_line(&mut self) {
        if !self.current.is_empty() {
            self.pending_lines
                .push(Line::from(std::mem::take(&mut self.current)));
        }
    }

    fn in_table_cell(&self) -> bool {
        self.in_table_cell
    }

    fn flush_line(&mut self, out: &mut Vec<Line<'static>>) {
        self.flush_line_into(out);
    }

    fn flush_line_into(&mut self, out: &mut Vec<Line<'static>>) {
        if !self.pending_lines.is_empty() {
            out.append(&mut self.pending_lines);
        }
        if !self.current.is_empty() {
            out.push(Line::from(std::mem::take(&mut self.current)));
        }
    }

    fn current_style(&self) -> Style {
        self.style_stack.last().copied().unwrap_or_default()
    }

    fn push_style(&mut self, style: Style) {
        let merged = self.current_style().patch(style);
        self.style_stack.push(merged);
    }

    fn pop_style(&mut self) {
        self.style_stack.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_heading_list_and_inline_code() {
        let r = MarkdownRenderer::new();
        let lines = r.render("# 标题\n\n- 项目 `src/main.rs`\n- **粗体** 与 *斜体*\n");
        let text: String = lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("# 标题"));
        assert!(text.contains("src/main.rs"));
        assert!(text.contains("粗体"));
        assert!(lines.iter().any(|l| l
            .spans
            .iter()
            .any(|s| s.style.add_modifier.contains(Modifier::BOLD))));
    }

    #[test]
    fn renders_highlighted_code_block() {
        let r = MarkdownRenderer::new();
        let lines = r.render("```rust\nfn main() { let x = 42; }\n```\n");
        let text: String = lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("fn main"));
        assert!(lines
            .iter()
            .any(|l| l.spans.iter().any(|s| s.style.bg == Some(CODE_BG))));
    }

    #[test]
    fn append_text_with_embedded_newline_keeps_all_lines() {
        let mut state = RenderState::default();
        state.append_text("first\nsecond");
        let mut out = Vec::new();
        state.flush_line(&mut out);
        let text: Vec<String> = out.iter().map(|l| l.to_string()).collect();
        assert_eq!(text, vec!["first", "second"]);
    }

    #[test]
    fn thinking_render_tints_prose_and_keeps_code_highlight_colors() {
        let r = MarkdownRenderer::new();
        let lines =
            r.render_thinking("分析 `src/main.rs`\n\n```rust\nfn main() { let x = 42; }\n```\n");
        let prose: Vec<_> = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| !s.content.is_empty() && s.style.bg != Some(CODE_BG))
            .collect();
        assert!(!prose.is_empty());
        assert!(prose.iter().all(|s| s.style.fg == Some(THINKING_COLOR)
            && s.style.add_modifier.contains(Modifier::ITALIC)));
        let code_spans: Vec<_> = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.style.bg == Some(CODE_BG) && !s.content.trim().is_empty())
            .collect();
        assert!(!code_spans.is_empty());
        assert!(code_spans
            .iter()
            .any(|s| s.style.fg.is_some() && s.style.fg != Some(THINKING_COLOR)));
    }

    #[test]
    fn renders_table() {
        let r = MarkdownRenderer::new();
        let lines = r.render("| A | B |\n|---|---|\n| 1 | 2 |\n");
        let text: String = lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("A │ B"), "got: {text:?}");
        assert!(text.contains("1 │ 2"));
    }
}
