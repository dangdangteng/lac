use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{anyhow, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    #[value(name = "openai")]
    OpenAi,
    Anthropic,
    Ollama,
    /// Local Magpie gateway (`~/.config/magpie/gateway.json`): OpenAI-compatible
    /// endpoint with model routing, quotas and per-agent usage attribution.
    Magpie,
}

impl ProviderKind {
    pub const ALL: [Self; 4] = [Self::OpenAi, Self::Anthropic, Self::Ollama, Self::Magpie];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Ollama => "ollama",
            Self::Magpie => "magpie",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Ollama => "Ollama",
            Self::Magpie => "Magpie",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAi => "gpt-4o",
            Self::Anthropic => "claude-sonnet-4-20250514",
            Self::Ollama => "qwen2.5-coder:7b",
            Self::Magpie => "group/freeauto",
        }
    }

    /// Environment variable used as the fallback API key for this provider.
    pub fn api_key_env(self) -> Option<&'static str> {
        match self {
            Self::OpenAi => Some("OPENAI_API_KEY"),
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::Ollama => None,
            Self::Magpie => Some("MAGPIE_API_KEY"),
        }
    }
}

impl FromStr for ProviderKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "openai" => Ok(Self::OpenAi),
            "anthropic" => Ok(Self::Anthropic),
            "ollama" => Ok(Self::Ollama),
            "magpie" => Ok(Self::Magpie),
            other => Err(anyhow!(
                "unknown provider '{other}', expected one of: openai, anthropic, ollama, magpie"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    #[default]
    Prompt,
    Auto,
    Strict,
}

impl FromStr for ApprovalMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "prompt" => Ok(Self::Prompt),
            "auto" => Ok(Self::Auto),
            "strict" => Ok(Self::Strict),
            other => Err(anyhow!(
                "unknown approval mode '{other}', expected one of: prompt, auto, strict"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

/// Context compaction behaviour for the current conversation (`[compact]`).
///
/// `enabled` is the per-conversation switch: when false, automatic folding and
/// summarization are skipped (manual `/compact` still works). The three ratios
/// control when and how much is compressed; all are fractions of the window or
/// of the message list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactConfig {
    /// Whether automatic compaction (fold + summarize) is enabled.
    pub enabled: bool,
    /// Soft warning threshold as a fraction of the context window.
    pub soft_ratio: f64,
    /// Automatic fold/summarize threshold as a fraction of the context window.
    pub hard_ratio: f64,
    /// Share of the newest messages kept verbatim after summarizing.
    pub keep_ratio: f64,
}

impl Default for CompactConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            soft_ratio: 0.65,
            hard_ratio: 0.80,
            keep_ratio: 0.50,
        }
    }
}

impl CompactConfig {
    pub fn soft_tokens(&self, window: usize) -> usize {
        (window as f64 * self.soft_ratio) as usize
    }

    pub fn hard_tokens(&self, window: usize) -> usize {
        (window as f64 * self.hard_ratio) as usize
    }

