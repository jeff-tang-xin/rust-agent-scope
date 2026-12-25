//! HarnessAgent：`ReActAgent` 的 harness 编排外壳（对应 Java `agent.HarnessAgent`
//! 与 `HarnessAgentBuilderSupport`）。
//!
//! 职责（对齐 Java `buildInstance` 装配顺序，裁剪到已实现组件）：
//! 1. 独立 toolkit（`Toolkit::copy` 语义——子代理工厂各自拷贝，不与用户工具串扰）；
//! 2. workspace 装配（显式 manager > 显式路径 > 默认 `.agents/<agent_id>/workspace`）；
//! 3. 从 `workspace/subagents/*.md` 加载声明式子代理 + 固定 `general-purpose` 条目
//!    + 自定义工厂条目，注册进 [`DefaultAgentManager`]；
//! 4. 默认任务仓库 [`WorkspaceTaskRepository`]（workspace 持久化 + 孤儿清扫）；
//! 5. 计划模式（[`PlanModeManager`]，路径记录进会话状态）。
//!
//! 与 Java 的有意差异（后续批次补齐，见 lib.rs 与 ARCHITECTURE.md §3.11）：
//! - **子代理工厂构建 [`ReActAgent`] 而非递归构建 `HarnessAgent`**：Java 递归装配
//!   完整 harness（workspace 上下文中间件、filesystem 工具、skill 等）；Rust 侧这些
//!   包未复刻，子代理只注入系统提示（声明 AGENTS.md/inline body + 子代理上下文节），
//!   workspace 上下文（AGENTS.md/MEMORY.md 自动注入）随 middleware 包批次补齐；
//! - sandbox / skill / MCP / teams / filesystem 工具 / CompactionMiddleware 不在本批；
//! - `SubagentsMiddleware`（task 工具接线）随 middleware 包批次实现；
//! - `workspace_for` 本地模式无 per-user 命名空间（lib.rs 已声明），共享同一 manager。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentscope_core::agent::ReActAgent;
use agentscope_core::context::RuntimeContext;
use agentscope_core::message::Msg;
use agentscope_core::middleware::Middleware;
use agentscope_core::model::Model;
use agentscope_core::session::SessionLogStore;
use agentscope_core::state::AgentStateStore;
use agentscope_core::permission::PermissionContextState;
use agentscope_core::tool::Toolkit;
use tokio::sync::{broadcast, mpsc};

use crate::compaction::{compact_in_state, CompactionConfig, ConversationCompactor};
use agentscope_core::agent::IterationHook;
use crate::memory::MemoryFlushManager;
use crate::plan::{PlanModeManager, PlanModeMiddleware};
use crate::tools::{
    DEFAULT_MAX_ITERS, PlanExitTool, PlanWriteTool, ProcessFactsMiddleware, SelfReviewTool,
    SelfStateConfig, SelfStateTool, UpdatePlanTool,
};
use crate::subagent::{
    AgentSpecLoader, DefaultAgentManager, SubagentDeclaration, SubagentEntry,
    SubagentFactory, WorkspaceMode,
};
use crate::subagents_middleware::SubagentsMiddleware;
use crate::task::{TaskRepository, WorkspaceTaskRepository};
use crate::tools_agent_spawn::{
    AgentListTool, AgentSendTool, AgentSpawnCore, AgentSpawnTool, SubagentEvent,
};
use crate::workspace::WorkspaceManager;

// 模块布局：子代理构造的纯函数与工厂在 `agent/factories.rs`；本文件保留
// `HarnessAgent` 及其构建器。对外路径不变。
mod factories;

pub use factories::{
    allowlisted_inherited_toolkit, build_subagent_sys_prompt, derive_child_session_id,
    resolve_declared_sys_prompt_base, resolve_declared_workspace, sanitize_identifier,
};
pub(crate) use factories::{build_declared_factory, build_general_purpose_factory};

/// 注入每个子代理系统提示的上下文节（逐字对齐 Java `SUBAGENT_CONTEXT_SECTION`）：
/// 确立叶子工人的身份、规则、输出格式与禁止行为。任务本身作为首条用户消息投递，
/// 不在此重复。
pub const SUBAGENT_CONTEXT_SECTION: &str = r#"# Subagent Context

You are a **subagent** spawned by the main agent for a specific task.

## Your Role
- Complete the assigned task. That's your entire purpose.
- You are NOT the main agent. Don't try to be.

## Rules
1. **Stay focused** — Do your assigned task, nothing else
2. **Complete the task** — Your final message will be automatically reported to the main agent
3. **Don't initiate** — No heartbeats, no proactive actions, no side quests
4. **Be ephemeral** — You may be terminated after task completion. That's fine.
5. **Recover from truncated tool output** — If you see `[truncated: output exceeded context limit]`, re-read only what you need using smaller chunks (read with offset/limit, or targeted grep/head/tail) instead of full re-reads
6. **Land everything in your final message** — It is the ONLY thing the main agent receives. Every conclusion, finding, and answer must be in it, and there must be no tool calls after it: your run ends there
7. **Cite evidence** — Back each claim with `path:line` references (e.g. `src/Main.java:42`) so the main agent can verify without re-reading
8. **No report files** — Do not write your results to a file as the deliverable; the main agent reads your final text message only. Write files only when the task itself asks for them

## Output Format
When complete, your final response should include:
- What you accomplished or found
- Any relevant details the main agent should know
- Keep it concise but informative

## What You DON'T Do
- NO user conversations (that's the main agent's job)
- NO spawning further subagents — you are a leaf worker
- NO pretending to be the main agent
- Return plain text results; let the main agent deliver them to the user
"#;

/// `general-purpose` 子代理的基础提示（对齐 Java `GENERAL_PURPOSE_BASE_PROMPT`）。
pub const GENERAL_PURPOSE_BASE_PROMPT: &str = "You are a highly capable general-purpose subagent.";

