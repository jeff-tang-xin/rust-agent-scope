//! MCP server 目录配置：兼容 Claude Desktop / Cursor 生态的 `mcpServers` JSON。
//!
//! 两层目录：用户级 `~/.oxidea/mcp.json`（全局）+ 项目级 `<cwd>/.oxidea/mcp.json`
//! （项目级同名条目覆盖用户级，与 skill 仓库「项目优先」检索顺序一致）。
//! 生态 JSON 可原样粘贴：`command`/`args`/`env` 走 stdio，`url`/`headers` 走
//! streamable HTTP；`enabled`/`trusted` 是本仓扩展字段，其余未识别字段忽略。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// 工具命名前缀：`mcp__<server>__<tool>`。
pub const TOOL_PREFIX: &str = "mcp__";

/// 拼装工具全名。
pub fn tool_name(server: &str, tool: &str) -> String {
    format!("{TOOL_PREFIX}{server}__{tool}")
}

/// 拆解工具全名（不匹配前缀/缺少分隔符返回 `None`；server 名本身含 `__` 时会拆错，
/// 但分派从不反向解析——工具对象自带 server 与原始名，本函数仅供展示用）。
pub fn parse_tool_name(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix(TOOL_PREFIX)?.split_once("__")
}

/// 传输方式（与生态 JSON 字段对齐）。
#[derive(Debug, Clone, PartialEq)]
pub enum McpTransport {
    /// stdio 子进程：`command` + 可选 `args`、`env`。
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    /// Streamable HTTP：`url` + 可选 `headers`。
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

/// 单个 server 配置（含启用与信任标记）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerConfig {
    pub transport: McpTransport,
    /// 是否接入 agent（默认 `true`；`false` = 仅登记不连接）。
    pub enabled: bool,
    /// 是否信任 server 自述的 `readOnlyHint`（默认 `false`：全部 MCP 工具走 HITL 确认；
    /// server 自述仅是提示不是保证，只对明确信任的 server 采用）。
    pub trusted: bool,
}

/// server 来源层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSource {
    User,
    Project,
}

/// 合并视图中的一个 server 条目。
#[derive(Debug, Clone)]
pub struct McpServerEntry {
    pub name: String,
    pub source: McpSource,
    pub config: McpServerConfig,
}

/// 两层目录合并视图。
#[derive(Debug, Clone, Default)]
pub struct McpCatalog {
    pub entries: Vec<McpServerEntry>,
}

impl McpServerConfig {
    /// 从生态兼容 JSON 解析单个 server 条目（`command`/`url` 二选一，未识别字段忽略）。
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let obj = value.as_object().ok_or("server 配置必须是 JSON 对象")?;
        let transport = if let Some(command) = obj.get("command").and_then(Value::as_str) {
            McpTransport::Stdio {
                command: command.to_owned(),
                args: obj
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                env: string_map(obj.get("env"))?,
            }
        } else if let Some(url) = obj.get("url").and_then(Value::as_str) {
            McpTransport::Http {
                url: url.to_owned(),
                headers: string_map(obj.get("headers"))?,
            }
        } else {
            return Err("缺少 'command'（stdio）或 'url'（http）字段".to_owned());
        };
        Ok(Self {
            transport,
            enabled: obj.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            trusted: obj.get("trusted").and_then(Value::as_bool).unwrap_or(false),
        })
    }
}

/// 字符串→字符串映射（env/headers），非字符串值报错。
fn string_map(value: Option<&Value>) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let obj = value
        .as_object()
        .ok_or("env/headers 必须是字符串映射对象")?;
    obj.iter()
        .map(|(k, v)| {
            let s = v
                .as_str()
                .ok_or_else(|| format!("env/headers 的值必须是字符串: {k}"))?;
            Ok((k.clone(), s.to_owned()))
        })
        .collect()
}

impl McpCatalog {
    /// 用户级路径：`$USERPROFILE|$HOME/.oxidea/mcp.json`（两变量都缺 → `None`）。
    pub fn default_user_path() -> Option<PathBuf> {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
        Some(PathBuf::from(home).join(".oxidea").join("mcp.json"))
    }

    /// 项目级路径：`<cwd>/.oxidea/mcp.json`。
    pub fn project_path(cwd: &Path) -> PathBuf {
        cwd.join(".oxidea").join("mcp.json")
    }

    /// 加载两层目录（文件��失/整档 JSON 损坏 → 静默空档或跳过该层；单条目损坏 → warn 跳过）。
    pub fn load(project_cwd: Option<&Path>) -> Self {
        Self::load_from(
            Self::default_user_path().as_deref(),
            project_cwd.map(Self::project_path).as_deref(),
        )
    }

    /// 从显式路径加载（可测试性入口）。
    pub fn load_from(user: Option<&Path>, project: Option<&Path>) -> Self {
        let mut entries = Vec::new();
        if let Some(path) = user {
            read_file_into(&mut entries, path, McpSource::User);
        }
        if let Some(path) = project {
            read_file_into(&mut entries, path, McpSource::Project);
        }
        // 项目级覆盖同名用户级
        // 项目级覆盖同名用户级（先 collect 成 owned，避免与 retain 的可变借用冲突）
        let project_names: HashSet<String> = entries
            .iter()
            .filter(|e| e.source == McpSource::Project)
            .map(|e| e.name.clone())
            .collect();
        entries.retain(|e| e.source == McpSource::Project || !project_names.contains(&e.name));
        Self { entries }
    }
}

