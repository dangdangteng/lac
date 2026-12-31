use std::io::{IsTerminal, Write};

use clap::ValueEnum;

use crate::config::Config;
use crate::engine::AgentEvent;
use crate::session::SessionInfo;

pub fn banner(config: &Config) {
    let instance = config
        .instance
        .as_deref()
        .map(|i| format!("  ·  实例: {i}"))
        .unwrap_or_default();
    println!(
        "\x1b[1mlac\x1b[0m  ·  {} / {}  ·  权限: {}{}  ·  输入 /help 查看命令（/ 后按 Tab 补全）",
        config
            .provider
            .to_possible_value()
            .map(|v| v.get_name().to_string())
            .unwrap_or_default(),
        config.effective_model(),
        config
            .approval
            .to_possible_value()
            .map(|v| v.get_name().to_string())
            .unwrap_or_default(),
        instance,
    );
}

/// Streaming state for the inline renderer. Thinking is rendered dimmed on its
/// own line and closed before answer text, tool calls or notices start.
///
/// Like pi's print mode, stdout is reserved for the answer text when it is not
/// an interactive terminal: thinking, tool trace, notices and run stats move to
/// stderr, so pipes and agent callers never receive reasoning as answer text.
pub struct InlineState {
    text_printed: bool,
    thinking_open: bool,
    answer_only: bool,
    out_tty: bool,
    err_tty: bool,
}

impl Default for InlineState {
    fn default() -> Self {
        Self {
            text_printed: false,
            thinking_open: false,
            answer_only: false,
            out_tty: true,
            err_tty: true,
        }
    }
}

impl InlineState {
    /// Detects output lanes from the real streams: an interactive terminal
    /// keeps everything inline on stdout; redirected/piped stdout carries only
    /// the answer text and the rest goes to stderr.
    pub fn detect() -> Self {
        let out_tty = std::io::stdout().is_terminal();
        Self {
            answer_only: !out_tty,
            out_tty,
            err_tty: std::io::stderr().is_terminal(),
            ..Default::default()
        }
    }
}

/// Where each kind of output goes. `answer` is always stdout; `side` is stdout
/// for interactive terminals and stderr when stdout is answer-only.
struct Lanes<'a, O: Write, E: Write> {
    out: &'a mut O,
    err: &'a mut E,
    answer_only: bool,
    out_tty: bool,
    err_tty: bool,
}

impl<O: Write, E: Write> Lanes<'_, O, E> {
    fn side_tty(&self) -> bool {
        if self.answer_only {
            self.err_tty
        } else {
            self.out_tty
        }
    }

    fn side(&mut self, text: &str) {
        if self.answer_only {
            let _ = self.err.write_all(text.as_bytes());
            let _ = self.err.flush();
        } else {
            let _ = self.out.write_all(text.as_bytes());
            let _ = self.out.flush();
        }
    }

    fn answer(&mut self, text: &str) {
        let _ = self.out.write_all(text.as_bytes());
        let _ = self.out.flush();
    }

    /// A newline-terminated side-band line, colored only on a TTY.
    fn side_line(&mut self, code: &str, body: &str) {
        if self.side_tty() {
            let text = format!("\x1b[{code}m{body}\x1b[0m\n");
            self.side(&text);
        } else {
            let text = format!("{body}\n");
            self.side(&text);
        }
    }
}

fn close_thinking<O: Write, E: Write>(state: &mut InlineState, lanes: &mut Lanes<'_, O, E>) {
    if state.thinking_open {
        if lanes.side_tty() {
            lanes.side("\x1b[0m\n");
        } else {
            lanes.side("\n");
        }
        state.thinking_open = false;
    }
}

fn render_event<O: Write, E: Write>(
    event: &AgentEvent,
    state: &mut InlineState,
    lanes: &mut Lanes<'_, O, E>,
) {
    match event {
        AgentEvent::ThinkingDelta(delta) => {
            if state.text_printed {
                lanes.answer("\n");
                state.text_printed = false;
            }
            let tty = lanes.side_tty();
            if !state.thinking_open {
                lanes.side(if tty {
                    "\x1b[2m✎ 思考: "
                } else {
                    "✎ 思考: "
                });
                state.thinking_open = true;
            }
            if tty {
                let text = format!("\x1b[2m{delta}");
                lanes.side(&text);
            } else {
                lanes.side(delta);
            }
        }
        AgentEvent::TextDelta(delta) => {
            close_thinking(state, lanes);
            lanes.answer(delta);
            state.text_printed = true;
        }
        AgentEvent::ToolStart {
            name, args_brief, ..
        } => {
            close_thinking(state, lanes);
            if state.text_printed {
                lanes.answer("\n");
                state.text_printed = false;
            }
            lanes.side_line("36", &format!("⏺ {}({})", name, args_brief));
        }
        AgentEvent::ToolEnd {
            name,
            output,
            is_error,
            ..
        } => {
            close_thinking(state, lanes);
            let status = if *is_error { "失败" } else { "完成" };
            let mut body = format!("  [{name} {status}]");
            let lines: Vec<&str> = output.lines().collect();
            for line in lines.iter().take(8) {
                let preview: String = line.chars().take(180).collect();
                body.push_str(&format!("\n  {preview}"));
            }
            if lines.len() > 8 {
                body.push_str(&format!("\n  ... (共 {} 行)", lines.len()));
            }
            lanes.side_line(if *is_error { "31" } else { "90" }, &body);
        }
        AgentEvent::Notice(note) => {
            close_thinking(state, lanes);
            if state.text_printed {
                lanes.answer("\n");
                state.text_printed = false;
            }
            lanes.side_line("33", &format!("• {note}"));
        }
        AgentEvent::ContextStats(_) => {}
    }
}