/// `general-purpose` 条目名（对齐 Java 固定条目）。
pub const GENERAL_PURPOSE_NAME: &str = "general-purpose";

/// MEMORY.md 注入系统提示的字符上限：超出按字符截断（UTF-8 安全），
/// 细节引导模型用 memory_search 查询每日台账。
const MEMORY_INJECT_CHARS: usize = 12_000;

/// 全局记忆注入上限（对齐 Hermes Agent 的字符硬上限——文件即注入预算）：
/// 全局 MEMORY.md ~800 tok（2200 chars，方法论/环境事实）、
/// USER.md ~500 tok（1375 chars，用户偏好/工作习惯/情绪模式）。
/// 超限不截断写入而是报错（错误驱动策展），截断只发生在读取注入侧兜底。
pub(crate) const GLOBAL_MEMORY_INJECT_CHARS: usize = 2_200;
pub(crate) const USER_PROFILE_INJECT_CHARS: usize = 1_375;

/// 知识库索引注入上限：`knowledge/_index.md` 只该是每文件一行的紧凑索引，
/// 超限截断兜底（正文按需 read_file/memory_search）。
pub(crate) const KNOWLEDGE_INDEX_INJECT_CHARS: usize = 800;

/// 读一个记忆文件并按字符上限截断（UTF-8 安全）；文件不存在或为空返回 None。
/// 三个档案（项目 MEMORY.md / 全局 MEMORY.md / USER.md）共用同一读取语义。
fn memory_section(root: &std::path::Path, file: &str, limit: usize) -> Option<String> {
    let md = std::fs::read_to_string(root.join(file)).ok()?;
    let md = md.trim();
    (!md.is_empty()).then(|| {
        let mut injected = md.to_owned();
        if injected.chars().count() > limit {
            injected = injected.chars().take(limit).collect();
            injected.push_str("\n…（已截断，细节用 memory_search 查询）");
        }
        injected
    })
}

/// 双层记忆注入（全局在前、项目在后）：全局档案是跨项目常识（未命中项目也
/// 注入），项目档案是本仓库动态知识。无任何档案时提示词原样返回（KV-cache
/// 纪律：注入内容在会话中不重写，只在会话启动/压缩恢复点计算）。
/// 提取为纯函数便于直接单测注入顺序与空档。
fn apply_memory_injection(
    prompt: &str,
    user_ws: Option<&WorkspaceManager>,
    project_ws: Option<&WorkspaceManager>,
) -> String {
    let mut sections = Vec::new();
    if let Some(ws) = user_ws {
        if let Some(seg) = memory_section(ws.root(), "USER.md", USER_PROFILE_INJECT_CHARS) {
            sections.push(format!("### 已载入的用户档案 USER.md\n{seg}"));
        }
        if let Some(seg) = memory_section(ws.root(), "MEMORY.md", GLOBAL_MEMORY_INJECT_CHARS) {
            sections.push(format!("### 已载入的全局 MEMORY.md\n{seg}"));
        }
    }
    if let Some(ws) = project_ws {
        if let Some(seg) = memory_section(ws.root(), "MEMORY.md", MEMORY_INJECT_CHARS) {
            sections.push(format!("### 已载入的 MEMORY.md\n{seg}"));
        }
        // 知识库索引：策展时按主题归档的 knowledge/ 目录目录页——开局让模型
        // 知道库里有何物，正文按需 read_file / memory_search 兜底检索。
        if let Some(seg) = memory_section(
            ws.root(),
            "knowledge/_index.md",
            KNOWLEDGE_INDEX_INJECT_CHARS,
        ) {
            sections.push(format!("### 知识库索引 knowledge/\n{seg}"));
        }
    }
    if sections.is_empty() {
        prompt.to_owned()
    } else {
        format!("{prompt}\n{}\n", sections.join("\n"))
    }
}

/// `general-purpose` 条目描述（对齐 Java 固定描述）。
pub const GENERAL_PURPOSE_DESCRIPTION: &str = "General-purpose subagent with same capabilities as the main agent. Use for any isolated task that can be fully delegated.";

/// 子代理模型覆盖解析器：按声明里的模型名解析出模型实例；返回 `None` 回落父模型。
pub type ModelResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn Model>> + Send + Sync>;

// -----------------------------------------------------------------
//  HarnessAgent
// -----------------------------------------------------------------

/// Harness 编排外壳：包装 [`ReActAgent`]，附加 workspace、计划模式、子代理管理
/// 与任务仓库（对应 Java `HarnessAgent`）。
pub struct HarnessAgent {
    delegate: Arc<ReActAgent>,
    agent_id: String,
    default_session_id: Option<String>,
    subagents_middleware: Option<Arc<SubagentsMiddleware>>,
    workspace_manager: Option<Arc<WorkspaceManager>>,
    plan_mode_manager: Option<Arc<PlanModeManager>>,
    subagent_manager: Option<Arc<DefaultAgentManager>>,
    /// 子代理派发核心（agent_spawn / send / list 三工具共享；子智能体生命周期
    /// 事件经 [`HarnessAgent::subagent_events`] 对外暴露）。禁用/叶子模式时 `None`。
    agent_spawn_core: Option<Arc<AgentSpawnCore>>,
    task_repository: Option<Arc<dyn TaskRepository>>,
    /// 手动压缩（[`HarnessAgent::compact_now`]）所需的运行时：与迭代钩子共用
    /// 同一 compactor/config/窗口（build 时一并构造；压缩禁用则为 None）。
    compaction: Option<Arc<CompactionRuntime>>,
}

/// 压缩运行时：`build()` 里构造迭代钩子时顺带留存，供手动 `/compact` 复用。
struct CompactionRuntime {
    compactor: Arc<ConversationCompactor>,
    config: CompactionConfig,
    window: usize,
    /// 压缩恢复包的黑板数据源（蓝本 §7）：None = 恢复包只有自查引导。
    blackboard: Option<crate::blackboard::BlackboardStore>,
}

