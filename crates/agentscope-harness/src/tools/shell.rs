//! Shell 执行：`ShellBackend` 抽象、本地实现 `LocalShellBackend` 与 `ShellExecuteTool`。

use super::*;
// ===========================================================================
// Shell 执行（对应 Java ShellExecuteTool + AbstractSandboxFilesystem.execute）
// ===========================================================================

/// 沙箱执行响应（对应 Java `ExecuteResponse`）。
#[derive(Debug, Clone)]
pub struct ExecuteResponse {
    /// 合并的 stdout + stderr 文本。
    pub output: String,
    /// 退出码；`None` = 未能确定（超时被杀、启动失败等）。
    pub exit_code: Option<i32>,
    /// 输出是否被后端截断。
    pub truncated: bool,
}

impl ExecuteResponse {
    /// `exit_code == Some(0)` 即成功（对齐 Java `isSuccess`）。
    pub fn is_success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// Shell 执行后端（对应 Java `AbstractSandboxFilesystem.execute` 的窄接口）。
#[async_trait::async_trait]
pub trait ShellBackend: Send + Sync {
    /// 执行命令，`timeout_secs` 到点终止进程并返回 `exit_code: None`。
    async fn execute(&self, command: &str, timeout_secs: u64) -> ExecuteResponse;
}

/// 防交互环境变量：已知工具的交互入口全部关掉（凭据提示、编辑器、包管理确认）。
/// 与 stdin null 双保险——stdin 管"读输入的"，这些 env 管"检测终端/配置的"。
const NON_INTERACTIVE_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),      // git 不提示输凭据，直接失败
    ("GIT_EDITOR", "true"),            // git 编辑器（commit/rebase -i）立即退出
    ("EDITOR", "true"),                // 通用编辑器
    ("VISUAL", "true"),                // 通用编辑器（部分工具优先读它）
    ("CI", "true"),                    // npm/yarn 等检测 CI 走非交互模式
    ("npm_config_yes", "true"),        // npm init / 安装确认默认 yes
    ("PIP_NO_INPUT", "1"),             // pip 不提示确认
    ("DEBIAN_FRONTEND", "noninteractive"), // apt 不交互
];

/// 本地进程执行后端（Rust 侧补充实现；Java 侧由各 sandbox 提供真实后端）。
///
/// Windows 走 `cmd /C`，其余走 `sh -c`；输出超过 [`LocalShellBackend::MAX_OUTPUT_CHARS`]
/// 截断并置 `truncated`。
///
/// 非交互约束：子进程 stdin 接 null + 注入 [`NON_INTERACTIVE_ENV`]——
/// 交互式命令（等待确认/密码/编辑器）快速失败而非挂到超时。
pub struct LocalShellBackend {
    max_output_chars: usize,
    /// 执行锚定目录（沙箱根）：设置后每次执行 `current_dir` 到该目录，
    /// `working_directory` 相对路径在此之下解析（对齐 Java 沙箱 execute 语义）。
    root: Option<std::path::PathBuf>,
}

impl LocalShellBackend {
    /// 本地后端的单次输出上限（字符）。
    pub const MAX_OUTPUT_CHARS: usize = 30_000;

    /// 默认上限的后端（无锚定，继承进程 cwd；仅测试/工具内部使用）。
    pub fn new() -> Self {
        Self {
            max_output_chars: Self::MAX_OUTPUT_CHARS,
            root: None,
        }
    }

    /// 自定义输出上限。
    pub fn with_max_output_chars(max_output_chars: usize) -> Self {
        Self {
            max_output_chars,
            root: None,
        }
    }

    /// 锚定到指定根目录（生产装配用）：所有命令在该目录下执行，
    /// 工具层已拒绝绝对路径 / `~` / `..` 的 working_directory，二者共同构成沙箱边界。
    pub fn new_anchored(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            max_output_chars: Self::MAX_OUTPUT_CHARS,
            root: Some(root.into()),
        }
    }
}