fn render_finish<O: Write, E: Write>(state: &mut InlineState, lanes: &mut Lanes<'_, O, E>) {
    close_thinking(state, lanes);
    if state.text_printed {
        lanes.answer("\n");
        state.text_printed = false;
    }
}

/// Renders one agent event to stdout/stderr according to the detected lanes.
pub fn handle_event(event: &AgentEvent, state: &mut InlineState) {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    let mut lanes = Lanes {
        out: &mut out,
        err: &mut err,
        answer_only: state.answer_only,
        out_tty: state.out_tty,
        err_tty: state.err_tty,
    };
    render_event(event, state, &mut lanes);
}

pub fn finish_text(state: &mut InlineState) {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    let mut lanes = Lanes {
        out: &mut out,
        err: &mut err,
        answer_only: state.answer_only,
        out_tty: state.out_tty,
        err_tty: state.err_tty,
    };
    render_finish(state, &mut lanes);
}

/// Gray status note (`• ...`): stdout on an interactive terminal, stderr when
/// stdout carries only the answer text.
pub fn status_note(text: &str) {
    if std::io::stdout().is_terminal() {
        println!("\x1b[90m• {text}\x1b[0m");
    } else if std::io::stderr().is_terminal() {
        eprintln!("\x1b[90m• {text}\x1b[0m");
    } else {
        eprintln!("• {text}");
    }
}

/// Gray side-band status line (resume notice, run stats).
pub fn status_line(line: &str) {
    if std::io::stdout().is_terminal() {
        println!("\x1b[90m{line}\x1b[0m");
    } else if std::io::stderr().is_terminal() {
        eprintln!("\x1b[90m{line}\x1b[0m");
    } else {
        eprintln!("{line}");
    }
}

pub fn print_error(err: &anyhow::Error) {
    eprintln!("\x1b[31m错误: {err:#}\x1b[0m");
}

pub fn print_sessions(list: &[SessionInfo]) {
    if list.is_empty() {
        println!("(暂无会话)");
        return;
    }
    println!(
        "{:<24} {:<18} {:<18} {:<20} {:<7} 预览",
        "ID", "创建时间", "目录", "模型", "消息数"
    );
    for s in list {
        let dir = std::path::Path::new(&s.workdir)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        println!(
            "{:<24} {:<18} {:<18} {:<20} {:<7} {}",
            s.id, s.created_at, dir, s.model, s.message_count, s.preview
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_events() -> Vec<AgentEvent> {
        vec![
            AgentEvent::ThinkingDelta("SECRET_THOUGHT".into()),
            AgentEvent::TextDelta("answer".into()),
            AgentEvent::ToolStart {
                id: "c1".into(),
                name: "search".into(),
                args_brief: "path=a.txt".into(),
            },
            AgentEvent::ToolEnd {
                id: "c1".into(),
                name: "search".into(),
                output: "a.txt:1:hi".into(),
                is_error: false,
            },
            AgentEvent::Notice("note".into()),
            AgentEvent::TextDelta("done".into()),
        ]
    }

    fn render_with(events: &[AgentEvent], answer_only: bool, tty: bool) -> (String, String) {
        let mut state = InlineState {
            answer_only,
            out_tty: tty,
            err_tty: tty,
            ..Default::default()
        };
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        for ev in events {
            let mut lanes = Lanes {
                out: &mut out,
                err: &mut err,
                answer_only: state.answer_only,
                out_tty: state.out_tty,
                err_tty: state.err_tty,
            };
            render_event(ev, &mut state, &mut lanes);
        }
        let mut lanes = Lanes {
            out: &mut out,
            err: &mut err,
            answer_only: state.answer_only,
            out_tty: state.out_tty,
            err_tty: state.err_tty,
        };
        render_finish(&mut state, &mut lanes);
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn answer_only_stdout_never_contains_thinking_or_tool_trace() {
        let (out, err) = render_with(&sample_events(), true, false);
        assert_eq!(out, "answer\ndone\n");
        assert!(!out.contains("SECRET_THOUGHT"));
        assert!(!out.contains("思考"));
        assert!(!out.contains("search"));
        assert!(!out.contains('\x1b'));
        assert!(err.contains("✎ 思考: SECRET_THOUGHT"));
        assert!(err.contains("⏺ search(path=a.txt)"));
        assert!(err.contains("• note"));
        assert!(!err.contains('\x1b'));
    }

    #[test]
    fn interactive_terminal_keeps_thinking_inline_on_stdout() {
        let (out, err) = render_with(&sample_events(), false, true);
        assert!(err.is_empty());
        assert!(out.contains("\x1b[2m✎ 思考: "));
        assert!(out.contains("SECRET_THOUGHT"));
        assert!(out.contains("answer"));
        assert!(out.contains("\x1b[36m⏺ search(path=a.txt)\x1b[0m"));
        assert!(out.ends_with("done\n"));
    }
}
