use super::*;
use crate::task::{TaskRecord, TaskRunSpec, TaskStatus};
use agentscope_core::error::Error;
use agentscope_core::message::ContentBlock;
use agentscope_core::model::ChatResponse;
use agentscope_core::tool::{Tool, ToolOutput};
use serde_json::{json, Value};
use std::sync::Mutex;

/// 计数工具：区分「真的执行了」与「被拒绝」。
struct CountingTool {
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        "count"
    }
    fn description(&self) -> &str {
        "counts invocations"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn call(&self, _input: Value) -> Result<ToolOutput, Error> {
        self.hits
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ToolOutput::ok("counted"))
    }
}

/// 第一轮发工具调用、第二轮收尾的 mock 模型（响应按 pop 逆序预置）。
fn tool_use_then_text() -> Arc<dyn Model> {
    Arc::new(MockModel {
        responses: Mutex::new(vec![
            ChatResponse::from_text("done"),
            ChatResponse {
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "count".into(),
                    input: json!({}),
                    state: None,
                    content: None,
                }],
                ..Default::default()
            },
        ]),
    })
}

fn counting_toolkit(hits: &Arc<std::sync::atomic::AtomicUsize>) -> Toolkit {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(CountingTool {
        hits: Arc::clone(hits),
    }));
    toolkit
}

#[tokio::test]
async fn general_purpose_subagent_denies_instead_of_hanging_without_approver() {
    use agentscope_core::Agent as _;
    // 子代理没有审批通道：父没配权限上下文（trivial + 默认 RequireApprovalAll）
    // 时，工具调用不会挂起等确认，而是以带说明的 Deny 回传模型并走完循环。
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let toolkit = counting_toolkit(&hits);
    let factory = build_general_purpose_factory(
        &tool_use_then_text(),
        Some(&toolkit),
        None,
        None,
        None,
    );
    let subagent = factory(&RuntimeContext::new()).unwrap();
    let reply = subagent.call(Msg::user("user", "count")).await.unwrap();
    assert_eq!(reply.text(), "done", "不应挂起等确认，应走完 ReAct 循环");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "默认权限下 RequireApproval 应降级为 Deny，工具不得执行"
    );
}

#[tokio::test]
async fn general_purpose_subagent_inherits_parent_permission_context() {
    use agentscope_core::Agent as _;
    // 父的初始权限上下文被继承：Bypass 模式下工具在子代理里直接放行。
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let toolkit = counting_toolkit(&hits);
    let context = PermissionContextState::default()
        .with_mode(agentscope_core::permission::PermissionMode::Bypass);
    let factory = build_general_purpose_factory(
        &tool_use_then_text(),
        Some(&toolkit),
        None,
        None,
        Some(&context),
    );
    let subagent = factory(&RuntimeContext::new()).unwrap();
    let reply = subagent.call(Msg::user("user", "count")).await.unwrap();
    assert_eq!(reply.text(), "done");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "父的权限上下文应被继承，Bypass 下工具放行"
    );
}

/// 预置响应序列的 Mock 模型（对齐 core 测试写法）。
struct MockModel {
    responses: Mutex<Vec<ChatResponse>>,
}

impl MockModel {
    fn single(text: &str) -> Arc<dyn Model> {
        Arc::new(Self {
            responses: Mutex::new(vec![ChatResponse {
                content: vec![ContentBlock::Text {
                    text: text.to_string(),
                }],
                usage: None,
                finish_reason: Some("stop".to_string()),
            }]),
        })
    }
}

#[async_trait::async_trait]
impl Model for MockModel {
    async fn call(&self, _request: agentscope_core::model::ChatRequest) -> Result<ChatResponse, Error> {
        self.responses
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| Error::Model("no more mock responses".into()))
    }
}

/// 固定名工具（白名单过滤测试用）。
struct EchoTool {
    name: &'static str,
}