    /// Reject out-of-range ratios or `soft_ratio > hard_ratio` with a message
    /// naming the offending key so config mistakes surface at startup.
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("soft_ratio", self.soft_ratio),
            ("hard_ratio", self.hard_ratio),
        ] {
            if !(value > 0.0 && value <= 1.0) {
                return Err(anyhow!(
                    "compact.{name} 必须在 (0, 1] 范围内（当前 {value}）"
                ));
            }
        }
        if self.soft_ratio > self.hard_ratio {
            return Err(anyhow!(
                "compact.soft_ratio（{}）不能大于 compact.hard_ratio（{}）",
                self.soft_ratio,
                self.hard_ratio
            ));
        }
        if !(self.keep_ratio > 0.0 && self.keep_ratio < 1.0) {
            return Err(anyhow!(
                "compact.keep_ratio 必须在 (0, 1) 范围内（当前 {}）",
                self.keep_ratio
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawCompact {
    enabled: Option<bool>,
    soft_ratio: Option<f64>,
    hard_ratio: Option<f64>,
    keep_ratio: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub provider: ProviderKind,
    pub model: String,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub max_turns: usize,
    /// Explicit context window override. `None` infers the window from the
    /// active provider/model so switching models does not keep a stale 128k.
    pub context_window: Option<usize>,
    /// Context compaction switch and ratios for the current conversation.
    pub compact: CompactConfig,
    pub max_output_tokens: usize,
    pub temperature: Option<f32>,
    pub approval: ApprovalMode,
    pub workspace_only: bool,
    pub allowed_commands: Vec<String>,
    pub system_prompt: Option<String>,
    pub project_instructions: Vec<PathBuf>,
    /// Max characters injected from each project instruction file; the rest is
    /// replaced by a marker pointing at the full file (avoids 60K-token prompts
    /// when a repo ships a huge AGENTS.md).
    pub instructions_max_chars: usize,
    /// Max characters injected across all project instruction files together.
    pub instructions_total_max_chars: usize,
    pub shell_timeout_secs: u64,
    /// Max silence between two stream chunks before a request is aborted.
    pub stream_idle_timeout_secs: u64,
    pub max_tool_output_bytes: usize,
    pub mcp: HashMap<String, McpServerConfig>,
    pub workdir: PathBuf,
    /// Whether the skill index is injected and the `skill` tool is usable.
    pub skills_enabled: bool,
    /// Extra skill directories (lowest priority after global, before project).
    pub skill_dirs: Vec<String>,
    /// Whether structured operation/error logging writes to disk.
    pub log_enabled: bool,
    /// Minimum log level: debug / info / warn / error.
    pub log_level: String,
    /// Custom log directory (`~` supported); defaults to `~/.lac/log`.
    pub log_dir: Option<String>,
    /// Optional instance label for running several lac processes side by side
    /// (`--instance` / `LAC_INSTANCE`); shown in UI and attached to logs/requests.
    pub instance: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: ProviderKind::OpenAi,
            model: String::new(),
            api_key: None,
            base_url: None,
            max_turns: 24,
            context_window: None,
            compact: CompactConfig::default(),
            max_output_tokens: 8192,
            temperature: None,
            approval: ApprovalMode::Prompt,
            workspace_only: true,
            allowed_commands: Vec::new(),
            system_prompt: None,
            project_instructions: Vec::new(),
            instructions_max_chars: 4_000,
            instructions_total_max_chars: 6_000,
            shell_timeout_secs: 120,
            stream_idle_timeout_secs: 120,
            max_tool_output_bytes: 32 * 1024,
            mcp: HashMap::new(),
            workdir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            skills_enabled: true,
            skill_dirs: Vec::new(),
            log_enabled: true,
            log_level: "info".to_string(),
            log_dir: None,
            instance: None,
        }
    }
}

impl Config {
    /// Effective model name, resolved from explicit config or provider defaults.
    pub fn effective_model(&self) -> &str {
        if !self.model.is_empty() {
            return &self.model;
        }
        self.provider.default_model()
    }

    /// Effective base URL for the selected provider.
    pub fn effective_base_url(&self) -> String {
        if let Some(url) = &self.base_url {
            let url = url.trim_end_matches('/');
            return if self.provider == ProviderKind::Magpie {
                magpie_v1_url(url)
            } else {
                url.to_string()
            };
        }
        provider_default_base_url(self.provider)
    }

    /// Effective context window: explicit `context_window` wins; otherwise infer
    /// from the active provider/model.
    pub fn effective_context_window(&self) -> usize {
        self.context_window
            .filter(|&window| window > 0)
            .unwrap_or_else(|| infer_context_window(self.provider, self.effective_model()))
    }

    pub fn api_key_or_env(&self) -> Option<String> {
        self.api_key.clone().or_else(|| {
            self.provider
                .api_key_env()
                .and_then(|name| std::env::var(name).ok())
        })
    }

    pub fn provider_name(&self) -> &'static str {
        self.provider.as_str()
    }

    /// Effective log directory: `log_dir` → `LAC_LOG_DIR` → `<data dir>/lac/logs`.
    pub fn effective_log_dir(&self) -> PathBuf {
        if let Some(dir) = self
            .log_dir
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            return crate::log::expand_dir(dir);
        }
        crate::log::default_dir()
    }

    pub fn load(workdir: &Path, overrides: ConfigOverrides) -> Result<Self> {
        match Self::load_inner(workdir, overrides) {
            Ok(cfg) => {
                crate::log::debug(
                    "config.loaded",
                    serde_json::json!({
                        "provider": cfg.provider_name(),
                        "model": cfg.effective_model(),
                        "approval": cfg.approval.as_str(),
                        "workdir": cfg.workdir.display().to_string(),
                        "skills_enabled": cfg.skills_enabled,
                        "mcp_servers": cfg.mcp.len(),
                    }),
                );
                Ok(cfg)
            }
            Err(err) => {
                crate::log::error_anyhow(
                    "config.load_failed",
                    &err,
                    serde_json::json!({ "workdir": workdir.display().to_string() }),
                );
                Err(err)
            }
        }
    }

    fn load_inner(workdir: &Path, overrides: ConfigOverrides) -> Result<Self> {
        let mut cfg = Self {
            workdir: workdir.to_path_buf(),
            ..Self::default()
        };

        if let Some(global) = global_config_path() {
            cfg.merge_file(&global)?;
        }
        cfg.merge_file(&workdir.join(".lac").join("config.toml"))?;
        cfg.merge_env();
        cfg.apply_overrides(overrides);
        cfg.compact.validate()?;

        // Discover project instruction files, nearest directory wins per filename.
        for name in ["AGENTS.md", "AGENTS.md", "CLAUDE.md", "LAC.md"] {
            if let Some(path) = find_upwards(workdir, name) {
                let path = path.canonicalize().unwrap_or(path);
                if !cfg.project_instructions.contains(&path) {
                    cfg.project_instructions.push(path);
                }
            }
        }
        Ok(cfg)
    }

    fn merge_file(&mut self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let partial: RawConfig =
            toml::from_str(&raw).with_context(|| format!("parsing config {}", path.display()))?;
        self.merge_partial(partial)
    }

    fn merge_env(&mut self) {
        if let Ok(v) = std::env::var("LAC_PROVIDER") {
            if let Ok(p) = v.parse::<ProviderKind>() {
                self.provider = p;
            }
        }
        if let Ok(v) = std::env::var("LAC_MODEL") {
            self.model = v;
        }
        if let Ok(v) = std::env::var("LAC_API_KEY") {
            self.api_key = Some(v);
        }
        if let Ok(v) = std::env::var("LAC_BASE_URL") {
            self.base_url = Some(v);
        }
        if let Ok(v) = std::env::var("LAC_APPROVAL") {
            if let Ok(m) = v.parse::<ApprovalMode>() {
                self.approval = m;
            }
        }
        if let Ok(v) = std::env::var("LAC_MAX_TURNS") {
            if let Ok(n) = v.parse::<usize>() {
                self.max_turns = n;
            }
        }
        if let Ok(v) = std::env::var("LAC_LOG") {
            match v.trim().to_ascii_lowercase().as_str() {
                "0" | "false" | "off" | "no" => self.log_enabled = false,
                "1" | "true" | "on" | "yes" => self.log_enabled = true,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("LAC_LOG_LEVEL") {
            if !v.trim().is_empty() {
                self.log_level = v;
            }
        }
        if let Ok(v) = std::env::var("LAC_LOG_DIR") {
            if !v.trim().is_empty() {
                self.log_dir = Some(v);
            }
        }
        if let Ok(v) = std::env::var("LAC_STREAM_IDLE_TIMEOUT") {
            if let Ok(n) = v.trim().parse::<u64>() {
                if n > 0 {
                    self.stream_idle_timeout_secs = n;
                }
            }
        }
        if let Ok(v) = std::env::var("LAC_INSTANCE") {
            let v = v.trim();
            if !v.is_empty() {
                self.instance = Some(v.to_string());
            }
        }
    }

    fn merge_partial(&mut self, p: RawConfig) -> Result<()> {
        if let Some(v) = p.provider {
            self.provider = v
                .parse::<ProviderKind>()
                .with_context(|| format!("配置 provider = '{v}' 无效"))?;
        }
        if let Some(v) = p.model {
            self.model = v;
        }
        if let Some(v) = p.api_key {
            self.api_key = Some(v);
        }
        if let Some(v) = p.base_url {
            self.base_url = Some(v);
        }
        if let Some(v) = p.max_turns {
            self.max_turns = v;
        }
        if let Some(v) = p.context_window {
            if v == 0 {
                return Err(anyhow!("配置 context_window 必须大于 0"));
            }
            self.context_window = Some(v);
        }
        if let Some(c) = p.compact {
            if let Some(v) = c.enabled {
                self.compact.enabled = v;
            }
            if let Some(v) = c.soft_ratio {
                self.compact.soft_ratio = v;
            }
            if let Some(v) = c.hard_ratio {
                self.compact.hard_ratio = v;
            }
            if let Some(v) = c.keep_ratio {
                self.compact.keep_ratio = v;
            }
        }
        if let Some(v) = p.max_output_tokens {
            self.max_output_tokens = v;
        }
        if let Some(v) = p.temperature {
            self.temperature = Some(v);
        }
        if let Some(v) = p.approval {
            self.approval = v
                .parse::<ApprovalMode>()
                .with_context(|| format!("配置 approval = '{v}' 无效"))?;
        }
        if let Some(v) = p.workspace_only {
            self.workspace_only = v;
        }
        if let Some(v) = p.allowed_commands {
            self.allowed_commands = v;
        }
        if let Some(v) = p.system_prompt {
            self.system_prompt = Some(v);
        }
        if let Some(v) = p.instructions_max_chars {
            self.instructions_max_chars = v;
        }
        if let Some(v) = p.instructions_total_max_chars {
            self.instructions_total_max_chars = v;
        }
        if let Some(v) = p.shell_timeout_secs {
            self.shell_timeout_secs = v;
        }
        if let Some(v) = p.stream_idle_timeout_secs {
            self.stream_idle_timeout_secs = v.max(1);
        }
        if let Some(v) = p.max_tool_output_bytes {
            self.max_tool_output_bytes = v;
        }
        if let Some(v) = p.mcp {
            for (name, server) in v {
                self.mcp.insert(name, server);
            }
        }
        if let Some(v) = p.skills_enabled {
            self.skills_enabled = v;
        }
        if let Some(v) = p.skill_dirs {
            self.skill_dirs = v;
        }
        if let Some(v) = p.log_enabled {
            self.log_enabled = v;
        }
        if let Some(v) = p.log_level {
            self.log_level = v;
        }
        if let Some(v) = p.log_dir {
            self.log_dir = Some(v);
        }
        Ok(())
    }

    fn apply_overrides(&mut self, o: ConfigOverrides) {
        if let Some(v) = o.provider {
            self.provider = v;
        }
        if let Some(v) = o.model {
            self.model = v;
        }
        if let Some(v) = o.api_key {
            self.api_key = Some(v);
        }
        if let Some(v) = o.base_url {
            self.base_url = Some(v);
        }
        if let Some(v) = o.approval {
            self.approval = v;
        }
        if let Some(v) = o.max_turns {
            self.max_turns = v;
        }
        if let Some(v) = o.instance {
            let v = v.trim();
            if !v.is_empty() {
                self.instance = Some(v.to_string());
            }
        }
    }

    /// Whether a shell command may run without approval. Matching is prefix based,
    /// so any shell control operator disqualifies the command to prevent
    /// `cargo test && rm -rf ...` style bypasses.
    pub fn is_command_allowed(&self, command: &str) -> bool {
        let cmd = command.trim();
        if cmd.is_empty() || has_shell_control(cmd) {
            return false;
        }
        self.allowed_commands.iter().any(|prefix| {
            let p = prefix.trim();
            !p.is_empty()
                && (cmd == p
                    || cmd
                        .strip_prefix(p)
                        .is_some_and(|rest| rest.starts_with(char::is_whitespace)))
        })
    }
}

fn has_shell_control(cmd: &str) -> bool {
    cmd.chars().any(|c| {
        matches!(
            c,
            ';' | '&' | '|' | '`' | '$' | '<' | '>' | '\n' | '\r' | '(' | ')'
        )
    })
}

/// Conservative fallback for models not covered by the built-in table.
pub const FALLBACK_CONTEXT_WINDOW: usize = 32_768;

/// Infer a model's context window from its provider/model name.
///
/// `context_window` in config is an explicit override; without it, common
/// OpenAI / Anthropic / Magpie / local Ollama model families get their
/// documented window instead of a hardcoded 128k default. Unknown models use a
/// conservative 32k fallback and can be overridden via config or `lac -cm`.
pub fn infer_context_window(provider: ProviderKind, model: &str) -> usize {
    let raw = model.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return infer_context_window(provider, provider.default_model());
    }
    let normalized = raw.strip_prefix("magpie/").unwrap_or(&raw);
    let leaf = normalized.rsplit('/').next().unwrap_or(normalized);

    if normalized.contains("freeauto") {
        1_048_576
    } else if leaf.contains("claude") {
        200_000
    } else if leaf.contains("gpt-4.1") {
        1_047_576
    } else if leaf.contains("gpt-5") {
        400_000
    } else if leaf.starts_with("gpt-4o") || leaf.contains("gpt-4-turbo") || leaf.contains("gpt-4.5")
    {
        128_000
    } else if leaf == "gpt-4" || leaf.starts_with("gpt-4-0") {
        8_192
    } else if leaf.starts_with("gpt-4") {
        128_000
    } else if leaf.contains("gpt-3.5") {
        16_385
    } else if leaf.starts_with("o1") || leaf.starts_with("o3") || leaf.starts_with("o4") {
        200_000
    } else if leaf.contains("gemini") || leaf.contains("deepseek-v4") {
        1_000_000
    } else if leaf.contains("deepseek-v3")
        || leaf.contains("deepseek-chat")
        || leaf.contains("deepseek-reasoner")
        || leaf.contains("deepseek-r1")
        || leaf.contains("qwen3")
    {
        128_000
    } else if leaf.contains("qwen") {
        32_768
    } else if leaf.contains("llama4")
        || leaf.contains("llama-4")
        || leaf.contains("llama3.1")
        || leaf.contains("llama3.2")
        || leaf.contains("llama3.3")
    {
        128_000
    } else if leaf.contains("llama3") || leaf.contains("llama-3") {
        8_192
    } else if leaf.contains("llama2") || leaf.contains("llama-2") {
        4_096
    } else if leaf.contains("codestral") {
        256_000
    } else if leaf.contains("mixtral") || leaf.contains("mistral") {
        32_768
    } else if leaf.contains("gemma-3") || leaf.contains("gemma3") {
        128_000
    } else if leaf.contains("gemma") {
        8_192
    } else if leaf.contains("glm-5") {
        200_000
    } else if leaf.contains("glm-4") || leaf.contains("glm4") {
        131_072
    } else if leaf.contains("kimi") || leaf.contains("moonshot") || leaf.contains("command-r") {
        128_000
    } else if leaf.contains("nova") {
        300_000
    } else {
        FALLBACK_CONTEXT_WINDOW
    }
}

