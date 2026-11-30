use super::*;
use crate::plan::PlanModeManager;
use crate::subagent::DefaultAgentManager;
use crate::task::{InMemoryTaskRepository, TaskRunSpec};
use agentscope_core::session::{InMemorySessionLogStore, SessionLogStore};
use agentscope_core::state::AgentState;

fn tool_ctx(session_id: &str) -> ToolContext {
    let mut ctx = ToolContext::new("call-1", "test");
    ctx.session_id = session_id.into();
    ctx.user_id = Some("user-a".into());
    ctx
}

fn state_ctx(session_id: &str, state: &Arc<Mutex<AgentState>>) -> ToolContext {
    let mut ctx = tool_ctx(session_id);
    ctx.state = Some(state.clone());
    ctx
}

fn local_spec(result: Result<String, String>) -> TaskRunSpec {
    TaskRunSpec::Local {
        execution: Arc::new(move || {
            let result = result.clone();
            Box::pin(async move { result })
        }),
    }
}

// ---------- ShellExecuteTool ----------

#[tokio::test]
async fn local_backend_reports_exit_code_and_output() {
    let backend = LocalShellBackend::new();
    let response = backend.execute("echo hello", 10).await;
    assert!(response.is_success());
    assert!(response.output.contains("hello"));
    assert!(!response.truncated);
}

#[tokio::test]
async fn local_backend_reports_failure_exit_code() {
    let backend = LocalShellBackend::new();
    let command = if cfg!(windows) { "exit /b 3" } else { "exit 3" };
    let response = backend.execute(command, 10).await;
    assert_eq!(response.exit_code, Some(3));
    assert!(!response.is_success());
}

