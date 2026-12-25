//! 把 IDE 的 MCP 语义工具适配为 AgentScope 工具，进程内注入 ox-hareness。
//!
//! 元数据来自 [`ide_mcp::ToolRegistry::tools`]，执行走 [`ide_mcp::ToolRegistry::call`]
//! （同步阻塞，内部 `block_on`——适配器用 `spawn_blocking` 桥接，避免在 async
//! 上下文里嵌套阻塞）。信任语义沿用 MCP 侧：项目受信任时写工具才可用。

use crate::mcp::Registry;
use crate::Host;
use agentscope_acp::{OxHostContext, OxToolProvider, set_ox_tool_provider};
use agentscope_core::{Tool, ToolOutput};
use ide_core::CancellationToken;
use ide_mcp::ToolRegistry;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// 一个 IDE 语义工具：元数据来自 `tools/list`，执行走 `ToolRegistry::call`。
struct IdeTool {
    registry: Arc<Registry>,
    project: PathBuf,
    meta: ide_mcp::Tool,
}

#[async_trait::async_trait]
impl Tool for IdeTool {
    fn name(&self) -> &str {
        &self.meta.name
    }
    fn description(&self) -> &str {
        &self.meta.description
    }
    fn parameters(&self) -> Value {
        self.meta.input_schema.clone()
    }
    fn is_read_only(&self) -> bool {
        self.meta.read_only
    }
    async fn call(&self, input: Value) -> Result<ToolOutput, agentscope_core::Error> {
        let registry = self.registry.clone();
        let project = self.project.clone();
        let name = self.meta.name.clone();
        let arguments = if input.is_object() { input.to_string() } else { "{}".to_owned() };
        // `call` 内部 block_on 宿主 runtime，必须离开 async worker 线程再调。
        let result = tokio::task::spawn_blocking(move || {
            registry.call(&project, &name, &arguments, CancellationToken::new())
        })
        .await;
        let text = match result {
            Ok(Ok(text)) => text,
            Ok(Err(ide_mcp::ToolCallError::UnknownTool(name))) => {
                return Ok(ToolOutput::error(format!("unknown tool: {name}")));
            }
            Ok(Err(ide_mcp::ToolCallError::Failed(message)) ) => {
                return Ok(ToolOutput::error(message));
            }
            Err(join) => return Ok(ToolOutput::error(format!("tool task failed: {join}"))),
        };
        Ok(ToolOutput::ok(text))
    }
}

/// 按任务工作目录挑项目：worktree 是项目目录的子目录，取包含 `cwd` 的最深已打开项目。
fn project_for(host: &Host, cwd: &std::path::Path) -> Option<PathBuf> {
    host.projects()
        .iter()
        .filter(|p| !p.light && cwd.starts_with(p.root.as_path()))
        .max_by_key(|p| p.root.components().count())
        .map(|p| p.root.clone())
}

/// 项目环境简报：复用 ide-run 的多语言检测（package.json scripts / Cargo.toml /
/// pom.xml / build.gradle / go.mod / pyproject / Makefile / CMake 等），把可跑
/// 配置清单拼成系统提示词节——agent 开局即知项目类型与可用运行配置，不必拿
/// 目录树瞎摸，也不会用 shell 拼启动命令绕过 IDE 进程簿记。
fn project_brief(root: &std::path::Path) -> Option<String> {
    let configs = ide_run::detect(root);
    if configs.is_empty() {
        return None;
    }
    let mut brief = String::from(
        "\n## 当前项目环境（IDE 检测）\n\
         - 启动/调试一律走 run 配置（get_run_configurations → execute_run_configuration），\n\
         不要用 shell 拼启动命令——IDE 负责进程簿记，shell 起的进程你停不掉。\n\
         - 大型项目（Rust/Java/Go 多模块）首次构建常见 5-10 分钟：编译期持续输出属正常，\n\
         耐心等待命令自然结束，不要中途判定卡死/超时而取消；增量构建通常秒级。\n\
         - 自动检测到的配置按目录分组摘要如下：\n",
    );
    brief.push_str(&summarize_configs(&configs));
    Some(brief)
}

/// 检测到的配置压缩成几行：非测试配置按（kind, cwd）分组、每组一行只列前几个名字，
/// 测试配置单独一行。原先按检测顺序取前 20 条逐条展开命令行与 cwd——多子项目仓库里
/// 排在后面的 cargo/maven 配置被 npm 脚本全部挤掉，篇幅却被重复的命令行占满。
fn summarize_configs(configs: &[ide_run::RunConfig]) -> String {
    const MAX_NAMES_PER_GROUP: usize = 6;
    const MAX_TEST_NAMES: usize = 8;

    let mut groups: Vec<((String, String), Vec<&str>)> = Vec::new();
    for c in configs.iter().filter(|c| !c.is_test) {
        let cwd = c.cwd.as_ref().map(|p| p.0.display().to_string()).unwrap_or_default();
        let key = (c.kind.clone(), cwd);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, names)) => names.push(c.name.as_str()),
            None => groups.push((key, vec![c.name.as_str()])),
        }
    }

    let mut out = String::new();
    for ((kind, cwd), names) in &groups {
        // 子目录项目的名字带「相对路径: 」前缀（如 `apps/web: build`），全组一致时剥掉。
        let prefix = names[0]
            .split_once(": ")
            .map(|(p, _)| format!("{p}: "))
            .filter(|p| names.iter().all(|n| n.starts_with(p.as_str())));
        let shown: Vec<&str> = names
            .iter()
            .take(MAX_NAMES_PER_GROUP)
            .map(|n| prefix.as_ref().map_or(*n, |p| &n[p.len()..]))
            .collect();
        let more = (names.len() > MAX_NAMES_PER_GROUP)
            .then(|| format!(" …+{}", names.len() - MAX_NAMES_PER_GROUP))
            .unwrap_or_default();
        let at = if cwd.is_empty() { "." } else { cwd.as_str() };
        out.push_str(&format!(
            "- [{kind}] {at}（{} 个）：{}{more}\n",
            names.len(),
            shown.join(" · ")
        ));
    }

    let tests: Vec<&str> = configs.iter().filter(|c| c.is_test).map(|c| c.name.as_str()).collect();
    if !tests.is_empty() {
        let shown = tests.iter().take(MAX_TEST_NAMES).copied().collect::<Vec<_>>().join(" · ");
        let more = (tests.len() > MAX_TEST_NAMES)
            .then(|| format!(" …+{}", tests.len() - MAX_TEST_NAMES))
            .unwrap_or_default();
        out.push_str(&format!("- 测试配置（{} 个）：{shown}{more}\n", tests.len()));
    }

    out.push_str(&format!(
        "- 共 {} 个配置分 {} 组；完整清单（命令行、cwd、isTest）与用户自定义配置用 get_run_configurations 现查\n",
        configs.len(),
        groups.len()
    ));
    out
}

