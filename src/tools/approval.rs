use std::io::{self, BufRead, IsTerminal, Write};

use anyhow::Result;
use async_trait::async_trait;

use super::Approver;
use crate::error::{ApprovalDecision, Permission};

/// Interactive confirmation on the terminal. Non-TTY stdin defaults to deny.
pub struct CliApprover;

#[async_trait]
impl Approver for CliApprover {
    async fn approve(&self, description: &str, permission: Permission) -> Result<ApprovalDecision> {
        println!(
            "\n\x1b[33m[需要授权 · {}]\x1b[0m {}",
            permission.as_str(),
            description
        );
        print!("\x1b[33m允许执行？[y] 允许 / [a] 本会话全部允许 / [n] 拒绝: \x1b[0m");
        io::stdout().flush()?;

        // Non-interactive stdin (e.g. piped input) cannot confirm safely: deny by default.
        if !io::stdin().is_terminal() {
            println!("\n\x1b[31m(非交互输入，默认拒绝)\x1b[0m");
            return Ok(ApprovalDecision::Deny);
        }
        let (n, line) = tokio::task::spawn_blocking(|| {
            let stdin = io::stdin();
            let mut handle = stdin.lock();
            let mut line = String::new();
            let n = handle.read_line(&mut line)?;
            Ok::<(usize, String), io::Error>((n, line))
        })
        .await??;
        match n {
            0 => {
                println!("\n\x1b[31m(非交互输入，默认拒绝)\x1b[0m");
                Ok(ApprovalDecision::Deny)
            }
            _ => match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" | "" => Ok(ApprovalDecision::Allow),
                "a" | "all" | "always" => Ok(ApprovalDecision::AllowSession),
                _ => Ok(ApprovalDecision::Deny),
            },
        }
    }
}

pub struct AutoApprover;

#[async_trait]
impl Approver for AutoApprover {
    async fn approve(
        &self,
        _description: &str,
        _permission: Permission,
    ) -> Result<ApprovalDecision> {
        Ok(ApprovalDecision::Allow)
    }
}

pub struct StrictApprover;

#[async_trait]
impl Approver for StrictApprover {
    async fn approve(
        &self,
        description: &str,
        _permission: Permission,
    ) -> Result<ApprovalDecision> {
        println!("\x1b[31m[严格模式拒绝] {}\x1b[0m", description);
        Ok(ApprovalDecision::Deny)
    }
}

pub fn make_approver(mode: crate::config::ApprovalMode) -> std::sync::Arc<dyn Approver> {
    match mode {
        crate::config::ApprovalMode::Auto => std::sync::Arc::new(AutoApprover),
        crate::config::ApprovalMode::Strict => std::sync::Arc::new(StrictApprover),
        crate::config::ApprovalMode::Prompt => std::sync::Arc::new(CliApprover),
    }
}
