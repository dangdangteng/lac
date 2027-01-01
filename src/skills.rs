//! Skills: reusable instruction packs with progressive disclosure.
//!
//! Token budget is the core constraint:
//! - Level 1: only a one-line index (name + short description + trigger hint) is
//!   injected into the system prompt, capped by skill count and character budget.
//! - Level 2: the full body is loaded on demand through the `skill` tool, exactly
//!   once per conversation; repeated loads return a tiny acknowledgement.
//! - Level 3: folder-based skills may bundle extra files in their resource
//!   directory, which the model can read with `read_file` only when needed.
//!
//! Skill sources (later sources override earlier ones with the same name):
//! built-in (compiled into the binary) < global config dir < `skill_dirs`
//! < ancestor `.lac/skills` dirs from filesystem root down to the workdir.
//!
//! Budget fallback: when the detailed L1 index overflows its budget, the
//! remaining skills are appended as a names-only tail (extra character budget),
//! and any names that still do not fit are reachable through the `skill`
//! tool's `{"action":"list"}` mode (with optional `query` filtering). That
//! keeps every skill discoverable by the model without blowing up the prompt.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::config::Config;
use crate::error::Permission;
use crate::tools::{Tool, ToolContext};

pub const SKILL_TOOL: &str = "skill";
/// Marker at the start of every loaded skill tool result. Context folding keeps
/// these results intact so loaded instructions are not silently dropped.
pub const MARKER: &str = "[skill:";

const MAX_INDEX_SKILLS: usize = 32;
const MAX_INDEX_CHARS: usize = 1800;
/// Extra budget for the names-only tail appended when the detailed index overflows.
const MAX_NAME_TAIL_CHARS: usize = 300;
const MAX_DESC_CHARS: usize = 60;
const MAX_WHEN_CHARS: usize = 36;
/// Upper bound for one `skill {"action":"list"}` response (entries + short descriptions).
const MAX_LIST_ITEMS: usize = 50;
const MAX_LIST_DESC_CHARS: usize = 30;
const MAX_LOADED_BODY_CHARS: usize = 8_000;
/// Small catalogs list every name inline on a failed load instead of pointing at `list`.
const INLINE_NAME_HINT_LIMIT: usize = 12;

struct Builtin {
    name: &'static str,
    description: &'static str,
    when: &'static str,
    body: &'static str,
}

const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "commit",
        description: "检查改动并生成规范的提交信息，必要时执行提交",
        when: "提交/commit/写提交信息",
        body: include_str!("../skills/commit.md"),
    },
    Builtin {
        name: "review",
        description: "审查代码变更，按优先级列出真实缺陷与修复建议",
        when: "审查/review/看看有没有问题",
        body: include_str!("../skills/review.md"),
    },
    Builtin {
        name: "debug",
        description: "复现、定位、最小修复并验证缺陷",
        when: "报错/失败/调试/修复 bug",
        body: include_str!("../skills/debug.md"),
    },
    Builtin {
        name: "test",
        description: "按项目风格补充测试并运行验证",
        when: "写测试/补测试/测试覆盖",
        body: include_str!("../skills/test.md"),
    },
    Builtin {
        name: "plan",
        description: "多文件或复杂任务的拆解与执行计划",
        when: "规划/拆解/多步骤任务",
        body: include_str!("../skills/plan.md"),
    },
    Builtin {
        name: "docs",
        description: "编写或更新 README 与使用文档",
        when: "写文档/更新文档/README",
        body: include_str!("../skills/docs.md"),
    },
];

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub when: Option<String>,
    pub body: String,
    /// Resource directory for folder-based skills (`<name>/SKILL.md`).
    pub dir: Option<PathBuf>,
    pub source: &'static str,
    pub path: Option<PathBuf>,
}

impl Skill {
    pub fn body_chars(&self) -> usize {
        self.body.chars().count()
    }

    pub fn where_label(&self) -> String {
        match &self.path {
            Some(p) => format!("{} · {}", self.source, p.display()),
            None => self.source.to_string(),
        }
    }
}

pub struct Skills {
    items: Vec<Skill>,
    warnings: Vec<String>,
    loaded: Mutex<HashSet<String>>,
    enabled: AtomicBool,
    /// Cached L1 index; the system prompt asks for it on every turn while the
    /// catalog itself only changes via `/skills reload` (which swaps the whole
    /// `Skills` value).
    index_cache: Mutex<Option<String>>,
}