impl HarnessAgent {
    /// 单轮调用（会话 id 缺省回落 `default_session_id` / agent id）。
    pub async fn call(
        &self,
        runtime: RuntimeContext,
        msg: Msg,
    ) -> Result<Msg, agentscope_core::Error> {
        let runtime = self.ensure_session_defaults(runtime);
        self.delegate.call_with_context(runtime, msg).await
    }

    /// 流式调用：返回事件接收端（会话 id 缺省规则同 [`HarnessAgent::call`]）。
    /// 执行句柄在此丢弃（detach）；需要中断能力的调用方直接用
    /// `delegate().stream_events_with_context` 拿句柄。
    pub async fn stream_events(
        &self,
        runtime: RuntimeContext,
        msg: Msg,
    ) -> Result<mpsc::Receiver<agentscope_core::event::AgentEvent>, agentscope_core::Error> {
        let runtime = self.ensure_session_defaults(runtime);
        let (rx, _task) = self
            .delegate
            .stream_events_with_context(runtime, msg)
            .await?;
        Ok(rx)
    }

    /// 运行中插入消息（steer）：ReAct 循环在下一步开始前注入（对应 Java
    /// `pushSteer`）。调用已结束则留在队列里，由调用方结算时取走。
    pub fn push_steer(&self, session_id: impl Into<String>, msg: Msg) {
        self.delegate.push_steer(session_id, msg);
    }

    /// 会话 id 缺省：`RuntimeContext.session_id` > builder 的 `default_session_id` >
    /// agent id（对齐 Java `ensureSessionDefaults` 的会话部分；workspace 属性袋注入
    /// 随 SubagentsMiddleware 批次补齐）。
    fn ensure_session_defaults(&self, mut runtime: RuntimeContext) -> RuntimeContext {
        let blank = runtime.session_id().is_none_or(|id| id.trim().is_empty());
        if blank {
            let fallback = self
                .default_session_id
                .clone()
                .unwrap_or_else(|| self.agent_id.clone());
            runtime = runtime.with_session_id(fallback);
        }
        runtime
    }

    /// 取某会话的 workspace 管理器。本地模式无 per-user 命名空间（lib.rs 差异
    /// 声明），恒返回装配时的共享 manager。
    pub fn workspace_for(
        &self,
        _user_id: Option<&str>,
        _session_id: &str,
    ) -> Result<Arc<WorkspaceManager>, String> {
        self.workspace_manager
            .clone()
            .ok_or_else(|| "workspace is not configured".to_string())
    }

    /// 进入计划模式（幂等）：置位会话状态标志并补默认计划文件路径，返回路径。
    pub fn enter_plan_mode(
        &self,
        user_id: Option<&str>,
        session_id: &str,
    ) -> Result<String, String> {
        let Some(plan) = &self.plan_mode_manager else {
            return Err("plan mode is not enabled on this agent".to_string());
        };
        let mut state = self
            .delegate
            .agent_state_for(user_id, session_id)
            .map_err(|error| error.to_string())?;
        let path = plan.enter(&mut state);
        self.delegate
            .save_agent_state_for(user_id, session_id, &state)
            .map_err(|error| error.to_string())?;
        Ok(path)
    }

    /// 退出计划模式（回到 BUILD，幂等）：仅清标志，保留计划文件路径供参考。
    pub fn exit_plan_mode(&self, user_id: Option<&str>, session_id: &str) -> Result<(), String> {
        let Some(plan) = &self.plan_mode_manager else {
            return Err("plan mode is not enabled on this agent".to_string());
        };
        let mut state = self
            .delegate
            .agent_state_for(user_id, session_id)
            .map_err(|error| error.to_string())?;
        plan.exit(&mut state);
        self.delegate
            .save_agent_state_for(user_id, session_id, &state)
            .map_err(|error| error.to_string())
    }

    /// 会话是否处于计划模式。
    pub fn is_plan_mode_active(&self, user_id: Option<&str>, session_id: &str) -> bool {
        let Some(plan) = &self.plan_mode_manager else {
            return false;
        };
        self.delegate
            .agent_state_for(user_id, session_id)
            .ok()
            .as_ref()
            .is_some_and(|state| plan.is_plan_active(Some(state)))
    }

    /// 当前会话关联的计划文件路径（未启用计划模式时返回 `None`）。
    pub fn plan_file_path(&self, user_id: Option<&str>, session_id: &str) -> Option<String> {
        let plan = self.plan_mode_manager.as_ref()?;
        let state = self.delegate.agent_state_for(user_id, session_id).ok();
        Some(plan.plan_file_path(state.as_ref()))
    }

    /// 清空某会话的对话上下文（身份与非对话状态保留；不取消进行中的调用）。
    pub fn clear_context(&self, user_id: Option<&str>, session_id: &str) -> Result<(), String> {
        self.delegate
            .clear_context_for(user_id, session_id)
            .map_err(|error| error.to_string())
    }