#[tokio::test]
async fn anchored_backend_executes_in_root() {
    // 锚定后端：命令在 root 下执行——root 内放置标记文件，列目录应可见。
    let root = std::env::temp_dir().join(format!("agentscope-anchor-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("marker.txt"), b"ok").unwrap();
    let backend = LocalShellBackend::new_anchored(&root);
    let command = if cfg!(windows) { "dir /b" } else { "ls" };
    let response = backend.execute(command, 10).await;
    assert!(response.is_success(), "output: {}", response.output);
    assert!(response.output.contains("marker.txt"), "output: {}", response.output);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn timeout_returns_partial_output_with_notice() {
    // 超时被杀：已产出的部分输出仍返回，并附超时提示（exit_code 为 None）。
    let backend = LocalShellBackend::new();
    let command = if cfg!(windows) {
        // timeout.exe 在无控制台 stdin 下会立即报错退出，用 ping 充当 sleep。
        "echo partial-line & ping -n 6 127.0.0.1 >nul"
    } else {
        "echo partial-line; sleep 5"
    };
    let response = backend.execute(command, 1).await;
    assert_eq!(response.exit_code, None);
    assert!(response.output.contains("partial-line"), "output: {}", response.output);
    assert!(response.output.contains("超时"), "output: {}", response.output);
}

#[test]
fn decode_output_prefers_utf8_and_falls_back_to_gbk_on_windows() {
    // UTF-8 字节：严格解码成功，原样返回。
    assert_eq!(shell::decode_process_output("中文ok".as_bytes()), "中文ok");
    // GBK 字节（"中文" 的 GBK 编码 D6 D0 CE C4）：Windows 上解码回 "中文"。
    let gbk_bytes = [0xD6u8, 0xD0, 0xCE, 0xC4];
    let decoded = shell::decode_process_output(&gbk_bytes);
    if cfg!(windows) {
        assert_eq!(decoded, "中文");
    } else {
        // 非 Windows 无 GBK 兜底：lossy 解码产生替换符，不 panic 即可。
        assert!(decoded.contains('\u{FFFD}') || decoded.is_empty());
    }
}

#[test]
fn command_with_working_directory_quotes() {
    let windows = ShellExecuteTool::command_with_working_directory("C:\\my dir", "git status", true);
    assert_eq!(windows, "cd /d \"C:\\my dir\" && git status");
    let unix = ShellExecuteTool::command_with_working_directory("/tmp/x", "ls", false);
    assert_eq!(unix, "cd '/tmp/x' && ls");
}

#[tokio::test]
async fn execute_rejects_absolute_working_directory() {
    let tool = ShellExecuteTool::new(Arc::new(LocalShellBackend::new()));
    let output = tool
        .call(json!({"command": "echo hi", "working_directory": "C:\\abs"}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("relative path"));
}

/// 交互命令不挂起：读 stdin 的命令在 stdin null 下立即 EOF 返回，
/// 而不是挂到超时（30s）才被掐。
#[tokio::test]
async fn execute_interactive_command_returns_fast() {
    let backend = LocalShellBackend::new();
    let start = std::time::Instant::now();
    // Windows: `more` 读 stdin；unix: `cat` 读 stdin。EOF → 立即退出。
    let cmd = if cfg!(windows) { "more" } else { "cat" };
    let resp = backend.execute(cmd, 30).await;
    assert!(
        start.elapsed() < std::time::Duration::from_secs(10),
        "interactive command should return fast on stdin EOF, took {:?}",
        start.elapsed()
    );
    assert_ne!(resp.exit_code, None);
}

/// 防交互 env 注入：子进程能看到 GIT_TERMINAL_PROMPT=0。
#[tokio::test]
async fn execute_injects_non_interactive_env() {
    let backend = LocalShellBackend::new();
    let cmd = if cfg!(windows) {
        "echo %GIT_TERMINAL_PROMPT%"
    } else {
        "echo $GIT_TERMINAL_PROMPT"
    };
    let resp = backend.execute(cmd, 30).await;
    assert_eq!(resp.exit_code, Some(0));
    assert!(resp.output.contains('0'), "output: {:?}", resp.output);
}

#[tokio::test]
async fn execute_requires_command() {
    let tool = ShellExecuteTool::new(Arc::new(LocalShellBackend::new()));
    let output = tool.call(json!({})).await.unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("command is required"));
}

#[tokio::test]
async fn execute_carries_execution_details() {
    let tool = ShellExecuteTool::new(Arc::new(LocalShellBackend::new()));
    let output = tool.call(json!({"command": "echo ok"})).await.unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    let details = output.execution_details.expect("details");
    assert_eq!(details.kind, "shell");
    assert_eq!(details.outcome, ToolExecutionOutcome::Succeeded);
    assert_eq!(details.exit_code, Some(0));
}

// ---------- Web 工具 ----------

#[tokio::test]
async fn web_fetch_requires_url() {
    let tool = WebFetchTool::new();
    let output = tool.call(json!({})).await.unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("url is required"));
}

#[tokio::test]
async fn web_fetch_rejects_non_http_url() {
    let tool = WebFetchTool::new();
    let output = tool.call(json!({"url": "ftp://example.com"})).await.unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("http/https"));
}

#[tokio::test]
async fn web_search_requires_query() {
    let tool = WebSearchTool::new();
    let output = tool.call(json!({})).await.unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("query is required"));
}

// ---------- Task 工具 ----------

#[tokio::test]
async fn task_output_not_found_is_tracking_error() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let tool = TaskOutputTool::with_poll_interval(repo, 10);
    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(json!({"task_id": "missing"}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("status: not_found"));
}