impl Skills {
    /// Discovers built-in, global, configured and project skills.
    pub fn discover(config: &Config) -> Self {
        let mut map: BTreeMap<String, Skill> = BTreeMap::new();
        let mut warnings = Vec::new();
        for b in BUILTINS {
            map.insert(
                b.name.to_string(),
                Skill {
                    name: b.name.to_string(),
                    description: b.description.to_string(),
                    when: Some(b.when.to_string()),
                    body: b.body.trim().to_string(),
                    dir: None,
                    source: "内置",
                    path: None,
                },
            );
        }

        if let Some(global) = crate::config::global_config_dir() {
            load_dir(&global.join("skills"), "全局", &mut map, &mut warnings);
        }
        for raw in &config.skill_dirs {
            let dir = expand_tilde(raw);
            load_dir(&dir, "自定义", &mut map, &mut warnings);
        }
        let mut project_dirs: Vec<PathBuf> = config
            .workdir
            .ancestors()
            .map(|p| p.join(".lac").join("skills"))
            .collect();
        project_dirs.reverse(); // root first so the nearest workdir wins
        for dir in project_dirs {
            load_dir(&dir, "项目", &mut map, &mut warnings);
        }

        bump_skills_generation();
        Self {
            items: map.into_values().collect(),
            warnings,
            loaded: Mutex::new(HashSet::new()),
            enabled: AtomicBool::new(config.skills_enabled),
            index_cache: Mutex::new(None),
        }
    }
}

