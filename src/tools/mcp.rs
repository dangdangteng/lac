use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};

use super::{Registry, Tool, ToolContext};
use crate::config::McpServerConfig;
use crate::error::Permission;
use crate::log;

struct McpClient {
    /// Kept alive so `kill_on_drop` terminates the server when this client is dropped.
    _child: Child,
    stdin: Mutex<ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next_id: AtomicU64,
}

impl McpClient {
    async fn spawn(name: &str, cfg: &McpServerConfig) -> Result<Arc<Self>> {
        if cfg.command.is_empty() {
            return Err(anyhow!("MCP server '{name}' 缺少 command"));
        }
        let mut child = Command::new(&cfg.command)
            .args(&cfg.args)
            .envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("启动 MCP server '{name}' ({}) 失败", cfg.command))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("MCP stdin 不可用"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("MCP stdout 不可用"))?;
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let reader_pending = pending.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(msg) = serde_json::from_str::<Value>(line) {
                    if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                        if let Some(tx) = reader_pending.lock().await.remove(&id) {
                            let _ = tx.send(msg);
                        }
                    }
                }
            }
        });

        let client = Arc::new(Self {
            _child: child,
            stdin: Mutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
        });

        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "lac", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        if init.get("error").is_some() {
            return Err(anyhow!("MCP server '{name}' 初始化失败: {init}"));
        }
        client
            .notification("notifications/initialized", json!({}))
            .await?;
        Ok(client)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        // Hold the stdin lock across write+flush so concurrent requests cannot
        // interleave their lines.
        {
            let mut stdin = self.stdin.lock().await;
            if let Err(e) = stdin.write_all(line.as_bytes()).await {
                drop(stdin);
                self.pending.lock().await.remove(&id);
                return Err(e).context("向 MCP server 写入请求失败");
            }
            let _ = stdin.flush().await;
        }
        match tokio::time::timeout(Duration::from_secs(60), rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err(anyhow!("MCP server 提前关闭连接")),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(anyhow!("MCP 请求 '{method}' 超时"))
            }
        }
    }

    async fn notification(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let mut writer = self.stdin.lock().await;
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;
        Ok(())
    }
}

struct McpTool {
    full_name: String,
    description: String,
    schema: Value,
    client: Arc<McpClient>,
    remote_name: String,
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.schema.clone()
    }
    fn permission(&self) -> Permission {
        Permission::Execute
    }

    async fn execute(&self, args: &Value, _ctx: &ToolContext) -> Result<String> {
        let resp = self
            .client
            .request(
                "tools/call",
                json!({ "name": self.remote_name, "arguments": args }),
            )
            .await?;
        if let Some(err) = resp.get("error") {
            return Err(anyhow!("MCP 错误: {err}"));
        }
        let result = &resp["result"];
        let mut parts = Vec::new();
        if let Some(content) = result["content"].as_array() {
            for item in content {
                match item["type"].as_str() {
                    Some("text") => parts.push(item["text"].as_str().unwrap_or("").to_string()),
                    _ => parts.push(item.to_string()),
                }
            }
        }
        let out = parts.join("\n");
        if result["isError"].as_bool().unwrap_or(false) {
            return Err(anyhow!("MCP 工具返回错误: {out}"));
        }
        Ok(if out.is_empty() {
            "(空响应)".into()
        } else {
            out
        })
    }
}

/// Connect all configured stdio MCP servers and register their tools.
/// Servers are started and queried concurrently (a slow or failing server no
/// longer delays every other server's startup), then registered in a
/// deterministic name order. Returns human-readable startup notes.
pub async fn connect_all(
    servers: &HashMap<String, McpServerConfig>,
    registry: &mut Registry,
) -> Vec<String> {
    let mut entries: Vec<(&String, &McpServerConfig)> = servers.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let connected = futures::future::join_all(entries.into_iter().map(|(name, cfg)| async move {
        let client = match McpClient::spawn(name, cfg).await {
            Ok(c) => c,
            Err(e) => return Err(format!("MCP '{name}' 启动失败: {e:#}")),
        };
        match client.request("tools/list", json!({})).await {
            Ok(resp) => Ok((name.clone(), client, resp)),
            Err(e) => Err(format!("MCP '{name}' tools/list 失败: {e:#}")),
        }
    }))
    .await;

    let mut notes = Vec::new();
    for result in connected {
        match result {
            Ok((server_name, client, resp)) => {
                let tools = resp["result"]["tools"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let mut count = 0;
                for t in tools {
                    let remote_name = t["name"].as_str().unwrap_or("").to_string();
                    if remote_name.is_empty() {
                        continue;
                    }
                    let full_name = format!("mcp__{server_name}__{remote_name}");
                    registry.register(Arc::new(McpTool {
                        description: format!(
                            "[MCP:{server_name}] {}",
                            t["description"].as_str().unwrap_or("")
                        ),
                        schema: t
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type":"object","properties":{}})),
                        client: client.clone(),
                        full_name,
                        remote_name,
                    }));
                    count += 1;
                }
                log::info(
                    "mcp.connected",
                    json!({ "server": server_name, "tools": count }),
                );
                notes.push(format!("MCP '{server_name}' 已连接，加载 {count} 个工具"));
            }
            Err(msg) => {
                log::error("mcp.error", json!({ "error": msg }));
                notes.push(msg);
            }
        }
    }
    notes
}