#[tokio::test]
async fn task_output_blocks_until_terminal() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let rc = RuntimeContext::new();
    repo.put_task(&rc, "t1", "worker", "s1", local_spec(Ok("done!".into())))
        .unwrap();
    let tool = TaskOutputTool::with_poll_interval(repo.clone(), 10);
    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(json!({"task_id": "t1", "block": true, "timeout": 5000}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    assert!(output.content.contains("status:"));
    assert!(output.content.contains("done!"));
}

#[tokio::test]
async fn task_output_non_block_reports_running() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let rc = RuntimeContext::new();
    // 长任务：sleep 500ms 后完成。
    let spec = TaskRunSpec::Local {
        execution: Arc::new(|| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok("late".into())
            })
        }),
    };
    repo.put_task(&rc, "t2", "worker", "s1", spec).unwrap();
    let tool = TaskOutputTool::with_poll_interval(repo, 10);
    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(json!({"task_id": "t2", "block": false}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Running);
    assert!(output.content.contains("running"));
}

#[tokio::test]
async fn task_list_filters_by_status() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let rc = RuntimeContext::new();
    repo.put_task(&rc, "t1", "worker", "s1", local_spec(Ok("ok".into())))
        .unwrap();
    repo.put_task(&rc, "t2", "worker", "s1", local_spec(Err("boom".into())))
        .unwrap();
    // 等待两个任务完成。
    tokio::time::sleep(Duration::from_millis(150)).await;

    let tool = TaskListTool::new(repo.clone());
    let ctx = tool_ctx("s1");
    let all = tool.call_with_context(json!({}), &ctx).await.unwrap();
    assert!(all.content.contains("2 tracked task(s)"));

    let failed = tool
        .call_with_context(json!({"status_filter": "failed"}), &ctx)
        .await
        .unwrap();
    assert!(failed.content.contains("t2"));
    assert!(!failed.content.contains("t1"));

    let none = tool
        .call_with_context(json!({"status_filter": "cancelled"}), &ctx)
        .await
        .unwrap();
    assert!(none.content.contains("No background tasks"));
}

#[tokio::test]
async fn task_cancel_requests_cancellation() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let rc = RuntimeContext::new();
    let spec = TaskRunSpec::Local {
        execution: Arc::new(|| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("never".into())
            })
        }),
    };
    repo.put_task(&rc, "t1", "worker", "s1", spec).unwrap();
    let tool = TaskCancelTool::new(repo.clone());
    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(json!({"task_id": "t1"}), &ctx)
        .await
        .unwrap();
    assert!(output.content.contains("Cancellation requested"));

    // 已终态任务不可取消。
    repo.put_task(&rc, "t2", "worker", "s1", local_spec(Ok("ok".into())))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let output = tool
        .call_with_context(json!({"task_id": "t2"}), &ctx)
        .await
        .unwrap();
    assert!(output.content.contains("already in terminal state"));
}

// ---------- WaitAsyncResultsTool ----------

#[tokio::test]
async fn wait_barrier_collects_all_terminal_tasks() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let rc = RuntimeContext::new();
    repo.put_task(&rc, "a", "worker", "s1", local_spec(Ok("A".into())))
        .unwrap();
    repo.put_task(&rc, "b", "worker", "s1", local_spec(Ok("B".into())))
        .unwrap();
    let tool = WaitAsyncResultsTool::with_poll_interval(repo, None, 10);
    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(json!({"task_ids": "a, b", "timeout_seconds": 5}), &ctx)
        .await
        .unwrap();
    assert!(output.content.contains("A"));
    assert!(output.content.contains("B"));
}

#[tokio::test]
async fn wait_barrier_missing_task_is_not_found() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let tool = WaitAsyncResultsTool::with_poll_interval(repo, None, 10);
    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(json!({"task_ids": "ghost", "timeout_seconds": 1}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("missing task_ids"));
}

#[tokio::test]
async fn wait_barrier_times_out_with_still_running() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let rc = RuntimeContext::new();
    let spec = TaskRunSpec::Local {
        execution: Arc::new(|| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("never".into())
            })
        }),
    };
    repo.put_task(&rc, "slow", "worker", "s1", spec).unwrap();
    let tool = WaitAsyncResultsTool::with_poll_interval(repo, None, 10);
    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(json!({"task_ids": "slow", "timeout_seconds": 1}), &ctx)
        .await
        .unwrap();
    assert!(output.content.contains("timed_out: true"));
    assert!(output.content.contains("still_running: slow"));
}

