//! 自我观察工具：`self_state`（过程状态镜子）与 `self_review`（自省）。
//!
//! 与用户对齐的设计原则：
//! - 框架只提供镜子与时机，判断权留给模型：不设自动触发阈值（大任务本来就必须
//!   多步骤）、不做硬拦截、不往主 system prompt 里加行为规则。
//! - `self_state`：按需返回模型自己的过程事实（本回合目标、迭代与调用计数、
//!   最近写操作、改过的目标、自己用 `update_plan` 立的清单、上下文用量）。
//!   只读、无副作用；工具调用与结果在 IDE 时间线可见（对用户透明）。
//! - `self_review`：模型自己决定何时调用；用**主模型**跑一次紧凑输入的自省
//!   （目标 + 自己立的计划 + 过程状态 + 最近若干步动作与结果摘要），结论作为
//!   一条「写给自己」的批注回到模型自己的上下文——不面向用户展示、不打断
//!   主循环、不替模型做决定。

use super::*;

use agentscope_core::context::RuntimeContext;
use agentscope_core::message::{ContentBlock, Msg, Role, ToolResultState};
use agentscope_core::middleware::{Middleware, ReasoningInput};
use agentscope_core::model::{ChatRequest, GenerateOptions, Model};
use agentscope_core::state::AgentState;

use crate::compaction::{FALLBACK_TRIGGER_TOKENS, estimate_tokens, is_synthetic};
use crate::memory::COMPACTION_SUMMARY_MSG_NAME;

/// 自省调用时喂给主模型的说明（只用于这一次自省请求，不进主 agent 的常驻提示词）。
const SELF_REVIEW_SYSTEM_PROMPT: &str = "你在做一次自我回顾：下面是你自己在这项任务里的过程\
事实——目标、你写下的计划、当前状态，以及你最近若干步的动作与结果摘要。请看一眼自己的作业\
过程并给出简短判断。\n\n\
判断时注意：\n\
- 任务本来就需要很多步、很多次读取或探索是正常的，不要只因为步数或调用次数多就判为有问题。\n\
- 要看的是：这些动作是否在推进用户的目标？有没有在重复同一件事、方向偏了、卡在反复失败的\
做法上、或者其实已到可以收尾 / 该停下来问用户的节点？\n\
- 只依据材料里的事实，不猜没看到的文件内容。\n\
- 不要执行新操作，也不要写代码补丁，只给判断。\n\n\
用中文简短回答，格式：\n\
结论：在轨 / 跑偏 / 卡住\n\
理由：1–3 句，引用材料里的具体事实\n\
建议：下一步怎么做（继续 / 换路 / 收尾 / 问用户）";

/// 最近多少步的动作进入自省摘要（只截取最近，输入保持紧凑）。
const REVIEW_RECENT_STEPS: usize = 8;

/// 过程状态里写操作列表最多展示多少项。
const MAX_WRITE_OPS: usize = 25;

/// 计划清单最多展示多少项。
const MAX_PLAN_ITEMS: usize = 40;

/// 写操作目标识别的路径类入参键（按优先级）。
const PATH_KEYS: [&str; 5] = ["pathInProject", "file_path", "filePath", "path", "file"];

/// `self_state` / `self_review` 共享的只读配置：构建期从 harness builder 固化的
/// 事实（实际生效的迭代上限 / 上下文窗口 / 压缩阈值 / 只读工具谓词）。
#[derive(Clone)]
pub struct SelfStateConfig {
    /// ReAct 迭代上限（与 ReActAgent 实际 `max_iters` 一致）。
    pub max_iters: usize,
    /// 模型上下文窗口（token；0 = 未知）。
    pub context_window: usize,
    /// 自动压缩的 token 触发阈值（0 = 未启用/未知）。
    pub compact_trigger_tokens: usize,
    /// 自动压缩的消息数触发阈值（0 = 不按条数触发）。
    pub compact_trigger_messages: usize,
    /// 按名查询工具是否只读（来自 toolkit 快照）；用于判定「写操作」。
    pub is_read_only: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

/// ReActAgent 未显式配置时的迭代上限（对齐 core `ReActAgent::builder()` 默认值 10）。
pub const DEFAULT_MAX_ITERS: usize = 10;

impl SelfStateConfig {
    /// 最小配置（无只读谓词 → 所有调用都算写操作）：测试与最小场景用。
    pub fn new(max_iters: usize) -> Self {
        Self {
            max_iters,
            context_window: 0,
            compact_trigger_tokens: 0,
            compact_trigger_messages: 0,
            is_read_only: Arc::new(|_| false),
        }
    }