/// Default endpoint used when no explicit `base_url` is configured.
pub fn provider_default_base_url(provider: ProviderKind) -> String {
    match provider {
        ProviderKind::OpenAi => "https://api.openai.com/v1".to_string(),
        ProviderKind::Anthropic => "https://api.anthropic.com/v1".to_string(),
        ProviderKind::Ollama => {
            std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".into())
        }
        ProviderKind::Magpie => magpie_gateway().0,
    }
}

/// Global model settings edited by the `lac -cm` configuration popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSettings {
    pub provider: ProviderKind,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// `None` keeps the window auto-inferred from the selected model.
    pub context_window: Option<usize>,
}

impl From<&Config> for ModelSettings {
    fn from(cfg: &Config) -> Self {
        Self {
            provider: cfg.provider,
            model: cfg.model.clone(),
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key.clone(),
            context_window: cfg.context_window,
        }
    }
}

impl ModelSettings {
    pub fn effective_model(&self) -> &str {
        let model = self.model.trim();
        if model.is_empty() {
            self.provider.default_model()
        } else {
            model
        }
    }

    pub fn inferred_context_window(&self) -> usize {
        infer_context_window(self.provider, self.effective_model())
    }

    pub fn effective_context_window(&self) -> usize {
        self.context_window
            .filter(|&window| window > 0)
            .unwrap_or_else(|| self.inferred_context_window())
    }