/// Monotonic generation bumped whenever any skill set or enable flag changes.
/// `Agent` uses it to invalidate the cached system-prompt token estimate.
static SKILLS_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn skills_generation() -> u64 {
    SKILLS_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

fn bump_skills_generation() {
    SKILLS_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

impl Skills {
    /// Builds a skill set from explicit items (used by tests and read-only subagents).
    pub fn from_items(items: Vec<Skill>, enabled: bool) -> Self {
        let mut items = items;
        items.sort_by(|a, b| a.name.cmp(&b.name));
        bump_skills_generation();
        Self {
            items,
            warnings: Vec::new(),
            loaded: Mutex::new(HashSet::new()),
            enabled: AtomicBool::new(enabled),
            index_cache: Mutex::new(None),
        }
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn list(&self) -> &[Skill] {
        &self.items
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        if self.enabled.swap(on, Ordering::Relaxed) != on {
            *self.index_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
            bump_skills_generation();
        }
    }

    pub fn is_loaded(&self, name: &str) -> bool {
        self.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&name.to_ascii_lowercase())
    }

    pub fn reset_loaded(&self) {
        self.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        let key = normalize_name(name);
        self.items.iter().find(|s| s.name == key)
    }

    /// Compact index injected into the system prompt (or `None` when disabled/empty).
    ///
    /// Layout: header + up to `MAX_INDEX_SKILLS` detailed lines within
    /// `MAX_INDEX_CHARS`, then a names-only tail within `MAX_NAME_TAIL_CHARS`
    /// for the skills that did not fit, and finally—only if even the names
    /// overflow—a pointer to `skill({"action":"list"})`.
    pub fn index_prompt(&self) -> Option<String> {
        if !self.is_enabled() || self.items.is_empty() {
            return None;
        }
        {
            let cache = self.index_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.as_ref() {
                return Some(cached.clone());
            }
        }
        let rendered = self.render_index();
        *self.index_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(rendered.clone());
        Some(rendered)
    }

    fn render_index(&self) -> String {
        let mut lines = vec![
            "可用技能（匹配任务时先用 skill 工具按名称加载正文并遵循，不要臆测内容）：".to_string(),
        ];
        let mut used = lines[0].chars().count();
        let mut listed = 0usize;
        for skill in self.items.iter().take(MAX_INDEX_SKILLS) {
            let desc = truncate_chars(skill.description.trim(), MAX_DESC_CHARS);
            let when = skill
                .when
                .as_deref()
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(|w| truncate_chars(w, MAX_WHEN_CHARS));
            let line = match when {
                Some(w) => format!("- {} — {}（触发：{}）", skill.name, desc, w),
                None => format!("- {} — {}", skill.name, desc),
            };
            let cost = line.chars().count() + 1;
            if used + cost > MAX_INDEX_CHARS && listed > 0 {
                break;
            }
            used += cost;
            lines.push(line);
            listed += 1;
        }
        let rest = &self.items[listed..];
        if rest.is_empty() {
            return lines.join("\n");
        }
        let hidden = match self.names_tail(rest) {
            Some((line, hidden)) => {
                lines.push(line);
                hidden
            }
            None => rest.len(),
        };
        if hidden > 0 {
            lines.push(format!(
                "- …另有 {hidden} 个技能未列出，用 skill({{\"action\":\"list\"}}) 查看全部技能名"
            ));
        }
        lines.join("\n")
    }

    /// Names-only tail for skills that did not fit in the detailed index.
    /// Returns `(line, hidden)` where `hidden` is how many names still did not fit
    /// within `MAX_NAME_TAIL_CHARS`; `None` when not even one name fits.
    fn names_tail(&self, rest: &[Skill]) -> Option<(String, usize)> {
        let prefix = format!(
            "- 其余 {} 个技能（仅列名称，同样可用 skill 加载）：",
            rest.len()
        );
        let mut used = prefix.chars().count();
        let mut names: Vec<&str> = Vec::new();
        for skill in rest {
            let cost = skill.name.chars().count() + 2; // ", " separator
            if used + cost > MAX_NAME_TAIL_CHARS {
                break;
            }
            used += cost;
            names.push(&skill.name);
        }
        if names.is_empty() {
            return None;
        }
        Some((
            format!("{prefix}{}", names.join(", ")),
            rest.len() - names.len(),
        ))
    }

    pub fn index_chars(&self) -> usize {
        self.index_prompt().map(|s| s.chars().count()).unwrap_or(0)
    }

    /// Loads a skill body. The second call for the same skill returns a tiny
    /// acknowledgement instead of repeating the body.
    pub fn load(&self, raw: &str) -> Result<String> {
        if !self.is_enabled() {
            bail!("技能功能已禁用，可在会话中执行 /skills on 重新启用");
        }
        let key = normalize_name(raw);
        let Some(skill) = self.get(&key) else {
            if self.items.is_empty() {
                bail!("未知技能 '{raw}'：当前没有发现任何技能");
            }
            if self.items.len() <= INLINE_NAME_HINT_LIMIT {
                let names: Vec<&str> = self.items.iter().map(|s| s.name.as_str()).collect();
                bail!("未知技能 '{raw}'。可用技能：{}", names.join(", "));
            }
            bail!(
                "未知技能 '{raw}'。当前共有 {} 个技能，用 skill({{\"action\":\"list\"}}) 查看全部技能名（可按 query 过滤）",
                self.items.len()
            );
        };

        {
            let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
            if !loaded.insert(skill.name.clone()) {
                return Ok(format!(
                    "{MARKER}{}] 该技能已加载，直接沿用前文正文即可，无需重复加载。",
                    skill.name
                ));
            }
        }

        let total = skill.body.chars().count();
        let body = if total > MAX_LOADED_BODY_CHARS {
            format!(
                "{}\n… [技能正文过长，已截断（共 {total} 字符）]",
                skill
                    .body
                    .chars()
                    .take(MAX_LOADED_BODY_CHARS)
                    .collect::<String>()
            )
        } else {
            skill.body.clone()
        };
        let mut out = format!(
            "{MARKER}{}]\n（以下为该技能的完整指令，请立即按此执行当前任务；与用户当前要求冲突时以用户为准）\n{body}",
            skill.name
        );
        if let Some(dir) = &skill.dir {
            out.push_str(&format!(
                "\n\n---\n技能资源目录：{}（需要时用 read_file 读取其中文件）",
                dir.display()
            ));
        }
        Ok(out)
    }

    /// Compact skill directory for the `skill` tool's `list` action: the
    /// discovery fallback when the system-prompt index cannot fit every skill.
    /// `query` is split on whitespace and every term must match the name,
    /// description or trigger hint (case-insensitive).
    pub fn list_text(&self, query: Option<&str>) -> Result<String> {
        if !self.is_enabled() {
            bail!("技能功能已禁用，可在会话中执行 /skills on 重新启用");
        }
        if self.items.is_empty() {
            return Ok("当前没有发现任何技能。".to_string());
        }
        let terms: Vec<String> = query
            .unwrap_or("")
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .collect();
        let matched: Vec<&Skill> = self
            .items
            .iter()
            .filter(|s| terms.iter().all(|t| skill_matches(s, t)))
            .collect();
        let trimmed_query = query.map(str::trim).filter(|q| !q.is_empty());
        if matched.is_empty() {
            bail!(
                "没有匹配「{}」的技能（共 {} 个）；省略 query 可列出全部技能名。",
                trimmed_query.unwrap_or(""),
                self.items.len()
            );
        }
        let header = match trimmed_query {
            Some(q) if matched.len() != self.items.len() => format!(
                "技能名单（匹配「{q}」{} 个 / 共 {} 个；用 skill({{\"name\":\"<名称>\"}}) 加载正文）：",
                matched.len(),
                self.items.len()
            ),
            _ => format!(
                "技能名单（共 {} 个；用 skill({{\"name\":\"<名称>\"}}) 加载正文）：",
                matched.len()
            ),
        };
        let mut lines = vec![header];
        for skill in matched.iter().take(MAX_LIST_ITEMS) {
            let desc = truncate_chars(skill.description.trim(), MAX_LIST_DESC_CHARS);
            let when = skill
                .when
                .as_deref()
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(|w| truncate_chars(w, MAX_WHEN_CHARS));
            lines.push(match when {
                Some(w) => format!("- {} — {}（触发：{}）", skill.name, desc, w),
                None => format!("- {} — {}", skill.name, desc),
            });
        }
        if matched.len() > MAX_LIST_ITEMS {
            lines.push(format!(
                "- …另有 {} 个未列出，缩小 query 关键词可继续筛选",
                matched.len() - MAX_LIST_ITEMS
            ));
        }
        Ok(lines.join("\n"))
    }
}

fn skill_matches(skill: &Skill, term_lower: &str) -> bool {
    skill.name.contains(term_lower)
        || skill.description.to_lowercase().contains(term_lower)
        || skill
            .when
            .as_deref()
            .is_some_and(|w| w.to_lowercase().contains(term_lower))
}

fn normalize_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Skill names are lowercase ASCII identifiers so they are cheap to pass as tool args.
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn load_dir(
    dir: &Path,
    source: &'static str,
    map: &mut BTreeMap<String, Skill>,
    warnings: &mut Vec<String>,
) {
    if !dir.is_dir() {
        return;
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();

    for path in entries {
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let (md_path, default_name, resource_dir) = if path.is_dir() {
            let nested = path.join("SKILL.md");
            if !nested.is_file() {
                continue;
            }
            let Some(stem) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            (nested, stem.to_string(), Some(path.clone()))
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            let Some(stem) = path.file_stem().and_then(|n| n.to_str()) else {
                continue;
            };
            if stem.eq_ignore_ascii_case("readme") {
                continue;
            }
            (path.clone(), stem.to_string(), None)
        } else {
            continue;
        };

        let content = match std::fs::read_to_string(&md_path) {
            Ok(c) => c,
            Err(e) => {
                warnings.push(format!("技能文件无法读取 {}：{e}", md_path.display()));
                continue;
            }
        };
        let parsed = parse_skill_text(&content);
        let Some(name) = parsed.name.or_else(|| {
            let d = default_name.to_ascii_lowercase();
            is_valid_name(&d).then_some(d)
        }) else {
            warnings.push(format!(
                "已跳过技能 {}：名称非法（仅允许小写字母、数字、- 与 _）",
                md_path.display()
            ));
            continue;
        };
        if parsed.body.is_empty() {
            warnings.push(format!("已跳过技能 {}：正文为空", md_path.display()));
            continue;
        }
        map.insert(
            name.clone(),
            Skill {
                name,
                description: parsed
                    .description
                    .unwrap_or_else(|| "（未填写描述）".to_string()),
                when: parsed.when,
                body: parsed.body,
                dir: resource_dir,
                source,
                path: Some(md_path),
            },
        );
    }
}

struct ParsedSkill {
    name: Option<String>,
    description: Option<String>,
    when: Option<String>,
    body: String,
}

fn parse_skill_text(content: &str) -> ParsedSkill {
    let (meta, rest) = match split_frontmatter(content) {
        Some((meta, rest)) => (meta, rest),
        None => (HashMap::new(), content),
    };
    let body = rest.trim_matches(['\n', '\r']).trim_end().to_string();
    let description = meta
        .get("description")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| first_content_line(&body));
    let name = meta
        .get("name")
        .map(|s| normalize_name(s))
        .filter(|s| is_valid_name(s));
    let when = meta
        .get("when")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    ParsedSkill {
        name,
        description,
        when,
        body,
    }
}

/// Returns `(frontmatter key/value map, remaining body)` when `content` starts
/// with a `---` fenced header. A missing closing fence treats the whole text as body.
fn split_frontmatter(content: &str) -> Option<(HashMap<String, String>, &str)> {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let first_nl = text.find('\n')?;
    if text[..first_nl].trim() != "---" {
        return None;
    }
    let mut rest = &text[first_nl + 1..];
    let mut map = HashMap::new();
    loop {
        let nl = rest.find('\n')?;
        let line = &rest[..nl];
        rest = &rest[nl + 1..];
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            return Some((map, rest));
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value)
                .trim()
                .to_string();
            map.insert(key, value);
        }
    }
}

