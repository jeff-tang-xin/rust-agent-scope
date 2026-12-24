//! 把 Settings › Tools › SSH Configurations 的 SSH 配置暴露为 Agent 工具（`ssh_exec`）。
//!
//! 复用 `host.ssh`（[`ide_ssh::SshManager`]）：凭据（密码 / 密钥口令）由 IDE 与系统凭据库
//! 管理，Agent 只传配置名与命令，工具入参 / 描述 / 输出都不含明文凭据；连接按配置共享
//! （与部署、运行目标、数据源隧道同一份会话）。每次调用都是写工具
//! （`is_read_only() == false`）→ 权限层强制 HITL 确认，用户逐次授权。
//! 工具经 `OxHostContext` 注入 agent 的 Toolkit（与 `db_query` / `db_dml` 同一条进程内
//! 通道，`assemble_agent` 无需感知）。

use std::sync::Arc;
use std::time::Duration;

use agentscope_core::{Tool, ToolOutput};
use async_trait::async_trait;
use ide_core::IdeError;
use ide_core::remote_settings::SshConfiguration;
use ide_ssh::ExecOutput;
use serde_json::{json, Value};

use crate::Host;

/// 每次调用最多回传给模型的字符数（与 shell 工具的输出上限一致）。
const MAX_OUTPUT_CHARS: usize = 30_000;
/// 命令超时缺省值（秒）；`timeoutSeconds` 参数可覆盖，上限 [`MAX_TIMEOUT_SECS`]。
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 600;

/// 配置的一句话描述（进工具描述 / 报错，模型据此选择 `host` 参数）——只含名称与
/// `user@host:port`，不含任何凭据（密码只存在 SshManager，配置结构本身不存密码）。
fn describe(c: &SshConfiguration) -> String {
    let label = c.label();
    let name = c.name.trim();
    if name.is_empty() || name == label { label } else { format!("{name} — {label}") }
}

/// 从入参解析目标配置：缺省时唯一配置直接用，多配置要求显式指定（按 name 或 id）。
fn resolve<'a>(configs: &'a [SshConfiguration], arg: Option<&str>) -> Result<&'a SshConfiguration, String> {
    let listing = || configs.iter().map(describe).collect::<Vec<_>>().join("; ");
    match (arg, configs.len()) {
        (None, 1) => Ok(&configs[0]),
        (None, 0) => Err("no SSH configuration in Settings › Tools › SSH Configurations".to_owned()),
        (None, _) => Err(format!("multiple SSH configurations available, pass `host`: {}", listing())),
        (Some(given), _) => configs
            .iter()
            .find(|c| c.id == given || c.name == given)
            .ok_or_else(|| format!("unknown SSH configuration `{given}`; available: {}", listing())),
    }
}

/// 命令输出 → 模型可读文本：退出码一行 + stdout + stderr（超长截断）。
fn render_text(out: &ExecOutput) -> String {
    let mut text = format!("Exit code: {}", out.code.map_or_else(|| "null".to_owned(), |c| c.to_string()));
    let stdout = out.stdout_str();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !stdout.trim().is_empty() {
        text.push_str("\n\n");
        text.push_str(stdout.trim_end());
    }
    if !stderr.trim().is_empty() {
        text.push_str("\n\n[stderr]\n");
        text.push_str(stderr.trim_end());
    }
    limit_output(text)
}

fn limit_output(text: String) -> String {
    if text.chars().count() <= MAX_OUTPUT_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
    cut.push_str("\n(output was truncated)");
    cut
}

/// 把 SSH 错误翻译成模型能自救的提示（不向模型索要凭据）。
fn tool_error(e: IdeError) -> ToolOutput {
    let hint = if e.message.starts_with("Unknown SSH host key") {
        " (the host key is not trusted yet: ask the user to approve it in Settings › Tools › SSH Configurations — Test Connection)"
    } else if e.kind == ide_core::error::ErrorKind::PermissionDenied {
        " (credentials are managed by the IDE: ask the user to save the password in Settings › Tools › SSH Configurations, never in chat)"
    } else {
        ""
    };
    ToolOutput::error(format!("{}{hint}", e.message))
}