    /// Reads only the global config file (ignores project/env/CLI overrides) so
    /// the popup edits exactly what it will save back.
    pub fn load_global() -> Result<Self> {
        let path = global_config_path().ok_or_else(|| anyhow!("无法确定用户主目录（~/.lac）"))?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let mut cfg = Config::default();
        cfg.merge_file(path)?;
        Ok(Self::from(&cfg))
    }

    pub fn save_global(&self) -> Result<PathBuf> {
        let path = global_config_path().ok_or_else(|| anyhow!("无法确定用户主目录（~/.lac）"))?;
        self.save_to(&path)?;
        Ok(path)
    }

    /// Atomically patches only the model-related keys in `path`, preserving
    /// unrelated settings, tables and comments through `toml_edit`.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let provider = self.provider.as_str();
        let model = self.model.trim();
        if model.is_empty() {
            return Err(anyhow!("模型名称不能为空"));
        }
        if self.context_window == Some(0) {
            return Err(anyhow!("上下文窗口必须大于 0"));
        }
        let existing = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                return Err(err).with_context(|| format!("读取配置文件 {}", path.display()))
            }
        };
        let mut doc = if existing.trim().is_empty() {
            toml_edit::DocumentMut::new()
        } else {
            existing
                .parse::<toml_edit::DocumentMut>()
                .with_context(|| format!("解析配置文件 {}", path.display()))?
        };
        let table = doc.as_table_mut();
        table["provider"] = toml_edit::value(provider);
        table["model"] = toml_edit::value(model);
        set_optional_string(table, "base_url", self.base_url.as_deref());
        set_optional_string(table, "api_key", self.api_key.as_deref());
        let effective_window = self.effective_context_window();
        let inferred_window = self.inferred_context_window();
        let window_is_auto = self
            .context_window
            .is_none_or(|window| window == 0 || window == inferred_window);
        if window_is_auto {
            table.remove("context_window");
        } else {
            table["context_window"] = toml_edit::value(effective_window as i64);
        }
        let text = doc.to_string();
        toml::from_str::<toml::Value>(&text)
            .with_context(|| format!("生成的配置无效：{}", path.display()))?;
        write_config_atomic(path, &text)?;
        crate::log::info(
            "config.model_saved",
            serde_json::json!({
                "path": path.display().to_string(),
                "provider": provider,
                "model": model,
                "base_url": self.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                "api_key_set": self.api_key.as_deref().is_some_and(|k| !k.trim().is_empty()),
                "context_window": effective_window,
                "context_window_auto": window_is_auto,
            }),
        );
        Ok(())
    }
}

