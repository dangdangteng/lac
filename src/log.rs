//! Structured operation and error logging.
//!
//! Every meaningful operation (app start, config load, LLM request/response,
//! tool calls, approvals, session changes, slash commands, management
//! commands) and every error is written as one JSON line to
//! `~/.lac/log/lac-YYYY-MM-DD.jsonl`.
//!
//! Contract:
//! - Logging must never break an operation: all I/O errors are swallowed.
//! - Uninitialised loggers (unit tests, library use) are cheap no-ops.
//! - A disabled logger costs one atomic load; expensive payloads (`debug`
//!   arguments, detailed dumps) are gated with `is_enabled(Level::Debug)`.
//! - Never log secrets (API keys). Outputs/errors are truncated so a single
//!   record stays bounded; files rotate at 8 MB and logs older than 14 days
//!   are pruned on start.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use chrono::{Duration, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Per-file size cap before rotating to `lac-YYYY-MM-DD.1.jsonl`.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Log files older than this many days are removed on startup.
const RETAIN_DAYS: i64 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl Level {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" | "err" => Some(Self::Error),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    fn rank(self) -> u8 {
        self as u8
    }
}

/// One log line. `data` carries event-specific fields; errors add `"error"`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogRecord {
    pub ts: String,
    pub level: String,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(default)]
    pub data: Value,
}

struct OpenFile {
    date: String,
    path: PathBuf,
    file: BufWriter<File>,
    size: u64,
    buffered: usize,
    last_flush: std::time::Instant,
}

/// Append-only writer for one directory, with daily files, size rotation and
/// retention pruning. Kept separate from the global logger so tests can drive
/// it with an explicit temp directory.
struct Writer {
    dir: RwLock<PathBuf>,
    state: Mutex<Option<OpenFile>>,
    max_bytes: u64,
}

impl Writer {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir: RwLock::new(dir),
            state: Mutex::new(None),
            max_bytes: MAX_FILE_BYTES,
        }
    }

    fn set_dir(&self, dir: PathBuf) {
        if let Ok(mut guard) = self.dir.write() {
            if *guard != dir {
                *guard = dir;
                // Force reopening in the new directory.
                if let Ok(mut state) = self.state.lock() {
                    *state = None;
                }
            }
        }
    }

    fn dir(&self) -> PathBuf {
        self.dir.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Buffered append: batches small info lines (<= 16 KiB / 250 ms), while
    /// warnings/errors flush immediately so diagnostics survive a crash.
    fn write_line(&self, line: &str, date: &str, urgent: bool) {
        let dir = self.dir();
        if dir.as_os_str().is_empty() {
            return;
        }
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let need_open = match guard.as_ref() {
            Some(open) => open.date != date || open.path.parent() != Some(dir.as_path()),
            None => true,
        };
        if need_open {
            if fs::create_dir_all(&dir).is_err() {
                return;
            }
            let path = dir.join(format!("lac-{date}.jsonl"));
            let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else {
                return;
            };
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            *guard = Some(OpenFile {
                date: date.to_string(),
                path,
                file: BufWriter::new(file),
                size,
                buffered: 0,
                last_flush: std::time::Instant::now(),
            });
        }
        let Some(open) = guard.as_mut() else {
            return;
        };
        if open.size > 0 && open.size + line.len() as u64 > self.max_bytes {
            let _ = open.file.flush();
            open.buffered = 0;
            let backup = dir.join(format!("lac-{date}.1.jsonl"));
            let _ = fs::rename(&open.path, &backup);
            if let Ok(file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&open.path)
            {
                open.file = BufWriter::new(file);
                open.size = 0;
            }
        }
        if open.file.write_all(line.as_bytes()).is_ok() {
            open.size += line.len() as u64;
            open.buffered += line.len();
        }
        if urgent
            || open.buffered >= 16 * 1024
            || open.last_flush.elapsed() >= std::time::Duration::from_millis(250)
        {
            let _ = open.file.flush();
            open.buffered = 0;
            open.last_flush = std::time::Instant::now();
        }
    }

    fn flush(&self) {
        if let Ok(mut guard) = self.state.lock() {
            if let Some(open) = guard.as_mut() {
                let _ = open.file.flush();
                open.buffered = 0;
                open.last_flush = std::time::Instant::now();
            }
        }
    }

    fn prune(&self) {
        prune_dir(&self.dir());
    }
}

