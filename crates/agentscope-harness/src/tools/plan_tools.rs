//! Plan 模式工具：`plan_enter` / `plan_write` / `plan_exit` 与 `update_plan`。

use super::*;
// ===========================================================================
// Plan 模式工具（对应 Java PlanModeTools：plan_enter / plan_write / plan_exit）
// ===========================================================================

/// `plan_enter` 工具：进入计划模式。
pub struct PlanEnterTool {
    manager: Arc<PlanModeManager>,
}

impl PlanEnterTool {
    /// 工具名。
    pub const NAME: &'static str = "plan_enter";

    /// 绑定计划模式管理器。
    pub fn new(manager: Arc<PlanModeManager>) -> Self {
        Self { manager }
    }
}

#[async_trait::async_trait]
impl Tool for PlanEnterTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Enter plan mode. Use when the user asks you to just plan a task, or when you need to \
outline the implementation steps for a non-trivial task before coding."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "required": []
        })
    }

    async fn call_with_context(&self, _input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let Some(state_handle) = &ctx.state else {
            return Ok(ToolOutput::error(
                "plan_enter requires an active agent state (call inside an agent run).",
            ));
        };
        let mut state = state_handle.lock().unwrap_or_else(|e| e.into_inner());
        if self.manager.is_plan_active(Some(&state)) {
            return Ok(ToolOutput::ok(
                "Already in plan mode. Continue researching and writing your plan with plan_write.",
            ));
        }
        self.manager.enter(&mut state);
        Ok(ToolOutput::ok(
            "Entered plan mode. Research the task, then write your plan to the plan file with \
plan_write. Do not make any code changes while in plan mode.",
        ))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

/// `plan_write` 工具：把计划写入计划文件。
pub struct PlanWriteTool {
    manager: Arc<PlanModeManager>,
    workspace: Arc<WorkspaceManager>,
}

impl PlanWriteTool {
    /// 工具名。
    pub const NAME: &'static str = "plan_write";

    /// 绑定管理器与工作区。
    pub fn new(manager: Arc<PlanModeManager>, workspace: Arc<WorkspaceManager>) -> Self {
        Self { manager, workspace }
    }
}

#[async_trait::async_trait]
impl Tool for PlanWriteTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Write your plan to the plan file. Only available in plan mode. The plan should contain: \
a short goal statement, the ordered implementation steps, and the verification steps."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "feature": {
                    "type": "string",
                    "description": "Feature directory name (spec mode): e.g. 001-user-login. \
The spec is written to {plan_dir}/{feature}/spec.md; use the next sequential number \
(check existing directories first). Omit to write the default plan file."
                },
                "content": {
                    "type": "string",
                    "description": "The full plan content (markdown)"
                }
            },
            "required": ["content"]
        })
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let Some(content) = optional_string(&input, "content") else {
            return Ok(ToolOutput::error("content is required"));
        };
        let feature = optional_string(&input, "feature");
        let Some(state_handle) = &ctx.state else {
            return Ok(ToolOutput::error(
                "plan_write requires an active agent state (call inside an agent run).",
            ));
        };
        // guard 限定在块内释放，不跨 await（std MutexGuard 非 Send）。
        // plan 态：写计划文件（批准载体）；非 plan 态：同一文件兼作活文档
        // （spec 模式）——执行期需求变更时用它保持 spec 与实际一致，不再报错。
        // feature 参数：按需求分目录（spec 模式），路径 {plan_dir}/{feature}/spec.md，
        // 并记录为会话的计划文件（后续 plan_write/plan_exit/plan_status 都指向它）。
        let (plan_active, path) = {
            let mut state = state_handle.lock().unwrap_or_else(|e| e.into_inner());
            let plan_active = self.manager.is_plan_active(Some(&state));
            let path = match &feature {
                Some(feature) => {
                    let path = self.manager.feature_plan_file(feature);
                    state.plan_mode_context.current_plan_file = Some(path.clone());
                    path
                }
                None => self.manager.plan_file_path(Some(&state)),
            };
            (plan_active, path)
        };
        match self
            .workspace
            .write_utf8_workspace_relative(&RuntimeContext::new(), &path, &content)
            .await
        {
            Ok(()) => Ok(ToolOutput::ok(if plan_active {
                format!(
                    "Plan written to {path}. Review it, then call plan_exit when ready to implement."
                )
            } else {
                format!(
                    "Spec updated at {path} (plan mode is off — the plan file doubles as the \
living spec; keep it in sync when requirements change during implementation)."
                )
            })),
            Err(error) => Ok(ToolOutput::error(format!("failed to write plan: {error}"))),
        }
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