/// 全局记忆锚 `~/.oxidea/agent`（用户级、跨项目）：未命中项目的会话也注入，
/// 让 agent 在任意目录都带跨项目常识。home 不可得时返回 None（降级不接全局层）。
fn user_memory_root() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| home.join(".oxidea").join("agent"))
}

/// 构造工具提供者：未命中项目或项目不可用时返回空工具集与无项目记忆锚点
/// （agent 优雅降级为文件 + shell；全局记忆层不受影响）。
pub fn ox_tool_provider(host: Arc<Host>) -> OxToolProvider {
    Arc::new(move |cwd| {
        let Some(project) = project_for(&host, cwd) else {
            return OxHostContext { tools: Vec::new(), memory_root: None, user_memory_root: user_memory_root(), project_brief: None, ide_snapshot: None };
        };
        let registry = Arc::new(Registry::new(host.clone()));
        let tools = match registry.tools(&project) {
            Ok(tools) => tools
                .into_iter()
                .map(|meta| {
                    Arc::new(IdeTool { registry: registry.clone(), project: project.clone(), meta })
                        as Arc<dyn Tool>
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        // 数据库面板连接 → db_query/db_dml 工具（复用面板连接池与密码管理，
        // 无连接时为空不注册）。
        let mut tools = tools;
        tools.extend(crate::ox_db_tools::db_tools(host.clone(), cwd));
        // SSH 配置（Settings › Tools › SSH Configurations）→ ssh_exec 工具（复用 SshManager
        // 的会话与凭据管理，Agent 不接触密码、每次调用走用户确认；无配置时为空不注册）。
        tools.extend(crate::ox_ssh_tools::ssh_tools(host.clone()));
        // 记忆锚 `<项目根>/.oxidea/agent`：与 memory_save 工具同根，跨 worktree 共享项目记忆。
        // 记忆是 per-user 状态：确保它留在版本库之外（与 /shelf/、/changelists.json 同一套机制）。
        let memory_root = ide_core::project_dir::path(&project, "agent");
        if let Err(e) =
            ide_vcs::changelists::ensure_ignored(&ide_core::project_dir::path(&project, ""), &["/agent/"])
        {
            tracing::warn!("could not update .oxidea/.gitignore: {e}");
        }
        let project_brief = project_brief(&project);
        // 每轮 IDE 现场快照（B7）：prompt 时现查聚焦文件/选区/诊断，注入用户消息
        // 首部。回调捕获 host + project，在 agent 运行时同步读宿主状态。
        let snapshot_host = host.clone();
        let snapshot_project = project.clone();
        let ide_snapshot: Option<agentscope_acp::IdeSnapshot> =
            Some(Arc::new(move || snapshot_host.ide_snapshot_text(&snapshot_project)));
        OxHostContext { tools, memory_root: Some(memory_root), user_memory_root: user_memory_root(), project_brief, ide_snapshot }
    })
}

/// 宿主启动时安装一次：此后进程内 ox-hareness 会话自动获得 IDE 语义工具。
pub fn install_ox_tools(host: Arc<Host>) {
    set_ox_tool_provider(ox_tool_provider(host));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 简报分组压缩：同（kind, cwd）的非测试配置合为一行、不再逐条展开命令行；测试配置
    /// 单独一行；尾行给出总数并指向 get_run_configurations。
    #[test]
    fn project_brief_groups_configs_and_lists_tests() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"name":"demo","scripts":{"build":"tsc","dev":"vite","lint":"eslint .","test":"vitest run"}}"#,
        )
        .unwrap();
        let configs = ide_run::detect(tmp.path());
        let tests = configs.iter().filter(|c| c.is_test).count();
        let runs = configs.len() - tests;
        assert!(tests >= 1 && runs >= 3, "package.json 脚本都应被检测到: {configs:?}");
        let brief = project_brief(tmp.path()).expect("有配置必有简报");
        assert!(brief.contains("- [npm] "), "{brief}");
        assert!(brief.contains(&format!("（{runs} 个）：")), "非测试脚本按 cwd 合为一行: {brief}");
        for name in ["build", "dev", "lint"] {
            assert!(brief.contains(name), "{brief}");
        }
        assert!(
            brief.contains(&format!("- 测试配置（{tests} 个）：")),
            "测试配置单独一行: {brief}"
        );
        assert!(!brief.contains("— `"), "不再逐条展开命令行: {brief}");
        assert!(brief.contains(&format!("共 {} 个配置分 1 组", configs.len())), "{brief}");
        assert!(brief.contains("get_run_configurations"), "{brief}");
    }
}
