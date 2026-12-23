//! [`ReActAgent`] 的构建器：字段校验、默认值与 `build()` 组装集中在这里。

use super::*;

/// 大批次检查点的默认步长：单条 assistant 消息里的工具调用数超过该值时，
/// 只执行前 N 个，其余以「未执行」占位结果收尾并注入一条框架事实快照
/// （见 [`ReActAgentBuilder::acting_batch_checkpoint`]）。兜底用：每步的累计
/// 过程事实由中间件逐轮注入（正常形状的多回合小批不在此拦截），这里只挡
/// 真正的异常大批次，且每回合最多拆一次。
pub const DEFAULT_ACTING_BATCH_CHECKPOINT: usize = 20;

/// [`ReActAgent`] 构建器。
pub struct ReActAgentBuilder {
    pub(super) name: String,
    pub(super) sys_prompt: String,
    pub(super) model: Option<Arc<dyn Model>>,
    pub(super) toolkit: Arc<Toolkit>,
    pub(super) memory: Option<Arc<dyn Memory>>,
    pub(super) state_store: Option<Arc<dyn AgentStateStore>>,
    pub(super) session_log_store: Option<Arc<dyn SessionLogStore>>,
    pub(super) history_mode: SessionHistoryMode,
    pub(super) default_session_id: Option<String>,
    pub(super) middlewares: Vec<Arc<dyn Middleware>>,
    pub(super) permission: Arc<dyn PermissionChecker>,
    /// 新会话的初始权限上下文（对应 Java builder `permissionContext`）：
    /// 仅在会话状态首次创建时写入；已有会话以持久化状态为准。
    pub(super) permission_context: Option<PermissionContextState>,
    pub(super) no_permission_prompts: bool,
    pub(super) max_iters: usize,
    /// 大批次检查点步长（见 [`ReActAgentBuilder::acting_batch_checkpoint`]）。
    pub(super) acting_batch_checkpoint: usize,
    pub(super) iteration_hook: Option<IterationHook>,
    pub(super) enable_pending_tool_recovery: bool,
}

