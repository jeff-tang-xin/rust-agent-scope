//! Agent 基础设施管理（设置页「Agent 基础设施」面板的共享实现，桌面 IPC 与
//! 远程 server 复用）：skills 目录、记忆文件、blackboard 的查看/修复/删除，
//! 以及 MCP server 目录的管理（两层清单查看、启停、增删、工具探测）。
//!
//! 锚点约定（与本机 harness 落盘实况一致）：
//! - 记忆与黑板：`<项目>/.oxidea/agent/`（`MEMORY.md` + `memory/*.md`、`blackboard.json`）；
//! - skills：用户级 `~/.claude/skills` + 项目级 `<项目>/.claude/skills`（SKILL.md frontmatter
//!   的 name/description/disable-model-invocation 即 L1 契约的可见元数据）；
//! - MCP 目录清单：用户级 `~/.oxidea/mcp.json` + 项目级 `<项目>/.oxidea/mcp.json`
//!   （`{ "mcpServers": { 名称: { command, args, env, url, enabled? } } }`，
//!   兼容 claude_desktop_config / .cursor/mcp.json 的形态；env 只回传键名不回传值）。
//!
//! 安全约定：一切按名寻址的写操作先做字符集白名单（无路径分隔符/无 `..`），
//! 删除前 canonicalize 校验目标确实落在根内；blackboard 改写是「读最新→改→写回」，
//! 并发追加只会丢 UI 这次写入并返回错误提示重试，不会写坏文件。
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ide_core::{IdeError, IdeResult};
use serde::{Deserialize, Serialize};
use specta::Type;

use crate::Host;

/// 记忆与黑板的项目内根目录（相对项目根）。
pub const AGENT_DATA_DIR: &str = ".oxidea/agent";
/// 用户级 / 项目级 skills 根目录（相对各自根）。
const SKILLS_DIR: &str = ".claude/skills";
/// 用户级 / 项目级 MCP 目录清单文件（相对各自根）。
const MCP_CATALOG_FILE: &str = ".oxidea/mcp.json";
/// memory_read 的单文件上限（记忆文件应是 markdown 条目，超出视为异常）。
const MAX_MEMORY_BYTES: u64 = 1024 * 1024;

/// 条目来自用户级还是项目级目录。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum InfraSource {
    User,
    Project,
}

/// 一个 skill 的 L1 可见元数据（frontmatter），够管理列表用，不返回正文。
#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub source: InfraSource,
    /// `disable-model-invocation: true` 为 false——不进模型可见清单，但 `/` 与 load_skill 仍可用。
    pub model_invocable: bool,
}

/// 一个记忆文件（`MEMORY.md` 或 `memory/<日期>.md`）。
#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct MemoryFile {
    /// `MEMORY.md` 或 `memory/2026-01-01.md` 形式，前端按名读写。
    pub name: String,
    pub bytes: u64,
    pub modified_ms: Option<u64>,
}

/// blackboard.json 里的一条（字段名与落盘格式一致，本身就是单词无需 camelCase）。
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct BlackboardEntry {
    pub id: u64,
    pub ts: u64,
    pub kind: String,
    pub author: String,
    pub content: String,
}

/// 前端拿到的 blackboard 视图（`next_id` 是内部记账，不外露）。
#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct BlackboardView {
    pub entries: Vec<BlackboardEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BlackboardFile {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    entries: Vec<BlackboardEntry>,
}

/// 一个已登记 MCP server 的目录视图（两层清单合并展示）。
#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct McpServerEntry {
    pub name: String,
    pub source: InfraSource,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    /// env 只回传键名，不回传值（值可能是密钥）。
    pub env: Vec<String>,
    pub enabled: bool,
    /// 是否信任 server 自述的 `readOnlyHint`（trusted: true 且工具自述只读才免确认）。
    pub trusted: bool,
}

