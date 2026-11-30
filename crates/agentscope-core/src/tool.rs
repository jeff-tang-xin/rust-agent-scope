//! 工具系统（对应 Java 版 `io.agentscope.core.tool`）。
//!
//! 复刻要点：
//! - **工具分组**：[`ToolGroup`] 把工具编为逻辑组，只有 active 组的工具暴露给模型；
//!   scope 区分「agent 通过元工具自行管理」（Meta）与「开发者代码管理」（External）。
//! - **调用上下文**：[`ToolContext`] 携带 tool_call_id / agent 身份 / 事件出口，
//!   长任务工具可经 [`ToolContext::emit_progress`] 推送进度（对应 Java `ToolEmitter`，
//!   进度只进事件流，不进 LLM 上下文）。
//! - **调用拦截器**：[`ToolCallInterceptor`] 做 per-call 参数级业务校验（沙箱路径、审计、
//!   参数规整、策略拒绝）；工具级「能不能调」仍归 permission 引擎。
//! - **外部工具**：schema-only 注册的工具无本地实现，调用即挂起（对应 Java `SchemaOnlyTool`）。
//!
//! 形态说明：Java `ToolExecutionContext` 是以 Class 为键的类型化存储，Rust 中照搬需要
//! `Box<dyn Any>` downcast（反模式①）。此处改用显式字段 + JSON metadata 承载扩展数据。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::event::{AgentEvent, AgentEventEmitter, AgentEventKind};
use crate::message::{ContentBlock, ToolResultState};
use crate::model::ToolSchema;
use crate::permission::{PermissionContextState, PermissionDecision};

// 模块布局：本文件保留工具契约（`Tool` trait、`ToolOutput`、`ToolContext`、`ToolGroup` 等）；
// 注册中心 `Toolkit` 与会话侧激活状态在 `tool/toolkit.rs`。对外路径不变。
mod toolkit;

pub use toolkit::{ToolActivation, Toolkit};

/// 工具执行输出（对应 Java `ToolResultBlock` 的内容 + state）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: String,
    pub state: ToolResultState,
    /// 执行明细（对应 Java `ToolResultBlock.withExecutionDetails`；`None` = 不携带）。
    pub execution_details: Option<crate::message::ToolExecutionDetails>,
    /// 工具产出的图像（截图等，base64）：随结果回传给多模态模型——
    /// 智能体「看得见」工具操作的画面（浏览器截图 → 视觉驱动操作）。
    /// 协议适配层负责落位：Anthropic 原生进 tool_result；OpenAI 拆为
    /// 紧随的 user 消息（tool 消息只支持纯文本）。
    pub images: Vec<ToolImage>,
}

/// 工具输出的图像载荷（base64 内联，对应 `ContentBlock::Image` 的 Base64Source）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolImage {
    /// MIME 类型（如 `image/png`）。
    pub media_type: String,
    /// 不含 data: 前缀的纯 base64 数据。
    pub data: String,
}

impl ToolOutput {
    /// 成功输出。
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            state: ToolResultState::Success,
            execution_details: None,
            images: Vec::new(),
        }
    }

    /// 附加一张图像（builder 风格）：`ToolOutput::ok(..).with_image("image/png", b64)`。
    pub fn with_image(mut self, media_type: impl Into<String>, data: impl Into<String>) -> Self {
        self.images.push(ToolImage {
            media_type: media_type.into(),
            data: data.into(),
        });
        self
    }

    /// 失败输出（以错误信息回传给模型，模型可据此调整重试）。
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            state: ToolResultState::Error,
            execution_details: None,
            images: Vec::new(),
        }
    }

    /// 被策略拒绝的输出（与执行错误区分：拒绝有独立状态，对齐 Java ToolResultState.DENIED）。
    pub fn denied(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            state: ToolResultState::Denied,
            execution_details: None,
            images: Vec::new(),
        }
    }

    /// 挂起输出：等待外部执行结果（对齐 Java `ToolSuspendException` 的挂起语义）。
    pub fn suspended(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            state: ToolResultState::Suspended,
            execution_details: None,
            images: Vec::new(),
        }
    }

    /// 是否为非成功结果（回传给模型时以错误信息看待）。
    pub fn is_error(&self) -> bool {
        self.state != ToolResultState::Success
    }

    /// 附加执行明细（对应 Java `withExecutionDetails`）。
    pub fn with_execution_details(mut self, details: crate::message::ToolExecutionDetails) -> Self {
        self.execution_details = Some(details);
        self
    }
}