fn first_content_line(body: &str) -> Option<String> {
    let line = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && *l != "---")?;
    let text = line.trim_start_matches('#').trim();
    if text.is_empty() {
        None
    } else {
        Some(truncate_chars(text, MAX_DESC_CHARS))
    }
}

/// Tool that loads a skill body on demand.
pub struct SkillTool;

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        SKILL_TOOL
    }

    fn description(&self) -> &str {
        "加载技能正文并遵循执行，或列出可用技能：任务匹配技能索引时用 name 加载；索引未列全时用 action=\"list\"（可带 query 过滤）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["load", "list"],
                    "description": "默认 load；list 列出技能"
                },
                "name": {
                    "type": "string",
                    "description": "技能名（load 时必填；name=\"list\" 等同 action=list）"
                },
                "query": {
                    "type": "string",
                    "description": "list 时可选，按名称/描述/触发词过滤（空格分隔需同时命中）"
                }
            }
        })
    }

    fn permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let result = match action.as_str() {
            "list" => ctx.skills.list_text(query),
            "" | "load" => match name {
                Some(n) if !(n.eq_ignore_ascii_case("list") && ctx.skills.get(n).is_none()) => {
                    ctx.skills.load(n)
                }
                Some(_) => ctx.skills.list_text(query),
                None if action == "load" => {
                    bail!("缺少参数 name（技能名）；若想查看全部技能名，用 {{\"action\":\"list\"}}")
                }
                None => ctx.skills.list_text(query),
            },
            other => bail!("未知 action '{other}'：可用 load（默认）或 list"),
        };
        let action_label = if action.is_empty() {
            "load"
        } else {
            action.as_str()
        };
        match &result {
            Ok(out) => crate::log::info(
                "skill.tool",
                json!({
                    "action": action_label,
                    "name": name,
                    "query": query,
                    "output_bytes": out.len(),
                }),
            ),
            Err(err) => crate::log::error_anyhow(
                "skill.error",
                err,
                json!({ "action": action_label, "name": name, "query": query }),
            ),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, desc: &str, body: &str) -> Skill {
        Skill {
            name: name.into(),
            description: desc.into(),
            when: Some("测试".into()),
            body: body.into(),
            dir: None,
            source: "测试",
            path: None,
        }
    }

    #[test]
    fn parses_frontmatter_and_falls_back_to_heading() {
        let parsed = parse_skill_text(
            "---\nname: Deploy\ndescription: \"部署流程\"\nwhen: 发布/deploy\n---\n# 标题\n\n步骤一",
        );
        assert_eq!(parsed.name.as_deref(), Some("deploy"));
        assert_eq!(parsed.description.as_deref(), Some("部署流程"));
        assert_eq!(parsed.when.as_deref(), Some("发布/deploy"));
        assert!(parsed.body.starts_with("# 标题"));

        let plain = parse_skill_text("# 检查提交\n正文");
        assert!(plain.name.is_none());
        assert_eq!(plain.description.as_deref(), Some("检查提交"));
        assert_eq!(plain.body, "# 检查提交\n正文");
    }

    #[test]
    fn invalid_names_are_rejected() {
        assert!(is_valid_name("commit"));
        assert!(is_valid_name("my-skill_2"));
        assert!(!is_valid_name("Hello"));
        assert!(!is_valid_name("中文"));
        assert!(!is_valid_name("-bad"));
    }

    #[test]
    fn index_is_compact_and_budgeted() {
        let items: Vec<Skill> = (0..50)
            .map(|i| skill(&format!("skill-{i:02}"), &"很长的描述".repeat(20), "正文"))
            .collect();
        let skills = Skills::from_items(items, true);
        let index = skills.index_prompt().unwrap();
        assert!(index.contains("仅列名称"));
        assert!(index.contains("action"));
        assert!(index.chars().count() < MAX_INDEX_CHARS + MAX_NAME_TAIL_CHARS + 120);
        assert!(skills.index_chars() < 2200);

        let disabled = Skills::from_items(vec![skill("a", "d", "b")], false);
        assert!(disabled.index_prompt().is_none());
    }

    #[test]
    fn index_over_budget_lists_remaining_names_or_points_to_list() {
        // 24 long-form skills: the detailed section overflows, but every
        // remaining name fits in the names-only tail.
        let items: Vec<Skill> = (0..24)
            .map(|i| skill(&format!("flow-{i:02}"), &"很长的描述".repeat(20), "正文"))
            .collect();
        let skills = Skills::from_items(items, true);
        let index = skills.index_prompt().unwrap();
        assert!(index.contains("仅列名称"));
        assert!(
            !index.contains("action"),
            "names tail should cover all 24 skills"
        );
        for i in 0..24 {
            assert!(
                index.contains(&format!("flow-{i:02}")),
                "missing flow-{i:02}"
            );
        }

        // 80 long-named skills: even the names overflow, so the list hint appears.
        let many: Vec<Skill> = (0..80)
            .map(|i| {
                skill(
                    &format!("very-long-skill-name-{i:03}"),
                    &"很长的描述".repeat(20),
                    "正文",
                )
            })
            .collect();
        let skills = Skills::from_items(many, true);
        let index = skills.index_prompt().unwrap();
        assert!(index.contains("仅列名称"));
        assert!(index.contains("action"));
        assert!(index.chars().count() < MAX_INDEX_CHARS + MAX_NAME_TAIL_CHARS + 120);
        assert!(index.matches("very-long-skill-name-").count() < 80);
    }

    #[test]
    fn index_cache_respects_enable_toggle() {
        let skills = Skills::from_items(vec![skill("commit", "提交", "b")], true);
        assert!(skills.index_prompt().unwrap().contains("commit"));
        skills.set_enabled(false);
        assert!(skills.index_prompt().is_none());
        assert_eq!(skills.index_chars(), 0);
        skills.set_enabled(true);
        assert!(skills.index_prompt().unwrap().contains("commit"));
    }

    #[test]
    fn list_text_supports_full_and_filtered_listing() {
        let items = vec![
            skill("commit", "提交代码", "b"),
            skill("deploy", "发布上线", "b"),
            skill("review", "代码审查", "b"),
        ];
        let skills = Skills::from_items(items, true);
        let all = skills.list_text(None).unwrap();
        assert!(all.contains("共 3 个"));
        for name in ["commit", "deploy", "review"] {
            assert!(all.contains(name));
        }
        let filtered = skills.list_text(Some("发布")).unwrap();
        assert!(filtered.contains("deploy"));
        assert!(!filtered.contains("commit"));
        let multi = skills.list_text(Some("代码 审查")).unwrap();
        assert!(multi.contains("review"));
        assert!(!multi.contains("deploy"));
        assert!(skills
            .list_text(Some("不存在"))
            .unwrap_err()
            .to_string()
            .contains("没有匹配"));
        assert!(skills.list_text(Some("  ")).unwrap().contains("共 3 个"));

        let disabled = Skills::from_items(vec![skill("a", "d", "b")], false);
        assert!(disabled.list_text(None).is_err());
    }

    #[test]
    fn list_text_caps_entries_and_hints_query() {
        let items: Vec<Skill> = (0..70)
            .map(|i| skill(&format!("s{i:02}"), "描述", "b"))
            .collect();
        let skills = Skills::from_items(items, true);
        let out = skills.list_text(None).unwrap();
        assert!(out.contains("另有 20 个"));
        assert_eq!(
            out.lines().filter(|l| l.starts_with("- s")).count(),
            MAX_LIST_ITEMS
        );
    }

    fn tool_ctx(skills: Skills) -> ToolContext {
        let cfg = std::sync::Arc::new(Config::default());
        ToolContext {
            workdir: cfg.workdir.clone(),
            config: cfg,
            approver: std::sync::Arc::new(crate::tools::approval::AutoApprover),
            session_allow: std::sync::Arc::new(AtomicBool::new(false)),
            skills: std::sync::Arc::new(skills),
            calibration: std::sync::Arc::new(crate::llm::TokenCalibration::new()),
        }
    }

    #[tokio::test]
    async fn skill_tool_supports_list_and_load() {
        let ctx = tool_ctx(Skills::from_items(
            vec![skill("commit", "提交", "步骤一")],
            true,
        ));
        let listed = SkillTool
            .execute(&json!({"action": "list"}), &ctx)
            .await
            .unwrap();
        assert!(listed.contains("commit"));
        let by_name = SkillTool
            .execute(&json!({"name": "list"}), &ctx)
            .await
            .unwrap();
        assert!(by_name.contains("commit"));
        let empty_args = SkillTool.execute(&json!({}), &ctx).await.unwrap();
        assert!(empty_args.contains("commit"));
        let loaded = SkillTool
            .execute(&json!({"name": "commit"}), &ctx)
            .await
            .unwrap();
        assert!(loaded.starts_with("[skill:commit]"));
        assert!(loaded.contains("步骤一"));
        assert!(SkillTool
            .execute(&json!({"action": "nope"}), &ctx)
            .await
            .is_err());
        assert!(SkillTool
            .execute(&json!({"action": "load"}), &ctx)
            .await
            .is_err());
    }

    #[test]
    fn unknown_load_hint_scales_with_catalog_size() {
        let small = Skills::from_items(vec![skill("commit", "提交", "b")], true);
        let err = small.load("nope").unwrap_err().to_string();
        assert!(err.contains("commit"));

        let big = Skills::from_items(
            (0..20)
                .map(|i| skill(&format!("s-{i:02}"), "d", "b"))
                .collect(),
            true,
        );
        let err = big.load("nope").unwrap_err().to_string();
        assert!(err.contains("action"));
    }

    #[test]
    fn load_is_deduplicated_and_marked() {
        let skills = Skills::from_items(vec![skill("commit", "提交", "第一步：看 diff")], true);
        let first = skills.load("Commit").unwrap();
        assert!(first.starts_with("[skill:commit]"));
        assert!(first.contains("第一步：看 diff"));
        let second = skills.load("commit").unwrap();
        assert!(second.contains("已加载"));
        assert!(!second.contains("第一步：看 diff"));
        assert!(skills.load("nope").is_err());
        skills.reset_loaded();
        assert!(skills.load("commit").unwrap().contains("第一步：看 diff"));
    }

    #[test]
    fn disabled_rejects_load() {
        let skills = Skills::from_items(vec![skill("a", "d", "b")], false);
        assert!(skills.load("a").is_err());
    }

    #[test]
    fn discovers_project_folder_and_overrides_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let skills_dir = dir.path().join(".lac").join("skills");
        std::fs::create_dir_all(skills_dir.join("my-flow")).unwrap();
        std::fs::write(
            skills_dir.join("my-flow").join("SKILL.md"),
            "---\ndescription: 项目流程\n---\n按照项目流程执行",
        )
        .unwrap();
        std::fs::write(
            skills_dir.join("commit.md"),
            "---\ndescription: 覆盖内置 commit\n---\n自定义提交步骤",
        )
        .unwrap();
        let cfg = Config {
            workdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let skills = Skills::discover(&cfg);
        let flow = skills.get("my-flow").unwrap();
        assert_eq!(flow.description, "项目流程");
        assert_eq!(flow.source, "项目");
        assert!(flow.dir.is_some());
        let commit = skills.get("commit").unwrap();
        assert_eq!(commit.description, "覆盖内置 commit");
        let loaded = skills.load("my-flow").unwrap();
        assert!(loaded.contains("技能资源目录"));
    }
}
