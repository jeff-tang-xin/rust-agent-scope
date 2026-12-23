//! Agent 抽象与 ReAct 实现（对应 Java 版 `io.agentscope.core.agent` 与 `ReActAgent`）。
//!
//! Java 2.0 的双层架构中，`agentscope-core` 层提供 `ReActAgent`（reasoning-acting
//! 循环），`agentscope-harness` 层在其上封装 Workspace / Session / Subagent 等工程能力。
//! Rust 版保持同样的分层：本 crate 只做 ReAct 循环，工程化封装留待 harness crate。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::context::RuntimeContext;
use crate::error::{Error, Result};
use crate::event::{AgentEvent, AgentEventEmitter, AgentEventKind, ConfirmResult};
use crate::memory::Memory;
use crate::message::{ContentBlock, GenerateReason, Msg, Role, ToolCallState};
use crate::session::execution::SessionExecution;
use crate::session::journal::SessionLog;
use crate::session::projection::SessionProjection;
use crate::session::recorder::SessionRecorder;
use crate::session::store::SessionLogStore;
use crate::session::projection::SessionSnapshot;
use crate::session::{SessionError, SessionHistoryMode, SessionKey};
use crate::state::{AgentState, AgentStateStore, AgentStateStoreExt};
use crate::middleware::{
    ActingInput, AgentInput, EventFilter, Middleware, MiddlewareChain, ModelCallInput,
    ReasoningInput, ToolCallSpec,
};
use crate::model::{ChatRequest, GenerateOptions, Model, ModelEvent};
use crate::permission::{
    PermissionChecker, PermissionContextState, PermissionDecision, PermissionEngine,
};
use crate::tool::{ToolContext, ToolOutput, Toolkit};

// 模块布局：本文件只保留对外契约（`Agent` trait、`ReActAgent` 类型与执行入口），
// 实现按职责拆进 `agent/` 子模块：builder（构建器）、stream（运行上下文与事件出口）、
// slots（会话槽位）、run（ReAct 主循环）、permission（权限裁决与确认结果）、
// tools（单个工具调用的执行）。子模块通过 `use super::*` 共享上面的导入，
// 彼此以 `pub(super)` 互通；对外 API 不变。
mod builder;
mod permission;
mod run;
mod slots;
mod stream;
mod tools;

pub use builder::{DEFAULT_ACTING_BATCH_CHECKPOINT, ReActAgentBuilder};
use slots::SlotEntry;

/// Agent 抽象：统一执行入口（对应 Java 版统一的 `call()` / `streamEvents()`）。
#[async_trait::async_trait]
pub trait Agent: Send + Sync {
    /// 执行完整 ReAct 循环，返回最终回复消息。
    async fn call(&self, msg: Msg) -> Result<Msg>;

    /// 执行完整 ReAct 循环，通过 channel 实时推送事件；
    /// 最后一条事件必为 [`AgentEventKind::AgentResult`]（出错时 channel 提前关闭）。
    async fn stream_events(&self, msg: Msg) -> Result<mpsc::Receiver<AgentEvent>>;
}

/// ReAct Agent：reasoning（模型推理）与 acting（工具执行）交替循环，
/// 直到模型产出不含工具调用的最终回复。
/// 迭代边界异步钩子（对应 Java `HarnessRuntimeMiddleware` 每轮 `onReasoning` 的
/// 检查点，如 `CompactionMiddleware` 的上下文压缩）。
///
/// 中间件钩子是同步的，做不了需要 await 的检查（LLM 调用 / 持久化 IO）；需要
/// 每轮迭代边界的异步逻辑时用本钩子。参数：
/// - `&RuntimeContext`：本次调用的运行时身份（session/user）；
/// - `&Arc<Mutex<AgentState>>`：本次调用的活状态（对话真相），可读可写；
/// - `forced: bool`：`true` 表示模型刚报上下文溢出（见
///   [`is_context_overflow_error`]），钩子应做最激进的压缩（对齐 Java
///   `overflowRecovery` 的 triggerMessages=1/keepMessages=1/keepTokens=0）。
///
/// 返回 `Err` 会终止本次调用；best-effort 型钩子（如压缩）应自行降级返回 `Ok`。
pub type IterationHook = Arc<
    dyn for<'a> Fn(
            &'a RuntimeContext,
            &'a Arc<Mutex<AgentState>>,
            bool,
            Option<&'a EventSink>,
        )
        -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>
        + Send
        + Sync,
>;