#[async_trait::async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "echo input"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn call(&self, input: Value) -> Result<ToolOutput, Error> {
        Ok(ToolOutput::ok(input.to_string()))
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "harness-agent-{tag}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------- 纯函数 ----------

#[test]
fn sanitize_identifier_strips_path_confusers() {
    assert_eq!(
        sanitize_identifier("a/b\\c d").as_deref(),
        Some("a_b_c_d")
    );
    assert_eq!(sanitize_identifier("  "), None);
    assert_eq!(sanitize_identifier(""), None);
    assert_eq!(sanitize_identifier("sess-1").as_deref(), Some("sess-1"));
}

#[test]
fn derive_child_session_id_buckets_by_parent_identity() {
    let mut decl = SubagentDeclaration::new("worker", "does work");
    let rc = RuntimeContext::new()
        .with_session_id("main sess")
        .with_user_id("u/1");
    // ISOLATED + 父身份 → name@sid#uid（空白/斜杠安全化）
    assert_eq!(derive_child_session_id(&decl, &rc), "worker@main_sess#u_1");
    // SHARED → 单桶（声明名）
    decl = decl.with_workspace_mode(WorkspaceMode::Shared);
    assert_eq!(derive_child_session_id(&decl, &rc), "worker");
    // 无父身份 → 声明名
    decl = decl.with_workspace_mode(WorkspaceMode::Isolated);
    assert_eq!(
        derive_child_session_id(&decl, &RuntimeContext::new()),
        "worker"
    );
}

#[test]
fn build_subagent_sys_prompt_appends_section() {
    let with_base = build_subagent_sys_prompt("You are a worker.");
    assert!(with_base.starts_with("You are a worker.\n\n# Subagent Context"));
    let empty = build_subagent_sys_prompt("   ");
    assert!(empty.starts_with("# Subagent Context"));
    assert_eq!(empty, SUBAGENT_CONTEXT_SECTION);
}

#[test]
fn resolve_declared_workspace_decision_table() {
    let main = temp_dir("ws-main");
    // ISOLATED + 无路径 → 自动建 agents/<name>/workspace
    let decl = SubagentDeclaration::new("worker", "d");
    let isolated = resolve_declared_workspace(&decl, &main);
    assert_eq!(
        isolated,
        main.join("agents").join("worker").join("workspace")
    );
    assert!(isolated.is_dir());
    // ISOLATED + 有路径 → 声明路径
    let custom = main.join("custom-ws");
    let decl = decl.with_workspace_path(custom.to_string_lossy().to_string());
    assert_eq!(resolve_declared_workspace(&decl, &main), custom);
    // SHARED → 主 workspace（即使有路径）
    let decl = decl.with_workspace_mode(WorkspaceMode::Shared);
    assert_eq!(resolve_declared_workspace(&decl, &main), main);
    std::fs::remove_dir_all(&main).ok();
}

#[test]
fn resolve_declared_sys_prompt_base_prefers_agents_md() {
    let dir = temp_dir("sysprompt");
    std::fs::write(dir.join("AGENTS.md"), "# worker rules").unwrap();
    let decl = SubagentDeclaration::new("worker", "d")
        .with_workspace_path(dir.to_string_lossy().to_string());
    assert_eq!(resolve_declared_sys_prompt_base(&decl), "# worker rules");
    // 无 AGENTS.md → 空
    let empty_dir = temp_dir("sysprompt-empty");
    let decl = decl.with_workspace_path(empty_dir.to_string_lossy().to_string());
    assert_eq!(resolve_declared_sys_prompt_base(&decl), "");
    // inline body
    let decl = SubagentDeclaration::new("worker", "d").with_inline_agents_body("inline body");
    assert_eq!(resolve_declared_sys_prompt_base(&decl), "inline body");
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&empty_dir).ok();
}