fn set_optional_string(table: &mut toml_edit::Table, key: &str, value: Option<&str>) {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => {
            table[key] = toml_edit::value(v);
        }
        None => {
            table.remove(key);
        }
    }
}

fn write_config_atomic(path: &Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("配置路径无效：{}", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("创建配置目录 {}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".{name}.tmp-{}-{nanos}", std::process::id()));
    let write_result = (|| -> Result<()> {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("创建临时配置文件 {}", tmp.display()))?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path).with_context(|| format!("替换配置文件 {}", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

/// Default address Magpie's gateway listens on when nothing else is configured.
pub const MAGPIE_DEFAULT_ADDR: &str = "127.0.0.1:3425";

/// Magpie gateway base URL (ending in `/v1`) and where the address came from:
/// `MAGPIE_ADDR` env → `~/.config/magpie/gateway.json` → built-in default.
pub fn magpie_gateway() -> (String, &'static str) {
    if let Ok(addr) = std::env::var("MAGPIE_ADDR") {
        let addr = addr.trim();
        if !addr.is_empty() {
            return (magpie_v1_url(addr), "MAGPIE_ADDR");
        }
    }
    if let Some(addr) = gateway_file_addr() {
        return (magpie_v1_url(&addr), "gateway.json");
    }
    (magpie_v1_url(MAGPIE_DEFAULT_ADDR), "default")
}

/// Normalize a Magpie address (`host:port`, `http://host:port`, `.../v1`) into
/// an OpenAI-compatible base URL ending in `/v1`.
pub fn magpie_v1_url(addr: &str) -> String {
    let mut url = addr.trim().trim_end_matches('/').to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        url = format!("http://{url}");
    }
    if !url.ends_with("/v1") {
        url.push_str("/v1");
    }
    url
}

fn gateway_file_addr() -> Option<String> {
    let path = dirs::home_dir()?
        .join(".config")
        .join("magpie")
        .join("gateway.json");
    let raw = std::fs::read_to_string(path).ok()?;
    parse_gateway_addr(&raw)
}

fn parse_gateway_addr(raw: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let addr = value.get("addr")?.as_str()?.trim();
    (!addr.is_empty()).then(|| addr.to_string())
}

#[derive(Debug, Default, Clone)]
pub struct ConfigOverrides {
    pub provider: Option<ProviderKind>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub approval: Option<ApprovalMode>,
    pub max_turns: Option<usize>,
    pub instance: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    provider: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    max_turns: Option<usize>,
    context_window: Option<usize>,
    compact: Option<RawCompact>,
    max_output_tokens: Option<usize>,
    temperature: Option<f32>,
    approval: Option<String>,
    workspace_only: Option<bool>,
    allowed_commands: Option<Vec<String>>,
    system_prompt: Option<String>,
    instructions_max_chars: Option<usize>,
    instructions_total_max_chars: Option<usize>,
    shell_timeout_secs: Option<u64>,
    stream_idle_timeout_secs: Option<u64>,
    max_tool_output_bytes: Option<usize>,
    mcp: Option<HashMap<String, McpServerConfig>>,
    skills_enabled: Option<bool>,
    skill_dirs: Option<Vec<String>>,
    log_enabled: Option<bool>,
    log_level: Option<String>,
    log_dir: Option<String>,
}

/// Short name of the approval mode for logs/UI.
impl ApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Auto => "auto",
            Self::Strict => "strict",
        }
    }
}

/// Root of all lac-owned state: `~/.lac`.
///
/// Everything lac produces lives under this directory, grouped by kind:
/// `config/` (config + global skills), `log/`, `sessions/`.
pub fn lac_root_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".lac"))
}

/// Global config directory: `~/.lac/config` (also holds global `skills/`).
pub fn global_config_dir() -> Option<PathBuf> {
    lac_root_dir().map(|d| d.join("config"))
}

/// Path of the global config file: `~/.lac/config/config.toml`.
pub fn global_config_path() -> Option<PathBuf> {
    global_config_dir().map(|d| d.join("config.toml"))
}

/// Data root (`~/.lac`), parent of `sessions/` and `log/`.
pub fn data_root_dir() -> Option<PathBuf> {
    lac_root_dir()
}

