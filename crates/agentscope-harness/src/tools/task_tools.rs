//! 后台任务工具：`task_output` / `task_cancel` / `task_list`，以及等待异步结果的
//! `WaitAsyncResultsTool`（含 `InboxProbe` 抽象）。

use super::*;
// ===========================================================================
// 后台任务工具（对应 Java TaskTool：task_output / task_cancel / task_list）
// ===========================================================================

/// epoch 毫秒 → `yyyy-MM-dd'T'HH:mm:ss'Z'`（对齐 Java TaskTool 的 ISO_FORMATTER）。
fn iso_from_millis(millis: i64) -> String {
    crate::memory::millis_to_iso8601(millis)
}

fn task_status_from_filter(filter: Option<&str>) -> Option<TaskStatus> {
    let filter = filter?.trim();
    if filter.is_empty() || filter.eq_ignore_ascii_case("all") {
        return None;
    }
    // 非法值按 Java 语义静默忽略（返回 None = 不过滤）。
    TaskStatus::as_str_all()
        .iter()
        .find(|(name, _)| filter.eq_ignore_ascii_case(name))
        .map(|(_, status)| *status)
}

fn task_result_state(status: TaskStatus) -> ToolResultState {
    match status {
        TaskStatus::Failed => ToolResultState::Error,
        TaskStatus::Cancelled => ToolResultState::Interrupted,
        // 未终态（PENDING/RUNNING）按 RUNNING 语义回传。
        TaskStatus::Pending | TaskStatus::Running => ToolResultState::Running,
        TaskStatus::Completed => ToolResultState::Success,
    }
}

/// `task_output` 工具：取任务结果（阻塞或非阻塞）。
pub struct TaskOutputTool {
    repository: Arc<dyn TaskRepository>,
    /// 阻塞轮询间隔（毫秒；测试注入小值）。
    poll_interval_ms: u64,
}

impl TaskOutputTool {
    /// 工具名。
    pub const NAME: &'static str = "task_output";
    /// 默认阻塞超时（毫秒）。
    pub const DEFAULT_TIMEOUT_MS: i64 = 30_000;
    /// 阻塞超时硬上限（毫秒）。
    pub const MAX_TIMEOUT_MS: i64 = 600_000;

    /// 绑定任务仓库（生产轮询间隔 100ms）。
    pub fn new(repository: Arc<dyn TaskRepository>) -> Self {
        Self {
            repository,
            poll_interval_ms: 100,
        }
    }

    /// 自定义轮询间隔（测试用）。
    pub fn with_poll_interval(repository: Arc<dyn TaskRepository>, poll_interval_ms: u64) -> Self {
        Self {
            repository,
            poll_interval_ms,
        }
    }
}

#[async_trait::async_trait]
impl Tool for TaskOutputTool {

    /// 只读工具：权限模式检查（EXPLORE/ACCEPT_EDITS）与 studio 免确认白名单依据。
    fn is_read_only(&self) -> bool {
        true
    }
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Retrieve the output of a background task by task_id. Prefer block=false to check status \
without waiting. Use block=true only for one specific task you are ready to block on. For several \
async subagent tasks, prefer wait_async_results(task_ids=...) or wait_async_results(wait_all=true) \
when you need a barrier. A returned task ID is immediately queryable. not_found is a \
tracking/scope error, never evidence that work is running."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "The task_id returned by agent_spawn or agent_send when timeout_seconds was 0"
                },
                "block": {
                    "type": "boolean",
                    "description": "Whether to wait for completion (default: true). Prefer false for status checks to avoid blocking."
                },
                "timeout": {
                    "type": "integer",
                    "description": "Max wait time in milliseconds (default: 30000, max: 600000)"
                }
            },
            "required": ["task_id"]
        })
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let Some(task_id) = optional_string(&input, "task_id") else {
            return Ok(ToolOutput::error("status: invalid_request\ntask_id is required"));
        };
        let session_id = ctx.session_id.as_str();
        let rc = RuntimeContext::new();

        let Some(mut task) = self.repository.get_task(&rc, session_id, &task_id)
        else {
            return Ok(ToolOutput::error(format!(
                "status: not_found\ntask_id: {task_id}\n\
No task with this ID exists in the current session. This is not running; use task_list to \
reconcile the ID and report a tracking error if missing."
            )));
        };
        task.update_last_checked_at();

        let should_block = optional_bool(&input, "block").unwrap_or(true);
        let timeout_ms = optional_i64(&input, "timeout")
            .map_or(Self::DEFAULT_TIMEOUT_MS, |v| v.clamp(0, Self::MAX_TIMEOUT_MS));

        if should_block && !task.status().is_terminal() {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms as u64);
            loop {
                // 经仓库重取：触发句柄结算（settle），状态才会推进。
                let refreshed = self.repository.get_task(&rc, session_id, &task_id);
                if refreshed.as_ref().is_some_and(|t| t.status().is_terminal()) {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok(ToolOutput::ok(format!(
                        "task_id: {task_id}\nstatus: running\nnote: Task is running (possibly on \
another node). Use task_output(block=false) to poll for completion."
                    )));
                }
                tokio::time::sleep(Duration::from_millis(self.poll_interval_ms)).await;
            }
            // settle 后重取终态任务，渲染最新结果。
            if let Some(refreshed) = self.repository.get_task(&rc, session_id, &task_id) {
                task = refreshed;
            }
        }
        let status = task.status();
        if status.is_terminal() {
            // 取到终态结果即标记已投递（幂等；失败只风险重复推送）。
            self.repository
                .mark_delivered(&RuntimeContext::new(), session_id, &task_id);
        }
        Ok(ToolOutput {
            content: format_task_detail(&task),
            state: task_result_state(status),
            execution_details: None,
            images: Vec::new(),
        })
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