/// 事件发送端（钩子等扩展点向调用方事件流注入事件的通道）。
/// 无事件流的调用（`call()`）传 `None`，钩子自行跳过事件上报。
pub type EventSink = tokio::sync::mpsc::Sender<AgentEvent>;

/// 判断错误是否为「上下文溢出」类（对齐 Java
/// `CompactionMiddleware.isContextOverflowError` 的消息模式匹配）。
pub fn is_context_overflow_error(error: &Error) -> bool {
    let message = error.to_string().to_lowercase();
    [
        "context_length_exceeded",
        "context length",
        "maximum context",
        "token limit",
        "too many tokens",
        "exceeds the model's maximum",
        "reduce the length",
    ]
    .iter()
    .any(|pattern| message.contains(pattern))
}

#[derive(Clone)]
pub struct ReActAgent {
    name: String,
    sys_prompt: String,
    model: Arc<dyn Model>,
    toolkit: Arc<Toolkit>,
    /// 1.x 兼容的历史镜像。**不是对话真相**：真相永远在 [`AgentState`]。
    ///
    /// 配置后每次调用结束会把最终历史同步进去，只为让仍按旧习惯读 `memory`
    /// 的代码不至于失效；新代码请用 [`ReActAgent::state`]。
    memory: Option<Arc<dyn Memory>>,
    /// 状态存储（对应 Java `stateStore`）：`LEGACY` 模式下的持久化后端。
    state_store: Option<Arc<dyn AgentStateStore>>,
    /// 会话日志存储（对应 Java `sessionLogStore`）：`EVENT_LOG` 模式下的事实来源。
    session_log_store: Option<Arc<dyn SessionLogStore>>,
    /// 历史来源二选一（对应 Java `SessionHistoryMode`），不允许混用。
    history_mode: SessionHistoryMode,
    /// 调用方没给 session id 时的兜底（对应 Java `defaultSessionId`）。
    default_session_id: Option<String>,
    /// 槽位缓存：`(userId, sessionId)` → 该槽位的活状态与互斥门。
    ///
    /// 与 Java 的 `stateCache` 同样的用途：同一槽位的调用共享一份可变状态并**排队执行**
    /// （同一会话的两次并发运行会互相踩状态与日志租约，必须串行）；但**不能**把它
    /// 当权威来源——有持久层时每次调用都会重新加载。
    slots: Arc<Mutex<HashMap<String, SlotEntry>>>,
    /// 运行中插入的转向消息（steer）：`sessionId → 待注入消息`。
    ///
    /// 对应 Java `AgentSession.steer`：调用方在 turn 运行中投递，ReAct 循环在
    /// **下一个步边界**注入对话真相（beforeStep 语义），而不是等本次调用结束。
    /// Legacy 模式（无 execution 链路）也走这里；调用结束后未被消费的残留
    /// 由调用方经 [`Self::take_steers`] 取走做结算续轮。
    steers: Arc<Mutex<HashMap<String, Vec<Msg>>>>,
    /// 中间件链（构造时按 `order()` 排好序，不可变）
    middlewares: MiddlewareChain,
    permission: Arc<dyn PermissionChecker>,
    /// 新会话的初始权限上下文（见 builder `permission_context`）。
    permission_context: Option<PermissionContextState>,
    /// 没有审批通道（见 builder `without_permission_prompts`）：裁决出口把
    /// `RequireApproval` 降级为带说明的 `Deny`，不挂起等确认。
    no_permission_prompts: bool,
    max_iters: usize,
    /// 大批次检查点步长（见 [`ReActAgentBuilder::acting_batch_checkpoint`]；0 = 关闭）。
    acting_batch_checkpoint: usize,
    /// 迭代边界异步钩子（见 [`IterationHook`]；None = 无）。
    iteration_hook: Option<IterationHook>,
    /// 是否启用孤儿工具调用自动补齐（对应 Java `enablePendingToolRecovery`）。
    ///
    /// 历史里存在「有 tool_use 无 tool_result」的调用时，后续模型请求会被
    /// OpenAI 兼容协议判非法（缺 `tool_call_id` 配对）而 400。开启后，agent
    /// 在新一轮推理前为这些孤儿调用合成一条**错误**工具结果，让会话能继续。
    ///
    /// 默认关闭（对齐 Java 默认值）：补齐是「承认这次调用失败了」的动作，
    /// 不应默认替用户下结论。
    enable_pending_tool_recovery: bool,
}

// trait 对象字段（model/memory）不满足自动 derive 的 bound，手动实现 Debug
impl std::fmt::Debug for ReActAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReActAgent")
            .field("name", &self.name)
            .field("max_iters", &self.max_iters)
            .finish_non_exhaustive()
    }
}