#[tokio::test]
async fn wait_inbox_any_reports_pending_delivery() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let rc = RuntimeContext::new();
    repo.put_task(&rc, "done", "worker", "s1", local_spec(Ok("ok".into())))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let tool = WaitAsyncResultsTool::with_poll_interval(repo, None, 10);
    let ctx = tool_ctx("s1");
    let output = tool.call_with_context(json!({"timeout_seconds": 1}), &ctx).await.unwrap();
    assert!(output.content.contains("results_ready: true"));
    assert!(output.content.contains("done"));
}

#[tokio::test]
async fn wait_inbox_any_times_out_when_idle() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let tool = WaitAsyncResultsTool::with_poll_interval(repo, None, 10);
    let ctx = tool_ctx("s1");
    let output = tool.call_with_context(json!({"timeout_seconds": 1}), &ctx).await.unwrap();
    assert!(output.content.contains("timed_out: true"));
}

/// 收件箱探针：有消息即返回。
struct StaticInbox(bool);

impl InboxProbe for StaticInbox {
    fn inbox_has_messages(&self, _session_id: &str) -> bool {
        self.0
    }
}

#[tokio::test]
async fn wait_inbox_any_reports_inbox_message() {
    let repo = Arc::new(InMemoryTaskRepository::new());
    let tool = WaitAsyncResultsTool::with_poll_interval(
        repo,
        Some(Arc::new(StaticInbox(true))),
        10,
    );
    let ctx = tool_ctx("s1");
    let output = tool.call_with_context(json!({"timeout_seconds": 1}), &ctx).await.unwrap();
    assert!(output.content.contains("inbox_message: true"));
}

// ---------- PlanModeTools ----------