/// `task_cancel` 工具：取消运行中的后台任务。
pub struct TaskCancelTool {
    repository: Arc<dyn TaskRepository>,
}

impl TaskCancelTool {
    /// 工具名。
    pub const NAME: &'static str = "task_cancel";

    /// 绑定任务仓库。
    pub fn new(repository: Arc<dyn TaskRepository>) -> Self {
        Self { repository }
    }
}

#[async_trait::async_trait]
impl Tool for TaskCancelTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    /// 取消后台任务可重跑、非破坏性：免确认白名单依据（对齐 Java
    /// ALWAYS_ALLOWED 的 task_output/task_list 同族开发辅助语义）。
    fn is_read_only(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Cancel a running background task. Use to stop a task that is no longer needed. \
Has no effect on already-completed tasks."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "The task_id to cancel"
                }
            },
            "required": ["task_id"]
        })
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let Some(task_id) = optional_string(&input, "task_id") else {
            return Ok(ToolOutput::error("status: invalid_request\ntask_id is required"));
        };
        let session_id = ctx.session_id.as_str();
        let Some(task) = self.repository.get_task(&RuntimeContext::new(), session_id, &task_id)
        else {
            return Ok(ToolOutput::error(format!(
                "status: not_found\ntask_id: {task_id}"
            )));
        };
        let status = task.status();
        if status.is_terminal() {
            return Ok(ToolOutput::ok(format!(
                "task_id: {task_id}\nstatus: {}\nnote: Task already in terminal state, cannot cancel.",
                status_wire_lower(status)
            )));
        }
        self.repository
            .cancel_task(&RuntimeContext::new(), session_id, &task_id);
        Ok(ToolOutput::ok(format!(
            "task_id: {task_id}\nstatus: cancelled\nCancellation requested successfully."
        )))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

/// `task_list` 工具：列出当前会话的后台任务。
pub struct TaskListTool {
    repository: Arc<dyn TaskRepository>,
}

impl TaskListTool {
    /// 工具名。
    pub const NAME: &'static str = "task_list";

    /// 绑定任务仓库。
    pub fn new(repository: Arc<dyn TaskRepository>) -> Self {
        Self { repository }
    }
}

#[async_trait::async_trait]
impl Tool for TaskListTool {

    /// 只读工具：权限模式检查（EXPLORE/ACCEPT_EDITS）与 studio 免确认白名单依据。
    fn is_read_only(&self) -> bool {
        true
    }
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "List all background tasks for the current session with their current statuses. Reads \
from durable workspace storage — always accurate even after conversation compaction or node \
migration. Optionally filter by status (running, completed, failed, cancelled). Use this to \
recover task IDs and state after compaction."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "status_filter": {
                    "type": "string",
                    "description": "Filter by status: running, completed, failed, cancelled, or omit for all tasks"
                }
            },
            "required": []
        })
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let filter = task_status_from_filter(optional_string(&input, "status_filter").as_deref());
        let session_id = ctx.session_id.as_str();
        let tasks = self
            .repository
            .list_tasks(&RuntimeContext::new(), session_id, filter);
        if tasks.is_empty() {
            let filter_desc = filter
                .map(|f| format!(" with status '{}'", status_wire_lower(f)))
                .unwrap_or_default();
            return Ok(ToolOutput::ok(format!(
                "No background tasks tracked{filter_desc}."
            )));
        }
        let mut sb = String::new();
        sb.push_str(&format!("{} tracked task(s):\n", tasks.len()));
        for task in &tasks {
            let record = task.record.lock().unwrap_or_else(|e| e.into_inner());
            sb.push_str(&format!("- task_id: {}", record.task_id));
            sb.push_str(&format!("  agent: {}", record.sub_agent_id));
            sb.push_str(&format!("  status: {}", status_wire_lower(record.status)));
            sb.push_str(&format!("  created: {}", iso_from_millis(record.created_at)));
            sb.push('\n');
        }
        Ok(ToolOutput::ok(sb.trim().to_string()))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