    /// 手动强制压缩某会话的对话上下文（`/compact` 命令入口）：以 forced=true
    /// 跑一次与迭代钩子相同的压缩逻辑（摘要模型蒸馏旧消息为一条摘要），
    /// 返回压缩说明（如「57 条消息合并为 1 条摘要」）。
    ///
    /// 与自动压缩的区别：无视触发阈值直接压（`/compact` 的语义就是「现在压」）；
    /// 不发事件（调用方——ACP 层——自行向 client 发 `compaction_update` 帧）。
    /// 无可压缩内容（对话为空 / 全为系统与合成消息）返回 `Ok(None)`。
    pub async fn compact_now(
        &self,
        user_id: Option<&str>,
        session_id: &str,
    ) -> Result<Option<String>, String> {
        let Some(compaction) = &self.compaction else {
            return Err("上下文压缩未启用".into());
        };
        // 管理性访问拿状态克隆（Legacy 模式），压缩后写回——/compact 只在
        // 空闲 turn 发出（ACP 层 busy 防重入），与运行中 call 无并发写。
        let state = self
            .delegate
            .agent_state_for(user_id, session_id)
            .map_err(|error| error.to_string())?;
        let shared = Arc::new(std::sync::Mutex::new(state));
        let rc = RuntimeContext::new().with_session_id(session_id.to_owned());
        let detail = compact_in_state(
            &rc,
            &compaction.compactor,
            &compaction.config,
            &shared,
            compaction.window,
            true,
            None,
            compaction.blackboard.as_ref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        if detail.is_some() {
            let compacted = shared.lock().unwrap_or_else(|error| error.into_inner());
            self.delegate
                .save_agent_state_for(user_id, session_id, &compacted)
                .map_err(|error| error.to_string())?;
        }
        Ok(detail)
    }

    /// 淘汰全部槽位缓存（持久层保留）。
    pub fn clear_state_cache(&self) {
        self.delegate.clear_state_cache();
    }

    /// 关停：中止后台任务执行体（对应 Java `close()` 的任务仓库 shutdown）。
    pub fn close(&self) {
        if let Some(repo) = &self.task_repository {
            repo.shutdown();
        }
    }

    /// 被包装的 [`ReActAgent`]。
    pub fn delegate(&self) -> &Arc<ReActAgent> {
        &self.delegate
    }

    /// agent id（name 缺省 `ReActAgent`）。
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// workspace 管理器（未配置时 `None`）。
    pub fn workspace_manager(&self) -> Option<&Arc<WorkspaceManager>> {
        self.workspace_manager.as_ref()
    }

    /// 计划模式管理器（未启用时 `None`）。
    pub fn plan_mode_manager(&self) -> Option<&Arc<PlanModeManager>> {
        self.plan_mode_manager.as_ref()
    }

    /// 子代理管理器（禁用/叶子模式时 `None`）。
    pub fn subagent_manager(&self) -> Option<&Arc<DefaultAgentManager>> {
        self.subagent_manager.as_ref()
    }

    /// 子代理派发核心（禁用/叶子模式时 `None`）。
    pub fn agent_spawn_core(&self) -> Option<&Arc<AgentSpawnCore>> {
        self.agent_spawn_core.as_ref()
    }

    /// 订阅子智能体生命周期事件（[`SubagentEvent`]）：每次 spawn 带 task / send
    /// 发一对 Started → 终态。禁用/叶子模式时 `None`。宿主 / ACP 适配层在首个
    /// prompt 时订阅并映射为 IDE 时间线的 `subagent_update`。
    pub fn subagent_events(&self) -> Option<broadcast::Receiver<SubagentEvent>> {
        self.agent_spawn_core
            .as_ref()
            .map(|core| core.subscribe_events())
    }

    /// 子代理中间件（禁用/叶子模式时 `None`；测试与后续 gateway 接线用）。
    pub fn subagents_middleware(&self) -> Option<&Arc<SubagentsMiddleware>> {
        self.subagents_middleware.as_ref()
    }

    /// 任务仓库。
    pub fn task_repository(&self) -> Option<&Arc<dyn TaskRepository>> {
        self.task_repository.as_ref()
    }
}

// -----------------------------------------------------------------
//  Builder
// -----------------------------------------------------------------

/// [`HarnessAgent`] 构建器（对应 Java `HarnessAgent.Builder`，裁剪到已实现组件：
/// sandbox/skill/MCP/teams/filesystem 工具/compaction 等配置项随对应批次补齐）。
pub struct HarnessAgentBuilder {
    name: Option<String>,
    sys_prompt: Option<String>,
    model: Option<Arc<dyn Model>>,
    toolkit: Option<Toolkit>,
    max_iters: Option<usize>,
    workspace: Option<PathBuf>,
    workspace_manager: Option<Arc<WorkspaceManager>>,
    subagent_declarations: Vec<SubagentDeclaration>,
    custom_subagent_entries: Vec<SubagentEntry>,
    disable_subagents: bool,
    as_leaf_subagent: bool,
    task_repository: Option<Arc<dyn TaskRepository>>,
    state_store: Option<Arc<dyn AgentStateStore>>,
    session_log_store: Option<Arc<dyn SessionLogStore>>,
    default_session_id: Option<String>,
    enable_plan_mode: bool,
    plan_file_dir: Option<String>,
    /// plan 态场景提示词（透传给 `PlanModeMiddleware::with_plan_prompt`）。
    plan_prompt: Option<String>,
    middlewares: Vec<Arc<dyn Middleware>>,
    model_resolver: Option<ModelResolver>,
    /// 新会话的初始权限上下文（透传给 delegate ReActAgent，见
    /// `ReActAgentBuilder::permission_context`）；子代理工厂继承同一份快照。
    permission_context: Option<PermissionContextState>,
    /// 无审批通道（透传给 delegate ReActAgent，见
    /// `ReActAgentBuilder::without_permission_prompts`）：成员/子代理类 agent 用。
    no_permission_prompts: bool,
    /// 上下文压缩配置（默认开启，对齐 Java `CompactionConfig.builder().build()`；
    /// `disable_compaction` 置 None）。
    compaction_config: Option<CompactionConfig>,
    /// 记忆工作区（flush/consolidation 的落盘根）：`None` 用主工作区。
    /// studio 把它锚到 `<项目>/.ox`，与 memory_save 工具同根——记忆不落项目根。
    memory_workspace: Option<Arc<WorkspaceManager>>,
    /// 全局记忆工作区（用户级 `~/.oxidea/agent`，跨项目）：`None` 不接全局层。
    /// 启动时注入 USER.md（用户档案）+ 全局 MEMORY.md（方法论/环境事实），
    /// memory_save 的 `scope: "global"` 写到这里。与项目层相互独立。
    user_memory_workspace: Option<Arc<WorkspaceManager>>,
    /// 黑板存储（压缩恢复包的数据源，蓝本 §7）：`None` 恢复包只有自查引导。
    /// 与 memory_save/memory 中间件的黑板同一实例（同根 blackboard.json）。
    blackboard: Option<crate::blackboard::BlackboardStore>,
    /// 孤儿工具调用恢复策略（对应 Java `enablePendingToolRecovery`）：
    /// `Some(true)` 开启，`Some(false)` 关闭，`None` = 不指定（子代理继承父设置）。
    enable_pending_tool_recovery: Option<bool>,
}

impl HarnessAgentBuilder {
    /// 空构建器。
    pub fn new() -> Self {
        Self {
            name: None,
            sys_prompt: None,
            model: None,
            toolkit: None,
            max_iters: None,
            workspace: None,
            workspace_manager: None,
            subagent_declarations: Vec::new(),
            custom_subagent_entries: Vec::new(),
            disable_subagents: false,
            as_leaf_subagent: false,
            task_repository: None,
            state_store: None,
            session_log_store: None,
            default_session_id: None,
            enable_plan_mode: false,
            plan_file_dir: None,
            plan_prompt: None,
            middlewares: Vec::new(),
            model_resolver: None,
            permission_context: None,
            no_permission_prompts: false,
            compaction_config: Some(CompactionConfig::default()),
            memory_workspace: None,
            user_memory_workspace: None,
            blackboard: None,
            enable_pending_tool_recovery: None,
        }
    }