struct Logger {
    enabled: AtomicBool,
    level: AtomicU8,
    writer: Writer,
}

impl Logger {
    fn new(enabled: bool, level: Level, dir: PathBuf) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            level: AtomicU8::new(level.rank()),
            writer: Writer::new(dir),
        }
    }

    fn accepts(&self, level: Level) -> bool {
        self.enabled.load(Ordering::Relaxed) && level.rank() >= self.level.load(Ordering::Relaxed)
    }

    fn emit(&self, level: Level, event: &str, data: Value) {
        if !self.accepts(level) {
            return;
        }
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        let date = ts[..10].to_string();
        let record = LogRecord {
            ts,
            level: level.as_str().to_string(),
            event: event.to_string(),
            session: current_session(),
            instance: current_instance(),
            data,
        };
        if let Ok(mut line) = serde_json::to_string(&record) {
            line.push('\n');
            self.writer
                .write_line(&line, &date, level.rank() > Level::Info.rank());
        }
    }
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn env_flag(name: &str) -> Option<bool> {
    let raw = std::env::var(name).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

fn env_dir() -> Option<PathBuf> {
    std::env::var("LAC_LOG_DIR")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| expand_dir(&v))
}

fn env_level() -> Level {
    std::env::var("LAC_LOG_LEVEL")
        .ok()
        .and_then(|v| Level::parse(&v))
        .unwrap_or(Level::Info)
}

/// Default log directory under the system data dir, honoring `LAC_LOG_DIR`.
pub fn default_dir() -> PathBuf {
    env_dir().unwrap_or_else(default_data_log_dir)
}

/// `~/.lac/log` (falls back to the temp dir when home cannot be resolved).
pub fn default_data_log_dir() -> PathBuf {
    crate::config::lac_root_dir()
        .map(|d| d.join("log"))
        .unwrap_or_else(|| std::env::temp_dir().join("lac-log"))
}

/// Expands a leading `~/` to the user's home directory.
pub fn expand_dir(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Initialises the global logger from environment variables. Called once at
/// process start so errors before config loading can still be recorded.
pub fn init_early() {
    let _ = LOGGER.get_or_init(|| {
        let enabled = env_flag("LAC_LOG").unwrap_or(true);
        let logger = Logger::new(enabled, env_level(), default_dir());
        if enabled {
            logger.writer.prune();
        }
        logger
    });
}

/// Applies settings from the loaded config (enabled / level / directory).
pub fn configure_from_config(config: &crate::config::Config) {
    apply(
        config.log_enabled,
        &config.log_level,
        config.effective_log_dir(),
    );
}

fn apply(enabled: bool, level: &str, dir: PathBuf) {
    let logger = LOGGER.get_or_init(|| {
        let l = Logger::new(
            enabled,
            Level::parse(level).unwrap_or(Level::Info),
            dir.clone(),
        );
        if enabled {
            l.writer.prune();
        }
        l
    });
    logger.enabled.store(enabled, Ordering::Relaxed);
    logger.level.store(
        Level::parse(level).unwrap_or(Level::Info).rank(),
        Ordering::Relaxed,
    );
    logger.writer.set_dir(dir);
    if enabled {
        logger.writer.prune();
    }
}

/// True when an event at `level` would be written right now.
pub fn is_enabled(level: Level) -> bool {
    LOGGER.get().is_some_and(|l| l.accepts(level))
}

static SESSION: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn session_cell() -> &'static RwLock<Option<String>> {
    SESSION.get_or_init(|| RwLock::new(None))
}

