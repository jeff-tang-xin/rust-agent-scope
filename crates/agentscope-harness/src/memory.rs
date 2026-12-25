//! 长期记忆管线（对应 Java harness `agent.memory` 包）。
//!
//! 两层记忆模型：
//! - **Layer 1 — 每日台账**：`memory/YYYY-MM-DD.md`，只追加，由
//!   [`MemoryFlushManager`]（每次调用后的抽取）与 `memory_save` 工具写入。
//! - **Layer 2 — 策展 MEMORY.md**：由 [`MemoryConsolidator`] 周期性把每日
//!   台账合并/去重/裁剪进 `MEMORY.md`，是跨天跨会话知识的唯一权威。
//!
//! [`MemoryConfig`] 统一配置 flush（抽取）与 consolidation（合并）两条
//! LLM 驱动的管线；[`MemoryBackgroundTasks`] 跟踪在途后台任务供关闭时等待静默。

use std::io::Write as _;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use agentscope_core::message::ContentBlock;
use agentscope_core::model::{ChatRequest, ChatResponse, GenerateOptions, Model};
use agentscope_core::{Error, Msg, Result, Role, RuntimeContext};

use crate::coordination::IsolationScope;
use crate::workspace::constants::{MEMORY_DIR, MEMORY_MD};
use crate::workspace::WorkspaceManager;

/// 默认 consolidation token 预算（对齐 Java `DEFAULT_CONSOLIDATION_MAX_TOKENS`）。
pub const DEFAULT_CONSOLIDATION_MAX_TOKENS: usize = 4_000;
/// 默认 consolidation 最小间隔（对齐 Java `DEFAULT_CONSOLIDATION_MIN_GAP`）。
pub const DEFAULT_CONSOLIDATION_MIN_GAP: Duration = Duration::from_secs(30 * 60);
/// 每日台账归档前的保留天数（对齐 Java `DEFAULT_DAILY_FILE_RETENTION_DAYS`）。
pub const DEFAULT_DAILY_FILE_RETENTION_DAYS: u32 = 90;

/// 隐藏的状态文件：记录上次成功 consolidation 的时刻（ISO-8601）。
pub const CONSOLIDATION_STATE_FILE: &str = "memory/.consolidation_state";

/// compaction 摘要消息的 name（flush 序列化时跳过；对齐 Java
/// `ConversationCompactor.SUMMARY_MSG_NAME`）。
pub const COMPACTION_SUMMARY_MSG_NAME: &str = "compaction_summary";

/// 默认 flush 抽取提示词（对齐 Java `MemoryFlushManager.DEFAULT_FLUSH_PROMPT`）。
pub const DEFAULT_FLUSH_PROMPT: &str = r#"You are a memory extraction assistant. Analyze the conversation below and extract important facts, decisions, preferences, and contextual information that should be remembered for future conversations.

Output ONLY the extracted memories as a markdown bullet list. Each item should be a concise, self-contained fact. Include dates, names, and specifics when available.

If there is nothing worth remembering, respond with exactly: NO_REPLY

Guidelines:
- Extract user preferences, personal information, project decisions
- Capture important technical decisions and their rationale
- Note any commitments, deadlines, or action items
- Record relationship context (who works on what, team structure)
- Ignore routine greetings, tool invocations, and ephemeral status updates

IMPORTANT — write target and append-only rules:
- You are writing to TODAY'S daily memory ledger (memory/YYYY-MM-DD.md), NOT to MEMORY.md. The daily ledger is append-only — your output will be appended after the entries already shown below.
- MEMORY.md is the curated long-term memory and is shown ONLY as read-only context. Do NOT restate facts already covered by MEMORY.md or by today's earlier entries; a separate consolidation step periodically merges new daily entries into MEMORY.md.
- Keep each bullet point independent and self-contained so entries can be searched individually."#;

/// 默认 consolidation 提示词模板：恰好两个 `%d` 占位符（max-tokens、max-chars）。
pub const DEFAULT_CONSOLIDATION_PROMPT: &str = r#"You are a memory consolidation assistant. You own the curated long-term memory file MEMORY.md. Your job is to merge new daily ledger entries into MEMORY.md while keeping it concise, deduplicated, and high-signal.

You are given two inputs:
1. The current MEMORY.md content (the existing curated long-term memory).
2. New daily ledger entries that have been appended since the last consolidation.

Rules:
- MEMORY.md is the single source of truth for cross-day, cross-session knowledge. Keep it stable and authoritative.
- Daily ledger entries are stream-of-consciousness flush logs — they may be noisy, redundant with MEMORY.md, or redundant with each other. Promote only what is durable and reusable.
- Deduplicate: if a new entry restates something MEMORY.md already covers, skip it.
- Merge related facts: combine entries about the same topic into cohesive paragraphs with clear section headers.
- Update or remove stale information when new entries supersede it.
- Keep total output within %d tokens (approximately %d characters); prioritize recent and frequently-referenced information when trimming.

Output the COMPLETE new MEMORY.md content (not just a diff). Use markdown."#;

/// 默认 consolidation 审核提示词（「轻量处理、主力审核」的主力把关步）：合并前
/// 先用它审一遍候选条目，按「类型 × 作用域」三段输出（全局方法论/环境、用户
/// 档案、项目）；全无晋升价值时回 `NO_REPLY`。裸输出（不守协议）一律按项目
/// 段处理——回落安全，宁多勿丢。
pub const DEFAULT_REVIEW_PROMPT: &str = r#"You are the quality gate between raw memory extraction and consolidation. You decide what deserves to be remembered, at which scope, and of which kind. You are given these inputs:
1. The current project MEMORY.md content (curated memory scoped to THIS project).
2. The current global MEMORY.md content (curated methodology lessons and machine environment facts, true across projects).
3. The current USER.md content (user preferences, working habits, and emotional patterns — about the person, not any project).
4. Candidate entries extracted since the last consolidation (daily ledger + blackboard conclusions).

For each candidate decide: keep (rewrite it into a precise, self-contained fact), merge it with an existing entry, or drop it. Rules:
- Drop noise: routine tool invocations, ephemeral status updates, greetings, transient state.
- Drop duplicates: candidates already covered by any of the three memory files.
- Rewrite vague entries into precise, self-contained facts; keep dates, names and specifics.
- Scope test: "would this still be true in ANY other project?" Yes -> global; no -> project.
- Kind test: user preferences / working habits / durable emotional patterns -> USER profile; reusable methodology lessons ("how to do things right") and verified machine environment facts -> global MEMORY; everything project-specific -> project MEMORY.
- Supersede: when a candidate contradicts an existing entry, output the corrected statement and end it with " (supersedes the earlier entry about ...)".
- Safety rules the user explicitly stated (e.g. never commit secrets, confirm before delete/push) get a locked prefix — they must never be overridden by project context.

Output at most three sections, each a markdown bullet list, in this exact format:

<GLOBAL_MEMORY>
- methodology / environment facts true in any project
</GLOBAL_MEMORY>

<USER_PROFILE>
- preferences / habits / emotional patterns (about the person)
</USER_PROFILE>

<PROJECT_MEMORY>
- facts scoped to this project
</PROJECT_MEMORY>

<KNOWLEDGE>
- project knowledge worth archiving beyond MEMORY.md capacity (complete playbooks, pitfall collections, workflow reference)
- one entry per item:
  TOPIC: <kebab-case topic name, e.g. build-verification>
  CONTENT: <knowledge body, one paragraph>
</KNOWLEDGE>

Omit a section that has no entries. IMPORTANT: any output OUTSIDE these four tags (including bare bullets without tags) is treated as project-scoped. If nothing deserves promotion in any scope, respond with exactly: NO_REPLY"#;

/// 审核输出按「类型 × 作用域」解析后的三段（各段为原文，None = 该段无条目）。
#[derive(Debug, Default, PartialEq)]
pub struct ReviewSections {
    /// `<GLOBAL_MEMORY>` 段：跨项目方法论/环境事实 → 追加全局 MEMORY.md。
    pub global: Option<String>,
    /// `<USER_PROFILE>` 段：用户偏好/习惯/情绪模式 → 追加 USER.md。
    pub user: Option<String>,
    /// `<PROJECT_MEMORY>` 段与所有裸输出（不守协议的回落）→ 项目合并流。
    pub project: Option<String>,
    /// `<KNOWLEDGE>` 段：超出记忆容量但有长期复用价值的项目知识 →
    /// 按 TOPIC 归档 `knowledge/<topic>.md`（策展时语义归类）。
    pub knowledge: Vec<KnowledgeEntry>,
}

impl ReviewSections {
    /// 全空（含 knowledge 空）= 全部否决（或空响应）。
    pub fn is_empty(&self) -> bool {
        self.global.is_none()
            && self.user.is_none()
            && self.project.is_none()
            && self.knowledge.is_empty()
    }
}

