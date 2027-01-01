use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::rc::Rc;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use walkdir::WalkDir;

use super::{has_parent_traversal, Tool, ToolContext};
use crate::error::Permission;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegexKind {
    Pattern,
    Literal,
    Glob,
}

/// Small LRU of compiled regexes: agents commonly repeat the same search/glob
/// pattern across turns, and `regex::Regex::new` is a non-trivial compilation.
fn cached_regex(kind: RegexKind, pattern: &str) -> Result<regex::Regex> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<(RegexKind, String, regex::Regex)>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    if let Ok(mut list) = cache.lock() {
        if let Some(pos) = list.iter().position(|(k, p, _)| *k == kind && p == pattern) {
            let entry = list.remove(pos);
            list.push(entry);
            return Ok(list.last().unwrap().2.clone());
        }
    }
    let source = match kind {
        RegexKind::Literal => regex::escape(pattern),
        RegexKind::Pattern | RegexKind::Glob => pattern.to_string(),
    };
    let re = regex::Regex::new(&source).context(match kind {
        RegexKind::Glob => "无效的 glob 模式",
        RegexKind::Pattern | RegexKind::Literal => "无效的正则表达式",
    })?;
    if let Ok(mut list) = cache.lock() {
        if list.len() >= 8 {
            list.remove(0);
        }
        list.push((kind, pattern.to_string(), re.clone()));
    }
    Ok(re)
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".lac",
    "dist",
    ".venv",
    "build",
    "out",
    ".next",
    "__pycache__",
    "vendor",
    "coverage",
    ".idea",
    ".vscode",
    ".gradle",
];
/// Refuse to slurp files larger than this into the model context path.
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;
/// Files above this size are skipped by search.
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_READ_LINES: usize = 400;
const MAX_READ_LINES: usize = 2000;

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "读取文本文件内容（带行号）；大文件用 offset/limit 分页。"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "相对工作目录的文件路径"},
                "offset": {"type": "integer", "description": "起始行号（从 1 开始）", "minimum": 1},
                "limit": {"type": "integer", "description": "最多行数（默认 400，最大 2000）", "minimum": 1}
            },
            "required": ["path"]
        })
    }
    fn permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let (args, ctx) = (args.clone(), ctx.clone());
        blocking(move || read_file(&args, &ctx)).await
    }
}

/// Runs a blocking filesystem tool on the blocking pool. Without this, a batch
/// of "parallel" read tools would still execute serially on the async runtime
/// thread, and large directory walks would stall the TUI/network tasks.
async fn blocking<F>(f: F) -> Result<String>
where
    F: FnOnce() -> Result<String> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow!("工具执行线程异常：{e}"))?
}