/// 解析单个目录文件：缺失 → 静默（常态）；整档损坏/缺 mcpServers → warn 跳过该层；
/// 单条目损坏 → warn 跳过该条目（不让一条坏配置拖垮全部 server）。
fn read_file_into(out: &mut Vec<McpServerEntry>, path: &Path, source: McpSource) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(root) = serde_json::from_str::<Value>(&text) else {
        tracing::warn!(path = %path.display(), "MCP 目录 JSON 解析失败，已跳过该层");
        return;
    };
    let Some(servers) = root.get("mcpServers").and_then(Value::as_object) else {
        tracing::warn!(path = %path.display(), "MCP 目录缺少 mcpServers 字段，已跳过该层");
        return;
    };
    for (name, value) in servers {
        match McpServerConfig::from_value(value) {
            Ok(config) => out.push(McpServerEntry {
                name: name.clone(),
                source,
                config,
            }),
            Err(reason) => tracing::warn!(
                server = %name,
                path = %path.display(),
                "MCP server 条目无效，已跳过: {reason}"
            ),
        }
    }
}

/// 展开 `${VAR}` 环境变量引用（值内可多处引用）；任一变量未定义 → `None`。
/// 错误路径只报告变量名，绝不回显值——这些值常是密钥。
pub fn expand_env(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}')?;
        let name = &after[..end];
        if name.is_empty() {
            return None;
        }
        let resolved = std::env::var(name).ok()?;
        out.push_str(&resolved);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_stdio_entry() {
        let cfg = McpServerConfig::from_value(&json!({
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-everything"],
            "env": { "API_KEY": "${MY_KEY}" }
        }))
        .unwrap();
        let McpTransport::Stdio { command, args, env } = cfg.transport else {
            panic!("应为 stdio: {:?}", cfg.transport);
        };
        assert_eq!(command, "npx");
        assert_eq!(args, vec!["-y", "@modelcontextprotocol/server-everything"]);
        assert_eq!(env.get("API_KEY").map(String::as_str), Some("${MY_KEY}"));
        assert!(cfg.enabled, "enabled 默认 true");
        assert!(!cfg.trusted, "trusted 默认 false");
    }

    #[test]
    fn parses_http_entry_with_headers() {
        let cfg = McpServerConfig::from_value(&json!({
            "url": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer tok" },
            "enabled": false,
            "trusted": true
        }))
        .unwrap();
        let McpTransport::Http { url, headers } = cfg.transport else {
            panic!("应为 http: {:?}", cfg.transport);
        };
        assert_eq!(url, "https://example.com/mcp");
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer tok")
        );
        assert!(!cfg.enabled);
        assert!(cfg.trusted);
    }

    #[test]
    fn rejects_entry_without_transport() {
        let err = McpServerConfig::from_value(&json!({ "args": ["x"] })).unwrap_err();
        assert!(err.contains("command"), "实际: {err}");
        assert!(McpServerConfig::from_value(&json!("npx")).is_err());
        assert!(McpServerConfig::from_value(&json!(["command"])).is_err());
    }

    #[test]
    fn rejects_non_string_env_values() {
        assert!(
            McpServerConfig::from_value(&json!({
                "command": "npx",
                "env": { "K": 1 }
            }))
            .is_err()
        );
    }

    #[test]
    fn tool_name_round_trip() {
        assert_eq!(tool_name("github", "get_file"), "mcp__github__get_file");
        assert_eq!(
            parse_tool_name("mcp__github__get_file"),
            Some(("github", "get_file"))
        );
        assert_eq!(parse_tool_name("db_query"), None);
        assert_eq!(parse_tool_name("mcp__github"), None);
    }

    #[test]
    fn expand_env_passthrough_without_placeholders() {
        assert_eq!(expand_env("plain value").as_deref(), Some("plain value"));
        assert_eq!(expand_env("").as_deref(), Some(""));
    }

    #[test]
    fn expand_env_rejects_undefined_variable() {
        assert!(expand_env("${OXIDEA_DEFinitely_NOT_SET_9x7}").is_none());
    }

    #[test]
    fn expand_env_rejects_empty_and_unclosed_placeholder() {
        assert!(expand_env("${}").is_none());
        assert!(expand_env("${OPEN").is_none());
    }

    #[test]
    fn catalog_project_overrides_user() {
        let user_dir = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            user_dir.path().join("mcp.json"),
            serde_json::to_string(&json!({
                "mcpServers": {
                    "shared": { "command": "user-cmd" },
                    "only-user": { "command": "user-cmd" }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            project_dir.path().join("mcp.json"),
            serde_json::to_string(&json!({
                "mcpServers": {
                    "shared": { "url": "http://example.com/mcp" }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let catalog = McpCatalog::load_from(Some(user_dir.path()), Some(project_dir.path()));
        assert_eq!(catalog.entries.len(), 2, "项目级应覆盖同名用户级");
        let shared = catalog.entries.iter().find(|e| e.name == "shared").unwrap();
        assert_eq!(shared.source, McpSource::Project);
        assert!(matches!(shared.config.transport, McpTransport::Http { .. }));
        assert!(
            catalog
                .entries
                .iter()
                .any(|e| e.name == "only-user" && e.source == McpSource::User)
        );
    }

    #[test]
    fn catalog_skips_invalid_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mcp.json"),
            serde_json::to_string(&json!({
                "mcpServers": {
                    "ok": { "command": "echo" },
                    "bad": { "args": ["x"] }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let catalog = McpCatalog::load_from(None, Some(dir.path()));
        assert_eq!(catalog.entries.len(), 1);
        assert_eq!(catalog.entries[0].name, "ok");
    }

    #[test]
    fn catalog_missing_files_is_empty() {
        assert!(McpCatalog::load_from(None, None).entries.is_empty());
    }
}