/// Sessions directory: `~/.lac/sessions`.
pub fn sessions_dir() -> Option<PathBuf> {
    lac_root_dir().map(|d| d.join("sessions"))
}

/// Migrates the old platform-specific layout into `~/.lac` on startup.
///
/// Previous versions stored global config/skills in `<system config dir>/lac`
/// and sessions/logs in `<system data dir>/lac` (on macOS both were
/// `~/Library/Application Support/lac`). Existing files are moved into
/// `~/.lac/{config,config/skills,sessions,log}` without overwriting anything
/// already present; empty legacy directories are removed. Best effort only.
pub fn migrate_legacy_layout() {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    if let Some(cfg_base) = dirs::config_dir() {
        let legacy_cfg = cfg_base.join("lac");
        let legacy_data = dirs::data_dir().map(|d| d.join("lac")).unwrap_or_default();
        if legacy_cfg != home.join(".lac") {
            migrate_legacy_from(&home, &legacy_cfg, &legacy_data);
        }
    }
}

/// Testable core of [`migrate_legacy_layout`] with explicit legacy locations.
pub fn migrate_legacy_from(home: &Path, legacy_cfg: &Path, legacy_data: &Path) {
    let root = home.join(".lac");
    let cfg_dir = root.join("config");
    move_path(
        &legacy_cfg.join("config.toml"),
        &cfg_dir.join("config.toml"),
    );
    move_entries(&legacy_cfg.join("skills"), &cfg_dir.join("skills"));
    move_entries(&legacy_data.join("sessions"), &root.join("sessions"));
    move_entries(&legacy_data.join("logs"), &root.join("log"));
    // Remove now-empty legacy directories (plain `remove_dir` only deletes
    // empty dirs, so unknown files are never touched).
    for dir in [
        legacy_cfg.join("skills"),
        legacy_cfg.to_path_buf(),
        legacy_data.join("sessions"),
        legacy_data.join("logs"),
        legacy_data.to_path_buf(),
    ] {
        let _ = std::fs::remove_dir(dir);
    }
}

fn move_entries(src_dir: &Path, dst_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(src_dir) else {
        return;
    };
    for entry in entries.flatten() {
        move_path(&entry.path(), &dst_dir.join(entry.file_name()));
    }
}