fn read_file(args: &Value, ctx: &ToolContext) -> Result<String> {
    let path_str = arg_str(args, "path")?;
    if has_parent_traversal(path_str) {
        return Err(anyhow!("不允许使用 '..' 路径成分"));
    }
    let path = ctx.resolve_path(path_str)?;
    let meta = fs::metadata(&path).with_context(|| format!("读取 {}", path.display()))?;
    if meta.is_dir() {
        return Err(anyhow!(
            "'{}' 是目录，请使用 search（mode=files 或 content）",
            path_str
        ));
    }
    if meta.len() > MAX_READ_BYTES {
        return Err(anyhow!(
                "文件过大（{} 字节，上限 {} 字节），请改用 search 定位（内容用 pattern，目录文件用 mode=files）或 exec_command 处理",
                meta.len(),
                MAX_READ_BYTES
            ));
    }
    let bytes = fs::read(&path).with_context(|| format!("读取 {}", path.display()))?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return Err(anyhow!("'{}' 看起来是二进制文件，无法按文本读取", path_str));
    }
    let content = decode_text(&bytes);
    let offset = args
        .get("offset")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_READ_LINES as u64)
        .clamp(1, MAX_READ_LINES as u64) as usize;
    let start = offset - 1;
    let end = start.saturating_add(limit);
    // Single pass: count all lines for the footer while retaining only the
    // requested window (collecting every line pointer wastes memory on big files).
    let mut total_lines = 0usize;
    let mut selected: Vec<&str> = Vec::with_capacity(limit.min(256));
    for (i, line) in content.lines().enumerate() {
        total_lines += 1;
        if i >= start && i < end {
            selected.push(line);
        }
    }
    if total_lines == 0 {
        return Ok(format!("(空文件，{} 字节，无换行内容)", meta.len()));
    }
    if offset > total_lines {
        return Err(anyhow!(
            "offset {} 超出文件范围（共 {} 行）；请将 offset 改为 1–{} 之间的值",
            offset,
            total_lines,
            total_lines
        ));
    }
    use std::fmt::Write as _;
    // Stop adding lines before the global output cap so the pagination
    // footer always survives: Registry truncates from the end, which used
    // to cut off the "shown X-Y of N" hint on wide lines.
    let budget = ctx
        .config
        .max_tool_output_bytes
        .saturating_sub(200)
        .max(256);
    let mut out = String::with_capacity(budget.min(64 * 1024));
    let mut shown = 0usize;
    let mut wide_cut = false;
    for (i, line) in selected.iter().enumerate() {
        let before = out.len();
        let _ = writeln!(out, "{:>5}\t{}", start + i + 1, line);
        if out.len() > budget {
            out.truncate(before);
            // A single line wider than the budget cannot be paged away: keep a
            // marked prefix of it and let the footer suggest byte-level slicing.
            if shown == 0 {
                let room = budget.saturating_sub(before + 8);
                let mut cut: String = line.chars().take(room).collect();
                cut.push('…');
                let _ = writeln!(out, "{:>5}\t{}", start + i + 1, cut);
                shown += 1;
            }
            wide_cut = true;
            break;
        }
        shown += 1;
    }
    let shown_end = start + shown;
    if shown_end < total_lines {
        let _ = write!(
            out,
            "\n... [共 {} 行，已显示第 {}–{} 行；继续请用 offset={}]",
            total_lines,
            start + 1,
            shown_end,
            shown_end + 1
        );
    } else if wide_cut {
        // Pagination cannot help a file made of very long lines; give the model
        // a byte-level way to slice it instead of the useless offset hint.
        let _ = write!(
            out,
            "\n... [单行过长已截断；分页无效，请用 exec_command 配合 `cut -c1-2000 '{path_str}'` 或 `dd if='{path_str}' bs=1 skip=N count=M` 分段读取]"
        );
    }
    Ok(out)
}

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "创建或完整覆盖文件，自动创建父目录。"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "相对路径"},
                "content": {"type": "string", "description": "完整文件内容"}
            },
            "required": ["path", "content"]
        })
    }
    fn permission(&self) -> Permission {
        Permission::Write
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let (args, ctx) = (args.clone(), ctx.clone());
        blocking(move || write_file(&args, &ctx)).await
    }
}

fn write_file(args: &Value, ctx: &ToolContext) -> Result<String> {
    let path_str = arg_str(args, "path")?;
    if has_parent_traversal(path_str) {
        return Err(anyhow!("不允许使用 '..' 路径成分"));
    }
    let content = arg_str(args, "content")?;
    let path = ctx.resolve_path(path_str)?;
    let old_lines = fs::metadata(&path).ok().filter(|m| m.is_file()).map(|m| {
        (m.len() <= MAX_READ_BYTES)
            .then(|| fs::read_to_string(&path).ok().map(|s| s.lines().count()))
            .flatten()
    });
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, content).with_context(|| format!("写入 {}", path.display()))?;
    let lines = content.lines().count();
    let bytes = content.len();
    let receipt = match old_lines {
        None => format!("已创建 {path_str}（{lines} 行，{bytes} 字节）"),
        Some(Some(old)) => {
            format!("已覆盖 {path_str}（原 {old} 行 → 新 {lines} 行，{bytes} 字节）")
        }
        Some(None) => {
            format!("已覆盖 {path_str}（原文件过大未计行数 → 新 {lines} 行，{bytes} 字节）")
        }
    };
    let preview = numbered_lines(content, 1, 5, 5);
    if preview.is_empty() {
        Ok(receipt)
    } else {
        Ok(format!("{receipt}\n{preview}"))
    }
}