/// 工具组的管理归属（对应 Java `ToolGroupScope`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolGroupScope {
    /// 由 agent 经元工具（`reset_equipped_tools`）管理，出现在元工具参数枚举中。
    #[default]
    Meta,
    /// 由开发者代码管理，对元工具不可见。
    External,
}

/// 工具组：带激活状态的逻辑分组（对应 Java `ToolGroup`）。
///
/// 只有 active 组的工具会出现在模型可见的 schema 列表中；
/// 不属于任何组的工具始终可见。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolGroup {
    pub name: String,
    pub description: String,
    pub active: bool,
    pub scope: ToolGroupScope,
    pub tools: HashSet<String>,
}

impl ToolGroup {
    /// 创建工具组（默认：空描述、active、Meta scope）。
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            active: true,
            scope: ToolGroupScope::Meta,
            tools: HashSet::new(),
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn with_scope(mut self, scope: ToolGroupScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn add_tool(&mut self, tool_name: impl Into<String>) {
        self.tools.insert(tool_name.into());
    }

    pub fn remove_tool(&mut self, tool_name: &str) {
        self.tools.remove(tool_name);
    }

    pub fn contains_tool(&self, tool_name: &str) -> bool {
        self.tools.contains(tool_name)
    }
}

/// 工具调用上下文（对应 Java `ToolExecutionContext` 的显式字段形态）。
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// 本次调用所属的回复 id（事件流关联键）。
    pub reply_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub agent_id: String,
    pub agent_name: String,
    /// 会话 id（对应 Java 工具方法注入的 `RuntimeContext.sessionId`；
    /// 直接调用工具时为空串）。
    pub session_id: String,
    /// 用户 id（对应 Java `RuntimeContext.userId`；直接调用工具时为 `None`）。
    pub user_id: Option<String>,
    /// 扩展数据（Rust 形态的类型化存储替代：显式字段 + JSON metadata）。
    pub metadata: serde_json::Map<String, Value>,
    /// 事件出口（对应 Java `ToolEmitter`）；`None` 时进度静默丢弃。
    pub emitter: Option<AgentEventEmitter>,
    /// 本次调用的活状态（对应 Java `ToolContext` 挂的 `AgentState`）。
    /// 元工具通过它改写会话级工具激活组（`ToolContextState.activated_groups`）。
    pub state: Option<Arc<Mutex<crate::state::AgentState>>>,
}

impl ToolContext {
    /// 最小上下文（直接调用工具时使用，无事件流）。
    pub fn new(tool_call_id: impl Into<String>, tool_name: impl Into<String>) -> Self {
        Self {
            reply_id: String::new(),
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            agent_id: String::new(),
            agent_name: String::new(),
            session_id: String::new(),
            user_id: None,
            metadata: serde_json::Map::new(),
            emitter: None,
            state: None,
        }
    }

    /// 推送执行进度（对应 Java `ToolEmitter` 的 emit）。
    ///
    /// 进度只发往事件流与 hook（供监控/日志），**不作为工具结果发给 LLM**；
    /// 工具方法的最终返回值才是 tool result。
    pub async fn emit_progress(&self, content: ContentBlock) {
        if let Some(tx) = &self.emitter {
            let _ = tx
                .send(AgentEvent::new(AgentEventKind::ToolProgress {
                    reply_id: self.reply_id.clone(),
                    tool_call_id: self.tool_call_id.clone(),
                    tool_call_name: self.tool_name.clone(),
                    content,
                }))
                .await;
        }
    }
}

/// 一次工具调用的快照（对应 Java `ToolInvocation`）。
#[derive(Debug, Clone)]
pub struct ToolInvocation {
    pub tool_name: String,
    pub input: Value,
    pub context: ToolContext,
}

impl ToolInvocation {
    /// 替换调用参数（拦截器改写参数用；改写后不再重新做 schema 校验，对齐 Java 语义）。
    pub fn with_input(mut self, input: Value) -> Self {
        self.input = input;
        self
    }
}