#[test]
fn allowlisted_inherited_toolkit_filters_tools() {
    let mut parent = Toolkit::new();
    parent.register(Arc::new(EchoTool { name: "echo" }));
    parent.register(Arc::new(EchoTool { name: "extra" }));
    // 空 allowlist → 全量继承
    let full = allowlisted_inherited_toolkit(Some(&parent), &[]);
    assert_eq!(full.tool_names().len(), 2);
    // 白名单 → 只留 echo
    let filtered = allowlisted_inherited_toolkit(
        Some(&parent),
        &["echo".to_string()],
    );
    let names = filtered.tool_names();
    assert_eq!(names, vec!["echo".to_string()]);
    // 无父 → 新空 toolkit
    assert!(allowlisted_inherited_toolkit(None, &[]).tool_names().is_empty());
}

// ---------- Builder / HarnessAgent ----------

#[test]
fn builder_requires_model() {
    let error = match HarnessAgentBuilder::new().build() {
        Err(error) => error,
        Ok(_) => panic!("expected build to fail without a model"),
    };
    assert_eq!(error, "model is required");
}

#[test]
fn build_defaults_and_general_purpose_entry() {
    let workspace = temp_dir("defaults");
    let agent = HarnessAgentBuilder::new()
        .model(MockModel::single("ok"))
        .workspace(&workspace)
        .build()
        .unwrap();
    // name 缺省 ReActAgent
    assert_eq!(agent.agent_id(), "ReActAgent");
    // workspace manager 已装配
    assert!(agent.workspace_manager().is_some());
    // general-purpose 已注册
    let manager = agent.subagent_manager().unwrap();
    assert!(manager.has_agent(GENERAL_PURPOSE_NAME));
    // general-purpose 无声明（declaration = None），不参与 PRIMARY 声明判定
    assert!(!manager.is_primary_only(GENERAL_PURPOSE_NAME));
    // 任务仓库默认 workspace 持久化实现
    assert!(agent.task_repository().is_some());
    // 计划模式未启用
    assert!(agent.plan_mode_manager().is_none());
    assert!(!agent.is_plan_mode_active(None, "s1"));
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

#[tokio::test]
async fn compact_now_forces_compaction_and_persists() {
    let workspace = temp_dir("compact-now");
    let agent = HarnessAgentBuilder::new()
        .model(MockModel::single("## SESSION INTENT\nSummary goal."))
        .workspace(&workspace)
        .compaction(CompactionConfig {
            trigger_messages: 50, // 常规阈值远未达到，compact_now 仍强制压
            flush_before_compact: false,
            ..Default::default()
        })
        .build()
        .unwrap();
    // 空对话：无需压缩，摘要模型不被调用
    assert!(agent.compact_now(None, "s1").await.unwrap().is_none());
    // 预置 6 条对话（delegate 的状态管理 API；HarnessAgent 测试同模块可访问）
    let mut state = agent.delegate.agent_state_for(None, "s1").unwrap();
    state.context = (0..6)
        .map(|i| Msg::user("user", &format!("message {i}")))
        .collect();
    agent
        .delegate
        .save_agent_state_for(None, "s1", &state)
        .unwrap();
    // 强制压缩：返回压缩说明，状态写回为 摘要 + 尾部 1 条
    let detail = agent.compact_now(None, "s1").await.unwrap();
    assert_eq!(detail.as_deref(), Some("5 条消息合并为 1 条摘要"));
    let compacted = agent.delegate.agent_state_for(None, "s1").unwrap();
    // 恢复包：摘要 + tail + 恢复包。
    assert_eq!(compacted.context.len(), 3);
    assert_eq!(
        compacted.context[0].name,
        crate::memory::COMPACTION_SUMMARY_MSG_NAME
    );
    assert_eq!(compacted.context[1].text(), "message 5");
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

#[tokio::test]
async fn auto_compaction_failure_emits_failed_event() {
    // 自动压缩的摘要模型失败：必须发 ContextCompactionFailed 事件
    // （前端卡片落定失败态），不再静默降级让卡片永远停在「压缩中」、
    // 上下文原封未动、下一条消息又触发压缩。
    let workspace = temp_dir("compact-fail-event");
    let agent = HarnessAgentBuilder::new()
        .model(Arc::new(MockModel { responses: Mutex::new(vec![]) }))
        .workspace(&workspace)
        .compaction(CompactionConfig {
            trigger_messages: 4,
            keep_tokens: Some(15), // 尾部只装 1 条，cutoff > 0 才会调摘要模型
            flush_before_compact: false,
            ..Default::default()
        })
        .build()
        .unwrap();
    let mut state = agent.delegate.agent_state_for(None, "s1").unwrap();
    state.context = (0..6)
        .map(|i| Msg::user("user", &format!("message {i}")))
        .collect();
    agent
        .delegate
        .save_agent_state_for(None, "s1", &state)
        .unwrap();
    let mut rx = agent
        .stream_events(
            RuntimeContext::new().with_session_id("s1"),
            Msg::user("user", "继续"),
        )
        .await
        .unwrap();
    let mut failed = None;
    while let Some(event) = rx.recv().await {
        if let agentscope_core::event::AgentEventKind::ContextCompactionFailed {
            error, ..
        } = &event.kind
        {
            failed = Some(error.clone());
        }
    }
    assert!(
        failed.is_some(),
        "摘要模型失败必须发 ContextCompactionFailed 事件"
    );
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

#[tokio::test]
async fn compact_now_errors_when_compaction_disabled() {
    let workspace = temp_dir("compact-off");
    let agent = HarnessAgentBuilder::new()
        .model(MockModel::single("ok"))
        .workspace(&workspace)
        .disable_compaction()
        .build()
        .unwrap();
    let error = agent.compact_now(None, "s1").await.unwrap_err();
    assert!(error.contains("压缩未启用"));
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

#[tokio::test]
async fn declared_subagent_factory_builds_agent() {
    let workspace = temp_dir("declared");
    let dir = workspace.join("subagents");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("worker.md"),
        "---\nname: worker\ndescription: does work\n---\nWorker prompt body.\n",
    )
    .unwrap();
    let agent = HarnessAgentBuilder::new()
        .model(MockModel::single("ok"))
        .workspace(&workspace)
        .build()
        .unwrap();
    let manager = agent.subagent_manager().unwrap();
    // 声明已加载
    let decl = manager.get_declaration("worker").unwrap();
    assert_eq!(decl.description, "does work");
    // 工厂可产出子代理
    let rc = RuntimeContext::new().with_session_id("parent-sess");
    let child = manager.create_agent_if_present(&rc, "worker").unwrap();
    // 子代理系统提示 = 声明 body + 上下文节（经 sys_prompt 注入，间接验证工厂装配）
    let _ = child; // ReActAgent 字段私有，行为验证由 call 集成路径覆盖
    assert!(manager.has_agent("worker"));
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

#[tokio::test]
async fn plan_mode_roundtrip_via_harness_agent() {
    let workspace = temp_dir("plan");
    let agent = HarnessAgentBuilder::new()
        .model(MockModel::single("ok"))
        .workspace(&workspace)
        .enable_plan_mode()
        .plan_file_directory("design")
        .build()
        .unwrap();
    // 未进入 → 非激活
    assert!(!agent.is_plan_mode_active(None, "sess-1"));
    // 进入 → 激活 + 默认路径（design/spec.md）
    let path = agent.enter_plan_mode(None, "sess-1").unwrap();
    assert_eq!(path, "design/spec.md");
    assert!(agent.is_plan_mode_active(None, "sess-1"));
    assert_eq!(
        agent.plan_file_path(None, "sess-1").as_deref(),
        Some("design/spec.md")
    );
    // 状态已持久化（重新查询走状态库/槽位）
    assert!(agent.is_plan_mode_active(None, "sess-1"));
    // 退出 → 非激活，路径保留
    agent.exit_plan_mode(None, "sess-1").unwrap();
    assert!(!agent.is_plan_mode_active(None, "sess-1"));
    assert_eq!(
        agent.plan_file_path(None, "sess-1").as_deref(),
        Some("design/spec.md")
    );
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

#[tokio::test]
async fn workspace_task_repository_persists_and_sweeps() {
    let workspace_dir = temp_dir("tasks");
    let manager = Arc::new(WorkspaceManager::new(&workspace_dir));
    let repo = WorkspaceTaskRepository::new(manager.clone(), "parent-agent");
    let rc = RuntimeContext::new().with_session_id("sess-1");

    // 提交本地任务
    let task = repo
        .put_task(
            &rc,
            "t1",
            "worker",
            "sess-1",
            TaskRunSpec::Local {
                execution: Arc::new(|| {
                    Box::pin(async { Ok("done!".to_string()) })
                }),
            },
        )
        .unwrap();
    // 等执行体结束
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let settled = repo.get_task(&rc, "sess-1", "t1").unwrap();
    assert_eq!(settled.status(), TaskStatus::Completed);
    assert_eq!(
        settled.record.lock().unwrap().result.as_deref(),
        Some("done!")
    );
    // 记录已持久化到 workspace
    let persisted = manager.read_task_record("t1").unwrap();
    assert_eq!(persisted.status, TaskStatus::Completed);
    assert_eq!(persisted.parent_agent_id, "parent-agent");
    // 投递
    assert!(!repo.is_delivered(&rc, "sess-1", "t1"));
    repo.mark_delivered(&rc, "sess-1", "t1");
    assert!(repo.is_delivered(&rc, "sess-1", "t1"));
    assert!(repo.find_pending_deliveries(&rc, "sess-1").is_empty());
    drop(task);

    // 孤儿清扫：workspace 里非终态记录、内存无执行体 → 失败
    let mut orphan = TaskRecord::pending("t2", "worker", "parent-agent", "sess-1", "sess-1");
    orphan.status = TaskStatus::Running;
    manager.write_task_record(&orphan).unwrap();
    let repo2 = WorkspaceTaskRepository::new(manager.clone(), "parent-agent");
    let swept = repo2.get_task(&rc, "sess-1", "t2").unwrap();
    assert_eq!(swept.status(), TaskStatus::Failed);
    assert!(swept.record.lock().unwrap().error_message.is_some());
    repo.shutdown();
    repo2.shutdown();
    std::fs::remove_dir_all(&workspace_dir).ok();
}

#[tokio::test]
async fn call_delegates_with_default_session() {
    let workspace = temp_dir("call");
    let agent = HarnessAgentBuilder::new()
        .name("harness-main")
        .model(MockModel::single("hello from model"))
        .workspace(&workspace)
        .build()
        .unwrap();
    // 不带 session_id → 回落 agent_id
    let reply = agent
        .call(RuntimeContext::new(), Msg::user("user", "hi"))
        .await
        .unwrap();
    assert_eq!(reply.text(), "hello from model");
    // 会话状态已建立（session id = agent id）
    let state = agent
        .delegate()
        .state_for(None, "harness-main")
        .unwrap()
        .expect("state should exist");
    assert_eq!(state.session_id, "harness-main");
    // clear_context：上下文清空、身份保留
    agent.clear_context(None, "harness-main").unwrap();
    let cleared = agent
        .delegate()
        .state_for(None, "harness-main")
        .unwrap()
        .expect("state should survive clear");
    assert!(cleared.context.is_empty());
    assert_eq!(cleared.session_id, "harness-main");
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

/// 复现 studio「失忆」：JsonFileAgentStateStore（Legacy 模式）+ 固定 session，
/// 第二次 call 时模型必须能看到第一轮的问答（studio 同款装配的最小复现）。
#[tokio::test]
async fn legacy_jsonfile_context_reaches_model_across_calls() {
    use agentscope_core::model::ChatRequest;
    use std::sync::Mutex as StdMutex;

    struct RecordingModel {
        requests: StdMutex<Vec<ChatRequest>>,
    }
    #[async_trait::async_trait]
    impl Model for RecordingModel {
        async fn call(&self, request: ChatRequest) -> agentscope_core::error::Result<ChatResponse> {
            self.requests.lock().unwrap().push(request);
            Ok(ChatResponse {
                content: vec![ContentBlock::Text {
                    text: "好的".to_string(),
                }],
                usage: None,
                finish_reason: Some("stop".to_string()),
            })
        }
    }

    let workspace = temp_dir("legacy-ctx");
    let store = Arc::new(
        agentscope_core::state::JsonFileAgentStateStore::new(workspace.join("state")).unwrap(),
    );
    let model = Arc::new(RecordingModel {
        requests: StdMutex::new(Vec::new()),
    });
    let agent = HarnessAgentBuilder::new()
        .name("assistant")
        .sys_prompt("你是助手")
        .model(model.clone() as Arc<dyn Model>)
        .workspace(&workspace)
        .state_store(store)
        .default_session_id("main")
        .build()
        .unwrap();

    let rc = || {
        RuntimeContext::new()
            .with_user_id("studio")
            .with_session_id("main")
    };
    agent
        .call(rc(), Msg::user("user", "第一问：我叫什么？"))
        .await
        .unwrap();
    agent
        .call(rc(), Msg::user("user", "第二问：我刚才问了什么？"))
        .await
        .unwrap();

    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "模型应被调用两次");
    let joined = requests[1]
        .messages
        .iter()
        .map(|m| m.text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("第一问"), "第二次请求缺少第一轮用户消息：{joined}");
    assert!(joined.contains("好的"), "第二次请求缺少第一轮助手回复：{joined}");
    assert!(joined.contains("第二问"), "缺少本次输入：{joined}");
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

/// 回归：SubagentsMiddleware 的系统提示（SUBAGENT_SECTION_TEMPLATE）承诺了
/// agent_spawn / agent_send / agent_list，build() 必须把它们注册进 function
/// list——提示词承诺了工具面没有的工具，模型按提示调用会收到
/// "tool not registered"，然后在既有工具里乱选（曾导致想派子代理却反复
/// 误调 browser_navigate）。用真实 agent_spawn 调用走通注册面。
#[tokio::test]
async fn build_registers_promised_subagent_tools() {
    let workspace = temp_dir("spawn-registered");
    let model = Arc::new(MockModel {
        // pop 从尾部取：先弹 ToolUse（第一轮），再弹 Text（第二轮收尾）。
        responses: Mutex::new(vec![
            ChatResponse {
                content: vec![ContentBlock::Text {
                    text: "done".to_string(),
                }],
                usage: None,
                finish_reason: Some("stop".to_string()),
            },
            ChatResponse {
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "agent_spawn".to_string(),
                    input: json!({
                        "agent_id": "general-purpose",
                        "task": "say hi",
                        "timeout_seconds": 0
                    }),
                    state: None,
                    content: None,
                }],
                usage: None,
                finish_reason: Some("tool_calls".to_string()),
            },
        ]),
    });
    let agent = HarnessAgentBuilder::new()
        .name("harness-main")
        .model(model)
        .workspace(&workspace)
        // agent_spawn 非只读：默认权限会 RequireApproval 挂起，测试用
        // Bypass 直接放行，专注验证「工具已注册并被执行」。
        .permission_context(
            agentscope_core::permission::PermissionContextState::default()
                .with_mode(agentscope_core::permission::PermissionMode::Bypass),
        )
        .build()
        .unwrap();
    let reply = agent
        .call(RuntimeContext::new(), Msg::user("user", "hi"))
        .await
        .unwrap();
    assert_eq!(reply.text(), "done");
    // 工具结果回传：修复前 agent_spawn 未注册，结果为
    // "tool not registered: agent_spawn"；修复后是 spawn 的真实输出。
    let state = agent
        .delegate()
        .state_for(None, "harness-main")
        .unwrap()
        .expect("state should exist");
    let mut spawn_result = String::new();
    for msg in &state.context {
        for block in &msg.content {
            if let ContentBlock::ToolResult { name, output, .. } = block {
                if name == "agent_spawn" {
                    for ob in output {
                        if let ContentBlock::Text { text } = ob {
                            spawn_result.push_str(text);
                        }
                    }
                }
            }
        }
    }
    assert!(
        !spawn_result.is_empty(),
        "应存在 agent_spawn 的工具结果（工具已注册并被执行）"
    );
    assert!(
        !spawn_result.contains("tool not registered"),
        "agent_spawn 应已注册进 function list，实际结果: {spawn_result}"
    );
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

/// 自我观察工具（self_state / self_review）：build() 必须把它们注册进工具面，
/// 且模型调用后真实执行——
/// - `self_state` 返回本回合过程事实（目标来自用户消息）；
/// - `self_review` 用**主模型**跑一次自省，结论作为工具结果回到模型自己的上下文；
/// - 两者只读、不触发确认挂起、不拦任何后续调用（此轮模型正常走到 done）。
#[tokio::test]
async fn build_registers_self_state_and_self_review_tools() {
    let workspace = temp_dir("self-tools");
    let model = Arc::new(MockModel {
        // pop 从尾部取：第 1 轮 self_state → 第 2 轮 self_review →
        // 自省内部那次主模型调用 → 第 3 轮收尾文本。
        responses: Mutex::new(vec![
            ChatResponse::from_text("done"),
            ChatResponse::from_text("结论：在轨\n理由：正在按计划推进。\n建议：继续。"),
            ChatResponse {
                content: vec![ContentBlock::ToolUse {
                    id: "call_2".to_string(),
                    name: "self_review".to_string(),
                    input: json!({ "focus": "方向对吗" }),
                    state: None,
                    content: None,
                }],
                ..Default::default()
            },
            ChatResponse {
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "self_state".to_string(),
                    input: json!({}),
                    state: None,
                    content: None,
                }],
                ..Default::default()
            },
        ]),
    });
    let agent = HarnessAgentBuilder::new()
        .name("harness-self-tools")
        .model(model)
        .workspace(&workspace)
        .permission_context(
            agentscope_core::permission::PermissionContextState::default()
                .with_mode(agentscope_core::permission::PermissionMode::Bypass),
        )
        .build()
        .unwrap();
    let reply = agent
        .call(RuntimeContext::new(), Msg::user("user", "修 login bug"))
        .await
        .unwrap();
    assert_eq!(reply.text(), "done");
    let state = agent
        .delegate()
        .state_for(None, "harness-self-tools")
        .unwrap()
        .expect("state should exist");
    let mut self_state_result = String::new();
    let mut self_review_result = String::new();
    for msg in &state.context {
        for block in &msg.content {
            if let ContentBlock::ToolResult { name, output, .. } = block {
                let mut text = String::new();
                for ob in output {
                    if let ContentBlock::Text { text: t } = ob {
                        text.push_str(t);
                    }
                }
                match name.as_str() {
                    "self_state" => self_state_result.push_str(&text),
                    "self_review" => self_review_result.push_str(&text),
                    _ => {}
                }
            }
        }
    }
    assert!(
        self_state_result.contains("修 login bug"),
        "self_state 应返回本回合目标: {self_state_result}"
    );
    assert!(
        self_state_result.contains("最近写操作：本回合还没有"),
        "self_state 自身是只读调用，不得被算成写操作: {self_state_result}"
    );
    assert!(
        !self_state_result.contains("tool not registered"),
        "self_state 应已注册: {self_state_result}"
    );
    assert!(
        self_review_result.contains("自省批注") && self_review_result.contains("结论：在轨"),
        "self_review 应把主模型的回顾结论作为工具结果回灌: {self_review_result}"
    );
    assert!(
        !self_review_result.contains("tool not registered"),
        "self_review 应已注册: {self_review_result}"
    );
    agent.close();
    std::fs::remove_dir_all(&workspace).ok();
}

// ---------- 双层记忆注入（apply_memory_injection / memory_section） ----------

/// 真实磁盘工作区（memory_section 用 std::fs 直读，不能用 InMemory FS）。
fn real_ws(tag: &str) -> (PathBuf, Arc<WorkspaceManager>) {
    let root = temp_dir(tag);
    let fs = crate::workspace::LocalFilesystem::new(
        root.clone(),
        crate::workspace::LocalFsMode::Sandboxed,
        crate::workspace::PathPolicy::empty(),
    );
    let ws = Arc::new(WorkspaceManager::with_filesystem(root.clone(), Arc::new(fs)));
    (root, ws)
}

#[test]
fn memory_injection_orders_global_before_project() {
    let (user_root, user_ws) = real_ws("mem-user");
    let (proj_root, proj_ws) = real_ws("mem-proj");
    std::fs::write(user_root.join("USER.md"), "- 用户偏好简洁汇报").unwrap();
    std::fs::write(user_root.join("MEMORY.md"), "- cmd 引号坑写 .mjs").unwrap();
    std::fs::write(proj_root.join("MEMORY.md"), "- 本仓库 clippy 单 crate 跑").unwrap();
    let out = apply_memory_injection("BASE", Some(&user_ws), Some(&proj_ws));
    assert!(out.starts_with("BASE\n"), "提示词原文应在前: {out}");
    let user_pos = out.find("### 已载入的用户档案 USER.md").expect("USER.md 段");
    let global_pos = out.find("### 已载入的全局 MEMORY.md").expect("全局段");
    let proj_pos = out.find("### 已载入的 MEMORY.md").expect("项目段");
    assert!(user_pos < global_pos && global_pos < proj_pos, "顺序应全局在前、项目在后: {out}");
    assert!(out.contains("用户偏好简洁汇报"));
    assert!(out.contains("cmd 引号坑写 .mjs"));
    assert!(out.contains("本仓库 clippy 单 crate 跑"));
    std::fs::remove_dir_all(&user_root).ok();
    std::fs::remove_dir_all(&proj_root).ok();
}

#[test]
fn memory_injection_without_any_archive_returns_prompt_untouched() {
    let (_user_root, user_ws) = real_ws("mem-empty");
    let out = apply_memory_injection("BASE", Some(&user_ws), None);
    assert_eq!(out, "BASE", "无任何档案时提示词原样返回（KV-cache 纪律）");
}

#[test]
fn memory_section_truncates_overlong_entries() {
    let (root, ws) = real_ws("mem-trunc");
    std::fs::write(root.join("MEMORY.md"), "x".repeat(3000)).unwrap();
    let seg = memory_section(ws.root(), "MEMORY.md", 100).unwrap();
    assert!(seg.chars().count() < 3000, "超限应截断");
    assert!(seg.contains("（已截断"), "截断应带提示后缀");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn memory_injection_includes_knowledge_index() {
    let (_user_root, user_ws) = real_ws("mem-kuser");
    let (proj_root, proj_ws) = real_ws("mem-kproj");
    std::fs::create_dir_all(proj_root.join("knowledge")).unwrap();
    std::fs::write(
        proj_root.join("knowledge/_index.md"),
        "- build-verification — 构建验证命令链",
    )
    .unwrap();
    let out = apply_memory_injection("BASE", Some(&user_ws), Some(&proj_ws));
    assert!(
        out.contains("### 知识库索引 knowledge/"),
        "应有知识库索引段: {out}"
    );
    assert!(out.contains("build-verification"), "索引内容应注入: {out}");
    std::fs::remove_dir_all(&proj_root).ok();
    // 无 knowledge/_index.md 时无该段（不注入空段）。
    let (proj2_root, proj2_ws) = real_ws("mem-kproj2");
    let out2 = apply_memory_injection("BASE", Some(&user_ws), Some(&proj2_ws));
    assert!(!out2.contains("知识库索引"), "无索引文件不应注入该段: {out2}");
    std::fs::remove_dir_all(&proj2_root).ok();
}