    /// agent 名（缺省 `ReActAgent`）。
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// 系统提示。
    pub fn sys_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.sys_prompt = Some(prompt.into());
        self
    }

    /// 模型（必填）。
    pub fn model(mut self, model: Arc<dyn Model>) -> Self {
        self.model = Some(model);
        self
    }

    /// 工具集（缺省空 toolkit；子代理工厂各自拷贝，不与用户工具串扰）。
    pub fn toolkit(mut self, toolkit: Toolkit) -> Self {
        self.toolkit = Some(toolkit);
        self
    }

    /// 最大迭代轮数。
    pub fn max_iters(mut self, max_iters: usize) -> Self {
        self.max_iters = Some(max_iters);
        self
    }

    /// 孤儿工具调用恢复策略（对应 Java `enablePendingToolRecovery`）。
    ///
    /// 开启后，历史里「有 tool_use 无 tool_result」的调用会被补上**错误**结果，
    /// 使后续模型请求满足工具调用配对约束（否则 OpenAI 兼容协议直接 400）。
    ///
    /// `None`（默认）= 不指定：主 agent 用核心层默认值（关闭），子代理继承父设置。
    pub fn enable_pending_tool_recovery(mut self, enable: Option<bool>) -> Self {
        self.enable_pending_tool_recovery = enable;
        self
    }

    /// 新会话的初始权限上下文（透传给 delegate ReActAgent）；子代理工厂
    /// （general-purpose / 声明式）继承同一份快照。
    pub fn permission_context(mut self, context: PermissionContextState) -> Self {
        self.permission_context = Some(context);
        self
    }

    /// 声明这个 agent 没有审批通道（见
    /// `ReActAgentBuilder::without_permission_prompts`）：team 成员、后台 agent
    /// 等由工具驱动、无人应答 `RequireUserConfirm` 的场景用。
    pub fn without_permission_prompts(mut self, enable: bool) -> Self {
        self.no_permission_prompts = enable;
        self
    }

    /// 自定义上下文压缩配置（默认开启，默认值对齐 Java `CompactionConfig`）。
    pub fn compaction(mut self, config: CompactionConfig) -> Self {
        self.compaction_config = Some(config);
        self
    }

    /// 禁用上下文压缩（对齐 Java `disableCompaction`）。
    pub fn disable_compaction(mut self) -> Self {
        self.compaction_config = None;
        self
    }

    /// workspace 根目录（与 [`HarnessAgentBuilder::workspace_manager`] 二选一）。
    pub fn workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    /// 直接注入装配好的 workspace 管理器（优先于 [`HarnessAgentBuilder::workspace`]）。
    pub fn workspace_manager(mut self, manager: Arc<WorkspaceManager>) -> Self {
        self.workspace_manager = Some(manager);
        self
    }

    /// 追加声明式子代理（`workspace/subagents/*.md` 之外的手工声明）。
    pub fn subagent(mut self, declaration: SubagentDeclaration) -> Self {
        self.subagent_declarations.push(declaration);
        self
    }

    /// 追加自定义子代理条目（自带工厂）。
    pub fn custom_subagent(mut self, entry: SubagentEntry) -> Self {
        self.custom_subagent_entries.push(entry);
        self
    }

    /// 禁用子代理编排（不加载声明、不注册 general-purpose）。
    pub fn disable_subagents(mut self) -> Self {
        self.disable_subagents = true;
        self
    }

    /// 叶子模式：本代理自身不派生子代理。
    pub fn as_leaf_subagent(mut self) -> Self {
        self.as_leaf_subagent = true;
        self
    }

    /// 显式任务仓库（缺省 [`WorkspaceTaskRepository`]）。
    pub fn task_repository(mut self, repo: Arc<dyn TaskRepository>) -> Self {
        self.task_repository = Some(repo);
        self
    }

    /// 状态库（透传给 delegate 与子代理持久化）。
    pub fn state_store(mut self, store: Arc<dyn AgentStateStore>) -> Self {
        self.state_store = Some(store);
        self
    }

    /// 会话日志库（透传给 delegate）。
    pub fn session_log_store(mut self, store: Arc<dyn SessionLogStore>) -> Self {
        self.session_log_store = Some(store);
        self
    }