impl Default for LocalShellBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// 解码子进程输出：UTF-8 严格解码优先（git/现代工具链输出 UTF-8）；
/// 失败时 Windows 按 GBK 兜底（中文系统 cmd/PowerShell 5.x 输出 ANSI/GBK），
/// 其余平台 lossy UTF-8。stdout 与 stderr 分开解码，避免混合编码互相污染。
pub(super) fn decode_process_output(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) if cfg!(windows) => {
            let (cow, _, _) = encoding_rs::GBK.decode(bytes);
            cow.into_owned()
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[async_trait::async_trait]
impl ShellBackend for LocalShellBackend {
    async fn execute(&self, command: &str, timeout_secs: u64) -> ExecuteResponse {
        use tokio::io::AsyncReadExt;
        use tokio::process::Command;

        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(command);
            // CREATE_NO_WINDOW：桌面应用里执行 shell 不弹 cmd 黑窗（每次
            // 工具调用闪一个窗口，体验极差）。
            #[cfg(windows)]
            {
                c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c").arg(command);
            c
        };
        cmd.kill_on_drop(true)
            // stdin 接 null：交互式命令（等待确认/密码/REPL）读 stdin 立即 EOF，
            // 要么退出要么走默认值——不会挂到超时才被掐（对齐 remote_shell 的
            // 非交互约束：命令必须非交互、有界、能自行结束）。
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // 已知工具的交互入口全部关掉：凭据提示、编辑器、包管理确认。
        for (key, value) in NON_INTERACTIVE_ENV {
            cmd.env(key, value);
        }
        if let Some(root) = &self.root {
            cmd.current_dir(root);
        }

        // spawn + 独立任务收集管道：超时被杀时已产出的输出仍可回收
        // （`timeout(cmd.output())` 会在掐断时连同已读输出一起丢弃）。
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                return ExecuteResponse {
                    output: format!("命令启动失败：{e}"),
                    exit_code: None,
                    truncated: false,
                };
            }
        };
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buf).await;
            }
            buf
        });
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buf).await;
            }
            buf
        });

        let status = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await;
        let timed_out = status.is_err();
        if timed_out {
            // wait 的 future 被 drop 后 kill_on_drop 兜底终止；显式 kill 加速管道 EOF。
            let _ = child.kill().await;
        }
        // 进程终止（或已死）后管道 EOF，收集任务必然结束。
        let stdout_bytes = stdout_task.await.unwrap_or_default();
        let stderr_bytes = stderr_task.await.unwrap_or_default();

        let mut text = decode_process_output(&stdout_bytes);
        text.push_str(&decode_process_output(&stderr_bytes));
        if timed_out {
            text.push_str(&format!(
                "\n[命令执行超时（{timeout_secs}s），进程已终止；以上为终止前已产出的部分输出。长命令可用 timeout 参数调大上限后重试。若命令卡在交互输入（确认/密码/编辑器），请改用非交互方式重跑（-y/--yes、管道输入、环境变量）。]"
            ));
        }
        let mut truncated = false;
        if text.chars().count() > self.max_output_chars {
            text = text.chars().take(self.max_output_chars).collect();
            truncated = true;
        }
        ExecuteResponse {
            output: text,
            exit_code: if timed_out {
                None
            } else {
                match status {
                    Ok(Ok(s)) => s.code(),
                    _ => None,
                }
            },
            truncated,
        }
    }
}

/// `execute` 工具（对应 Java `ShellExecuteTool`，工具名 `execute`）。
pub struct ShellExecuteTool {
    backend: Arc<dyn ShellBackend>,
}

impl ShellExecuteTool {
    /// 绑定执行后端。
    pub fn new(backend: Arc<dyn ShellBackend>) -> Self {
        Self { backend }
    }

    /// 工具名。
    pub const NAME: &'static str = "execute";

    /// working_directory 拼接（对齐 Java `commandWithWorkingDirectory`）。
    pub fn command_with_working_directory(
        working_directory: &str,
        command: &str,
        windows: bool,
    ) -> String {
        if windows {
            format!(
                "cd /d \"{}\" && {}",
                working_directory.replace('"', "\"\""),
                command
            )
        } else {
            format!("cd '{}' && {}", working_directory.replace('\'', "'\\''"), command)
        }
    }
}

#[async_trait::async_trait]
impl Tool for ShellExecuteTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Execute a shell command. Use for git, npm, build, test, and other terminal operations. \
Returns combined output and exit code. On timeout the process is killed and the partial output \
produced so far is returned with a timeout notice — retry with a larger `timeout` for long-running \
commands (default 30s). Commands MUST be non-interactive and bounded: stdin is detached (null) and \
interactive prompts (confirmations, passwords, editors) fail fast instead of hanging — use \
non-interactive flags (-y/--yes), piped input, or env vars instead. If a dedicated tool exists \
(e.g., read_file, write_file), you MUST use it instead of shell commands."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "working_directory": {
                    "type": "string",
                    "description": "Working directory (relative to workspace root, optional)"
                },
                "timeout": {
                    "type": "integer",
                    "description": "Timeout in seconds (default: 30)"
                }
            },
            "required": ["command"]
        })
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let command = match string_param(&input, "command") {
            Ok(c) => c,
            Err(output) => return Ok(output),
        };
        let mut effective = command;
        if let Some(wd) = optional_string(&input, "working_directory") {
            let wd = wd.trim().to_string();
            let windows_drive = wd.len() >= 2 && wd.as_bytes()[1] == b':';
            if wd.starts_with('/')
                || wd.starts_with('\\')
                || wd.starts_with('~')
                || windows_drive
                || wd.contains("..")
            {
                return Ok(ToolOutput::error(
                    "working_directory must be a relative path within the workspace \
(absolute paths, '~', and '..' are not allowed).",
                ));
            }
            effective = Self::command_with_working_directory(&wd, &effective, cfg!(windows));
        }
        let timeout_secs = optional_i64(&input, "timeout")
            .filter(|t| *t > 0)
            .unwrap_or(30) as u64;

        let result = self.backend.execute(&effective, timeout_secs).await;
        let mut sb = String::new();
        sb.push_str(&format!("Exit code: {}", result.exit_code.map_or("null".into(), |c| c.to_string())));
        sb.push('\n');
        if !result.output.trim().is_empty() {
            sb.push('\n');
            sb.push_str(&result.output);
        }
        if result.truncated {
            sb.push_str("\n(output was truncated)");
        }
        let outcome = if result.exit_code.is_none() {
            ToolExecutionOutcome::Unknown
        } else if result.is_success() {
            ToolExecutionOutcome::Succeeded
        } else {
            ToolExecutionOutcome::Failed
        };
        let details = ToolExecutionDetails {
            kind: "shell".into(),
            outcome,
            exit_code: result.exit_code,
            output_truncated: result.truncated,
        };
        let state = if result.is_success() {
            ToolResultState::Success
        } else {
            ToolResultState::Error
        };
        Ok(ToolOutput {
            content: sb,
            state,
            execution_details: Some(details),
            images: Vec::new(),
        })
    }
}