    /// 由模型窗口与压缩配置算出的默认压缩阈值（与 compaction 触发口径一致）。
    pub fn compaction_trigger(window: usize, trigger_tokens: usize, reserved: usize) -> usize {
        if trigger_tokens > 0 {
            trigger_tokens
        } else if window > 0 {
            window.saturating_sub(reserved).max(1)
        } else {
            FALLBACK_TRIGGER_TOKENS
        }
    }
}

/// 一条工具调用的视图。
struct CallView {
    name: String,
    input: Value,
}

/// 一条工具结果的视图。
struct ResultView {
    name: String,
    state: ToolResultState,
    text: String,
}

/// 本回合的一步（一次模型调用及其工具调用与结果）。
struct StepView {
    text: String,
    calls: Vec<CallView>,
    results: Vec<ResultView>,
}

/// 本回合的过程视图：从活状态上下文推导，不维护额外计数器。
struct TurnView {
    goal: Option<String>,
    steps: Vec<StepView>,
    context_messages: usize,
    context_tokens: usize,
}

/// 从回合视图提炼的过程统计。
struct TurnStats {
    current_step: usize,
    step_calls: usize,
    total_calls: usize,
    last_write_step: Option<usize>,
    write_ops: Vec<String>,
}

/// 是否为真实用户输入（本回合目标的来源）：排除框架注入的合成消息
/// （压缩摘要、空响应重试提示等）。
fn is_real_user_message(msg: &Msg) -> bool {
    msg.role == Role::User
        && msg.name != "system"
        && msg.name != COMPACTION_SUMMARY_MSG_NAME
        && !is_synthetic(msg)
}

/// 块列表中的文本拼接（工具结果输出预览用）。
fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 取前 `max` 字符（超出加省略号）。
fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().nth(max).is_some() {
        out.push('…');
    }
    out
}

/// 写操作的目标摘要：优先取路径类字段，否则取入参 JSON 预览。
fn describe_write_target(name: &str, input: &Value) -> String {
    for key in PATH_KEYS {
        if let Some(path) = input.get(key).and_then(Value::as_str) {
            return format!("{name} {path}");
        }
    }
    format!("{name} {}", clip(&input.to_string(), 80))
}

fn result_state_label(state: ToolResultState) -> &'static str {
    match state {
        ToolResultState::Success => "成功",
        ToolResultState::Error => "失败",
        ToolResultState::Denied => "被拒绝",
        ToolResultState::Interrupted => "被中断",
        ToolResultState::Running => "运行中",
        ToolResultState::Suspended => "挂起",
    }
}