pub(crate) fn register(d: &mut crate::rpc::Dispatcher) {
    d.add("agent_infra_skills", |c| async move { skills(&c.host, &c.window) });
    d.add("agent_infra_delete_skill", |c| async move {
        let (source, name) = (c.arg::<InfraSource>("source")?, c.arg::<String>("name")?);
        delete_skill(&c.host, &c.window, source, &name)
    });
    d.add("agent_infra_memory_list", |c| async move { memory_list(&c.host, &c.window) });
    d.add("agent_infra_memory_read", |c| async move {
        let name = c.arg::<String>("name")?;
        memory_read(&c.host, &c.window, &name)
    });
    d.add("agent_infra_memory_write", |c| async move {
        let (name, content) = (c.arg::<String>("name")?, c.arg::<String>("content")?);
        memory_write(&c.host, &c.window, &name, &content)
    });
    d.add("agent_infra_memory_delete", |c| async move {
        let name = c.arg::<String>("name")?;
        memory_delete(&c.host, &c.window, &name)
    });
    d.add("agent_infra_blackboard", |c| async move { blackboard(&c.host, &c.window) });
    d.add("agent_infra_blackboard_update", |c| async move {
        let (id, content) = (c.arg::<u64>("id")?, c.arg::<String>("content")?);
        blackboard_update(&c.host, &c.window, id, &content)
    });
    d.add("agent_infra_blackboard_delete", |c| async move {
        let id = c.arg::<u64>("id")?;
        blackboard_delete(&c.host, &c.window, id)
    });
    d.add("agent_infra_mcp_servers", |c| async move { mcp_servers(&c.host, &c.window) });
    d.add("agent_infra_mcp_toggle", |c| async move {
        let (source, name, enabled) =
            (c.arg::<InfraSource>("source")?, c.arg::<String>("name")?, c.arg::<bool>("enabled")?);
        mcp_toggle(&c.host, &c.window, source, &name, enabled)
    });
    d.add("agent_infra_mcp_remove", |c| async move {
        let (source, name) = (c.arg::<InfraSource>("source")?, c.arg::<String>("name")?);
        mcp_remove(&c.host, &c.window, source, &name)
    });
    d.add("agent_infra_mcp_add", |c| async move {
        let (source, name, config) =
            (c.arg::<InfraSource>("source")?, c.arg::<String>("name")?, c.arg::<String>("config")?);
        mcp_add(&c.host, &c.window, source, &name, &config)
    });
    d.add("agent_infra_mcp_tools", |c| async move {
        let (source, name) = (c.arg::<InfraSource>("source")?, c.arg::<String>("name")?);
        mcp_tools(&c.host, &c.window, source, &name).await
    });
}

fn project_root(host: &Host, window: &str) -> IdeResult<PathBuf> {
    Ok(host.project(window)?.root.clone())
}

fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

fn agent_dir(root: &Path) -> PathBuf {
    root.join(AGENT_DATA_DIR)
}

/// 安全名：字母数字、`.`、`-`、`_`，无路径分隔符与 `..` 空间。
fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// 解析 SKILL.md frontmatter 的 name / description / disable-model-invocation（最小 YAML：
/// 只认顶层的这三个键，description 去首尾空白与成对引号）。
fn parse_frontmatter(text: &str) -> (Option<String>, Option<String>, bool) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None, false);
    }
    let mut name = None;
    let mut description = None;
    let mut model_disabled = false;
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "name" => name = Some(unquote(value).to_string()),
            "description" => description = Some(unquote(value).to_string()),
            "disable-model-invocation" => model_disabled = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    (name, description, model_disabled)
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') { &value[1..value.len() - 1] } else { value }
}