/// 一条待归档知识（`<KNOWLEDGE>` 段里的一对 `TOPIC:` / 正文）。
#[derive(Debug, Clone, PartialEq)]
pub struct KnowledgeEntry {
    /// 主题名（kebab-case 由审核模型给出；写入前再 sanitize）。
    pub topic: String,
    /// 知识正文（TOPIC 行之后的全部行，`CONTENT:` 前缀行可选并剥除）。
    pub content: String,
}

/// 解析审核模型的三段输出：按 `<GLOBAL_MEMORY>` / `<USER_PROFILE>` /
/// `<PROJECT_MEMORY>` 标签切段（段体保真原文）；标签外的裸输出（旧协议或
/// 模型不守规矩）一律归 project——回落安全，宁多勿丢。`NO_REPLY` 与空响应
/// 返回全空（调用方视为全部否决）。闭标签缺失时取到文本尾（宽容解析）。
pub fn parse_review_sections(text: &str) -> ReviewSections {
    let trimmed = text.trim();
    let mut sections = ReviewSections::default();
    if trimmed.is_empty() || trimmed == "NO_REPLY" {
        return sections;
    }

    let mut project_outside: Vec<String> = Vec::new();
    let mut cursor = trimmed;
    loop {
        // 找下一个已知的段标签；找不到则剩余部分全部按裸输出处理。
        let start = match cursor
            .find("<GLOBAL_MEMORY>")
            .or_else(|| cursor.find("<USER_PROFILE>"))
            .or_else(|| cursor.find("<PROJECT_MEMORY>"))
            .or_else(|| cursor.find("<KNOWLEDGE>"))
        {
            Some(i) => i,
            None => {
                if !cursor.trim().is_empty() {
                    project_outside.push(cursor.trim().to_string());
                }
                break;
            }
        };
        // 标签前的散落文本按裸输出归项目段。
        if !cursor[..start].trim().is_empty() {
            project_outside.push(cursor[..start].trim().to_string());
        }
        let (tag, closer) = if cursor[start..].starts_with("<GLOBAL_MEMORY>") {
            ("<GLOBAL_MEMORY>", "</GLOBAL_MEMORY>")
        } else if cursor[start..].starts_with("<USER_PROFILE>") {
            ("<USER_PROFILE>", "</USER_PROFILE>")
        } else if cursor[start..].starts_with("<KNOWLEDGE>") {
            ("<KNOWLEDGE>", "</KNOWLEDGE>")
        } else {
            ("<PROJECT_MEMORY>", "</PROJECT_MEMORY>")
        };
        let after_tag = &cursor[start + tag.len()..];
        let (body, rest) = match after_tag.find(closer) {
            Some(end) => (&after_tag[..end], &after_tag[end + closer.len()..]),
            // 闭标签缺失：取到文本尾（宽容解析，避免整段丢失）。
            None => (after_tag, ""),
        };
        let body = body.trim();
        if !body.is_empty() {
            let bucket = match tag {
                "<GLOBAL_MEMORY>" => &mut sections.global,
                "<USER_PROFILE>" => &mut sections.user,
                "<KNOWLEDGE>" => {
                    sections.knowledge.extend(parse_knowledge_entries(body));
                    cursor = rest;
                    if cursor.trim().is_empty() {
                        break;
                    }
                    continue;
                }
                _ => &mut sections.project,
            };
            *bucket = Some(body.to_string());
        }
        cursor = rest;
        if cursor.trim().is_empty() {
            break;
        }
    }
    // 裸输出兜底归项目段（与已有 project 文本拼接）。
    if !project_outside.is_empty() {
        let extra = project_outside.join("\n");
        sections.project = Some(match sections.project.take() {
            Some(existing) => format!("{existing}\n\n{extra}"),
            None => extra,
        });
    }
    sections
}

/// 黑板 conclusion/finding 条目格式化为审核候选（最新在前取前 `limit` 条）；
/// note/risk 是过程性内容不进档案候选。黑板为空或读取失败返回 None。
/// 审核门传 20（策展候选），压缩恢复包传 5（现场信号摘要）。
pub(crate) fn blackboard_candidates(
    store: &crate::blackboard::BlackboardStore,
    limit: usize,
) -> Option<String> {
    let entries = store.list(Some(40)).ok()?;
    let curated: Vec<String> = entries
        .iter()
        .filter(|e| e.kind == "conclusion" || e.kind == "finding")
        .take(limit)
        .map(|e| format!("- [blackboard #{} by {}] {}", e.id, e.author, e.content))
        .collect();
    (!curated.is_empty()).then(|| curated.join("\n"))
}

/// 解析 `<KNOWLEDGE>` 段体为知识条目：按 `TOPIC:` 行切分，TOPIC 行之后的
/// 全部行为正文（可选的 `CONTENT:` 前缀行剥除前缀后并入正文）。没有 TOPIC
/// 行的内容忽略（半条目不落盘）。空段返回空列表。
pub fn parse_knowledge_entries(body: &str) -> Vec<KnowledgeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(topic) = trimmed.strip_prefix("TOPIC:") {
            // 遇到下一个 TOPIC：收上一条，开新条。
            if let Some((topic, content)) = current.take() {
                if let Some(entry) = finish_knowledge_entry(topic, &content) {
                    entries.push(entry);
                }
            }
            current = Some((topic.trim().to_string(), Vec::new()));
        } else if current.is_some() {
            let content = trimmed.strip_prefix("CONTENT:").unwrap_or(trimmed);
            if let Some((_, lines)) = current.as_mut() {
                if !content.trim().is_empty() {
                    lines.push(content.trim());
                }
            }
        }
    }
    if let Some((topic, content)) = current.take() {
        if let Some(entry) = finish_knowledge_entry(topic, &content) {
            entries.push(entry);
        }
    }
    entries
}

/// 收口一条知识：topic 与正文都非空才算条目。
fn finish_knowledge_entry(topic: String, content_lines: &[&str]) -> Option<KnowledgeEntry> {
    let content = content_lines.join("\n");
    if topic.is_empty() || content.is_empty() {
        return None;
    }
    Some(KnowledgeEntry { topic, content })
}

/// topic 文件名 sanitize：小写、非 `[a-z0-9-]` 折叠为 `-`、去首尾 `-`、
/// 截 40 字符；空则落 `misc`。同名主题天然合并到同一文件（追加式）。
fn sanitize_knowledge_topic(topic: &str) -> String {
    let mut out = String::with_capacity(topic.len());
    let mut last_dash = false;
    for ch in topic.chars().take(40) {
        let mapped = if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            ch
        } else if ch.is_ascii_uppercase() {
            ch.to_ascii_lowercase()
        } else {
            // 空白、`-`、`_`、中文与其他符号一律折叠为 `-`。
            '-'
        };
        if mapped == '-' && last_dash {
            continue;
        }
        last_dash = mapped == '-';
        out.push(mapped);
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "misc".to_string()
    } else {
        trimmed
    }
}

/// 一条知识归档进项目知识库：追加 `knowledge/<topic>.md`（`## <日期>` 条目头）
/// 并重建 `_index.md`。返回写入的文件相对路径。
pub fn write_knowledge_entry(root: &std::path::Path, topic: &str, content: &str) -> std::io::Result<String> {
    let file_stem = sanitize_knowledge_topic(topic);
    let dir = root.join(crate::workspace::constants::KNOWLEDGE_DIR);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{file_stem}.md"));
    let date = today_date();
    let mut block = format!("\n## {date}\n{content}\n");
    if path.exists() {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(block.as_bytes())?;
    } else {
        block.insert_str(0, &format!("# {file_stem}\n"));
        std::fs::write(&path, block)?;
    }
    rebuild_knowledge_index(&dir)?;
    Ok(format!("{}/{}.md", crate::workspace::constants::KNOWLEDGE_DIR, file_stem))
}

/// 从 knowledge/ 目录现状重建 `_index.md`：每文件一行
/// `- <stem> — <首条目首行截 60 字>`（无描述行只列文件名）。目录空则删除索引。
fn rebuild_knowledge_index(dir: &std::path::Path) -> std::io::Result<()> {
    let mut lines: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut files: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().is_some_and(|ext| ext == "md")
                    && p.file_name().is_some_and(|n| n != "_index.md")
            })
            .collect();
        files.sort();
        for file in files {
            let stem = file
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let summary = std::fs::read_to_string(&file)
                .ok()
                .and_then(|text| {
                    text.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && !l.starts_with('#'))
                        .map(|l| l.chars().take(60).collect::<String>())
                });
            match summary {
                Some(desc) => lines.push(format!("- {stem} — {desc}")),
                None => lines.push(format!("- {stem}")),
            }
        }
    }
    let index_path = dir.join("_index.md");
    if lines.is_empty() {
        let _ = std::fs::remove_file(&index_path);
    } else {
        std::fs::write(&index_path, format!("{}\n", lines.join("\n")))?;
    }
    Ok(())
}