/// 从活状态上下文构造本回合视图（最后一条真实用户消息之后的部分）。
fn turn_view(state: &AgentState) -> TurnView {
    let context = &state.context;
    let start = context.iter().rposition(is_real_user_message).unwrap_or(0);
    let mut goal = None;
    let mut steps: Vec<StepView> = Vec::new();
    for msg in &context[start..] {
        match msg.role {
            Role::User if is_real_user_message(msg) => {
                goal = Some(msg.text());
            }
            Role::Assistant => {
                let calls = msg
                    .tool_uses()
                    .into_iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse { name, input, .. } => Some(CallView {
                            name: name.clone(),
                            input: input.clone(),
                        }),
                        _ => None,
                    })
                    .collect();
                steps.push(StepView {
                    text: msg.text(),
                    calls,
                    results: Vec::new(),
                });
            }
            Role::Tool => {
                if let Some(step) = steps.last_mut() {
                    for block in &msg.content {
                        if let ContentBlock::ToolResult {
                            name,
                            state,
                            output,
                            ..
                        } = block
                        {
                            step.results.push(ResultView {
                                name: name.clone(),
                                state: *state,
                                text: blocks_text(output),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    TurnView {
        goal,
        steps,
        context_messages: context.len(),
        context_tokens: estimate_tokens(context),
    }
}

fn turn_stats(config: &SelfStateConfig, steps: &[StepView]) -> TurnStats {
    let mut total_calls = 0usize;
    let mut last_write_step = None;
    let mut write_ops: Vec<String> = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let step_index = i + 1;
        total_calls += step.calls.len();
        let mut wrote = false;
        for call in &step.calls {
            if !(config.is_read_only)(&call.name) {
                wrote = true;
                let label = describe_write_target(&call.name, &call.input);
                if !write_ops.contains(&label) {
                    write_ops.push(label);
                }
            }
        }
        if wrote {
            last_write_step = Some(step_index);
        }
    }
    TurnStats {
        current_step: steps.len(),
        step_calls: steps.last().map(|s| s.calls.len()).unwrap_or(0),
        total_calls,
        last_write_step,
        write_ops,
    }
}

/// 最近一次 `update_plan` 调用里模型自己立的清单（原样呈现状态与内容）。
fn latest_plan(steps: &[StepView]) -> Option<Vec<String>> {
    for step in steps.iter().rev() {
        for call in step.calls.iter().rev() {
            if call.name != "update_plan" {
                continue;
            }
            let entries = call.input.get("entries").and_then(Value::as_array)?;
            let items = entries
                .iter()
                .filter_map(|entry| {
                    let content = entry.get("content").and_then(Value::as_str)?;
                    let status = entry
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("pending");
                    Some(format!("- [{status}] {content}"))
                })
                .collect::<Vec<_>>();
            return Some(items);
        }
    }
    None
}

/// build/test 类调用的名字片段：用于事实陈述「本回合有没有过验证类调用」。
/// 只认名字、不判断语义——出现任一片段即视为有过。
const VERIFICATION_NAME_FRAGMENTS: [&str; 6] =
    ["test", "build", "check", "lint", "compile", "verify"];

/// 每步镜子的一行事实（推理请求注入用；`None` = 本回合还没有工具调用，没什么可照）。
/// 只陈述累计事实与缺口（第几步、累计调用数、写操作、有没有验证类调用），
/// 不下结论、不下指令——怎么继续由模型自己决定。
fn process_facts_line(config: &SelfStateConfig, state: &AgentState) -> Option<String> {
    let view = turn_view(state);
    let stats = turn_stats(config, &view.steps);
    if stats.total_calls == 0 {
        return None;
    }
    let write_calls = view
        .steps
        .iter()
        .flat_map(|step| step.calls.iter())
        .filter(|call| !(config.is_read_only)(&call.name))
        .count();
    let had_verification = view.steps.iter().any(|step| {
        step.calls.iter().any(|call| {
            VERIFICATION_NAME_FRAGMENTS
                .iter()
                .any(|f| call.name.contains(f))
        })
    });
    let writes = if write_calls == 0 {
        "写操作 0 次".to_string()
    } else {
        format!(
            "写操作 {} 次（最近 {}）",
            write_calls,
            stats.write_ops.last().cloned().unwrap_or_default()
        )
    };
    let gap = if had_verification {
        ""
    } else {
        "；未见 build/test 类调用"
    }
    .to_owned();
    Some(format!(
        "[过程事实 · 框架注入] 第 {}/{} 步；本回合累计 {} 次工具调用，{}{}。\
         这是事实镜子，不是用户新消息也不是指令；怎么继续由你决定。",
        stats.current_step + 1,
        config.max_iters,
        stats.total_calls,
        writes,
        gap,
    ))
}

/// 同时在途调用的登记上限（按 reply_id 覆盖登记，超限淘汰最旧）。
const PROCESS_FACTS_MAX_TRACKED_CALLS: usize = 16;

/// 每步事实注记的 reminder 类别（合成消息标记，压缩与持久化层可据此识别）。
pub const PROCESS_FACTS_REMINDER_KIND: &str = "process_facts";

/// 每步推送的镜子：每次 reasoning 请求前注入一行本回合过程事实（合成消息，
/// 只改写发给模型的请求副本，不进持久历史——与 todo 状态提醒同一机制）。
/// 针对「多回合累计几十次调用、每批 5-15 个、单步看不到累计量」的形状：
/// 让模型每步都能看到自己已经走了多远。不自设阈值、不拦截、判断权归模型。
pub struct ProcessFactsMiddleware {
    config: SelfStateConfig,
    state_handles: Mutex<Vec<(String, Arc<Mutex<AgentState>>)>>,
}

impl ProcessFactsMiddleware {
    /// 装配：复用 self_state 的配置（步数上限、写判定谓词）。
    pub fn new(config: SelfStateConfig) -> Self {
        Self {
            config,
            state_handles: Mutex::new(Vec::new()),
        }
    }

    /// 登记本次调用的状态句柄（同 reply_id 覆盖，超上限淘汰最旧）。
    fn remember_state(&self, reply_id: &str, state: &Arc<Mutex<AgentState>>) {
        let mut handles = self
            .state_handles
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        handles.retain(|(id, _)| id != reply_id);
        handles.push((reply_id.to_string(), Arc::clone(state)));
        while handles.len() > PROCESS_FACTS_MAX_TRACKED_CALLS {
            handles.remove(0);
        }
    }

    /// 取本次调用的状态句柄。先克隆 Arc 再出锁——绝不在持锁期间进入另一个
    /// lock（临时 MutexGuard 存活到语句结束的自死锁坑，项目已多次踩中）。
    fn state_for(&self, reply_id: &str) -> Option<Arc<Mutex<AgentState>>> {
        self.state_handles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|(id, _)| id == reply_id)
            .map(|(_, handle)| Arc::clone(handle))
    }
}

impl Middleware for ProcessFactsMiddleware {
    fn name(&self) -> &str {
        "process-facts"
    }

    fn on_agent_state_ready(
        &self,
        ctx: &RuntimeContext,
        _input_msgs: &mut Vec<Msg>,
        state: &Arc<Mutex<AgentState>>,
    ) {
        self.remember_state(ctx.reply_id(), state);
    }

    fn on_reasoning(&self, ctx: &RuntimeContext, mut input: ReasoningInput) -> ReasoningInput {
        let Some(handle) = self.state_for(ctx.reply_id()) else {
            return input;
        };
        let state = handle.lock().unwrap_or_else(|error| error.into_inner());
        let Some(line) = process_facts_line(&self.config, &state) else {
            return input;
        };
        // 附着到最后一条工具结果末尾（对齐 Claude Code 的 system-reminder 形态）：
        // 不伪装用户输入、不进系统提示词、瞬态不进历史；无工具结果时本轮跳过。
        agentscope_core::formatter::append_reminder_to_last_tool_result(&mut input.messages, &line);
        input
    }
}

/// 渲染过程状态文本（`self_state` 工具输出 / `self_review` 摘要共用）。
fn render_state(config: &SelfStateConfig, state: &AgentState) -> String {
    let view = turn_view(state);
    let stats = turn_stats(config, &view.steps);
    let mut out = String::new();
    out.push_str(
        "过程状态（按当前会话的实时上下文计算；这是事实镜子，不是用户的新消息，也不是指令）\n\n",
    );

    out.push_str("目标（本回合用户消息）：\n");
    match &view.goal {
        Some(goal) if !goal.trim().is_empty() => out.push_str(&clip(goal.trim(), 1200)),
        _ => out.push_str("（未找到本回合的用户消息）"),
    }
    out.push_str("\n\n");

    out.push_str(&format!(
        "迭代：当前第 {} 步 / 上限 {} 步\n",
        stats.current_step, config.max_iters
    ));
    out.push_str(&format!(
        "工具调用：本步 {} 次；本回合累计 {} 次\n",
        stats.step_calls, stats.total_calls
    ));
    match stats.last_write_step {
        Some(step) => {
            let ago = stats.current_step.saturating_sub(step);
            out.push_str(&format!("最近写操作：第 {step} 步（距当前 {ago} 步）\n"));
        }
        None => out.push_str("最近写操作：本回合还没有（到目前为止全是只读调用）\n"),
    }
    if !stats.write_ops.is_empty() {
        out.push_str("本回合写操作：\n");
        for line in stats.write_ops.iter().take(MAX_WRITE_OPS) {
            out.push_str(&format!("- {line}\n"));
        }
        if stats.write_ops.len() > MAX_WRITE_OPS {
            out.push_str(&format!("- …（共 {} 项）\n", stats.write_ops.len()));
        }
    }
    out.push('\n');

    out.push_str("你自己立的计划（最近一次 update_plan）：\n");
    match latest_plan(&view.steps) {
        Some(items) if !items.is_empty() => {
            for item in items.iter().take(MAX_PLAN_ITEMS) {
                out.push_str(&format!("{item}\n"));
            }
            if items.len() > MAX_PLAN_ITEMS {
                out.push_str(&format!("- …（共 {} 项）\n", items.len()));
            }
        }
        _ => out.push_str("（本回合还没有用 update_plan 立过计划）\n"),
    }
    out.push('\n');

    out.push_str(&format!(
        "上下文：{} 条消息，估算约 {} tokens",
        view.context_messages, view.context_tokens
    ));
    if config.context_window > 0 {
        out.push_str(&format!("；模型窗口 {} tokens", config.context_window));
    } else {
        out.push_str("；模型窗口未知");
    }
    if config.compact_trigger_tokens > 0 || config.compact_trigger_messages > 0 {
        let mut parts = Vec::new();
        if config.compact_trigger_tokens > 0 {
            parts.push(format!("估算 ≥ {} tokens", config.compact_trigger_tokens));
        }
        if config.compact_trigger_messages > 0 {
            parts.push(format!("消息数 ≥ {}", config.compact_trigger_messages));
        }
        out.push_str(&format!("；自动压缩触发：{}", parts.join(" 或 ")));
    }
    out.push('\n');
    out
}

/// 自省摘要：过程状态 + 最近若干步的动作与结果（紧凑、截断）。
fn render_review_digest(
    config: &SelfStateConfig,
    state: &AgentState,
    focus: Option<&str>,
) -> String {
    let view = turn_view(state);
    let mut out = render_state(config, state);
    out.push('\n');

    let total = view.steps.len();
    let start = total.saturating_sub(REVIEW_RECENT_STEPS);
    out.push_str(&format!(
        "最近 {} 步的动作与结果（按时间顺序；本次调用发生在第 {total} 步）：\n",
        total - start
    ));
    if total == 0 {
        out.push_str("（还没有任何一步）\n");
    }
    for (i, step) in view.steps.iter().enumerate().skip(start) {
        out.push_str(&format!("\n— 第 {} 步\n", i + 1));
        let text = step.text.trim();
        if !text.is_empty() {
            out.push_str(&format!("你当时说：{}\n", clip(text, 300)));
        }
        if step.calls.is_empty() {
            out.push_str("（本步没有工具调用）\n");
        }
        for call in &step.calls {
            out.push_str(&format!(
                "调用：{} {}\n",
                call.name,
                clip(&call.input.to_string(), 160)
            ));
        }
        for result in &step.results {
            out.push_str(&format!(
                "结果（{} · {}）：{}\n",
                result.name,
                result_state_label(result.state),
                clip(result.text.trim(), 200)
            ));
        }
    }
    if let Some(focus) = focus {
        out.push_str(&format!("\n这次想重点看的（你自己提的）：{focus}\n"));
    }
    out
}

/// `self_state`：让模型按需查看自己的过程状态（只读、无副作用；调用与结果在
/// IDE 时间线可见，用户同样看得到）。
pub struct SelfStateTool {
    config: SelfStateConfig,
}

impl SelfStateTool {
    /// 工具名。
    pub const NAME: &'static str = "self_state";

    /// 绑定共享配置。
    pub fn new(config: SelfStateConfig) -> Self {
        Self { config }
    }
}

#[async_trait::async_trait]
impl Tool for SelfStateTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Look at your own process state for the current turn: the goal (the user message you are \
working on), how many ReAct steps and tool calls you have made so far, when you last wrote or \
changed something, what you touched, the task list you set with update_plan, and how full the \
context is. A read-only mirror of facts — it draws no conclusions for you. Call it whenever you \
want to see what you have actually been doing before deciding the next move; you decide whether \
and when."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "required": []
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call_with_context(
        &self,
        _input: Value,
        ctx: &ToolContext,
    ) -> agentscope_core::Result<ToolOutput> {
        let Some(state_handle) = &ctx.state else {
            return Ok(ToolOutput::error(
                "self_state requires an active agent state (call inside an agent run).",
            ));
        };
        let state = state_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Ok(ToolOutput::ok(render_state(&self.config, &state)))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

/// `self_review`：模型自己决定何时做一次自省；用主模型跑一次紧凑输入的自省并把
/// 结论作为「写给自己」的批注返回（不硬性拦截，怎么取舍由模型自己定）。
pub struct SelfReviewTool {
    model: Arc<dyn Model>,
    config: SelfStateConfig,
}

impl SelfReviewTool {
    /// 工具名。
    pub const NAME: &'static str = "self_review";

    /// 绑定主模型（自省也由主模型做）与共享配置。
    pub fn new(model: Arc<dyn Model>, config: SelfStateConfig) -> Self {
        Self { model, config }
    }
}

#[async_trait::async_trait]
impl Tool for SelfReviewTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Step back and review your own work so far: one reflection pass with your own model over a \
compact digest of your goal, your plan, your self_state and your recent steps. Returns its \
verdict to you (on track / drifting / stuck — why — what to do next) as a note to yourself. \
Read-only: it does not touch the workspace, does not interrupt you, and does not command you — \
you decide what to do with the result. Call it whenever you want a fresh look before continuing \
(for example after a long stretch of similar calls, after repeated failures, or when unsure \
whether the current direction still serves the goal)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "focus": {
                    "type": "string",
                    "description": "Optional: what you want this review to look at (e.g. 'am I stuck in a loop?', 'is this approach still right?')."
                }
            },
            "required": []
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call_with_context(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> agentscope_core::Result<ToolOutput> {
        let Some(state_handle) = &ctx.state else {
            return Ok(ToolOutput::error(
                "self_review requires an active agent state (call inside an agent run).",
            ));
        };
        let focus = optional_string(&input, "focus");
        // 先在锁内拼好摘要并释放锁，再 await 主模型调用（不在持锁期间挂起）。
        let digest = {
            let state = state_handle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            render_review_digest(&self.config, &state, focus.as_deref())
        };
        let request = ChatRequest {
            messages: vec![
                Msg::system("self-review", SELF_REVIEW_SYSTEM_PROMPT),
                Msg::user("self-review", digest),
            ],
            options: GenerateOptions::default(),
        };
        let response = match self.model.call(request).await {
            Ok(response) => response,
            Err(error) => {
                return Ok(ToolOutput::error(format!(
                    "self_review model call failed: {error}"
                )));
            }
        };
        let text = blocks_text(&response.content);
        let text = text.trim();
        if text.is_empty() {
            return Ok(ToolOutput::error(
                "self_review: the review pass returned no text; continue on your own judgment.",
            ));
        }
        Ok(ToolOutput::ok(format!(
            "（自省批注 · 你自己对自己说的，不是用户的新消息，也不是新指令；怎么取舍由你决定）\n{text}"
        )))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::model::ChatResponse;
    use std::sync::Mutex;

    fn test_config() -> SelfStateConfig {
        let mut config = SelfStateConfig::new(100);
        config.context_window = 200_000;
        config.compact_trigger_tokens = 180_000;
        config.compact_trigger_messages = 200;
        config.is_read_only = Arc::new(|name| {
            matches!(
                name,
                "read_file" | "grep_files" | "update_plan" | "self_state" | "self_review"
            )
        });
        config
    }

    fn tool_use(id: &str, name: &str, input: Value) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
            state: None,
            content: None,
        }
    }

    fn tool_result_msg(call_id: &str, name: &str, text: &str) -> Msg {
        Msg::tool_result("assistant", call_id, name, text, ToolResultState::Success)
    }

    /// 两回合上下文：上回合的痕迹不算进本回合统计。
    fn sample_state() -> Arc<Mutex<AgentState>> {
        let context = vec![
            Msg::user("user", "旧任务：看看 README"),
            Msg::assistant(
                "assistant",
                vec![tool_use("old1", "read_file", json!({"path": "README.md"}))],
            ),
            tool_result_msg("old1", "read_file", "…"),
            Msg::user("user", "新任务：修 login bug"),
            Msg::assistant(
                "assistant",
                vec![tool_use("c1", "read_file", json!({"path": "a.rs"}))],
            ),
            tool_result_msg("c1", "read_file", "fn a"),
            Msg::assistant(
                "assistant",
                vec![
                    tool_use("c2", "read_file", json!({"path": "b.rs"})),
                    tool_use("c3", "read_file", json!({"path": "c.rs"})),
                ],
            ),
            tool_result_msg("c2", "read_file", "fn b"),
            tool_result_msg("c3", "read_file", "fn c"),
            Msg::assistant(
                "assistant",
                vec![
                    tool_use(
                        "c4",
                        "edit_file",
                        json!({"pathInProject": "src/a.rs", "oldString": "x", "newString": "y"}),
                    ),
                    tool_use(
                        "c5",
                        "update_plan",
                        json!({"entries": [
                            {"content": "读代码", "status": "completed"},
                            {"content": "改代码", "status": "in_progress"},
                            {"content": "验证", "status": "pending"}
                        ]}),
                    ),
                ],
            ),
            tool_result_msg("c4", "edit_file", "ok"),
            tool_result_msg("c5", "update_plan", "Plan updated"),
            Msg::assistant("assistant", vec![tool_use("c6", "self_state", json!({}))]),
        ];
        let mut state = AgentState::new();
        state.context = context;
        Arc::new(Mutex::new(state))
    }

    #[test]
    fn state_render_counts_only_current_turn_and_reports_write_and_plan() {
        let state = sample_state();
        let guard = state.lock().unwrap();
        let text = render_state(&test_config(), &guard);
        assert!(text.contains("新任务：修 login bug"), "{text}");
        assert!(
            !text.contains("旧任务：看看 README"),
            "上一回合不算进本回合: {text}"
        );
        // 第 4 步（含本次 self_state 调用），本步 1 次调用，本回合累计 1+2+2+1=6。
        assert!(text.contains("当前第 4 步 / 上限 100 步"), "{text}");
        assert!(text.contains("本步 1 次；本回合累计 6 次"), "{text}");
        // 最近写操作在第 3 步（距当前 1 步），目标是 edit_file 的路径参数。
        assert!(text.contains("第 3 步（距当前 1 步）"), "{text}");
        assert!(text.contains("edit_file src/a.rs"), "{text}");
        // 自己立的计划原样呈现。
        assert!(text.contains("[in_progress] 改代码"), "{text}");
        assert!(text.contains("[pending] 验证"), "{text}");
        // 上下文窗口与压缩阈值。
        assert!(text.contains("模型窗口 200000 tokens"), "{text}");
        assert!(text.contains("180000"), "{text}");
    }

    #[test]
    fn state_render_without_writes_or_plan_says_so() {
        let mut state = AgentState::new();
        state.context = vec![
            Msg::user("user", "读一下文件"),
            Msg::assistant(
                "assistant",
                vec![tool_use("c1", "read_file", json!({"path": "x"}))],
            ),
            Msg::assistant("assistant", vec![tool_use("c2", "self_state", json!({}))]),
        ];
        let text = render_state(&test_config(), &state);
        assert!(text.contains("第 2 步 / 上限 100 步"), "{text}");
        assert!(text.contains("本回合还没有"), "{text}");
        assert!(
            text.contains("本回合还没有用 update_plan 立过计划"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn self_state_tool_reads_live_state_and_errors_without_state() {
        let tool = SelfStateTool::new(test_config());
        assert_eq!(tool.name(), "self_state");
        assert!(tool.is_read_only());

        let mut ctx = ToolContext::new("call_1", SelfStateTool::NAME);
        let out = tool.call_with_context(json!({}), &ctx).await.unwrap();
        assert_eq!(
            out.state,
            ToolResultState::Error,
            "无状态句柄应报错不是假成功"
        );

        ctx.state = Some(sample_state());
        let out = tool.call_with_context(json!({}), &ctx).await.unwrap();
        assert_eq!(out.state, ToolResultState::Success);
        assert!(out.content.contains("修 login bug"), "{}", out.content);
    }

    struct RecordingModel {
        reply: String,
        seen: Mutex<Vec<ChatRequest>>,
    }

    #[async_trait::async_trait]
    impl Model for RecordingModel {
        async fn call(&self, request: ChatRequest) -> agentscope_core::Result<ChatResponse> {
            self.seen.lock().unwrap().push(request);
            Ok(ChatResponse::from_text(self.reply.clone()))
        }
    }

    #[tokio::test]
    async fn self_review_calls_main_model_with_compact_digest_and_returns_note() {
        let model = Arc::new(RecordingModel {
            reply: "结论：在轨\n理由：正在按计划改 src/a.rs。\n建议：继续。".into(),
            seen: Mutex::new(Vec::new()),
        });
        let tool = SelfReviewTool::new(Arc::clone(&model) as Arc<dyn Model>, test_config());

        let mut ctx = ToolContext::new("call_1", SelfReviewTool::NAME);
        ctx.state = Some(sample_state());
        let out = tool
            .call_with_context(json!({"focus": "方向对吗"}), &ctx)
            .await
            .unwrap();
        assert_eq!(out.state, ToolResultState::Success);
        assert!(out.content.contains("自省批注"), "{}", out.content);
        assert!(out.content.contains("结论：在轨"), "{}", out.content);

        let seen = model.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "自省应恰好调用一次主模型");
        let request = &seen[0];
        assert!(
            request.options.tools.is_empty(),
            "自省调用不带工具，避免递归"
        );
        assert_eq!(request.messages.len(), 2);
        assert!(request.messages[0].text().contains("自我回顾"));
        let digest = request.messages[1].text();
        assert!(digest.contains("新任务：修 login bug"), "{digest}");
        assert!(digest.contains("edit_file src/a.rs"), "{digest}");
        assert!(digest.contains("[in_progress] 改代码"), "{digest}");
        assert!(digest.contains("方向对吗"), "focus 应进入摘要: {digest}");
        assert!(digest.contains("最近"), "应含最近步骤摘要: {digest}");
    }

    #[tokio::test]
    async fn self_review_reports_error_when_model_fails_or_returns_nothing() {
        struct FailingModel;
        #[async_trait::async_trait]
        impl Model for FailingModel {
            async fn call(&self, _request: ChatRequest) -> agentscope_core::Result<ChatResponse> {
                Err(agentscope_core::Error::Other("boom".into()))
            }
        }
        let mut ctx = ToolContext::new("call_1", SelfReviewTool::NAME);
        ctx.state = Some(sample_state());
        let tool = SelfReviewTool::new(Arc::new(FailingModel), test_config());
        let out = tool.call_with_context(json!({}), &ctx).await.unwrap();
        assert_eq!(out.state, ToolResultState::Error);
        assert!(
            out.content.contains("self_review model call failed"),
            "{}",
            out.content
        );

        let empty = Arc::new(RecordingModel {
            reply: String::new(),
            seen: Mutex::new(Vec::new()),
        });
        let tool = SelfReviewTool::new(empty, test_config());
        let out = tool.call_with_context(json!({}), &ctx).await.unwrap();
        assert_eq!(out.state, ToolResultState::Error);
        assert!(out.content.contains("returned no text"), "{}", out.content);
    }

    #[test]
    fn process_facts_line_none_without_tool_calls() {
        let mut state = AgentState::new();
        state.context = vec![Msg::user("user", "看看 README")];
        assert!(process_facts_line(&test_config(), &state).is_none());
    }

    #[test]
    fn process_facts_line_states_counts_writes_and_verification_gap() {
        let state = sample_state();
        let guard = state.lock().unwrap();
        let line = process_facts_line(&test_config(), &guard).expect("有调用应有事实行");
        assert!(line.contains("第 5/100 步"), "{line}");
        assert!(line.contains("本回合累计 6 次工具调用"), "{line}");
        assert!(line.contains("写操作 1 次"), "{line}");
        assert!(line.contains("最近 edit_file src/a.rs"), "{line}");
        assert!(line.contains("未见 build/test 类调用"), "{line}");
    }

    #[test]
    fn process_facts_middleware_injects_transient_reminder_per_step() {
        let mw = ProcessFactsMiddleware::new(test_config());
        let state = sample_state();
        let ctx = RuntimeContext::new().with_reply_id("r1");
        let before = state.lock().unwrap().context.len();
        let mut msgs = Vec::new();
        mw.on_agent_state_ready(&ctx, &mut msgs, &state);

        let input = mw.on_reasoning(
            &ctx,
            ReasoningInput {
                messages: vec![
                    Msg::user("user", "继续"),
                    Msg::tool_result(
                        "system",
                        "call_1",
                        "some_tool",
                        "tool output",
                        agentscope_core::message::ToolResultState::Success,
                    ),
                ],
                options: GenerateOptions::default(),
            },
        );
        assert_eq!(input.messages.len(), 2, "附着不改消息数");
        let note = input.messages.last().unwrap();
        // Msg::text() 只取顶层 Text 块；附着文本进 ToolResult.output，用
        // extract_text_content（适配器同款序列化路径）观察。
        let note_text = agentscope_core::formatter::extract_text_content(note);
        assert!(note_text.contains("过程事实"), "{}", note_text);
        // 瞬态：只改写请求副本，不落进活状态历史。
        assert_eq!(state.lock().unwrap().context.len(), before, "注记不进历史");
    }

    #[test]
    fn process_facts_middleware_passthrough_without_state() {
        let mw = ProcessFactsMiddleware::new(test_config());
        let ctx = RuntimeContext::new().with_reply_id("nope");
        let input = mw.on_reasoning(
            &ctx,
            ReasoningInput {
                messages: vec![Msg::user("user", "hi")],
                options: GenerateOptions::default(),
            },
        );
        assert_eq!(input.messages.len(), 1, "未登记状态句柄不应注入");
    }
}
