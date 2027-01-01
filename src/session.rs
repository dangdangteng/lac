use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

use crate::llm::Message;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    Message { message: Message },
}

/// Borrowed mirror of [`Record`] for serialization: avoids cloning every
/// message (tool outputs can be tens of KB) just to persist it.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RecordRef<'a> {
    Meta {
        id: &'a str,
        created_at: &'a str,
        workdir: &'a str,
        model: &'a str,
    },
    Message {
        message: &'a Message,
    },
}

/// Minimal borrowed header for `info()`/`list()`: skips the `message` payload
/// entirely instead of deserializing (and copying) full tool outputs just to
/// count messages and read the first user line.
#[derive(Deserialize)]
struct MessageHead<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
}

#[derive(Deserialize)]
struct RecordHead<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    message: Option<MessageHead<'a>>,
    #[serde(default, borrow)]
    created_at: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    workdir: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
}

/// Extracts the first line (<= 70 chars) of a JSON line's `"content"` value
/// without deserializing/copying the entire message body. Display-only.
fn extract_first_line_preview(raw: &[u8]) -> String {
    let Some(start) = raw
        .windows(b"\"content\"".len())
        .position(|w| w == b"\"content\"")
    else {
        return String::new();
    };
    let rest = &raw[start + b"\"content\"".len()..];
    let Some(colon) = rest.iter().position(|&b| b == b':') else {
        return String::new();
    };
    let mut s = &rest[colon + 1..];
    while s.first() == Some(&b' ') {
        s = &s[1..];
    }
    if s.first() != Some(&b'"') {
        return String::new();
    }
    s = &s[1..];
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() && out.chars().count() < 70 {
        match s[i] {
            b'"' => break,
            b'\\' => {
                if i + 1 >= s.len() {
                    break;
                }
                match s[i + 1] {
                    b'n' | b'r' => break,
                    b't' => {
                        out.push(' ');
                        i += 2;
                    }
                    b'"' => {
                        out.push('"');
                        i += 2;
                    }
                    b'\\' => {
                        out.push('\\');
                        i += 2;
                    }
                    b'u' => {
                        i += 2;
                        while i < s.len() && s[i].is_ascii_hexdigit() {
                            i += 1;
                        }
                    }
                    other => {
                        out.push(other as char);
                        i += 2;
                    }
                }
            }
            b if b < 0x80 => {
                out.push(b as char);
                i += 1;
            }
            _ => {
                let Some(ch) = std::str::from_utf8(&s[i..])
                    .ok()
                    .and_then(|t| t.chars().next())
                else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: String,
    pub created_at: String,
    pub workdir: String,
    pub model: String,
    pub message_count: usize,
    pub preview: String,
}

pub struct SessionStore {
    dir: PathBuf,
    /// Exclusive advisory lock held for the session this process is writing
    /// (id + lock file handle). Dropping the handle releases the OS lock.
    active_lock: std::sync::Mutex<Option<(String, fs::File)>>,
    /// Ephemeral mode (`--no-session`): reads still work, but creating a
    /// session, locking it and appending messages never touch the disk.
    ephemeral: bool,
}

impl SessionStore {
    pub fn new() -> Result<Self> {
        let dir =
            crate::config::sessions_dir().ok_or_else(|| anyhow!("无法确定用户主目录（~/.lac）"))?;
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            active_lock: std::sync::Mutex::new(None),
            ephemeral: false,
        })
    }

    /// Ephemeral store for `--no-session` (pi-style): nothing is written to
    /// `~/.lac/sessions`, no lock files are created, while `--sessions` /
    /// `--resume` can still read existing sessions.
    pub fn new_ephemeral() -> Result<Self> {
        let mut store = Self::new()?;
        store.ephemeral = true;
        Ok(store)
    }

    /// Takes an exclusive advisory lock (`<id>.lock`, OS-level `flock`) so two
    /// lac processes can never append to the same session concurrently.
    /// Re-locking the id already held is a no-op; locking a different id
    /// releases the previous lock. Released on drop / process exit.
    pub fn lock_session(&self, id: &str) -> Result<()> {
        if self.ephemeral {
            return Ok(());
        }
        let mut held = self.active_lock.lock().unwrap_or_else(|e| e.into_inner());
        if held.as_ref().is_some_and(|(locked, _)| locked == id) {
            return Ok(());
        }
        let path = self.dir.join(format!("{id}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("打开会话锁 {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!(
                    "会话 {id} 正被另一个 lac 进程使用（同一会话同一时间只允许一个进程写入）；请等待其退出，或恢复其他会话"
                )
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("锁定会话 {}", id))
            }
        }
        *held = Some((id.to_string(), file));
        Ok(())
    }

    /// Releases the active session lock (if any).
    pub fn release_session_lock(&self) {
        *self.active_lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn create(&self, workdir: &Path, model: &str) -> Result<String> {
        if self.ephemeral {
            return Ok("ephemeral".to_string());
        }
        let workdir = workdir.display().to_string();
        // Multiple lac processes may start in the same second: try nonces and
        // create the file atomically with `create_new` so ids never collide.
        for attempt in 0..32u32 {
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos();
            let now = Local::now().format("%Y%m%d-%H%M%S").to_string();
            let pid = std::process::id();
            let nonce = (nanos ^ pid.wrapping_mul(0x9e37_79b9) ^ attempt.wrapping_mul(0x85eb_ca6b))
                & 0xffff;
            let id = format!("{now}-{nonce:04x}");
            let path = self.path_for(&id)?;
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let meta = RecordRef::Meta {
                        id: &id,
                        created_at: &now,
                        workdir: &workdir,
                        model,
                    };
                    serde_json::to_writer(&mut file, &meta)?;
                    file.write_all(b"\n")?;
                    file.flush()?;
                    return Ok(id);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Err(anyhow!("无法生成唯一会话 ID"))
    }

    /// Appends several messages with a single open + buffered write, so a turn
    /// with many tool steps does not open/close the session file per message.
    pub fn append_messages<'a>(
        &self,
        id: &str,
        messages: impl IntoIterator<Item = &'a Message>,
    ) -> Result<()> {
        if self.ephemeral {
            return Ok(());
        }
        let path = self.path_for(id)?;
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let mut writer = BufWriter::new(file);
        for message in messages {
            serde_json::to_writer(&mut writer, &RecordRef::Message { message })?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
        Ok(())
    }

    pub fn load_messages(&self, id: &str) -> Result<Vec<Message>> {
        let path = self.path_for(id)?;
        let file = fs::File::open(&path).with_context(|| format!("打开会话 {}", id))?;
        let mut reader = BufReader::new(file);
        let mut out = Vec::new();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            if buf.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            // Meta lines are skipped (they don't match the single `message` variant).
            if let Ok(Record::Message { mut message }) = serde_json::from_slice::<Record>(&buf) {
                // Older sessions may still contain one-shot tail hints written
                // before transient stripping existed; drop them on resume.
                message.strip_transient();
                out.push(message);
            }
        }
        Ok(out)
    }

    pub fn list(&self) -> Result<Vec<SessionInfo>> {
        let mut list = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.path().extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let id = entry
                .file_name()
                .to_string_lossy()
                .trim_end_matches(".jsonl")
                .to_string();
            if let Ok(info) = self.info(&id) {
                list.push(info);
            }
        }
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(list)
    }

    pub fn info(&self, id: &str) -> Result<SessionInfo> {
        let path = self.path_for(id)?;
        let file = fs::File::open(&path)?;
        let mut reader = BufReader::new(file);
        let mut meta: Option<(String, String, String)> = None;
        let mut count = 0;
        let mut preview = String::new();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            if let Ok(record) = serde_json::from_slice::<RecordHead<'_>>(&buf) {
                match record.kind.as_ref() {
                    "meta" => {
                        if let (Some(created_at), Some(workdir), Some(model)) =
                            (record.created_at, record.workdir, record.model)
                        {
                            meta = Some((
                                created_at.into_owned(),
                                workdir.into_owned(),
                                model.into_owned(),
                            ));
                        }
                    }
                    "message" => {
                        count += 1;
                        if record.message.as_ref().is_some_and(|m| m.role == "user")
                            && preview.is_empty()
                        {
                            preview = extract_first_line_preview(&buf);
                        }
                    }
                    _ => {}
                }
            }
        }
        let (created_at, workdir, model) = meta.ok_or_else(|| anyhow!("会话缺少元信息"))?;
        Ok(SessionInfo {
            id: id.to_string(),
            created_at,
            workdir,
            model,
            message_count: count,
            preview,
        })
    }

    pub fn resolve(&self, prefix: &str) -> Result<String> {
        if prefix == "latest" {
            let list = self.list()?;
            return list
                .first()
                .map(|s| s.id.clone())
                .ok_or_else(|| anyhow!("没有可恢复的会话"));
        }
        let exact = self.path_for(prefix)?;
        if exact.exists() {
            return Ok(prefix.to_string());
        }
        let matches: Vec<String> = self
            .list()?
            .into_iter()
            .map(|s| s.id)
            .filter(|id| id.starts_with(prefix))
            .collect();
        match matches.len() {
            0 => Err(anyhow!("找不到会话 '{prefix}'")),
            1 => Ok(matches[0].clone()),
            _ => Err(anyhow!(
                "会话前缀 '{prefix}' 匹配多个：{}",
                matches.join(", ")
            )),
        }
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let resolved = self.resolve(id)?;
        fs::remove_file(self.path_for(&resolved)?).with_context(|| format!("删除会话 {}", resolved))
    }

    fn path_for(&self, id: &str) -> Result<PathBuf> {
        if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
            return Err(anyhow!("无效的会话 ID"));
        }
        Ok(self.dir.join(format!("{id}.jsonl")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_store_never_writes_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore {
            dir: dir.path().to_path_buf(),
            active_lock: std::sync::Mutex::new(None),
            ephemeral: true,
        };
        let id = store.create(Path::new("/tmp/proj"), "m").unwrap();
        assert_eq!(id, "ephemeral");
        store.lock_session(&id).unwrap();
        store.append_messages(&id, [&Message::user("hi")]).unwrap();
        // No .jsonl or .lock files were created.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        store.release_session_lock();
    }

    #[test]
    fn concurrent_creates_produce_unique_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(SessionStore {
            dir: dir.path().to_path_buf(),
            active_lock: std::sync::Mutex::new(None),
            ephemeral: false,
        });
        let mut handles = Vec::new();
        for _ in 0..16 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                store.create(Path::new("/tmp/proj"), "m").unwrap()
            }));
        }
        let ids: std::collections::HashSet<String> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(ids.len(), 16);
        for id in ids {
            assert!(!store.load_messages(&id).unwrap().is_empty() || store.info(&id).is_ok());
        }
    }

    #[test]
    fn session_lock_blocks_second_holder_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let first = SessionStore {
            dir: dir.path().to_path_buf(),
            active_lock: std::sync::Mutex::new(None),
            ephemeral: false,
        };
        let second = SessionStore {
            dir: dir.path().to_path_buf(),
            active_lock: std::sync::Mutex::new(None),
            ephemeral: false,
        };
        first.lock_session("s1").unwrap();
        // Re-locking the same id in the same store is a no-op.
        first.lock_session("s1").unwrap();
        // A second holder (another SessionStore / process) is refused.
        let err = second.lock_session("s1").unwrap_err().to_string();
        assert!(err.contains("正被另一个 lac 进程使用"), "{err}");
        // Other sessions are unaffected.
        second.lock_session("s2").unwrap();
        // Releasing makes the session available again.
        first.release_session_lock();
        second.lock_session("s1").unwrap();
    }

    #[test]
    fn creates_and_loads_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore {
            dir: dir.path().to_path_buf(),
            active_lock: std::sync::Mutex::new(None),
            ephemeral: false,
        };
        let id = store.create(Path::new("/tmp/proj"), "test-model").unwrap();
        store
            .append_messages(
                &id,
                [&Message::user("hello"), &Message::assistant("hi", None)],
            )
            .unwrap();
        let msgs = store.load_messages(&id).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content.as_deref(), Some("hello"));
        assert_eq!(msgs[1].role, "assistant");
        assert_eq!(store.resolve(&id[..8]).unwrap(), id);
        assert_eq!(store.list().unwrap()[0].preview, "hello");
        store.delete(&id).unwrap();
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn info_preview_handles_escaped_text_and_large_tool_output() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore {
            dir: dir.path().to_path_buf(),
            active_lock: std::sync::Mutex::new(None),
            ephemeral: false,
        };
        let id = store.create(Path::new("/tmp/proj"), "m").unwrap();
        store
            .append_messages(
                &id,
                [
                    &Message::user("第一行 \"带引号\"\n第二行"),
                    &Message::tool_result("call_1", "x".repeat(200_000)),
                ],
            )
            .unwrap();
        let info = store.info(&id).unwrap();
        assert_eq!(info.message_count, 2);
        assert_eq!(info.preview, "第一行 \"带引号\"");
        store.delete(&id).unwrap();
    }
}