/// Renders lines `from..=to` (1-based) of `text` with the same `"{:>5}\t"`
/// numbering as `read_file`, each line capped at 160 chars and at most
/// `max_lines` lines, so write/edit receipts show the resulting state without
/// forcing the model into an extra verification `read_file` round trip.
fn numbered_lines(text: &str, from: usize, to: usize, max_lines: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut shown = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let n = idx + 1;
        if n < from {
            continue;
        }
        if n > to || shown >= max_lines {
            break;
        }
        let snippet = if line.chars().count() > 160 {
            let mut t: String = line.chars().take(160).collect();
            t.push('…');
            t
        } else {
            line.to_string()
        };
        let _ = writeln!(out, "{:>5}\t{}", n, snippet);
        shown += 1;
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "精确替换文件中的字符串；old_string 需与原文一致且默认唯一。"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "相对路径"},
                "old_string": {"type": "string", "description": "要替换的原文片段"},
                "new_string": {"type": "string", "description": "替换后的片段"},
                "replace_all": {"type": "boolean", "description": "替换所有匹配（默认 false）"}
            },
            "required": ["path", "old_string", "new_string"]
        })
    }
    fn permission(&self) -> Permission {
        Permission::Write
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let (args, ctx) = (args.clone(), ctx.clone());
        blocking(move || edit_file(&args, &ctx)).await
    }
}

fn edit_file(args: &Value, ctx: &ToolContext) -> Result<String> {
    let path_str = arg_str(args, "path")?;
    if has_parent_traversal(path_str) {
        return Err(anyhow!("不允许使用 '..' 路径成分"));
    }
    let old_input = arg_str(args, "old_string")?;
    let new_input = arg_str(args, "new_string")?;
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if old_input.is_empty() {
        return Err(anyhow!("old_string 不能为空"));
    }
    let path = ctx.resolve_path(path_str)?;
    let content = fs::read_to_string(&path).with_context(|| format!("读取 {}", path.display()))?;
    // CRLF files: adapt LF-only fragments from the model so exact matching
    // succeeds, and write back the same line endings instead of mixing them.
    let crlf = content.contains("\r\n");
    let normalize = |s: &str| -> String {
        if crlf && s.contains('\n') && !s.contains("\r\n") {
            s.replace('\n', "\r\n")
        } else {
            s.to_string()
        }
    };
    let old = normalize(old_input);
    let new = normalize(new_input);
    // For the common single-replacement case, stop scanning after the second
    // occurrence instead of counting every match in the whole file.
    let mut occurrences = content.match_indices(old.as_str());
    let first_offset = occurrences.next().map(|(i, _)| i);
    let count = match first_offset {
        None => 0,
        Some(_) if replace_all => content.matches(old.as_str()).count(),
        Some(_) if occurrences.next().is_some() => 2,
        Some(_) => 1,
    };
    if count == 0 {
        return Err(anyhow!("{}", mismatch_hint(&content, &old)));
    }
    if count > 1 && !replace_all {
        return Err(anyhow!(
            "old_string 出现多次，不唯一；请扩大上下文或设置 replace_all=true"
        ));
    }
    let first_offset = first_offset.unwrap_or(0);
    let start_line = 1 + content[..first_offset].matches('\n').count();
    let updated = if replace_all {
        content.replace(old.as_str(), new.as_str())
    } else {
        content.replacen(old.as_str(), new.as_str(), 1)
    };
    fs::write(&path, &updated)?;
    let end_line = start_line + new.matches('\n').count();
    let from = start_line.saturating_sub(2).max(1);
    let to = end_line + 2;
    let snippet = numbered_lines(&updated, from, to, 12);
    if snippet.is_empty() {
        Ok(format!("已替换 {count} 处（{path_str}）"))
    } else {
        Ok(format!(
            "已替换 {count} 处（{}）；第 {start_line} 行附近现为：\n{snippet}",
            path_str
        ))
    }
}

/// Actionable error for a failed exact match: points at where the first line
/// of `old_string` does appear so the model can re-read the right lines
/// instead of guessing or blindly retrying.
fn mismatch_hint(content: &str, old: &str) -> String {
    let total_lines = content.lines().count();
    let crlf_note = if content.contains("\r\n") {
        "（注意：该文件为 CRLF 换行，请按 read_file 显示的内容提供片段）"
    } else {
        ""
    };
    let first_line = old.lines().next().unwrap_or("").trim();
    if !first_line.is_empty() {
        if let Some((idx, _)) = content
            .lines()
            .enumerate()
            .find(|(_, line)| line.trim() == first_line)
        {
            let end = (idx + old.lines().count().max(1)).min(total_lines.max(idx + 1));
            let snippet: String = first_line.chars().take(80).collect();
            return format!(
                "未找到 old_string：首行「{snippet}」出现在第 {} 行，但整段不匹配（常见原因：缩进/空白差异或中间行已变化）；请用 read_file 查看第 {}–{end} 行后重试{crlf_note}",
                idx + 1,
                idx + 1
            );
        }
    }
    format!("未找到 old_string（文件共 {total_lines} 行）；请先用 read_file 确认当前内容与缩进{crlf_note}")
}