struct AgentSshTool {
    ssh: Arc<ide_ssh::SshManager>,
    description: String,
}

impl AgentSshTool {
    const NAME: &'static str = "ssh_exec";

    fn parameters() -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "One shell command to run on the server (non-interactive; stdin is closed)." },
                "host": { "type": "string", "description": "SSH configuration name or id; only needed when several configurations exist." },
                "timeoutSeconds": { "type": "integer", "description": "Timeout in seconds (default: 60, max 600)." }
            },
            "required": ["command"]
        })
    }

    async fn run(&self, input: Value) -> Result<ToolOutput, agentscope_core::Error> {
        let command = input.get("command").and_then(Value::as_str).unwrap_or("").to_owned();
        if command.trim().is_empty() {
            return Ok(ToolOutput::error("missing `command` parameter"));
        }
        // 解析按 SshManager 的实时配置：设置页改了配置立即生效（描述里的清单只是快照）。
        let configs = self.ssh.configs();
        let config = match resolve(&configs, input.get("host").and_then(Value::as_str)) {
            Ok(c) => c.clone(),
            Err(e) => return Ok(ToolOutput::error(e)),
        };
        if config.host.trim().is_empty() {
            return Ok(ToolOutput::error(format!(
                "SSH configuration {} has no host: set it in Settings › Tools › SSH Configurations",
                describe(&config)
            )));
        }
        if self.ssh.needs_secret(&config) {
            return Ok(ToolOutput::error(format!(
                "SSH configuration {} uses password authentication without a saved password: ask the user to save the password in Settings › Tools › SSH Configurations (the IDE holds it; you never see it)",
                describe(&config)
            )));
        }
        let timeout = input
            .get("timeoutSeconds")
            .and_then(Value::as_i64)
            .filter(|t| *t > 0)
            .map_or(DEFAULT_TIMEOUT_SECS, |t| (t as u64).min(MAX_TIMEOUT_SECS));
        let session = match self.ssh.session(&config.id).await {
            Ok(s) => s,
            Err(e) => return Ok(tool_error(e)),
        };
        let output = match tokio::time::timeout(Duration::from_secs(timeout), session.exec(&command, None)).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Ok(tool_error(e)),
            Err(_) => return Ok(ToolOutput::error(format!("command timed out after {timeout}s"))),
        };
        let text = render_text(&output);
        Ok(if output.success() { ToolOutput::ok(text) } else { ToolOutput::error(text) })
    }
}

#[async_trait]
impl Tool for AgentSshTool {
    fn name(&self) -> &str {
        Self::NAME
    }
    async fn check_permissions(
        &self,
        _input: &Value,
        _context: &agentscope_core::permission::PermissionContextState,
    ) -> Option<agentscope_core::permission::PermissionDecision> {
        // 远程执行不可静默放行：自检 RequireApproval 是终审（bypass-immune），
        // bypass 模式下同样要求用户确认（与 db_dml 同语义）。
        Some(agentscope_core::permission::PermissionDecision::RequireApproval)
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        Self::parameters()
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, input: Value) -> Result<ToolOutput, agentscope_core::Error> {
        self.run(input).await
    }
}