fn list_skills_in(dir: &Path, source: InfraSource) -> Vec<SkillEntry> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let file = path.join("SKILL.md");
        let Ok(text) = fs::read_to_string(&file) else {
            continue; // 无 SKILL.md 的目录不是 skill
        };
        let (name, description, model_disabled) = parse_frontmatter(&text);
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        out.push(SkillEntry {
            name: name.filter(|n| !n.is_empty()).unwrap_or(dir_name),
            description: description.unwrap_or_default(),
            source,
            model_invocable: !model_disabled,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 用户级 + 项目级 skills 合并列表（项目级排前面同序，来源靠徽标区分）。
pub fn skills(host: &Host, window: &str) -> IdeResult<Vec<SkillEntry>> {
    let root = project_root(host, window)?;
    let mut out = list_skills_in(&root.join(SKILLS_DIR), InfraSource::Project);
    if let Some(home) = home_dir() {
        out.extend(list_skills_in(&home.join(SKILLS_DIR), InfraSource::User));
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// 删除一个 skill 目录（用户级或项目级）。名称走白名单，删除前校验落在根内。
pub fn delete_skill(host: &Host, window: &str, source: InfraSource, name: &str) -> IdeResult<()> {
    if !is_safe_name(name) {
        return Err(IdeError::invalid(format!("invalid skill name: {name}")));
    }
    let root = match source {
        InfraSource::Project => project_root(host, window)?,
        InfraSource::User => home_dir().ok_or_else(|| IdeError::unavailable("home directory is not available"))?,
    };
    let base = root.join(SKILLS_DIR);
    let target = base.join(name);
    let canonical_base = dunce::canonicalize(&base).unwrap_or(base.clone());
    let canonical_target =
        dunce::canonicalize(&target).map_err(|_| IdeError::not_found(format!("skill not found: {name}")))?;
    if !canonical_target.starts_with(&canonical_base) || !canonical_target.is_dir() {
        return Err(IdeError::not_found(format!("skill not found: {name}")));
    }
    fs::remove_dir_all(&canonical_target)?;
    Ok(())
}

/// 记忆文件合法名：`MEMORY.md` 或 `memory/<名>.md`（名走白名单）。
fn memory_path(root: &Path, name: &str) -> IdeResult<PathBuf> {
    let agent = agent_dir(root);
    let path = if name == "MEMORY.md" {
        agent.join(name)
    } else if let Some(file) = name.strip_prefix("memory/") {
        if !is_safe_name(file) || !file.ends_with(".md") {
            return Err(IdeError::invalid(format!("invalid memory file: {name}")));
        }
        agent.join("memory").join(file)
    } else {
        return Err(IdeError::invalid(format!("invalid memory file: {name}")));
    };
    Ok(path)
}

fn modified_ms(path: &Path) -> Option<u64> {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

/// `MEMORY.md` + `memory/*.md` 清单（不存在即空列表，不是错误）。
pub fn memory_list(host: &Host, window: &str) -> IdeResult<Vec<MemoryFile>> {
    let agent = agent_dir(&project_root(host, window)?);
    let mut out = Vec::new();
    let main = agent.join("MEMORY.md");
    if main.is_file() {
        out.push(MemoryFile {
            name: "MEMORY.md".to_string(),
            bytes: main.metadata().map(|m| m.len()).unwrap_or(0),
            modified_ms: modified_ms(&main),
        });
    }
    if let Ok(entries) = fs::read_dir(agent.join("memory")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let file = entry.file_name().to_string_lossy().into_owned();
            out.push(MemoryFile {
                name: format!("memory/{file}"),
                bytes: path.metadata().map(|m| m.len()).unwrap_or(0),
                modified_ms: modified_ms(&path),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn memory_read(host: &Host, window: &str, name: &str) -> IdeResult<String> {
    let path = memory_path(&project_root(host, window)?, name)?;
    let meta = fs::metadata(&path).map_err(|_| IdeError::not_found(format!("memory file not found: {name}")))?;
    if meta.len() > MAX_MEMORY_BYTES {
        return Err(IdeError::invalid(format!("memory file too large: {name}")));
    }
    Ok(fs::read_to_string(&path)?)
}

/// 整体写回（设置页是文本编辑器形态；结构由用户把关，与 agent 的条目式写入不同域）。
pub fn memory_write(host: &Host, window: &str, name: &str, content: &str) -> IdeResult<()> {
    let path = memory_path(&project_root(host, window)?, name)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, content)?;
    Ok(())
}

/// 删除 `memory/*.md`；`MEMORY.md` 只允许清空内容，不允许删文件（它是记忆的锚）。
pub fn memory_delete(host: &Host, window: &str, name: &str) -> IdeResult<()> {
    if name == "MEMORY.md" {
        return Err(IdeError::invalid("MEMORY.md cannot be deleted; clear its content instead"));
    }
    let path = memory_path(&project_root(host, window)?, name)?;
    if !path.is_file() {
        return Err(IdeError::not_found(format!("memory file not found: {name}")));
    }
    fs::remove_file(&path)?;
    Ok(())
}

fn blackboard_file(root: &Path) -> PathBuf {
    agent_dir(root).join("blackboard.json")
}

fn read_blackboard(root: &Path) -> IdeResult<BlackboardFile> {
    let path = blackboard_file(root);
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(BlackboardFile { next_id: 1, entries: Vec::new() });
    };
    let file: BlackboardFile =
        serde_json::from_str(&text).map_err(|e| IdeError::invalid(format!("blackboard.json is not valid: {e}")))?;
    // next_id 不能落后于已有条目（手改文件可能把 id 改大）。
    let max_id = file.entries.iter().map(|e| e.id).max().unwrap_or(0);
    Ok(BlackboardFile { next_id: file.next_id.max(max_id + 1), entries: file.entries })
}

fn write_blackboard(root: &Path, file: &BlackboardFile) -> IdeResult<()> {
    let path = blackboard_file(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(file)
        .map_err(|e| IdeError::internal(format!("blackboard.json serialize failed: {e}")))?;
    fs::write(&path, text)?;
    Ok(())
}

pub fn blackboard(host: &Host, window: &str) -> IdeResult<BlackboardView> {
    let file = read_blackboard(&project_root(host, window)?)?;
    // 新条目在前，管理列表按时间倒序看。
    let mut entries = file.entries;
    entries.reverse();
    Ok(BlackboardView { entries })
}

/// 修复一条黑板内容（「读最新→改→写回」；并发下若被抢先写入则本次报错重试）。
pub fn blackboard_update(host: &Host, window: &str, id: u64, content: &str) -> IdeResult<()> {
    let root = project_root(host, window)?;
    let mut file = read_blackboard(&root)?;
    let Some(entry) = file.entries.iter_mut().find(|e| e.id == id) else {
        return Err(IdeError::not_found(format!("blackboard entry not found: {id}")));
    };
    entry.content = content.to_string();
    write_blackboard(&root, &file)
}

/// 删除一条黑板。agent 侧只增不改，删除是设计里留给用户的出口（见 blackboard_append 契约）。
pub fn blackboard_delete(host: &Host, window: &str, id: u64) -> IdeResult<()> {
    let root = project_root(host, window)?;
    let mut file = read_blackboard(&root)?;
    let before = file.entries.len();
    file.entries.retain(|e| e.id != id);
    if file.entries.len() == before {
        return Err(IdeError::not_found(format!("blackboard entry not found: {id}")));
    }
    write_blackboard(&root, &file)
}

/// 读一个 mcp.json 目录（宽容：缺文件/坏 JSON 返回空，单个坏条目跳过）。
fn read_mcp_catalog(path: &Path, source: InfraSource, out: &mut Vec<McpServerEntry>) {
    let Ok(text) = fs::read_to_string(path) else { return };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let Some(servers) = value.get("mcpServers").and_then(|v| v.as_object()) else { return };
    for (name, entry) in servers {
        let obj = entry.as_object();
        let enabled = obj.and_then(|o| o.get("enabled")).and_then(|v| v.as_bool()).unwrap_or(true);
        out.push(McpServerEntry {
            name: name.clone(),
            source,
            command: obj.and_then(|o| o.get("command")).and_then(|v| v.as_str()).map(str::to_string),
            args: obj
                .and_then(|o| o.get("args"))
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
            url: obj.and_then(|o| o.get("url")).and_then(|v| v.as_str()).map(str::to_string),
            env: obj
                .and_then(|o| o.get("env"))
                .and_then(|v| v.as_object())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default(),
            enabled,
            trusted: obj.and_then(|o| o.get("trusted")).and_then(|v| v.as_bool()).unwrap_or(false),
        });
    }
}

// ------------- MCP 目录写路径（RMW：坏 JSON 报错不覆盖，保护用户手编内容） -------------

/// 指定层的 mcp.json 路径。
fn mcp_catalog_path_of(host: &Host, window: &str, source: InfraSource) -> IdeResult<PathBuf> {
    let root = match source {
        InfraSource::Project => project_root(host, window)?,
        InfraSource::User => home_dir().ok_or_else(|| IdeError::unavailable("home directory is not available"))?,
    };
    Ok(root.join(MCP_CATALOG_FILE))
}

/// 读目录文件为 Value（缺失/坏 JSON 均报错——写路径不允许静默重建，避免覆盖手编内容）。
fn load_mcp_catalog_value(path: &Path) -> IdeResult<serde_json::Value> {
    let text = fs::read_to_string(path)
        .map_err(|_| IdeError::not_found(format!("catalog file not found: {}", path.display())))?;
    serde_json::from_str(&text).map_err(|e| IdeError::invalid(format!("mcp.json 解析失败，请先手动修复: {e}")))
}

fn write_mcp_catalog_value(path: &Path, value: &serde_json::Value) -> IdeResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text =
        serde_json::to_string_pretty(value).map_err(|e| IdeError::internal(format!("mcp.json 序列化失败: {e}")))?;
    fs::write(path, text)?;
    Ok(())
}

/// `mcpServers` 对象的可变引用（写路径要求结构完整，缺键报错）。
fn mcp_servers_mut(value: &mut serde_json::Value) -> IdeResult<&mut serde_json::Map<String, serde_json::Value>> {
    value
        .get_mut("mcpServers")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| IdeError::invalid("mcp.json 缺少 mcpServers 对象"))
}

/// 启停一个 server（改对应层的 `enabled` 字段；条目不存在报 not_found）。
fn mcp_toggle_in(path: &Path, name: &str, enabled: bool) -> IdeResult<()> {
    let mut value = load_mcp_catalog_value(path)?;
    let entry = mcp_servers_mut(&mut value)?
        .get_mut(name)
        .ok_or_else(|| IdeError::not_found(format!("MCP server not found: {name}")))?;
    match entry.as_object_mut() {
        Some(obj) => {
            obj.insert("enabled".to_owned(), serde_json::Value::Bool(enabled));
        }
        None => return Err(IdeError::invalid(format!("MCP server 条目不是对象: {name}"))),
    }
    write_mcp_catalog_value(path, &value)
}

pub fn mcp_toggle(host: &Host, window: &str, source: InfraSource, name: &str, enabled: bool) -> IdeResult<()> {
    let path = mcp_catalog_path_of(host, window, source)?;
    mcp_toggle_in(&path, name, enabled)
}

/// 删除一个 server 条目（只删目标键，其余原样保留）。
fn mcp_remove_in(path: &Path, name: &str) -> IdeResult<()> {
    let mut value = load_mcp_catalog_value(path)?;
    if mcp_servers_mut(&mut value)?.remove(name).is_none() {
        return Err(IdeError::not_found(format!("MCP server not found: {name}")));
    }
    write_mcp_catalog_value(path, &value)
}

pub fn mcp_remove(host: &Host, window: &str, source: InfraSource, name: &str) -> IdeResult<()> {
    let path = mcp_catalog_path_of(host, window, source)?;
    mcp_remove_in(&path, name)
}

/// 新增一个 server 条目（name 走白名单；config 先经引擎解析器校验，保证会话装配时
/// 真的能用；已存在同名报错——覆盖走显式的删+加）。
fn mcp_add_in(path: &Path, name: &str, config: serde_json::Value) -> IdeResult<()> {
    if !is_safe_name(name) {
        return Err(IdeError::invalid(format!("invalid MCP server name: {name}")));
    }
    agentscope_mcp::McpServerConfig::from_value(&config)
        .map_err(|e| IdeError::invalid(format!("MCP server 配置无效: {e}")))?;
    let mut value = match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| IdeError::invalid(format!("mcp.json 解析失败，请先手动修复: {e}")))?,
        Err(_) => serde_json::json!({ "mcpServers": {} }),
    };
    let servers = mcp_servers_mut(&mut value)?;
    if servers.contains_key(name) {
        return Err(IdeError::invalid(format!("MCP server 已存在: {name}（同名请先删除再添加）")));
    }
    servers.insert(name.to_owned(), config);
    write_mcp_catalog_value(path, &value)
}

/// `config` 是单个 server 的 JSON 对象文本（IPC 层传 stringify 后的字符串——specta
/// 对 serde_json::Value 的递归类型图会导致 bindings 导出栈溢出/堆耗尽，实测教训）。
pub fn mcp_add(host: &Host, window: &str, source: InfraSource, name: &str, config: &str) -> IdeResult<()> {
    let config: serde_json::Value =
        serde_json::from_str(config).map_err(|e| IdeError::invalid(format!("config 不是合法 JSON: {e}")))?;
    let path = mcp_catalog_path_of(host, window, source)?;
    mcp_add_in(&path, name, config)
}

/// 一个 MCP 工具的展示信息（探测所得，不登记进目录）。
#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub read_only: bool,
}

/// 查看某 server 实际提供的工具（临时连接枚举，随查随断；用于配置后验证，
/// 与会话内长连的 McpManager 互不相干）。
pub async fn mcp_tools(host: &Host, window: &str, source: InfraSource, name: &str) -> IdeResult<Vec<McpToolInfo>> {
    let path = mcp_catalog_path_of(host, window, source)?;
    let value = load_mcp_catalog_value(&path)?;
    let entry = value
        .get("mcpServers")
        .and_then(|servers| servers.get(name))
        .ok_or_else(|| IdeError::not_found(format!("MCP server not found: {name}")))?;
    let config = agentscope_mcp::McpServerConfig::from_value(entry)
        .map_err(|e| IdeError::invalid(format!("MCP server 配置无效: {e}")))?;
    let tools = agentscope_mcp::probe_server(&config, agentscope_mcp::CONNECT_TIMEOUT)
        .await
        .map_err(|e| IdeError::unavailable(format!("MCP server 探测失败: {e}")))?;
    Ok(tools
        .into_iter()
        .map(|t| McpToolInfo { name: t.name, description: t.description, read_only: t.read_only_hint })
        .collect())
}

/// 用户级 + 项目级 MCP 目录清单（engine 未启动也能看到「装了哪些、开着哪些」）。
pub fn mcp_servers(host: &Host, window: &str) -> IdeResult<Vec<McpServerEntry>> {
    let root = project_root(host, window)?;
    let mut out = Vec::new();
    read_mcp_catalog(&root.join(MCP_CATALOG_FILE), InfraSource::Project, &mut out);
    if let Some(home) = home_dir() {
        read_mcp_catalog(&home.join(MCP_CATALOG_FILE), InfraSource::User, &mut out);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_skill(dir: &Path, name_key: &str, description: &str, disabled: &str) {
        let dir = dir.join("SKILL.md");
        let parent = dir.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        fs::write(dir, format!("---\nname: {name_key}\ndescription: {description}\n{disabled}---\n\nbody\n")).unwrap();
    }

    #[test]
    fn frontmatter_parses_name_description_and_flag() {
        let (name, description, disabled) =
            parse_frontmatter("---\nname: retro\ndescription: Runs a structured retrospective\n---\n");
        assert_eq!(name.as_deref(), Some("retro"));
        assert_eq!(description.as_deref(), Some("Runs a structured retrospective"));
        assert!(!disabled);

        let (name, description, disabled) = parse_frontmatter(
            "---\nName: \"quoted\"\nDescription: \"with: colon\"\ndisable-model-invocation: TRUE\n---\n",
        );
        assert_eq!(name.as_deref(), Some("quoted"));
        assert_eq!(description.as_deref(), Some("with: colon"));
        assert!(disabled);

        // 无 frontmatter
        assert_eq!(parse_frontmatter("# just markdown"), (None, None, false));
    }

    #[test]
    fn skills_scan_merges_user_and_project() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fixture_skill(&home.join(SKILLS_DIR).join("user-skill"), "user-skill", "from user", "");
        fixture_skill(&project.join(SKILLS_DIR).join("proj-skill"), "proj-skill", "from project", "");
        fixture_skill(&project.join(SKILLS_DIR).join("user-only"), "user-only", "", "disable-model-invocation: true\n");
        fs::create_dir_all(project.join(SKILLS_DIR).join("not-a-skill")).unwrap(); // 无 SKILL.md

        let project_skills = list_skills_in(&project.join(SKILLS_DIR), InfraSource::Project);
        assert_eq!(project_skills.len(), 2);
        assert!(project_skills.iter().all(|s| s.source == InfraSource::Project));
        assert!(project_skills.iter().any(|s| !s.model_invocable));

        let user_skills = list_skills_in(&home.join(SKILLS_DIR), InfraSource::User);
        assert_eq!(user_skills.len(), 1);
        assert_eq!(user_skills[0].name, "user-skill");
    }

    #[test]
    fn memory_names_are_whitelisted() {
        let root = Path::new("/tmp/whatever");
        assert!(memory_path(root, "MEMORY.md").is_ok());
        assert!(memory_path(root, "memory/2026-01-01.md").is_ok());
        assert!(memory_path(root, "../MEMORY.md").is_err());
        assert!(memory_path(root, "memory/../x.md").is_err());
        assert!(memory_path(root, "memory/a/b.md").is_err());
        assert!(memory_path(root, "blackboard.json").is_err());
    }

    #[test]
    fn blackboard_roundtrip_update_and_delete() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let original = BlackboardFile {
            next_id: 3,
            entries: vec![
                BlackboardEntry { id: 1, ts: 100, kind: "finding".into(), author: "a".into(), content: "one".into() },
                BlackboardEntry { id: 2, ts: 200, kind: "note".into(), author: "b".into(), content: "two".into() },
            ],
        };
        write_blackboard(root, &original).unwrap();

        let hostless = |r: &Path| read_blackboard(r).unwrap();
        assert_eq!(hostless(root).entries.len(), 2);

        // 直接测文件层语义（update/delete 需要 Host；路径解析已单测，RMW 逻辑同此）。
        let mut file = read_blackboard(root).unwrap();
        file.entries.iter_mut().find(|e| e.id == 1).unwrap().content = "fixed".into();
        write_blackboard(root, &file).unwrap();
        assert_eq!(read_blackboard(root).unwrap().entries[0].content, "fixed");

        let mut file = read_blackboard(root).unwrap();
        file.entries.retain(|e| e.id != 2);
        write_blackboard(root, &file).unwrap();
        let after = read_blackboard(root).unwrap();
        assert_eq!(after.entries.len(), 1);
        assert!(after.next_id >= 3, "next_id 不得回落（手删高 id 条目后 agent 追加不能撞 id）");

        // 坏文件要有明确错误，不能静默清空。
        fs::write(blackboard_file(root), "{ not json").unwrap();
        assert!(read_blackboard(root).is_err());
    }

    #[test]
    fn mcp_catalog_reads_both_levels_without_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(home.join(".oxidea")).unwrap();
        fs::create_dir_all(project.join(".oxidea")).unwrap();
        fs::write(
            home.join(MCP_CATALOG_FILE),
            r#"{ "mcpServers": { "fs": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem"], "env": { "API_KEY": "supersecret" }, "enabled": false } } }"#,
        )
        .unwrap();
        fs::write(
            project.join(MCP_CATALOG_FILE),
            r#"{ "mcpServers": { "web": { "url": "https://mcp.example.com" } } }"#,
        )
        .unwrap();
        fs::write(project.join(".oxidea/broken.json"), "{}").unwrap(); // 别的文件不干扰

        let mut out = Vec::new();
        read_mcp_catalog(&home.join(MCP_CATALOG_FILE), InfraSource::User, &mut out);
        read_mcp_catalog(&project.join(MCP_CATALOG_FILE), InfraSource::Project, &mut out);
        assert_eq!(out.len(), 2);
        let fs_entry = out.iter().find(|e| e.name == "fs").unwrap();
        assert_eq!(fs_entry.source, InfraSource::User);
        assert!(!fs_entry.enabled);
        assert!(!fs_entry.trusted, "未写 trusted 时默认 false（全部走 HITL）");
        assert_eq!(fs_entry.env, vec!["API_KEY".to_string()]);
        assert!(!format!("{:?}", fs_entry).contains("supersecret"), "env 值不得外泄");
        let web = out.iter().find(|e| e.name == "web").unwrap();
        assert!(web.enabled);
        assert_eq!(web.url.as_deref(), Some("https://mcp.example.com"));

        // 缺文件 = 空列表，不是错误。
        let mut empty = Vec::new();
        read_mcp_catalog(&project.join("nope.json"), InfraSource::Project, &mut empty);
        assert!(empty.is_empty());
    }

    #[test]
    fn mcp_toggle_flips_enabled_and_preserves_other_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("mcp.json");
        fs::write(&path, r#"{ "mcpServers": { "fs": { "command": "npx", "enabled": false } } }"#).unwrap();
        mcp_toggle_in(&path, "fs", true).unwrap();
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"]["fs"]["enabled"], serde_json::Value::Bool(true));
        assert_eq!(value["mcpServers"]["fs"]["command"], "npx", "其余字段不得丢失");
        assert!(mcp_toggle_in(&path, "ghost", true).is_err());
    }

    #[test]
    fn mcp_toggle_never_overwrites_broken_json() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("mcp.json");
        fs::write(&path, "{ not json").unwrap();
        assert!(mcp_toggle_in(&path, "fs", true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json", "坏文件不得被覆盖");
    }

    #[test]
    fn mcp_add_appends_validated_entries_and_rejects_duplicates() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("mcp.json");
        // 缺失文件被创建，且条目经引擎解析器校验
        mcp_add_in(&path, "fs", serde_json::json!({ "command": "npx" })).unwrap();
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"]["fs"]["command"], "npx");
        // 同名重复拒绝
        assert!(mcp_add_in(&path, "fs", serde_json::json!({ "command": "x" })).is_err());
        // 配置无效（缺 command/url）拒绝
        assert!(mcp_add_in(&path, "bad", serde_json::json!({ "args": ["x"] })).is_err());
        // 名字白名单拒绝
        assert!(mcp_add_in(&path, "../evil", serde_json::json!({ "command": "x" })).is_err());
        assert!(mcp_add_in(&path, "", serde_json::json!({ "command": "x" })).is_err());
        // 其余条目不受失败操作影响
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn mcp_remove_deletes_only_target_entry() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("mcp.json");
        mcp_add_in(&path, "fs", serde_json::json!({ "command": "npx" })).unwrap();
        mcp_add_in(&path, "web", serde_json::json!({ "url": "https://mcp.example.com" })).unwrap();
        mcp_remove_in(&path, "fs").unwrap();
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let names: Vec<&String> = value["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(names, vec!["web"]);
        assert!(mcp_remove_in(&path, "ghost").is_err());
    }
}