impl ReActAgent {
    /// 创建构建器。
    pub fn builder() -> ReActAgentBuilder {
        ReActAgentBuilder {
            name: "assistant".to_string(),
            sys_prompt: "You are a helpful assistant.".to_string(),
            model: None,
            toolkit: Arc::new(Toolkit::new()),
            memory: None,
            state_store: None,
            session_log_store: None,
            history_mode: SessionHistoryMode::default(),
            default_session_id: None,
            middlewares: Vec::new(),
            permission: Arc::new(crate::permission::RequireApprovalAll),
            permission_context: None,
            no_permission_prompts: false,
            max_iters: 10,
            acting_batch_checkpoint: DEFAULT_ACTING_BATCH_CHECKPOINT,
            iteration_hook: None,
            enable_pending_tool_recovery: false,
        }
    }

}

#[async_trait::async_trait]
impl Agent for ReActAgent {
    async fn call(&self, msg: Msg) -> Result<Msg> {
        self.run(RuntimeContext::new(), vec![msg], None, false, None)
            .await
    }

    async fn stream_events(&self, msg: Msg) -> Result<mpsc::Receiver<AgentEvent>> {
        // 执行句柄在此丢弃（detach）：trait 面只承诺事件流；需要中断能力的
        // 调用方走 [`ReActAgent::stream_events_with_context`] 拿句柄。
        let (rx, _task) = self
            .stream_events_with_context(RuntimeContext::new(), msg)
            .await?;
        Ok(rx)
    }
}

impl ReActAgent {
    /// 带运行时上下文执行（会话标识、用户标识、调用级属性由调用方提供）。
    pub async fn call_with_context(&self, runtime: RuntimeContext, msg: Msg) -> Result<Msg> {
        self.run(runtime, vec![msg], None, false, None).await
    }

    /// 带运行时上下文执行并推送事件流。
    ///
    /// 返回事件接收端与执行 task 的句柄：执行在独立 task 里跑，调用方若要
    /// 中断（stop/删除会话），必须 abort **这个句柄**——只杀消费端会留下
    /// 继续跑的执行 task（LLM 调用/工具执行/状态写入全继续），表现为
    /// 「停了还在后台跑」。
    pub async fn stream_events_with_context(
        &self,
        runtime: RuntimeContext,
        msg: Msg,
    ) -> Result<(mpsc::Receiver<AgentEvent>, tokio::task::JoinHandle<()>)> {
        let (tx, rx) = mpsc::channel::<AgentEvent>(32);
        let this = self.clone();
        let task = tokio::spawn(async move {
            // 失败会先由 run() 发出 Error 事件，再关闭 channel——调用方据此
            // 区分「正常结束」与「出错」，不再把失败当静默结束。
            let _ = this.run(runtime, vec![msg], Some(tx), true, None).await;
        });
        Ok((rx, task))
    }

    /// 消费一条收件箱命令并驱动执行（对应 Java harness 把 `SessionExecution`
    /// 挂进 RuntimeContext 后调 `prepareRun`）。
    ///
    /// 命令须先经 [`crate::session::SessionInbox`] 接受；本方法在持有写者租约时
    /// 校验并消费它：`submit` 开新回合、`resume`/`respond` 续跑未终结回合。
    /// `msgs` 是并入对话的输入（对应 Java `prepareRun` 的消息列表）——`resume`
    /// 续跑时传空列表，原始输入已在上一轮写进对话真相，重放会造成重复。
    pub async fn call_with_execution(
        &self,
        execution: SessionExecution,
        runtime: RuntimeContext,
        msgs: Vec<Msg>,
    ) -> Result<Msg> {
        self.run(
            runtime,
            msgs,
            None,
            false,
            Some(Arc::new(Mutex::new(execution))),
        )
        .await
    }

    /// 消费收件箱命令执行并推送事件流（[`Self::call_with_execution`] 的事件版）。
    pub async fn stream_events_with_execution(
        &self,
        execution: SessionExecution,
        runtime: RuntimeContext,
        msgs: Vec<Msg>,
    ) -> Result<mpsc::Receiver<AgentEvent>> {
        let (tx, rx) = mpsc::channel::<AgentEvent>(32);
        let this = self.clone();
        tokio::spawn(async move {
            let _ = this
                .run(
                    runtime,
                    msgs,
                    Some(tx),
                    true,
                    Some(Arc::new(Mutex::new(execution))),
                )
                .await;
        });
        Ok(rx)
    }
}

#[cfg(test)]
mod tests;