pub struct SearchTool;

#[async_trait]
impl Tool for SearchTool {
    fn name(&self) -> &str {
        "search"
    }
    fn description(&self) -> &str {
        "搜索代码：mode=content（默认）按正则搜内容，输出 文件:行号:内容（context 可附前后行）；mode=files 按 glob 列文件。"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "content 模式为正则（必填）；files 模式为 glob（可选，如 '**/*.rs'）"},
                "mode": {"type": "string", "enum": ["content", "files"], "description": "默认 content；files 列文件"},
                "path": {"type": "string", "description": "搜索根目录或单文件（默认工作目录）"},
                "glob": {"type": "string", "description": "content 模式按文件名或相对路径过滤，如 '*.rs'、'src/**/*.rs'"},
                "max_results": {"type": "integer", "description": "最多结果数（content 默认 100，files 默认 200）"},
                "context": {"type": "integer", "description": "content 模式每个命中前后各附带的上下文行数（默认 0，最大 3）", "minimum": 0},
                "literal": {"type": "boolean", "description": "content 模式按字面量搜索（不解析正则），用于含 []、-> 等字符"}
            }
        })
    }
    fn permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let (args, ctx) = (args.clone(), ctx.clone());
        blocking(move || search(&args, &ctx)).await
    }
}

fn search(args: &Value, ctx: &ToolContext) -> Result<String> {
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("content");
    match mode {
        "content" => grep(args, ctx),
        "files" => list_files(args, ctx),
        other => Err(anyhow!("未知 mode '{other}'，应为 content 或 files")),
    }
}

fn list_files(args: &Value, ctx: &ToolContext) -> Result<String> {
    let dir_str = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
    if has_parent_traversal(dir_str) {
        return Err(anyhow!("不允许使用 '..' 路径成分"));
    }
    let root = ctx.resolve_path(dir_str)?;
    let base = ctx
        .workdir
        .canonicalize()
        .unwrap_or_else(|_| ctx.workdir.clone());
    let pattern = args.get("pattern").and_then(|v| v.as_str());
    let matcher = pattern.map(glob_to_regex).transpose()?;
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .unwrap_or(200)
        .clamp(1, 2000) as usize;
    let mut results = Vec::new();
    for entry in WalkDir::new(&root)
        .into_iter()
        .filter_entry(walk_filter(&root))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(&base).unwrap_or(entry.path());
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if let Some(re) = &matcher {
            if !re.is_match(&rel_str) {
                continue;
            }
        }
        results.push(rel_str);
        if results.len() >= max_results {
            break;
        }
    }
    results.sort();
    let total = results.len();
    let mut out = results.join("\n");
    if total >= max_results {
        out.push_str(&format!(
            "\n... [达到上限 {max_results} 条，可缩小 path/pattern 或加大 max_results]"
        ));
    }
    Ok(if out.is_empty() {
        "(无匹配文件)".into()
    } else {
        out
    })
}

/// Caps one matched/context line at 300 chars, marking the cut with `…`.
fn snippet_line(line: &str) -> String {
    if line.chars().count() > 300 {
        let mut s: String = line.chars().take(300).collect();
        s.push('…');
        s
    } else {
        line.to_string()
    }
}