/// Tags all subsequent records with the active session id.
pub fn set_session(id: &str) {
    if let Ok(mut guard) = session_cell().write() {
        *guard = Some(id.to_string());
    }
}

/// Clears the active session tag (e.g. after `/new`).
pub fn clear_session() {
    if let Ok(mut guard) = session_cell().write() {
        *guard = None;
    }
}

fn current_session() -> Option<String> {
    session_cell().read().ok().and_then(|g| g.clone())
}

static INSTANCE: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn instance_cell() -> &'static RwLock<Option<String>> {
    INSTANCE.get_or_init(|| RwLock::new(None))
}

/// Tags all subsequent records with the current instance name (`--instance`).
pub fn set_instance(name: &str) {
    let name = name.trim();
    if let Ok(mut guard) = instance_cell().write() {
        *guard = (!name.is_empty()).then(|| name.to_string());
    }
}

fn current_instance() -> Option<String> {
    instance_cell().read().ok().and_then(|g| g.clone())
}

/// Drops the open file handle so the next record reopens the daily file.
/// Used after `lac logs --clear` deletes files that are still open.
pub fn reset_writer() {
    if let Some(logger) = LOGGER.get() {
        if let Ok(mut state) = logger.writer.state.lock() {
            *state = None;
        }
    }
}

/// Flushes buffered log lines to disk. Called at process exit and after a run.
pub fn flush() {
    if let Some(logger) = LOGGER.get() {
        logger.writer.flush();
    }
}

pub fn debug(event: &str, data: Value) {
    emit(Level::Debug, event, data);
}

pub fn info(event: &str, data: Value) {
    emit(Level::Info, event, data);
}

pub fn warn(event: &str, data: Value) {
    emit(Level::Warn, event, data);
}

pub fn error(event: &str, data: Value) {
    emit(Level::Error, event, data);
}

/// Records an error-level event, putting the full anyhow chain into `error`.
pub fn error_anyhow(event: &str, err: &anyhow::Error, extra: Value) {
    error(event, error_payload(err, extra));
}

fn error_payload(err: &anyhow::Error, extra: Value) -> Value {
    let mut data = match extra {
        Value::Object(map) => Value::Object(map),
        Value::Null => json!({}),
        other => json!({ "detail": other }),
    };
    if let Some(map) = data.as_object_mut() {
        map.entry("error".to_string())
            .or_insert_with(|| Value::String(format!("{err:#}")));
    }
    data
}

fn emit(level: Level, event: &str, data: Value) {
    if let Some(logger) = LOGGER.get() {
        logger.emit(level, event, data);
    }
}

/// Truncates text to `max_chars` characters (plus an ellipsis) for log fields.
pub fn excerpt(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_string();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn is_log_file_name(name: &str) -> bool {
    name.starts_with("lac-") && name.ends_with(".jsonl")
}

/// Lists log files (oldest first: rotated `.1` files sort before the current one).
pub fn list_log_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            e.file_type().map(|t| t.is_file()).unwrap_or(false)
                && is_log_file_name(&e.file_name().to_string_lossy())
        })
        .map(|e| e.path())
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    files
}

/// Reads and parses all log records in a directory, oldest first. Malformed
/// lines (e.g. a line torn by a crash) are skipped.
pub fn read_records(dir: &Path) -> Vec<LogRecord> {
    let mut out = Vec::new();
    for file in list_log_files(dir) {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<LogRecord>(line) {
                out.push(record);
            }
        }
    }
    out
}