/// 本地时区的 `YYYY-MM-DD`（知识条目头用，精确到日足够）。
fn today_date() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    // 简单的天数 → 日期换算（civil-from-days）。
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

/// 天数（自 1970-01-01）转 (y, m, d)，Howard Hinnant 的 civil_from_days 算法。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 统计 `haystack` 中 `needle` 的出现次数。
fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

/// 当前 UTC 日期（`YYYY-MM-DD`；civil date 算法，不引 chrono）。
pub fn today_iso_date() -> String {
    let secs = crate::coordination::now_epoch_millis().div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// 当前时刻的 ISO-8601 UTC 字符串（秒级精度）。
fn now_iso8601() -> String {
    millis_to_iso8601(crate::coordination::now_epoch_millis())
}

// ---------------------------------------------------------------------------
// MemoryConfig
// ---------------------------------------------------------------------------

/// 每次 agent 调用后的 flush 触发策略（对齐 Java `MemoryConfig.FlushTrigger`）。
///
/// 节流策略首次符合条件的调用立即放行，最小间隔只约束后续两次 flush 之间。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushTrigger {
    /// 每次 agent 调用后都 flush（默认）。
    Always,
    /// 禁用每次调用的 flush（compaction / 溢出恢复路径不受影响）。
    Never,
    /// 每 `min_gap` 至多 flush 一次；`Duration::ZERO` 归一为 [`FlushTrigger::Always`]。
    Throttled(Duration),
}

impl FlushTrigger {
    /// 构造节流触发器：负间隔报错，零间隔归一为 Always。
    pub fn throttled(min_gap: Duration) -> Result<Self> {
        if min_gap.is_zero() {
            return Ok(FlushTrigger::Always);
        }
        Ok(FlushTrigger::Throttled(min_gap))
    }
}

/// 长期记忆管线统一配置（flush + consolidation；对齐 Java `MemoryConfig`）。
#[derive(Clone)]
pub struct MemoryConfig {
    /// 记忆操作（flush + consolidation）的专用模型；`None` 用 agent 主模型。
    pub model: Option<Arc<dyn Model>>,
    /// consolidation 的审核模型（「轻量处理、主力审核」的主力把关）；`None`
    /// 不跑审核步，consolidation 行为与单步合并一致。配了时合并前先用它
    /// 审一遍候选条目（滤噪/去重/改写/否决），合并模型只看审定结果。
    pub review_model: Option<Arc<dyn Model>>,
    /// flush 抽取提示词；`None` 用 [`DEFAULT_FLUSH_PROMPT`]。
    pub flush_prompt: Option<String>,
    /// consolidation 提示词模板（恰好两个 `%d`）；`None` 用默认。
    pub consolidation_prompt: Option<String>,
    /// consolidation token 预算。
    pub consolidation_max_tokens: usize,
    /// consolidation/维护运行的最小间隔（首次立即，非初始延迟）。
    pub consolidation_min_gap: Duration,
    /// 每日台账归档前的保留天数。
    pub daily_file_retention_days: u32,
    /// 每次 agent 调用后的 flush 触发策略。
    pub flush_trigger: FlushTrigger,
    /// 节流与维护的隔离维度（对齐 Java `MemoryConfig.isolationScope`，默认 User）。
    pub isolation_scope: IsolationScope,
    /// 全局记忆工作区（用户级 `~/.oxidea/agent`，跨项目）：consolidation 审核
    /// 分流的 `global` / user-profile 条目写入处；`None` = 不分流，全部按项目
    /// 层处理（回落安全——宁多勿丢）。
    pub user_workspace: Option<Arc<WorkspaceManager>>,
    /// 黑板报存储（与记忆同根的 `.ox/blackboard.json`）：consolidation 时
    /// conclusion/finding 条目一并进入审核候选；`None` = 不纳入黑板。
    pub blackboard: Option<crate::blackboard::BlackboardStore>,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            model: None,
            review_model: None,
            flush_prompt: None,
            consolidation_prompt: None,
            consolidation_max_tokens: DEFAULT_CONSOLIDATION_MAX_TOKENS,
            consolidation_min_gap: DEFAULT_CONSOLIDATION_MIN_GAP,
            daily_file_retention_days: DEFAULT_DAILY_FILE_RETENTION_DAYS,
            flush_trigger: FlushTrigger::Always,
            isolation_scope: IsolationScope::User,
            user_workspace: None,
            blackboard: None,
        }
    }
}

impl std::fmt::Debug for MemoryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryConfig")
            .field("model", &self.model.as_ref().map(|_| "<dyn Model>"))
            .field("review_model", &self.review_model.as_ref().map(|_| "<dyn Model>"))
            .field("flush_prompt", &self.flush_prompt.as_ref().map(|p| p.len()))
            .field(
                "consolidation_prompt",
                &self.consolidation_prompt.as_ref().map(|p| p.len()),
            )
            .field("consolidation_max_tokens", &self.consolidation_max_tokens)
            .field("consolidation_min_gap", &self.consolidation_min_gap)
            .field("daily_file_retention_days", &self.daily_file_retention_days)
            .field("flush_trigger", &self.flush_trigger)
            .field("isolation_scope", &self.isolation_scope)
            .field(
                "user_workspace",
                &self.user_workspace.as_ref().map(|_| "<workspace>"),
            )
            .field("blackboard", &self.blackboard.is_some())
            .finish()
    }
}

impl MemoryConfig {
    /// 等价于 harness 历史默认行为的配置。
    pub fn defaults() -> Self {
        Self::default()
    }