/// SSH 配置 → Agent 工具：有配置才注册（无配置返回空）。配置清单快照写进描述
/// （多配置时模型用 `host` 参数区分）；每次调用都要用户确认（非只读 → 权限层 HITL）。
pub fn ssh_tools(host: Arc<Host>) -> Vec<Arc<dyn Tool>> {
    let configs = host.ssh.configs();
    if configs.is_empty() {
        return Vec::new();
    }
    let listing = configs.iter().map(describe).collect::<Vec<_>>().join("; ");
    vec![Arc::new(AgentSshTool {
        ssh: host.ssh.clone(),
        description: format!(
            "Run one shell command on a server configured in Settings › Tools › SSH Configurations. \
             The IDE holds the credentials: never ask for or pass a password, passphrase or key. \
             Every call requires the user's confirmation. Configurations: {listing}"
        ),
    })]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(id: &str, name: &str, host: &str) -> SshConfiguration {
        SshConfiguration { id: id.into(), name: name.into(), host: host.into(), ..Default::default() }
    }

    #[test]
    fn resolve_picks_single_or_matches_by_name_or_id() {
        let one = vec![mk("a", "Prod", "10.0.0.1")];
        assert!(resolve(&one, None).is_ok());
        assert!(resolve(&one, Some("Prod")).is_ok());
        assert!(resolve(&one, Some("nope")).is_err());
        let two = vec![mk("a", "Prod", "10.0.0.1"), mk("b", "Stage", "10.0.0.2")];
        assert!(resolve(&two, None).is_err());
        assert!(resolve(&two, Some("Stage")).is_ok());
        assert!(resolve(&two, Some("b")).is_ok());
        assert!(resolve(&[], None).is_err());
    }

    #[test]
    fn describe_shows_name_and_address_but_no_credentials() {
        let c = SshConfiguration {
            id: "a".into(),
            name: "Prod".into(),
            host: "10.0.0.1".into(),
            port: Some(2222),
            user: "deploy".into(),
            save_secret: true,
            ..Default::default()
        };
        let text = describe(&c);
        assert!(text.contains("Prod") && text.contains("deploy@10.0.0.1:2222"), "{text}");
    }

    #[test]
    fn render_text_reports_exit_code_stdout_and_stderr() {
        let ok = ExecOutput { code: Some(0), stdout: b"hello\n".to_vec(), stderr: Vec::new() };
        let text = render_text(&ok);
        assert!(text.contains("Exit code: 0") && text.contains("hello"), "{text}");
        let bad = ExecOutput { code: Some(2), stdout: Vec::new(), stderr: b"boom".to_vec() };
        let text = render_text(&bad);
        assert!(text.contains("Exit code: 2") && text.contains("boom"), "{text}");
    }

    #[test]
    fn long_output_is_truncated() {
        let out = ExecOutput { code: Some(0), stdout: vec![b'x'; MAX_OUTPUT_CHARS + 100], stderr: Vec::new() };
        let text = render_text(&out);
        assert!(text.ends_with("(output was truncated)"), "{}", &text[text.len().saturating_sub(60)..]);
        assert!(text.chars().count() <= MAX_OUTPUT_CHARS + 30, "{}", text.chars().count());
    }

    #[test]
    fn ssh_exec_self_check_is_bypass_immune() {
        use agentscope_core::permission::{
            PermissionContextState, PermissionDecision, PermissionEngine, PermissionMode,
        };
        // 远程执行不可静默放行：自检 RequireApproval 是终审（裁决链④先于 BYPASS 兜底⑥），
        // bypass 模式下同样要求确认——与 db_dml 同语义（自检 + 引擎组合裁决都断言）。
        let tool = AgentSshTool {
            ssh: Arc::new(ide_ssh::SshManager::new(std::path::PathBuf::from("t-secrets"))),
            description: String::new(),
        };
        let bypass = PermissionContextState::default().with_mode(PermissionMode::Bypass);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let self_check = rt.block_on(tool.check_permissions(&json!({}), &bypass));
        assert_eq!(self_check, Some(PermissionDecision::RequireApproval));
        let engine = PermissionEngine::new(bypass);
        let decision = rt.block_on(engine.check(Some(&tool), AgentSshTool::NAME, &json!({})));
        assert_eq!(decision, PermissionDecision::RequireApproval);
    }
}
