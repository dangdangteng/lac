use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::{has_parent_traversal, Tool, ToolContext};
use crate::error::Permission;

pub struct ExecCommandTool;

#[async_trait]
impl Tool for ExecCommandTool {
    fn name(&self) -> &str {
        "exec_command"
    }
    fn description(&self) -> &str {
        "执行 shell 命令，返回退出码、stdout 与 stderr。有超时与输出上限。"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "要执行的 shell 命令"},
                "cwd": {"type": "string", "description": "可选工作子目录（相对工作目录）"},
                "timeout_secs": {"type": "integer", "description": "可选本次超时秒数（不超过配置上限）", "minimum": 1}
            },
            "required": ["command"]
        })
    }
    fn permission(&self) -> Permission {
        Permission::Execute
    }

    /// A non-zero exit is a failed tool call for the UI/logs even though the
    /// text returned to the model keeps the original "exit code / stdout /
    /// stderr" layout so it can still self-correct.
    fn is_error_output(&self, output: &str) -> bool {
        output
            .strip_prefix("exit code: ")
            .and_then(|s| s.lines().next())
            .and_then(|s| s.trim().parse::<i32>().ok())
            .is_some_and(|code| code != 0)
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("缺少必需的字符串参数 'command'"))?;
        let dir = match args.get("cwd").and_then(|v| v.as_str()) {
            Some(sub) => {
                if has_parent_traversal(sub) {
                    return Err(anyhow!("不允许使用 '..' 路径成分"));
                }
                ctx.resolve_path(sub)?
            }
            None => ctx.workdir.clone(),
        };
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Run the shell in its own process group so a timeout or interruption can
        // terminate the whole tree instead of leaving orphaned grandchildren behind.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().with_context(|| "启动 shell 失败")?;
        let mut group = GroupGuard::new(child.id().map(|id| id as i32));

        let max_timeout = ctx.config.shell_timeout_secs.max(1);
        let requested = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(max_timeout)
            .clamp(1, max_timeout);
        let timeout = Duration::from_secs(requested);
        let max_bytes = ctx.config.max_tool_output_bytes;
        // Each pipe retains at most `max_bytes` and keeps draining past that
        // point, so a command spamming output never blocks or buffers gigabytes.
        let stdout_sink = Arc::new(Mutex::new(StreamCapture::default()));
        let stderr_sink = Arc::new(Mutex::new(StreamCapture::default()));
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("stdout 不可用"))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("stderr 不可用"))?;
        let run = async {
            let out_sink = Arc::clone(&stdout_sink);
            let err_sink = Arc::clone(&stderr_sink);
            let readers = async {
                tokio::join!(
                    read_capped(stdout_pipe, max_bytes, out_sink),
                    read_capped(stderr_pipe, max_bytes, err_sink),
                )
            };
            let (_, status) = tokio::join!(readers, child.wait());
            let status = status.context("等待命令完成失败")?;
            Ok::<_, anyhow::Error>(status)
        };
        tokio::pin!(run);
        let sleep = tokio::time::sleep(timeout);
        tokio::pin!(sleep);
        let status = tokio::select! {
            res = &mut run => {
                group.disarm();
                res?
            }
            _ = &mut sleep => {
                // Dropping `run` on return stops the readers; the shared sinks keep
                // whatever was captured before the hang so the model can diagnose it.
                let stdout = take_capture(&stdout_sink);
                let stderr = take_capture(&stderr_sink);
                let (out, err) = fit_streams(
                    stdout.0,
                    stdout.1,
                    stderr.0,
                    stderr.1,
                    max_bytes.saturating_sub(TIMEOUT_HEADER_RESERVE),
                );
                return Err(anyhow!(
                    "命令超时（{} 秒），已终止该进程组；可调大 timeout_secs，或用 `命令 > out.log` 重定向后分段排查\n--- 超时前 stdout ---\n{out}\n--- 超时前 stderr ---\n{err}",
                    timeout.as_secs()
                ));
            }
        };
        let stdout = take_capture(&stdout_sink);
        let stderr = take_capture(&stderr_sink);
        let head = format!(
            "exit code: {}\n--- stdout ---\n",
            status.code().unwrap_or(-1)
        );
        let sep = "\n--- stderr ---\n";
        let budget = max_bytes.saturating_sub(head.len() + sep.len());
        let (out, err) = fit_streams(stdout.0, stdout.1, stderr.0, stderr.1, budget);
        Ok(format!("{head}{out}{sep}{err}"))
    }
}

/// Bytes reserved for the timeout error header + the two stream labels.
const TIMEOUT_HEADER_RESERVE: usize = 160;

#[derive(Default)]
struct StreamCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Reads a pipe to EOF while retaining at most `cap` bytes in `sink`: a command
/// spamming output keeps being consumed (so it never blocks) without buffering
/// unbounded memory. Storing into a shared sink lets a timed-out call still
/// report the output produced before it hung.
async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
    sink: Arc<Mutex<StreamCapture>>,
) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut cap_state = sink.lock().unwrap_or_else(|e| e.into_inner());
                let room = cap.saturating_sub(cap_state.bytes.len());
                let keep = n.min(room);
                cap_state.bytes.extend_from_slice(&chunk[..keep]);
                if keep < n {
                    cap_state.truncated = true;
                }
            }
        }
    }
}