    /// 校验 consolidation 提示词：必须恰好两个 `%d` 占位符。
    pub fn validate_consolidation_prompt(prompt: &str) -> Result<()> {
        let count = count_occurrences(prompt, "%d");
        if count != 2 {
            return Err(Error::InvalidInput(format!(
                "consolidationPrompt must contain exactly two %d placeholders (max-tokens, max-chars), found {count}"
            )));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// MemoryBackgroundTasks
// ---------------------------------------------------------------------------

/// 在途 fire-and-forget 记忆后台任务计数（flush / maintenance），供
/// `HarnessAgent::close()` 等待静默（对齐 Java `MemoryBackgroundTasks`）。
pub struct MemoryBackgroundTasks;

static IN_FLIGHT: Mutex<usize> = Mutex::new(0);
static IN_FLIGHT_ZERO: Condvar = Condvar::new();

impl MemoryBackgroundTasks {
    /// 标记一个后台任务开始（必须与 [`Self::end`] 配对）。
    pub fn begin() {
        let mut guard = IN_FLIGHT.lock().unwrap();
        *guard += 1;
    }

    /// 标记一个后台任务结束；计数归零时唤醒等待者。
    pub fn end() {
        let mut guard = IN_FLIGHT.lock().unwrap();
        *guard = guard.saturating_sub(1);
        if *guard == 0 {
            IN_FLIGHT_ZERO.notify_all();
        }
    }

    /// 当前在途任务数。
    pub fn in_flight() -> usize {
        *IN_FLIGHT.lock().unwrap()
    }

    /// 阻塞直到在途任务归零或超时；返回是否在时限内静默。
    pub fn await_quiescence(timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = IN_FLIGHT.lock().unwrap();
        while *guard > 0 {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _wait_result) = IN_FLIGHT_ZERO
                .wait_timeout(guard, deadline - now)
                .unwrap();
            guard = g;
        }
        true
    }
}

// ---------------------------------------------------------------------------
// MemoryFlushManager（Layer 1：每日台账）
// ---------------------------------------------------------------------------

/// 从对话窗口抽取长期记忆并追加到今日台账（对齐 Java `MemoryFlushManager`）。
pub struct MemoryFlushManager {
    workspace: Arc<WorkspaceManager>,
    model: Arc<dyn Model>,
    flush_prompt: String,
}

impl MemoryFlushManager {
    pub fn new(workspace: Arc<WorkspaceManager>, model: Arc<dyn Model>) -> Self {
        Self::with_prompt(workspace, model, DEFAULT_FLUSH_PROMPT.to_string())
    }

    pub fn with_prompt(
        workspace: Arc<WorkspaceManager>,
        model: Arc<dyn Model>,
        flush_prompt: impl Into<String>,
    ) -> Self {
        let prompt = flush_prompt.into();
        Self {
            workspace,
            model,
            flush_prompt: if prompt.is_empty() {
                DEFAULT_FLUSH_PROMPT.to_string()
            } else {
                prompt
            },
        }
    }

    /// 抽取长期记忆并写入今日台账。提供既有 MEMORY.md 与今日台账内容作为
    /// 只读上下文，让抽取模型去重、避免重复抽取已知事实。
    pub async fn flush_memories(&self, rc: &RuntimeContext, messages: &[Msg]) -> Result<()> {
        let conversation_text = serialize_messages(messages);
        if conversation_text.trim().is_empty() {
            return Ok(());
        }

        let existing_memory = self
            .read_existing(rc, MEMORY_MD)
            .await
            .unwrap_or_default();
        let today = today_iso_date();
        let daily_rel_path = format!("{MEMORY_DIR}/{today}.md");
        let existing_daily = self
            .read_existing(rc, &daily_rel_path)
            .await
            .unwrap_or_default();

        let mut user_prompt = String::new();
        if !existing_memory.trim().is_empty() {
            user_prompt.push_str(
                "MEMORY.md (read-only curated long-term memory — do NOT restate):\n",
            );
            user_prompt.push_str(&existing_memory);
            user_prompt.push_str("\n\n");
        }
        if !existing_daily.trim().is_empty() {
            user_prompt
                .push_str("Today's daily ledger so far (your output will be appended after):\n");
            user_prompt.push_str(&existing_daily);
            user_prompt.push_str("\n\n");
        }
        user_prompt.push_str(
            "Extract NEW memories from this conversation window (skip anything already covered above):\n\n",
        );
        user_prompt.push_str(&conversation_text);

        let flush_input = vec![
            Msg::system("memory", &self.flush_prompt),
            Msg::user("memory", user_prompt),
        ];

        let response = self
            .model
            .call(ChatRequest {
                messages: flush_input,
                options: GenerateOptions::default(),
            })
            .await?;
        let extracted = render_text_blocks(&response);
        if extracted.trim().is_empty() || extracted.trim() == "NO_REPLY" {
            return Ok(());
        }
        self.write_daily_entry(rc, &today, &extracted).await
    }

    /// 把抽取内容追加到今日台账（MEMORY.md 不在此处触碰——它归
    /// [`MemoryConsolidator`] 所有）。
    async fn write_daily_entry(&self, rc: &RuntimeContext, today: &str, content: &str) -> Result<()> {
        let daily_entry = format!("\n## Memory Flush — {}\n{}\n", now_iso8601(), content);
        let daily_rel_path = format!("{MEMORY_DIR}/{today}.md");
        self.workspace
            .append_utf8_workspace_relative(rc, &daily_rel_path, &daily_entry)
            .await
            .map_err(Error::Other)
    }

    /// 读取既有文件内容；不存在/为空返回 `None`（read_managed 对缺失返回空串）。
    async fn read_existing(&self, rc: &RuntimeContext, relative_path: &str) -> Option<String> {
        let content = self
            .workspace
            .read_managed_workspace_file_utf8(rc, relative_path)
            .await;
        if content.trim().is_empty() {
            None
        } else {
            Some(content)
        }
    }
}

/// 拼接响应里的全部 Text 块。
fn render_text_blocks(response: &ChatResponse) -> String {
    let mut out = String::new();
    for block in &response.content {
        if let ContentBlock::Text { text } = block {
            out.push_str(text);
        }
    }
    out
}

/// `<session_context>` 标签（内部上下文消息标记）。
const SESSION_CONTEXT_TAG: &str = "<session_context>";

/// 把消息序列化为抽取模型的文本表示：跳过 SYSTEM 与内部上下文消息；
/// 工具调用/结果渲染为紧凑文本（input 截 500 字符、结果截 1000 字符）。
pub fn serialize_messages(messages: &[Msg]) -> String {
    messages
        .iter()
        .filter(|m| m.role != Role::System)
        .filter(|m| !is_internal_context_message(m))
        .filter_map(render_message)
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_internal_context_message(msg: &Msg) -> bool {
    is_session_context_message(msg) || is_compaction_summary_message(msg)
}

fn is_compaction_summary_message(msg: &Msg) -> bool {
    msg.name == COMPACTION_SUMMARY_MSG_NAME
}

fn is_session_context_message(msg: &Msg) -> bool {
    if msg.role != Role::User {
        return false;
    }
    msg.text().contains(SESSION_CONTEXT_TAG)
}

fn render_message(msg: &Msg) -> Option<String> {
    let body = render_content_blocks(msg)?;
    Some(format!("[{:?}]: {body}", msg.role))
}

/// 渲染消息的全部内容块；无可渲染内容返回 `None`。
fn render_content_blocks(msg: &Msg) -> Option<String> {
    if msg.content.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                parts.push(text.clone());
            }
            ContentBlock::ToolUse { name, input, .. } => {
                parts.push(render_tool_use(name, input));
            }
            ContentBlock::ToolResult { name, output, .. } => {
                parts.push(render_tool_result(name, output));
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn render_tool_use(name: &str, input: &serde_json::Value) -> String {
    let mut sb = format!("[tool_call: {name}");
    let input_json = input.to_string();
    if !input.is_null() && input_json != "{}" {
        if input_json.len() > 500 {
            // 按字符边界截断（JSON 可能含多字节字符）。
            let cut = input_json
                .char_indices()
                .map(|(i, _)| i)
                .take_while(|&i| i <= 500)
                .last()
                .unwrap_or(0);
            sb.push_str(&format!("({}...)", &input_json[..cut]));
        } else {
            sb.push_str(&format!("({input_json})"));
        }
    }
    sb.push(']');
    sb
}

fn render_tool_result(name: &str, output: &[ContentBlock]) -> String {
    let mut sb = String::from("[tool_result");
    if !name.is_empty() {
        sb.push_str(": ");
        sb.push_str(name);
    }
    sb.push_str("] ");
    for out in output {
        if let ContentBlock::Text { text } = out {
            if text.len() > 1000 {
                let cut = text
                    .char_indices()
                    .map(|(i, _)| i)
                    .take_while(|&i| i <= 1000)
                    .last()
                    .unwrap_or(0);
                sb.push_str(&text[..cut]);
                sb.push_str("...(truncated)");
            } else {
                sb.push_str(text);
            }
        }
    }
    sb
}

// ---------------------------------------------------------------------------
// MemoryConsolidator（Layer 2：策展 MEMORY.md）
// ---------------------------------------------------------------------------

/// LLM 驱动的每日台账合并（对齐 Java `MemoryConsolidator`）：读取自上次
/// watermark 以来修改过的每日文件 + 当前 MEMORY.md，让 LLM 合并/去重/裁剪，
/// 覆写 MEMORY.md 并推进 watermark。无新条目时为 no-op。
///
/// watermark 记录在 `memory/.consolidation_state`（ISO-8601）；分布式
/// store 版（CAS）留到分布式阶段。
pub struct MemoryConsolidator {
    workspace: Arc<WorkspaceManager>,
    /// 全局记忆工作区（用户级 `~/.oxidea/agent`）：审核分流的 global / 用户档案
    /// 条目写入处；`None` = 不分流，全部按项目层处理。
    user_workspace: Option<Arc<WorkspaceManager>>,
    /// 黑板报存储：conclusion/finding 条目并入审核候选；`None` = 不纳入黑板。
    blackboard: Option<crate::blackboard::BlackboardStore>,
    model: Arc<dyn Model>,
    /// 审核门（主力把关）；`None` = 单步合并（无审核）。
    review_model: Option<Arc<dyn Model>>,
    consolidation_prompt: String,
    max_memory_tokens: usize,
}

impl MemoryConsolidator {
    pub fn new(workspace: Arc<WorkspaceManager>, model: Arc<dyn Model>) -> Self {
        Self::with_options(
            workspace,
            model,
            DEFAULT_CONSOLIDATION_PROMPT.to_string(),
            4_000,
        )
    }

    pub fn with_options(
        workspace: Arc<WorkspaceManager>,
        model: Arc<dyn Model>,
        consolidation_prompt: impl Into<String>,
        max_memory_tokens: usize,
    ) -> Self {
        let prompt = consolidation_prompt.into();
        Self {
            workspace,
            user_workspace: None,
            blackboard: None,
            model,
            review_model: None,
            consolidation_prompt: if prompt.is_empty() {
                DEFAULT_CONSOLIDATION_PROMPT.to_string()
            } else {
                prompt
            },
            max_memory_tokens,
        }
    }

    /// 带审核门的构造（「轻量处理、主力审核」）：`review_model` 在合并前把
    /// 候选条目审一遍（滤噪/去重/改写/否决），合并模型只看审定结果；`None`
    /// 退回无审核的单步合并。
    pub fn with_review(
        workspace: Arc<WorkspaceManager>,
        model: Arc<dyn Model>,
        review_model: Option<Arc<dyn Model>>,
        consolidation_prompt: impl Into<String>,
        max_memory_tokens: usize,
    ) -> Self {
        Self {
            review_model,
            ..Self::with_options(workspace, model, consolidation_prompt, max_memory_tokens)
        }
    }

    /// 挂上全局记忆工作区（`~/.oxidea/agent`）：审核分流的 global / 用户档案
    /// 条目写入处；不挂则全部按项目层处理。
    pub fn with_user_workspace(mut self, ws: Arc<WorkspaceManager>) -> Self {
        self.user_workspace = Some(ws);
        self
    }

    /// 挂上黑板报存储：conclusion/finding 条目并入审核候选；不挂则不纳入。
    pub fn with_blackboard(mut self, store: crate::blackboard::BlackboardStore) -> Self {
        self.blackboard = Some(store);
        self
    }

    /// 运行合并：无新每日条目时直接返回。
    pub async fn consolidate(&self, rc: &RuntimeContext) -> Result<()> {
        let watermark = self.read_watermark(rc).await;
        let run_start = now_iso8601();

        let current_memory = self.workspace.read_memory_md(rc).await;
        let mut daily_entries = self.read_daily_entries(rc, &watermark).await;
        // 黑板候选（conclusion/finding）：与台账条目并入审核输入——结论统一
        // 流进档案柜，黑板保持「现场信号」定位（策展后的结论由审核收编/淘汰）。
        if let Some(store) = &self.blackboard {
            if let Some(board) = blackboard_candidates(store, 20) {
                daily_entries.push_str(
                    "\n\nBlackboard conclusions (agent-registered findings worth curating):\n",
                );
                daily_entries.push_str(&board);
            }
        }

        if daily_entries.trim().is_empty() {
            return Ok(());
        }

        // 审核门（「轻量处理、主力审核」）：review_model 配了才跑——主力把候选
        // 条目按「类型 × 作用域」审一遍（滤噪/去重/改写/否决/分流）。审核失败
        // 回落原始条目（宁多勿丢）；NO_REPLY = 全部否决：MEMORY.md 不动，只
        // 推进 watermark（台账只追加不删除，误杀的条目可人工捞回）。
        let sections = match self.review_model.as_ref() {
            None => ReviewSections {
                global: None,
                user: None,
                project: Some(daily_entries.clone()),
                knowledge: Vec::new(),
            },
            Some(review) => {
                match self.review_entries(rc, review, &current_memory, &daily_entries).await {
                    Ok(sections) => sections,
                    Err(error) => {
                        eprintln!(
                            "[memory-consolidate] review failed, merging raw entries: {error}"
                        );
                        ReviewSections {
                            global: None,
                            user: None,
                            project: Some(daily_entries.clone()),
                            knowledge: Vec::new(),
                        }
                    }
                }
            }
        };

        // 全局分流：global / 用户档案段追加写入全局层（超限跳过该段——条目仍
        // 在台账，宁多勿丢；腾挪待 memory_edit 或人工）。未挂全局层时回落进
        // 项目合并流，条目不丢。
        if let Some(ws) = &self.user_workspace {
            if let Err(error) = self.append_global_sections(rc, ws, &sections).await {
                eprintln!("[memory-consolidate] global append failed: {error}");
            }
        }

        // 知识库分流：KNOWLEDGE 段按 TOPIC 归档项目 knowledge/（策展时语义
        // 归类，追加式条目 + _index.md 重建）。写入失败不中断合并——条目
        // 仍在台账，宁多勿丢。
        for entry in &sections.knowledge {
            match write_knowledge_entry(self.workspace.root(), &entry.topic, &entry.content) {
                Ok(path) => eprintln!("[memory-consolidate] knowledge archived: {path}"),
                Err(error) => {
                    eprintln!("[memory-consolidate] knowledge write failed: {error}")
                }
            }
        }

        let mut project_entries = sections.project.clone().unwrap_or_default();
        if self.user_workspace.is_none() {
            if let Some(g) = &sections.global {
                project_entries.push_str(&format!(
                    "\n\nGlobal-scope entries (no global store configured; merged into project):\n{g}"
                ));
            }
            if let Some(u) = &sections.user {
                project_entries.push_str(&format!(
                    "\n\nUser-profile entries (no global store configured; merged into project):\n{u}"
                ));
            }
        }
        if project_entries.trim().is_empty() {
            // 全部否决或全部晋升全局：MEMORY.md 不动，只推进 watermark。
            return self
                .workspace
                .write_utf8_workspace_relative(rc, CONSOLIDATION_STATE_FILE, &run_start)
                .await
                .map_err(Error::Other);
        }
        let reviewed = project_entries;

        let max_chars = self.max_memory_tokens * 4;
        let system_prompt = format_prompt_two_ints(
            &self.consolidation_prompt,
            self.max_memory_tokens,
            max_chars,
        )?;

        let mut user_content = String::from("Current MEMORY.md:\n");
        user_content.push_str(if current_memory.trim().is_empty() {
            "(empty)"
        } else {
            &current_memory
        });
        user_content.push_str("\n\nNew daily ledger entries to merge");
        if watermark != "1970-01-01T00:00:00Z" {
            user_content.push_str(&format!(" (since {watermark})"));
        }
        user_content.push_str(":\n");
        user_content.push_str(&reviewed);

        let messages = vec![
            Msg::system("memory", &system_prompt),
            Msg::user("memory", user_content),
        ];
        let response = self
            .model
            .call(ChatRequest {
                messages,
                options: GenerateOptions::default(),
            })
            .await?;
        let consolidated = render_text_blocks(&response);
        if consolidated.trim().is_empty() {
            return Ok(());
        }
        self.workspace
            .write_utf8_workspace_relative(rc, MEMORY_MD, consolidated.trim())
            .await
            .map_err(Error::Other)?;
        self.workspace
            .write_utf8_workspace_relative(rc, CONSOLIDATION_STATE_FILE, &run_start)
            .await
            .map_err(Error::Other)
    }

    /// 主力审核门：把候选条目连同三层档案现状（项目 MEMORY.md + 全局
    /// MEMORY.md + USER.md）交给审核模型，按「类型 × 作用域」三段返回审定
    /// 结果；全空 = 全部否决（`NO_REPLY` 或空响应）。
    async fn review_entries(
        &self,
        _rc: &RuntimeContext,
        review: &Arc<dyn Model>,
        current_memory: &str,
        daily_entries: &str,
    ) -> Result<ReviewSections> {
        // 全局两层现状（未挂全局层给空串占位——审核模型据此消解/去重）。
        let (global_md, user_md) = match &self.user_workspace {
            Some(ws) => (
                std::fs::read_to_string(ws.root().join("MEMORY.md")).unwrap_or_default(),
                std::fs::read_to_string(ws.root().join("USER.md")).unwrap_or_default(),
            ),
            None => (String::new(), String::new()),
        };
        let section = |title: &str, body: &str| {
            if body.trim().is_empty() {
                format!("{title}\n(empty)")
            } else {
                format!("{title}\n{body}")
            }
        };
        let mut user_content = section("Current project MEMORY.md:", current_memory);
        user_content.push_str("\n\n");
        user_content.push_str(&section("Current global MEMORY.md:", &global_md));
        user_content.push_str("\n\n");
        user_content.push_str(&section("Current USER.md:", &user_md));
        user_content.push_str("\n\nCandidate entries:\n");
        user_content.push_str(daily_entries);
        let response = review
            .call(ChatRequest {
                messages: vec![
                    Msg::system("memory", DEFAULT_REVIEW_PROMPT),
                    Msg::user("memory", user_content),
                ],
                options: GenerateOptions::default(),
            })
            .await?;
        Ok(parse_review_sections(&render_text_blocks(&response)))
    }

    /// 审核分流的全局写入：global 段追加全局 MEMORY.md、user 段追加 USER.md。
    /// 两文件与注入预算同款字符硬上限，超限跳过该段（条目仍在台账，宁多勿丢；
    /// 腾挪待 memory_edit 或人工）。全局层不写台账（无 flush 流）。
    async fn append_global_sections(
        &self,
        rc: &RuntimeContext,
        ws: &WorkspaceManager,
        sections: &ReviewSections,
    ) -> Result<()> {
        const USER_PROFILE_LIMIT: usize = crate::agent::USER_PROFILE_INJECT_CHARS;
        let global_limit = crate::agent::GLOBAL_MEMORY_INJECT_CHARS;
        if let Some(entries) = &sections.global {
            let existing = std::fs::read_to_string(ws.root().join("MEMORY.md")).unwrap_or_default();
            let used = existing.trim().chars().count();
            let incoming = entries.chars().count();
            if used + incoming + 2 > global_limit {
                eprintln!(
                    "[memory-consolidate] global MEMORY.md at capacity ({used}/{global_limit}); skipping global append"
                );
            } else {
                ws.append_utf8_workspace_relative(rc, "MEMORY.md", &format!("\n{entries}\n"))
                    .await
                    .map_err(Error::Other)?;
            }
        }
        if let Some(entries) = &sections.user {
            let existing = std::fs::read_to_string(ws.root().join("USER.md")).unwrap_or_default();
            let used = existing.trim().chars().count();
            let incoming = entries.chars().count();
            if used + incoming + 2 > USER_PROFILE_LIMIT {
                eprintln!(
                    "[memory-consolidate] USER.md at capacity ({used}/{USER_PROFILE_LIMIT}); skipping user-profile append"
                );
            } else {
                ws.append_utf8_workspace_relative(rc, "USER.md", &format!("\n{entries}\n"))
                    .await
                    .map_err(Error::Other)?;
            }
        }
        Ok(())
    }

    /// 读取上次合并时刻；无记录/解析失败按 EPOCH 处理（首次全量合并）。
    async fn read_watermark(&self, rc: &RuntimeContext) -> String {
        let value = self
            .workspace
            .read_managed_workspace_file_utf8(rc, CONSOLIDATION_STATE_FILE)
            .await;
        if value.trim().is_empty() {
            "1970-01-01T00:00:00Z".to_string()
        } else {
            value.trim().to_string()
        }
    }

    /// 读取自 `watermark`（ISO-8601 字符串比较语义：同格式下字典序即时间序）
    /// 之后修改的每日文件，按文件名排序拼接为 `### <name>\n<content>` 段落。
    async fn read_daily_entries(&self, rc: &RuntimeContext, watermark: &str) -> String {
        let Some(fs) = self.workspace.filesystem() else {
            return String::new();
        };
        let matches = match fs.glob(rc, "*.md", MEMORY_DIR).await {
            Ok(matches) => matches,
            Err(_) => return String::new(),
        };
        let mut eligible: Vec<&crate::workspace::FileInfo> = matches
            .iter()
            .filter(|fi| !fi.is_directory)
            .filter(|fi| {
                let name = file_name(&fi.path);
                name != ".consolidation_state" && name != "archive" && name.ends_with(".md")
            })
            .filter(|fi| is_modified_after(fi.modified_at, watermark))
            .collect();
        eligible.sort_by(|a, b| file_name(&a.path).cmp(file_name(&b.path)));

        let mut sb = String::new();
        for fi in eligible {
            // glob 契约返回相对 cwd（memory/）的路径，读回时拼回目录前缀。
            let rel = format!("{}/{}", MEMORY_DIR, fi.path.trim().trim_start_matches('/'));
            let content = self
                .workspace
                .read_managed_workspace_file_utf8(rc, &rel)
                .await;
            if !content.trim().is_empty() {
                sb.push_str(&format!("### {}\n", file_name(&fi.path)));
                sb.push_str(content.trim());
                sb.push_str("\n\n");
            }
        }
        sb
    }
}

/// 取路径最后一段（对齐 Java `fileName`）。
fn file_name(path: &str) -> &str {
    let stripped = path.strip_suffix('/').unwrap_or(path);
    match stripped.rfind('/') {
        Some(idx) => &stripped[idx + 1..],
        None => stripped,
    }
}

/// mtime 过滤：未知/解析失败一律包含（宁可多读，不丢条目）。
///
/// watermark 与 modified_at 都是 ISO-8601 UTC 字符串（同格式下字典序即
/// 时间序），直接比较；modified_at 是 epoch 毫秒，转成同格式再比。
fn is_modified_after(modified_at: Option<i64>, watermark: &str) -> bool {
    let Some(millis) = modified_at else {
        return true;
    };
    let modified_iso = millis_to_iso8601(millis);
    modified_iso.as_str() > watermark
}

/// epoch 毫秒 → ISO-8601 UTC（毫秒精度截断到秒，与 watermark 写入格式一致）。
pub(crate) fn millis_to_iso8601(millis: i64) -> String {
    let secs = millis.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let (h, min, s) = (
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    );
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z")
}

/// 把模板中的两个 `%d` 依次替换为 `first`、`second`（对齐 Java `String.format`）。
fn format_prompt_two_ints(template: &str, first: usize, second: usize) -> Result<String> {
    MemoryConfig::validate_consolidation_prompt(template)?;
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    for value in [first, second] {
        match rest.find("%d") {
            Some(idx) => {
                out.push_str(&rest[..idx]);
                out.push_str(&value.to_string());
                rest = &rest[idx + 2..];
            }
            None => {
                out.push_str(rest);
                return Ok(out);
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::InMemoryFilesystem;
    use agentscope_core::message::ToolResultState;
    use agentscope_core::model::ChatResponse;
    use std::sync::Mutex;

    /// 固定响应序列的 Mock 模型（记录收到的请求供断言）。
    struct MockModel {
        responses: Mutex<Vec<ChatResponse>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    impl MockModel {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<ChatRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Model for MockModel {
        async fn call(&self, request: ChatRequest) -> Result<ChatResponse> {
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| Error::Model("no more mock responses".into()))
        }
    }

    fn memory_workspace(files: Vec<(&str, &str)>) -> Arc<WorkspaceManager> {
        let fs: Arc<dyn crate::workspace::Filesystem> = Arc::new(InMemoryFilesystem::with_files(
            files
                .into_iter()
                .map(|(p, c)| (p.to_string(), c.as_bytes().to_vec())),
        ));
        // 根用进程唯一 temp 路径：write_knowledge_entry 走 std::fs 直写（不经过
        // filesystem 层），"test-ws" 相对根会把知识残留落进仓库目录。
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "agentscope-memws-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        Arc::new(WorkspaceManager::with_filesystem(root, fs))
    }

    // ---------- MemoryConfig ----------

    #[test]
    fn consolidation_prompt_validation() {
        assert!(MemoryConfig::validate_consolidation_prompt("a %d b %d c").is_ok());
        assert!(MemoryConfig::validate_consolidation_prompt("no placeholder").is_err());
        assert!(MemoryConfig::validate_consolidation_prompt("one %d only").is_err());
        assert!(MemoryConfig::validate_consolidation_prompt("three %d %d %d").is_err());
    }

    #[test]
    fn throttled_zero_gap_normalizes_to_always() {
        assert_eq!(
            FlushTrigger::throttled(Duration::ZERO).unwrap(),
            FlushTrigger::Always
        );
        assert_eq!(
            FlushTrigger::throttled(Duration::from_secs(5)).unwrap(),
            FlushTrigger::Throttled(Duration::from_secs(5))
        );
    }

    #[test]
    fn default_config_is_valid() {
        MemoryConfig::validate_consolidation_prompt(DEFAULT_CONSOLIDATION_PROMPT).unwrap();
    }

    // ---------- format_prompt_two_ints ----------

    #[test]
    fn prompt_placeholder_filling() {
        let filled =
            format_prompt_two_ints("budget %d tokens / %d chars", 4000, 16000).unwrap();
        assert_eq!(filled, "budget 4000 tokens / 16000 chars");
        // 占位符数量不对时报错。
        assert!(format_prompt_two_ints("no slots", 1, 2).is_err());
    }

    // ---------- serialize_messages ----------

    #[test]
    fn serialize_skips_system_and_internal_context() {
        let msgs = vec![
            Msg::system("sys", "system prompt"),
            Msg::user("user", "hello world"),
            Msg::user("ctx", "<session_context>internal</session_context>"),
            Msg::assistant(
                COMPACTION_SUMMARY_MSG_NAME,
                vec![ContentBlock::Text {
                    text: "compacted summary".into(),
                }],
            ),
            Msg::user("user2", "second question"),
        ];
        let text = serialize_messages(&msgs);
        assert!(!text.contains("system prompt"));
        assert!(!text.contains("session_context"));
        assert!(!text.contains("compacted summary"));
        assert!(text.contains("hello world"));
        assert!(text.contains("second question"));
        assert!(text.starts_with("[User]:"));
    }

    #[test]
    fn serialize_truncates_tool_payloads() {
        let long_input = "x".repeat(800);
        let long_output = "y".repeat(2000);
        let msgs = vec![Msg {
            id: "m1".into(),
            name: "assistant".into(),
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "search".into(),
                    input: serde_json::json!({"q": long_input}),
                    state: None,
                    content: None,
                },
                ContentBlock::ToolResult {
                    id: "call-1".into(),
                    name: "search".into(),
                    output: vec![ContentBlock::Text {
                        text: long_output,
                    }],
                    state: ToolResultState::Success,
                    execution_details: None,
                },
            ],
            metadata: None,
            timestamp: None,
            usage: None,
            generate_reason: None,
        }];
        let text = serialize_messages(&msgs);
        assert!(text.contains("[tool_call: search("));
        assert!(!text.contains(&"x".repeat(501)));
        assert!(text.contains("...(truncated)"));
        assert!(!text.contains(&"y".repeat(1001)));
    }

    // ---------- MemoryFlushManager ----------

    #[tokio::test]
    async fn flush_writes_daily_ledger() {
        let ws = memory_workspace(vec![("MEMORY.md", "# Existing memory\n- known fact")]);
        let model = MockModel::new(vec![ChatResponse::from_text(
            "- new fact from conversation",
        )]);
        let manager = MemoryFlushManager::new(Arc::clone(&ws), model.clone());
        let rc = RuntimeContext::new();
        let msgs = vec![Msg::user("user", "tell me something new")];
        manager.flush_memories(&rc, &msgs).await.unwrap();

        let today = today_iso_date();
        let daily = ws
            .read_managed_workspace_file_utf8(&rc, &format!("{MEMORY_DIR}/{today}.md"))
            .await;
        assert!(daily.contains("## Memory Flush —"));
        assert!(daily.contains("- new fact from conversation"));
        // MEMORY.md 不被 flush 触碰。
        assert_eq!(
            ws.read_managed_workspace_file_utf8(&rc, MEMORY_MD).await,
            "# Existing memory\n- known fact"
        );
        // 抽取请求带上了既有记忆作为只读上下文。
        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        let prompt_text = requests[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prompt_text.contains("known fact"));
    }

    #[tokio::test]
    async fn flush_no_reply_is_noop() {
        let ws = memory_workspace(vec![]);
        let model = MockModel::new(vec![ChatResponse::from_text("NO_REPLY")]);
        let manager = MemoryFlushManager::new(Arc::clone(&ws), model);
        let rc = RuntimeContext::new();
        manager
            .flush_memories(&rc, &[Msg::user("user", "hi")])
            .await
            .unwrap();
        let today = today_iso_date();
        let daily = ws
            .read_managed_workspace_file_utf8(&rc, &format!("{MEMORY_DIR}/{today}.md"))
            .await;
        assert!(daily.trim().is_empty());
    }

    #[tokio::test]
    async fn flush_empty_conversation_is_noop() {
        let ws = memory_workspace(vec![]);
        let model = MockModel::new(vec![]);
        let manager = MemoryFlushManager::new(Arc::clone(&ws), model);
        let rc = RuntimeContext::new();
        // 只有 SYSTEM 消息 → 序列化为空 → 不调模型。
        manager
            .flush_memories(&rc, &[Msg::system("sys", "only system")])
            .await
            .unwrap();
        // MockModel 无响应：若被调用会报错，这里不报错即未调用。
    }

    // ---------- MemoryConsolidator ----------

    #[tokio::test]
    async fn consolidate_merges_and_sets_watermark() {
        let ws = memory_workspace(vec![(
            "memory/2026-01-01.md",
            "- daily fact one\n- daily fact two",
        )]);
        let model = MockModel::new(vec![ChatResponse::from_text(
            "# MEMORY\n- merged durable fact",
        )]);
        let consolidator = MemoryConsolidator::new(Arc::clone(&ws), model.clone());
        let rc = RuntimeContext::new();
        consolidator.consolidate(&rc).await.unwrap();

        assert_eq!(
            ws.read_managed_workspace_file_utf8(&rc, MEMORY_MD).await,
            "# MEMORY\n- merged durable fact"
        );
        let watermark = ws
            .read_managed_workspace_file_utf8(&rc, CONSOLIDATION_STATE_FILE)
            .await;
        assert!(!watermark.trim().is_empty());
        assert!(watermark.contains("T"));
        // 合并请求带上了当前 MEMORY.md（空 → "(empty)"）与每日条目。
        let requests = model.requests();
        let prompt_text = requests[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prompt_text.contains("(empty)"));
        assert!(prompt_text.contains("daily fact one"));
    }

    #[tokio::test]
    async fn consolidate_skips_when_no_daily_entries() {
        let ws = memory_workspace(vec![("MEMORY.md", "# Existing")]);
        let model = MockModel::new(vec![]);
        let consolidator = MemoryConsolidator::new(Arc::clone(&ws), model);
        let rc = RuntimeContext::new();
        consolidator.consolidate(&rc).await.unwrap();
        // 无新条目：MEMORY.md 不被改写，模型未被调用。
        assert_eq!(
            ws.read_managed_workspace_file_utf8(&rc, MEMORY_MD).await,
            "# Existing"
        );
    }

    #[tokio::test]
    async fn consolidate_ignores_non_daily_files() {
        // .consolidation_state 与 archive/ 不算每日条目。
        let ws = memory_workspace(vec![(
            "memory/.consolidation_state",
            "2026-01-01T00:00:00Z",
        )]);
        let model = MockModel::new(vec![]);
        let consolidator = MemoryConsolidator::new(Arc::clone(&ws), model);
        let rc = RuntimeContext::new();
        consolidator.consolidate(&rc).await.unwrap();
        // 只有状态文件 → 无新条目 → no-op。
        assert!(
            ws.read_managed_workspace_file_utf8(&rc, MEMORY_MD)
                .await
                .trim()
                .is_empty()
        );
    }

    // ---------- 审核分流（阶段 B：类型 × 作用域） ----------

    #[test]
    fn parse_review_sections_extracts_three_scopes() {
        let text = "<GLOBAL_MEMORY>\n- 先探测通道再推送\n</GLOBAL_MEMORY>\n\n<USER_PROFILE>\n- 🔒 密钥不落盘\n- 用户偏好简洁汇报\n</USER_PROFILE>\n\n<PROJECT_MEMORY>\n- ox-idea 不在 rust-analyzer 范围\n</PROJECT_MEMORY>";
        let s = parse_review_sections(text);
        assert_eq!(s.global.as_deref(), Some("- 先探测通道再推送"));
        let user = s.user.as_deref().unwrap();
        assert!(user.contains("🔒 密钥不落盘"), "🔒 标记应保留: {user}");
        assert!(user.contains("简洁汇报"));
        assert_eq!(s.project.as_deref(), Some("- ox-idea 不在 rust-analyzer 范围"));
    }

    #[test]
    fn parse_review_sections_bare_output_falls_back_to_project() {
        // 模型不守协议的裸输出 → 全部归项目段（回落安全，宁多勿丢）。
        let s = parse_review_sections("- 裸输出没有标签");
        assert_eq!(s.project.as_deref(), Some("- 裸输出没有标签"));
        assert!(s.global.is_none() && s.user.is_none());
    }

    #[test]
    fn parse_review_sections_no_reply_is_empty() {
        assert!(parse_review_sections("NO_REPLY").is_empty());
        assert!(parse_review_sections("   \n").is_empty());
    }

    #[test]
    fn parse_review_sections_unterminated_tag_keeps_body() {
        // 未闭合标签的段体保留；标签外文本回落 project。
        let s = parse_review_sections("前置文本\n<USER_PROFILE>\n- 偏好条目");
        assert!(s.user.as_deref().unwrap().contains("偏好条目"));
        assert!(s.project.as_deref().unwrap().contains("前置文本"));
    }

    #[test]
    fn parse_review_sections_knowledge_entries_parsed() {
        let text = "<KNOWLEDGE>\nTOPIC: build-verification\nCONTENT: 构建验证命令链与退出码约定\n\nTOPIC: Domain Terms\nCONTENT: rustfmt 用 style edition 2024\n</KNOWLEDGE>";
        let s = parse_review_sections(text);
        assert_eq!(s.knowledge.len(), 2, "两条知识: {:?}", s.knowledge);
        assert_eq!(s.knowledge[0].topic, "build-verification");
        assert!(s.knowledge[0].content.contains("退出码约定"));
        assert_eq!(s.knowledge[1].topic, "Domain Terms");
        assert!(s.knowledge[1].content.contains("style edition 2024"));
    }

    #[test]
    fn parse_review_sections_knowledge_without_content_prefix_keeps_lines() {
        // 无 CONTENT: 前缀的正文行同样收进 content；空 topic/空正文剔除。
        let text = "<KNOWLEDGE>\nTOPIC: workflow\n第一步先看现场\n第二步再动手\n\nTOPIC:   \nCONTENT: 空主题丢弃\n</KNOWLEDGE>";
        let s = parse_review_sections(text);
        assert_eq!(s.knowledge.len(), 1, "空 topic 剔除: {:?}", s.knowledge);
        assert_eq!(s.knowledge[0].topic, "workflow");
        assert!(s.knowledge[0].content.contains("第一步"), "{:?}", s.knowledge[0]);
        assert!(s.knowledge[0].content.contains("第二步"));
    }

    #[test]
    fn blackboard_candidates_pulls_conclusions_and_findings() {
        let dir = std::env::temp_dir().join(format!(
            "agentscope-membb-{}-blackboard-candidates",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blackboard.json");
        let _ = std::fs::remove_file(&path);
        let store = crate::blackboard::BlackboardStore::new(&path);
        store.append("note", "a", "过程性 note").unwrap();
        store.append("conclusion", "a", "结论甲").unwrap();
        store.append("risk", "a", "风险条目").unwrap();
        store.append("finding", "b", "发现乙").unwrap();
        let out = blackboard_candidates(&store, 20).unwrap();
        assert!(out.contains("结论甲"), "{out}");
        assert!(out.contains("发现乙"), "{out}");
        assert!(!out.contains("过程性 note"), "note 不进候选: {out}");
        assert!(!out.contains("风险条目"), "risk 不进候选: {out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sanitize_knowledge_topic_folds_illegal_chars() {
        assert_eq!(sanitize_knowledge_topic("Build Verification!"), "build-verification");
        // 中文与非 [a-z0-9-] 字符折叠为 -，去首尾 - 后为空 → misc。
        assert_eq!(sanitize_knowledge_topic("领域 术语"), "misc");
        assert_eq!(sanitize_knowledge_topic(""), "misc");
        assert_eq!(sanitize_knowledge_topic("--x--"), "x");
        assert_eq!(sanitize_knowledge_topic("a_b.c"), "a-b-c");
    }

    #[test]
    fn knowledge_entry_write_appends_and_rebuilds_index() {
        // write_knowledge_entry 的 root 语义 = workspace root（内部 join knowledge/）。
        let dir = std::env::temp_dir().join(format!(
            "agentscope-membb-{}-knowledge",
            std::process::id()
        ));
        let knowledge = dir.join("knowledge");
        std::fs::create_dir_all(&knowledge).unwrap();
        write_knowledge_entry(&dir, "Build Verification", "第一次条目").unwrap();
        write_knowledge_entry(&dir, "build-verification", "第二次条目").unwrap();
        write_knowledge_entry(&dir, "domain", "领域知识条目").unwrap();
        let file = std::fs::read_to_string(knowledge.join("build-verification.md")).unwrap();
        assert!(
            file.contains("第一次条目") && file.contains("第二次条目"),
            "同 topic 应追加到同一文件: {file}"
        );
        assert!(file.contains("## "), "条目应带日期头: {file}");
        let index = std::fs::read_to_string(knowledge.join("_index.md")).unwrap();
        assert!(
            index.contains("build-verification") && index.contains("domain"),
            "索引两行: {index}"
        );
        assert!(index.contains("第一次条目"), "索引摘要取首条目: {index}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn consolidate_routes_review_sections_to_global_and_project() {
        let ws = memory_workspace(vec![
            ("MEMORY.md", "# Existing"),
            ("memory/2026-01-01.md", "- 项目决策：rustfmt 用 style edition 2024"),
        ]);
        let user_ws = memory_workspace(vec![]);
        let review = MockModel::new(vec![ChatResponse::from_text(
            "<GLOBAL_MEMORY>\n- 方法论：cargo test 单 crate 跑\n</GLOBAL_MEMORY>\n\n<USER_PROFILE>\n- 用户偏好简洁汇报\n</USER_PROFILE>\n\n<PROJECT_MEMORY>\n- 项目决策：rustfmt 用 style edition 2024\n</PROJECT_MEMORY>",
        )]);
        let merge = MockModel::new(vec![ChatResponse::from_text(
            "# Existing\n- 项目决策：rustfmt 用 style edition 2024",
        )]);
        let consolidator = MemoryConsolidator::with_review(
            Arc::clone(&ws),
            merge,
            Some(review),
            DEFAULT_CONSOLIDATION_PROMPT.to_string(),
            4_000,
        )
        .with_user_workspace(Arc::clone(&user_ws));
        let rc = RuntimeContext::new();
        consolidator.consolidate(&rc).await.unwrap();
        // 全局层两文件各收一段。
        assert!(
            user_ws
                .read_managed_workspace_file_utf8(&rc, "MEMORY.md")
                .await
                .contains("cargo test 单 crate"),
            "global 段应写入全局 MEMORY.md"
        );
        assert!(
            user_ws
                .read_managed_workspace_file_utf8(&rc, "USER.md")
                .await
                .contains("简洁汇报"),
            "user 段应写入 USER.md"
        );
        // 项目层走合并流。
        let project_md = ws.read_managed_workspace_file_utf8(&rc, MEMORY_MD).await;
        assert!(
            project_md.contains("项目决策：rustfmt"),
            "项目层应走合并流: [{project_md}]"
        );
    }

    #[tokio::test]
    async fn consolidate_routes_knowledge_to_project_archive() {
        let ws = memory_workspace(vec![
            ("MEMORY.md", "# Existing"),
            ("memory/2026-01-01.md", "- 台账条目"),
        ]);
        let review = MockModel::new(vec![ChatResponse::from_text(
            "<KNOWLEDGE>\nTOPIC: build-verification\nCONTENT: 构建验证先 cargo test 单 crate 再全量\n</KNOWLEDGE>",
        )]);
        let merge = MockModel::new(vec![ChatResponse::from_text("# Existing\n- 台账条目")]);
        let consolidator = MemoryConsolidator::with_review(
            Arc::clone(&ws),
            merge,
            Some(review),
            DEFAULT_CONSOLIDATION_PROMPT.to_string(),
            4_000,
        );
        let rc = RuntimeContext::new();
        consolidator.consolidate(&rc).await.unwrap();
        let entry = std::fs::read_to_string(ws.root().join("knowledge/build-verification.md"))
            .expect("知识文件应落盘");
        assert!(entry.contains("构建验证"), "条目正文: {entry}");
        assert!(entry.contains("## "), "条目应带日期头: {entry}");
        let index = std::fs::read_to_string(ws.root().join("knowledge/_index.md"))
            .expect("_index 应重建");
        assert!(index.contains("build-verification"), "_index 应含主题: {index}");
    }

    #[tokio::test]
    async fn consolidate_without_user_workspace_falls_back_to_project() {
        let ws = memory_workspace(vec![
            ("MEMORY.md", "# Existing"),
            ("memory/2026-01-01.md", "- 台账条目"),
        ]);
        let review = MockModel::new(vec![ChatResponse::from_text(
            "<GLOBAL_MEMORY>\n- 全局方法论条目\n</GLOBAL_MEMORY>",
        )]);
        let merge = MockModel::new(vec![ChatResponse::from_text("# Existing\n- 全局方法论条目")]);
        let consolidator = MemoryConsolidator::with_review(
            Arc::clone(&ws),
            merge,
            Some(review),
            DEFAULT_CONSOLIDATION_PROMPT.to_string(),
            4_000,
        );
        let rc = RuntimeContext::new();
        consolidator.consolidate(&rc).await.unwrap();
        // 未挂全局层：global 段回落进项目合并流（宁多勿丢），不丢失。
        assert!(
            ws.read_managed_workspace_file_utf8(&rc, MEMORY_MD)
                .await
                .contains("全局方法论条目")
        );
    }

    #[tokio::test]
    async fn consolidate_no_reply_keeps_memory_and_advances_watermark() {
        let ws = memory_workspace(vec![
            ("MEMORY.md", "# Existing"),
            ("memory/2026-01-01.md", "- 噪声条目"),
        ]);
        let review = MockModel::new(vec![ChatResponse::from_text("NO_REPLY")]);
        let merge = MockModel::new(vec![]); // 队列空 = 不应被调用（被调用即 Err）
        let consolidator = MemoryConsolidator::with_review(
            Arc::clone(&ws),
            merge,
            Some(review),
            DEFAULT_CONSOLIDATION_PROMPT.to_string(),
            4_000,
        );
        let rc = RuntimeContext::new();
        consolidator.consolidate(&rc).await.unwrap();
        // 全部否决：MEMORY.md 不动，watermark 照推进（误杀可人工捞回）。
        assert_eq!(
            ws.read_managed_workspace_file_utf8(&rc, MEMORY_MD).await,
            "# Existing"
        );
        assert!(
            !ws.read_managed_workspace_file_utf8(&rc, CONSOLIDATION_STATE_FILE)
                .await
                .trim()
                .is_empty()
        );
    }

    // ---------- MemoryBackgroundTasks ----------

    #[test]
    fn background_tasks_quiescence() {
        assert!(MemoryBackgroundTasks::await_quiescence(Duration::from_millis(50)));
        MemoryBackgroundTasks::begin();
        MemoryBackgroundTasks::begin();
        assert_eq!(MemoryBackgroundTasks::in_flight(), 2);
        MemoryBackgroundTasks::end();
        MemoryBackgroundTasks::end();
        // 归零后等待立即返回 true。
        assert!(MemoryBackgroundTasks::await_quiescence(Duration::from_secs(1)));
        // 多余的 end 不应把计数打成负数。
        MemoryBackgroundTasks::end();
        assert_eq!(MemoryBackgroundTasks::in_flight(), 0);
    }

    // ---------- 时间工具 ----------

    #[test]
    fn today_shape_and_millis_conversion() {
        let today = today_iso_date();
        assert_eq!(today.len(), 10);
        assert_eq!(&today[4..5], "-");
        assert_eq!(&today[7..8], "-");
        // 已知时刻：2026-01-01T00:00:00Z = 1767225600_000 ms。
        assert_eq!(millis_to_iso8601(1_767_225_600_000), "2026-01-01T00:00:00Z");
        assert_eq!(millis_to_iso8601(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn file_name_extracts_last_segment() {
        assert_eq!(file_name("memory/2026-01-01.md"), "2026-01-01.md");
        assert_eq!(file_name("MEMORY.md"), "MEMORY.md");
        assert_eq!(file_name("memory/"), "memory");
    }
}