fn status_wire_lower(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Running => "running",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Cancelled => "cancelled",
    }
}

/// 任务详情渲染（对齐 Java `formatTaskDetail`）。
///
/// 注意：先在锁外取 `status_text()`（其内部会锁 record），再锁 record 取字段——
/// 持锁期间调用会再拿同一把锁的方法 = 自死锁。
fn format_task_detail(task: &Arc<crate::task::BackgroundTask>) -> String {
    let status_text = task.status_text();
    let record = task.record.lock().unwrap_or_else(|e| e.into_inner());
    let mut sb = String::new();
    sb.push_str(&format!("task_id: {}\n", record.task_id));
    sb.push_str(&format!("agent_id: {}\n", record.sub_agent_id));
    sb.push_str(&format!("status: {status_text}\n"));
    sb.push_str(&format!("created_at: {}\n", iso_from_millis(record.created_at)));
    if record.status.is_terminal() {
        if let Some(result) = &record.result {
            sb.push_str(&format!("\nResult:\n{result}"));
        } else if let Some(error) = &record.error_message {
            sb.push_str(&format!("\nError:\n{error}"));
        } else {
            sb.push_str("\nTask completed with no result.");
        }
    } else {
        sb.push_str("\nTask still running...");
    }
    sb
}

// ===========================================================================
// 等待异步结果（对应 Java WaitAsyncResultsTool）
// ===========================================================================

/// 收件箱探测（对应 Java 注入的 `SessionInbox` 探针；Rust 侧窄接口）。
pub trait InboxProbe: Send + Sync {
    /// 指定会话的收件箱是否有未读消息。
    fn inbox_has_messages(&self, session_id: &str) -> bool;
}

/// `wait_async_results` 工具：等待后台任务完成或收件箱消息到达。
///
/// 语义（对齐 Java）：`task_ids` 给定 = 屏障模式（等全部终态）；未给定 =
/// inbox-any 模式（任一待投递任务或收件箱消息即返回）。轮询到超时预算耗尽，
/// sleep 截断到剩余预算。
pub struct WaitAsyncResultsTool {
    repository: Arc<dyn TaskRepository>,
    inbox: Option<Arc<dyn InboxProbe>>,
    /// 轮询间隔（毫秒；测试注入小值）。
    poll_interval_ms: u64,
}

impl WaitAsyncResultsTool {
    /// 工具名。
    pub const NAME: &'static str = "wait_async_results";
    /// 默认等待预算（秒）。
    pub const DEFAULT_TIMEOUT_SECS: i64 = 60;
    /// 等待预算硬上限（秒）。
    pub const MAX_TIMEOUT_SECS: i64 = 120;

    /// 绑定任务仓库与可选收件箱探针（生产轮询间隔 200ms）。
    pub fn new(repository: Arc<dyn TaskRepository>, inbox: Option<Arc<dyn InboxProbe>>) -> Self {
        Self {
            repository,
            inbox,
            poll_interval_ms: 200,
        }
    }

    /// 自定义轮询间隔（测试用）。
    pub fn with_poll_interval(
        repository: Arc<dyn TaskRepository>,
        inbox: Option<Arc<dyn InboxProbe>>,
        poll_interval_ms: u64,
    ) -> Self {
        Self {
            repository,
            inbox,
            poll_interval_ms,
        }
    }
}