fn grep(args: &Value, ctx: &ToolContext) -> Result<String> {
    let pattern = arg_str(args, "pattern")?;
    let literal = args
        .get("literal")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let re = cached_regex(
        if literal {
            RegexKind::Literal
        } else {
            RegexKind::Pattern
        },
        pattern,
    )?;
    let target = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
    if has_parent_traversal(target) {
        return Err(anyhow!("不允许使用 '..' 路径成分"));
    }
    let root = ctx.resolve_path(target)?;
    let base = ctx
        .workdir
        .canonicalize()
        .unwrap_or_else(|_| ctx.workdir.clone());
    let file_glob = args
        .get("glob")
        .and_then(|v| v.as_str())
        .map(glob_to_regex)
        .transpose()?;
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .unwrap_or(100)
        .clamp(1, 1000) as usize;
    let context = args
        .get("context")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(3) as usize;
    // Deduplicate by (file, line): adjacent matches share context lines, and a
    // line that is both context and a match is emitted once, with the match
    // marker winning over the context marker.
    let mut hits: BTreeMap<(Rc<str>, usize), (bool, String)> = BTreeMap::new();
    let mut matched_lines = 0usize;
    let mut truncated = false;
    'outer: for entry in WalkDir::new(&root)
        .into_iter()
        .filter_entry(walk_filter(&root))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(g) = &file_glob {
            // A glob may target the file name, the path relative to the workdir
            // or the path relative to the search root. Accept any of the three
            // so `src/**/*.rs` works as well as plain `*.rs`.
            let fname = entry.file_name().to_string_lossy();
            let rel = entry
                .path()
                .strip_prefix(&base)
                .unwrap_or(entry.path())
                .display()
                .to_string();
            let in_root = entry
                .path()
                .strip_prefix(&root)
                .unwrap_or(entry.path())
                .display()
                .to_string();
            if !g.is_match(&fname) && !g.is_match(&rel) && !g.is_match(&in_root) {
                continue;
            }
        }
        let too_big = entry
            .metadata()
            .map(|m| m.len() > MAX_GREP_FILE_BYTES)
            .unwrap_or(true);
        if too_big {
            continue;
        }
        let bytes = match fs::read(entry.path()) {
            Ok(b) => b,
            Err(_) => continue,
        };
        if bytes.iter().take(8192).any(|b| *b == 0) {
            continue; // binary file
        }
        let text = decode_text(&bytes);
        // Single pass over lines: collect the path once and emit match + context
        // lines directly (BTreeMap deduplicates overlaps). Files with no match
        // never materialize a line vector.
        // Cheap whole-buffer prefilter avoids splitting/allocating a line vec
        // for the vast majority of files that have no match.
        if !re.is_match(&text) {
            continue;
        }
        let lines: Vec<&str> = text.lines().collect();
        let mut rel: Option<Rc<str>> = None;
        for (i, line) in lines.iter().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            matched_lines += 1;
            // Only matched files allocate the relative path and Rc key.
            let rel = rel.get_or_insert_with(|| {
                Rc::from(
                    entry
                        .path()
                        .strip_prefix(&base)
                        .unwrap_or(entry.path())
                        .display()
                        .to_string(),
                )
            });
            let from = i.saturating_sub(context);
            let to = (i + context).min(lines.len().saturating_sub(1));
            for (j, ctx_line) in lines.iter().enumerate().take(to + 1).skip(from) {
                let key = (Rc::clone(rel), j + 1);
                if j == i {
                    hits.entry(key)
                        .and_modify(|e| e.0 = true)
                        .or_insert_with(|| (true, snippet_line(ctx_line)));
                } else {
                    hits.entry(key)
                        .or_insert_with(|| (false, snippet_line(ctx_line)));
                }
            }
            if matched_lines >= max_results {
                truncated = true;
                break;
            }
        }
        if truncated {
            break 'outer;
        }
    }
    if hits.is_empty() {
        return Ok("(无匹配)".into());
    }
    let total_lines = hits.len();
    let mut out = hits
        .into_iter()
        .map(|((rel, n), (is_match, line))| {
            format!("{rel}:{}{}{line}", n, if is_match { ':' } else { '-' })
        })
        .collect::<Vec<_>>()
        .join("\n");
    if truncated {
        out.push_str(&format!(
            "\n... [已显示 {matched_lines} 条命中（含上下文共 {total_lines} 行），可能还有更多；可缩小 path/glob 或加大 max_results]"
        ));
    }
    Ok(out)
}

/// Borrows valid UTF-8 without copying; only malformed files pay for a lossy copy.
fn decode_text(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(String::from_utf8_lossy(bytes).into_owned()),
    }
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("缺少必需的字符串参数 '{key}'"))
}

/// Directory names from the search root's `.gitignore` that are simple enough
/// to honour without a full gitignore engine: plain names or plain paths, no
/// globs, negations or escapes. Combined with `SKIP_DIRS` in walk filters.
fn ignored_dir_names(root: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let gi = if root.is_dir() {
        root.join(".gitignore")
    } else {
        root.parent().unwrap_or(root).join(".gitignore")
    };
    let Ok(text) = fs::read_to_string(gi) else {
        return set;
    };
    for line in text.lines() {
        let rule = line.trim().trim_end_matches('/');
        if rule.is_empty()
            || rule.starts_with('#')
            || rule.starts_with('!')
            || rule.contains(['*', '?', '[', ']'])
        {
            continue;
        }
        if let Some(name) = rule.rsplit('/').next().filter(|s| !s.is_empty()) {
            set.insert(name.to_string());
        }
    }
    set
}