/// `update_plan` 工具：更新会话任务清单（pending / in_progress / completed）。
/// 纯会话内呈现——工具只做校验与统计回显，条目由宿主层（acp drive_turn）从
/// 工具入参提取并转成 ACP `plan_update` 帧给前端渲染；不落盘、无状态。
/// `is_read_only = true`：不写任何用户文件，plan 模式白名单自动放行（plan 态
/// 下也可用它呈现研究/设计进度），权限层免确认。
pub struct UpdatePlanTool;

#[async_trait::async_trait]
impl Tool for UpdatePlanTool {
    fn name(&self) -> &str {
        "update_plan"
    }

    fn description(&self) -> &str {
        "Update the session task list shown in the IDE plan panel. Pass the FULL list every \
time (it replaces the previous one). Each entry: content (short imperative), status \
(pending / in_progress / completed), optional priority (high / medium / low, default \
medium). Keep exactly one entry in_progress while working; mark completed as soon as \
a step is done and verified."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "entries": {
                    "type": "array",
                    "description": "The full task list (replaces the previous one)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": { "type": "string", "description": "Short imperative step" },
                            "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] },
                            "priority": { "type": "string", "enum": ["high", "medium", "low"] }
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["entries"]
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call_with_context(&self, input: Value, _ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let Some(entries) = input.get("entries").and_then(Value::as_array) else {
            return Ok(ToolOutput::error("entries (array) is required"));
        };
        if entries.is_empty() {
            return Ok(ToolOutput::error("entries must not be empty"));
        }
        let mut stats = [0usize; 3]; // pending / in_progress / completed
        for (index, entry) in entries.iter().enumerate() {
            let Some(content) = entry.get("content").and_then(Value::as_str) else {
                return Ok(ToolOutput::error(format!("entries[{index}].content is required")));
            };
            if content.trim().is_empty() {
                return Ok(ToolOutput::error(format!("entries[{index}].content must not be empty")));
            }
            let status = entry.get("status").and_then(Value::as_str).unwrap_or_default();
            let slot = match status {
                "pending" => 0,
                "in_progress" => 1,
                "completed" => 2,
                other => {
                    return Ok(ToolOutput::error(format!(
                        "entries[{index}].status \"{other}\" is invalid (pending / in_progress / completed)"
                    )))
                }
            };
            stats[slot] += 1;
            if let Some(priority) = entry.get("priority").and_then(Value::as_str) {
                if !matches!(priority, "high" | "medium" | "low") {
                    return Ok(ToolOutput::error(format!(
                        "entries[{index}].priority \"{priority}\" is invalid (high / medium / low)"
                    )));
                }
            }
        }
        Ok(ToolOutput::ok(format!(
            "Task list updated: {} entries ({} pending, {} in progress, {} completed).",
            entries.len(),
            stats[0],
            stats[1],
            stats[2]
        )))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new("update_plan", "update_plan");
        self.call_with_context(input, &ctx).await
    }
}

/// `plan_exit` 工具：退出计划模式（需要用户批准，对应 Java checkPermissions → ask）。
pub struct PlanExitTool {
    manager: Arc<PlanModeManager>,
}

impl PlanExitTool {
    /// 工具名。
    pub const NAME: &'static str = "plan_exit";

    /// 绑定计划模式管理器。
    pub fn new(manager: Arc<PlanModeManager>) -> Self {
        Self { manager }
    }
}

#[async_trait::async_trait]
impl Tool for PlanExitTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Exit plan mode. Requires user approval. Call this only while plan mode is ACTIVE and \
the plan has been written with plan_write. If plan mode is already off, do NOT call this — \
revise the plan file directly with file tools and keep executing, or ask the user to switch \
to plan mode."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "required": []
        })
    }

    async fn check_permissions(
        &self,
        _input: &Value,
        _context: &agentscope_core::permission::PermissionContextState,
    ) -> Option<PermissionDecision> {
        // 对齐 Java PlanModeTools.planExit 的 checkPermissions → ask。
        Some(PermissionDecision::RequireApproval)
    }

    async fn call_with_context(&self, _input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let Some(state_handle) = &ctx.state else {
            return Ok(ToolOutput::error(
                "plan_exit requires an active agent state (call inside an agent run).",
            ));
        };
        let mut state = state_handle.lock().unwrap_or_else(|e| e.into_inner());
        if !self.manager.is_plan_active(Some(&state)) {
            return Ok(ToolOutput::ok("Not in plan mode; nothing to exit."));
        }
        self.manager.exit(&mut state);
        Ok(ToolOutput::ok(
            "Exited plan mode. You may now implement the plan.",
        ))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}