#[async_trait::async_trait]
impl Tool for WaitAsyncResultsTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    /// 纯等待聚合，无任何副作用：免确认白名单依据。
    fn is_read_only(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Wait for background async tool, subagent, or teammate results. Prefer barrier mode: \
task_ids waits until those specific tasks are all terminal and returns their results in this \
tool output; wait_all=true waits for the snapshot of currently running tasks. Without task_ids \
and without wait_all, this is legacy inbox-any mode: returns when ANY inbox message arrives — \
not wait-all. For must-collect-all groups use task_ids or wait_all=true. Max timeout is 120 \
seconds. If you have already waited without results, use task_list or task_output(block=false) \
to check status instead of waiting again."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_ids": {
                    "type": "string",
                    "description": "Optional comma-separated task IDs to wait for. When set, the tool returns only after all listed tasks are terminal (or timeout), and embeds each task's result in the response."
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": "Maximum seconds to wait. Default 60, max 120. Values above 120 are clamped."
                },
                "wait_all": {
                    "type": "boolean",
                    "description": "Optional barrier mode. When true and task_ids is empty, wait for the snapshot of currently non-terminal tasks in this session and embed their results."
                }
            },
            "required": []
        })
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let session_id = ctx.session_id.as_str();
        let rc = RuntimeContext::new();

        // 屏障模式：显式 task_ids。
        let task_ids: Vec<String> = match optional_string(&input, "task_ids") {
            Some(raw) => raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            None => Vec::new(),
        };
        let wait_all = optional_bool(&input, "wait_all").unwrap_or(false);
        let timeout_secs = optional_i64(&input, "timeout_seconds")
            .map_or(Self::DEFAULT_TIMEOUT_SECS, |v| v.clamp(1, Self::MAX_TIMEOUT_SECS));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs as u64);

        // 解析等待集合。
        let targets: Vec<Arc<crate::task::BackgroundTask>> = if !task_ids.is_empty() {
            let mut found = Vec::new();
            let mut missing = Vec::new();
            for id in &task_ids {
                match self.repository.get_task(&rc, session_id, id) {
                    Some(task) => found.push(task),
                    None => missing.push(id.clone()),
                }
            }
            if !missing.is_empty() {
                return Ok(ToolOutput::error(format!(
                    "status: not_found\nmissing task_ids: {}\n\
No task with these IDs exists in the current session. Use task_list to reconcile.",
                    missing.join(", ")
                )));
            }
            found
        } else if wait_all {
            self.repository
                .list_tasks(&rc, session_id, None)
                .into_iter()
                .filter(|task| !task.status().is_terminal())
                .collect()
        } else {
            Vec::new()
        };

        loop {
            if !targets.is_empty() {
                // 经仓库重取：触发句柄结算（settle），状态才会推进。
                let refreshed: Vec<Arc<crate::task::BackgroundTask>> = targets
                    .iter()
                    .filter_map(|task| {
                        let id = task
                            .record
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .task_id
                            .clone();
                        self.repository.get_task(&rc, session_id, &id)
                    })
                    .collect();
                if refreshed.iter().all(|task| task.status().is_terminal()) {
                    for task in &refreshed {
                        task.update_last_checked_at();
                        // 先取值释放锁再调仓库（参数位置临时 MutexGuard 活到语句
                        // 结束，mark_delivered 内部会再锁同一 record = 自死锁）。
                        let task_id = task
                            .record
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .task_id
                            .clone();
                        self.repository.mark_delivered(&rc, session_id, &task_id);
                    }
                    let mut sb = String::new();
                    for task in &refreshed {
                        sb.push_str(&format_task_detail(task));
                        sb.push_str("\n---\n");
                    }
                    return Ok(ToolOutput::ok(sb.trim_end().to_string()));
                }
            } else {
                // inbox-any：任一待投递任务或收件箱消息。
                let pending = self.repository.find_pending_deliveries(&rc, session_id);
                if !pending.is_empty() {
                    let ids: Vec<String> = pending.iter().map(|d| d.task_id.clone()).collect();
                    return Ok(ToolOutput::ok(format!(
                        "results_ready: true\ntask_ids: {}\n\
Background task results are ready. Use task_output(task_id=...) to collect each result.",
                        ids.join(", ")
                    )));
                }
                if let Some(inbox) = &self.inbox {
                    if inbox.inbox_has_messages(session_id) {
                        return Ok(ToolOutput::ok(
                            "inbox_message: true\nA new inbox message arrived. Read it with the \
inbox tool before continuing.",
                        ));
                    }
                }
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                if !targets.is_empty() {
                    let pending: Vec<String> = targets
                        .iter()
                        .filter(|task| !task.status().is_terminal())
                        .map(|task| {
                            task.record
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .task_id
                                .clone()
                        })
                        .collect();
                    return Ok(ToolOutput::ok(format!(
                        "timed_out: true\nstill_running: {}\n\
Wait budget exhausted before all tasks reached a terminal state. Use task_output(block=false) \
to poll, or wait again with a fresh budget.",
                        pending.join(", ")
                    )));
                }
                return Ok(ToolOutput::ok(
                    "timed_out: true\nNo inbox message or completed task arrived within the wait \
budget. Use task_list to check tracked tasks, or continue with other work.",
                ));
            }
            // sleep 截断到剩余预算。
            let remaining = deadline - now;
            let sleep_for = remaining.min(Duration::from_millis(self.poll_interval_ms));
            tokio::time::sleep(sleep_for).await;
        }
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}