/// Builds the directory predicate for a walk rooted at `root`.
fn walk_filter(root: &Path) -> impl Fn(&walkdir::DirEntry) -> bool + '_ {
    let ignored = ignored_dir_names(root);
    move |e: &walkdir::DirEntry| {
        if e.depth() == 0 || !e.file_type().is_dir() {
            return true;
        }
        let name = e.file_name().to_string_lossy();
        !SKIP_DIRS.contains(&name.as_ref()) && !ignored.contains(name.as_ref())
    }
}

fn glob_to_regex(pattern: &str) -> Result<regex::Regex> {
    let mut out = String::with_capacity(pattern.len() + 4);
    out.push('^');
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    out.push_str(".*");
                    i += 2;
                    if i < chars.len() && chars[i] == '/' {
                        i += 1;
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            c => {
                push_regex_escaped(&mut out, c);
                i += 1;
            }
        }
    }
    out.push('$');
    cached_regex(RegexKind::Glob, &out)
}

/// Escapes one character for a regex without allocating a temporary String per
/// character (the old `regex::escape(&c.to_string())` did one allocation each).
fn push_regex_escaped(out: &mut String, c: char) {
    if matches!(
        c,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '#'
            | '&'
            | '-'
            | '~'
    ) {
        out.push('\\');
    }
    out.push(c);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApprovalMode, Config};
    use crate::tools::approval::AutoApprover;
    use crate::tools::ToolContext;
    use std::sync::Arc;

    fn ctx(root: &std::path::Path) -> ToolContext {
        let cfg = Arc::new(Config {
            workdir: root.to_path_buf(),
            approval: ApprovalMode::Auto,
            ..Default::default()
        });
        ToolContext::new(cfg, Arc::new(AutoApprover))
    }

    #[tokio::test]
    async fn write_read_edit_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let args = json!({"path": "src/a.txt", "content": "hello\nworld\n"});
        WriteFileTool.execute(&args, &ctx).await.unwrap();
        let out = ReadFileTool
            .execute(&json!({"path":"src/a.txt"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("hello"));
        EditFileTool
            .execute(
                &json!({"path":"src/a.txt","old_string":"world","new_string":"rust"}),
                &ctx,
            )
            .await
            .unwrap();
        let out = ReadFileTool
            .execute(&json!({"path":"src/a.txt"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("rust"));
    }

    #[test]
    fn glob_matching() {
        assert!(glob_to_regex("**/*.rs")
            .unwrap()
            .is_match("src/tools/fs.rs"));
        assert!(glob_to_regex("*.rs").unwrap().is_match("main.rs"));
        assert!(!glob_to_regex("*.rs").unwrap().is_match("src/main.rs"));
    }

    #[tokio::test]
    async fn read_file_pages_and_reports_total() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let content: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        WriteFileTool
            .execute(&json!({"path": "big.txt", "content": content}), &ctx)
            .await
            .unwrap();
        let out = ReadFileTool
            .execute(&json!({"path": "big.txt", "offset": 10, "limit": 5}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("   10\tline 10"));
        assert!(out.contains("   14\tline 14"));
        assert!(!out.contains("line 15"));
        assert!(out.contains("共 50 行，已显示第 10–14 行"));
    }

    #[tokio::test]
    async fn read_file_stops_before_output_cap_and_keeps_footer() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            max_tool_output_bytes: 1200,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        let content: String = (1..=120)
            .map(|i| format!("line {i:03} {}\n", "x".repeat(60)))
            .collect();
        std::fs::write(dir.path().join("wide.txt"), content).unwrap();
        let out = ReadFileTool
            .execute(&json!({"path": "wide.txt", "limit": 120}), &ctx)
            .await
            .unwrap();
        assert!(out.len() <= 1200, "len={}", out.len());
        assert!(out.contains("继续请用 offset="), "footer lost");
        assert!(out.contains("共 120 行"));
        // Parse the next offset from the footer and resume from there.
        let next: usize = out
            .rsplit("offset=")
            .next()
            .unwrap()
            .trim_end_matches(']')
            .parse()
            .unwrap();
        assert!(next > 1);
        let second = ReadFileTool
            .execute(
                &json!({"path": "wide.txt", "offset": next, "limit": 120}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(second.contains(&format!("{:>5}\tline {next:03}", next)));
    }

    #[tokio::test]
    async fn edit_mismatch_points_to_matching_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        std::fs::write(dir.path().join("a.rs"), "fn main() {\n    let x = 1;\n}\n").unwrap();
        let err = EditFileTool
            .execute(
                &json!({"path":"a.rs","old_string":"fn main() {\n        let x = 1;\n}","new_string":"x"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("第 1 行"), "{err}");
        assert!(err.contains("read_file"), "{err}");
        let err = EditFileTool
            .execute(
                &json!({"path":"a.rs","old_string":"nope","new_string":"x"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("共 3 行"), "{err}");
    }

    #[tokio::test]
    async fn search_lists_files_and_greps_content() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() { needle(); }\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "nothing here\n").unwrap();

        let files = SearchTool
            .execute(&json!({"mode": "files", "pattern": "**/*.rs"}), &ctx)
            .await
            .unwrap();
        assert_eq!(files, "src/main.rs");

        let content = SearchTool
            .execute(&json!({"pattern": "needle"}), &ctx)
            .await
            .unwrap();
        assert!(content.contains("src/main.rs:1:"), "{content}");
        assert!(!content.contains("notes.txt"));

        let globbed = SearchTool
            .execute(&json!({"pattern": "nothing", "glob": "*.txt"}), &ctx)
            .await
            .unwrap();
        assert!(globbed.contains("notes.txt:1:"), "{globbed}");

        let bad = SearchTool
            .execute(&json!({"mode": "bogus"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(bad.contains("content 或 files"), "{bad}");
    }

    #[tokio::test]
    async fn search_context_includes_surrounding_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        std::fs::write(
            dir.path().join("a.txt"),
            "alpha\nbeta needle\ngamma\ndelta\nepsilon\n",
        )
        .unwrap();
        let out = SearchTool
            .execute(&json!({"pattern": "needle", "context": 1}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("a.txt:1-alpha"), "{out}");
        assert!(out.contains("a.txt:2:beta needle"), "{out}");
        assert!(out.contains("a.txt:3-gamma"), "{out}");
        assert!(!out.contains("delta"), "{out}");
        // Without context the output stays match-only (format unchanged).
        let plain = SearchTool
            .execute(&json!({"pattern": "needle"}), &ctx)
            .await
            .unwrap();
        assert_eq!(plain, "a.txt:2:beta needle");
    }

    #[tokio::test]
    async fn write_and_edit_receipts_show_resulting_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let written = WriteFileTool
            .execute(
                &json!({"path": "a.txt", "content": "one\ntwo\nthree\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(written.contains("3 行"), "{written}");
        assert!(written.contains("    1\tone"), "{written}");
        assert!(written.contains("    2\ttwo"), "{written}");

        let edited = EditFileTool
            .execute(
                &json!({"path": "a.txt", "old_string": "two", "new_string": "TWO\nTWO2"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(edited.contains("已替换 1 处"), "{edited}");
        assert!(edited.contains("第 2 行附近现为"), "{edited}");
        assert!(edited.contains("    2\tTWO"), "{edited}");
        assert!(edited.contains("    3\tTWO2"), "{edited}");
        assert!(
            edited.contains("    1\tone"),
            "context lines should be kept: {edited}"
        );
    }

    #[tokio::test]
    async fn write_receipt_distinguishes_create_from_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let created = WriteFileTool
            .execute(
                &json!({"path": "a.txt", "content": "one\ntwo\nthree\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(created.contains("已创建"), "{created}");
        assert!(!created.contains("已覆盖"), "{created}");

        let overwritten = WriteFileTool
            .execute(&json!({"path": "a.txt", "content": "x\ny\n"}), &ctx)
            .await
            .unwrap();
        assert!(overwritten.contains("已覆盖"), "{overwritten}");
        assert!(overwritten.contains("原 3 行 → 新 2 行"), "{overwritten}");
    }

    #[tokio::test]
    async fn read_file_out_of_range_offset_is_actionable_error() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let err = ReadFileTool
            .execute(&json!({"path": "a.txt", "offset": 10}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("超出文件范围"), "{err}");
        assert!(err.contains("1–3"), "{err}");
    }

    #[tokio::test]
    async fn search_max_results_counts_matches_not_context_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let content: String = (1..=10)
            .map(|i| {
                if matches!(i, 2 | 5 | 8) {
                    format!("needle{i}\n")
                } else {
                    format!("line{i}\n")
                }
            })
            .collect();
        std::fs::write(dir.path().join("a.txt"), content).unwrap();
        let out = SearchTool
            .execute(
                &json!({"pattern": "needle", "context": 1, "max_results": 2}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("a.txt:2:needle2"), "{out}");
        assert!(out.contains("a.txt:5:needle5"), "{out}");
        assert!(!out.contains("needle8"), "{out}");
        assert!(out.contains("2 条命中"), "{out}");
    }

    #[tokio::test]
    async fn read_file_rejects_dir_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let err = ReadFileTool
            .execute(&json!({"path": "."}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("目录"));
        std::fs::write(dir.path().join("bin.dat"), b"\x00\x01\x02abc").unwrap();
        let err = ReadFileTool
            .execute(&json!({"path": "bin.dat"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("二进制"));
    }

    #[tokio::test]
    async fn search_glob_matches_relative_paths_and_honors_ignore_rules() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        for sub in ["src/nested", "target", "generated"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        std::fs::write(dir.path().join("src/nested/a.rs"), "needle\n").unwrap();
        std::fs::write(dir.path().join("src/nested/b.txt"), "needle\n").unwrap();
        std::fs::write(dir.path().join("target/skip.rs"), "needle\n").unwrap();
        std::fs::write(dir.path().join("generated/skip.rs"), "needle\n").unwrap();
        std::fs::write(
            dir.path().join(".gitignore"),
            "generated/\n# comment\n*.log\n",
        )
        .unwrap();

        let out = SearchTool
            .execute(&json!({"pattern": "needle", "glob": "src/**/*.rs"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("src/nested/a.rs:1:"), "{out}");
        assert!(!out.contains("b.txt"), "{out}");

        let all = SearchTool
            .execute(&json!({"pattern": "needle"}), &ctx)
            .await
            .unwrap();
        assert!(all.contains("src/nested/a.rs"), "{all}");
        // target is a built-in skip dir, generated/ comes from .gitignore.
        assert!(!all.contains("target/skip.rs"), "{all}");
        assert!(!all.contains("generated/skip.rs"), "{all}");
    }

    #[tokio::test]
    async fn search_context_dedupes_lines_and_literal_matches_special_chars() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        std::fs::write(
            dir.path().join("a.txt"),
            "foo[0]\nneedle\nbetween\nneedle\nend\n",
        )
        .unwrap();
        let out = SearchTool
            .execute(&json!({"pattern": "needle", "context": 1}), &ctx)
            .await
            .unwrap();
        // Line 3 is context for two adjacent matches but must appear once.
        assert_eq!(out.matches("a.txt:3-between").count(), 1, "{out}");
        assert!(out.contains("a.txt:1-foo[0]"), "{out}");
        assert!(out.contains("a.txt:2:needle"), "{out}");
        assert!(out.contains("a.txt:4:needle"), "{out}");

        // As a regex `foo[0]` means "foo0" and finds nothing; literal finds it.
        let as_regex = SearchTool
            .execute(&json!({"pattern": "foo[0]"}), &ctx)
            .await
            .unwrap();
        assert_eq!(as_regex, "(无匹配)");
        let literal = SearchTool
            .execute(&json!({"pattern": "foo[0]", "literal": true}), &ctx)
            .await
            .unwrap();
        assert_eq!(literal, "a.txt:1:foo[0]");
    }

    #[tokio::test]
    async fn edit_file_normalizes_lf_fragments_in_crlf_files() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        std::fs::write(dir.path().join("a.txt"), b"one\r\ntwo\r\nthree\r\n").unwrap();
        let out = EditFileTool
            .execute(
                &json!({"path": "a.txt", "old_string": "two\nthree", "new_string": "TWO\nTHREE"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("已替换 1 处"), "{out}");
        let text = std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
        assert_eq!(text, "one\r\nTWO\r\nTHREE\r\n");
        let err = EditFileTool
            .execute(
                &json!({"path": "a.txt", "old_string": "nope", "new_string": "x"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("CRLF"), "{err}");
    }

    #[tokio::test]
    async fn read_file_suggests_byte_slice_for_very_long_lines() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config {
            workdir: dir.path().to_path_buf(),
            approval: ApprovalMode::Auto,
            max_tool_output_bytes: 1200,
            ..Default::default()
        });
        let ctx = ToolContext::new(cfg, Arc::new(AutoApprover));
        std::fs::write(dir.path().join("wide.txt"), "x".repeat(5000)).unwrap();
        let out = ReadFileTool
            .execute(&json!({"path": "wide.txt"}), &ctx)
            .await
            .unwrap();
        assert!(out.len() <= 1200, "len={}", out.len());
        assert!(out.contains("cut -c"), "{out}");
        assert!(!out.contains("继续请用 offset="), "{out}");
    }
}