fn date_from_file_name(name: &str) -> Option<NaiveDate> {
    let rest = name.strip_prefix("lac-")?;
    let date = rest.get(..10)?;
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

fn prune_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = Local::now().date_naive() - Duration::days(RETAIN_DAYS);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_log_file_name(&name) {
            continue;
        }
        if entry.file_type().map(|t| !t.is_file()).unwrap_or(true) {
            continue;
        }
        if date_from_file_name(&name).is_some_and(|d| d < cutoff) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_logger(dir: &Path) -> Logger {
        Logger {
            enabled: AtomicBool::new(true),
            level: AtomicU8::new(Level::Info.rank()),
            writer: Writer {
                dir: RwLock::new(dir.to_path_buf()),
                state: Mutex::new(None),
                // Controlled rotation threshold for tests (~2 records per file).
                max_bytes: 400,
            },
        }
    }

    fn records(logger: &Logger, dir: &Path) -> Vec<LogRecord> {
        logger.writer.flush();
        read_records(dir)
    }

    #[test]
    fn writes_jsonl_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(dir.path());
        logger.emit(
            Level::Error,
            "tool.error",
            json!({"name": "read_file", "error": "boom"}),
        );
        logger.emit(Level::Info, "tool.end", json!({"name": "read_file"}));
        let records = records(&logger, dir.path());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].event, "tool.error");
        assert_eq!(records[0].level, "error");
        assert_eq!(records[0].data["name"], "read_file");
        assert_eq!(records[1].level, "info");
        assert!(!records[0].ts.is_empty());
    }

    #[test]
    fn filters_by_level_and_enabled_flag() {
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(dir.path());
        logger.emit(Level::Debug, "dbg", json!({}));
        assert!(
            records(&logger, dir.path()).is_empty(),
            "debug must be filtered at info level"
        );
        logger.enabled.store(false, Ordering::Relaxed);
        logger.emit(Level::Error, "err", json!({}));
        assert!(
            records(&logger, dir.path()).is_empty(),
            "disabled logger must not write"
        );
    }

    #[test]
    fn rotates_when_file_exceeds_cap() {
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(dir.path());
        let big = "x".repeat(80);
        for _ in 0..4 {
            logger.emit(Level::Info, "big", json!({ "payload": big }));
        }
        let files = list_log_files(dir.path());
        assert!(files.len() >= 2, "expected rotation, got {files:?}");
        assert!(files
            .iter()
            .any(|f| f.to_string_lossy().ends_with(".1.jsonl")));
        // All records survive across the rotated files.
        assert_eq!(records(&logger, dir.path()).len(), 4);
    }

    #[test]
    fn prunes_expired_logs_only() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("lac-2000-01-01.jsonl");
        let old_rot = dir.path().join("lac-2000-01-01.1.jsonl");
        let keep = dir.path().join("lac-2999-01-01.jsonl");
        let other = dir.path().join("notes.txt");
        for p in [&old, &old_rot, &keep, &other] {
            fs::write(p, "{}").unwrap();
        }
        prune_dir(dir.path());
        assert!(!old.exists());
        assert!(!old_rot.exists());
        assert!(keep.exists());
        assert!(other.exists());
    }

    #[test]
    fn default_log_dir_is_under_dot_lac() {
        assert!(default_data_log_dir().ends_with(".lac/log"));
    }

    #[test]
    fn excerpt_bounds_length() {
        assert_eq!(excerpt("short", 10), "short");
        let cut = excerpt(&"中".repeat(50), 10);
        assert_eq!(cut.chars().count(), 11);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn error_payload_adds_chain() {
        let err = anyhow::anyhow!("inner").context("outer");
        let data = error_payload(&err, json!({"tool": "exec_command"}));
        assert_eq!(data["tool"], "exec_command");
        assert!(data["error"].as_str().unwrap().contains("outer"));
        assert!(data["error"].as_str().unwrap().contains("inner"));
        // Non-object data is preserved instead of being dropped.
        let data = error_payload(&err, json!("extra"));
        assert_eq!(data["detail"], "extra");
        assert!(data["error"].as_str().unwrap().contains("inner"));
    }
}