    /// 默认会话 id。
    pub fn default_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.default_session_id = Some(session_id.into());
        self
    }

    /// 启用计划模式。
    /// 记忆工作区（flush/consolidation 落盘根；`None` 用主工作区）。
    /// studio 锚到 `<项目>/.ox`，与 memory_save 工具同根。
    pub fn with_memory_workspace(mut self, ws: Arc<WorkspaceManager>) -> Self {
        self.memory_workspace = Some(ws);
        self
    }

    /// 全局记忆工作区（用户级 `~/.oxidea/agent`，跨项目共享）：启动注入
    /// USER.md + 全局 MEMORY.md，memory_save 的 `scope: "global"` 写入。
    /// 未命中项目的会话也应装配（跨项目常识随处可用）。
    pub fn with_user_memory_workspace(mut self, ws: Arc<WorkspaceManager>) -> Self {
        self.user_memory_workspace = Some(ws);
        self
    }

    /// 黑板存储（压缩恢复包的数据源）：压缩提交后注入黑板最近结论 + 自查
    /// 引导；不传则恢复包只有引导文本。与记忆中间件的黑板同实例。
    pub fn with_blackboard(mut self, store: crate::blackboard::BlackboardStore) -> Self {
        self.blackboard = Some(store);
        self
    }

    pub fn enable_plan_mode(mut self) -> Self {
        self.enable_plan_mode = true;
        self
    }

    /// 计划文件目录（工作区相对，缺省 `plans`）。
    pub fn plan_file_directory(mut self, dir: impl Into<String>) -> Self {
        self.plan_file_dir = Some(dir.into());
        self
    }

    /// plan 态场景提示词（进入计划模式时注入系统提示，替换内置 banner）。
    pub fn plan_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.plan_prompt = Some(prompt.into());
        self
    }

    /// 追加中间件（透传给 delegate）。
    pub fn middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    /// 子代理模型覆盖解析器。
    pub fn model_resolver(mut self, resolver: ModelResolver) -> Self {
        self.model_resolver = Some(resolver);
        self
    }

    /// 装配（对齐 Java `buildInstance` 顺序，裁剪到已实现组件）。
    pub fn build(self) -> Result<HarnessAgent, String> {
        let agent_id = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("ReActAgent")
            .to_string();
        let model = self.model.ok_or_else(|| "model is required".to_string())?;
        // 压缩器与 flush 共用主模型（对齐 Java：compactionModel 缺省用主 model）；
        // 先 clone，model 本体随后 move 进 delegate。
        let compaction_model = model.clone();

        // 1) workspace：显式 manager > 显式路径 > 默认 `.agents/<agent_id>/workspace`
        let workspace_manager = match self.workspace_manager {
            Some(manager) => manager,
            None => Arc::new(WorkspaceManager::new(self.workspace.unwrap_or_else(|| {
                PathBuf::from(format!(".agents/{agent_id}/workspace"))
            }))),
        };

        // 2) 声明加载：builder 手工声明 + `workspace/subagents/*.md`
        let mut declarations = self.subagent_declarations;
        if !self.disable_subagents {
            let dir = workspace_manager.root().join("subagents");
            if dir.is_dir() {
                let loader = AgentSpecLoader::new(
                    workspace_manager.root().to_string_lossy().to_string(),
                );
                declarations.extend(loader.load_from_directory(&dir));
            }
        }

        // 3) 任务仓库：显式 > workspace 持久化（Java 默认）
        let task_repository: Arc<dyn TaskRepository> = self.task_repository.unwrap_or_else(|| {
            Arc::new(WorkspaceTaskRepository::new(
                workspace_manager.clone(),
                agent_id.clone(),
            ))
        });

        // 4) 工具箱与子代理管理器（先于 delegate 构建——SubagentsMiddleware
        //    要注册进 delegate 的中间件链，需要 manager 与任务仓库就绪）
        let mut toolkit = self.toolkit.unwrap_or_default();
        let subagent_manager = if self.disable_subagents || self.as_leaf_subagent {
            None
        } else {
            let manager = Arc::new(DefaultAgentManager::new());
            let mut entries: Vec<SubagentEntry> = Vec::new();
            let has_general_purpose = declarations
                .iter()
                .any(|decl| decl.name == GENERAL_PURPOSE_NAME);
            if !has_general_purpose {
                entries.push(SubagentEntry::new(
                    GENERAL_PURPOSE_NAME,
                    None,
                    build_general_purpose_factory(
                        &model,
                        Some(&toolkit),
                        self.max_iters,
                        self.enable_pending_tool_recovery,
                        self.permission_context.as_ref(),
                    ),
                ));
            }
            for decl in &declarations {
                entries.push(SubagentEntry::new(
                    decl.name.clone(),
                    Some(decl.clone()),
                    build_declared_factory(
                        decl,
                        &model,
                        Some(&toolkit),
                        self.model_resolver.as_ref(),
                        workspace_manager.root(),
                        self.state_store.clone(),
                        self.max_iters,
                        self.enable_pending_tool_recovery,
                        self.permission_context.as_ref(),
                    ),
                ));
            }
            entries.extend(self.custom_subagent_entries);
            manager.refresh_entries(entries);
            Some(manager)
        };

        // 5) SubagentsMiddleware：子代理清单注入系统提示 + 任务投递推送。
        //    delegate 引用在构建完成后经 bind_agent 回填（Weak 防循环持有）。
        //    指引段与提醒只提工具面真有的工具：宿主 toolkit 注册了任务工具
        //    （如 studio 的 Team 模式）才写 task_list / task_cancel / task_output——
        //    与 5.4 同理，提示词承诺了没有的工具，模型就会去调不存在的工具。
        let task_tools = toolkit.contains(crate::tools::TaskListTool::NAME);
        let subagents_middleware = subagent_manager.as_ref().map(|manager| {
            Arc::new(SubagentsMiddleware::new(
                manager.clone(),
                task_repository.clone(),
                task_tools,
            ))
        });
        // 5.4) 子代理派发工具：SubagentsMiddleware 的系统提示（SUBAGENT_SECTION_TEMPLATE）
        //      承诺了 agent_spawn / agent_send / agent_list，这三个工具必须真的进
        //      function list——提示词承诺了工具面没有的工具，模型就会按提示调用、
        //      收到 "tool not registered"，然后在既有工具里乱选（曾导致模型想派
        //      子代理却反复误调 browser_navigate）。注册在子代理工厂固化 toolkit
        //      快照之后：子代理是 leaf（提示词禁止再派生），不该拿到派发工具。
        let mut agent_spawn_core: Option<Arc<AgentSpawnCore>> = None;
        if let Some(manager) = &subagent_manager {
            let core = AgentSpawnCore::new(
                Arc::clone(manager),
                Arc::clone(&task_repository),
                0, // HarnessAgentBuilder 装配的是顶层主代理
                task_tools,
            );
            toolkit.register(Arc::new(AgentSpawnTool::new(Arc::clone(&core))));
            toolkit.register(Arc::new(AgentSendTool::new(Arc::clone(&core))));
            toolkit.register(Arc::new(AgentListTool::new(Arc::clone(&core))));
            // 留一份给 HarnessAgent：宿主经 subagent_events() 订阅生命周期事件。
            agent_spawn_core = Some(core);
        }
        let mut plan_middleware: Option<Arc<PlanModeMiddleware>> = None;

        // 5.4) 任务清单工具：会话内呈现（宿主层转 ACP plan_update 帧），不落盘、
        //      无状态。is_read_only=true → 权限免确认 + plan 模式白名单自动放行
        //      （plan 态下也可用它呈现研究/设计进度）。与 plan 模式无关，总是注册。
        toolkit.register(Arc::new(UpdatePlanTool));

        // 5.5) 计划模式：plan 三工具 + PlanModeMiddleware（对齐 Java HarnessAgent
        //      2972-2992 的 enablePlanMode 装配）。必须在 delegate builder 之前——
        //      工具要进 toolkit（760 行 copy 给 delegate），中间件要进中间件链。
        //      只读谓词从 toolkit 按名查（对齐 Java toolkit.isReadOnly 谓词）。
        let plan_mode_manager = if self.enable_plan_mode {
            let manager = Arc::new(match self.plan_file_dir {
                Some(dir) => PlanModeManager::with_dir(dir),
                None => PlanModeManager::new(),
            });
            // plan_enter 不注册：plan 模式由用户在宿主 UI 开关（set_plan_mode），
            // 模型无权自行进入——否则模型看到 plan 工具就自进 plan（曾导致
            // 「用户没开 plan 但 AI 一直认为自己在 plan 里」）。plan_write 供
            // 用户开启后的写计划用，plan_exit 供模型完成规划后退出（ask 审批）。
            toolkit.register(Arc::new(PlanWriteTool::new(
                Arc::clone(&manager),
                Arc::clone(&workspace_manager),
            )));
            toolkit.register(Arc::new(PlanExitTool::new(Arc::clone(&manager))));
            let ro_toolkit = toolkit.copy();
            let is_read_only: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |name| {
                ro_toolkit.get(name).map(|t| t.is_read_only()).unwrap_or(false)
            });
            let mut plan_mw = PlanModeMiddleware::new(is_read_only, Vec::new());
            if let Some(prompt) = &self.plan_prompt {
                plan_mw = plan_mw.with_plan_prompt(prompt.clone());
            }
            plan_middleware = Some(Arc::new(plan_mw));
            Some(manager)
        } else {
            None
        };

        // 6) 上下文压缩（默认开启；flush 复用 MemoryFlushManager 的默认抽取提示词）。
        // 压缩经 IterationHook 挂在每轮 ReAct 迭代边界（对齐 Java 每轮 onReasoning），
        // 闭包只捕获 compactor/config/window，不捕获 delegate（避免 Arc 循环引用）。
        let compaction_window = model.context_window_size();
        let mut iteration_hook = None;
        // Eviction 落盘目录解析：配置未显式给 dir 时锚到主工作区 `<root>/.ox/evicted/`
        // （模型 read_file 的根就是工作区，占位里的地址可读回）。app 可显式传
        // dir 对齐自己的隐藏目录域（如 ox-idea 的 `.oxidea/`）。
        let mut compaction_config = self.compaction_config;
        if let Some(config) = &mut compaction_config {
            if let Some(evict) = &mut config.evict_large_results {
                if evict.dir.is_none() {
                    evict.dir = Some(workspace_manager.root().join(".ox").join("evicted"));
                }
            }
        }
        // `self_state` 展示的自动压缩阈值：与 compaction 的生效口径一致
        // （trigger_tokens > 0 用显式值；否则按模型窗口 − reserved 动态；窗口未知回落兜底）。
        let self_state_trigger = compaction_config.as_ref().map(|config| {
            (
                SelfStateConfig::compaction_trigger(
                    compaction_window,
                    config.trigger_tokens,
                    config.reserved,
                ),
                config.trigger_messages,
            )
        });
        let compaction_runtime = match compaction_config {
            Some(config) => {
                let flush = Arc::new(MemoryFlushManager::new(
                    Arc::clone(
                        self.memory_workspace
                            .as_ref()
                            .unwrap_or(&workspace_manager),
                    ),
                    Arc::clone(&compaction_model),
                ));
                let compactor = Arc::new(ConversationCompactor::new(compaction_model, flush));
                let runtime = Arc::new(CompactionRuntime {
                    compactor: Arc::clone(&compactor),
                    config: config.clone(),
                    window: compaction_window,
                    blackboard: self.blackboard.clone(),
                });
                let hook: IterationHook = {
                    let compactor = Arc::clone(&compactor);
                    let config = config.clone();
                    let hook_blackboard = self.blackboard.clone();
                    Arc::new(move |rc, state, forced, sink| {
                        let compactor = Arc::clone(&compactor);
                        let config = config.clone();
                        let hook_blackboard = hook_blackboard.clone();
                        Box::pin(async move {
                            // 压缩说明只对手动 /compact 有意义；失败降级为不压缩
                            // （不阻断调用），但发 Failed 事件让前端卡片落定失败态，
                            // 不再永远停在「压缩中」伪装成功。
                            if let Err(error) = compact_in_state(
                                rc,
                                &compactor,
                                &config,
                                state,
                                compaction_window,
                                forced,
                                sink,
                                hook_blackboard.as_ref(),
                            )
                            .await
                            {
                                if let Some(sink) = sink {
                                    let _ = sink
                                        .send(agentscope_core::event::AgentEvent::new(
                                            agentscope_core::event::AgentEventKind::ContextCompactionFailed {
                                                reply_id: rc.reply_id().to_string(),
                                                error: error.to_string(),
                                            },
                                        ))
                                        .await;
                                }
                            }
                            Ok(())
                        })
                    })
                };
                iteration_hook = Some(hook);
                Some(runtime)
            }
            None => None,
        };

        // 6.5) 自我观察（`self_state` 镜子 + `self_review` 自省 + 每步过程事实注入）：
        //      判断权留给模型——不设自动触发阈值（大任务本来就必须多步骤）、不做
        //      硬拦截、不改主 system prompt；自省用主模型、结论只作为工具结果回到
        //      模型自己的上下文。ProcessFactsMiddleware 每步 reasoning 前注入一行
        //      累计过程事实（针对「多回合累计几十次调用、每批 5-15 个、单步看不到
        //      累计量」的形状），只改写请求副本不进历史。注册在子代理工厂创建之后：
        //      子代理不带这些（不给子代理增加额外模型调用）。
        let process_facts_middleware;
        {
            let ro_toolkit = toolkit.copy();
            let is_read_only: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |name| {
                // 快照取在注册之前：这两个工具本身即只读，显式认领，避免被算成写操作。
                if name == SelfStateTool::NAME || name == SelfReviewTool::NAME {
                    return true;
                }
                ro_toolkit.get(name).map(|t| t.is_read_only()).unwrap_or(false)
            });
            let (compact_trigger_tokens, compact_trigger_messages) =
                self_state_trigger.unwrap_or((0, 0));
            let config = SelfStateConfig {
                max_iters: self.max_iters.unwrap_or(DEFAULT_MAX_ITERS),
                context_window: compaction_window,
                compact_trigger_tokens,
                compact_trigger_messages,
                is_read_only,
            };
            toolkit.register(Arc::new(SelfStateTool::new(config.clone())));
            toolkit.register(Arc::new(SelfReviewTool::new(Arc::clone(&model), config.clone())));
            process_facts_middleware = Arc::new(ProcessFactsMiddleware::new(config));
        }

        // 7) delegate ReActAgent
        let mut builder = ReActAgent::builder()
            .name(&agent_id)
            .model(model.clone());
        // 启动即载入 MEMORY.md（对齐 Easy-Claw 平台的 memory_context 机制）：
        // 新会话带着过往沉淀的上下文——记忆管线的「读」不依赖模型主动 search，
        // 否则每次启动都是失忆状态（工具在、管线死）。超出上限按字符截断，
        // 细节引导模型用 memory_search 查询。
        let sys_prompt = self.sys_prompt.as_deref().map(|prompt| {
            apply_memory_injection(
                prompt,
                self.user_memory_workspace.as_deref(),
                self.memory_workspace.as_deref(),
            )
        });
        if let Some(prompt) = sys_prompt {
            builder = builder.sys_prompt(prompt);
        }
        builder = builder.toolkit(toolkit.copy());
        if let Some(max_iters) = self.max_iters {
            builder = builder.max_iters(max_iters);
        }
        if let Some(enable) = self.enable_pending_tool_recovery {
            builder = builder.enable_pending_tool_recovery(enable);
        }
        if let Some(store) = &self.state_store {
            builder = builder.state_store(store.clone());
        }
        if let Some(store) = self.session_log_store {
            builder = builder.session_log_store(store);
        }
        if let Some(session_id) = &self.default_session_id {
            builder = builder.default_session_id(session_id.clone());
        }
        if let Some(context) = self.permission_context {
            builder = builder.permission_context(context);
        }
        if self.no_permission_prompts {
            builder = builder.without_permission_prompts(true);
        }
        for middleware in self.middlewares {
            builder = builder.middleware(middleware);
        }
        if let Some(middleware) = &subagents_middleware {
            builder = builder.middleware(middleware.clone());
        }
        if let Some(middleware) = &plan_middleware {
            builder = builder.middleware(middleware.clone());
        }
        // 每步过程事实（镜子）：主 agent 独有，子代理不带。
        builder = builder.middleware(process_facts_middleware);
        if let Some(hook) = iteration_hook {
            builder = builder.iteration_hook(hook);
        }
        let delegate = Arc::new(builder.build().map_err(|error| error.to_string())?);
        if let Some(middleware) = &subagents_middleware {
            middleware.bind_agent(&delegate);
        }

        Ok(HarnessAgent {
            delegate,
            agent_id,
            default_session_id: self.default_session_id,
            subagents_middleware,
            workspace_manager: Some(workspace_manager),
            plan_mode_manager,
            subagent_manager,
            agent_spawn_core,
            task_repository: Some(task_repository),
            compaction: compaction_runtime,
        })
    }
}

impl Default for HarnessAgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