fn temp_workspace(tag: &str) -> Arc<WorkspaceManager> {
    let dir = std::env::temp_dir().join(format!(
        "agentscope-tools-{tag}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    Arc::new(WorkspaceManager::new(dir))
}

#[tokio::test]
async fn plan_enter_write_exit_flow() {
    let manager = Arc::new(PlanModeManager::new());
    let workspace = temp_workspace("plan");
    let state = Arc::new(Mutex::new(AgentState::default()));
    let ctx = state_ctx("s1", &state);

    let enter = PlanEnterTool::new(manager.clone());
    let output = enter.call_with_context(json!({}), &ctx).await.unwrap();
    assert!(output.content.contains("Entered plan mode"));

    // 重复进入给提示。
    let output = enter.call_with_context(json!({}), &ctx).await.unwrap();
    assert!(output.content.contains("Already in plan mode"));

    let write = PlanWriteTool::new(manager.clone(), workspace.clone());
    let output = write
        .call_with_context(json!({"content": "# Plan\n1. do it"}), &ctx)
        .await
        .unwrap();
    assert!(output.content.contains("Plan written to"));

    let exit = PlanExitTool::new(manager.clone());
    // 退出需要用户批准。
    let decision = exit
        .check_permissions(&json!({}), &Default::default())
        .await;
    assert!(matches!(decision, Some(PermissionDecision::RequireApproval)));

    let output = exit.call_with_context(json!({}), &ctx).await.unwrap();
    assert!(output.content.contains("Exited plan mode"));

    // 退出后 plan_write 仍可写：plan 文件兼作活文档（spec 模式），
    // 执行期需求变更时用它保持 spec 与实际一致。
    let output = write
        .call_with_context(json!({"content": "x"}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    assert!(output.content.contains("Spec updated"));
}

#[tokio::test]
async fn plan_write_requires_active_plan() {
    let manager = Arc::new(PlanModeManager::new());
    let workspace = temp_workspace("plan2");
    let state = Arc::new(Mutex::new(AgentState::default()));
    let ctx = state_ctx("s1", &state);
    let write = PlanWriteTool::new(manager, workspace);
    // 非 plan 态不报错：写入成功并提示 spec 语义（活文档）。
    let output = write
        .call_with_context(json!({"content": "x"}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    assert!(output.content.contains("Spec updated"));
}

/// update_plan：合法清单回显统计；非法 status/priority、空 content、
/// 缺 entries / 空数组报错；只读（plan 模式白名单放行 + 权限免确认）。
#[tokio::test]
async fn update_plan_validates_entries_and_is_read_only() {
    let tool = UpdatePlanTool;
    assert!(tool.is_read_only());

    let ctx = tool_ctx("s1");
    let output = tool
        .call_with_context(
            json!({"entries": [
                {"content": "read code", "status": "completed"},
                {"content": "fix bug", "status": "in_progress", "priority": "high"},
                {"content": "run tests", "status": "pending"}
            ]}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    assert!(output.content.contains("3 entries"));
    assert!(output.content.contains("1 in progress"));

    // 非法 status
    let output = tool
        .call_with_context(json!({"entries": [{"content": "x", "status": "done"}]}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("status"));

    // 非法 priority
    let output = tool
        .call_with_context(
            json!({"entries": [{"content": "x", "status": "pending", "priority": "urgent"}]}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("priority"));

    // 空 content / 缺 content / 缺 entries / 空数组
    for bad in [
        json!({"entries": [{"content": "  ", "status": "pending"}]}),
        json!({"entries": [{"status": "pending"}]}),
        json!({}),
        json!({"entries": []}),
    ] {
        let output = tool.call_with_context(bad, &ctx).await.unwrap();
        assert_eq!(output.state, ToolResultState::Error);
    }
}

#[tokio::test]
async fn plan_tools_require_state() {
    let manager = Arc::new(PlanModeManager::new());
    let ctx = tool_ctx("s1");
    let enter = PlanEnterTool::new(manager.clone());
    let output = enter.call_with_context(json!({}), &ctx).await.unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("requires an active agent state"));
}

// ---------- SessionSearchTool ----------

async fn seeded_log(
    store: &InMemorySessionLogStore,
    session_id: &str,
) -> Arc<dyn agentscope_core::session::SessionLog> {
    use agentscope_core::message::{ContentBlock, Role};
    use agentscope_core::session::SessionEvent;

    let key = SessionKey::new(Some("user-a"), "agent-x", session_id).unwrap();
    let log = store.open(&key, None).unwrap();
    let writer = log.acquire("tester", Duration::from_secs(60)).unwrap();
    let msg = agentscope_core::message::Msg {
        id: "m1".into(),
        name: "user".into(),
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "the quick brown fox".into(),
        }],
        metadata: None,
        timestamp: None,
        usage: None,
        generate_reason: None,
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let event = SessionEvent::new(
        uuid::Uuid::new_v4().to_string(),
        1,
        now_ms,
        "message/user",
        Some("run-1".into()),
        Some("turn-1".into()),
        true,
        serde_json::to_string(&json!({ "message": msg })).unwrap(),
    )
    .unwrap();
    log.commit(&writer, "b1", 0, vec![event]).unwrap();
    log.release(&writer).unwrap();
    log
}

#[tokio::test]
async fn session_search_matches_keyword() {
    let store = Arc::new(InMemorySessionLogStore::new());
    seeded_log(&store, "s1").await;
    let tool = SessionSearchTool::new(store, "agent-x");
    let ctx = tool_ctx("s1");

    let hit = tool
        .call_with_context(json!({"query": "QUICK brown"}), &ctx)
        .await
        .unwrap();
    assert_eq!(hit.state, ToolResultState::Success);
    assert!(hit.content.contains("quick brown fox"));

    let miss = tool
        .call_with_context(json!({"query": "zebra"}), &ctx)
        .await
        .unwrap();
    assert!(miss.content.contains("No matches"));
}

#[tokio::test]
async fn session_history_returns_recent_messages() {
    let store = Arc::new(InMemorySessionLogStore::new());
    seeded_log(&store, "s1").await;
    let tool = SessionHistoryTool::new(store, "agent-x");
    let ctx = tool_ctx("s1");
    let output = tool.call_with_context(json!({"last_n": 5}), &ctx).await.unwrap();
    assert!(output.content.contains("quick brown fox"));
    assert!(output.content.contains("totalMessages"));
}

// ---------- ArtifactDeliveryTool ----------

#[tokio::test]
async fn artifact_delivery_success_and_conflict() {
    let target = Arc::new(InMemoryArtifactDeliveryTarget::new());
    let tool = ArtifactDeliveryTool::new(target.clone());

    let output = tool
        .call(json!({"content": "hello", "file_name": "greeting.txt", "description": "demo"}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    assert!(output.content.contains("delivered greeting.txt"));

    // 同名冲突。
    let output = tool
        .call(json!({"content": "other", "file_name": "greeting.txt"}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("already exists"));

    // force 覆盖。
    let output = tool
        .call(json!({"content": "other", "file_name": "greeting.txt", "force": true}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    let files = target.files();
    assert_eq!(files.get("greeting.txt").unwrap(), b"other");
}

#[tokio::test]
async fn artifact_delivery_rejects_path_separators() {
    let target = Arc::new(InMemoryArtifactDeliveryTarget::new());
    let tool = ArtifactDeliveryTool::new(target);
    let output = tool
        .call(json!({"content": "x", "file_name": "a/b.txt"}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("plain file name"));
}

// ---------- AgentGenerateTool ----------

#[test]
fn agent_name_validation() {
    assert!(AgentGenerateTool::is_valid_agent_name("code-reviewer"));
    assert!(AgentGenerateTool::is_valid_agent_name("a1"));
    assert!(!AgentGenerateTool::is_valid_agent_name(""));
    assert!(!AgentGenerateTool::is_valid_agent_name("-lead"));
    assert!(!AgentGenerateTool::is_valid_agent_name("lead-"));
    assert!(!AgentGenerateTool::is_valid_agent_name("a--b"));
    assert!(!AgentGenerateTool::is_valid_agent_name("Big"));
    assert!(!AgentGenerateTool::is_valid_agent_name(&"x".repeat(65)));
}

struct FixedGenerator(GeneratedSpec);

#[async_trait::async_trait]
impl SubagentSpecGenerator for FixedGenerator {
    async fn generate_and_validate(
        &self,
        _description: &str,
        _name: Option<&str>,
        _existing: &[String],
        _workspace_path: Option<&str>,
    ) -> Result<GeneratedSpec, String> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn agent_generate_rejects_duplicate_name() {
    let manager = Arc::new(DefaultAgentManager::new());
    let generator = Arc::new(FixedGenerator(GeneratedSpec {
        name: "researcher".into(),
        markdown: "---\nname: researcher\n---\nbody".into(),
    }));
    let tool = AgentGenerateTool::new(generator, manager.clone());

    let output = tool
        .call(json!({"description": "does research", "name": "researcher"}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Success);
    assert!(output.content.contains("Generated subagent 'researcher'"));

    // 同名再生成被拒。
    let output = tool
        .call(json!({"description": "does research", "name": "researcher"}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("already exists"));
}

#[tokio::test]
async fn agent_generate_rejects_invalid_name() {
    let manager = Arc::new(DefaultAgentManager::new());
    let generator = Arc::new(FixedGenerator(GeneratedSpec {
        name: "x".into(),
        markdown: String::new(),
    }));
    let tool = AgentGenerateTool::new(generator, manager);
    let output = tool
        .call(json!({"description": "d", "name": "Bad Name"}))
        .await
        .unwrap();
    assert_eq!(output.state, ToolResultState::Error);
    assert!(output.content.contains("invalid agent name"));
}