/// 工具调用拦截器：在 schema 校验之后、真实执行之前做 per-call 参数级检查。
///
/// 对应 Java `ToolCallInterceptor.intercept(invocation, next)` 责任链，Rust 形态改为
/// 前置/后置两段式（避免为链式泛型引入 boxed future 环形结构）：
/// - [`ToolCallInterceptor::before`] 对应 `next` 调用之前的检查，返回 `Some` 即短路；
/// - [`ToolCallInterceptor::after`] 对应拿到结果后的观察/改写（审计、结果规整）。
///
/// 常见动作映射：放行 = `before` 返回 None；策略拒绝 = 返回
/// `Some(ToolOutput::denied(..))`；参数不合法 = 返回 `Some(ToolOutput::error(..))`；
/// 改写参数 = 修改 `inv.input`；挂起 = 工具侧返回 [`Error::ToolSuspended`]。
#[async_trait::async_trait]
pub trait ToolCallInterceptor: Send + Sync {
    /// 链中位置：值越大越靠外层（先拦截、最后收到结果）；同值按注册顺序。对齐 Java `order()`。
    fn order(&self) -> i32 {
        1
    }

    /// 前置钩子：返回 `Some` 短路整条链（结果为该输出）。
    async fn before(&self, _inv: &mut ToolInvocation) -> Option<ToolOutput> {
        None
    }

    /// 后置钩子：观察或改写真实执行结果。
    async fn after(&self, _inv: &ToolInvocation, output: ToolOutput) -> ToolOutput {
        output
    }
}

/// 工具抽象：名称 + 描述 + JSON Schema 参数 + 异步执行体。
#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema 格式的参数定义。
    fn parameters(&self) -> Value;
    /// 执行工具。入参为模型给出的 JSON 对象。
    async fn call(&self, input: Value) -> Result<ToolOutput>;

    /// 带上下文的执行入口：默认退化到 [`Tool::call`]。
    ///
    /// 需要推送进度（长任务）或读取 agent 身份的工具覆写本方法，
    /// 用 `ctx.emit_progress(..)` 报告中间状态（对应 Java 工具方法的 `ToolEmitter` 注入参数）。
    async fn call_with_context(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        self.call(input).await
    }

    /// 是否只读（对齐 Java `ToolBase.isReadOnly`，默认 false）。
    ///
    /// EXPLORE 模式下只读工具自动放行、非只读一律拒绝；ACCEPT_EDITS 模式下
    /// 只读工具自动放行。该检查在规则引擎的工具自身检查层，bypass-immune。
    fn is_read_only(&self) -> bool {
        false
    }

    /// 规则内容匹配（对齐 Java `ToolBase.matchRule`）。
    ///
    /// `rule_content` 为 `None`（匹配整个工具）由规则引擎直接判定命中；
    /// 非 `None` 时默认不匹配（对齐 Java 默认实现 `ruleContent == null` 才命中），
    /// 需要参数级匹配的工具（如命令前缀）覆写本方法。
    fn matches_rule(&self, _rule_content: &str, _input: &Value) -> bool {
        false
    }

    /// 工具自身权限检查（对齐 Java `ToolBase.checkPermissions`，默认 Passthrough）。
    ///
    /// 返回 `None` = Passthrough，交给规则引擎的规则表与模式默认策略继续裁决；
    /// 返回 `Some` 即终审（bypass-immune，优先于 allow 规则与 BYPASS 模式）。
    async fn check_permissions(
        &self,
        _input: &Value,
        _context: &PermissionContextState,
    ) -> Option<PermissionDecision> {
        None
    }
}

/// 参数校验（对齐 Java `ToolValidator` 的最小语义）：input 为对象且必填字段齐全。
///
/// 校验失败按 Java 语义返回 error 结果（不算 denied），模型可据此修正参数重试。
fn validate_input(schema: &Value, input: &Value) -> std::result::Result<(), String> {
    if !input.is_object() {
        return Err("tool input must be a JSON object".to_string());
    }
    let Some(required) = schema.get("required").and_then(Value::as_array) else {
        return Ok(());
    };
    let missing: Vec<&str> = required
        .iter()
        .filter_map(Value::as_str)
        .filter(|key| input.get(*key).map(Value::is_null).unwrap_or(true))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("missing required parameters: {}", missing.join(", ")))
    }
}

#[cfg(test)]
mod tests;