impl ReActAgentBuilder {
    /// agent 名称（写入消息的 name 字段）。
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// 系统提示词。
    pub fn sys_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.sys_prompt = prompt.into();
        self
    }

    /// 模型实例（如 `agentscope-model-openai` 的 `OpenAIChatModel`）。
    pub fn model(mut self, model: Arc<dyn Model>) -> Self {
        self.model = Some(model);
        self
    }

    /// 工具集（`Toolkit` 或 `Arc<Toolkit>`）。
    pub fn toolkit(mut self, toolkit: impl Into<Arc<Toolkit>>) -> Self {
        self.toolkit = toolkit.into();
        self
    }

    /// 1.x 记忆实现（如 `Arc<InMemoryMemory>`）。
    ///
    /// **兼容用途**：对话真相永远是 [`AgentState`]，这里配置的对象只会在每次调用
    /// 结束后收到一份历史镜像，好让仍按旧习惯读 `memory` 的代码不至于失效。
    /// 新代码请用 [`ReActAgent::state`] 或直接读状态库/会话日志。
    pub fn memory(mut self, memory: Arc<dyn Memory>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// 状态存储（对应 Java `stateStore`）：`LEGACY` 模式下整份 `AgentState` 的持久化后端。
    pub fn state_store(mut self, store: Arc<dyn AgentStateStore>) -> Self {
        self.state_store = Some(store);
        self
    }

    /// 会话日志存储（对应 Java `sessionLogStore`）：`EVENT_LOG` 模式下的事实来源。
    pub fn session_log_store(mut self, store: Arc<dyn SessionLogStore>) -> Self {
        self.session_log_store = Some(store);
        self
    }

    /// 历史来源（对应 Java `SessionHistoryMode`，默认 `EVENT_LOG`）。
    ///
    /// 只配了一种后端时会被自动纠正：只配状态库 → `LEGACY`，只配日志库 → `EVENT_LOG`；
    /// 两种都配才按这里的设置执行（混用是不允许的）。
    pub fn history_mode(mut self, mode: SessionHistoryMode) -> Self {
        self.history_mode = mode;
        self
    }

    /// 调用方没提供 session id 时的兜底会话（对应 Java `defaultSessionId`）。
    ///
    /// 不设置时 build 会生成一个随机 id：单进程内多次 `call()` 共享同一会话，
    /// 不同 agent 实例之间互不干扰。
    pub fn default_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.default_session_id = Some(session_id.into());
        self
    }

    /// 注册中间件（可多次调用，按注册顺序执行）。
    pub fn middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    /// 权限检查器：仅在会话权限上下文为 trivial（无规则、默认模式）时生效；
    /// 默认 [`crate::permission::RequireApprovalAll`]（fail-closed：忘了配权限 =
    /// 每条调用都要人确认），测试/离线场景显式装配 [`crate::permission::AllowAll`]。
    pub fn permission(mut self, permission: Arc<dyn PermissionChecker>) -> Self {
        self.permission = permission;
        self
    }

    /// 新会话的初始权限上下文（对应 Java builder `permissionContext`）：
    /// 仅在会话状态首次创建时写入。规则表非空或模式非 Default 时，工具执行
    /// 路径走 [`PermissionEngine`] 门控。
    pub fn permission_context(mut self, context: PermissionContextState) -> Self {
        self.permission_context = Some(context);
        self
    }

    /// 声明这个 agent 没有审批通道（子代理、后台任务）：需要用户审批的调用
    /// （`RequireApproval`）不挂起等确认，而是以带说明的拒绝回传模型
    /// （见 [`PermissionDecision::without_prompt`]）。
    ///
    /// 默认关闭：主 agent 的「问一下」由调用方经 `RequireUserConfirm` 事件 /
    /// `UserConfirmResult` 应答。子代理跑在父 agent 的工具调用里，没有把确认
    /// 结果送回去的通道——不开启就会永远挂在等确认上。
    pub fn without_permission_prompts(mut self, enable: bool) -> Self {
        self.no_permission_prompts = enable;
        self
    }

    /// 迭代边界异步钩子（见 [`IterationHook`]）：每轮 ReAct 迭代开始前、
    /// reasoning 之前调用；模型报上下文溢出时以 `forced=true` 再调一次并重试本轮。
    pub fn iteration_hook(mut self, hook: IterationHook) -> Self {
        self.iteration_hook = Some(hook);
        self
    }

    /// ReAct 循环最大迭代次数（默认 10）。
    pub fn max_iters(mut self, max_iters: usize) -> Self {
        self.max_iters = max_iters;
        self
    }

    /// 大批次检查点步长（默认 [`DEFAULT_ACTING_BATCH_CHECKPOINT`]，0 = 关闭）。
    ///
    /// 模型在一条 assistant 消息里发起的调用数超过步长时，只执行前 N 个，其余
    /// 调用本轮不执行（历史里写入「未执行」占位结果，保证 tool_use/result
    /// 配对协议合法），随后注入一条合成的事实快照。下一轮 reasoning 模型会看
    /// 到它：要继续就重新发起剩余调用，想调整方向就直接做别的。这是框架递给
    /// 模型的「中途镜子」（自省时机），不是调用上限——没有任何调用被拒绝或
    /// 丢弃，判断权始终在模型。
    pub fn acting_batch_checkpoint(mut self, size: usize) -> Self {
        self.acting_batch_checkpoint = size;
        self
    }

    /// 启用孤儿工具调用自动补齐（对应 Java `enablePendingToolRecovery`）。
    ///
    /// 开启后，agent 在每轮推理前检查历史：若最后一条 assistant 消息里有工具
    /// 调用但没有配对结果（工具执行前进程退出、被中断、权限确认未续跑），
    /// 就为它们各合成一条**错误**工具结果写回历史。
    ///
    /// 这样后续模型请求满足 `tool_call` / `tool_call_id` 配对约束，不会 400；
    /// 模型也能看到「这次调用失败了」并自行决定重试还是换策略。
    ///
    /// 默认关闭：补齐等于替这次调用下了「失败」的结论，属于需要显式授权的动作。
    pub fn enable_pending_tool_recovery(mut self, enable: bool) -> Self {
        self.enable_pending_tool_recovery = enable;
        self
    }

    /// 构建 agent。只有 `model` 是必填项。
    pub fn build(self) -> Result<ReActAgent> {
        let model = self
            .model
            .ok_or_else(|| Error::InvalidInput("model is required".into()))?;
        // 历史来源必须与配置的后端一致：只配一种后端时自动纠正，否则状态会
        // 「写不进去也读不出来」——这种静默丢数据比直接报错难查得多。
        let history_mode = match (self.state_store.is_some(), self.session_log_store.is_some()) {
            (true, false) => SessionHistoryMode::Legacy,
            (false, true) => SessionHistoryMode::EventLog,
            _ => self.history_mode,
        };
        let default_session_id = self
            .default_session_id
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        Ok(ReActAgent {
            name: self.name,
            sys_prompt: self.sys_prompt,
            model,
            toolkit: self.toolkit,
            memory: self.memory,
            state_store: self.state_store,
            session_log_store: self.session_log_store,
            history_mode,
            default_session_id: Some(default_session_id),
            slots: Arc::new(Mutex::new(HashMap::new())),
            steers: Arc::new(Mutex::new(HashMap::new())),
            middlewares: MiddlewareChain::new(self.middlewares),
            permission: self.permission,
            permission_context: self.permission_context,
            no_permission_prompts: self.no_permission_prompts,
            max_iters: self.max_iters,
            acting_batch_checkpoint: self.acting_batch_checkpoint,
            iteration_hook: self.iteration_hook,
            enable_pending_tool_recovery: self.enable_pending_tool_recovery,
        })
    }
}