fn take_capture(sink: &Mutex<StreamCapture>) -> (String, bool) {
    let state = sink.lock().unwrap_or_else(|e| e.into_inner());
    (
        String::from_utf8_lossy(&state.bytes).into_owned(),
        state.truncated,
    )
}

fn exec_trunc_marker(cap: usize) -> String {
    format!(
        "\n... [输出超过 {cap} 字节已截断；完整内容可用 `命令 > out.log` 重定向到文件后再用 read_file 分页读取]"
    )
}

/// Fits stdout and stderr into one shared byte budget so the combined result
/// never gets re-truncated downstream (which used to drop stderr, where errors
/// usually live). The smaller stream keeps all of its content first and the
/// larger one absorbs the cut; both reserve room for their truncation markers.
fn fit_streams(
    stdout: String,
    stdout_read_trunc: bool,
    stderr: String,
    stderr_read_trunc: bool,
    budget: usize,
) -> (String, String) {
    let marker_room = exec_trunc_marker(budget).len() * 2;
    let content_budget = budget.saturating_sub(marker_room);
    let (out_cap, err_cap) = if stdout.len() + stderr.len() <= content_budget {
        (stdout.len(), stderr.len())
    } else {
        let half = content_budget / 2;
        if stdout.len() <= half {
            (stdout.len(), content_budget - stdout.len())
        } else if stderr.len() <= half {
            (content_budget - stderr.len(), stderr.len())
        } else {
            (half, content_budget - half)
        }
    };
    (
        cut_stream(stdout, out_cap, stdout_read_trunc),
        cut_stream(stderr, err_cap, stderr_read_trunc),
    )
}

fn cut_stream(mut text: String, cap: usize, read_truncated: bool) -> String {
    if read_truncated {
        // Drop the partial UTF-8 replacement left by the byte-level cut.
        while text.ends_with('\u{FFFD}') {
            text.pop();
        }
    }
    if text.len() > cap {
        let mut cut = cap;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(&exec_trunc_marker(cap));
    } else if read_truncated {
        text.push_str(&exec_trunc_marker(cap));
    }
    text
}

/// Kills an entire process group on drop unless disarmed after a clean exit.
struct GroupGuard(Option<i32>);

impl GroupGuard {
    fn new(pgid: Option<i32>) -> Self {
        Self(pgid.filter(|p| *p > 0))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.0 {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // Negative pid = signal the whole process group.
            unsafe {
                kill(-pgid, 9);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApprovalMode, Config};
    use crate::tools::approval::AutoApprover;
    use crate::tools::ToolContext;
    use std::sync::Arc;

    #[tokio::test]
    async fn executes_command() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let out = ExecCommandTool
            .execute(&json!({"command": "printf hello"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("exit code: 0"));
        assert!(out.contains("hello"));
    }

    #[tokio::test]
    async fn caps_huge_output_while_streaming() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            max_tool_output_bytes: 64,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let out = ExecCommandTool
            .execute(&json!({"command": "yes x | head -c 100000"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("exit code: 0"));
        assert!(out.contains("已截断"), "got: {out}");
        assert!(
            out.contains("read_file"),
            "hint should tell how to fetch the rest: {out}"
        );
        assert!(out.len() < 400, "output too large: {}", out.len());
    }

    #[tokio::test]
    async fn honors_per_call_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            shell_timeout_secs: 30,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let start = std::time::Instant::now();
        let err = ExecCommandTool
            .execute(&json!({"command": "sleep 5", "timeout_secs": 1}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("超时"));
        assert!(start.elapsed().as_secs() < 4);
    }

    #[tokio::test]
    async fn timeout_reports_output_produced_before_hang() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            shell_timeout_secs: 30,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let err = ExecCommandTool
            .execute(
                &json!({"command": "printf 'started-before-hang'; printf 'err-before-hang' >&2; sleep 5", "timeout_secs": 1}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("超时"), "{err}");
        assert!(err.contains("started-before-hang"), "{err}");
        assert!(err.contains("err-before-hang"), "{err}");
        assert!(err.contains("timeout_secs"), "{err}");
    }

    #[tokio::test]
    async fn stdout_and_stderr_share_output_budget_without_dropping_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            max_tool_output_bytes: 512,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let out = ExecCommandTool
            .execute(
                &json!({"command": "yes x | head -c 20000; printf 'FINAL-ERR-MARKER' >&2"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.len() <= 512, "len={} {out}", out.len());
        assert!(out.contains("FINAL-ERR-MARKER"), "{out}");
        assert!(out.contains("已截断"), "{out}");
    }

    #[test]
    fn non_zero_exit_marks_result_as_error_without_changing_text() {
        assert!(!ExecCommandTool.is_error_output("exit code: 0\n--- stdout ---\nok"));
        assert!(ExecCommandTool.is_error_output("exit code: 3\n--- stdout ---\n"));
        assert!(ExecCommandTool.is_error_output("exit code: -1\n--- stdout ---\n"));
        assert!(!ExecCommandTool.is_error_output("Error: 启动 shell 失败"));
    }

    #[tokio::test]
    async fn registry_reports_non_zero_exit_as_error() {
        use super::super::{register_builtin_tools, Registry};
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let mut registry = Registry::new();
        register_builtin_tools(&mut registry);
        let (out, is_error) = registry
            .call(
                "exec_command",
                &json!({"command": "printf oops >&2; exit 7"}),
                &ctx,
            )
            .await;
        assert!(is_error);
        assert!(out.contains("exit code: 7"), "{out}");
        assert!(out.contains("oops"), "{out}");
    }
}