fn move_path(src: &Path, dst: &Path) {
    if !src.exists() || dst.exists() {
        return;
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::rename(src, dst).is_ok() {
        return;
    }
    // Cross-device fallback: copy then remove the source.
    if src.is_dir() {
        if copy_dir(src, dst).is_ok() {
            let _ = std::fs::remove_dir_all(src);
        }
    } else if std::fs::copy(src, dst).is_ok() {
        let _ = std::fs::remove_file(src);
    }
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn find_upwards(start: &Path, filename: &str) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        let candidate = cur.join(filename);
        if candidate.is_file() {
            return Some(candidate);
        }
        if !cur.pop() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_partial_config() {
        let mut cfg = Config::default();
        cfg.merge_partial(RawConfig {
            provider: Some("anthropic".into()),
            model: Some("claude-test".into()),
            max_turns: Some(5),
            log_enabled: Some(false),
            log_level: Some("debug".into()),
            log_dir: Some("/tmp/lac-logs".into()),
            instructions_max_chars: Some(1234),
            instructions_total_max_chars: Some(4321),
            stream_idle_timeout_secs: Some(45),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.provider, ProviderKind::Anthropic);
        assert_eq!(cfg.effective_model(), "claude-test");
        assert_eq!(cfg.max_turns, 5);
        assert!(!cfg.log_enabled);
        assert_eq!(cfg.log_level, "debug");
        assert_eq!(cfg.effective_log_dir().to_string_lossy(), "/tmp/lac-logs");
        assert_eq!(cfg.instructions_max_chars, 1234);
        assert_eq!(cfg.instructions_total_max_chars, 4321);
        assert_eq!(cfg.stream_idle_timeout_secs, 45);
    }

    #[test]
    fn rejects_invalid_provider_approval_and_context_window() {
        let mut cfg = Config::default();
        let err = cfg
            .merge_partial(RawConfig {
                provider: Some("openaii".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("provider"), "{err:#}");
        let err = cfg
            .merge_partial(RawConfig {
                approval: Some("yolo".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("approval"), "{err:#}");
        let err = cfg
            .merge_partial(RawConfig {
                context_window: Some(0),
                ..Default::default()
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("context_window"), "{err:#}");
    }

    #[test]
    fn parses_compact_table_and_keeps_defaults_for_missing_keys() {
        let mut cfg = Config::default();
        cfg.merge_partial(RawConfig {
            compact: Some(RawCompact {
                enabled: Some(false),
                soft_ratio: Some(0.5),
                hard_ratio: Some(0.7),
                keep_ratio: Some(0.25),
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(!cfg.compact.enabled);
        assert_eq!(cfg.compact.soft_ratio, 0.5);
        assert_eq!(cfg.compact.hard_ratio, 0.7);
        assert_eq!(cfg.compact.keep_ratio, 0.25);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[compact]\nenabled = false\nhard_ratio = 0.9\n").unwrap();
        let mut loaded = Config::default();
        loaded.merge_file(&path).unwrap();
        assert!(!loaded.compact.enabled);
        assert_eq!(loaded.compact.hard_ratio, 0.9);
        assert_eq!(loaded.compact.soft_ratio, 0.65);
        assert_eq!(loaded.compact.keep_ratio, 0.5);
        loaded.compact.validate().unwrap();

        // `Config::load` fails fast on an invalid ratio in project config.
        let project = dir.path().join(".lac");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("config.toml"),
            "[compact]\nsoft_ratio = 0.95\nhard_ratio = 0.8\n",
        )
        .unwrap();
        assert!(Config::load(dir.path(), ConfigOverrides::default()).is_err());
    }

    #[test]
    fn validates_compact_ratios() {
        let cases = [
            (
                CompactConfig {
                    soft_ratio: 0.0,
                    ..Default::default()
                },
                "soft_ratio",
            ),
            (
                CompactConfig {
                    hard_ratio: 1.2,
                    ..Default::default()
                },
                "hard_ratio",
            ),
            (
                CompactConfig {
                    soft_ratio: 0.9,
                    hard_ratio: 0.8,
                    ..Default::default()
                },
                "不能大于",
            ),
            (
                CompactConfig {
                    keep_ratio: 1.0,
                    ..Default::default()
                },
                "keep_ratio",
            ),
        ];
        for (cfg, needle) in cases {
            let err = cfg.validate().unwrap_err().to_string();
            assert!(err.contains(needle), "err={err}");
        }
        let default = CompactConfig::default();
        default.validate().unwrap();
        assert_eq!(default.soft_tokens(1_000), 650);
        assert_eq!(default.hard_tokens(1_000), 800);
    }

    #[test]
    fn parses_provider_and_approval() {
        assert_eq!(
            "openai".parse::<ProviderKind>().unwrap(),
            ProviderKind::OpenAi
        );
        assert_eq!(
            "magpie".parse::<ProviderKind>().unwrap(),
            ProviderKind::Magpie
        );
        assert_eq!("AUTO".parse::<ApprovalMode>().unwrap(), ApprovalMode::Auto);
    }

    #[test]
    fn normalizes_magpie_gateway_urls() {
        assert_eq!(magpie_v1_url("127.0.0.1:3425"), "http://127.0.0.1:3425/v1");
        assert_eq!(
            magpie_v1_url("http://localhost:3425/"),
            "http://localhost:3425/v1"
        );
        assert_eq!(
            magpie_v1_url("https://magpie.lan:3425/v1"),
            "https://magpie.lan:3425/v1"
        );
        assert_eq!(
            parse_gateway_addr(r#"{"addr":"127.0.0.1:4900","pid":1}"#).as_deref(),
            Some("127.0.0.1:4900")
        );
        assert!(parse_gateway_addr("not json").is_none());
    }

    #[test]
    fn magpie_provider_defaults() {
        let cfg = Config {
            provider: ProviderKind::Magpie,
            ..Default::default()
        };
        assert_eq!(cfg.effective_model(), "group/freeauto");
        assert_eq!(cfg.provider_name(), "magpie");
        let explicit = Config {
            base_url: Some("http://127.0.0.1:3425/".into()),
            ..cfg
        };
        assert_eq!(explicit.effective_base_url(), "http://127.0.0.1:3425/v1");
    }

    #[test]
    fn layout_paths_live_under_dot_lac() {
        let root = lac_root_dir().unwrap();
        assert!(root.ends_with(".lac"), "{}", root.display());
        assert!(global_config_dir().unwrap().ends_with(".lac/config"));
        assert!(global_config_path()
            .unwrap()
            .ends_with(".lac/config/config.toml"));
        assert_eq!(data_root_dir().unwrap(), root);
        assert!(sessions_dir().unwrap().ends_with(".lac/sessions"));
    }

    #[test]
    fn migrates_legacy_layout_into_dot_lac_without_overwriting() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join("Library/Application Support/lac");
        std::fs::create_dir_all(legacy.join("sessions")).unwrap();
        std::fs::create_dir_all(legacy.join("logs")).unwrap();
        std::fs::create_dir_all(legacy.join("skills/my-flow")).unwrap();
        std::fs::write(legacy.join("config.toml"), "max_turns = 3\n").unwrap();
        std::fs::write(legacy.join("sessions/a.jsonl"), "{}\n").unwrap();
        std::fs::write(legacy.join("logs/lac-2026-12-30.jsonl"), "{}\n").unwrap();
        std::fs::write(legacy.join("skills/my-flow/SKILL.md"), "# x").unwrap();

        migrate_legacy_from(home.path(), &legacy, &legacy);

        let root = home.path().join(".lac");
        assert_eq!(
            std::fs::read_to_string(root.join("config/config.toml")).unwrap(),
            "max_turns = 3\n"
        );
        assert!(root.join("config/skills/my-flow/SKILL.md").is_file());
        assert!(root.join("sessions/a.jsonl").is_file());
        assert!(root.join("log/lac-2026-12-30.jsonl").is_file());
        assert!(!legacy.exists(), "empty legacy dirs should be removed");
    }

    #[test]
    fn command_allowlist_rejects_shell_chaining() {
        let cfg = Config {
            allowed_commands: vec!["cargo test".into(), "git status".into()],
            ..Default::default()
        };
        assert!(cfg.is_command_allowed("cargo test"));
        assert!(cfg.is_command_allowed("cargo test --lib"));
        assert!(!cfg.is_command_allowed("cargo testx"));
        assert!(!cfg.is_command_allowed("cargo test && rm -rf /"));
        assert!(!cfg.is_command_allowed("cargo test; rm -rf /"));
        assert!(!cfg.is_command_allowed("git status | sh"));
        assert!(!cfg.is_command_allowed("cargo test $(rm -rf /)"));
        assert!(!cfg.is_command_allowed("cargo test > out.txt"));
        assert!(!cfg.is_command_allowed(""));
    }

    #[test]
    fn model_settings_round_trip_preserves_other_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# keep this comment\napproval = \"strict\"\nmax_turns = 7\n\n[mcp.fs]\ncommand = \"npx\"\nargs = [\"-y\", \"server\"]\n",
        )
        .unwrap();
        let settings = ModelSettings {
            provider: ProviderKind::Anthropic,
            model: "claude-custom".into(),
            base_url: Some("https://api.anthropic.com/v1".into()),
            api_key: Some("sk-ant-test".into()),
            context_window: Some(1_000_000),
        };
        settings.save_to(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# keep this comment"), "{raw}");
        assert!(raw.contains("approval = \"strict\""));
        assert!(raw.contains("[mcp.fs]"));
        assert!(raw.contains("command = \"npx\""));
        let loaded = ModelSettings::load_from(&path).unwrap();
        assert_eq!(loaded, settings);
        let mut cfg = Config::default();
        cfg.merge_file(&path).unwrap();
        assert_eq!(cfg.provider, ProviderKind::Anthropic);
        assert_eq!(cfg.effective_model(), "claude-custom");
        assert_eq!(cfg.context_window, Some(1_000_000));
        assert_eq!(cfg.effective_context_window(), 1_000_000);
        assert_eq!(cfg.approval, ApprovalMode::Strict);
        assert_eq!(cfg.mcp.get("fs").map(|s| s.command.as_str()), Some("npx"));
    }

    #[test]
    fn model_settings_save_removes_cleared_optional_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "provider = \"openai\"\nmodel = \"old\"\nbase_url = \"https://example.test/v1\"\napi_key = \"secret\"\n",
        )
        .unwrap();
        let settings = ModelSettings {
            provider: ProviderKind::Ollama,
            model: "qwen2.5-coder:7b".into(),
            base_url: None,
            api_key: Some("   ".into()),
            context_window: Some(128_000),
        };
        settings.save_to(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("base_url"));
        assert!(!raw.contains("api_key"));
        let loaded = ModelSettings::load_from(&path).unwrap();
        assert_eq!(loaded.provider, ProviderKind::Ollama);
        assert_eq!(loaded.base_url, None);
        assert_eq!(loaded.api_key, None);
    }

    #[test]
    fn model_settings_reject_invalid_config_and_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "provider = [unterminated").unwrap();
        let settings = ModelSettings {
            provider: ProviderKind::OpenAi,
            model: "gpt-4o".into(),
            base_url: None,
            api_key: None,
            context_window: Some(128_000),
        };
        assert!(settings.save_to(&path).is_err());
        let good = dir.path().join("good.toml");
        let empty_model = ModelSettings {
            model: "   ".into(),
            ..settings.clone()
        };
        assert!(empty_model.save_to(&good).is_err());
        let zero_window = ModelSettings {
            context_window: Some(0),
            ..settings
        };
        assert!(zero_window.save_to(&good).is_err());
    }

    #[test]
    fn infers_context_window_from_model_and_respects_override() {
        assert_eq!(
            infer_context_window(ProviderKind::OpenAi, "gpt-4o"),
            128_000
        );
        assert_eq!(
            infer_context_window(ProviderKind::OpenAi, "gpt-4.1-mini"),
            1_047_576
        );
        assert_eq!(
            infer_context_window(ProviderKind::Anthropic, "claude-sonnet-4-20250514"),
            200_000
        );
        assert_eq!(
            infer_context_window(ProviderKind::Ollama, "qwen2.5-coder:7b"),
            32_768
        );
        assert_eq!(
            infer_context_window(ProviderKind::Magpie, "group/freeauto"),
            1_048_576
        );
        assert_eq!(
            infer_context_window(ProviderKind::Magpie, "magpie/group/freeauto"),
            1_048_576
        );
        assert_eq!(
            infer_context_window(ProviderKind::OpenAi, "custom-unknown-model"),
            FALLBACK_CONTEXT_WINDOW
        );

        let mut cfg = Config::default();
        assert_eq!(cfg.context_window, None);
        assert_eq!(cfg.effective_context_window(), 128_000);
        cfg.provider = ProviderKind::Anthropic;
        assert_eq!(cfg.effective_context_window(), 200_000);
        cfg.provider = ProviderKind::Magpie;
        assert_eq!(cfg.effective_context_window(), 1_048_576);
        cfg.context_window = Some(65_536);
        assert_eq!(cfg.effective_context_window(), 65_536);
        cfg.context_window = Some(0);
        assert_eq!(cfg.effective_context_window(), 1_048_576);
    }

    #[test]
    fn model_settings_omit_inferred_window_and_preserve_custom_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let inferred = ModelSettings {
            provider: ProviderKind::Magpie,
            model: "group/freeauto".into(),
            base_url: None,
            api_key: None,
            context_window: Some(1_048_576),
        };
        inferred.save_to(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("context_window"), "{raw}");
        let loaded = ModelSettings::load_from(&path).unwrap();
        assert_eq!(loaded.context_window, None);
        assert_eq!(loaded.effective_context_window(), 1_048_576);

        let custom = ModelSettings {
            context_window: Some(200_000),
            ..inferred
        };
        custom.save_to(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("context_window = 200000"), "{raw}");
        let loaded = ModelSettings::load_from(&path).unwrap();
        assert_eq!(loaded.context_window, Some(200_000));
    }
}
